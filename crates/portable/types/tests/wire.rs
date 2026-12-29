use proptest::prelude::*;
use roost_types::{
    Arch, Autostart, BackendId, Blake3, Bytes64, DeviceSlot, FleetId, GiB, GuestMetadata,
    ImageFormat, InstanceName, LabelKey, LabelValue, Labels, LoginName, Mac, MiB, Millis, Name,
    NodeId, ObjectId, ParseError, RuntimeId, SemVer, Sha256, SlotName, UniqueName, UnixMillis,
    VmId, VmRef,
};
use serde::{Serialize, de::DeserializeOwned};

fn round_trips<T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(
    value: &T,
    json: &str,
) {
    assert_eq!(serde_json::to_string(value).expect("to JSON"), json);
    assert_eq!(&serde_json::from_str::<T>(json).expect("from JSON"), value);
    let binary = postcard::to_stdvec(value).expect("to postcard");
    assert_eq!(
        &postcard::from_bytes::<T>(&binary).expect("from postcard"),
        value
    );
}

fn vm_id() -> VmId {
    VmId::new(UnixMillis(1_798_160_400_000), [7; 10])
}

#[test]
fn values_have_one_json_form_and_survive_postcard() {
    round_trips(&vm_id(), &format!("\"{}\"", vm_id()));
    let id = ObjectId::new([1; 16]);
    let ops = UniqueName {
        name: "ops".parse().unwrap(),
        id,
    };
    round_trips(&ops, &format!("{{\"name\":\"ops\",\"id\":\"{id}\"}}"));
    round_trips(&NodeId::new([0; 16]), "\"n_aaaaaaaaaaaaaaaaaaaaaaaaaa\"");
    round_trips(
        &Sha256::of(b""),
        "\"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855\"",
    );
    round_trips(
        &Mac::new([0x52, 0x54, 0, 0x12, 0x34, 0x56]),
        "\"52:54:00:12:34:56\"",
    );
    round_trips(&Bytes64(vec![0xff, 0xfe]), "\"__4\"");
    round_trips(&Arch::X86_64, "\"x86_64\"");
    round_trips(&Arch::Aarch64, "\"aarch64\"");
    round_trips(&ImageFormat::Qcow2, "\"qcow2\"");
    round_trips(&ImageFormat::Raw, "\"raw\"");
    round_trips(&"web-1".parse::<Name>().unwrap(), "\"web-1\"");
    round_trips(&"qemu".parse::<BackendId>().unwrap(), "\"qemu\"");
    round_trips(&"disk-0".parse::<SlotName>().unwrap(), "\"disk-0\"");
    round_trips(&"disk-root".parse::<DeviceSlot>().unwrap(), "\"disk-root\"");
    round_trips(&SemVer::new(11, 1, 2), "\"11.1.2\"");
    round_trips(
        &RuntimeId::of(b""),
        "\"af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262\"",
    );
    round_trips(&Autostart { order: 3 }, r#"{"order":3}"#);
    round_trips(&MiB(2048), "2048");
}

#[test]
fn architectures_and_image_formats_have_one_spelling() {
    for (arch, text) in [(Arch::X86_64, "x86_64"), (Arch::Aarch64, "aarch64")] {
        assert_eq!(arch.as_str(), text);
        assert_eq!(text.parse(), Ok(arch));
    }
    for (format, text) in [(ImageFormat::Qcow2, "qcow2"), (ImageFormat::Raw, "raw")] {
        assert_eq!(format.as_str(), text);
        assert_eq!(text.parse(), Ok(format));
    }
    let no_arch = ParseError::new("Arch", "must be x86_64 or aarch64");
    let no_format = ParseError::new("ImageFormat", "must be qcow2 or raw");
    for text in ["arm64", "amd64", "X86_64", "RAW", "Qcow2", ""] {
        assert_eq!(text.parse::<Arch>(), Err(no_arch.clone()));
        assert_eq!(text.parse::<ImageFormat>(), Err(no_format.clone()));
    }
}

#[test]
fn backend_and_descriptor_names_share_the_same_limits() {
    for text in ["-", "qemu-1", &"x".repeat(32)] {
        assert_eq!(text.parse::<BackendId>().unwrap().as_str(), text);
        assert_eq!(text.parse::<SlotName>().unwrap().as_str(), text);
    }
    for text in ["", "A", "a_b", "x/y", &"x".repeat(33)] {
        assert_eq!(text.parse::<BackendId>().unwrap_err().kind, "BackendId");
        assert_eq!(text.parse::<SlotName>().unwrap_err().kind, "SlotName");
    }
}

#[test]
fn vm_ids_sort_by_creation_time() {
    let earlier = VmId::new(UnixMillis(1), [0xff; 10]);
    let later = VmId::new(UnixMillis(2), [0; 10]);
    assert!(earlier < later);
}

#[test]
fn a_vm_id_tells_the_time_it_claims() {
    const DAY: u64 = 86_400_000;
    let window = Millis(600_000);
    let now = UnixMillis(1_798_160_400_000);
    assert_eq!(vm_id().time(), now);
    assert!(vm_id().is_fresh(now.after(window), window));
    assert!(!vm_id().is_fresh(now.after(Millis(window.0 + 1)), window));
    let tomorrow = VmId::new(UnixMillis(now.0 + DAY), [0; 10]);
    assert!(!tomorrow.is_fresh(now, window));
}

#[test]
fn only_version_7_uuids_are_vm_ids() {
    assert!(
        "6ba7b810-9dad-41d1-80b4-00c04fd430c8"
            .parse::<VmId>()
            .is_err()
    );
    assert!(
        "\"6ba7b810-9dad-41d1-80b4-00c04fd430c8\""
            .parse::<VmId>()
            .is_err()
    );
}

#[test]
fn names_reject_everything_but_dns_labels() {
    let long = "a".repeat(64);
    for bad in ["", "-a", "a-", "A", "a.b", "a/b", "a b", "ä", "a\0", &long] {
        assert!(bad.parse::<Name>().is_err(), "{bad:?}");
    }
    assert!("a".repeat(63).parse::<Name>().is_ok());
    assert!("a".repeat(25).parse::<InstanceName>().is_err());
}

#[test]
fn a_login_name_is_no_option_and_no_path() {
    let long = "a".repeat(33);
    for bad in [
        "", "-l", ".ssh", "a/b", "a b", "a$(id)", "%h", "ä", "a\0", &long,
    ] {
        assert!(bad.parse::<LoginName>().is_err(), "{bad:?}");
    }
    for good in [
        "root",
        "ec2-user",
        "_apt",
        "cloud_user",
        "J.Doe",
        &long[1..],
    ] {
        assert!(good.parse::<LoginName>().is_ok(), "{good:?}");
    }
}

#[test]
fn references_prefer_the_id_over_the_name() {
    let id = vm_id();
    assert_eq!(id.to_string().parse(), Ok(VmRef::Id(id)));
    assert_eq!("web-1".parse(), Ok(VmRef::Name("web-1".parse().unwrap())));
    assert!("../etc".parse::<VmRef>().is_err());
}

/// Or whoever may create a VM decides which one a command with that ID acts on.
#[test]
fn no_name_looks_like_an_id() {
    let id = vm_id().to_string();
    for text in [&id, &id.replace('-', "")] {
        assert!(text.parse::<Name>().is_err(), "{text}");
        assert_eq!(text.parse(), Ok(VmRef::Id(vm_id())));
    }
}

#[test]
fn every_device_name_makes_a_valid_slot() {
    let longest: Name = "a".repeat(63).parse().unwrap();
    for slot in [DeviceSlot::disk(&longest), DeviceSlot::nic(&longest)] {
        assert_eq!(slot.to_string().parse(), Ok(slot));
    }
    assert_eq!(
        DeviceSlot::disk(&"root".parse().unwrap()).as_str(),
        "disk-root"
    );
}

#[test]
fn ids_of_different_kinds_do_not_mix() {
    let digest = Blake3::of(b"genesis");
    let fleet = FleetId::from_digest(&digest);
    assert_eq!(fleet.to_string().parse(), Ok(fleet));
    assert_eq!(
        fleet.to_string().parse::<NodeId>(),
        Err(ParseError::new("NodeId", "must start with n_"))
    );
    assert!(fleet.to_string().to_uppercase().parse::<FleetId>().is_err());
}

#[test]
fn labels_match_when_every_required_pair_is_present() {
    let label = |key: &str, value: &str| {
        (
            key.parse::<LabelKey>().unwrap(),
            value.parse::<LabelValue>().unwrap(),
        )
    };
    let node = Labels([label("zone", "attic"), label("gpu", "")].into());
    assert!(node.contains_all(&Labels([label("zone", "attic")].into())));
    assert!(!node.contains_all(&Labels([label("zone", "cellar")].into())));
    assert!(node.contains_all(&Labels::default()));
}

#[test]
fn generated_macs_are_local_unicast() {
    let mac = Mac::local_from([0xff; 6]);
    assert!(mac.is_unicast());
    assert_eq!(mac.as_bytes()[0], 0xfe);
}

#[test]
fn sizes_that_overflow_are_detected() {
    assert_eq!(GiB(2).checked_bytes(), Some(2 << 30));
    assert_eq!(GiB(u64::MAX).checked_bytes(), None);
}

proptest! {
    #[test]
    fn parsers_never_panic_and_only_accept_what_they_print(text in "\\PC{0,80}") {
        macro_rules! canonical {
            ($($type:ty),*) => {
                $(if let Ok(value) = text.parse::<$type>() {
                    prop_assert_eq!(value.to_string(), text.clone());
                })*
            };
        }
        canonical!(Name, InstanceName, LabelKey, LabelValue, NodeId, Sha256, Bytes64);
        let _ = (text.parse::<Mac>(), text.parse::<SemVer>(), text.parse::<VmId>());
    }
}

roost_types::keyed_enum!(Verb {
    Read => "vm.read",
    Delete => "vm.delete",
});

#[test]
fn keyed_enums_use_their_key_on_the_wire() {
    for verb in Verb::ALL {
        round_trips(verb, &format!("\"{}\"", verb.key()));
    }
    assert!(serde_json::from_str::<Verb>("\"Read\"").is_err());
}

roost_types::keyed_enum!(Phase {
    Running => "running",
    Unknown => "unknown",
} else Unknown);

#[test]
fn enums_in_replies_accept_keys_from_a_newer_release() {
    let read = |text| serde_json::from_str::<Phase>(text).unwrap();
    assert_eq!(read("\"running\""), Phase::Running);
    assert_eq!(read("\"hibernating\""), Phase::Unknown);
    assert!("hibernating".parse::<Phase>().is_err());
}

#[test]
fn guest_metadata_from_a_newer_host_still_parses() {
    let metadata = GuestMetadata {
        vm: vm_id(),
        name: "web-1".parse().unwrap(),
        hostname: None,
        ssh_authorized_keys: vec![],
        user: None,
    };
    let mut json = serde_json::to_value(&metadata).unwrap();
    json["timezone"] = "UTC".into();
    assert_eq!(
        serde_json::from_value::<GuestMetadata>(json).unwrap(),
        metadata
    );
}
