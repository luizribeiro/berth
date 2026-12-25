use std::{
    convert::Infallible,
    ffi::CString,
    future::pending,
    io,
    os::{
        fd::{AsFd, OwnedFd},
        unix::process::ExitStatusExt,
    },
    path::Path,
    process::Stdio,
    time::{Duration, Instant},
};

use berth_agent_proto::{
    AgentError, AgentErrorCode, ExecRequest, FrameKind, PtySize, StreamControl, encode,
    encode_message,
};
use nix::unistd::{Gid, Uid, User, getgrouplist};
use rustix::{
    pipe::fcntl_getpipe_size,
    process::{Pid, Signal, chdir, ioctl_tiocsctty, kill_process_group, setsid},
    pty::{OpenptFlags, ioctl_tiocgptpeer, openpt, unlockpt},
    stdio::stdin,
    termios::{Winsize, tcsetwinsize},
    thread::{set_thread_groups, set_thread_res_gid, set_thread_res_uid},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    net::unix::{OwnedWriteHalf, pipe},
    process::{Child, ChildStdin, Command},
    select,
    sync::{mpsc, watch},
    task::{spawn_blocking, spawn_local},
    time::{sleep, timeout},
    try_join,
};

use crate::{
    accounts,
    wire::{CHUNK, Frames, agent_error, invalid, io_error, send, write},
};

/// Output waiting for the host, and input waiting for the command, in frames.
const QUEUE: usize = 4;
/// Looking up a user and going to a directory can take forever, as on a network file system whose
/// server is gone.
const START_TIME: Duration = Duration::from_secs(30);
/// For the last words of processes that a command left behind. Its own output needs no waiting.
const DRAIN_TIME: Duration = Duration::from_millis(500);
/// More than Linux keeps of a terminal's output, which are two buffers of 4 and 8 KiB.
const TERMINAL_HOLDS: usize = 16 << 10;
/// Between SIGHUP and SIGKILL when the host is gone.
const HANGUP_TIME: Duration = Duration::from_secs(5);
/// `VEOF` of a new terminal.
const END_OF_INPUT: u8 = 4;

/// The directories of NixOS and of other distributions, whichever this guest has.
const PATH: &str = "/run/wrappers/bin:/run/current-system/sw/bin:/usr/local/sbin:/usr/local/bin:\
                    /usr/sbin:/usr/bin:/sbin:/bin";

trait Output: AsyncRead + AsFd + Send + Unpin {}

impl<T: AsyncRead + AsFd + Send + Unpin> Output for T {}

pub struct Process {
    child: Child,
    group: Pid,
    input: Input,
    outputs: Vec<(FrameKind, Box<dyn Output>)>,
    terminal: Option<OwnedFd>,
}

impl Process {
    pub async fn start(request: ExecRequest) -> Result<Self, AgentError> {
        aside(START_TIME, move || Self::start_now(&request)).await
    }

    fn start_now(request: &ExecRequest) -> Result<Self, AgentError> {
        let Some((program, arguments)) = request.argv.split_first() else {
            return Err(agent_error(AgentErrorCode::Invalid, "no command given"));
        };
        let account = Account::find(request.user.as_deref())?;
        let directory = match &request.cwd {
            Some(directory) => directory,
            None if Path::new(&account.home).is_dir() => &account.home,
            None => "/",
        };
        let mut command = Command::new(program);
        command
            .args(arguments)
            .env_clear()
            .envs(account.environment())
            .envs(request.pty.map(|_| ("TERM", "xterm-256color")))
            .envs(&request.env)
            .kill_on_drop(true);
        let terminal = request
            .pty
            .map(|size| open_terminal(size, &account, &mut command))
            .transpose()
            .map_err(|error| io_error("cannot open a terminal", &error))?;
        if terminal.is_none() {
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
        }
        prepare_child(
            &mut command,
            account.switch.clone(),
            directory,
            terminal.is_some(),
        )?;
        let started = command.spawn().and_then(|child| {
            // Until here it holds copies of the terminal, which would then never report its end.
            drop(command);
            Self::new(child, terminal)
        });
        started.map_err(|error| io_error(&format!("cannot run {program} in {directory}"), &error))
    }

