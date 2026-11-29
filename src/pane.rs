//! A pane: a child process on a PTY, its emulated vt100 screen, and the events it emits.

use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};

use crate::session::{Launch, PaneSpec};

pub type PaneId = u64;

/// A pane's emulated terminal: the screen plus the replies it owes the child.
pub type Term = vt100::Parser<Replies>;

const SCROLLBACK: usize = 2000;
/// How long the exit waiter lets the reader drain the last output before reporting `Exited`.
/// ConPTY may never deliver EOF while the master is alive, so this wait is bounded.
const DRAIN_GRACE: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, PartialEq)]
pub enum PaneEvent {
    /// New output was processed into the pane's screen.
    Output(PaneId),
    /// The child exited; the code is `None` when it could not be obtained.
    Exited(PaneId, Option<u32>),
}

pub struct Pane {
    pub id: PaneId,
    pub spec: PaneSpec,
    parser: Arc<Mutex<Term>>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    master: Box<dyn MasterPty + Send>,
    killer: Box<dyn ChildKiller + Send + Sync>,
    last_output: Arc<Mutex<Instant>>,
    exit: Arc<Mutex<Option<Option<u32>>>>,
}

fn lock<T: ?Sized>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Pane {
    /// Starts `launch` on a new `rows`x`cols` PTY. A reader thread feeds the screen and sends
    /// `Output(id)`; a waiter thread sends `Exited(id, code)` exactly once when the child ends.
    pub fn spawn(
        id: PaneId,
        spec: PaneSpec,
        launch: &Launch,
        rows: u16,
        cols: u16,
        events: Sender<PaneEvent>,
    ) -> Result<Pane> {
        let (nz_rows, nz_cols) = screen_size(rows, cols)?;
        let pair = native_pty_system()
            .openpty(size(rows, cols))
            .map_err(|e| anyhow!("opening a PTY: {e}"))?;

        let mut cmd = CommandBuilder::new(&launch.program);
        cmd.args(&launch.args);
        cmd.cwd(&launch.cwd);
        // Orrery's own environment, as is. On Windows `CommandBuilder::new` rebuilds it from the
        // registry, which would undo what the launching shell changed (PATH above all).
        cmd.env_clear();
        for (key, value) in std::env::vars_os() {
            cmd.env(key, value);
        }
        cmd.env("TERM", "xterm-256color");
        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| anyhow!("starting {}: {e}", launch.program.display()))?;
        // The slave end belongs to the child now; keeping it open would hide EOF.
        drop(pair.slave);

        let master = pair.master;
        let reader = master
            .try_clone_reader()
            .map_err(|e| anyhow!("cloning the PTY reader: {e}"))?;
        let writer = master
            .take_writer()
            .map_err(|e| anyhow!("taking the PTY writer: {e}"))?;
        let killer = child.clone_killer();

        let parser = Arc::new(Mutex::new(new_term(nz_rows, nz_cols)));
        let writer = Arc::new(Mutex::new(writer));
        let last_output = Arc::new(Mutex::new(Instant::now()));
        let exit = Arc::new(Mutex::new(None));

        // The reader holds `done_tx`; it disconnects when the reader thread ends.
        let (done_tx, done_rx) = mpsc::channel::<()>();
        {
            let parser = Arc::clone(&parser);
            let writer = Arc::clone(&writer);
            let last_output = Arc::clone(&last_output);
            let events = events.clone();
            thread::Builder::new()
                .name(format!("pane-{id}-reader"))
                .spawn(move || {
                    let _done = done_tx;
                    read_loop(id, reader, &parser, &writer, &last_output, &events);
                })
                .context("starting the pane reader thread")?;
        }
        {
            let exit = Arc::clone(&exit);
            thread::Builder::new()
                .name(format!("pane-{id}-waiter"))
                .spawn(move || {
                    let code = child.wait().ok().map(|s| s.exit_code());
                    // Let the reader process trailing output first, without trusting EOF.
                    let _ = done_rx.recv_timeout(DRAIN_GRACE);
                    *lock(&exit) = Some(code);
                    let _ = events.send(PaneEvent::Exited(id, code));
                })
                .context("starting the pane waiter thread")?;
        }

        Ok(Pane {
            id,
            spec,
            parser,
            writer,
            master,
            killer,
            last_output,
            exit,
        })
    }

    /// Sends bytes to the child as if typed.
    pub fn write(&mut self, bytes: &[u8]) -> Result<()> {
        let mut w = lock(&self.writer);
        w.write_all(bytes).context("writing to the pane")?;
        w.flush().context("flushing the pane")
    }

    /// Resizes both the PTY and the emulated screen.
    pub fn resize(&mut self, rows: u16, cols: u16) -> Result<()> {
        let (nz_rows, nz_cols) = screen_size(rows, cols)?;
        self.master
            .resize(size(rows, cols))
            .map_err(|e| anyhow!("resizing the PTY: {e}"))?;
        lock(&self.parser).set_size(nz_rows, nz_cols);
        Ok(())
    }

    pub fn screen(&self) -> MutexGuard<'_, Term> {
        lock(&self.parser)
    }

    /// The visible screen as plain text.
    pub fn screen_text(&self) -> String {
        self.screen().screen().contents()
    }

    /// When output was last processed (spawn time if none yet).
    pub fn last_output(&self) -> Instant {
        *lock(&self.last_output)
    }

    /// `None` while running; `Some(code)` once the child has exited.
    pub fn exit_code(&self) -> Option<Option<u32>> {
        *lock(&self.exit)
    }

    /// Kills the child. `Exited` follows through the event channel.
    pub fn kill(&mut self) {
        let _ = self.killer.kill();
    }
}

