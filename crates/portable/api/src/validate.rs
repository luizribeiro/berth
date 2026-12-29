//! What the types of request bodies cannot express. Every handler calls [`Validate::validate`]
//! before it does anything else.

use std::{
    collections::BTreeSet,
    net::{Ipv4Addr, Ipv6Addr},
};

use roost_auth::FleetSettings;
use roost_spec::{
    DiskSource, FieldError, Issues, PlacementTarget, VmSpec, code, validate_defaults,
    validate_limits,
};
use roost_types::{
    AgentDefaults, GiB, Labels, MAX_GRACEFUL_SECONDS, MAX_SHUTDOWN_SECONDS, MiB, Name, OnExpire,
    Overcommit, StopDefaults, VmDefaults,
};

use crate::{
    BackupVm, COLLECTIONS, CloneVm, CreateVm, Kind, Manifest, ManifestImageSource, NodeSettings,
    PatchVm, PlanRequest, PortRange, PutKey, PutRequest, RelayTls, RestoreBackup, RestoreVm,
};

const MAX_TEXT: usize = 1024;
const MAX_URL: usize = 2048;
/// Nobody on the way may see or change what is downloaded.
pub(crate) const IMAGE: &[&str] = &["https"];
pub(crate) const RELAY: &[&str] = &["https", "http"];
const MAX_LABELS: usize = 64;
/// With less, roost itself has no room beside its VMs.
const LEAST_HOST_RESERVE: MiB = MiB(128);

pub trait Validate {
    /// Reports every problem at once, with paths relative to the object. The types of some objects
    /// express everything.
    fn validate(&self) -> Result<(), Vec<FieldError>> {
        Ok(())
    }
}

pub(crate) fn prefixed(issues: &mut Issues, prefix: &str, result: Result<(), Vec<FieldError>>) {
    for error in result.err().into_iter().flatten() {
        issues.add(
            format!("{prefix}.{}", error.path),
            &error.code,
            error.message,
        );
    }
}

pub(crate) fn text(issues: &mut Issues, path: &str, text: &str) {
    if text.len() > MAX_TEXT {
        issues.add(path, code::TOO_LONG, format!("at most {MAX_TEXT} bytes"));
    }
    if text.chars().any(char::is_control) {
        issues.add(path, code::INVALID, "must be one line of text");
    }
}

/// No password in it, because URLs are shown to everybody who may read the object.
pub(crate) fn url(issues: &mut Issues, path: &str, url: &str, schemes: &[&str]) {
    let rest = (schemes.iter()).find_map(|scheme| url.strip_prefix(scheme)?.strip_prefix("://"));
    let authority = rest.and_then(|rest| rest.split(['/', '?', '#']).next());
    let printable = url.bytes().all(|b| b.is_ascii_graphic());
    match authority {
        Some(authority) if authority.contains('@') => {
            issues.add(path, code::INVALID, "must not contain a user or password");
        }
        Some(authority) if !authority.is_empty() && printable && url.len() <= MAX_URL => {}
        _ => {
            let message = format!("must be a URL of {}", schemes.join(" or "));
            issues.add(path, code::INVALID, message);
        }
    }
}

/// Only what a URL says after it was read, or nobody would notice that the name never matches.
fn host(issues: &mut Issues, path: &str, host: &str) {
    let is_v4 = || host.parse::<Ipv4Addr>().is_ok();
    // Rust writes the last part of some of them with dots, and a URL never does.
    let is_v6 =
        || !host.contains('.') && (host.parse::<Ipv6Addr>()).is_ok_and(|ip| ip.to_string() == host);
    // Whatever ends like this is a number for a URL, which writes `10.5` as `10.0.0.5`.
    let last = host.trim_end_matches('.').rsplit('.').next();
    let last = last.unwrap_or_default();
    let is_number = last.bytes().all(|b| b.is_ascii_digit())
        || (last.strip_prefix("0x"))
            .is_some_and(|digits| digits.bytes().all(|b| b.is_ascii_hexdigit()));
    let is_name = !is_number
        && host.len() <= 253
        && host
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_'));
    if !is_name && !is_v4() && !is_v6() {
        let message = "must be a host as in a URL, in lower case and without a port or brackets";
        issues.add(path, code::INVALID, message);
    }
}

