use crate::SoftwareKey;

/// The same key for the same number, so signatures and ids are stable.
pub fn key(n: u8) -> SoftwareKey {
    SoftwareKey::from_secret(&[n; 32]).unwrap()
}
