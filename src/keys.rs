//! Encodes crossterm key events into the bytes a PTY expects.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

pub fn encode_key(key: KeyEvent) -> Option<Vec<u8>> {
    encode_key_on(key, cfg!(windows))
}

/// crossterm on Windows reports AltGr as CONTROL|ALT, so AltGr+Q (`@` on many layouts) would
/// otherwise reach the pane as a control byte. A non-letter character with both modifiers is
/// the AltGr result itself; letters keep their Ctrl+Alt meaning.
fn altgr_char(key: &KeyEvent, is_windows: bool) -> Option<char> {
    let both = key
        .modifiers
        .contains(KeyModifiers::CONTROL | KeyModifiers::ALT);
    match key.code {
        KeyCode::Char(c) if is_windows && both && !c.is_ascii_alphabetic() => Some(c),
        _ => None,
    }
}

fn encode_key_on(key: KeyEvent, is_windows: bool) -> Option<Vec<u8>> {
    if key.kind == KeyEventKind::Release {
        return None;
    }
    if let Some(c) = altgr_char(&key, is_windows) {
        return Some(c.to_string().into_bytes());
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let mut bytes = match key.code {
        KeyCode::Char(' ') if ctrl => vec![0x00],
        KeyCode::Char(c) if ctrl && matches!(c, '@'..='_' | 'a'..='z') => vec![(c as u8) & 0x1f],
        KeyCode::Char(c) => c.to_string().into_bytes(),
        KeyCode::Enter => b"\r".to_vec(),
        KeyCode::Backspace => vec![0x7f],
        KeyCode::Tab => b"\t".to_vec(),
        KeyCode::BackTab => b"\x1b[Z".to_vec(),
        KeyCode::Esc => vec![0x1b],
        KeyCode::Up => b"\x1b[A".to_vec(),
        KeyCode::Down => b"\x1b[B".to_vec(),
        KeyCode::Right => b"\x1b[C".to_vec(),
        KeyCode::Left => b"\x1b[D".to_vec(),
        KeyCode::Home => b"\x1b[H".to_vec(),
        KeyCode::End => b"\x1b[F".to_vec(),
        KeyCode::PageUp => b"\x1b[5~".to_vec(),
        KeyCode::PageDown => b"\x1b[6~".to_vec(),
        KeyCode::Delete => b"\x1b[3~".to_vec(),
        KeyCode::Insert => b"\x1b[2~".to_vec(),
        KeyCode::F(n) => function_key(n)?,
        _ => return None,
    };
    if alt {
        bytes.insert(0, 0x1b);
    }
    Some(bytes)
}

fn function_key(n: u8) -> Option<Vec<u8>> {
    let seq: &[u8] = match n {
        1 => b"\x1bOP",
        2 => b"\x1bOQ",
        3 => b"\x1bOR",
        4 => b"\x1bOS",
        5 => b"\x1b[15~",
        6 => b"\x1b[17~",
        7 => b"\x1b[18~",
        8 => b"\x1b[19~",
        9 => b"\x1b[20~",
        10 => b"\x1b[21~",
        11 => b"\x1b[23~",
        12 => b"\x1b[24~",
        _ => return None,
    };
    Some(seq.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn m(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    #[test]
    fn plain_keys() {
        assert_eq!(encode_key(k(KeyCode::Char('a'))), Some(b"a".to_vec()));
        assert_eq!(encode_key(k(KeyCode::Enter)), Some(b"\r".to_vec()));
        assert_eq!(encode_key(k(KeyCode::Backspace)), Some(vec![0x7f]));
        assert_eq!(encode_key(k(KeyCode::Tab)), Some(b"\t".to_vec()));
        assert_eq!(encode_key(k(KeyCode::BackTab)), Some(b"\x1b[Z".to_vec()));
        assert_eq!(encode_key(k(KeyCode::Esc)), Some(vec![0x1b]));
    }

    #[test]
    fn ctrl_letters_and_space() {
        assert_eq!(
            encode_key(m(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(vec![0x03])
        );
        assert_eq!(
            encode_key(m(KeyCode::Char('C'), KeyModifiers::CONTROL)),
            Some(vec![0x03])
        );
        assert_eq!(
            encode_key(m(KeyCode::Char(' '), KeyModifiers::CONTROL)),
            Some(vec![0x00])
        );
    }

    #[test]
    fn navigation_and_function_keys() {
        assert_eq!(encode_key(k(KeyCode::Up)), Some(b"\x1b[A".to_vec()));
        assert_eq!(encode_key(k(KeyCode::Down)), Some(b"\x1b[B".to_vec()));
        assert_eq!(encode_key(k(KeyCode::Right)), Some(b"\x1b[C".to_vec()));
        assert_eq!(encode_key(k(KeyCode::Left)), Some(b"\x1b[D".to_vec()));
        assert_eq!(encode_key(k(KeyCode::Delete)), Some(b"\x1b[3~".to_vec()));
        assert_eq!(encode_key(k(KeyCode::Home)), Some(b"\x1b[H".to_vec()));
        assert_eq!(encode_key(k(KeyCode::End)), Some(b"\x1b[F".to_vec()));
        assert_eq!(encode_key(k(KeyCode::PageUp)), Some(b"\x1b[5~".to_vec()));
        assert_eq!(encode_key(k(KeyCode::PageDown)), Some(b"\x1b[6~".to_vec()));
        assert_eq!(encode_key(k(KeyCode::F(1))), Some(b"\x1bOP".to_vec()));
        assert_eq!(encode_key(k(KeyCode::F(5))), Some(b"\x1b[15~".to_vec()));
    }

    #[test]
    fn ctrl_punctuation_maps_to_control_bytes() {
        let ctrl = |c| encode_key(m(KeyCode::Char(c), KeyModifiers::CONTROL));
        assert_eq!(ctrl('['), Some(vec![0x1b]));
        assert_eq!(ctrl('\\'), Some(vec![0x1c]));
        assert_eq!(ctrl(']'), Some(vec![0x1d]));
        assert_eq!(ctrl('@'), Some(vec![0x00]));
        assert_eq!(ctrl('_'), Some(vec![0x1f]));
        assert_eq!(ctrl(' '), Some(vec![0x00]));
    }

    #[test]
    fn alt_prefixes_escape_on_every_key() {
        let alt = |code| encode_key(m(code, KeyModifiers::ALT));
        assert_eq!(alt(KeyCode::Backspace), Some(vec![0x1b, 0x7f]));
        assert_eq!(alt(KeyCode::Enter), Some(vec![0x1b, 0x0d]));
        assert_eq!(alt(KeyCode::Up), Some(vec![0x1b, 0x1b, b'[', b'A']));
    }

    #[test]
    fn alt_prefixes_escape() {
        assert_eq!(
            encode_key(m(KeyCode::Char('x'), KeyModifiers::ALT)),
            Some(b"\x1bx".to_vec())
        );
    }

    #[test]
    fn release_produces_nothing_and_repeat_does() {
        let mut e = k(KeyCode::Char('a'));
        e.kind = KeyEventKind::Release;
        assert_eq!(encode_key(e), None);
        e.kind = KeyEventKind::Repeat;
        assert_eq!(encode_key(e), Some(b"a".to_vec()));
    }

    #[test]
    fn non_ascii_is_utf8() {
        assert_eq!(
            encode_key(k(KeyCode::Char('\u{f1}'))),
            Some("\u{f1}".as_bytes().to_vec())
        );
    }

    #[test]
    fn altgr_on_windows_sends_the_character() {
        let altgr = KeyModifiers::CONTROL | KeyModifiers::ALT;
        let on_windows = |c| encode_key_on(m(KeyCode::Char(c), altgr), true);
        assert_eq!(on_windows('@'), Some(b"@".to_vec()));
        assert_eq!(on_windows('\u{20ac}'), Some("\u{20ac}".as_bytes().to_vec()));
        // Ctrl+Alt+letter is still a chord, not AltGr.
        assert_eq!(on_windows('c'), Some(vec![0x1b, 0x03]));
    }

    #[test]
    fn ctrl_alt_elsewhere_is_a_chord() {
        let altgr = KeyModifiers::CONTROL | KeyModifiers::ALT;
        let at = m(KeyCode::Char('@'), altgr);
        assert_eq!(encode_key_on(at, false), Some(vec![0x1b, 0x00]));
    }

    #[test]
    fn unmapped_key_is_none() {
        assert_eq!(encode_key(k(KeyCode::CapsLock)), None);
    }
}
