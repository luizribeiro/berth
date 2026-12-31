//! How values are written on the command line.

use std::{fmt, fs, io::Read, path::Path, str::FromStr, time::Duration};

use anyhow::Context;
use clap::builder::{PossibleValue, PossibleValuesParser, TypedValueParser};
use jiff::Timestamp;
use roost_caps::{Cap, CapKey};
use roost_types::{GiB, LabelKey, LabelValue, Labels, MiB, Reach, UnixMillis};
use serde::de::DeserializeOwned;

use crate::exit::usage;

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

pub fn memory(text: &str) -> Result<MiB, String> {
    let units = [("M", 1), ("G", 1024)];
    quantity(text, &units, "a whole number followed by M or G").map(MiB)
}

pub fn disk(text: &str) -> Result<GiB, String> {
    let units = [("G", 1), ("T", 1024)];
    quantity(text, &units, "a whole number followed by G or T").map(GiB)
}

pub fn duration(text: &str) -> Result<Duration, String> {
    // It is the same in every unit.
    if text == "0" {
        return Ok(Duration::ZERO);
    }
    let units = [("s", 1), ("m", 60), ("h", 60 * 60), ("d", 24 * 60 * 60)];
    let expected = "a whole number followed by s, m, h or d";
    quantity(text, &units, expected).map(Duration::from_secs)
}

pub fn number<T: FromStr<Err: fmt::Display>>(text: &str) -> Result<T, String> {
    text.parse().map_err(|error: T::Err| error.to_string())
}

/// Clap reads `Option` as an option that need not be given. This one is given, and may say `none`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Maybe<T>(pub Option<T>);

pub fn or_none<T>(
    parse: impl Fn(&str) -> Result<T, String> + Clone,
) -> impl Fn(&str) -> Result<Maybe<T>, String> + Clone {
    move |text| match text {
        "none" => Ok(Maybe(None)),
        text => match parse(text) {
            Ok(value) => Ok(Maybe(Some(value))),
            Err(expected) => Err(format!("{expected}, or none")),
        },
    }
}

/// What a backend can give a VM. Clap lists them for whoever does not know the word.
pub fn capability() -> impl TypedValueParser<Value = CapKey> {
    let known = Cap::ALL.iter();
    let known = known.map(|cap| PossibleValue::new(cap.key()).help(cap.meta().doc));
    PossibleValuesParser::new(known).try_map(|key| key.parse())
}

/// How far a guest gets.
pub fn reach() -> impl TypedValueParser<Value = Reach> {
    let known = Reach::ALL.iter().map(|reach| {
        let help = match reach {
            Reach::Internet => "the internet",
            Reach::Lan => "the internet and the local network of the host",
            Reach::All => {
                "whatever the host reaches, and the host itself; takes the right network.expose"
            }
        };
        PossibleValue::new(reach.key()).help(help)
    });
    PossibleValuesParser::new(known).try_map(|key| key.parse())
}

pub fn now() -> UnixMillis {
    let now = Timestamp::now().as_millisecond();
    UnixMillis(u64::try_from(now).unwrap_or(0))
}

/// Milliseconds after now.
pub fn later(by: Duration) -> UnixMillis {
    let by = u64::try_from(by.as_millis()).unwrap_or(u64::MAX);
    UnixMillis(now().0.saturating_add(by))
}

/// A point in time, or how long ago it was.
pub fn past(text: &str) -> Result<UnixMillis, String> {
    if let Ok(ago) = duration(text) {
        let ago = u64::try_from(ago.as_millis()).unwrap_or(u64::MAX);
        return Ok(UnixMillis(now().0.saturating_sub(ago)));
    }
    let time = text.parse::<Timestamp>().ok();
    time.and_then(|time| u64::try_from(time.as_millisecond()).ok())
        .map(UnixMillis)
        .ok_or_else(|| "expected a time such as 2027-01-31T12:00:00Z, or 1h for an hour ago".into())
}