pub(crate) fn absolute(issues: &mut Issues, field: &str, path: &str) {
    let clean = path.starts_with('/')
        && path.split('/').all(|part| part != ".." && part != ".")
        && !path.chars().any(char::is_control);
    if !clean || path.len() > 4096 {
        issues.add(
            field,
            code::INVALID,
            "must be an absolute path without . or ..",
        );
    }
}

fn labels(issues: &mut Issues, labels: &Labels) {
    if labels.0.len() > MAX_LABELS {
        issues.add("labels", code::TOO_MANY, format!("at most {MAX_LABELS}"));
    }
}

/// Pins say what the names in the spec mean, so a pin for anything else is a mistake.
fn pins<'a>(issues: &mut Issues, spec: &VmSpec, pins: impl Iterator<Item = &'a Name>) {
    let named: BTreeSet<_> = spec.image_names().collect();
    for pin in pins.filter(|pin| !named.contains(pin)) {
        issues.add(
            format!("pins.{pin}"),
            code::INVALID,
            "the spec does not name this image",
        );
    }
}

macro_rules! validate {
    ($($type:ty: |$value:ident, $issues:ident| $check:block)*) => {
        $(impl $crate::Validate for $type {
            fn validate(&self) -> Result<(), Vec<::roost_spec::FieldError>> {
                let ($value, mut issues) = (self, ::roost_spec::Issues::default());
                let $issues = &mut issues;
                $check
                issues.finish()
            }
        })*
    };
}

pub(crate) use validate;

