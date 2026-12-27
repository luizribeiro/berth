use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::known;

berth_types::keyed_enum!(
    /// What the processors of several makers have in common, so that a VM can move between them. Each
    /// has all of the one before it.
    CommonCpu {
        V2 => "x86-64-v2",
        V3 => "x86-64-v3",
        V4 => "x86-64-v4",
    }
);

impl CommonCpu {
    /// What it adds to the one before it, as Linux names the features. These are the levels of the
    /// x86-64 ABI, and AES with PCLMULQDQ on top: without both, a guest encrypts several times slower
    /// than its host.
    const fn adds(self) -> &'static [&'static str] {
        match self {
            Self::V2 => &[
                "cx16",
                "lahf_lm",
                "popcnt",
                "pni",
                "ssse3",
                "sse4_1",
                "sse4_2",
                "aes",
                "pclmulqdq",
            ],
            Self::V3 => &[
                "avx", "avx2", "bmi1", "bmi2", "f16c", "fma", "abm", "movbe", "xsave",
            ],
            Self::V4 => &["avx512f", "avx512bw", "avx512cd", "avx512dq", "avx512vl"],
        }
    }
}

/// What a person wants to know about the processor of a node.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", default)]
pub struct CpuLabel {
    pub name: String,
    /// Every common type that it is good for, so that a release that does not know the highest one
    /// still knows the others.
    #[serde(deserialize_with = "known")]
    pub common_types: BTreeSet<CommonCpu>,
    /// It has instructions for AES. Encryption, as in TLS and SSH, is several times slower without.
    pub aes: bool,
}

impl CpuLabel {
    pub(crate) fn new(name: &str, features: &BTreeSet<String>) -> Self {
        let has = |feature: &&str| features.contains(*feature);
        let types = CommonCpu::ALL.iter().copied();
        Self {
            name: name.to_owned(),
            common_types: types
                .take_while(|common| common.adds().iter().all(has))
                .collect(),
            aes: has(&"aes"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Some of what Linux says about real processors, with all that a common type asks for.
    const SANDY_BRIDGE: &str = "lm nx pni pclmulqdq vmx ssse3 cx16 sse4_1 sse4_2 popcnt aes xsave avx \
                                lahf_lm";
    const ZEN_3: &str = "svm pni pclmulqdq ssse3 fma cx16 sse4_1 sse4_2 movbe popcnt aes xsave avx f16c \
                         lahf_lm abm bmi1 avx2 bmi2 sha_ni vaes";
    const AVX_512: &str = "avx512f avx512dq avx512cd avx512bw avx512vl avx512_vnni";

    fn common(features: &str) -> Vec<CommonCpu> {
        let features = features.split_whitespace().map(str::to_owned).collect();
        let label = CpuLabel::new("Test", &features);
        assert_eq!(label.aes, features.contains("aes"));
        label.common_types.into_iter().collect()
    }

    #[test]
    fn a_common_type_needs_all_of_its_features() {
        use CommonCpu::{V2, V3, V4};
        let zen_5 = format!("{ZEN_3} {AVX_512}");
        assert_eq!(common(SANDY_BRIDGE), [V2]);
        assert_eq!(common(ZEN_3), [V2, V3]);
        assert_eq!(common(&zen_5), [V2, V3, V4]);
        // Skylake-X in a VM that hides what AMD does not have, and a CPU of an Intel desktop.
        assert_eq!(common(&zen_5.replace("avx512cd", "")), [V2, V3]);
        assert_eq!(common(&format!("{SANDY_BRIDGE} {AVX_512}")), [V2]);
        // The ABI would call these v2 and v3.
        assert_eq!(common(&SANDY_BRIDGE.replace("aes", "")), []);
        assert_eq!(common(&ZEN_3.replace("pclmulqdq", "")), []);
        assert_eq!(common("fp asimd evtstrm aes pmull sha1 sha2 crc32"), []);
        assert_eq!(common(""), []);
    }

    #[test]
    fn a_later_common_type_hides_no_other() {
        let json =
            r#"{"name":"Zen 9","commonTypes":["x86-64-v2","x86-64-v7"],"aes":true,"tdp":65}"#;
        let label: CpuLabel = serde_json::from_str(json).unwrap();
        assert_eq!(label.common_types, [CommonCpu::V2].into());
    }
}
