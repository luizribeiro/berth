use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    net::Ipv4Addr,
};

use roost_auth::GUEST_GRANTABLE;
use roost_caps::Cap;
use roost_types::{
    Blake3, GiB, MAX_GRACEFUL_SECONDS, MIN_IDLE_TIMEOUT_SECONDS, MIN_MEMORY, MiB, Name,
    NetworkName, OnExpire,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    CloudInitSpec, CompleteSpec, CpuModel, DiskSource, DiskSpec, FirmwareSpec,
    MAX_EPHEMERAL_SECONDS, NicSpec, PlacementSpec, PlacementTarget, RunStrategy, VmSpec,
    lifetime::Words, path,
};

pub const MAX_DISKS: usize = 16;
pub const MAX_NICS: usize = 8;
pub const MAX_FORWARDS: usize = 64;
pub const MAX_SSH_KEYS: usize = 64;
/// In bytes, for one key or for the user data.
pub const MAX_CLOUD_INIT_TEXT: usize = 64 << 10;
/// A hundred years, so that the end is a time that every program can show.
pub const MAX_TTL_SECONDS: u64 = 100 * 366 * 24 * 60 * 60;
const MAX_MEMORY: MiB = MiB(16 << 20);
/// What systemd takes for a unit.
const CPU_WEIGHTS: std::ops::RangeInclusive<u16> = 1..=10_000;
const MAX_DISK: GiB = GiB(64 << 10);

/// The values of [`FieldError::code`].
pub mod code {
    pub const REQUIRED: &str = "required";
    pub const INVALID: &str = "invalid";
    pub const OUT_OF_RANGE: &str = "out_of_range";
    pub const TOO_LONG: &str = "too_long";
    pub const TOO_MANY: &str = "too_many";
    pub const DUPLICATE: &str = "duplicate";
    /// Two fields contradict each other.
    pub const CONFLICT: &str = "conflict";
    /// Valid, but this release cannot do it.
    pub const UNSUPPORTED: &str = "unsupported";
    /// Valid, but more than the fleet, the project or the node allows.
    pub const OVER_LIMIT: &str = "over_limit";
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct FieldError {
    /// Dotted path from the spec's root, such as `disks.root.size`. Empty for the whole object.
    pub path: String,
    pub code: String,
    pub message: String,
}

impl FieldError {
    pub fn unsupported(path: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            code: code::UNSUPPORTED.to_owned(),
            message: message.into(),
        }
    }
}

impl fmt::Display for FieldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.path.is_empty() {
            return f.write_str(&self.message);
        }
        write!(f, "{}: {}", self.path, self.message)
    }
}

/// Collects everything that is wrong with an object, so its author can fix it in one go.
#[derive(Clone, Debug, Default)]
pub struct Issues(Vec<FieldError>);

impl Issues {
    pub fn add(&mut self, path: impl Into<String>, code: &str, message: impl Into<String>) {
        self.0.push(FieldError {
            path: path.into(),
            code: code.to_owned(),
            message: message.into(),
        });
    }

    pub fn finish(self) -> Result<(), Vec<FieldError>> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(self.0)
        }
    }
}

/// Checks what the types cannot express, and reports every problem at once. What is left out is not
/// a problem, because [`crate::resolve`] fills it in.
pub fn validate(spec: &VmSpec) -> Result<(), Vec<FieldError>> {
    let mut issues = Issues::default();
    lifetime(spec, &mut issues);
    hardware(spec, &mut issues);
    disks(&spec.disks, &mut issues);
    if let Some(wanted) = &spec.nics {
        nics(wanted, &mut issues);
    }
    forwards(spec, &mut issues);
    if let Some(cloud_init) = &spec.cloud_init {
        guest(cloud_init, &mut issues);
    }
    placement(spec, &spec.placement, &mut issues);
    if let Some(delegate) = &spec.delegate {
        for privilege in &delegate.privileges {
            if !GUEST_GRANTABLE.contains(privilege) {
                issues.add(
                    "delegate.privileges",
                    code::INVALID,
                    format!("a guest can never get {privilege}"),
                );
            }
        }
    }
    issues.finish()
}

