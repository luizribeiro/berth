use std::{
    collections::{BTreeMap, HashSet},
    ffi::OsStr,
    fmt,
    io::BufWriter,
    path::{Path, PathBuf},
    pin::pin,
    str::FromStr,
    time::Duration,
};

use anyhow::{Context as _, anyhow, bail};
use berth_api::{ExecQuery, ProblemCode, StreamChannel, VmPath, ops};
use berth_client::{Client, ClientError, StreamReceiver, StreamSender};
use berth_types::{ExecRequest, Name, StreamControl, VmRef};
use bytes::Bytes;
use tokio::{
    sync::mpsc,
    task::{JoinHandle, spawn_blocking},
};

use super::{
    archive::{Copied, Inlet, Outlet, check_child, pack, unpack},
    starting::{Patience, Wait},
};
use crate::{
    app::App,
    exit::{not_found, usage},
    output,
};

const CHUNK: usize = 64 << 10;
/// Chunks that wait for the slower side.
const QUEUE: usize = 4;
/// Of what a program in the guest says about its work, such as a path or a complaint.
const MAX_WORDS: usize = 16 << 10;

#[derive(Debug, clap::Args)]
pub struct Copy {
    /// What to copy. A path of this machine that has a colon in its name needs `./` in front.
    #[arg(required = true, value_name = "FROM")]
    from: Vec<Place>,
    /// Where to. In a directory that exists, the copy gets the name of the original.
    #[arg(required = true, value_name = "TO")]
    to: Place,
    /// The project of a VM that is given by its name.
    #[arg(long)]
    project: Option<Name>,
    /// Copy as this user of the guest.
    #[arg(long)]
    user: Option<String>,
    #[command(flatten)]
    wait: Wait,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Place {
    Here(PathBuf),
    Guest(VmRef, String),
}

impl FromStr for Place {
    type Err = berth_types::ParseError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.split_once(':') {
            Some((vm, path)) if !vm.contains('/') => Ok(Self::Guest(vm.parse()?, path.to_owned())),
            _ => Ok(Self::Here(text.into())),
        }
    }
}

pub async fn copy(app: &App, options: Copy) -> anyhow::Result<()> {
    let Copy {
        from,
        to,
        project,
        user,
        wait,
    } = options;
    let mut here = Vec::new();
    let mut there = Vec::new();
    for place in from {
        match place {
            Place::Here(path) => here.push(path),
            Place::Guest(vm, path) => there.push((vm, path)),
        }
    }
    let guest = async |vm: &VmRef| {
        anyhow::Ok(Guest {
            client: app.client().await?,
            vm: vm.clone(),
            project: project.clone(),
            user: user.clone(),
            wait: wait.limit(app),
        })
    };
    let one_side = || usage("one side has to be a VM, as VM:PATH, and the other this machine");
    let mut all = Copied::default();
    match to {
        Place::Guest(vm, path) if there.is_empty() => {
            all = guest(&vm).await?.put(here, path).await?;
        }
        Place::Here(target) if here.is_empty() => {
            let is_dir = target.is_dir();
            if !is_dir && (there.len() > 1 || target.as_os_str().as_encoded_bytes().ends_with(b"/"))
            {
                return Err(not_found(format!(
                    "there is no directory {} on this machine",
                    target.display()
                )));
            }
            let targets = if is_dir {
                let names = there.iter().map(|(vm, path)| asked_name(vm, path));
                let names = names.collect::<anyhow::Result<Vec<_>>>()?;
                each_once(&names)?;
                let paths: Vec<_> = names.iter().map(|name| target.join(name)).collect();
                for path in &paths {
                    check_child(path)?;
                }
                paths
            } else {
                vec![target]
            };
            for ((vm, path), target) in there.into_iter().zip(targets) {
                let part = guest(&vm).await?.fetch(&path, target).await?;
                all.files += part.files;
                all.bytes += part.bytes;
                all.left_out += part.left_out;
            }
        }
        _ => return Err(one_side()),
    }
    let files = if all.files == 1 { "file" } else { "files" };
    let (count, size) = (all.files, output::bytes(all.bytes));
    output::note(format!("copied {count} {files}, {size}"));
    if all.left_out > 0 {
        let count = all.left_out;
        output::note(format!(
            "left out {count} that are no files, such as links and devices"
        ));
    }
    Ok(())
}

