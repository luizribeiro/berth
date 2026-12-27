//! The first stream of a connection. The dialer sends a length and its hello, or a length of zero
//! when the roster has its endpoint key. The listener answers with one byte, or closes the
//! connection and says why.

use std::{io, time::Duration};

use berth_auth::{Signed, SignedPayload};
use berth_fleet_core::{Admitted, HelloAudience, PeerHello};
use berth_transport::{DialError, PeerAdmission, Visit};
use iroh::endpoint::Connection;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::timeout,
};

use crate::REFUSED;

const WELCOME: u8 = 1;

/// A signature and a key are added to the payload.
const MAX_LEN: usize = PeerHello::MAX_LEN + 256;

/// Longer than the slowest round trips, and short enough that a silent stranger is soon gone.
const PATIENCE: Duration = Duration::from_secs(5);

pub(crate) async fn introduce(
    connection: &Connection,
    hello: Option<&Signed<PeerHello>>,
) -> Result<(), DialError> {
    let exchange = async {
        let (mut send, mut receive) = connection.open_bi().await?;
        let hello = match hello {
            Some(hello) => postcard::to_stdvec(hello).map_err(io::Error::other)?,
            None => Vec::new(),
        };
        let length = u32::try_from(hello.len()).map_err(io::Error::other)?;
        send.write_all(&length.to_be_bytes()).await?;
        send.write_all(&hello).await?;
        send.shutdown().await?;
        receive.read_u8().await
    };
    match exchange.await {
        Ok(WELCOME) => Ok(()),
        Ok(other) => Err(DialError::Unreachable(format!(
            "it answered the greeting with {other}; does it run another version of berth?"
        ))),
        Err(error) => Err(match connection.close_reason() {
            Some(reason) => crate::dial::closed(&reason),
            None => error.into(),
        }),
    }
}

/// Whom the connection belongs to. If the peer may not enter, it has been told why, and the
/// connection is closed.
pub(crate) async fn receive(
    connection: &Connection,
    me: &[u8; 32],
    admission: &dyn PeerAdmission,
) -> Result<Visit, String> {
    let key = *connection.remote_id().as_bytes();
    let mut streams = None;
    let exchange = async {
        let accepted = connection.accept_bi().await.map_err(|e| e.to_string())?;
        let (send, receive) = streams.insert(accepted);
        let length = receive.read_u32().await.map_err(|e| e.to_string())?;
        let visit = match usize::try_from(length) {
            Ok(length) if length <= MAX_LEN => {
                let mut bytes = vec![0; length];
                receive
                    .read_exact(&mut bytes)
                    .await
                    .map_err(|e| e.to_string())?;
                decide(&bytes, &key, me, admission)?
            }
            _ => return Err("this is not a greeting of berth".into()),
        };
        send.write_u8(WELCOME).await.map_err(|e| e.to_string())?;
        Ok(visit)
    };
    let greeting: Result<_, String> = timeout(PATIENCE, exchange)
        .await
        .unwrap_or_else(|_| Err("no greeting in time".into()));
    if let Err(reason) = &greeting {
        // Dropping the streams ends them, and a peer that hears of the end first never asks why.
        connection.close(REFUSED, reason.as_bytes());
    }
    greeting
}

fn decide(
    bytes: &[u8],
    key: &[u8; 32],
    me: &[u8; 32],
    admission: &dyn PeerAdmission,
) -> Result<Visit, String> {
    let hello: Option<Signed<PeerHello>> = match bytes {
        [] => None,
        _ => match postcard::take_from_bytes(bytes) {
            Ok((hello, [])) => Some(hello),
            _ => return Err("the greeting is malformed".into()),
        },
    };
    // The roster may change under the transport, for example when this node joins another fleet.
    let Some(Admitted::Node(me)) = admission.node(me) else {
        return Err("this node is not a member of a fleet".into());
    };
    Visit::admit(admission, key, hello.as_ref(), &HelloAudience::Node(me))
}
