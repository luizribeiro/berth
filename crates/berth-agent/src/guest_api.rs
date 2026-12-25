use std::{io, sync::Arc};

use berth_agent_proto::{GUEST_API_PORT, GUEST_HTTP_LIMITS};
use tokio::{
    io::copy_bidirectional_with_sizes,
    net::{UnixListener, UnixStream},
    sync::Semaphore,
    task::spawn_local,
};

use crate::{back_off, vsock::connect_to_host, wire::MAX_WRITE};

/// Carries connections to the host, which decides what they may do. Who may open one is up to the
/// mode of the socket.
pub async fn serve(listener: UnixListener) {
    forward(listener, || connect_to_host(GUEST_API_PORT)).await;
}

async fn forward<F>(listener: UnixListener, connect: impl Fn() -> F)
where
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
        let host = connect();
        spawn_local(async move {
            let _slot = slot;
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

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc, time::Duration};

    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        task::LocalSet,
        time::{sleep, timeout},
    };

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
        let test = async {
            spawn_local(forward(listener, move || {
                let (agent, host) = UnixStream::pair().unwrap();
                connected.borrow_mut().push(host);
                async { Ok(agent) }
            }));
            let most = GUEST_HTTP_LIMITS.max_conns;
            let mut clients = Vec::new();
            for _ in 0..=most {
                clients.push(UnixStream::connect(&path).await.unwrap());
            }
            count(most).await;
            sleep(Duration::from_millis(100)).await;
            assert_eq!(hosts.borrow().len(), most);

            let mut host = hosts.borrow_mut().remove(0);
            clients[0].write_all(b"ping").await.unwrap();
            let mut heard = [0; 4];
            host.read_exact(&mut heard).await.unwrap();
            assert_eq!(&heard, b"ping");
            host.write_all(b"pong").await.unwrap();
            clients[0].read_exact(&mut heard).await.unwrap();
            assert_eq!(&heard, b"pong");

            drop((host, clients.remove(0)));
            count(most).await;
        };
        LocalSet::new().run_until(test).await;
    }
}
