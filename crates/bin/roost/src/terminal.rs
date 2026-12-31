//! The terminal while a guest has it.

use std::{
    io::{self, Write as _},
    str::FromStr,
};

use roost_types::PtySize;
use rustix::{
    io::Errno,
    stdio::{stderr, stdin, stdout},
    termios::{LocalModes, OptionalActions, Termios, isatty, tcgetattr, tcgetwinsize, tcsetattr},
};
use zeroize::Zeroizing;

pub fn is_interactive() -> bool {
    isatty(stdin())
}

/// `None` when standard output is not a terminal.
pub fn size() -> Option<PtySize> {
    let size = tcgetwinsize(stdout()).ok()?;
    Some(PtySize {
        cols: size.ws_col,
        rows: size.ws_row,
    })
}

/// Whether somebody is there who sees a question and can answer it.
pub fn can_ask() -> bool {
    isatty(stdin()) && isatty(stderr())
}

/// Whether somebody at a terminal types the name of what a command takes away.
pub fn confirmed(name: &str) -> io::Result<bool> {
    if !can_ask() {
        return Ok(false);
    }
    eprint!("Type {name} to go on: ");
    io::stderr().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    Ok(answer.trim() == name)
}

/// Reads a line without showing it.
pub fn ask_secret(prompt: &str) -> io::Result<Zeroizing<String>> {
    struct Hidden(Termios);
    impl Drop for Hidden {
        fn drop(&mut self) {
            let _ = tcsetattr(stdin(), OptionalActions::Flush, &self.0);
            write_all_to_stderr(b"\n");
        }
    }
    const INTERRUPT: u8 = 0x03;
    const END: u8 = 0x04;
    const ERASE: [u8; 2] = [0x08, 0x7f];

    let before = tcgetattr(stdin())?;
    let mut hidden = before.clone();
    // A signal would end the program and leave a terminal that shows nothing that is typed.
    hidden.local_modes -= LocalModes::ECHO | LocalModes::ICANON | LocalModes::ISIG;
    write_all_to_stderr(prompt.as_bytes());
    tcsetattr(stdin(), OptionalActions::Now, &hidden)?;
    let _shown_again = Hidden(before);
    let mut line = Zeroizing::new(Vec::with_capacity(4_096));
    loop {
        let mut byte = [0];
        let read = match rustix::io::read(stdin(), &mut byte) {
            Err(Errno::INTR) => continue,
            read => read?,
        };
        match byte[0] {
            _ if read == 0 => break,
            b'\r' | b'\n' | END => break,
            INTERRUPT => return Err(io::ErrorKind::Interrupted.into()),
            erase if ERASE.contains(&erase) => {
                line.pop();
            }
            _ if line.len() == line.capacity() => return Err(io::ErrorKind::InvalidInput.into()),
            byte => line.push(byte),
        }
    }
    let line = std::str::from_utf8(&line).map_err(|_| io::ErrorKind::InvalidData)?;
    Ok(Zeroizing::new(line.to_owned()))
}

fn write_all_to_stderr(bytes: &[u8]) {
    // Nobody can be told that it cannot be told.
    let _ = io::Write::write_all(&mut io::stderr(), bytes);
}

/// Undoes what programs in the guest commonly leave switched on: colours, a scrolling region, a
/// hidden cursor, application keys, mouse reports and bracketed paste.
const RESET: &[u8] = b"\x1b[0m\x1b7\x1b[r\x1b8\x1b[?25h\x1b[?1l\x1b>\
    \x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?2004l";
const ENTER_ALTERNATE: &[u8] = b"\x1b[?1049h";
const LEAVE_ALTERNATE: &[u8] = b"\x1b[?1049l";

/// Passes every key to the guest until it is dropped, and then gives the terminal back as it was.
pub struct RawTerminal {
    before: Termios,
    screen: AlternateScreen,
}

impl RawTerminal {
    pub fn enter() -> io::Result<Self> {
        let before = tcgetattr(stdin())?;
        let mut raw = before.clone();
        raw.make_raw();
        tcsetattr(stdin(), OptionalActions::Now, &raw)?;
        Ok(Self {
            before,
            screen: AlternateScreen::default(),
        })
    }

    /// Has to see all output, in order to know what to undo.
    pub fn watch(&mut self, output: &[u8]) {
        self.screen.watch(output);
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        if isatty(stdout()) {
            // The normal screen would lose its cursor if it were left without having been left
            // before.
            if self.screen.active {
                write_all(LEAVE_ALTERNATE);
            }
            write_all(RESET);
        }
        // Nothing better can be done when the terminal itself is gone.
        let _ = tcsetattr(stdin(), OptionalActions::Now, &self.before);
    }
}

fn write_all(mut bytes: &[u8]) {
    while !bytes.is_empty() {
        match rustix::io::write(stdout(), bytes) {
            Ok(written) => bytes = &bytes[written..],
            Err(Errno::INTR) => {}
            Err(_) => return,
        }
    }
}

/// Whether a full-screen program in the guest is still showing.
#[derive(Default)]
struct AlternateScreen {
    active: bool,
    /// The end of the last output, because a sequence can arrive in two pieces.
    tail: Vec<u8>,
}

