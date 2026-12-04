//! Turning key presses into the bytes a terminal program expects.
//!
//! On Windows the console reports keys as events, not bytes, so `agent login` translates them
//! (xterm sequences, which ConPTY and every provider CLI understand).

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

/// What to do with one key press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyAction {
    /// Send these bytes to the program.
    Send(Vec<u8>),
    /// Stop the login (Ctrl+]).
    Abort,
    /// Nothing (key releases, keys with no terminal meaning).
    Ignore,
}

/// How to stop a login, for the banner.
pub const ABORT_HINT: &str = "Ctrl+]";

/// Map one key event.
pub fn map_key(key: &KeyEvent) -> KeyAction {
    // Windows reports releases too; terminals only send on press (and auto-repeat).
    if key.kind == KeyEventKind::Release {
        return KeyAction::Ignore;
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let bytes: Vec<u8> = match key.code {
        KeyCode::Char(']') if ctrl => return KeyAction::Abort,
        KeyCode::Char(c) if ctrl => match control_byte(c) {
            Some(b) => vec![b],
            None => return KeyAction::Ignore,
        },
        KeyCode::Char(c) => {
            let mut buf = [0u8; 4];
            c.encode_utf8(&mut buf).as_bytes().to_vec()
        }
        KeyCode::Enter => b"\r".to_vec(),
        KeyCode::Tab => b"\t".to_vec(),
        KeyCode::BackTab => b"\x1b[Z".to_vec(),
        KeyCode::Backspace => b"\x7f".to_vec(),
        KeyCode::Esc => b"\x1b".to_vec(),
        KeyCode::Up => b"\x1b[A".to_vec(),
        KeyCode::Down => b"\x1b[B".to_vec(),
        KeyCode::Right => b"\x1b[C".to_vec(),
        KeyCode::Left => b"\x1b[D".to_vec(),
        KeyCode::Home => b"\x1b[H".to_vec(),
        KeyCode::End => b"\x1b[F".to_vec(),
        KeyCode::Insert => b"\x1b[2~".to_vec(),
        KeyCode::Delete => b"\x1b[3~".to_vec(),
        KeyCode::PageUp => b"\x1b[5~".to_vec(),
        KeyCode::PageDown => b"\x1b[6~".to_vec(),
        _ => return KeyAction::Ignore,
    };
    if alt {
        let mut with_esc = vec![0x1b];
        with_esc.extend(bytes);
        KeyAction::Send(with_esc)
    } else {
        KeyAction::Send(bytes)
    }
}

/// Ctrl+<c> as a control byte (Ctrl+A = 0x01 ... Ctrl+Z = 0x1a, Ctrl+Space = 0x00).
fn control_byte(c: char) -> Option<u8> {
    match c {
        'a'..='z' | 'A'..='Z' => {
            let lower = c.to_ascii_lowercase();
            u8::try_from(u32::from(lower) - u32::from('a') + 1).ok()
        }
        ' ' | '@' | '2' => Some(0),
        '[' | '3' => Some(0x1b),
        '\\' | '4' => Some(0x1c),
        '^' | '6' => Some(0x1e),
        '_' | '-' | '7' => Some(0x1f),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEventState;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn send(code: KeyCode, modifiers: KeyModifiers) -> Vec<u8> {
        match map_key(&key(code, modifiers)) {
            KeyAction::Send(b) => b,
            other => vec![0xff, u8::from(other == KeyAction::Abort)],
        }
    }

    #[test]
    fn text_and_editing_keys() {
        let none = KeyModifiers::NONE;
        assert_eq!(send(KeyCode::Char('a'), none), b"a");
        assert_eq!(send(KeyCode::Char('A'), KeyModifiers::SHIFT), b"A");
        assert_eq!(send(KeyCode::Char('é'), none), "é".as_bytes());
        assert_eq!(send(KeyCode::Enter, none), b"\r");
        assert_eq!(send(KeyCode::Backspace, none), b"\x7f");
        assert_eq!(send(KeyCode::Up, none), b"\x1b[A");
        assert_eq!(send(KeyCode::Left, none), b"\x1b[D");
        assert_eq!(send(KeyCode::Delete, none), b"\x1b[3~");
        assert_eq!(send(KeyCode::Char('x'), KeyModifiers::ALT), b"\x1bx");
    }

    #[test]
    fn control_keys() {
        let ctrl = KeyModifiers::CONTROL;
        assert_eq!(send(KeyCode::Char('c'), ctrl), [3]);
        assert_eq!(send(KeyCode::Char('C'), ctrl), [3]);
        assert_eq!(send(KeyCode::Char('z'), ctrl), [0x1a]);
        assert_eq!(map_key(&key(KeyCode::Char(']'), ctrl)), KeyAction::Abort);
        assert_eq!(map_key(&key(KeyCode::Char('é'), ctrl)), KeyAction::Ignore);
    }

    #[test]
    fn releases_and_unknown_keys_are_ignored() {
        let mut release = key(KeyCode::Char('a'), KeyModifiers::NONE);
        release.kind = KeyEventKind::Release;
        assert_eq!(map_key(&release), KeyAction::Ignore);
        assert_eq!(
            map_key(&key(KeyCode::F(5), KeyModifiers::NONE)),
            KeyAction::Ignore
        );
    }
}
