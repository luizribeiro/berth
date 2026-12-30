//! The disks, ports and keys that `vm set` gives a VM or takes from it, one at a time.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Context as _;
use roost_api::{ListQuery, NoBody, NoPath, Vm, ops};
use roost_client::Client;
use roost_spec::{DiskSource, ImageRef, NicSpec, PortForward, VmSpec};
use roost_types::{GiB, Name, NodeId, Protocol, Sha256};
use serde_json::{Value, json};

use super::{
    set::field,
    spec::{DiskOption, ForwardOption, public_keys},
};
use crate::exit::usage;

#[derive(Debug, Default, clap::Args)]
pub struct PartOptions {
    /// Give the VM another disk, as NAME=20G for a blank one, or NAME=volume:VOLUME, or
    /// NAME=image:IMAGE. For a disk that it has, NAME=20G is the size to grow to, and a size alone
    /// is that of the disk `root`. A disk on an image must be writable for the guest to see it grow.
    #[arg(long, value_name = "NAME=SOURCE")]
    disk: Vec<DiskOption>,
    /// Take this disk away. What is on it stays: a volume that was attached is free again, and any
    /// other disk becomes a volume.
    #[arg(long, value_name = "NAME")]
    remove_disk: Vec<Name>,
    /// Make a port of the guest a port of the host, as 8080:80, or 80 for any free port. If the guest's
    /// port has one already, this one takes its place. The host listens on 127.0.0.1 unless you put
    /// an address in front, as 0.0.0.0:8080:80.
    #[arg(long, value_name = "[[ADDRESS:]HOST:]GUEST")]
    forward: Vec<ForwardOption>,
    /// Do not forward this port of the guest any more, given by its number or by the name that `vm
    /// show` has for it.
    #[arg(long, value_name = "GUEST|NAME")]
    remove_forward: Vec<Forwarded>,
    /// The file of a public key that may log in from now on, such as ~/.ssh/id_ed25519.pub. This and
    /// its removal reach a guest with Roost's agent at once. Another one reads its keys only when it
    /// boots for the first time. The first key that a VM gets can make a system that ran before set
    /// itself up anew at the next start.
    #[arg(long, value_name = "FILE")]
    ssh_key: Vec<String>,
    /// Do not give this key to the guest any more. It is named by its file or as `vm show` names it,
    /// which is by the comment at its end, such as ana@laptop. If the guest had it at its first boot,
    /// it is in ~/.ssh/authorized_keys there too, and stays valid until somebody removes it from that
    /// file.
    #[arg(long, value_name = "FILE|NAME")]
    remove_ssh_key: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Forwarded {
    Port(u16),
    Name(Name),
}

impl std::str::FromStr for Forwarded {
    type Err = roost_types::ParseError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.parse() {
            Ok(port) => Ok(Self::Port(port)),
            Err(_) => text.parse().map(Self::Name),
        }
    }
}

impl std::fmt::Display for Forwarded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Port(port) => port.fmt(f),
            Self::Name(name) => name.fmt(f),
        }
    }
}

/// What the options say, with the content of the files that they name.
#[derive(Debug)]
pub struct Parts<'a> {
    options: &'a PartOptions,
    pub(super) keys: Vec<String>,
    /// A key that is given by its name is found among those that the VM has.
    unwanted_keys: Vec<Unwanted<'a>>,
}

#[derive(Debug)]
enum Unwanted<'a> {
    Keys(Vec<String>),
    Name(&'a str),
}

impl PartOptions {
    pub fn is_given(&self) -> bool {
        let Self {
            disk,
            remove_disk,
            forward,
            remove_forward,
            ssh_key,
            remove_ssh_key,
        } = self;
        !(disk.is_empty()
            && remove_disk.is_empty()
            && forward.is_empty()
            && remove_forward.is_empty()
            && ssh_key.is_empty()
            && remove_ssh_key.is_empty())
    }

