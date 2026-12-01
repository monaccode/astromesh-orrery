//! Workspace tools: file access and commands confined to the project root.
//!
//! Every function here is synchronous and returns `Err(message)` for anything the
//! model should see as a failed tool call (escape attempts, bad arguments, I/O errors).

use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use globset::{Glob, GlobMatcher};
use ignore::WalkBuilder;
use regex::Regex;
use serde_json::json;

/// Maximum text `read_file` returns.
pub const READ_MAX_BYTES: usize = 256 * 1024;
/// Maximum entries `list_files` returns.
pub const LIST_MAX_ENTRIES: usize = 2000;
/// Maximum matches `grep` returns.
pub const GREP_MAX_MATCHES: usize = 500;
/// Maximum combined stdout+stderr `run_command` returns.
pub const OUTPUT_MAX_BYTES: usize = 64 * 1024;
/// Default `run_command` timeout.
pub const DEFAULT_TIMEOUT_MS: u64 = 60_000;
/// Longest `run_command` timeout; larger requests are lowered to it.
pub const MAX_TIMEOUT_MS: u64 = 600_000;
/// Files larger than this are skipped by `grep` (and named in its result).
pub const GREP_MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// Longest matching line `grep` reports, in chars; a longer one is cut and ends in `…`.
pub const GREP_MAX_LINE_CHARS: usize = 300;
/// Skipped files `grep` names; past this many they are only counted.
const GREP_MAX_SKIPPED_NAMES: usize = 20;

const TRUNCATED: &str = "[truncated]";

/// Resolves `requested` (relative to `root`, or absolute) to a path inside `root`.
///
/// The root and the deepest existing ancestor of the requested path are canonicalized
/// (so `..` and symlinks/junctions are resolved); the components after that ancestor
/// do not exist yet and may only be plain names. The result must be under the root,
/// compared component-wise (case-insensitively on Windows).
pub fn confine(root: &Path, requested: &str) -> Result<PathBuf, String> {
    let root = dunce::canonicalize(root)
        .map_err(|e| format!("workspace root {} is not accessible: {e}", root.display()))?;
    let escapes = || format!("path {requested} escapes the workspace root");
    let requested_path = Path::new(requested);
    // A drive-relative request (`C:foo`) would resolve against another drive's cwd.
    if !requested_path.is_absolute()
        && requested_path
            .components()
            .any(|c| matches!(c, Component::Prefix(_)))
    {
        return Err(escapes());
    }
    let joined = if requested_path.is_absolute() {
        requested_path.to_path_buf()
    } else {
        root.join(requested_path)
    };
    // Lexical check before touching the filesystem: an absolute request elsewhere (a UNC
    // share, a device path) must never be stat'ed, since on Windows that alone opens an
    // SMB connection and can leak NTLM credentials.
    if !is_within(&root, &joined) {
        return Err(escapes());
    }

    // Deepest ancestor that exists. `symlink_metadata` (not `exists`) so a dangling
    // symlink counts as existing and then fails to canonicalize, instead of being
    // treated as a new file that would be written through the link.
    let mut ancestor = joined.as_path();
    let mut tail: Vec<&std::ffi::OsStr> = Vec::new();
    while ancestor.symlink_metadata().is_err() {
        match (ancestor.parent(), ancestor.components().next_back()) {
            (Some(parent), Some(Component::Normal(name))) => {
                tail.push(name);
                ancestor = parent;
            }
            _ => return Err(escapes()),
        }
    }
    let mut resolved =
        dunce::canonicalize(ancestor).map_err(|e| format!("cannot resolve {requested}: {e}"))?;
    for name in tail.iter().rev() {
        resolved.push(name);
    }

    if is_within(&root, &resolved) {
        Ok(resolved)
    } else {
        Err(escapes())
    }
}