    fn new(mut child: Child, terminal: Option<OwnedFd>) -> io::Result<Self> {
        let group = child
            .id()
            .and_then(|id| Pid::from_raw(id.try_into().ok()?))
            .ok_or(io::ErrorKind::NotFound)?;
        let mut outputs: Vec<(FrameKind, Box<dyn Output>)> = Vec::new();
        let input = if let Some(terminal) = &terminal {
            let output = pipe::Receiver::from_owned_fd_unchecked(terminal.try_clone()?)?;
            outputs.push((FrameKind::Stdout, Box::new(output)));
            Input::Terminal {
                keys: pipe::Sender::from_owned_fd_unchecked(terminal.try_clone()?)?,
                in_line: false,
            }
        } else {
            let (Some(input), Some(output), Some(errors)) =
                (child.stdin.take(), child.stdout.take(), child.stderr.take())
            else {
                return Err(io::ErrorKind::BrokenPipe.into());
            };
            outputs.push((FrameKind::Stdout, Box::new(output)));
            outputs.push((FrameKind::Stderr, Box::new(errors)));
            Input::Pipe(input)
        };
        Ok(Self {
            child,
            group,
            input,
            outputs,
            terminal,
        })
    }

    /// Until the command has ended and the host has all of its output. If the host hangs up first,
    /// the command and what it started are told so and then killed.
    pub async fn run(self, frames: &mut Frames, writer: &mut OwnedWriteHalf) -> io::Result<()> {
        let Self {
            mut child,
            group,
            input,
            outputs,
            terminal,
        } = self;
        let started = StreamControl::Started {
            pid: group.as_raw_pid().unsigned_abs(),
        };
        send(writer, &started).await?;

        let (to_host, mut output) = mpsc::channel::<Vec<u8>>(QUEUE);
        let (to_command, commands_input) = mpsc::channel(QUEUE);
        let (ended, has_ended) = watch::channel(false);
        let pumps: Vec<_> = outputs
            .into_iter()
            .map(|(kind, source)| {
                spawn_local(pump(kind, source, to_host.clone(), has_ended.clone()))
            })
            .collect();
        let send_output = async {
            while let Some(frame) = output.recv().await {
                write(writer, &frame).await?;
            }
            Ok(())
        };
        let supervise = async {
            let to_host = to_host;
            let status = select! {
                status = child.wait() => status?,
                gone = listen(frames, &to_command, group, terminal.as_ref()) => return Err(gone),
                never = feed(input, commands_input) => match never {},
            };
            ended.send_replace(true);
            for pump in pumps {
                let _ = pump.await;
            }
            let exited = StreamControl::Exited {
                code: status.code(),
                signal: status.signal(),
            };
            // Fails only if sending output failed, which is then the error.
            let _ = to_host
                .send(encode_message(&exited).map_err(invalid)?)
                .await;
            Ok(())
        };
        let done = try_join!(send_output, supervise);
        if done.is_err() {
            hang_up(&mut child, group).await?;
        }
        done.map(drop)
    }
}

/// Runs `work` on a thread of its own, because the agent has only one for everything else.
async fn aside<T: Send + 'static>(
    limit: Duration,
    work: impl FnOnce() -> Result<T, AgentError> + Send + 'static,
) -> Result<T, AgentError> {
    match timeout(limit, spawn_blocking(work)).await {
        Ok(Ok(done)) => done,
        Ok(Err(error)) => Err(agent_error(AgentErrorCode::Failed, error.to_string())),
        Err(_) => Err(agent_error(
            AgentErrorCode::Failed,
            format!("the command did not start within {limit:?}"),
        )),
    }
}

/// Ends when everyone who has the output closed it, or when the command has ended and all that it
/// wrote is on its way. Processes that it left behind may go on writing forever.
async fn pump(
    kind: FrameKind,
    mut source: Box<dyn Output>,
    to_host: mpsc::Sender<Vec<u8>>,
    mut ended: watch::Receiver<bool>,
) {
    let mut buffer = vec![0; CHUNK];
    let forward = async |data: &[u8]| match encode(kind, data) {
        Ok(frame) => to_host.send(frame).await.is_ok(),
        Err(_) => false,
    };
    loop {
        let read = select! {
            biased;
            _ = ended.wait_for(|ended| *ended) => break,
            read = source.read(&mut buffer) => read,
        };
        // A terminal reports its end as an error.
        let Ok(count @ 1..) = read else { return };
        if !forward(&buffer[..count]).await {
            return;
        }
    }
    // The command's own output is among what is held now. The time does not run while the host is
    // slow to take it.
    let mut held = fcntl_getpipe_size(&source).unwrap_or(TERMINAL_HOLDS);
    let mut patience = DRAIN_TIME;
    while held > 0 {
        let most = held.min(buffer.len());
        let since = Instant::now();
        let read = timeout(patience, source.read(&mut buffer[..most])).await;
        patience = patience.saturating_sub(since.elapsed());
        let Ok(Ok(count @ 1..)) = read else { return };
        if !forward(&buffer[..count]).await {
            return;
        }
        held -= count;
    }
}