/// `key=value`
pub fn pair<K, V>(text: &str) -> Result<(K, V), String>
where
    K: FromStr<Err: ToString>,
    V: FromStr<Err: ToString>,
{
    let (key, value) = text.split_once('=').ok_or("expected key=value")?;
    let key = key.parse().map_err(|error: K::Err| error.to_string())?;
    let value = value.parse().map_err(|error: V::Err| error.to_string())?;
    Ok((key, value))
}

pub type Label = (LabelKey, LabelValue);

#[derive(Clone, Debug, Default, clap::Args)]
pub struct LabelOptions {
    /// Add a label.
    #[arg(long, value_name = "KEY=VALUE", value_parser = pair::<LabelKey, LabelValue>)]
    pub label: Vec<Label>,
}

impl LabelOptions {
    /// For something new.
    pub fn labels(&self) -> Labels {
        Labels(self.label.iter().cloned().collect())
    }
}

/// Reads a JSON document from a file, or from standard input when the path is `-`.
pub fn json_file<T: DeserializeOwned>(path: &Path, max: u64) -> anyhow::Result<T> {
    let text = read(path, max)?;
    serde_json::from_str(&text).with_context(|| format!("reading {}", path.display()))
}

pub fn read(path: &Path, max: u64) -> anyhow::Result<String> {
    let reading = || format!("reading {}", path.display());
    let mut text = String::new();
    let source: Box<dyn Read> = if path == Path::new("-") {
        Box::new(std::io::stdin())
    } else {
        Box::new(fs::File::open(path).with_context(reading)?)
    };
    let read = source.take(max + 1).read_to_string(&mut text);
    if read.with_context(reading)? as u64 > max {
        return Err(usage(format!(
            "{} is larger than {max} bytes",
            path.display()
        )));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use roost_types::Name;

    use super::*;

    #[test]
    fn sizes_and_durations_need_a_unit() {
        assert_eq!(memory("512M"), Ok(MiB(512)));
        assert_eq!(memory("2G"), Ok(MiB(2048)));
        assert_eq!(disk("20G"), Ok(GiB(20)));
        assert_eq!(disk("1T"), Ok(GiB(1024)));
        assert_eq!(duration("90s"), Ok(Duration::from_secs(90)));
        assert_eq!(duration("2d"), Ok(Duration::from_secs(172_800)));
        for text in ["", "2", "G", "-1G", "1.5G", "2Gi", "18446744073709551615G"] {
            assert!(memory(text).is_err(), "{text}");
        }
        assert_eq!(duration("0"), Ok(Duration::ZERO));
        for text in ["1 h", "00", "5"] {
            assert!(duration(text).is_err(), "{text}");
        }
    }

    #[test]
    fn none_is_no_value_and_not_the_lack_of_an_option() {
        let size = or_none(memory);
        assert_eq!(size("none"), Ok(Maybe(None)));
        assert_eq!(size("2G"), Ok(Maybe(Some(MiB(2048)))));
        assert!(size("").is_err());
        assert!(or_none(number::<u16>)("65536").is_err());
    }

    #[test]
    fn a_past_time_is_absolute_or_relative() {
        assert_eq!(past("1970-01-01T00:00:01Z"), Ok(UnixMillis(1000)));
        let hour_ago = past("1h").unwrap().0;
        assert!(now().0 - hour_ago >= 3_600_000);
        assert!(past("yesterday").is_err());
        assert!(past("1900-01-01T00:00:00Z").is_err());
    }

    #[test]
    fn a_pair_says_which_half_is_wrong() {
        assert_eq!(
            pair::<Name, u32>("attic=1000"),
            Ok(("attic".parse().unwrap(), 1000))
        );
        assert!(pair::<Name, u32>("attic").is_err());
        assert!(pair::<Name, u32>("Attic=1").is_err());
        assert!(pair::<Name, u32>("attic=x").is_err());
    }
}
