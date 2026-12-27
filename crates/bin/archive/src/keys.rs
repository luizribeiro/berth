use std::io::Read;

use anyhow::{Context, ensure};
use roost_age::{Key, Recipients};
use roost_backup_core::KeyLabel;
use zeroize::Zeroizing;

/// What roostd has done for it because it must not be able to do it itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyTask {
    /// A key for one restore: the secret half, and the public one on the next line.
    NewKey,
    /// A key for the backups of a VM: the public half, and after the line break the secret one,
    /// encrypted to these recovery keys together with the input, a [`KeyLabel`]. From then on nobody
    /// else has it.
    NewSeries(Vec<String>),
    /// The input, encrypted.
    Seal(String),
}

impl KeyTask {
    pub fn parse(args: &[&str]) -> Option<Self> {
        match args {
            ["new-key"] => Some(Self::NewKey),
            ["new-series", recipients @ ..] if !recipients.is_empty() => {
                let recipients = recipients.iter().map(|&recipient| recipient.to_owned());
                Some(Self::NewSeries(recipients.collect()))
            }
            ["seal", recipient] => Some(Self::Seal((*recipient).to_owned())),
            _ => None,
        }
    }

    pub fn run(&self, input: &mut impl Read) -> anyhow::Result<Zeroizing<Vec<u8>>> {
        match self {
            Self::NewKey => {
                let key = Key::generate();
                let text = format!("{}\n{}\n", *key.secret(), key.recipient());
                Ok(Zeroizing::new(text.into_bytes()))
            }
            Self::NewSeries(recipients) => {
                let mut label = String::new();
                input
                    .read_to_string(&mut label)
                    .context("reading whose key it is")?;
                new_series(&label.parse()?, recipients).map(Zeroizing::new)
            }
            Self::Seal(recipient) => {
                let recipient = Recipients::parse([recipient.as_str()])?;
                let mut content = Zeroizing::new(Vec::new());
                let read = input.read_to_end(&mut content);
                read.context("reading what is to be encrypted")?;
                Ok(Zeroizing::new(recipient.seal(&content)?))
            }
        }
    }
}

fn new_series(label: &KeyLabel, recipients: &[String]) -> anyhow::Result<Vec<u8>> {
    // If this program cannot open what it encrypts, nobody ever can.
    const PROBE: &[u8] = b"roost";
    let recipients = Recipients::parse(recipients.iter().map(String::as_str))?;
    let key = Key::generate();
    let recipient = key.recipient();
    let sealed = Recipients::parse([recipient.as_str()])?.seal(PROBE)?;
    ensure!(
        key.open(&sealed)?.as_slice() == PROBE,
        "the new key does not open what is encrypted to it"
    );
    let sealed = recipients.seal(label.with_key(&key.secret()).as_bytes())?;
    Ok([recipient.as_bytes(), b"\n", &sealed].concat())
}