/// `None` is the end of the input.
type ToCommand = mpsc::Sender<Option<Vec<u8>>>;

/// Does what the host says until it hangs up.
async fn listen(
    frames: &mut Frames,
    to_command: &ToCommand,
    group: Pid,
    terminal: Option<&OwnedFd>,
) -> io::Error {
    loop {
        let frame = match frames.next().await {
            Ok(Some(frame)) => frame,
            Ok(None) => return hung_up(),
            Err(error) => return error,
        };
        let input = match frame.kind {
            FrameKind::Stdin => Some(frame.payload),
            FrameKind::Json => match frame.message() {
                Ok(StreamControl::StdinEof) => None,
                Ok(StreamControl::Resize(size)) => {
                    if let Some(terminal) = terminal {
                        let _ = resize(terminal, size);
                    }
                    continue;
                }
                Ok(StreamControl::Signal(signal)) => {
                    if let Some(signal) = Signal::from_named_raw(signal) {
                        let _ = kill_process_group(group, signal);
                    }
                    continue;
                }
                _ => continue,
            },
            FrameKind::Stdout | FrameKind::Stderr => continue,
        };
        if !deliver(to_command, input, frames).await {
            return hung_up();
        }
    }
}

fn hung_up() -> io::Error {
    io::Error::new(
        io::ErrorKind::ConnectionAborted,
        "the host hung up while the command ran",
    )
}

/// While a command does not read its input, nothing reads what the host sends either, so this
/// looks for the end of the connection itself.
async fn deliver(to_command: &ToCommand, input: Option<Vec<u8>>, frames: &Frames) -> bool {
    select! {
        sent = to_command.send(input) => sent.is_ok(),
        () = frames.closed() => false,
    }
}

enum Input {
    Pipe(ChildStdin),
    Terminal {
        keys: pipe::Sender,
        /// The terminal still holds back the start of a line.
        in_line: bool,
    },
}

impl Input {
    async fn write(&mut self, data: &[u8]) -> io::Result<()> {
        match self {
            Self::Pipe(pipe) => pipe.write_all(data).await,
            Self::Terminal { keys, in_line } => {
                if let Some(last) = data.last() {
                    *in_line = !matches!(last, b'\n' | b'\r');
                }
                keys.write_all(data).await
            }
        }
    }

    async fn end(self) {
        if let Self::Terminal { mut keys, in_line } = self {
            // Within a line the first one only hands the line over.
            let end: &[u8] = if in_line {
                &[END_OF_INPUT; 2]
            } else {
                &[END_OF_INPUT]
            };
            let _ = keys.write_all(end).await;
        }
    }
}

async fn feed(mut input: Input, mut queue: mpsc::Receiver<Option<Vec<u8>>>) -> Infallible {
    while let Some(Some(data)) = queue.recv().await {
        if input.write(&data).await.is_err() {
            break;
        }
    }
    input.end().await;
    while queue.recv().await.is_some() {}
    pending().await
}

async fn hang_up(child: &mut Child, group: Pid) -> io::Result<()> {
    if child.try_wait()?.is_some() {
        // Its number may belong to someone else by now.
        return Ok(());
    }
    let _ = kill_process_group(group, Signal::HUP);
    // Children may outlive the command itself. As long as nobody has asked how it ended, the number
    // of the group stays its own.
    sleep(HANGUP_TIME).await;
    let _ = kill_process_group(group, Signal::KILL);
    child.wait().await?;
    Ok(())
}