validate! {
    CreateVm: |create, issues| {
        labels(issues, &create.labels);
        prefixed(issues, "spec", create.spec.validate());
        pins(issues, &create.spec, create.pins.keys());
    }

    PatchVm: |patch, issues| {
        if let Some(given) = &patch.labels {
            labels(issues, given);
        }
    }

    CloneVm: |clone, issues| { labels(issues, &clone.labels); }

    PlanRequest: |plan, issues| { prefixed(issues, "spec", plan.spec.validate()); }

    RestoreBackup: |restore, issues| {
        labels(issues, &restore.labels);
        prefixed(issues, "spec", restore.spec.validate());
        if restore.spec.delegate.is_some() {
            let message = "a restore gives a VM no rights; give them to it afterwards";
            issues.add("spec.delegate", code::CONFLICT, message);
        }
        if restore.spec.placement.target != PlacementTarget::Auto {
            let message = "leave it out, because the VM comes to the node that has the backup";
            issues.add("spec.placement.target", code::CONFLICT, message);
        }
        for (name, disk) in &restore.spec.disks {
            if disk.source != DiskSource::Blank || disk.size.is_none() {
                let message = "must be blank and have a size, because its content comes from the backup";
                issues.add(format!("spec.disks.{name}"), code::INVALID, message);
            }
        }
    }

    RestoreVm: |_restore, _issues| {}

    BackupVm: |backup, issues| {
        if backup.graceful_seconds.is_some_and(|seconds| seconds > MAX_GRACEFUL_SECONDS) {
            let message = format!("must be at most {MAX_GRACEFUL_SECONDS}");
            issues.add("gracefulSeconds", code::OUT_OF_RANGE, message);
        }
        if backup.graceful_seconds.is_some() && !backup.stop {
            issues.add("gracefulSeconds", code::CONFLICT, "only with stop");
        }
    }

    NodeSettings: |settings, issues| {
        let capacity = &settings.capacity;
        for (path, times, most) in [
            ("capacity.cpuOvercommit", capacity.cpu_overcommit, Overcommit::MAX_CPU),
            ("capacity.memoryOvercommit", capacity.memory_overcommit, Overcommit::MAX_MEMORY),
        ] {
            if times.is_some_and(|times| times > most) {
                issues.add(path, code::OUT_OF_RANGE, format!("must be at most {most}"));
            }
        }
        if capacity.host_reserve_mib.is_some_and(|reserve| reserve < LEAST_HOST_RESERVE) {
            let message = format!("must be at least {LEAST_HOST_RESERVE}");
            issues.add("capacity.hostReserveMib", code::OUT_OF_RANGE, message);
        }
        if (settings.shutdown_timeout_seconds).is_some_and(|limit| limit > MAX_SHUTDOWN_SECONDS) {
            let message = format!("must be at most {MAX_SHUTDOWN_SECONDS}");
            issues.add("shutdownTimeoutSeconds", code::OUT_OF_RANGE, message);
        }
        if let Some(PortRange { first, last }) = settings.forward_ports {
            if first < 1024 {
                issues.add("forwardPorts.first", code::OUT_OF_RANGE, "must be at least 1024");
            }
            if last < first {
                let message = format!("must be at least {first}, the first one");
                issues.add("forwardPorts.last", code::OUT_OF_RANGE, message);
            }
        }
        if settings.images.max_size_gib == Some(GiB(0)) {
            issues.add("images.maxSizeGib", code::OUT_OF_RANGE, "must be at least 1");
        }
        // A new VM needs an image for a moment before anything shows that it does.
        if settings.images.keep_unused_hours == Some(0) {
            issues.add("images.keepUnusedHours", code::OUT_OF_RANGE, "must be at least 1");
        }
        for (index, name) in settings.images.private_hosts.iter().enumerate() {
            host(issues, &format!("images.privateHosts.{index}"), name);
        }
        if let Some(relay) = &settings.relay {
            url(issues, "relay.url", &relay.url, RELAY);
            if let RelayTls::Files { cert, key } = &relay.tls {
                absolute(issues, "relay.tls.files.cert", cert);
                absolute(issues, "relay.tls.files.key", key);
            }
            let limits = relay.limits;
            for (path, limit) in [
                ("relay.limits.maxConnections", limits.max_connections),
                ("relay.limits.connectionsPerEndpoint", limits.connections_per_endpoint),
                ("relay.limits.bytesPerSecond", limits.bytes_per_second),
            ] {
                if limit == 0 {
                    issues.add(path, code::OUT_OF_RANGE, "must be at least 1");
                }
            }
        }
        // What decides about rights, or about which node takes a VM, is settled before the VM has a
        // node. The pattern names every field, so that nobody adds such a one here by accident.
        let VmDefaults {
            agent: AgentDefaults { install: _ },
            stop: StopDefaults { graceful_timeout_seconds: _ },
        } = &settings.defaults;
        prefixed(issues, "defaults", validate_defaults(&settings.defaults));
    }

    FleetSettings: |settings, issues| {
        let FleetSettings { defaults, limits, project_limits } = settings;
        prefixed(issues, "defaults", validate_defaults(defaults));
        prefixed(issues, "limits", validate_limits(limits));
        for (project, of_project) in project_limits {
            let path = format!("projectLimits.{project}");
            prefixed(issues, &path, validate_limits(of_project));
            if let (Some(all), Some(own)) = (&limits.agent.install, &of_project.agent.install)
                && !own.is_empty()
                && own.is_disjoint(all)
            {
                let message = "the limits of the fleet allow none of this, so the project could \
                               have no VM";
                issues.add(format!("{path}.agent.install"), code::CONFLICT, message);
            }
        }
    }

    Manifest: |manifest, issues| {
        if manifest.version != Manifest::VERSION {
            issues.add(
                "version",
                code::UNSUPPORTED,
                format!("this release reads version {}", Manifest::VERSION),
            );
        }
        // The node that gets an image refuses its labels.
        for found in COLLECTIONS.iter().filter(|found| found.kind != Kind::Image) {
            (found.check)(manifest, issues);
        }
        for (name, vm) in &manifest.vms {
            prefixed(issues, &format!("vms.{name}"), vm.put().validate());
        }
        for (name, vm) in &manifest.vms {
            if vm.spec.on_expire == Some(OnExpire::Delete) {
                let message = "the next look at the manifest would make the VM again";
                issues.add(format!("vms.{name}.spec.onExpire"), code::CONFLICT, message);
            }
        }
        if let Some(settings) = &manifest.fleet_settings {
            prefixed(issues, "fleetSettings", settings.validate());
        }
        if let Some(settings) = &manifest.node_settings {
            prefixed(issues, "nodeSettings", settings.validate());
        }
        for (name, image) in &manifest.images {
            let path = |field: &str| format!("images.{name}.{field}");
            match &image.source {
                ManifestImageSource::Url(address) => {
                    url(issues, &path("source.url"), address, IMAGE);
                    if image.sha256.is_none() {
                        issues.add(path("sha256"), code::REQUIRED, "a download needs a digest");
                    }
                }
                ManifestImageSource::File(file) => absolute(issues, &path("source.file"), file),
            }
        }
    }
}