/// Component-wise "`path` is `root` or under it"; case-insensitive on Windows.
fn is_within(root: &Path, path: &Path) -> bool {
    let mut path_parts = path.components();
    for root_part in root.components() {
        match path_parts.next() {
            Some(part) if same_component(root_part, part) => {}
            _ => return false,
        }
    }
    true
}

#[cfg(windows)]
fn same_component(a: Component, b: Component) -> bool {
    use std::path::Prefix;
    // `C:` and `\\?\C:` name the same drive (and likewise for UNC); every other prefix
    // kind compares by its full text.
    fn key(c: Component) -> String {
        let key = match c {
            Component::Prefix(p) => match p.kind() {
                Prefix::Disk(d) | Prefix::VerbatimDisk(d) => format!("disk:{}", d as char),
                Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => format!(
                    "unc:{}\\{}",
                    server.to_string_lossy(),
                    share.to_string_lossy()
                ),
                _ => format!("other:{}", p.as_os_str().to_string_lossy()),
            },
            other => other.as_os_str().to_string_lossy().into_owned(),
        };
        key.to_lowercase()
    }
    key(a) == key(b)
}

#[cfg(not(windows))]
fn same_component(a: Component, b: Component) -> bool {
    a == b
}

/// Path relative to the root with `/` separators, for tool output.
fn display_rel(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    let parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

fn canonical_root(root: &Path) -> Result<PathBuf, String> {
    dunce::canonicalize(root)
        .map_err(|e| format!("workspace root {} is not accessible: {e}", root.display()))
}

/// Reads a text file. `offset` is the number of lines to skip, `limit` the maximum
/// number of lines to return (`0` like none: models fill optional arguments with zeros, and an
/// empty read looks like an empty file). Output is capped at [`READ_MAX_BYTES`]. The file is
/// streamed: skipped lines are read without being kept, and reading stops at the cap.
pub fn read_file(
    root: &Path,
    path: &str,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Result<String, String> {
    let file = confine(root, path)?;
    let read_err = |e: std::io::Error| format!("cannot read {path}: {e}");
    let mut reader = BufReader::new(File::open(&file).map_err(read_err)?);
    for _ in 0..offset.unwrap_or(0) {
        if reader.skip_until(b'\n').map_err(read_err)? == 0 {
            break;
        }
    }
    let mut window = Vec::new();
    let mut capped = (&mut reader).take(READ_MAX_BYTES as u64 + 1);
    for _ in 0..limit.filter(|&n| n > 0).unwrap_or(usize::MAX) {
        if capped.read_until(b'\n', &mut window).map_err(read_err)? == 0 {
            break;
        }
    }
    let truncated = window.len() > READ_MAX_BYTES;
    window.truncate(READ_MAX_BYTES);
    let mut text = match String::from_utf8(window) {
        Ok(text) => text,
        // The cap may split a multi-byte char at the very end; anything else is binary.
        Err(e) if truncated && e.utf8_error().error_len().is_none() => {
            let valid = e.utf8_error().valid_up_to();
            let mut bytes = e.into_bytes();
            bytes.truncate(valid);
            String::from_utf8(bytes).expect("valid UTF-8 prefix")
        }
        Err(_) => return Err(format!("{path} is not a UTF-8 text file")),
    };
    if truncated {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(TRUNCATED);
    }
    Ok(text)
}

/// Writes `content` to a file, creating parent directories inside the root.
pub fn write_file(root: &Path, path: &str, content: &str) -> Result<String, String> {
    let file = confine(root, path)?;
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("cannot create {path}: {e}"))?;
    }
    std::fs::write(&file, content).map_err(|e| format!("cannot write {path}: {e}"))?;
    Ok(format!("wrote {} bytes to {path}", content.len()))
}

