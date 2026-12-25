//! How values are written on the command line.

use std::time::Duration;

/// A whole number and a unit, such as `512M`.
fn quantity(text: &str, units: &[(&str, u64)], expected: &str) -> Result<u64, String> {
    let split = text.find(|c: char| !c.is_ascii_digit());
    let (number, unit) = text.split_at(split.unwrap_or(text.len()));
    let factor = units.iter().find(|(name, _)| *name == unit);
    let number = number.parse::<u64>().ok();
    number
        .zip(factor)
        .and_then(|(number, (_, factor))| number.checked_mul(*factor))
        .ok_or_else(|| format!("expected {expected}"))
}

pub fn duration(text: &str) -> Result<Duration, String> {
    let units = [("s", 1), ("m", 60), ("h", 60 * 60), ("d", 24 * 60 * 60)];
    let expected = "a whole number followed by s, m, h or d";
    quantity(text, &units, expected).map(Duration::from_secs)
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn sizes_and_durations_need_a_unit() {
        assert_eq!(duration("90s"), Ok(Duration::from_secs(90)));
        assert_eq!(duration("2d"), Ok(Duration::from_secs(172_800)));
        assert!(duration("1 h").is_err());
    }
}