impl Validate for VmSpec {
    fn validate(&self) -> Result<(), Vec<FieldError>> {
        roost_spec::validate(self)
    }
}

impl<S: Validate> Validate for PutRequest<S> {
    fn validate(&self) -> Result<(), Vec<FieldError>> {
        let mut issues = Issues::default();
        labels(&mut issues, &self.labels);
        prefixed(&mut issues, "spec", self.spec.validate());
        issues.finish()
    }
}

impl<S: Validate> Validate for PutKey<S> {
    fn validate(&self) -> Result<(), Vec<FieldError>> {
        let mut issues = Issues::default();
        labels(&mut issues, &self.labels);
        prefixed(&mut issues, "spec", self.spec.validate());
        issues.finish()
    }
}

#[cfg(test)]
mod tests {
    use roost_auth::{GrantSpec, ProjectSpec, Signer as _, SoftwareKey};
    use serde::de::DeserializeOwned;
    use serde_json::{Value, json};

    use super::*;
    use crate::{ImageSpec, StoragePoolSpec};

    /// `path code` of every problem.
    fn problems<T: Validate + DeserializeOwned>(object: Value) -> Vec<String> {
        let object: T = serde_json::from_value(object).unwrap();
        object
            .validate()
            .err()
            .into_iter()
            .flatten()
            .map(|error| format!("{} {}", error.path, error.code))
            .collect()
    }

    const NONE: [&str; 0] = [];

    fn too_many_labels() -> Value {
        let labels = (0..=MAX_LABELS).map(|n| (format!("l{n}"), json!("")));
        labels.collect()
    }

    #[test]
    fn a_project_cannot_give_its_vms_what_no_vm_may_have() {
        let project =
            |seconds: u32| json!({ "defaults": { "stop": { "gracefulTimeoutSeconds": seconds } } });
        assert_eq!(problems::<ProjectSpec>(project(3600)), NONE);
        assert_eq!(
            problems::<ProjectSpec>(project(3601)),
            ["defaults.stop.gracefulTimeoutSeconds out_of_range"]
        );
    }

    #[test]
    fn a_create_names_what_it_pins() {
        let digest = "0".repeat(64);
        let create = |pin: &str| {
            json!({
                "name": "web",
                "spec": {
                    "cpu": { "vcpus": 0 },
                    "disks": { "root": { "source": { "image": "debian" } } },
                },
                "pins": { pin: digest },
            })
        };
        assert_eq!(
            problems::<CreateVm>(create("debian")),
            ["spec.cpu.vcpus out_of_range"]
        );
        assert_eq!(
            problems::<CreateVm>(create("fedora")),
            ["spec.cpu.vcpus out_of_range", "pins.fedora invalid"]
        );
    }