struct Guest {
    client: Client,
    vm: VmRef,
    project: Option<Name>,
    user: Option<String>,
    /// For how long to wait if the guest is still starting.
    wait: Option<Duration>,
}

/// What a command in the guest left behind.
struct Ended {
    code: Option<i32>,
    said: Vec<u8>,
}

impl Ended {
    fn is_only_about_changes(&self) -> bool {
        let said = String::from_utf8_lossy(&self.said);
        let mut lines = said.lines().peekable();
        lines.peek().is_some() && lines.all(|line| line.ends_with(": file changed as we read it"))
    }
}

impl fmt::Display for Ended {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let said = String::from_utf8_lossy(&self.said);
        let lines: Vec<_> = said.lines().filter(|line| !line.is_empty()).collect();
        match (&lines[..], self.code) {
            ([], Some(code)) => write!(f, "it ended with the exit code {code}"),
            ([], None) => f.write_str("it was killed"),
            (lines, _) => f.write_str(&lines.join("; ")),
        }
    }
}

type Input = mpsc::Receiver<Bytes>;

impl Guest {
    async fn put(&self, sources: Vec<PathBuf>, path: String) -> anyhow::Result<Copied> {
        let is_dir = self.is_dir(&path).await?;
        let (directory, names) = if is_dir {
            let names = sources.iter().map(|source| own_name(source));
            let names = names.collect::<anyhow::Result<Vec<_>>>()?;
            each_once(&names)?;
            (or_here(&path), names)
        } else {
            let path = Path::new(&path);
            let (Some(name), [_]) = (last_name(path), &sources[..]) else {
                let path = path.display();
                return Err(not_found(format!(
                    "there is no directory {path} in {}",
                    self.vm
                )));
            };
            let parent = path.parent().and_then(Path::to_str).unwrap_or_default();
            (or_here(parent), vec![name.to_owned()])
        };
        let sources: Vec<_> = sources.into_iter().zip(names).collect();
        for (source, name) in &sources {
            if source.is_dir() {
                self.check_place(source, Path::new(directory).join(name))
                    .await?;
            }
        }
        let (packed, to_guest) = mpsc::channel(QUEUE);
        let packing =
            spawn_blocking(move || pack(BufWriter::with_capacity(CHUNK, Outlet(packed)), &sources));
        // A directory that is there keeps its rights in busybox only with the first of these, and in GNU
        // tar, which goes by the last one, all of them only with `-p`. What is new gets those that it has
        // here, in busybox as far as the umask of the user allows.
        let rights = ["--no-same-permissions", "-p"];
        let place = ["-o", "-f", "-", "-C", directory];
        let argv = [&["tar", "-x"][..], &rights, &place].concat();
        let ended = self.run(&argv, Some((to_guest, packing)), None).await?;
        let (ended, copied) = ended;
        if ended.code != Some(0) {
            bail!("tar in {} did not take everything: {ended}", self.vm);
        }
        copied.context("nothing was packed")
    }