    pub fn removes_keys(&self) -> bool {
        !self.remove_ssh_key.is_empty()
    }

    pub fn read(&self) -> anyhow::Result<Parts<'_>> {
        let mut keys = Vec::new();
        for path in &self.ssh_key {
            keys.extend(public_keys(path)?);
        }
        let unwanted = self.remove_ssh_key.iter().map(|key| match key {
            path if path.ends_with(".pub") => public_keys(path).map(Unwanted::Keys),
            name => Ok(Unwanted::Name(name)),
        });
        Ok(Parts {
            options: self,
            keys,
            unwanted_keys: unwanted.collect::<anyhow::Result<_>>()?,
        })
    }

    /// What the images of new disks are on the node of the VM. A name can mean something else on
    /// another one, or tomorrow, so the node takes only digests.
    pub async fn images(&self, client: &Client, vm: &Vm) -> anyhow::Result<BTreeMap<Name, Sha256>> {
        let names = self.disk.iter().filter_map(|disk| match disk {
            DiskOption::From(_, DiskSource::Image(ImageRef::Name(image))) => Some(image),
            _ => None,
        });
        let names: BTreeSet<_> = names.collect();
        if names.is_empty() {
            return Ok(BTreeMap::new());
        }
        let list = client.call(&ops::IMAGE_LIST, NoPath {}, ListQuery::default(), NoBody);
        let list = list.await?.items;
        let node: &NodeId = &vm.status.node.id;
        let digest = |name: &Name| {
            let mut images = list.iter();
            let found =
                images.find(|image| image.metadata.name == *name && image.status.node == *node);
            found.map(|image| image.spec.sha256).ok_or_else(|| {
                usage(format!(
                    "the VM is on the node {}, which has no image {name}; `roost image list` shows \
                     what is where",
                    vm.status.node.name
                ))
            })
        };
        let known = names
            .into_iter()
            .map(|name| Ok((name.clone(), digest(name)?)));
        known.collect()
    }
}