    #[test]
    fn a_restore_names_no_rights_no_node_and_no_sources_of_disks() {
        let restore = |labels: Value, spec: Value| {
            problems::<RestoreBackup>(json!({
                "name": "web",
                "labels": labels,
                "spec": spec,
                "identity": {
                    "smbiosUuid": "00000000-0000-0000-0000-000000000000",
                    "vmgenid": "00000000-0000-0000-0000-000000000000",
                    "macs": {},
                    "diskSerials": {},
                    "ports": {},
                },
                "access": { "door": "age1", "key": "" },
            }))
        };
        let blank = json!({ "source": "blank", "size": 5 });
        let good = json!({ "disks": { "root": blank } });
        assert_eq!(restore(json!({}), good), NONE);
        let bad = json!({
            "cpu": { "vcpus": 0 },
            "delegate": {},
            "placement": { "target": { "node": "attic" } },
            "disks": {
                "data": { "source": { "volume": "data" } },
                "root": { "source": { "image": "debian" }, "size": 5 },
                "swap": { "source": "blank" },
            },
        });
        assert_eq!(
            restore(too_many_labels(), bad),
            [
                "labels too_many",
                "spec.cpu.vcpus out_of_range",
                "spec.disks.swap.size required",
                "spec.delegate conflict",
                "spec.placement.target conflict",
                "spec.disks.data invalid",
                "spec.disks.root invalid",
                "spec.disks.swap invalid",
            ]
        );
    }

    #[test]
    fn only_a_backup_that_stops_the_vm_says_how_long_that_may_take() {
        let backup = |stop: bool, seconds: u32| {
            problems::<BackupVm>(json!({ "stop": stop, "gracefulSeconds": seconds }))
        };
        assert_eq!(problems::<BackupVm>(json!({})), NONE);
        assert_eq!(backup(true, MAX_GRACEFUL_SECONDS), NONE);
        assert_eq!(
            backup(true, MAX_GRACEFUL_SECONDS + 1),
            ["gracefulSeconds out_of_range"]
        );
        assert_eq!(backup(false, 0), ["gracefulSeconds conflict"]);
        assert_eq!(
            backup(false, MAX_GRACEFUL_SECONDS + 1),
            ["gracefulSeconds out_of_range", "gracefulSeconds conflict"]
        );
    }

    #[test]
    fn urls_of_images_are_https_without_credentials() {
        let image = |url: &str| json!({ "url": url, "sha256": "0".repeat(64), "format": "raw" });
        for good in ["https://example.net/x.img", "https://192.0.2.1:8080/a?b=c"] {
            assert_eq!(problems::<ImageSpec>(image(good)), NONE, "{good}");
        }
        for bad in [
            "",
            "file:///etc/shadow",
            "http://example.net/x.img",
            "https://",
            "https:///x",
            "https://user:secret@example.net/x",
            "https://example.net/a b",
            "https://example.net/\n",
            &format!("https://example.net/{}", "x".repeat(MAX_URL)),
        ] {
            assert_eq!(problems::<ImageSpec>(image(bad)), ["url invalid"], "{bad}");
        }
    }

    #[test]
    fn paths_are_absolute_and_plain() {
        for bad in ["", "pools", "/srv/../etc", "/srv/./x", "/srv\n"] {
            assert_eq!(
                problems::<StoragePoolSpec>(json!({ "path": bad })),
                ["path invalid"]
            );
        }
        assert_eq!(
            problems::<StoragePoolSpec>(json!({ "path": "/srv/roost" })),
            NONE
        );
        assert_eq!(problems::<StoragePoolSpec>(json!({})), NONE);
    }

    #[test]
    fn grants_give_guests_nothing_but_vms() {
        let grant = json!({ "project": "lab", "privileges": ["vm.create", "node.rpc"] });
        assert_eq!(problems::<GrantSpec>(grant), ["privileges invalid"]);
        let grant = |weight| json!({ "project": "lab", "ceilings": { "vmCpuWeight": weight } });
        let weightless = problems::<GrantSpec>(grant(0));
        assert_eq!(weightless, ["ceilings.vmCpuWeight out_of_range"]);
        assert_eq!(problems::<GrantSpec>(grant(1)), NONE);
    }

    #[test]
    fn a_relay_without_limits_is_refused() {
        let settings = |limits: Value| {
            json!({ "relay": {
                "bind": "127.0.0.1:0", "url": "https://relay.example.net", "limits": limits,
            } })
        };
        assert_eq!(problems::<NodeSettings>(settings(json!({}))), NONE);
        assert_eq!(
            problems::<NodeSettings>(settings(json!({ "bytesPerSecond": 0 }))),
            ["relay.limits.bytesPerSecond out_of_range"]
        );
    }

