//! Reading what the other side wrote. A proxy runs as its VM's account, so its text may come from a
//! hostile guest, and it may be older or newer than berthd.

use berth_types::GuestReport;
use serde::{Deserialize, Deserializer, de::IgnoredAny};

use crate::ErrorKind;

/// Limit in bytes for every piece of text that a proxy sends.
pub const MAX_TEXT: usize = 1024;
/// Limit in bytes for text that the guest's agent wrote.
pub const MAX_AGENT_TEXT: usize = 256;
/// Limit for each list in a guest's report.
pub const MAX_AGENT_ITEMS: usize = 64;

/// Cuts `text` to `max` bytes, and turns control characters into spaces so that they cannot drive the
/// terminal of whoever reads it.
pub fn clean(text: &str, max: usize) -> String {
    let mut cleaned = String::new();
    for c in text.chars().map(|c| if c.is_control() { ' ' } else { c }) {
        if cleaned.len() + c.len_utf8() > max {
            break;
        }
        cleaned.push(c);
    }
    cleaned
}

pub(crate) fn text<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    String::deserialize(deserializer).map(|text| clean(&text, MAX_TEXT))
}

pub(crate) fn optional_text<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let text = Option::<String>::deserialize(deserializer)?;
    Ok(text.map(|text| clean(&text, MAX_TEXT)))
}

pub(crate) fn agent_text<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    String::deserialize(deserializer).map(|text| clean(&text, MAX_AGENT_TEXT))
}

pub(crate) fn report<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Box<GuestReport>, D::Error> {
    let mut report = Box::<GuestReport>::deserialize(deserializer)?;
    clean_report(&mut report);
    Ok(report)
}

pub(crate) fn clean_report(report: &mut GuestReport) {
    let GuestReport {
        agent,
        kernel,
        hostname,
        machine_id,
        nics,
        disk_serials,
        smbios_uuid,
        arch: _,
        uptime_ms: _,
        cpus: _,
        memory: _,
    } = report;
    nics.truncate(MAX_AGENT_ITEMS);
    disk_serials.truncate(MAX_AGENT_ITEMS);
    let nics = nics.iter_mut().flat_map(|nic| {
        nic.addresses.truncate(MAX_AGENT_ITEMS);
        nic.addresses.iter_mut().chain([&mut nic.name])
    });
    let single = [
        &mut agent.version,
        &mut agent.boot_id,
        kernel,
        hostname,
        machine_id,
    ];
    for text in nics.chain(single).chain(disk_serials).chain(smbios_uuid) {
        *text = clean(text, MAX_AGENT_TEXT);
    }
}

/// Without this, an `Ack` whose error names a capability of a newer release could not be read at all.
pub(crate) fn error_kind<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<ErrorKind, D::Error> {
    let kind = serde_json::Value::deserialize(deserializer)?;
    Ok(ErrorKind::deserialize(kind).unwrap_or(ErrorKind::Unknown))
}

/// For a `#[serde(other)]` variant, which otherwise accepts no content.
pub(crate) fn ignored<'de, D: Deserializer<'de>>(deserializer: D) -> Result<(), D::Error> {
    IgnoredAny::deserialize(deserializer).map(drop)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn terminal_escapes_are_defused() {
        assert_eq!(clean("a\x1b[31mb\nc", 100), "a [31mb c");
    }

    #[test]
    fn text_is_cut_between_characters() {
        assert_eq!(clean("aéé", 4), "aé");
    }

    proptest! {
        #[test]
        fn cleaned_text_fits_and_stays_clean(text in any::<String>(), max in 0usize..32) {
            let once = clean(&text, max);
            prop_assert!(once.len() <= max);
            prop_assert!(!once.chars().any(char::is_control));
            prop_assert_eq!(clean(&once, max), once);
        }
    }
}