impl Parts<'_> {
    /// Adds all of it to a patch for a VM whose spec is `current`.
    pub fn add_to(
        &self,
        patch: &mut Value,
        current: &VmSpec,
        images: &BTreeMap<Name, Sha256>,
    ) -> anyhow::Result<()> {
        self.add_disks(patch, current, images)?;
        self.add_forwards(patch, current)?;
        self.add_keys(patch, current)
    }

    fn add_disks(
        &self,
        patch: &mut Value,
        current: &VmSpec,
        images: &BTreeMap<Name, Sha256>,
    ) -> anyhow::Result<()> {
        let removed = &self.options.remove_disk;
        if let Some(unknown) = removed
            .iter()
            .find(|name| !current.disks.contains_key(name))
        {
            return Err(usage(format!(
                "--remove-disk: the VM has no disk {unknown}"
            )));
        }
        for name in removed {
            put(patch, &["disks", name.as_str()], Value::Null)?;
        }
        for disk in &self.options.disk {
            let root = Name::root_disk();
            let (name, source, size) = match disk {
                DiskOption::RootSize(size) => (&root, None, Some(size)),
                DiskOption::Blank(name, size) => (name, Some(DiskSource::Blank), Some(size)),
                DiskOption::From(name, source) => (name, Some(pinned(source, images)), None),
            };
            if removed.contains(name) {
                return Err(usage(format!("the disk {name} is given and taken away")));
            }
            // Whoever says only a size does not have to know what the disk was made from.
            let source = match (current.disks.get(name).map(|disk| &disk.source), size) {
                (Some(DiskSource::Volume(volume)), Some(size)) => {
                    return Err(usage(format!(
                        "the disk {name} is the volume {volume}, and grows with it: `roost volume \
                         set {volume} --size {size}G`"
                    )));
                }
                (Some(_), Some(_)) => None,
                (None, Some(size)) if source.is_none() => {
                    return Err(usage(format!(
                        "the VM has no disk {name}; name the one that you mean, as NAME={size}G"
                    )));
                }
                _ => source,
            };
            if let Some(source) = source {
                put(patch, &["disks", name.as_str(), "source"], json!(source))?;
            }
            if let Some(GiB(size)) = size {
                put(patch, &["disks", name.as_str(), "size"], json!(size))?;
            }
        }
        Ok(())
    }

    fn add_forwards(&self, patch: &mut Value, current: &VmSpec) -> anyhow::Result<()> {
        let nics = current.nics.iter().flatten();
        let all = nics.clone().flat_map(|(nic, spec)| {
            let forwards = spec.forwards.iter();
            forwards.map(move |(name, forward)| (nic, name, forward))
        });
        let all: Vec<_> = all.collect();
        for wanted in &self.options.remove_forward {
            let is_wanted = |name: &Name, forward: &PortForward| match wanted {
                Forwarded::Port(port) => forward.guest_port == *port,
                Forwarded::Name(wanted) => name == wanted,
            };
            let mut found = false;
            for (nic, name, _) in all
                .iter()
                .filter(|(_, name, forward)| is_wanted(name, forward))
            {
                let path = ["nics", nic.as_str(), "forwards", name.as_str()];
                put(patch, &path, Value::Null)?;
                found = true;
            }
            if !found {
                let what = format!("--remove-forward: the VM forwards no port {wanted}");
                return Err(usage(what));
            }
        }
        let first = nics.clone().next();
        for ForwardOption(forward) in &self.options.forward {
            let is_same = |other: &PortForward| {
                (other.protocol, other.guest_port) == (Protocol::Tcp, forward.guest_port)
            };
            let replaced = all.iter().find(|(_, _, other)| is_same(other));
            let (nic, name) = match (replaced, first) {
                (Some((nic, name, _)), _) => (*nic, (*name).clone()),
                (None, Some((nic, spec))) => (nic, free_name(spec, forward.guest_port)?),
                (None, None) => {
                    return Err(usage("a VM without a network has no ports to forward"));
                }
            };
            let mut value = serde_json::to_value(forward)?;
            // What the patch leaves out stays as it was.
            value["hostPort"] = json!(forward.host_port);
            let path = ["nics", nic.as_str(), "forwards", name.as_str()];
            put(patch, &path, value)?;
        }
        Ok(())
    }

    /// A patch replaces the whole list, so it has to name the keys that stay.
    fn add_keys(&self, patch: &mut Value, current: &VmSpec) -> anyhow::Result<()> {
        if self.keys.is_empty() && self.unwanted_keys.is_empty() {
            return Ok(());
        }
        let mut keys: Vec<String> = match patch.pointer("/cloudInit/sshAuthorizedKeys") {
            Some(keys) => serde_json::from_value::<Option<_>>(keys.clone())?.unwrap_or_default(),
            None => {
                let cloud_init = current.cloud_init.as_ref();
                cloud_init.map_or_else(Vec::new, |known| known.ssh_authorized_keys.clone())
            }
        };
        for unwanted in &self.unwanted_keys {
            let before = keys.len();
            let what = match unwanted {
                Unwanted::Keys(unwanted) => {
                    keys.retain(|key| !unwanted.iter().any(|other| is_same_key(key, other)));
                    "this key"
                }
                Unwanted::Name(name) => {
                    let mut named = keys.iter().filter(|key| key_name(key) == *name);
                    let first = named.next();
                    if named.any(|key| first.is_some_and(|first| !is_same_key(first, key))) {
                        return Err(usage(format!(
                            "--remove-ssh-key: the VM has several keys called {name}; give the file \
                             of the one that you mean, or write its line of `roost -o json vm show` \
                             into one that ends in .pub"
                        )));
                    }
                    keys.retain(|key| key_name(key) != *name);
                    name
                }
            };
            if keys.len() == before {
                return Err(usage(format!(
                    "--remove-ssh-key: the VM does not have {what}; `roost vm show` names the keys \
                     that it has"
                )));
            }
        }
        append_keys(&mut keys, &self.keys);
        put(patch, &["cloudInit", "sshAuthorizedKeys"], json!(keys))
    }
}