/// Replaces the single occurrence of `old` with `new`.
pub fn edit_file(root: &Path, path: &str, old: &str, new: &str) -> Result<String, String> {
    if old.is_empty() {
        return Err("`old` must not be empty".to_string());
    }
    let file = confine(root, path)?;
    let text = std::fs::read_to_string(&file).map_err(|e| format!("cannot read {path}: {e}"))?;
    let count = text.matches(old).count();
    if count != 1 {
        return Err(format!(
            "`old` occurs {count} times in {path}; it must occur exactly once"
        ));
    }
    let edited = text.replacen(old, new, 1);
    std::fs::write(&file, edited).map_err(|e| format!("cannot write {path}: {e}"))?;
    Ok(format!("edited {path}"))
}

fn glob_matcher(glob: Option<&str>) -> Result<Option<GlobMatcher>, String> {
    glob.map(|g| {
        Glob::new(g)
            .map(|g| g.compile_matcher())
            .map_err(|e| format!("invalid glob {g}: {e}"))
    })
    .transpose()
}

/// Files under `start` honoring `.gitignore` (also outside a git repo), relative paths.
fn walk_files(
    root: &Path,
    start: &Path,
    glob: Option<&GlobMatcher>,
) -> impl Iterator<Item = (PathBuf, String)> {
    let root = root.to_path_buf();
    let glob = glob.cloned();
    WalkBuilder::new(start)
        .require_git(false)
        .build()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_some_and(|t| t.is_file()))
        .filter_map(move |entry| {
            let rel = display_rel(&root, entry.path());
            match &glob {
                Some(m) if !m.is_match(&rel) => None,
                _ => Some((entry.into_path(), rel)),
            }
        })
}

/// Lists files (relative to the root, `/` separators), at most [`LIST_MAX_ENTRIES`].
pub fn list_files(root: &Path, path: Option<&str>, glob: Option<&str>) -> Result<String, String> {
    let root = canonical_root(root)?;
    let start = confine(&root, path.unwrap_or("."))?;
    let matcher = glob_matcher(glob)?;
    let mut out = Vec::new();
    let mut truncated = false;
    for (_, rel) in walk_files(&root, &start, matcher.as_ref()) {
        if out.len() == LIST_MAX_ENTRIES {
            truncated = true;
            break;
        }
        out.push(rel);
    }
    if truncated {
        out.push(TRUNCATED.to_string());
    }
    Ok(out.join("\n"))
}

/// Regex search over text files, `path:line: text`, at most [`GREP_MAX_MATCHES`].
pub fn grep(
    root: &Path,
    pattern: &str,
    path: Option<&str>,
    glob: Option<&str>,
) -> Result<String, String> {
    let re = Regex::new(pattern).map_err(|e| format!("invalid regex: {e}"))?;
    let root = canonical_root(root)?;
    let start = confine(&root, path.unwrap_or("."))?;
    let matcher = glob_matcher(glob)?;
    let mut out = Vec::new();
    let mut skipped = Vec::new();
    let mut skipped_count = 0usize;
    'files: for (file, rel) in walk_files(&root, &start, matcher.as_ref()) {
        if std::fs::metadata(&file).is_ok_and(|m| m.len() > GREP_MAX_FILE_BYTES) {
            skipped_count += 1;
            if skipped.len() < GREP_MAX_SKIPPED_NAMES {
                skipped.push(rel);
            }
            continue;
        }
        let Ok(handle) = File::open(&file) else {
            continue;
        };
        // A file's matches count only if the whole file is UTF-8 text, so it is read to the
        // end; only what fits the remaining budget (plus one, to tell it overflowed) is kept.
        let keep = GREP_MAX_MATCHES - out.len() + 1;
        let mut found = Vec::new();
        for (n, line) in BufReader::new(handle).lines().enumerate() {
            let Ok(line) = line else {
                continue 'files; // binary or unreadable
            };
            if found.len() < keep && re.is_match(&line) {
                found.push(format!("{rel}:{}: {}", n + 1, clip_line(&line)));
            }
        }
        for m in found {
            if out.len() == GREP_MAX_MATCHES {
                out.push(TRUNCATED.to_string());
                break 'files;
            }
            out.push(m);
        }
    }
    if skipped_count > 0 {
        let more = match skipped_count - skipped.len() {
            0 => String::new(),
            n => format!(" and {n} more"),
        };
        out.push(format!(
            "[skipped {skipped_count} file(s) over 4 MiB: {}{more}]",
            skipped.join(", ")
        ));
    }
    Ok(out.join("\n"))
}