/// The fields that say how long the VM lives. There are rules that need more than the spec, in
/// [`crate::resolve`] and [`crate::rewrite`].
fn lifetime(spec: &VmSpec, issues: &mut Issues) {
    let words = Words::of(spec);
    for (path, value, range) in [
        (
            path::IDLE_TIMEOUT,
            words.idle,
            MIN_IDLE_TIMEOUT_SECONDS..=MAX_EPHEMERAL_SECONDS,
        ),
        (
            path::KEEP_STOPPED,
            words.keep_stopped,
            0..=MAX_EPHEMERAL_SECONDS,
        ),
        // A VM may have one from before there was a limit of days.
        (path::DELETE_AFTER, words.delete_after, 1..=MAX_TTL_SECONDS),
        (path::TTL_SECONDS, words.ttl, 1..=MAX_TTL_SECONDS),
    ] {
        if value.is_some_and(|seconds| !range.contains(&seconds)) {
            let message = format!("must be {} to {}", range.start(), range.end());
            issues.add(path, code::OUT_OF_RANGE, message);
        }
    }
    if words.on_expire == Some(OnExpire::Delete) {
        issues.add(
            path::ON_EXPIRE,
            code::UNSUPPORTED,
            "`delete` is not taken any more; leave out this and ttlSeconds, and say with \
             deleteAfterSeconds how long after its creation the VM is deleted; an older `roost` \
             says this for `--delete-after`; update that one",
        );
    }
    let mut contradicts = |path, message: &str| issues.add(path, code::CONFLICT, message);
    let is_stopped = words.on_expire == Some(OnExpire::Stop);
    let stays = words.persistent == Some(true) || is_stopped;
    if is_stopped && words.persistent == Some(false) {
        contradicts(
            path::ON_EXPIRE,
            "only a persistent VM is stopped at its end",
        );
    } else if words.ttl.is_some()
        && !stays
        && (words.persistent == Some(false) || words.has_timer())
    {
        contradicts(
            path::TTL_SECONDS,
            "only a persistent VM is stopped at a time; deleteAfterSeconds is the end of an \
             ephemeral one",
        );
    }
    if stays {
        for (path, _) in words.timers().iter().filter(|(_, value)| value.is_some()) {
            contradicts(
                path,
                "a persistent VM stays; leave this out, or make it ephemeral",
            );
        }
    }
    if spec.protected == Some(true) && words.is_ephemeral() == Some(true) {
        contradicts(
            path::PROTECTED,
            "an ephemeral VM is deleted by itself, so it cannot be protected; set persistent to \
             true as well to keep it, or this to false",
        );
    }
    if spec.autostart.enabled == Some(true) {
        let path = "autostart.enabled";
        if spec.run_strategy == Some(RunStrategy::Halted) {
            issues.add(path, code::CONFLICT, "runStrategy keeps the VM stopped");
        }
    }
    // Whoever says when the VM should start wants it to.
    if spec.autostart.enabled.is_none() && spec.autostart.order != 0 {
        issues.add(
            "autostart.enabled",
            code::REQUIRED,
            "must be true for the VM to start with its host",
        );
    }
    let graceful = spec.stop.graceful_timeout_seconds;
    if graceful.is_some_and(|seconds| seconds > MAX_GRACEFUL_SECONDS) {
        issues.add(
            "stop.gracefulTimeoutSeconds",
            code::OUT_OF_RANGE,
            format!("must be at most {MAX_GRACEFUL_SECONDS}"),
        );
    }
}

fn hardware(spec: &VmSpec, issues: &mut Issues) {
    if (spec.cpu.vcpus).is_some_and(|vcpus| !(1..=255).contains(&vcpus)) {
        issues.add("cpu.vcpus", code::OUT_OF_RANGE, "must be 1 to 255");
    }
    if (spec.cpu.weight).is_some_and(|weight| !CPU_WEIGHTS.contains(&weight)) {
        let (least, most) = (CPU_WEIGHTS.start(), CPU_WEIGHTS.end());
        let message = format!("must be {least} to {most}");
        issues.add(path::CPU_WEIGHT, code::OUT_OF_RANGE, message);
    }
    match &spec.cpu.model {
        Some(CpuModel::Common(_)) => issues.add(
            "cpu.model",
            code::UNSUPPORTED,
            "a common CPU is only needed to move VMs while they run, which roost cannot do yet",
        ),
        Some(CpuModel::Named(model)) => {
            if let Some(problem) = model.problem() {
                issues.add("cpu.model", code::INVALID, problem);
            }
        }
        None | Some(CpuModel::Host) => {}
    }
    if (spec.memory.mib).is_some_and(|mib| !(MIN_MEMORY..=MAX_MEMORY).contains(&mib)) {
        issues.add(
            "memory.mib",
            code::OUT_OF_RANGE,
            format!("must be {} to {}", MIN_MEMORY.0, MAX_MEMORY.0),
        );
    }
    let FirmwareSpec {
        kind: _,
        secure_boot,
    } = spec.firmware;
    if secure_boot {
        issues.add(
            "firmware.secureBoot",
            code::UNSUPPORTED,
            "Secure Boot is not supported yet",
        );
    }
}