fn put(patch: &mut Value, path: &[&str], value: Value) -> anyhow::Result<()> {
    let patch = patch.as_object_mut().context("a patch is an object")?;
    field(patch, path, value)
}

fn pinned(source: &DiskSource, images: &BTreeMap<Name, Sha256>) -> DiskSource {
    match source {
        DiskSource::Image(ImageRef::Name(name)) if let Some(digest) = images.get(name) => {
            DiskSource::Image(ImageRef::Digest(*digest))
        }
        source => source.clone(),
    }
}

/// Somebody may have given the usual name to another port.
fn free_name(nic: &NicSpec, port: u16) -> anyhow::Result<Name> {
    let names = (1..).map(|n| match n {
        1 => format!("port-{port}"),
        n => format!("port-{port}-{n}"),
    });
    let mut names = names.map(|name| name.parse::<Name>());
    let free = names.find(|name| {
        let is_free = |name: &Name| !nic.forwards.contains_key(name);
        name.as_ref().map_or(true, is_free)
    });
    Ok(free.context("a name that Roost chose")??)
}

pub(super) fn append_keys(keys: &mut Vec<String>, additions: &[String]) {
    // A second, unrestricted entry for a key would bypass the options on the first.
    let mut known: BTreeSet<_> = keys.iter().map(|line| split_key(line).0).collect();
    let new: Vec<_> = additions
        .iter()
        .filter(|line| known.insert(split_key(line).0))
        .cloned()
        .collect();
    keys.extend(new);
}

fn split_key(line: &str) -> (&str, &str) {
    // A forced command in the options can itself contain spaces and even a public key.
    let mut quoted = false;
    let mut escaped = false;
    let boundary = |c: char| {
        if c == '"' && !escaped {
            quoted = !quoted;
        }
        escaped = c == '\\';
        !quoted && c.is_ascii_whitespace()
    };
    let line = line.trim();
    let Some((_, rest)) = line.split_once(boundary) else {
        return (line, "");
    };
    let rest = rest.trim_start();
    let blob = if rest.starts_with("AAAA") {
        rest
    } else {
        rest.split_once(char::is_whitespace)
            .map_or(rest, |(_, key)| key.trim_start())
    };
    let (key, comment) = blob.split_once(char::is_whitespace).unwrap_or((blob, ""));
    (key, comment.trim())
}

/// What people know a key by.
pub fn key_name(line: &str) -> &str {
    let (key, comment) = split_key(line);
    if !comment.is_empty() {
        return comment;
    }
    let end = key.char_indices().rev().nth(11).map_or(0, |(at, _)| at);
    &key[end..]
}