/// `line` cut at [`GREP_MAX_LINE_CHARS`] chars, ending in `…` when something was cut.
fn clip_line(line: &str) -> std::borrow::Cow<'_, str> {
    match line.char_indices().nth(GREP_MAX_LINE_CHARS) {
        Some((cut, _)) => format!("{}…", &line[..cut]).into(),
        None => line.into(),
    }
}

/// Runs `command` through the platform shell with cwd inside the root.
///
/// Returns JSON `{exit_code, output, timed_out}`; `output` is stdout and stderr
/// interleaved, capped at [`OUTPUT_MAX_BYTES`]. On timeout the whole process tree is
/// killed (see [`ProcessTree`]).
pub fn run_command(
    root: &Path,
    command: &str,
    cwd: Option<&str>,
    timeout_ms: Option<u64>,
) -> Result<String, String> {
    let dir = confine(root, cwd.unwrap_or("."))?;
    if !dir.is_dir() {
        return Err(format!("cwd {} is not a directory", cwd.unwrap_or(".")));
    }
    let timeout =
        Duration::from_millis(timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS).min(MAX_TIMEOUT_MS));

    let mut cmd = shell(command);
    cmd.current_dir(&dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("cannot start command: {e}"))?;
    let tree = ProcessTree::adopt(&child);
    let warning = (!tree.contained()).then_some(UNCONTAINED);

    let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let overflow = Arc::new(Mutex::new(false));
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let pipes: Vec<Box<dyn Read + Send>> = vec![
        Box::new(child.stdout.take().expect("piped stdout")),
        Box::new(child.stderr.take().expect("piped stderr")),
    ];
    for mut pipe in pipes {
        let buf = Arc::clone(&buf);
        let overflow = Arc::clone(&overflow);
        let done_tx = done_tx.clone();
        thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            while let Ok(n) = pipe.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                let mut b = buf.lock().unwrap();
                let room = OUTPUT_MAX_BYTES.saturating_sub(b.len());
                b.extend_from_slice(&chunk[..n.min(room)]);
                if n > room {
                    *overflow.lock().unwrap() = true;
                }
            }
            let _ = done_tx.send(());
        });
    }
    drop(done_tx);

    let start = Instant::now();
    let (status, timed_out) = loop {
        match child.try_wait() {
            Ok(Some(status)) => break (Some(status), false),
            Ok(None) if start.elapsed() >= timeout => {
                tree.kill(&mut child);
                let _ = child.wait();
                break (None, true);
            }
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(e) => return Err(format!("cannot wait for command: {e}")),
        }
    };

    // A detached grandchild may keep a pipe open; don't wait on it forever.
    let deadline = Instant::now() + Duration::from_secs(2);
    for _ in 0..2 {
        let left = deadline.saturating_duration_since(Instant::now());
        if done_rx.recv_timeout(left).is_err() {
            break;
        }
    }

    let mut output = String::from_utf8_lossy(&buf.lock().unwrap()).into_owned();
    if *overflow.lock().unwrap() {
        if !output.ends_with('\n') {
            output.push('\n');
        }
        output.push_str(TRUNCATED);
    }
    let exit_code = status.and_then(|s| s.code());
    let mut result = json!({ "exit_code": exit_code, "output": output, "timed_out": timed_out });
    if let Some(w) = warning {
        result["warning"] = w.into();
    }
    Ok(result.to_string())
}

#[cfg(windows)]
fn shell(command: &str) -> Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut cmd = Command::new("cmd");
    cmd.arg("/c")
        .raw_arg(command)
        .creation_flags(CREATE_NO_WINDOW);
    cmd
}

