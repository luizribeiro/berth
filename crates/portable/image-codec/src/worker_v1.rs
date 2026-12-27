//! Framing and limits shared by the image worker and its caller.

use std::{
    num::{NonZeroU32, NonZeroU64},
    time::Duration,
};

use serde::{Deserialize, Serialize};

use crate::{MAX_HEADER, abi_v1::valid_virtual_size};

pub const REFUSED: u8 = 3;
pub const RESOURCE: u8 = 4;
pub const FAILED: u8 = 5;
pub const LINUX_DATA_BYTES: NonZeroU64 = NonZeroU64::new(64 << 20).expect("positive data limit");

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum Report {
    Accepted { virtual_size: u64 },
    Refused { reason: String },
}

pub struct Policy {
    pub cpu_seconds: NonZeroU64,
    pub linux_data_bytes: NonZeroU64,
    pub native_address_space_headroom: NonZeroU64,
    pub linear_memory_pages: NonZeroU32,
    pub fuel: NonZeroU64,
    pub wall_time: Duration,
}

pub const fn policy(expanding: bool) -> Policy {
    let (cpu_seconds, wall_seconds, fuel) = if expanding {
        (1800, 1800, 256_000_000_000)
    } else {
        (5, 30, 16_000_000)
    };
    Policy {
        cpu_seconds: NonZeroU64::new(cpu_seconds).expect("positive CPU budget"),
        linux_data_bytes: LINUX_DATA_BYTES,
        native_address_space_headroom: NonZeroU64::new(128 << 20).expect("positive headroom"),
        linear_memory_pages: NonZeroU32::new(256).expect("positive page limit"),
        fuel: NonZeroU64::new(fuel).expect("positive instruction budget"),
        wall_time: Duration::from_secs(wall_seconds),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct ImportBudget {
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub calls: u64,
}

pub fn import_budget(expected_raw_len: Option<u64>) -> Option<ImportBudget> {
    let Some(size) = expected_raw_len else {
        return Some(ImportBudget {
            read_bytes: MAX_HEADER as u64,
            write_bytes: 0,
            calls: 1,
        });
    };
    if !valid_virtual_size(size) {
        return None;
    }
    // A short final disk cluster can still require full L2, compressed and data clusters.
    Some(ImportBudget {
        read_bytes: size.checked_mul(8)?.checked_add(8 << 20)?,
        write_bytes: size,
        calls: (size / 128).checked_add(64)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MAX_VIRTUAL_SIZE;

    #[test]
    fn import_budgets_are_bounded_at_the_codec_limits() {
        assert_eq!(
            import_budget(None),
            Some(ImportBudget {
                read_bytes: 64 << 10,
                write_bytes: 0,
                calls: 1,
            })
        );
        assert_eq!(
            import_budget(Some(512)),
            Some(ImportBudget {
                read_bytes: (8 << 20) + 4096,
                write_bytes: 512,
                calls: 68,
            })
        );
        assert_eq!(
            import_budget(Some(MAX_VIRTUAL_SIZE)).unwrap().write_bytes,
            MAX_VIRTUAL_SIZE
        );
        for invalid in [0, 513, MAX_VIRTUAL_SIZE + 512, u64::MAX] {
            assert_eq!(import_budget(Some(invalid)), None);
        }
    }

    #[test]
    fn report_framing_matches_the_native_worker() {
        let report = Report::Accepted { virtual_size: 512 };
        assert_eq!(
            serde_json::to_vec(&report).unwrap(),
            br#"{"accepted":{"virtualSize":512}}"#
        );
        let report = Report::Refused {
            reason: "the image needs another image".into(),
        };
        assert_eq!(
            serde_json::to_vec(&report).unwrap(),
            br#"{"refused":{"reason":"the image needs another image"}}"#
        );
    }
}