fn is_same_key(one: &str, other: &str) -> bool {
    split_key(one).0 == split_key(other).0
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct Line {
        #[command(flatten)]
        parts: PartOptions,
    }

    const ANA: &str = "ssh-ed25519 AAAAana ana@laptop";
    const TOWER: &str = "restrict,command=\"uptime -p\" ssh-ed25519 AAAAtower ana@tower";

    fn current() -> VmSpec {
        let forward = |guest: u16, protocol: &str| json!({ "guestPort": guest, "hostPort": 8080, "protocol": protocol });
        let spec = json!({
            "disks": {
                "data": { "source": "blank", "size": 20 },
                "root": { "source": { "image": "debian-13" }, "size": 10 },
            },
            "nics": { "lan": { "forwards": {
                "port-53": forward(53, "udp"), "site": forward(80, "tcp"),
            } } },
            "cloudInit": { "sshAuthorizedKeys": [ANA, TOWER] },
        });
        serde_json::from_value(spec).unwrap()
    }

    fn patch_of(file: Value, spec: &VmSpec, args: &[&str]) -> anyhow::Result<Value> {
        let options = Line::try_parse_from([&["set"], args].concat())?.parts;
        assert!(options.is_given());
        let images = [("debian-13".parse()?, Sha256::new([7; 32]))].into();
        let mut patch = file;
        options.read()?.add_to(&mut patch, spec, &images)?;
        Ok(patch)
    }

    fn patch(args: &[&str]) -> anyhow::Result<Value> {
        patch_of(json!({}), &current(), args)
    }

    #[test]
    fn disks_come_and_go_one_at_a_time() {
        let args = ["--disk", "logs=5G", "--remove-disk", "data"];
        let expected = json!({ "disks": {
            "data": null, "logs": { "source": "blank", "size": 5 },
        } });
        assert_eq!(patch(&args).unwrap(), expected);

        let volume = patch(&["--disk", "old=volume:backup"]).unwrap();
        let expected = json!({ "old": { "source": { "volume": "backup" } } });
        assert_eq!(volume["disks"], expected);

        for (args, why) in [
            (&["--remove-disk", "tape"][..], "no disk tape"),
            (
                &["--remove-disk", "data", "--disk", "data=5G"],
                "given and taken away",
            ),
        ] {
            let refused = patch(args).unwrap_err().to_string();
            assert!(refused.contains(why), "{refused}");
        }
    }

    #[test]
    fn a_size_is_for_the_disk_that_is_there() {
        let mut spec = current();
        let old = json!({ "source": { "volume": "backup" } });
        (spec.disks).insert("old".parse().unwrap(), serde_json::from_value(old).unwrap());
        let disks = |size: &str| -> anyhow::Result<Value> {
            Ok(patch_of(json!({}), &spec, &["--disk", size])?["disks"].take())
        };
        for (size, expected) in [
            ("20G", json!({ "root": { "size": 20 } })),
            ("root=20G", json!({ "root": { "size": 20 } })),
            ("data=30G", json!({ "data": { "size": 30 } })),
        ] {
            assert_eq!(disks(size).unwrap(), expected);
        }
        let refused = disks("old=30G").unwrap_err();
        let hint = "roost volume set backup --size 30G";
        assert!(refused.to_string().contains(hint), "{refused}");
        spec.disks.clear();
        let disks = |size: &str| patch_of(json!({}), &spec, &["--disk", size]);
        let refused = disks("20G").unwrap_err().to_string();
        assert!(refused.contains("no disk root"), "{refused}");
    }

    #[test]
    fn an_image_is_named_by_what_it_is_now() {
        let source = |image: &str| {
            let patch = patch(&["--disk", &format!("cd=image:{image}")]).unwrap();
            patch["disks"]["cd"]["source"]["image"].clone()
        };
        let digest = format!("sha256:{}", Sha256::new([7; 32]));
        assert_eq!(source("debian-13"), digest.as_str());
        let other = format!("sha256:{}", Sha256::new([8; 32]));
        assert_eq!(source(&other), other.as_str());
    }

    #[test]
    fn a_port_has_one_forward() {
        let forwards = |args: &[&str]| {
            let mut patch = patch(args).unwrap();
            patch["nics"]["lan"]["forwards"].take()
        };
        let tcp = |host: Value, guest: u16| {
            let address = "127.0.0.1";
            json!({ "protocol": "tcp", "hostAddress": address, "hostPort": host, "guestPort": guest })
        };
        let added = json!({ "port-22": tcp(2222.into(), 22), "site": tcp(Value::Null, 80) });
        assert_eq!(
            forwards(&["--forward", "2222:22", "--forward", "80"]),
            added
        );
        let beside = json!({ "port-53-2": tcp(53.into(), 53) });
        assert_eq!(forwards(&["--forward", "53:53"]), beside);

        for gone in ["80", "site"] {
            assert_eq!(
                forwards(&["--remove-forward", gone]),
                json!({ "site": null })
            );
        }
        assert!(patch(&["--remove-forward", "443"]).is_err());
        let moved = ["--remove-forward", "80", "--forward", "81:80"];
        assert_eq!(forwards(&moved), json!({ "site": tcp(81.into(), 80) }));

        let mut alone = current();
        alone.nics = Some(BTreeMap::new());
        let refused = patch_of(json!({}), &alone, &["--forward", "80"]);
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains("without a network"), "{refused}");
    }

    #[test]
    fn a_key_is_added_to_those_that_are_there() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            path.to_str().unwrap().to_owned()
        };
        const EVA: &str = "ssh-ed25519 AAAAeva eva@home";
        let eva = write("eva.pub", EVA);
        let renamed = write("ana.pub", "ssh-ed25519 AAAAana another comment\n");
        let keys = |args: &[&str]| -> anyhow::Result<Value> {
            Ok(patch(args)?["cloudInit"]["sshAuthorizedKeys"].take())
        };
        assert_eq!(
            keys(&["--ssh-key", &eva, "--ssh-key", &renamed]).unwrap(),
            json!([ANA, TOWER, EVA])
        );
        for lost in [&renamed, "ana@laptop"] {
            let left = keys(&["--remove-ssh-key", lost]).unwrap();
            assert_eq!(left, json!([TOWER]), "{lost}");
        }
        assert_eq!(key_name(TOWER), "ana@tower");
        assert_eq!(key_name("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5"), "aC1lZDI1NTE5");
        let swapped = ["--remove-ssh-key", "ana@tower", "--ssh-key", &eva];
        assert_eq!(keys(&swapped).unwrap(), json!([ANA, EVA]));
        // It may be the new key that has to stay.
        let another = "ssh-ed25519 AAAAnew ana@laptop";
        let mut vm = current();
        vm.cloud_init.as_mut().unwrap().ssh_authorized_keys = vec![ANA.into(), another.into()];
        let refused = patch_of(json!({}), &vm, &["--remove-ssh-key", "ana@laptop"]);
        let refused = refused.unwrap_err().to_string();
        assert!(
            refused.contains("several keys called ana@laptop"),
            "{refused}"
        );
        let left = patch_of(json!({}), &vm, &["--remove-ssh-key", &renamed]).unwrap();
        assert_eq!(left["cloudInit"]["sshAuthorizedKeys"], json!([another]));
        let twice = vec![ANA.into(), format!("restrict {ANA}"), TOWER.into()];
        vm.cloud_init.as_mut().unwrap().ssh_authorized_keys = twice;
        let left = patch_of(json!({}), &vm, &["--remove-ssh-key", "ana@laptop"]).unwrap();
        assert_eq!(left["cloudInit"]["sshAuthorizedKeys"], json!([TOWER]));
        // Whoever takes a key away must not believe that it is gone.
        for unknown in [&eva, "ana"] {
            let refused = keys(&["--remove-ssh-key", unknown]).unwrap_err();
            assert!(refused.to_string().contains("does not have"), "{refused}");
        }
    }

    #[test]
    fn options_go_beyond_the_file() {
        let file = json!({
            "disks": { "data": { "bootOrder": 1 } },
            "cloudInit": { "sshAuthorizedKeys": [TOWER] },
        });
        let args = ["--remove-ssh-key", "ana@tower", "--disk", "logs=5G"];
        let merged = patch_of(file, &current(), &args).unwrap();
        let expected = json!({
            "disks": {
                "data": { "bootOrder": 1 }, "logs": { "source": "blank", "size": 5 },
            },
            "cloudInit": { "sshAuthorizedKeys": [] },
        });
        assert_eq!(merged, expected);
    }
}
