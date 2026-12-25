use std::{io, sync::Arc, time::Duration};

use berth_agent_proto::{ApiKey, GUEST_API_PORT, GUEST_HTTP_LIMITS};
use tokio::{
    io::{AsyncWriteExt, copy_bidirectional_with_sizes},
    net::{UnixListener, UnixStream},
    sync::{Semaphore, watch},
    task::spawn_local,
    time::timeout,
};

use crate::{back_off, vsock::connect_to_host, wire::MAX_WRITE};

/// For the host to say hello, which it does soon after the agent has started.
const KEY_TIME: Duration = Duration::from_secs(10);

/// Carries connections to the host, which decides what they may do. Who may open one is up to the
/// mode of the socket, because the host takes none without the key.
pub async fn serve(listener: UnixListener, key: watch::Receiver<Option<ApiKey>>) {
    forward(listener, key, || connect_to_host(GUEST_API_PORT)).await;
}

async fn forward<F>(
    listener: UnixListener,
    key: watch::Receiver<Option<ApiKey>>,
    connect: impl Fn() -> F + Clone + 'static,
) where
    F: Future<Output = io::Result<UnixStream>> + 'static,
{
    // The host accepts no more than this, and a local user must not exhaust the agent.
    let slots = Arc::new(Semaphore::new(GUEST_HTTP_LIMITS.max_conns));
    loop {
        let Ok(slot) = slots.clone().acquire_owned().await else {
            return;
        };
        let mut client = match listener.accept().await {
            Ok((client, _)) => client,
            Err(error) => {
                back_off("guest API", &error).await;
                continue;
            }
        };
        let (key, connect) = (key.clone(), connect.clone());
        spawn_local(async move {
            let _slot = slot;
            let Some(key) = wait_for_key(key).await else {
                return eprintln!("the host has not said hello, so its API cannot be used");
            };
            let host = async {
                let mut host = connect().await?;
                host.write_all(key.as_bytes()).await?;
                io::Result::Ok(host)
            };
            match host.await {
                // How the connection ends is between the client and the host.
                Ok(mut host) => drop(
                    copy_bidirectional_with_sizes(&mut client, &mut host, MAX_WRITE, MAX_WRITE)
                        .await,
                ),
                Err(error) => eprintln!("the host's API does not answer: {error}"),
            }
        });
    }
}

async fn wait_for_key(mut key: watch::Receiver<Option<ApiKey>>) -> Option<ApiKey> {
    let key = timeout(KEY_TIME, key.wait_for(Option::is_some)).await;
    key.ok()?.ok()?.clone()
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use tokio::{io::AsyncReadExt, task::LocalSet, time::sleep};

    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn connections_are_carried_and_only_so_many_at_once() {
        const PATIENCE: Duration = Duration::from_secs(30);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sock");
        let listener = UnixListener::bind(&path).unwrap();
        let hosts = Rc::new(RefCell::new(Vec::new()));
        let connected = hosts.clone();
        let count = async |count| {
            let reached = async {
                while hosts.borrow().len() < count {
                    sleep(Duration::from_millis(5)).await;
                }
            };
            timeout(PATIENCE, reached).await.unwrap();
        };
        let (key, keys) = watch::channel(None);
        let test = async {
            spawn_local(forward(listener, keys, move || {
                let (agent, host) = UnixStream::pair().unwrap();
                connected.borrow_mut().push(host);
                async { Ok(agent) }
            }));
            let most = GUEST_HTTP_LIMITS.max_conns;
            let mut clients = vec![UnixStream::connect(&path).await.unwrap()];
            sleep(Duration::from_millis(100)).await;
            assert_eq!(hosts.borrow().len(), 0, "the host has not told the key");
            key.send_replace(Some(ApiKey::new([1; ApiKey::LEN])));
            count(1).await;
            for _ in 0..most {
                clients.push(UnixStream::connect(&path).await.unwrap());
            }
            count(most).await;
            sleep(Duration::from_millis(100)).await;
            assert_eq!(hosts.borrow().len(), most);

            let mut host = hosts.borrow_mut().remove(0);
            clients[0].write_all(b"ping").await.unwrap();
            let mut said = [0; ApiKey::LEN];
            host.read_exact(&mut said).await.unwrap();
            assert_eq!(said, [1; ApiKey::LEN]);
            let mut heard = [0; 4];
            host.read_exact(&mut heard).await.unwrap();
            assert_eq!(&heard, b"ping");
            host.write_all(b"pong").await.unwrap();
            clients[0].read_exact(&mut heard).await.unwrap();
            assert_eq!(&heard, b"pong");

            // The agent has greeted a host again, and what waits uses the new key.
            key.send_replace(Some(ApiKey::new([2; ApiKey::LEN])));
            drop((host, clients.remove(0)));
            count(most).await;
            let mut last = hosts.borrow_mut().pop().unwrap();
            timeout(PATIENCE, last.read_exact(&mut said))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(said, [2; ApiKey::LEN]);
        };
        LocalSet::new().run_until(test).await;
    }
}