impl Drop for Pane {
    /// A dropped pane must not leave its child (and the waiter thread) running. Dropping the
    /// master afterwards closes the PTY, which ends the reader thread.
    fn drop(&mut self) {
        if self.exit_code().is_none() {
            self.kill();
        }
    }
}

/// The emulated screen cannot be empty.
fn screen_size(rows: u16, cols: u16) -> Result<(NonZeroU16, NonZeroU16)> {
    NonZeroU16::new(rows)
        .zip(NonZeroU16::new(cols))
        .ok_or_else(|| anyhow!("pane size must be non-zero, got {rows}x{cols}"))
}

fn size(rows: u16, cols: u16) -> PtySize {
    PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}

fn read_loop(
    id: PaneId,
    mut reader: Box<dyn Read + Send>,
    parser: &Mutex<Term>,
    writer: &Mutex<Box<dyn Write + Send>>,
    last_output: &Mutex<Instant>,
    events: &Sender<PaneEvent>,
) {
    let mut buf = [0u8; 8192];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        let replies = {
            let mut p = lock(parser);
            p.process(&buf[..n]);
            take_replies(&mut p)
        };
        if !replies.is_empty() {
            let mut w = lock(writer);
            let _ = w.write_all(&replies).and_then(|()| w.flush());
        }
        *lock(last_output) = Instant::now();
        let _ = events.send(PaneEvent::Output(id));
    }
}

/// Answers the terminal queries a child waits on, at the point in the output where each one
/// arrives: cursor position (`CSI 6 n`, which ConPTY issues at startup) and primary device
/// attributes (`CSI c`, which crossterm sends after its keyboard-enhancement query).
#[derive(Default)]
pub struct Replies {
    queue: Vec<u8>,
}

/// The reply to primary DA: a VT220-class terminal with ANSI color.
const DA_REPLY: &[u8] = b"\x1b[?62;22c";

impl vt100::Callbacks for Replies {
    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        _i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        if i1.is_some() {
            return;
        }
        match (c, params) {
            ('n', [[6]]) => {
                let (row, col) = screen.cursor_position();
                let cpr = format!("\x1b[{};{}R", row + 1, col + 1);
                self.queue.extend_from_slice(cpr.as_bytes());
            }
            ('c', [] | [[0]]) => self.queue.extend_from_slice(DA_REPLY),
            _ => {}
        }
    }
}

fn new_term(rows: NonZeroU16, cols: NonZeroU16) -> Term {
    vt100::Parser::new_with_callbacks(rows, cols, SCROLLBACK, Replies::default())
}

/// The replies queued since the last call, in request order.
fn take_replies(term: &mut Term) -> Vec<u8> {
    std::mem::take(&mut term.callbacks_mut().queue)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn term() -> Term {
        new_term(NonZeroU16::new(10).unwrap(), NonZeroU16::new(40).unwrap())
    }

    #[test]
    fn split_cursor_request_is_answered_once() {
        let mut t = term();
        t.process(b"ab\x1b[");
        assert_eq!(take_replies(&mut t), b"");
        t.process(b"6n");
        assert_eq!(take_replies(&mut t), b"\x1b[1;3R");
        t.process(b"more");
        assert_eq!(take_replies(&mut t), b"");
    }

    #[test]
    fn cursor_is_reported_where_the_request_arrived() {
        let mut t = term();
        t.process(b"\r\nabc\x1b[6nxyz\r\n\r\nlater");
        assert_eq!(take_replies(&mut t), b"\x1b[2;4R");
    }

    #[test]
    fn two_requests_get_two_replies_in_order() {
        let mut t = term();
        t.process(b"\x1b[6na\x1b[6n");
        assert_eq!(take_replies(&mut t), b"\x1b[1;1R\x1b[1;2R");
    }

    #[test]
    fn primary_device_attributes_are_answered() {
        let mut t = term();
        t.process(b"\x1b[c\x1b[0c");
        assert_eq!(take_replies(&mut t), [DA_REPLY, DA_REPLY].concat());
    }

    #[test]
    fn other_queries_are_not_answered() {
        let mut t = term();
        t.process(b"\x1b[5n\x1b[>c\x1b[?6n\x1b[1c");
        assert_eq!(take_replies(&mut t), b"");
    }
}
