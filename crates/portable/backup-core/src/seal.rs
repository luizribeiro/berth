use p256::ecdsa::Signature as P256Signature;
use roost_auth::Signature;

/// What the signature of a manifest covers: this, a zero byte, and the bytes of the file.
pub const DOMAIN: &str = "roost/backup/v1";

/// The form that `openssl` verifies.
pub fn signature_to_der(signature: &Signature) -> Option<Vec<u8>> {
    let signature = P256Signature::from_slice(signature.as_bytes()).ok()?;
    Some(signature.to_der().as_bytes().to_vec())
}

pub fn signature_from_der(der: &[u8]) -> Option<Signature> {
    let signature = P256Signature::from_der(der).ok()?;
    Signature::from_slice(&signature.to_bytes()).ok()
}
