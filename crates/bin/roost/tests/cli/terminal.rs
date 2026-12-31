//! A person at a terminal. The terminal has to be as it was, whatever ended the session.

use std::{
    fs::File,
    io::{ErrorKind, Read, Write},
    os::fd::OwnedFd,
    process::{Child, Command},
    time::{Duration, Instant},
};

use roost_api::StreamChannel;
use roost_types::StreamControl;
use rustix::{
    fs::{Mode, OFlags, open},
    process::{Pid, Signal, kill_process},
    pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt},
    termios::{LocalModes, Termios, Winsize, tcgetattr, tcsetwinsize},
};

use crate::{
    fleet::INIT,
    login::{away, listening},
    server::{Answer, Node, isolated, stream},
};

const PATIENCE: Duration = Duration::from_secs(10);

pub struct Terminal {
    /// What the person types and sees.
    person: File,
    /// Keeps the terminal alive after the program ended.
    program: OwnedFd,
    /// As it was before the program started.
    before: Termios,
    screen: Vec<u8>,
    child: Child,
}

impl Terminal {
    pub fn start(node: &Node, args: &[&str]) -> Self {
        Self::start_with(node, args, b"", |command| {
            command.env("ROOST_INSTANCE", "roost-test");
        })
    }

    /// Without a selector of its own. `configure` can also lead a stream away from the terminal.
    pub fn start_with(
        node: &Node,
        args: &[&str],
        queued: &[u8],
        configure: impl FnOnce(&mut Command),
    ) -> Self {
        let person = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        grantpt(&person).unwrap();
        unlockpt(&person).unwrap();
        let name = ptsname(&person, Vec::new()).unwrap();
        let flags = OFlags::RDWR | OFlags::NOCTTY;
        let program = open(name.as_c_str(), flags, Mode::empty()).unwrap();
        rustix::io::ioctl_fionbio(&person, true).unwrap();
        resize(&program, 100, 30);
        let before = tcgetattr(&program).unwrap();
        let side = || program.try_clone().unwrap();
        let mut command: Command = isolated(node.dir());
        command
            .args(args)
            .stdin(side())
            .stdout(side())
            .stderr(side());
        configure(&mut command);
        let mut person = File::from(person);
        person.write_all(queued).unwrap();
        let child = command.spawn().unwrap();
        Self {
            person,
            program,
            before,
            screen: Vec::new(),
            child,
        }
    }

    fn modes(&self) -> Termios {
        tcgetattr(&self.program).unwrap()
    }

    fn is_raw(&self) -> bool {
        !self.modes().local_modes.contains(LocalModes::ICANON)
    }

    fn is_as_before(&self) -> bool {
        let (before, after) = (&self.before, self.modes());
        // macOS sets this one by itself when whole lines are read again.
        let local = |modes: &Termios| modes.local_modes - LocalModes::PENDIN;
        local(before) == local(&after)
            && before.input_modes == after.input_modes
            && before.output_modes == after.output_modes
            && before.control_modes == after.control_modes
    }

