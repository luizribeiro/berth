//! The only capabilities imported by the bundled image codec on wasm32.

use roost_types::ImageFormat;

use crate::{CodecError, MAX_VIRTUAL_SIZE, SECTOR};

pub const MAX_TRANSFER: usize = 256 << 10;
pub const RAW: i32 = 1;
pub const QCOW2: i32 = 2;

pub const INVALID_IMAGE: i32 = -1;
pub const EXTERNAL_IMAGE: i32 = -2;
pub const UNSUPPORTED_FEATURE: i32 = -3;
pub const WRONG_EXPECTED_SIZE: i32 = -4;
pub const INVALID_ARGUMENT: i32 = -5;

pub const fn format(code: i32) -> Option<ImageFormat> {
    match code {
        RAW => Some(ImageFormat::Raw),
        QCOW2 => Some(ImageFormat::Qcow2),
        _ => None,
    }
}

pub const fn valid_virtual_size(size: u64) -> bool {
    size != 0 && size <= MAX_VIRTUAL_SIZE && size.is_multiple_of(SECTOR)
}

pub const fn refusal(error: &CodecError) -> Option<i32> {
    match error {
        CodecError::InvalidImage(_) | CodecError::Truncated => Some(INVALID_IMAGE),
        CodecError::ExternalImage(_) => Some(EXTERNAL_IMAGE),
        CodecError::UnsupportedFeature(_) => Some(UNSUPPORTED_FEATURE),
        CodecError::WrongExpectedSize => Some(WRONG_EXPECTED_SIZE),
        CodecError::Io(_) => None,
    }
}