    /// The guest says what the path leads to, but nothing about where that goes on this machine.
    async fn fetch(&self, path: &str, target: PathBuf) -> anyhow::Result<Copied> {
        let full = self.resolved(path).await?;
        let (parent, name) = (full.parent(), last_name(&full));
        let (Some(parent), Some(name)) = (parent.and_then(Path::to_str), name) else {
            return Err(usage("the whole system of a guest cannot be copied"));
        };
        if full.starts_with("/proc") || full.starts_with("/sys") {
            let full = full.display();
            return Err(usage(format!(
                "{full} is no file that tar can pack, because it only says how large it is while \
                 somebody reads it; `berth vm exec {} -- cat {full}` shows it",
                self.vm
            )));
        }
        let (from_guest, sent) = mpsc::channel(QUEUE);
        let unpacking = {
            let name = name.to_owned();
            let inlet = Inlet {
                source: sent,
                held: Bytes::new(),
            };
            spawn_blocking(move || unpack(inlet, OsStr::new(&name), &target))
        };
        let argv = ["tar", "-c", "-f", "-", "-C", or_here(parent), "--", name];
        let ended = self.run(&argv, None, Some(from_guest)).await;
        let copied = unpacking.await?;
        let (ended, _) = ended?;
        match (ended.code, copied) {
            (Some(0), copied) => copied,
            (None, Err(error)) => Err(error),
            // All of a file that is being written, such as a log, up to where it was when tar came to it.
            (Some(1), Ok(copied)) if ended.is_only_about_changes() => {
                output::note(format!("changed while tar in {} read it: {ended}", self.vm));
                Ok(copied)
            }
            // It can say why there is nothing, or something else that nobody understands.
            (Some(_), Ok(Copied { files: 0, .. })) => Err(self.why_not(path, &ended).await?),
            // What a program says that fails is more than that its archive has no end.
            _ => bail!("tar in {} did not send everything: {ended}", self.vm),
        }
    }

    /// Tar would put a directory in the place of whatever is there. A link may lead to a disk that is
    /// not there now.
    async fn check_place(&self, source: &Path, destination: PathBuf) -> anyhow::Result<()> {
        let mut pending = vec![(source.to_owned(), destination)];
        while let Some((source, destination)) = pending.pop() {
            let path = destination
                .to_str()
                .with_context(|| format!("{} is not a UTF-8 path", destination.display()))?;
            if !self.is_dir(path).await? {
                if self.is("-e", path).await? || self.is("-L", path).await? {
                    bail!(
                        "{path} in {} is no directory, and a directory cannot take its place",
                        self.vm
                    );
                }
                // Nothing below a new directory can be in the way.
                continue;
            }
            let mut children = tokio::fs::read_dir(&source)
                .await
                .with_context(|| source.display().to_string())?;
            while let Some(child) = children.next_entry().await? {
                if child.file_type().await?.is_dir() {
                    pending.push((child.path(), destination.join(child.file_name())));
                }
            }
        }
        Ok(())
    }

    async fn is_dir(&self, path: &str) -> anyhow::Result<bool> {
        self.is("-d", path).await
    }

    async fn is(&self, what: &str, path: &str) -> anyhow::Result<bool> {
        let (ended, _) = self.run(&["test", what, or_here(path)], None, None).await?;
        match ended.code {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => bail!("cannot look at {path} in {}: {ended}", self.vm),
        }
    }

    /// Without links, because tar would pack a link and not what is behind it.
    async fn resolved(&self, path: &str) -> anyhow::Result<PathBuf> {
        let (words, mut told) = mpsc::channel::<Bytes>(QUEUE);
        let argv = ["readlink", "-f", "--", or_here(path)];
        let listen = async {
            let mut full = Vec::new();
            while let Some(part) = told.recv().await {
                full.extend_from_slice(&part);
                full.truncate(MAX_WORDS);
            }
            full
        };
        let (ended, full) = tokio::join!(self.run(&argv, None, Some(words)), listen);
        let (ended, _) = ended?;
        let full = String::from_utf8(full).unwrap_or_default();
        let full = full.strip_suffix('\n').unwrap_or_default();
        if ended.code != Some(0) || !full.starts_with('/') {
            return Err(self.why_not(path, &ended).await?);
        }
        Ok(full.into())
    }

    /// What to say of a path that a program could do nothing with. It can be there, where this user
    /// may not look.
    async fn why_not(&self, path: &str, ended: &Ended) -> anyhow::Result<anyhow::Error> {
        let vm = &self.vm;
        let look = ["ls", "-d", "--", or_here(path)];
        let (looked, _) = self.run(&look, None, None).await?;
        Ok(match looked.code {
            Some(0) => anyhow!("cannot read {path} in {vm}: {ended}"),
            _ if looked.to_string().contains("No such file") => {
                not_found(format!("there is no {path} in {vm}"))
            }
            _ => anyhow!("cannot read {path} in {vm}: {looked}"),
        })
    }

