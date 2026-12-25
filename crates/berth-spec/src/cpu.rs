use std::{fmt, str::FromStr};

use berth_types::ParseError;

/// The CPU that a guest sees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CpuModel {
    /// All that the CPU of the host has.
    Host,
    Common(CommonCpu),
    Named(CpuModelName),
}

berth_types::keyed_enum!(
    /// What the processors of several makers have in common, so that a VM can move between them.
    CommonCpu {
        V2 => "x86-64-v2",
        V3 => "x86-64-v3",
        V4 => "x86-64-v4",
    }
);

impl fmt::Display for CpuModel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Host => f.write_str("host"),
            Self::Common(common) => common.fmt(f),
            Self::Named(name) => name.fmt(f),
        }
    }
}

impl FromStr for CpuModel {
    type Err = ParseError;

    fn from_str(text: &str) -> Result<Self, ParseError> {
        if text == "host" {
            return Ok(Self::Host);
        }
        match text.parse() {
            Ok(common) => Ok(Self::Common(common)),
            Err(_) => text.parse().map(Self::Named),
        }
    }
}

berth_types::text_serde!(CpuModel, "CpuModel", "^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$");

/// A model of the VMM such as `EPYC-v4`. It can hold nothing that a VMM would read as an option.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CpuModelName(String);

impl CpuModelName {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Why a VM may not have it, whatever its host can do.
    pub(crate) fn problem(&self) -> Option<String> {
        let model = &self.0;
        let (family, version) = match model.rsplit_once("-v") {
            Some((family, version)) if is_number(version) => (family, Some(version)),
            _ => (model.as_str(), None),
        };
        let family = family.to_ascii_lowercase();
        if family == "x86-64" {
            let known = CommonCpu::ALL.iter().map(|common| common.key());
            let known: Vec<_> = known.collect();
            return Some(format!(
                "{model} does not exist; there are {}",
                known.join(", ")
            ));
        }
        if BARE.contains(&family.as_str()) {
            return Some(format!(
                "{model} is no real CPU, or one from before virtual machines, and lacks what \
                 today's systems need for speed and protection; leave this out for the CPU of the \
                 host"
            ));
        }
        version.is_none().then(|| {
            format!(
                "{model} needs a version, as in EPYC-v4, or the guest could find another CPU after \
                 an update"
            )
        })
    }
}

/// What QEMU has for tests and for guests from long ago. Some of them have a version, too.
const BARE: [&str; 16] = [
    "486", "athlon", "base", "core2duo", "coreduo", "host", "kvm32", "kvm64", "max", "n270",
    "pentium", "pentium2", "pentium3", "phenom", "qemu32", "qemu64",
];

fn is_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

impl fmt::Display for CpuModelName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for CpuModelName {
    type Err = ParseError;

    fn from_str(text: &str) -> Result<Self, ParseError> {
        let allowed = |b: u8| b.is_ascii_alphanumeric() || b"._-".contains(&b);
        let starts = text.starts_with(|c: char| c.is_ascii_alphanumeric());
        if starts && text.len() <= 64 && text.bytes().all(allowed) {
            Ok(Self(text.to_owned()))
        } else {
            Err(ParseError::new(
                "CpuModelName",
                "must match ^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$",
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn problem(model: &str) -> Option<String> {
        match model.parse().unwrap() {
            CpuModel::Named(name) => name.problem(),
            other => panic!("{model} is {other:?}"),
        }
    }

    #[test]
    fn one_string_says_which_of_the_three_it_is() {
        assert_eq!("host".parse(), Ok(CpuModel::Host));
        for common in CommonCpu::ALL {
            assert_eq!(common.key().parse(), Ok(CpuModel::Common(*common)));
        }
        let named = CpuModel::Named(CpuModelName("EPYC-v4".into()));
        assert_eq!("EPYC-v4".parse(), Ok(named));
        for wrong in [
            "",
            "-cpu",
            "host,+vmx",
            "EPYC v4",
            "EPYC-v4\n",
            "é",
            &"a".repeat(65),
        ] {
            assert!(wrong.parse::<CpuModel>().is_err(), "{wrong:?}");
        }
    }

    #[test]
    fn a_name_has_a_version_and_is_a_real_cpu() {
        for fine in [
            "EPYC-v4",
            "EPYC-Genoa-v2",
            "Skylake-Server-v5",
            "Denverton-v10",
        ] {
            assert_eq!(problem(fine), None, "{fine}");
        }
        for (wrong, says) in [
            ("EPYC", "needs a version"),
            ("Skylake-Server-IBRS", "needs a version"),
            ("EPYC-v", "needs a version"),
            ("EPYC-v4x", "needs a version"),
            ("x86-64-v5", "x86-64-v2, x86-64-v3, x86-64-v4"),
            ("x86-64-v1", "does not exist"),
            ("X86-64-v3", "does not exist"),
            ("kvm64", "no real CPU"),
            ("kvm64-v1", "no real CPU"),
            ("QEMU64-v1", "no real CPU"),
            ("486-v1", "no real CPU"),
            ("max", "no real CPU"),
            ("Host", "no real CPU"),
        ] {
            let problem = problem(wrong).unwrap_or_default();
            assert!(problem.contains(says), "{wrong}: {problem}");
        }
    }

    proptest! {
        #[test]
        fn text_round_trips(text in "[ -~]{0,70}") {
            if let Ok(model) = text.parse::<CpuModel>() {
                prop_assert_eq!(model.to_string(), text);
            }
        }
    }
}
