use std::time::{SystemTime, UNIX_EPOCH};

use berth_types::UnixMillis;

pub(crate) fn now() -> UnixMillis {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let now = u64::try_from(now.as_millis()).unwrap_or(u64::MAX);
    #[cfg(feature = "failpoints")]
    let now = now.saturating_add_signed(offset(std::env::var("BERTH_CLOCK_OFFSET_MS").ok()));
    UnixMillis(now)
}

/// A typo must fail the test that made it, or the test would pass with a correct clock.
#[cfg(feature = "failpoints")]
fn offset(value: Option<String>) -> i64 {
    value.map_or(0, |value| match value.parse() {
        Ok(offset) => offset,
        Err(error) => panic!("BERTH_CLOCK_OFFSET_MS={value}: {error}"),
    })
}

#[cfg(all(test, feature = "failpoints"))]
mod tests {
    use super::*;

    #[test]
    fn an_offset_moves_the_clock_both_ways() {
        assert_eq!(offset(None), 0);
        assert_eq!(offset(Some("-300000".into())), -300_000);
        assert_eq!(offset(Some("5".into())), 5);
    }

    #[test]
    #[should_panic(expected = "BERTH_CLOCK_OFFSET_MS=soon")]
    fn an_offset_that_is_not_a_number_is_fatal() {
        offset(Some("soon".into()));
    }
}
