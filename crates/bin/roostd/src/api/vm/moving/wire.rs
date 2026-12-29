use std::time::Duration;

use bytes::Bytes;
use roost_api::{MAX_JSON_BODY, Problem, ProblemCode, StreamChannel};
use roost_service::{
    Deps,
    transfer::{self, Volumes},
};
use roost_transport::{ApiStream, MAX_DATA};
use roost_types::Blake3;
use serde::{Serialize, de::DeserializeOwned};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, duplex},
    time::timeout,
};

use super::invalid;

// The first document includes the request proof, the VM definition and its signed history.
const LIMIT: usize = MAX_JSON_BODY * 8;
const IDLE: Duration = Duration::from_secs(180);

fn lost(error: impl std::fmt::Display) -> Problem {
    Problem::new(
        ProblemCode::HostUnreachable,
        format!("move stream: {error}"),
    )
}

pub(super) struct Wire(pub ApiStream, Duration);

impl Wire {
    pub fn new(stream: ApiStream) -> Self {
        Self(stream, IDLE)
    }

    // A full readback can leave the connection idle for many minutes between disks.
    pub fn begin_copy(&mut self) {
        self.1 = Duration::from_secs(3600);
    }

    async fn frame(&mut self, expected: StreamChannel) -> Result<Bytes, Problem> {
        let frame = timeout(self.1, self.0.recv())
            .await
            .map_err(lost)?
            .map_err(lost)?;
        match frame {
            Some((channel, bytes)) if channel == expected => Ok(bytes),
            Some(_) => Err(invalid("unexpected move frame")),
            None => Err(lost("the other node disconnected")),
        }
    }

    async fn send(&mut self, channel: StreamChannel, data: Bytes) -> Result<(), Problem> {
        timeout(self.1, self.0.send(channel, data))
            .await
            .map_err(lost)?
            .map_err(lost)
    }

    pub async fn write<T: Serialize>(&mut self, value: &T) -> Result<(), Problem> {
        let bytes = serde_json::to_vec(value).map_err(invalid)?;
        if bytes.len() > LIMIT {
            return Err(invalid("move document too long"));
        }
        self.send(
            StreamChannel::Control,
            Bytes::copy_from_slice(&(bytes.len() as u64).to_be_bytes()),
        )
        .await?;
        self.send(StreamChannel::Stdout, bytes.into()).await
    }

    pub async fn read<T: DeserializeOwned>(&mut self) -> Result<T, Problem> {
        let length = self.frame(StreamChannel::Control).await?;
        let prefix = length
            .as_ref()
            .try_into()
            .map_err(|_| invalid("expected a move document"))?;
        let length = usize::try_from(u64::from_be_bytes(prefix)).map_err(invalid)?;
        if length > LIMIT {
            return Err(invalid("move document too long"));
        }
        let mut bytes = Vec::with_capacity(length);
        while bytes.len() < length {
            let frame = self.frame(StreamChannel::Stdout).await?;
            if frame.is_empty() || frame.len() > length - bytes.len() {
                return Err(invalid("wrong move document length"));
            }
            bytes.extend_from_slice(&frame);
        }
        serde_json::from_slice(&bytes).map_err(invalid)
    }

    pub async fn answer<T: DeserializeOwned>(&mut self) -> Result<T, Problem> {
        self.read::<Result<T, Problem>>().await?
    }

    pub async fn export(&mut self, deps: &Deps, volumes: &Volumes) -> Result<Blake3, Problem> {
        let (mut reader, mut writer) = duplex(4 * MAX_DATA);
        let export = async move { transfer::send(&*deps.host, volumes, &mut writer).await };
        let pump = async {
            let mut buf = vec![0; MAX_DATA];
            loop {
                let size = reader.read(&mut buf).await.map_err(lost)?;
                self.send(StreamChannel::Stdin, Bytes::copy_from_slice(&buf[..size]))
                    .await?;
                if size == 0 {
                    return Ok::<_, Problem>(());
                }
            }
        };
        let (digest, ()) = tokio::try_join!(export, pump)?;
        Ok(digest)
    }

    pub async fn import(&mut self, deps: &Deps, volumes: &Volumes) -> Result<Blake3, Problem> {
        let (mut reader, mut writer) = duplex(4 * MAX_DATA);
        let import = async move {
            let digest = transfer::receive(&*deps.host, volumes, &mut reader).await?;
            if reader.read(&mut [0]).await.map_err(lost)? != 0 {
                return Err(invalid("extra data after the disk transfer"));
            }
            Ok(digest)
        };
        let pump = async {
            loop {
                let bytes = self.frame(StreamChannel::Stdin).await?;
                if bytes.is_empty() {
                    return writer.shutdown().await.map_err(lost);
                }
                writer.write_all(&bytes).await.map_err(lost)?;
            }
        };
        let (digest, ()) = tokio::try_join!(import, pump)?;
        Ok(digest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roost_transport::BoxIo;

    async fn pair() -> (Wire, Wire) {
        let (left, right) = duplex(4096);
        (
            Wire::new(ApiStream::client(Box::new(left) as BoxIo).await),
            Wire::new(ApiStream::server(Box::new(right) as BoxIo).await),
        )
    }

    #[tokio::test]
    async fn a_definition_can_span_many_frames() {
        let (mut from, mut to) = pair().await;
        let text = "x".repeat(3 * MAX_DATA);
        let (sent, received) = tokio::join!(from.write(&text), to.read::<String>());
        sent.unwrap();
        assert_eq!(received.unwrap(), text);
    }

    #[tokio::test]
    async fn a_peer_cannot_choose_the_buffer_size() {
        let (mut from, mut to) = pair().await;
        from.send(StreamChannel::Control, Bytes::from_static(&[255; 8]))
            .await
            .unwrap();
        assert!(to.read::<String>().await.is_err());
    }
}