#[cfg(unix)]
fn shell(command: &str) -> Command {
    use std::os::unix::process::CommandExt;
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(command).process_group(0);
    cmd
}

/// What [`ProcessTree::contained`] being `false` means, for the warning that reports it.
pub(crate) const UNCONTAINED: &str = "could not put the process in a Windows job object: \
     what it starts may outlive a timeout or Orrery itself";

/// The command's process and everything it starts.
///
/// Windows: a job object with `KILL_ON_JOB_CLOSE`; the child is assigned right after
/// spawn (a grandchild started in that instant would escape) and `kill` terminates the
/// job. Closing the job when `run_command` returns also ends leftover background
/// processes. (`taskkill /T /F` was measured at ~20 s per call, too slow.)
/// Unix: the child leads its own process group (`process_group(0)`); `kill` sends
/// `SIGKILL` to the group.
#[cfg(windows)]
pub(crate) struct ProcessTree(Option<windows_sys::Win32::Foundation::HANDLE>);

#[cfg(windows)]
impl ProcessTree {
    pub(crate) fn adopt(child: &std::process::Child) -> Self {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };
        // SAFETY: plain Win32 calls on handles we own; `info` outlives the call.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return ProcessTree(None);
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let configured = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) != 0;
            if configured && AssignProcessToJobObject(job, child.as_raw_handle().cast()) != 0 {
                ProcessTree(Some(job))
            } else {
                CloseHandle(job);
                ProcessTree(None)
            }
        }
    }

    /// Whether the tree is in a job object. `false` when the job could not be created or
    /// the child could not be assigned to it: `kill` then only reaches the child itself.
    pub(crate) fn contained(&self) -> bool {
        self.0.is_some()
    }

    pub(crate) fn kill(&self, child: &mut std::process::Child) {
        if let Some(job) = self.0 {
            // SAFETY: `job` is a live job handle owned by `self`.
            unsafe {
                windows_sys::Win32::System::JobObjects::TerminateJobObject(job, 1);
            }
        }
        let _ = child.kill();
    }
}

// SAFETY: the job handle is a kernel handle owned by `self` alone; Win32 lets any thread use
// or close it. Needed so the Astromesh runtime can be started off the UI thread.
#[cfg(windows)]
unsafe impl Send for ProcessTree {}

#[cfg(windows)]
impl Drop for ProcessTree {
    fn drop(&mut self) {
        if let Some(job) = self.0.take() {
            // SAFETY: closing the job handle we own; KILL_ON_JOB_CLOSE ends leftovers.
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(job);
            }
        }
    }
}

#[cfg(unix)]
pub(crate) struct ProcessTree(u32);

#[cfg(unix)]
impl ProcessTree {
    pub(crate) fn adopt(child: &std::process::Child) -> Self {
        ProcessTree(child.id())
    }

    /// Always: the process group holds the whole tree.
    pub(crate) fn contained(&self) -> bool {
        true
    }

    pub(crate) fn kill(&self, child: &mut std::process::Child) {
        kill_group(self.0);
        let _ = child.kill();
    }

    /// The process group id, for killing the tree without the `Child`.
    pub(crate) fn group(&self) -> u32 {
        self.0
    }
}

