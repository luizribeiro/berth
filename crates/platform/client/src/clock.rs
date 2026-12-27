use std::time::SystemTime;

use roost_types::UnixMillis;

pub(crate) fn now() -> UnixMillis {
    let now = UnixMillis::from_system_time(SystemTime::now()).0;
    #[cfg(feature = "failpoints")]
    let now = now.saturating_add_signed(offset(std::env::var("ROOST_CLOCK_OFFSET_MS").ok()));
    UnixMillis(now)
}

/// A typo must fail the test that made it, or the test would pass with a correct clock.
#[cfg(feature = "failpoints")]
fn offset(value: Option<String>) -> i64 {
    value.map_or(0, |value| match value.parse() {
        Ok(offset) => offset,
        Err(error) => panic!("ROOST_CLOCK_OFFSET_MS={value}: {error}"),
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
    #[should_panic(expected = "ROOST_CLOCK_OFFSET_MS=soon")]
    fn an_offset_that_is_not_a_number_is_fatal() {
        offset(Some("soon".into()));
    }
}
