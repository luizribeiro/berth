use std::{env, time::Duration};

use anyhow::{Context as _, ensure};
use data_encoding::{BASE64, BASE64_NOPAD};
use roost_api::MAX_JSON_BODY;
use roost_types::Sha256;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::UnixStream,
    time::timeout,
};

// RFC 9987 section 5.5 keeps the key separate from the comment, which can contain newlines.
const REQUEST_IDENTITIES: u8 = 11;
const IDENTITIES_ANSWER: u8 = 12;

pub async fn public_keys() -> anyhow::Result<Vec<String>> {
    let socket = env::var_os("SSH_AUTH_SOCK")
        .filter(|path| !path.is_empty())
        .context("--authorize-agent-keys needs SSH_AUTH_SOCK to point to your SSH agent")?;
    let request = async {
        let mut agent = UnixStream::connect(socket).await?;
        agent.write_all(&[0, 0, 0, 1, REQUEST_IDENTITIES]).await?;
        let size = agent.read_u32().await? as usize;
        ensure!(size <= MAX_JSON_BODY, "the SSH agent's reply is too large");
        let mut reply = vec![0; size];
        agent.read_exact(&mut reply).await?;
        identities(&reply)
    };
    timeout(Duration::from_secs(5), request)
        .await
        .context("timed out waiting for the SSH agent")?
        .context("could not list public keys from the SSH agent at SSH_AUTH_SOCK")
}

fn number(input: &mut &[u8]) -> anyhow::Result<u32> {
    let (bytes, rest) = input.split_first_chunk().context("short SSH agent reply")?;
    *input = rest;
    Ok(u32::from_be_bytes(*bytes))
}

fn string<'a>(input: &mut &'a [u8]) -> anyhow::Result<&'a [u8]> {
    let size = number(input)? as usize;
    let (bytes, rest) = input
        .split_at_checked(size)
        .context("short SSH agent reply")?;
    *input = rest;
    Ok(bytes)
}

fn identities(reply: &[u8]) -> anyhow::Result<Vec<String>> {
    let Some((&IDENTITIES_ANSWER, mut input)) = reply.split_first() else {
        anyhow::bail!("the SSH agent did not return its identities");
    };
    let mut keys = Vec::new();
    for _ in 0..number(&mut input)? {
        let blob = string(&mut input)?;
        let _comment = string(&mut input)?;
        let mut fields = blob;
        let kind = std::str::from_utf8(string(&mut fields)?)?;
        ensure!(
            !fields.is_empty()
                && !kind.is_empty()
                && kind
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-@._+".contains(&b)),
            "invalid public key from the SSH agent"
        );
        // VM readers can see comments. A fingerprint also names the key after it leaves the agent.
        let fingerprint = BASE64_NOPAD.encode(Sha256::of(blob).as_bytes());
        keys.push(format!(
            "{kind} {} SHA256:{fingerprint}",
            BASE64.encode(blob)
        ));
    }
    ensure!(
        input.is_empty(),
        "unexpected data after the SSH agent's keys"
    );
    ensure!(!keys.is_empty(), "the SSH agent has no public keys");
    Ok(keys)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bad_reply_never_authorizes_a_partial_list() {
        let blob = b"\0\0\0\x0bssh-ed25519\0\0\0\x20abcdefghijklmnopqrstuvwxyz123456";
        let comment = b"work\nssh-ed25519 AAAA another";
        let mut reply = vec![IDENTITIES_ANSWER, 0, 0, 0, 1];
        for field in [blob.as_slice(), comment] {
            reply.extend((field.len() as u32).to_be_bytes());
            reply.extend(field);
        }
        let keys = identities(&reply).unwrap();
        assert_eq!(keys.len(), 1);
        assert!(!keys[0].contains('\n'));
        for end in 0..reply.len() {
            assert!(identities(&reply[..end]).is_err());
        }
        reply[4] = 2;
        assert!(identities(&reply).is_err());
        reply[4] = 1;
        reply[13] = b'\n';
        assert!(identities(&reply).is_err());
    }
}