    /// Runs a program with what is packed for it as its input, and hands over its output.
    async fn run(
        &self,
        argv: &[&str],
        input: Option<(Input, JoinHandle<anyhow::Result<Copied>>)>,
        output: Option<mpsc::Sender<Bytes>>,
    ) -> anyhow::Result<(Ended, Option<Copied>)> {
        // What it says is looked at here.
        let mut env = BTreeMap::from([("LC_ALL".into(), "C".into())]);
        if input.is_some() {
            // Only GNU tar reads this, and only GNU tar would put a directory in the place of a link to
            // one. What becomes of the rights of a directory takes options in `put` as well.
            let options = "--keep-directory-symlink --no-overwrite-dir";
            env.insert("TAR_OPTIONS".into(), options.into());
        }
        let request = ExecRequest {
            argv: argv.iter().map(|&word| word.to_owned()).collect(),
            env,
            cwd: None,
            user: self.user.clone(),
            pty: None,
        };
        let query = ExecQuery {
            project: self.project.clone(),
            request: serde_json::to_string(&request)?,
        };
        let path = VmPath {
            vm: self.vm.clone(),
        };
        let mut patience = Patience::new(self.wait);
        let stream = loop {
            let stream = self
                .client
                .stream(&ops::VM_EXEC, path.clone(), query.clone());
            match stream.await {
                Ok(stream) => break stream,
                Err(error) => patience
                    .forgives(error)
                    .await
                    .map_err(|error| self.explained(argv, error))?,
            }
        };
        let (sender, receiver) = stream.split();
        let mut feeding = pin!(feed(sender, input));
        let mut listening = pin!(listen(receiver, output));
        let mut fed = None;
        loop {
            tokio::select! {
                biased;
                ended = &mut listening => {
                    let ended = ended.context("the copy was cut off")?;
                    // A program can be done before it was told that there is no more.
                    if fed.is_none() && ended.code == Some(0) {
                        fed = Some(feeding.await?);
                    }
                    return Ok((ended, fed.unwrap_or_default()));
                }
                done = &mut feeding, if fed.is_none() => fed = Some(done?),
            }
        }
    }

    fn explained(&self, argv: &[&str], error: ClientError) -> anyhow::Error {
        let program = argv.first().copied().unwrap_or_default();
        let code = error.problem().map(|problem| problem.code);
        match (code, error.problem()) {
            (Some(ProblemCode::AgentUnavailable), Some(problem)) => {
                let vm = &self.vm;
                let mut problem = problem.clone();
                let hints = [
                    problem.hint.take(),
                    Some(format!(
                        "scp copies without an agent if `berth vm ssh` gets in: scp -o \
                         ProxyCommand='berth vm connect --stdio {vm} 22' FILE USER@{vm}:"
                    )),
                ];
                problem.hint = Some(hints.into_iter().flatten().collect::<Vec<_>>().join("; "));
                ClientError::from(problem).into()
            }
            (Some(ProblemCode::GuestNotFound), _) => {
                let user = self.user.as_ref().map(|user| format!(" as {user}"));
                let user = user.unwrap_or_default();
                anyhow::Error::from(error).context(format!(
                    "the guest cannot run `{program}`{user}, which copying takes"
                ))
            }
            _ => error.into(),
        }
    }
}

/// Ends the input only if all of it was packed, so that the guest never takes a part for the whole.
async fn feed(
    mut sender: StreamSender,
    input: Option<(Input, JoinHandle<anyhow::Result<Copied>>)>,
) -> anyhow::Result<Option<Copied>> {
    let mut copied = None;
    if let Some((mut packed, packing)) = input {
        while let Some(data) = packed.recv().await {
            if sender.send(StreamChannel::Stdin, data).await.is_err() {
                // Whoever listens finds out why.
                break;
            }
        }
        drop(packed);
        copied = Some(packing.await??);
    }
    let end = serde_json::to_vec(&StreamControl::StdinEof)?;
    let _ = sender.send(StreamChannel::Control, end.into()).await;
    Ok(copied)
}