    #[test]
    fn a_relay_reads_its_certificate_from_absolute_paths() {
        let found = |cert: &str, key: &str| {
            problems::<NodeSettings>(json!({ "relay": {
                "bind": "127.0.0.1:0",
                "url": "https://relay.example.net",
                "tls": { "files": { "cert": cert, "key": key } },
            } }))
        };
        assert_eq!(found("/a", "/b"), NONE);
        assert_eq!(
            found("a", "b"),
            [
                "relay.tls.files.cert invalid",
                "relay.tls.files.key invalid"
            ]
        );
    }

    #[test]
    fn memory_is_given_out_twice_at_most_and_the_host_keeps_some() {
        let settings = |capacity: Value| json!({ "capacity": capacity });
        for (capacity, path) in [
            (
                json!({ "memoryOvercommit": 2.01 }),
                "capacity.memoryOvercommit",
            ),
            (json!({ "hostReserveMib": 127 }), "capacity.hostReserveMib"),
        ] {
            let found = problems::<NodeSettings>(settings(capacity));
            assert_eq!(found, [format!("{path} out_of_range")]);
        }
        let most = json!({ "memoryOvercommit": 2, "hostReserveMib": 128 });
        assert_eq!(problems::<NodeSettings>(settings(most)), NONE);
    }

    #[test]
    fn a_host_is_named_as_a_url_names_it() {
        let settings = |host: &str| json!({ "images": { "privateHosts": [host] } });
        for host in ["images.lan", "nas", "0x.lan", "10.0.0.5", "fd00::5"] {
            assert_eq!(problems::<NodeSettings>(settings(host)), NONE, "{host}");
        }
        for host in [
            "",
            "Images.lan",
            "images.lan:8443",
            "[fd00::5]",
            "FD00::5",
            "https://x",
            "*.lan",
            "10.5",
            "10.0.0.05",
            "0x0a000005",
            "::ffff:10.0.0.5",
        ] {
            let found = problems::<NodeSettings>(settings(host));
            assert_eq!(found, ["images.privateHosts.0 invalid"], "{host}");
        }
        for field in ["maxSizeGib", "keepUnusedHours"] {
            let none = json!({ "images": { field: 0 } });
            let expected = [format!("images.{field} out_of_range")];
            assert_eq!(problems::<NodeSettings>(none), expected);
        }
    }

    #[test]
    fn ports_for_forwards_are_a_range_that_everybody_may_use() {
        let found = |first: u16, last: u16| {
            let range = json!({ "first": first, "last": last });
            problems::<NodeSettings>(json!({ "forwardPorts": range }))
        };
        assert_eq!(found(1024, 1024), NONE);
        assert_eq!(found(1023, 2000), ["forwardPorts.first out_of_range"]);
        assert_eq!(found(2000, 1999), ["forwardPorts.last out_of_range"]);
    }

    #[test]
    fn a_cpu_is_given_out_sixteen_times_at_most() {
        let settings = |times: Value| json!({ "capacity": { "cpuOvercommit": times } });
        for times in [json!(1), json!(1.5), json!(16)] {
            assert_eq!(problems::<NodeSettings>(settings(times)), NONE);
        }
        let too_often = problems::<NodeSettings>(settings(json!(16.01)));
        assert_eq!(too_often, ["capacity.cpuOvercommit out_of_range"]);
        serde_json::from_value::<NodeSettings>(settings(json!(0.5))).unwrap_err();
    }

    #[test]
    fn a_shutdown_ends_before_the_host_forces_it() {
        let settings = |seconds| json!({ "shutdownTimeoutSeconds": seconds });
        assert_eq!(problems::<NodeSettings>(settings(1500)), NONE);
        let too_long = problems::<NodeSettings>(settings(1501));
        assert_eq!(too_long, ["shutdownTimeoutSeconds out_of_range"]);
    }

    #[test]
    fn a_node_has_only_defaults_that_a_vm_can_have() {
        let stop =
            |seconds: u32| json!({ "defaults": { "stop": { "gracefulTimeoutSeconds": seconds } } });
        assert_eq!(problems::<NodeSettings>(stop(3600)), NONE);
        assert_eq!(
            problems::<NodeSettings>(stop(3601)),
            ["defaults.stop.gracefulTimeoutSeconds out_of_range"]
        );
    }

