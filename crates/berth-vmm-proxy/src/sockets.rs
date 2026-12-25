use std::{
    fs, io,
    os::{
        fd::{AsFd, OwnedFd},
        unix::fs::PermissionsExt,
    },
    path::Path,
    time::Duration,
};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use tokio::{
    net::{UnixListener, UnixStream},
    time::{sleep, timeout},
};

const LOOK_AGAIN: Duration = Duration::from_secs(1);
/// For the guest to take what a client sent just before it left.
const LAST_INPUT: Duration = Duration::from_secs(5);

/// Replaces what an earlier proxy left there.
pub fn bind(path: &Path, mode: u32) -> io::Result<UnixListener> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(listener)
}

/// One end for this process, and one to give away.
pub fn stream_pair() -> io::Result<(UnixStream, OwnedFd)> {
    let (ours, theirs) = UnixStream::pair()?;
    Ok((ours, theirs.into_std()?.into()))
}

/// Returns when the other side has closed the socket altogether. The end of what it sends does not
/// say so, because it may still want to read. Once this side has ended its own direction as well, the
/// two cannot be told apart.
pub async fn hung_up(socket: &impl AsFd) {
    loop {
        let mut state = [PollFd::new(socket, PollFlags::empty())];
        let now = Timespec::default();
        match poll(&mut state, Some(&now)) {
            Ok(0) | Err(_) => sleep(LOOK_AGAIN).await,
            Ok(_) => return,
        }
    }
}

/// Returns when a client has left and its input will never end. Whoever carries that input does not
/// notice while the guest takes none.
pub async fn abandoned(client: &impl AsFd, input_ended: impl Future<Output = ()>) {
    hung_up(client).await;
    let _ = timeout(LAST_INPUT, input_ended).await;
}