async fn listen(
    mut receiver: StreamReceiver,
    output: Option<mpsc::Sender<Bytes>>,
) -> anyhow::Result<Ended> {
    let mut said = Vec::new();
    loop {
        let message = receiver.recv().await.map_err(ClientError::from)?;
        let Some((channel, data)) = message else {
            return Err(ClientError::UnknownOutcome.into());
        };
        match channel {
            StreamChannel::Stdout => {
                if let Some(output) = &output
                    && output.send(data).await.is_err()
                {
                    // Whoever took it knows why it is enough.
                    return Ok(Ended { code: None, said });
                }
            }
            StreamChannel::Stderr => {
                said.extend_from_slice(&data);
                said.truncate(MAX_WORDS);
            }
            StreamChannel::Control => {
                if let Ok(StreamControl::Exited { code, .. }) = serde_json::from_slice(&data) {
                    return Ok(Ended { code, said });
                }
            }
            StreamChannel::Stdin => {}
        }
    }
}

fn or_here(path: &str) -> &str {
    if path.is_empty() { "." } else { path }
}

/// `None` for a path that names a directory only by where it is, such as `..` or `srv/`.
fn last_name(path: &Path) -> Option<&str> {
    if path.as_os_str().as_encoded_bytes().ends_with(b"/") {
        return None;
    }
    path.file_name()?.to_str()
}

/// What the copy of a path of the guest is called in a directory of this machine. Only whoever types
/// the path decides that: a guest that did could choose which file the copy replaces.
fn asked_name(vm: &VmRef, path: &str) -> anyhow::Result<String> {
    let name = Path::new(path).file_name().and_then(OsStr::to_str);
    name.map(str::to_owned).ok_or_else(|| {
        usage(format!(
            "{vm}:{path} does not say what the copy is called here; give its new name too, as in \
             DIRECTORY/NAME"
        ))
    })
}

/// The second of two copies would take the place of the first.
fn each_once(names: &[String]) -> anyhow::Result<()> {
    let mut known = HashSet::new();
    match names.iter().find(|name| !known.insert(*name)) {
        Some(name) => Err(usage(format!(
            "two of them are called {name}, and only one can have that name there"
        ))),
        None => Ok(()),
    }
}

/// What the copy of a path of this machine is called.
fn own_name(path: &Path) -> anyhow::Result<String> {
    let full;
    let mut name = path.file_name();
    if name.is_none() {
        full = path.canonicalize();
        let full = full
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{}: {error}", path.display()))?;
        name = full.file_name();
    }
    let name = name.and_then(OsStr::to_str);
    let name = name.with_context(|| format!("{} has no name", path.display()))?;
    Ok(name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_colon_tells_a_guest_from_this_machine() {
        let place = |text: &str| text.parse::<Place>();
        let guest = |vm: &str, path: &str| Place::Guest(vm.parse().unwrap(), path.to_owned());
        assert_eq!(place("web:/srv/a:b").unwrap(), guest("web", "/srv/a:b"));
        assert_eq!(place("web:").unwrap(), guest("web", ""));
        for here in ["site", "./a:b", "/srv/a:b", ".."] {
            assert_eq!(place(here).unwrap(), Place::Here(here.into()));
        }
        assert!(place(":/srv").is_err());
    }

    #[test]
    fn a_copy_is_called_like_the_original() {
        for (path, name) in [("/srv/site", Some("site")), ("srv/", None), ("..", None)] {
            assert_eq!(last_name(Path::new(path)), name, "{path}");
        }
        assert_eq!(own_name(Path::new("srv/site/")).unwrap(), "site");
        let here = std::env::current_dir().unwrap();
        let here = here.file_name().and_then(OsStr::to_str);
        assert_eq!(own_name(Path::new(".")).ok().as_deref(), here);
        assert!(own_name(Path::new("/")).is_err());
    }
}
