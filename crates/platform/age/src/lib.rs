//! The keys that backups are encrypted with. All of them also hold against a quantum computer:
//! whoever copies a store today can wait for years.
//!
//! berthd must not depend on this, so that it can neither open a backup nor keep a key that does.

use std::io::{Read as _, Write as _};

use age::{Decryptor, Encryptor, pq, secrecy::ExposeSecret as _};
use zeroize::Zeroizing;

/// What every secret key begins with.
pub const SECRET_PREFIX: &str = "AGE-SECRET-KEY-PQ-1";

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum KeyError {
    /// Never quotes what it was given.
    #[error("this is not a key of a backup; it must begin with {SECRET_PREFIX}")]
    NotAKey,
    #[error("{0} is not the public half of a key for backups; it must begin with age1pq1")]
    NotARecipient(String),
    #[error("cannot encrypt: {0}")]
    Encrypt(String),
    #[error("the key does not open this")]
    WrongKey,
    #[error("cannot be decrypted: {0}")]
    Damaged(String),
}

/// A key that opens what was encrypted to its [`Key::recipient`].
pub struct Key(pq::Identity);

impl Key {
    pub fn generate() -> Self {
        Self(pq::Identity::generate())
    }

    /// Reads a key as `age` keeps it: alone, or in a file with comments.
    pub fn parse(text: &str) -> Result<Self, KeyError> {
        let mut lines = text.lines().map(str::trim);
        let line = lines.find(|line| !line.is_empty() && !line.starts_with('#'));
        let key = line.ok_or(KeyError::NotAKey)?.parse();
        key.map(Self).map_err(|_| KeyError::NotAKey)
    }

    pub fn secret(&self) -> Zeroizing<String> {
        Zeroizing::new(self.0.to_string().expose_secret().to_owned())
    }

    pub fn recipient(&self) -> String {
        self.0.to_public().to_string()
    }

    pub fn open(&self, sealed: &[u8]) -> Result<Zeroizing<Vec<u8>>, KeyError> {
        let damaged = |error: &dyn std::fmt::Display| KeyError::Damaged(error.to_string());
        let decryptor = Decryptor::new_buffered(sealed).map_err(|error| damaged(&error))?;
        let mut reader = decryptor
            .decrypt(std::iter::once(&self.0 as &dyn age::Identity))
            .map_err(|error| match error {
                age::DecryptError::NoMatchingKeys => KeyError::WrongKey,
                error => damaged(&error),
            })?;
        let mut content = Zeroizing::new(Vec::with_capacity(sealed.len()));
        let read = reader.read_to_end(&mut content);
        read.map_err(|error| damaged(&error))?;
        Ok(content)
    }
}

/// Whom something is encrypted to.
#[derive(Clone)]
pub struct Recipients(Vec<pq::Recipient>);

impl Recipients {
    pub fn parse<'a>(texts: impl IntoIterator<Item = &'a str>) -> Result<Self, KeyError> {
        let parse = |text: &str| {
            text.parse()
                .map_err(|_| KeyError::NotARecipient(text.into()))
        };
        texts
            .into_iter()
            .map(parse)
            .collect::<Result<_, _>>()
            .map(Self)
    }

    pub fn seal(&self, content: &[u8]) -> Result<Vec<u8>, KeyError> {
        let failed = |error: &dyn std::fmt::Display| KeyError::Encrypt(error.to_string());
        let recipients = self
            .0
            .iter()
            .map(|recipient| recipient as &dyn age::Recipient);
        let encryptor = Encryptor::with_recipients(recipients).map_err(|error| failed(&error))?;
        let mut sealed = Vec::with_capacity(content.len() + 4_096);
        let mut writer = encryptor
            .wrap_output(&mut sealed)
            .map_err(|error| failed(&error))?;
        let written = writer.write_all(content).and_then(|()| writer.finish());
        written.map_err(|error| failed(&error))?;
        Ok(sealed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_key_opens_what_was_sealed_to_it_and_nobody_else_does() {
        let keys = [Key::generate(), Key::generate()];
        let recipients: Vec<_> = keys.iter().map(Key::recipient).collect();
        assert!(recipients.iter().all(|text| text.starts_with("age1pq1")));
        let recipients = Recipients::parse(recipients.iter().map(String::as_str)).unwrap();
        let sealed = recipients.seal(b"content").unwrap();
        for key in &keys {
            assert_eq!(key.open(&sealed).unwrap().as_slice(), b"content");
        }
        assert_eq!(Key::generate().open(&sealed), Err(KeyError::WrongKey));
        let mut damaged = sealed.clone();
        *damaged.last_mut().unwrap() ^= 1;
        assert!(matches!(keys[0].open(&damaged), Err(KeyError::Damaged(_))));
        assert!(matches!(keys[0].open(b"x"), Err(KeyError::Damaged(_))));
    }

    #[test]
    fn nothing_is_sealed_to_nobody() {
        assert!(Recipients::parse([]).unwrap().seal(b"content").is_err());
    }

    #[test]
    fn a_key_is_read_from_the_file_of_age() {
        let key = Key::generate();
        let secret = key.secret();
        assert!(secret.starts_with(SECRET_PREFIX));
        let file = format!("# created: today\n# public key: x\n{}\n", *secret);
        assert_eq!(Key::parse(&file).unwrap().recipient(), key.recipient());
        // Whoever looks for secrets in the source must not find one.
        let old = "GFPYYSJZ".repeat(7);
        let old = format!("AGE-SECRET-KEY-1{old}GFPQ4EGAEX");
        for wrong in ["", "# nothing", &*old, &key.recipient()] {
            assert_eq!(Key::parse(wrong).err(), Some(KeyError::NotAKey));
        }
        let secret: &str = &secret;
        assert!(Recipients::parse([secret]).is_err());
    }
}