/// Sends `SIGKILL` to process group `pgid`. The `--` matters: procps-ng `kill` (Linux) reads a
/// bare `-<pgid>` after the signal as an option and fails without killing anything.
#[cfg(unix)]
pub(crate) fn kill_group(pgid: u32) {
    let _ = Command::new("kill")
        .args(["-KILL", "--", &format!("-{pgid}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::fs;

    fn tmp() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap().join("ws");
        fs::create_dir(&root).unwrap();
        (dir, root)
    }

    #[test]
    fn dotdot_escape_rejected() {
        let (_d, root) = tmp();
        let err = confine(&root, "../outside.txt").unwrap_err();
        assert!(err.contains("escapes"), "{err}");
        assert!(confine(&root, "sub/../../outside.txt").is_err());
        assert!(confine(&root, "new/../../outside.txt").is_err());
    }

    #[test]
    fn absolute_outside_rejected() {
        let (_d, root) = tmp();
        let outside = root.parent().unwrap().join("other.txt");
        assert!(confine(&root, outside.to_str().unwrap()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_out_of_root_rejected() {
        let (_d, root) = tmp();
        let outside = root.parent().unwrap().join("secret");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("key"), "x").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        assert!(confine(&root, "link/key").is_err());
        assert!(confine(&root, "link/new.txt").is_err());
        // Dangling link pointing out must not be treated as a new file.
        std::os::unix::fs::symlink(outside.join("missing"), root.join("dangling")).unwrap();
        assert!(confine(&root, "dangling").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn symlink_out_of_root_rejected() {
        // Junctions need no privileges (symlinks need Developer Mode or admin).
        let (_d, root) = tmp();
        let outside = root.parent().unwrap().join("secret");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("key"), "x").unwrap();
        let link = root.join("link");
        let status = Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&link)
            .arg(&outside)
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");
        assert!(confine(&root, "link/key").is_err());
        assert!(confine(&root, "link\\new.txt").is_err());
    }

    #[test]
    fn new_file_inside_allowed() {
        let (_d, root) = tmp();
        let p = confine(&root, "a/b/new.txt").unwrap();
        assert_eq!(p, root.join("a").join("b").join("new.txt"));
        assert_eq!(confine(&root, ".").unwrap(), root);
        let abs = root.join("x.txt");
        assert_eq!(confine(&root, abs.to_str().unwrap()).unwrap(), abs);
    }

    #[test]
    fn prefix_sibling_rejected() {
        let d = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(d.path()).unwrap();
        let root = base.join("a").join("b");
        let sibling = base.join("a").join("bc");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&sibling).unwrap();
        let target = sibling.join("x");
        assert!(confine(&root, target.to_str().unwrap()).is_err());
        assert!(!is_within(Path::new("/a/b"), Path::new("/a/bc/x")));
    }

    #[cfg(windows)]
    #[test]
    fn windows_case_insensitive() {
        let (_d, root) = tmp();
        fs::create_dir(root.join("Sub")).unwrap();
        let upper = root.to_str().unwrap().to_uppercase();
        let p = confine(&root, &format!("{upper}\\SUB\\new.txt")).unwrap();
        assert!(is_within(&root, &p));
        assert!(is_within(
            Path::new(r"C:\Work\Proj"),
            Path::new(r"c:\work\PROJ\x")
        ));
        // A verbatim root (what std::fs::canonicalize returns) still works.
        let verbatim = std::fs::canonicalize(&root).unwrap();
        assert!(confine(&verbatim, "file.txt").is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn unc_and_device_paths_rejected_without_fs_access() {
        let (_d, root) = tmp();
        // `.invalid` never resolves; a stat would hang on name resolution / SMB, so
        // the time bound shows the check is lexical.
        for requested in [
            r"\\attacker.invalid\share\x",
            "//attacker.invalid/share/x",
            r"\\.\pipe\x",
            r"\\?\UNC\attacker.invalid\share\x",
            r"\\?\GLOBALROOT\Device\x",
            "C:relative.txt",
        ] {
            let started = Instant::now();
            let err = confine(&root, requested).unwrap_err();
            assert!(err.contains("escapes"), "{requested}: {err}");
            assert!(
                started.elapsed() < Duration::from_millis(200),
                "{requested} took {:?}",
                started.elapsed()
            );
        }
    }

    #[test]
    fn read_file_large_file_is_bounded() {
        let (_d, root) = tmp();
        let big = fs::File::create(root.join("big.txt")).unwrap();
        big.set_len(300 * 1024 * 1024 + 7).unwrap(); // zeros, no newline
        drop(big);
        let started = Instant::now();
        let text = read_file(&root, "big.txt", None, None).unwrap();
        assert!(text.ends_with(TRUNCATED));
        assert!(text.len() <= READ_MAX_BYTES + TRUNCATED.len() + 1);
        let text = read_file(&root, "big.txt", None, Some(1)).unwrap();
        assert!(text.ends_with(TRUNCATED));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "took {:?}",
            started.elapsed()
        );
        // A multi-byte char split by the cap is dropped, not reported as binary.
        fs::write(root.join("utf8.txt"), "é".repeat(READ_MAX_BYTES)).unwrap();
        let text = read_file(&root, "utf8.txt", None, None).unwrap();
        assert!(text.ends_with(TRUNCATED));
    }

    #[test]
    fn grep_skips_huge_files() {
        let (_d, root) = tmp();
        let mut huge = "needle\n".to_string();
        huge.push_str(&"x".repeat(GREP_MAX_FILE_BYTES as usize));
        fs::write(root.join("huge.txt"), huge).unwrap();
        fs::write(root.join("small.txt"), "a needle\n").unwrap();
        fs::write(
            root.join("bin.dat"),
            [b'n', b'e', b'e', b'd', b'l', b'e', b'\n', 0xff],
        )
        .unwrap();
        let out = grep(&root, "needle", None, None).unwrap();
        assert_eq!(
            out,
            "small.txt:1: a needle\n[skipped 1 file(s) over 4 MiB: huge.txt]"
        );
    }

    #[test]
    fn grep_match_all_on_many_lines_is_bounded() {
        let (_d, root) = tmp();
        // Under the 4 MiB skip size: 2 files x 1,000 lines x 2,000 chars, every line a match.
        let text = format!("{}\n", "y".repeat(2_000)).repeat(1_000);
        fs::write(root.join("a.txt"), &text).unwrap();
        fs::write(root.join("b.txt"), &text).unwrap();
        let out = grep(&root, "", None, None).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), GREP_MAX_MATCHES + 1);
        assert_eq!(*lines.last().unwrap(), TRUNCATED);
        let first = lines[0];
        // The walk order is up to the filesystem: either file may come first.
        let prefix = &first[..first.find(": ").map_or(0, |i| i + 2)];
        assert!(prefix == "a.txt:1: " || prefix == "b.txt:1: ", "{first}");
        assert!(first.ends_with('…'), "{first}");
        assert_eq!(
            first.chars().count(),
            prefix.len() + GREP_MAX_LINE_CHARS + 1
        );
        // 500 clipped lines, not 2,000 lines of 2,000 chars.
        assert!(out.len() < GREP_MAX_MATCHES * (GREP_MAX_LINE_CHARS + 32));

        // A short matching line is reported whole.
        fs::write(root.join("c.txt"), "short needle\n").unwrap();
        let out = grep(&root, "needle", Some("c.txt"), None).unwrap();
        assert_eq!(out, "c.txt:1: short needle");
    }

    #[test]
    fn uncontained_warning_reads_as_one_sentence() {
        assert_eq!(
            UNCONTAINED,
            "could not put the process in a Windows job object: what it starts may outlive a \
             timeout or Orrery itself"
        );
    }

    #[test]
    fn grep_names_at_most_20_skipped_files() {
        let (_d, root) = tmp();
        for i in 0..25 {
            let f = File::create(root.join(format!("big{i:02}.txt"))).unwrap();
            f.set_len(GREP_MAX_FILE_BYTES + 1).unwrap();
        }
        let out = grep(&root, "needle", None, None).unwrap();
        assert!(out.starts_with("[skipped 25 file(s) over 4 MiB: "), "{out}");
        assert!(out.ends_with(" and 5 more]"), "{out}");
        assert_eq!(out.matches("big").count(), 20, "{out}");
    }

    #[test]
    fn edit_file_requires_single_occurrence() {
        let (_d, root) = tmp();
        fs::write(root.join("f.txt"), "aa bb aa").unwrap();
        let err = edit_file(&root, "f.txt", "aa", "cc").unwrap_err();
        assert!(err.contains("occurs 2 times"), "{err}");
        let err = edit_file(&root, "f.txt", "zz", "cc").unwrap_err();
        assert!(err.contains("occurs 0 times"), "{err}");
        edit_file(&root, "f.txt", "bb", "cc").unwrap();
        assert_eq!(fs::read_to_string(root.join("f.txt")).unwrap(), "aa cc aa");
    }

    #[test]
    fn run_command_times_out() {
        let (_d, root) = tmp();
        let sleep = if cfg!(windows) {
            "ping -n 6 127.0.0.1 > nul"
        } else {
            "sleep 5"
        };
        let started = Instant::now();
        let out: Value =
            serde_json::from_str(&run_command(&root, sleep, None, Some(500)).unwrap()).unwrap();
        assert_eq!(out["timed_out"], true);
        assert!(out["exit_code"].is_null());
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn run_command_output_capped() {
        let (_d, root) = tmp();
        // ~100 KiB of output.
        let big = "x".repeat(1000);
        fs::write(root.join("line.txt"), format!("{big}\n")).unwrap();
        let cmd = if cfg!(windows) {
            "for /L %i in (1,1,100) do @type line.txt"
        } else {
            "for i in $(seq 100); do cat line.txt; done"
        };
        let out: Value =
            serde_json::from_str(&run_command(&root, cmd, None, Some(30_000)).unwrap()).unwrap();
        let output = out["output"].as_str().unwrap();
        assert!(
            output.ends_with(TRUNCATED),
            "{}",
            &output[output.len() - 40..]
        );
        assert!(output.len() <= OUTPUT_MAX_BYTES + TRUNCATED.len() + 1);
        assert_eq!(out["exit_code"], 0);
        assert_eq!(out["timed_out"], false);
    }

    #[test]
    fn run_command_rejects_cwd_outside() {
        let (_d, root) = tmp();
        assert!(run_command(&root, "echo hi", Some(".."), None).is_err());
    }

    #[test]
    fn list_files_respects_gitignore() {
        let (_d, root) = tmp();
        fs::write(root.join(".gitignore"), "target/\n*.log\n").unwrap();
        fs::create_dir(root.join("target")).unwrap();
        fs::write(root.join("target").join("out.bin"), "x").unwrap();
        fs::write(root.join("debug.log"), "x").unwrap();
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("src").join("main.rs"), "fn main() {}").unwrap();
        let listed = list_files(&root, None, None).unwrap();
        let entries: Vec<&str> = listed.lines().collect();
        assert!(entries.contains(&"src/main.rs"), "{listed}");
        assert!(!listed.contains("out.bin"), "{listed}");
        assert!(!listed.contains("debug.log"), "{listed}");
        assert_eq!(
            list_files(&root, None, Some("*.rs")).unwrap(),
            "src/main.rs"
        );
    }

    #[test]
    fn read_and_grep() {
        let (_d, root) = tmp();
        write_file(&root, "d/a.txt", "one\ntwo\nthree\n").unwrap();
        assert_eq!(
            read_file(&root, "d/a.txt", Some(1), Some(1)).unwrap(),
            "two\n"
        );
        assert_eq!(
            grep(&root, "^t", None, None).unwrap(),
            "d/a.txt:2: two\nd/a.txt:3: three"
        );
        assert!(grep(&root, "(", None, None).is_err());
    }

    /// Small models fill every optional argument, `limit: 0` included: that reads the whole file,
    /// not nothing (an empty `ok` looks like an empty file, and the model re-reads it in a loop).
    #[test]
    fn read_file_limit_zero_reads_everything() {
        let (_d, root) = tmp();
        write_file(
            &root, "a.txt", "one
two
",
        )
        .unwrap();
        assert_eq!(
            read_file(&root, "a.txt", Some(0), Some(0)).unwrap(),
            "one
two
"
        );
    }
}