    #[test]
    fn a_limit_that_allows_no_vm_is_refused() {
        let settings = json!({
            "defaults": { "stop": { "gracefulTimeoutSeconds": 3601 } },
            "limits": { "vm": { "vcpus": 0, "memoryMib": 128 } },
            "projectLimits": { "lab": { "vm": { "diskGib": 0, "memoryMib": 127 } } },
        });
        assert_eq!(
            problems::<FleetSettings>(settings),
            [
                "defaults.stop.gracefulTimeoutSeconds out_of_range",
                "limits.vm.vcpus out_of_range",
                "projectLimits.lab.vm.memoryMib out_of_range",
                "projectLimits.lab.vm.diskGib out_of_range",
            ]
        );
        assert_eq!(problems::<FleetSettings>(json!({})), NONE);

        let of_lab = |install: &[&str]| {
            let limits = |install: &[&str]| json!({ "agent": { "install": install } });
            problems::<FleetSettings>(json!({
                "limits": limits(&["on"]), "projectLimits": { "lab": limits(install) },
            }))
        };
        assert_eq!(
            of_lab(&["off"]),
            ["projectLimits.lab.agent.install conflict"]
        );
        assert_eq!(of_lab(&["off", "on"]), NONE);
        assert_eq!(
            of_lab(&[]),
            ["projectLimits.lab.agent.install out_of_range"]
        );
    }

    #[test]
    fn a_manifest_reports_the_entry_that_is_wrong() {
        let manifest = json!({
            "version": 2,
            "storagePools": { "fast": { "spec": { "path": "fast" } } },
            "vms": {
                "job": { "spec": { "onExpire": "delete" } },
                "web": { "spec": { "memory": { "mib": 1 } } },
            },
            "images": {
                "a": { "source": { "url": "https://example.net/a" }, "format": "raw" },
                "b": { "source": { "file": "b.img" }, "format": "raw" },
            },
            "fleetSettings": { "limits": { "vm": { "ttlSeconds": 0 } } },
            "nodeSettings": { "relay": { "bind": "127.0.0.1:0", "url": "relay" } },
        });
        assert_eq!(
            problems::<Manifest>(manifest),
            [
                "version unsupported",
                "storagePools.fast.spec.path invalid",
                "vms.web.spec.memory.mib out_of_range",
                "vms.job.spec.onExpire conflict",
                "fleetSettings.limits.vm.ttlSeconds out_of_range",
                "nodeSettings.relay.url invalid",
                "images.a.sha256 required",
                "images.b.source.file invalid",
            ]
        );
        assert_eq!(problems::<Manifest>(json!({})), NONE);
    }

    #[test]
    fn the_mistakes_in_a_manifest_keep_their_order() {
        let key = SoftwareKey::from_secret(&[7; 32]).unwrap().public();
        let kinds = [
            ("projects", json!({})),
            ("users", json!({})),
            ("groups", json!({})),
            ("roles", json!({ "privileges": [] })),
            (
                "acl",
                json!({ "path": "/", "subject": { "group": "ops" }, "role": "viewer" }),
            ),
            ("tokens", json!({ "owner": "ana", "publicKey": key })),
            ("devices", json!({ "user": "ana", "publicKey": key })),
            ("relays", json!({ "url": "https://relay.example.org" })),
            ("backupKeys", json!({ "recipient": "age1pq1kvzza2" })),
            ("nodes", json!({})),
            ("grants", json!({ "project": "lab" })),
            ("storagePools", json!({})),
            ("volumes", json!({ "size": 8 })),
            ("vms", json!({})),
        ];
        let labels = too_many_labels();
        let mut manifest = json!({ "version": Manifest::VERSION });
        for (kind, spec) in &kinds {
            manifest[kind] = json!({ "x": { "labels": labels, "spec": spec } });
        }
        let expected = kinds.map(|(kind, _)| format!("{kind}.x.labels too_many"));
        assert_eq!(problems::<Manifest>(manifest), expected);
    }
}
