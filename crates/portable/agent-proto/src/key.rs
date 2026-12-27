use std::fmt;

use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq as _;

/// What the agent says first on each connection to [`crate::GUEST_API_PORT`], as these bytes and
/// nothing around them. Any user of a guest can open such a connection. Only root can listen where
/// the host tells the key.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiKey([u8; Self::LEN]);

impl ApiKey {
    pub const LEN: usize = 32;

    pub const fn new(bytes: [u8; Self::LEN]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; Self::LEN] {
        &self.0
    }

    /// Takes as long whichever byte is wrong.
    pub fn is(&self, said: &[u8; Self::LEN]) -> bool {
        self.0.ct_eq(said).into()
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ApiKey(..)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_all_of_the_key_is_the_key() {
        let key = ApiKey::new([7; 32]);
        assert!(key.is(&[7; 32]));
        for index in [0, 15, 31] {
            let mut said = [7; 32];
            said[index] = 6;
            assert!(!key.is(&said), "{index}");
        }
        assert!(!format!("{key:?}").contains('7'));
    }
}