impl AlternateScreen {
    fn watch(&mut self, output: &[u8]) {
        self.tail.extend_from_slice(output);
        for window in self.tail.windows(ENTER_ALTERNATE.len()) {
            match window {
                ENTER_ALTERNATE => self.active = true,
                LEAVE_ALTERNATE => self.active = false,
                _ => {}
            }
        }
        let keep = ENTER_ALTERNATE.len() - 1;
        self.tail.drain(..self.tail.len().saturating_sub(keep));
    }
}

/// The key that starts a command to Roost instead of to the guest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EscapeKey {
    None,
    Byte(u8),
}

impl FromStr for EscapeKey {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        match text.as_bytes() {
            b"none" => Ok(Self::None),
            [b'^', key @ b'@'..=b'_'] => Ok(Self::Byte(key & 0x1f)),
            [b'^', key @ b'a'..=b'z'] => Ok(Self::Byte(key & 0x1f)),
            [key @ b'!'..=b'~'] if *key != b'.' => Ok(Self::Byte(*key)),
            _ => Err("expected a key such as ^] or ~, or none".to_owned()),
        }
    }
}

impl std::fmt::Display for EscapeKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::None => f.write_str("none"),
            Self::Byte(key @ 0..0x20) => write!(f, "Ctrl-{}", char::from(key | 0x40)),
            Self::Byte(key) => write!(f, "{}", char::from(key)),
        }
    }
}

/// Finds the escape key in what is typed.
pub struct Escape {
    key: EscapeKey,
    /// The key was pressed, and what follows decides what it meant.
    armed: bool,
}

/// What to do with some input.
#[derive(Debug, PartialEq, Eq)]
pub struct Typed {
    pub send: Vec<u8>,
    pub leave: bool,
}

impl Escape {
    pub fn new(key: EscapeKey) -> Self {
        Self { key, armed: false }
    }

    pub fn is_on(&self) -> bool {
        self.key != EscapeKey::None
    }

    /// The key and a dot leave. The key twice sends it once. Anything else goes to the guest with
    /// the key before it.
    pub fn feed(&mut self, input: &[u8]) -> Typed {
        let mut send = Vec::with_capacity(input.len() + 1);
        for &byte in input {
            let is_key = self.key == EscapeKey::Byte(byte);
            if !self.armed {
                if is_key {
                    self.armed = true;
                } else {
                    send.push(byte);
                }
                continue;
            }
            self.armed = false;
            if byte == b'.' {
                return Typed { send, leave: true };
            }
            if let EscapeKey::Byte(key) = self.key {
                send.push(key);
            }
            if !is_key {
                send.push(byte);
            }
        }
        Typed { send, leave: false }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: u8 = 0x1d;

    fn feed(parts: &[&[u8]]) -> (Vec<u8>, bool) {
        let mut escape = Escape::new("^]".parse().unwrap());
        let mut sent = Vec::new();
        for part in parts {
            let typed = escape.feed(part);
            sent.extend(typed.send);
            if typed.leave {
                return (sent, true);
            }
        }
        (sent, false)
    }

    #[test]
    fn the_escape_key_and_a_dot_leave() {
        assert_eq!(feed(&[b"ls\r\x1d.rm -rf /"]), (b"ls\r".to_vec(), true));
        assert_eq!(feed(&[b"a\x1d", b".b"]), (b"a".to_vec(), true));
        assert_eq!(feed(&[b"a.b"]), (b"a.b".to_vec(), false));
    }

    #[test]
    fn anything_else_after_the_escape_key_reaches_the_guest() {
        assert_eq!(feed(&[b"\x1dx"]), (vec![KEY, b'x'], false));
        assert_eq!(feed(&[&[KEY, KEY]]), (vec![KEY], false));
        assert_eq!(feed(&[&[KEY, KEY, b'.']]), (vec![KEY, b'.'], false));
        assert_eq!(feed(&[&[KEY, KEY, KEY, b'.']]), (vec![KEY], true));
    }

    #[test]
    fn the_escape_key_can_be_chosen_or_switched_off() {
        assert_eq!("^]".parse(), Ok(EscapeKey::Byte(KEY)));
        assert_eq!("^a".parse(), Ok(EscapeKey::Byte(1)));
        assert_eq!("~".parse(), Ok(EscapeKey::Byte(b'~')));
        for bad in ["", ".", "^é", "ab", "^1", " "] {
            assert!(bad.parse::<EscapeKey>().is_err(), "{bad:?}");
        }
        assert_eq!(EscapeKey::Byte(KEY).to_string(), "Ctrl-]");
        let mut off = Escape::new("none".parse().unwrap());
        let typed = off.feed(b"\x1d.");
        assert_eq!((typed.send, typed.leave), (b"\x1d.".to_vec(), false));
    }

    #[test]
    fn a_full_screen_program_is_noticed_even_in_pieces() {
        let mut screen = AlternateScreen::default();
        screen.watch(b"text \x1b[?10");
        assert!(!screen.active);
        screen.watch(b"49h more");
        assert!(screen.active);
        screen.watch(b"\x1b[?1049l\x1b[?1049h\x1b[?1049l");
        assert!(!screen.active);
        screen.watch(b"x");
        assert!(!screen.active);
    }
}