fn disks(disks: &BTreeMap<Name, DiskSpec>, issues: &mut Issues) {
    if disks.len() > MAX_DISKS {
        issues.add("disks", code::TOO_MANY, format!("at most {MAX_DISKS}"));
    }
    let mut orders = BTreeSet::new();
    let mut volumes = BTreeSet::new();
    for (name, disk) in disks {
        let path = |field: &str| format!("disks.{name}.{field}");
        if disk
            .size
            .is_some_and(|size| !(GiB(1)..=MAX_DISK).contains(&size))
        {
            issues.add(
                path("size"),
                code::OUT_OF_RANGE,
                format!("must be 1 to {}", MAX_DISK.0),
            );
        }
        if disk.boot_order.is_some_and(|order| !orders.insert(order)) {
            issues.add(path("bootOrder"), code::DUPLICATE, "used by another disk");
        }
        match &disk.source {
            DiskSource::Image(_) => {}
            DiskSource::Blank => {
                if disk.size.is_none() {
                    issues.add(path("size"), code::REQUIRED, "a blank disk needs a size");
                }
                if disk.read_only {
                    issues.add(
                        path("readOnly"),
                        code::CONFLICT,
                        "a blank disk that cannot be written is useless",
                    );
                }
            }
            DiskSource::Volume(volume) => {
                if disk.size.is_some() {
                    issues.add(path("size"), code::CONFLICT, "the volume has its own size");
                }
                if disk.storage != Name::default_storage() {
                    issues.add(
                        path("storage"),
                        code::CONFLICT,
                        "the volume already is in a storage pool",
                    );
                }
                if !volumes.insert(volume) {
                    issues.add(
                        path("source"),
                        code::DUPLICATE,
                        "the volume is attached twice",
                    );
                }
            }
        }
    }
}

fn nics(nics: &BTreeMap<Name, NicSpec>, issues: &mut Issues) {
    if nics.len() > MAX_NICS {
        issues.add("nics", code::TOO_MANY, format!("at most {MAX_NICS}"));
    }
    let mut macs = BTreeSet::new();
    for (name, nic) in nics {
        if nic.network != NetworkName::user() {
            issues.add(
                format!("nics.{name}.network"),
                code::UNSUPPORTED,
                format!("only {} is supported yet", NetworkName::user()),
            );
        }
        let Some(mac) = nic.mac else { continue };
        let path = format!("nics.{name}.mac");
        if !mac.is_unicast() || mac.as_bytes() == &[0; 6] {
            issues.add(path, code::INVALID, "must be the address of one interface");
        } else if !macs.insert(mac) {
            issues.add(path, code::DUPLICATE, "used by another interface");
        }
    }
}

fn forwards(spec: &VmSpec, issues: &mut Issues) {
    if spec.forwards().count() > MAX_FORWARDS {
        issues.add(
            "nics",
            code::TOO_MANY,
            format!("at most {MAX_FORWARDS} port forwards"),
        );
        return;
    }
    let mut taken: Vec<(_, Ipv4Addr, u16)> = Vec::new();
    for (nic, name, forward) in spec.forwards() {
        let path = |field: &str| format!("nics.{nic}.forwards.{name}.{field}");
        let address = forward.host_address;
        if address.is_multicast() || address.is_broadcast() {
            issues.add(
                path("hostAddress"),
                code::INVALID,
                "must be an address of the host",
            );
        }
        if forward.guest_port == 0 {
            issues.add(path("guestPort"), code::OUT_OF_RANGE, "must be 1 to 65535");
        }
        match forward.host_port {
            None => {}
            Some(0) => issues.add(
                path("hostPort"),
                code::OUT_OF_RANGE,
                "must be 1 to 65535; leave it out for a free port",
            ),
            Some(port) => {
                let overlaps = |&(protocol, other, used): &(_, Ipv4Addr, u16)| {
                    protocol == forward.protocol
                        && used == port
                        && (other == address || other.is_unspecified() || address.is_unspecified())
                };
                if taken.iter().any(overlaps) {
                    issues.add(path("hostPort"), code::DUPLICATE, "used by another forward");
                }
                taken.push((forward.protocol, address, port));
            }
        }
    }
}

/// As sshd reads the line: options may come first, and a comment last. sshd skips every other line
/// without a word, and then nobody can log in.
fn has_public_key(line: &str) -> bool {
    const KINDS: [&str; 4] = ["ssh-", "ecdsa-sha2-", "sk-ssh-", "sk-ecdsa-sha2-"];
    let words: Vec<_> = line.split_whitespace().collect();
    words.windows(2).any(|pair| {
        let data = pair[1].trim_end_matches('=');
        let symbol = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/');
        KINDS.iter().any(|kind| pair[0].starts_with(kind))
            && pair[1].len().is_multiple_of(4)
            && pair[1].len() - data.len() <= 2
            // The data begins with the length of the kind, which takes four bytes.
            && data.starts_with("AAAA")
            && data.bytes().all(symbol)
    })
}