/// Returns the side that shows the screen and takes the keys.
fn open_terminal(size: PtySize, account: &Account, command: &mut Command) -> io::Result<OwnedFd> {
    let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC;
    let terminal = openpt(flags)?;
    unlockpt(&terminal)?;
    resize(&terminal, size)?;
    rustix::io::ioctl_fionbio(&terminal, true)?;
    let user_side = ioctl_tiocgptpeer(&terminal, flags)?;
    if let Some(switch) = &account.switch {
        rustix::fs::fchown(&user_side, Some(switch.user), None)?;
    }
    command
        .stdin(user_side.try_clone()?)
        .stdout(user_side.try_clone()?)
        .stderr(user_side);
    Ok(terminal)
}

fn resize(terminal: &OwnedFd, size: PtySize) -> io::Result<()> {
    let size = Winsize {
        ws_col: size.cols,
        ws_row: size.rows,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    Ok(tcsetwinsize(terminal, size)?)
}

/// Makes the child a session of its own and the right user in the right directory.
#[allow(unsafe_code)]
fn prepare_child(
    command: &mut Command,
    switch: Option<Switch>,
    directory: &str,
    has_terminal: bool,
) -> Result<(), AgentError> {
    let directory = CString::new(directory)
        .map_err(|_| agent_error(AgentErrorCode::Invalid, "the directory has a NUL byte"))?;
    let prepare = move || {
        setsid()?;
        if has_terminal {
            ioctl_tiocsctty(stdin())?;
        }
        if let Some(switch) = &switch {
            set_thread_groups(&switch.groups)?;
            set_thread_res_gid(switch.group, switch.group, switch.group)?;
            set_thread_res_uid(switch.user, switch.user, switch.user)?;
        }
        // As the user, who may not be allowed to go there.
        Ok(chdir(&directory)?)
    };
    // SAFETY: the closure only makes system calls, on values that were allocated before the fork.
    unsafe { command.pre_exec(prepare) };
    Ok(())
}

struct Account {
    name: String,
    home: String,
    shell: String,
    /// `None` for the user that the agent itself runs as.
    switch: Option<Switch>,
}

#[derive(Clone)]
struct Switch {
    user: rustix::process::Uid,
    group: rustix::process::Gid,
    groups: Vec<rustix::process::Gid>,
}

impl Account {
    fn find(name: Option<&str>) -> Result<Self, AgentError> {
        let me = Uid::effective();
        let user = match name {
            Some(name) => accounts::find(name)?,
            None => match User::from_uid(me).map_err(accounts::lookup_failed)? {
                Some(user) => user,
                None => {
                    return Ok(Self {
                        name: me.to_string(),
                        home: "/".into(),
                        shell: "/bin/sh".into(),
                        switch: None,
                    });
                }
            },
        };
        let switch = (user.uid != me)
            .then(|| Switch::to(&user))
            .transpose()
            .map_err(accounts::lookup_failed)?;
        Ok(Self {
            home: user.dir.to_string_lossy().into(),
            shell: user.shell.to_string_lossy().into(),
            name: user.name,
            switch,
        })
    }

    fn environment(&self) -> [(&str, String); 5] {
        let path = format!("{PATH}:/etc/profiles/per-user/{}/bin", self.name);
        [
            ("PATH", path),
            ("HOME", self.home.clone()),
            ("USER", self.name.clone()),
            ("LOGNAME", self.name.clone()),
            ("SHELL", self.shell.clone()),
        ]
    }
}

impl Switch {
    fn to(user: &User) -> io::Result<Self> {
        let name = CString::new(user.name.as_str())?;
        let groups = getgrouplist(&name, user.gid)?;
        let gid = |gid: Gid| rustix::process::Gid::from_raw(gid.as_raw());
        Ok(Self {
            user: rustix::process::Uid::from_raw(user.uid.as_raw()),
            group: gid(user.gid),
            groups: groups.into_iter().map(gid).collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn a_start_that_hangs_is_given_up_and_holds_up_nobody() {
        let hang = || {
            std::thread::sleep(Duration::from_millis(500));
            Ok(())
        };
        let mut others = 0;
        let other_work = async {
            loop {
                sleep(Duration::from_millis(1)).await;
                others += 1;
            }
        };
        let error = select! {
            biased;
            never = other_work => never,
            started = aside(Duration::from_millis(100), hang) => started.unwrap_err(),
        };
        assert_eq!(error.code, AgentErrorCode::Failed);
        assert!(others > 0);
        assert_eq!(aside(HANGUP_TIME, || Ok(7)).await, Ok(7));
    }
}