    /// As fast as the program reads it.
    pub fn type_in(&mut self, mut keys: &[u8]) {
        // A terminal can be slow, but it must not stand still.
        let mut progress = Instant::now();
        while !keys.is_empty() {
            self.read();
            match self.person.write(keys) {
                Ok(written) => {
                    keys = &keys[written..];
                    progress = Instant::now();
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(error) => panic!("{error}"),
            }
            assert!(
                progress.elapsed() < PATIENCE,
                "{} bytes are left",
                keys.len()
            );
        }
    }

    fn read(&mut self) {
        let mut buffer = [0; 4096];
        while let Ok(read @ 1..) = self.person.read(&mut buffer) {
            self.screen.extend_from_slice(&buffer[..read]);
        }
    }

    pub fn shows(&self, text: &str) -> bool {
        self.screen
            .windows(text.len())
            .any(|window| window == text.as_bytes())
    }

    /// Waits until the screen shows this.
    pub fn expect(&mut self, text: &str) {
        let start = Instant::now();
        while !self.shows(text) {
            let screen = String::from_utf8_lossy(&self.screen);
            assert!(start.elapsed() < PATIENCE, "no {text:?} in {screen:?}");
            std::thread::sleep(Duration::from_millis(10));
            self.read();
        }
    }

    pub fn wait(&mut self) -> Option<i32> {
        self.wait_within(PATIENCE)
    }

    pub fn wait_within(&mut self, limit: Duration) -> Option<i32> {
        let start = Instant::now();
        loop {
            self.read();
            if let Some(status) = self.child.try_wait().unwrap() {
                self.read();
                return status.code();
            }
            assert!(start.elapsed() < limit, "the program does not end");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn signal(&self, signal: Signal) {
        kill_process(Pid::from_child(&self.child), signal).unwrap();
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn resize(terminal: &OwnedFd, cols: u16, rows: u16) {
    let size = Winsize {
        ws_col: cols,
        ws_row: rows,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    tcsetwinsize(terminal, size).unwrap();
}

/// Greets, and then shows what it got in brackets. `quit` makes it hang up.
fn guest() -> Answer {
    stream(async |mut stream| {
        // A full-screen program that never cleans up.
        let hello = b"\x1b[?1049h\x1b[?25lready".as_slice().into();
        stream.send(StreamChannel::Stdout, hello).await.unwrap();
        while let Ok(Some((StreamChannel::Stdin, data))) = stream.recv().await {
            if data.ends_with(b"quit") {
                break;
            }
            let echo = [b"[", &*data.escape_ascii().to_string().into_bytes(), b"]"].concat();
            let echo = echo.into();
            stream.send(StreamChannel::Stdout, echo).await.unwrap();
        }
        let _ = stream.close().await;
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn the_escape_key_leaves_the_console_and_gives_the_terminal_back() {
    let node = Node::start(|_| guest());
    let mut terminal = Terminal::start(&node, &["vm", "console", "web"]);
    terminal.expect("press Ctrl-] and then . to leave");
    terminal.expect("ready");
    assert!(terminal.is_raw());
    // Neither an interrupt nor a lone dot is for this program.
    terminal.type_in(b"\x03");
    terminal.expect(r"[\x03]");
    terminal.type_in(b".");
    terminal.expect("[.]");
    // Twice is once for the guest.
    terminal.type_in(b"\x1d\x1d");
    terminal.expect(r"[\x1d]");
    terminal.type_in(b"\x1d");
    terminal.type_in(b".");
    assert_eq!(terminal.wait(), Some(0));
    assert!(terminal.is_as_before());
    // The normal screen, with a cursor.
    assert!(terminal.shows("\x1b[?1049l"));
    assert!(terminal.shows("\x1b[?25h"));
    assert!(terminal.shows("left the console of web"));
}

/// Greets, and never reads what is typed.
fn deaf_guest() -> Answer {
    stream(async |mut stream| {
        let hello = b"ready".as_slice().into();
        stream.send(StreamChannel::Stdout, hello).await.unwrap();
        std::future::pending::<()>().await;
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_guest_that_does_not_read_keeps_nobody() {
    let node = Node::start(|_| deaf_guest());
    // More than any buffer on the way holds.
    let paste = vec![b'x'; 2 << 20];
    type Ending = fn(&mut Terminal);
    let endings: [(Ending, i32); 2] = [
        (|terminal| terminal.type_in(b"\x1d."), 0),
        (|terminal| terminal.signal(Signal::TERM), 143),
    ];
    for (end, code) in endings {
        let mut terminal = Terminal::start(&node, &["vm", "console", "web"]);
        terminal.expect("ready");
        terminal.type_in(&paste);
        end(&mut terminal);
        assert_eq!(terminal.wait(), Some(code));
        assert!(terminal.is_as_before(), "after {code}");
        assert!(terminal.shows("the guest did not read its input"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn another_escape_key_can_be_chosen() {
    let node = Node::start(|_| guest());
    let args = ["vm", "console", "web", "--escape", "~"];
    let mut terminal = Terminal::start(&node, &args);
    terminal.expect("ready");
    terminal.type_in(b"\x1d.");
    terminal.expect(r"[\x1d.]");
    terminal.type_in(b"~.");
    assert_eq!(terminal.wait(), Some(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_terminal_comes_back_whatever_ends_the_console() {
    let node = Node::start(|_| guest());
    type Ending = fn(&mut Terminal);
    let endings: [(Ending, i32); 4] = [
        (|terminal| terminal.type_in(b"quit"), 0),
        (|terminal| terminal.signal(Signal::TERM), 143),
        (|terminal| terminal.signal(Signal::HUP), 129),
        (|terminal| terminal.signal(Signal::QUIT), 131),
    ];
    for (end, code) in endings {
        let mut terminal = Terminal::start(&node, &["vm", "console", "web"]);
        terminal.expect("ready");
        end(&mut terminal);
        assert_eq!(terminal.wait(), Some(code));
        assert!(terminal.is_as_before(), "after {code}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_dies_does_not_keep_the_terminal() {
    let node = Node::start(|_| {
        stream(async |mut stream| {
            let hello = b"ready".as_slice().into();
            stream.send(StreamChannel::Stdout, hello).await.unwrap();
            // No goodbye, as when a machine loses its power.
            drop(stream);
        })
    });
    let mut terminal = Terminal::start(&node, &["vm", "console", "web"]);
    let code = terminal.wait();
    assert_ne!(code, Some(0));
    assert!(terminal.is_as_before());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_in_a_terminal_hears_of_its_size() {
    let node = Node::start(|_| {
        stream(async |mut stream| {
            let hello = b"ready".as_slice().into();
            stream.send(StreamChannel::Stdout, hello).await.unwrap();
            while let Ok(Some((channel, data))) = stream.recv().await {
                let resize = (channel == StreamChannel::Control)
                    .then(|| serde_json::from_slice(&data).unwrap());
                if let Some(StreamControl::Resize(size)) = resize {
                    let code = i32::from(size.cols) + i32::from(size.rows);
                    let exited = StreamControl::Exited {
                        code: Some(code),
                        signal: None,
                    };
                    let exited = serde_json::to_vec(&exited).unwrap().into();
                    stream.send(StreamChannel::Control, exited).await.unwrap();
                }
            }
        })
    });
    let args = ["vm", "exec", "--tty", "web", "sh"];
    let mut terminal = Terminal::start(&node, &args);
    terminal.expect("ready");
    let request = node.last("vm.exec").query("request").unwrap().to_owned();
    let request: serde_json::Value = serde_json::from_str(&request).unwrap();
    assert_eq!(
        request["pty"],
        serde_json::json!({ "cols": 100, "rows": 30 })
    );
    resize(&terminal.program, 70, 20);
    // The kernel tells only the foreground group of the session, which a test does not have.
    terminal.signal(Signal::WINCH);
    assert_eq!(terminal.wait(), Some(90));
    assert!(terminal.is_as_before());
}

/// Whoever pastes a line expects it to be taken with Enter, and to be told what the program waits for.
#[tokio::test(flavor = "multi_thread")]
async fn an_invite_is_one_line_at_a_terminal() {
    let (_home, node, _) = listening().await;
    node.ok(INIT).await;
    let invite = ["fleet", "invite", "device", "--user", "ana"];
    let token = node.ok(&invite).await;
    let tablet = away();
    let mut terminal = Terminal::start(&tablet, &["login", "-", "--device", "tablet"]);
    terminal.expect("Paste the invite and press Enter: ");
    terminal.type_in(token.trim().as_bytes());
    terminal.type_in(b"\n");
    assert_eq!(terminal.wait(), Some(0));
    tablet.ok(&["--context", "home", "fleet", "status"]).await;
}