fn guest(cloud_init: &CloudInitSpec, issues: &mut Issues) {
    if let Some(hostname) = &cloud_init.hostname {
        let label = |label: &str| {
            let bytes = label.as_bytes();
            (1..=63).contains(&bytes.len())
                && bytes
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
                && !label.starts_with('-')
                && !label.ends_with('-')
        };
        if hostname.len() > 253 || !hostname.split('.').all(label) {
            issues.add("cloudInit.hostname", code::INVALID, "must be a host name");
        }
    }
    if cloud_init
        .user
        .as_ref()
        .is_some_and(|user| user.as_str().len() > 32)
    {
        issues.add("cloudInit.user", code::TOO_LONG, "at most 32 characters");
    }

    let keys = &cloud_init.ssh_authorized_keys;
    if keys.len() > MAX_SSH_KEYS {
        issues.add(
            "cloudInit.sshAuthorizedKeys",
            code::TOO_MANY,
            format!("at most {MAX_SSH_KEYS}"),
        );
    }
    for (index, key) in keys.iter().enumerate() {
        let path = format!("cloudInit.sshAuthorizedKeys.{index}");
        if key.len() > MAX_CLOUD_INIT_TEXT {
            issues.add(path, code::TOO_LONG, "this is not a public key");
        } else if key.chars().any(char::is_control) || !has_public_key(key) {
            issues.add(
                path,
                code::INVALID,
                "must be the one line of a public key, such as `ssh-ed25519 AAAA… name`",
            );
        }
    }

    let Some(user_data) = &cloud_init.user_data else {
        return;
    };
    if user_data.len() > MAX_CLOUD_INIT_TEXT {
        issues.add(
            "cloudInit.userData",
            code::TOO_LONG,
            format!("at most {MAX_CLOUD_INIT_TEXT} bytes"),
        );
    }
    if cloud_init.user.is_some() || !keys.is_empty() {
        issues.add(
            "cloudInit.userData",
            code::CONFLICT,
            "replaces `user` and `sshAuthorizedKeys`; set them inside of it",
        );
    }
}

fn placement(spec: &VmSpec, placement: &PlacementSpec, issues: &mut Issues) {
    if placement.require.backend.is_some() && placement.prefer.backend.is_some() {
        issues.add(
            "placement.prefer.backend",
            code::CONFLICT,
            "choose a required backend or a preferred one",
        );
    }
    if let PlacementTarget::Node(node) = &placement.target
        && placement.require.not_on.contains(node)
    {
        issues.add(
            "placement.require.notOn",
            code::CONFLICT,
            format!("excludes the target {node}"),
        );
    }
    if let (Some(own), Some(required)) = (spec.arch, placement.require.arch)
        && own != required
    {
        issues.add(
            "placement.require.arch",
            code::CONFLICT,
            format!("the VM is {own}"),
        );
    }
    // Only a complete spec says for certain whether the guest may run VMs.
    let excluded = spec.cpu.nested.map(|nested| match nested {
        true => (Cap::NestedOff, "cpu.nested is true"),
        false => (Cap::Nested, "cpu.nested is not true"),
    });
    if let Some((cap, why)) = excluded
        && placement.require.capabilities.contains(&cap.into())
    {
        issues.add(
            "placement.require.capabilities",
            code::CONFLICT,
            format!("{cap}: {why}"),
        );
    }
}

/// Digest of the spec as canonical JSON. A field that later releases add does not change it while
/// the field is null.
pub fn spec_hash(spec: &CompleteSpec) -> Blake3 {
    Blake3::of(&canonical_json(spec))
}

/// JSON with one form for equal values: sorted keys, no whitespace, no null fields. `T` must not
/// contain floats and must have string keys.
pub(crate) fn canonical_json<T: Serialize>(value: &T) -> Vec<u8> {
    let value = serde_json::to_value(value).expect("only string keys");
    sorted(value).to_string().into_bytes()
}

/// Sorts explicitly, because a dependency may switch serde_json to insertion order.
fn sorted(value: Value) -> Value {
    match value {
        Value::Object(fields) => {
            let fields: BTreeMap<_, _> = fields
                .into_iter()
                .filter(|(_, value)| !value.is_null())
                .map(|(key, value)| (key, sorted(value)))
                .collect();
            fields.into_iter().collect()
        }
        Value::Array(items) => items.into_iter().map(sorted).collect(),
        scalar => scalar,
    }
}
