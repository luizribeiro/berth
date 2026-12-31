//! What counts for the VMs of a project before anybody has made one.

use std::{convert::Infallible, ops::ControlFlow};

use roost_types::{FieldOrigin, Origins, SettingOrigin};
use serde_json::Value;

use crate::{
    Asker, Level, VmSpec,
    lifetime::WITH_DEFAULT,
    limits::strictest_all,
    path,
    resolve::{EachField, Pick, each_field, fill},
};

/// One field of a VM that has a default or a limit, or something that several VMs have together.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InForce {
    pub path: &'static str,
    /// What a new VM gets that does not say it, if it gets anything then. For a timer, that is an
    /// ephemeral VM, whether new ones are that by default or not.
    pub default: Option<(Value, FieldOrigin)>,
    /// The most that a VM may have, and who says it.
    pub limit: Option<(Value, SettingOrigin)>,
}

struct Paths(Vec<&'static str>);

impl EachField for Paths {
    type Break = Infallible;

    fn field<T: Clone + PartialEq>(
        &mut self,
        path: &'static str,
        _: Pick<T>,
    ) -> ControlFlow<Infallible> {
        self.0.push(path);
        ControlFlow::Continue(())
    }
}

/// For the VM of a person, by the same rules by which it will be made. A guest has less, by its
/// grant.
pub fn in_force(levels: &[Level<'_>]) -> Vec<InForce> {
    let [new, ephemeral] = [None, Some(false)].map(|persistent| {
        let asked = VmSpec {
            persistent,
            ..VmSpec::default()
        };
        let new = fill(asked, Origins::new(), None, Asker::Person, levels);
        let values = serde_json::to_value(&new.spec).unwrap_or_default();
        (values, new.origins)
    });
    let mut limits = strictest_all(levels);
    let mut paths = Paths(Vec::new());
    let ControlFlow::Continue(()) = each_field(&mut paths);
    let with_default = paths.0.into_iter().chain(WITH_DEFAULT).map(|path| {
        let is_timer = path != path::PERSISTENT && WITH_DEFAULT.contains(&path);
        let (values, origins) = if is_timer { &ephemeral } else { &new };
        let value = values.pointer(&format!("/{}", path.replace('.', "/")));
        InForce {
            path,
            default: value.cloned().zip(origins.get(path).copied()),
            limit: limits.remove(path),
        }
    });
    let mut settings: Vec<_> = with_default.collect();
    settings.extend(limits.into_iter().map(|(path, limit)| InForce {
        path,
        default: None,
        limit: Some(limit),
    }));
    settings.retain(|setting| setting.default.is_some() || setting.limit.is_some());
    settings
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use roost_types::{
        AgentDefaults, AgentInstall, AgentLimits, CutBy, GiB, MiB, NoHardEnd, PerNodeLimits,
        SettingLimits, StopDefaults, VmDefaults, VmLimits,
    };
    use serde_json::json;

    use super::*;

    fn count(value: &Value) -> usize {
        match value {
            Value::Object(fields) => fields.values().map(count).sum(),
            _ => 1,
        }
    }

    /// Neither has `..`, so whoever adds a field comes by here.
    const DEFAULTS: VmDefaults = VmDefaults {
        agent: AgentDefaults {
            install: Some(AgentInstall::Off),
        },
        stop: StopDefaults {
            graceful_timeout_seconds: Some(600),
        },
        persistent: Some(false),
        idle_timeout_seconds: Some(1200),
        keep_stopped_seconds: Some(60),
        delete_after_seconds: NoHardEnd,
    };
    fn limits() -> SettingLimits {
        SettingLimits {
            agent: AgentLimits {
                install: Some([AgentInstall::Off].into()),
            },
            vm: VmLimits {
                vcpus: Some(1),
                cpu_weight: Some(50),
                memory_mib: Some(MiB(4096)),
                disk_gib: Some(GiB(100)),
                ttl_seconds: Some(3600),
                persistent: Some(false),
                idle_timeout_seconds: Some(600),
                keep_stopped_seconds: Some(0),
                delete_after_seconds: Some(1800),
            },
            per_node: PerNodeLimits {
                vms: Some(9),
                vcpus: Some(16),
                memory_mib: Some(MiB(32768)),
                disk_gib: Some(GiB(500)),
            },
        }
    }

    #[test]
    fn nothing_that_somebody_can_set_is_left_out() {
        let limits = limits();
        let level = Level::new(SettingOrigin::Fleet, Some(&DEFAULTS), Some(&limits));
        let settings = in_force(&[level]);
        let defaults = settings.iter().filter(|setting| {
            (setting.default.as_ref())
                .is_some_and(|(_, origin)| origin.from == SettingOrigin::Fleet)
        });
        let of_fleet = serde_json::to_value(DEFAULTS).unwrap();
        assert_eq!(defaults.count(), count(&of_fleet), "{settings:?}");
        let of_fleet = serde_json::to_value(&limits).unwrap();
        let limits = settings.iter().filter(|setting| setting.limit.is_some());
        assert_eq!(limits.count(), count(&of_fleet), "{settings:?}");
    }

    #[test]
    fn a_setting_says_what_it_is_and_whose() {
        let limits = limits();
        let node = Level::new(SettingOrigin::Node, None, Some(&limits));
        let fleet = Level::new(SettingOrigin::Fleet, Some(&DEFAULTS), None);
        let settings = in_force(&[node, fleet]);
        let find = |path| {
            settings
                .iter()
                .find(|setting| setting.path == path)
                .unwrap()
        };
        let of = |path| {
            let InForce { default, limit, .. } = find(path).clone();
            (default, limit)
        };
        let built_in = FieldOrigin::from(SettingOrigin::BuiltIn);
        let most = |most: u64| Some((json!(most), SettingOrigin::Node));
        for (path, default, limit) in [
            (
                "stop.gracefulTimeoutSeconds",
                Some((json!(600), SettingOrigin::Fleet.into())),
                None,
            ),
            (
                "cpu.vcpus",
                Some((
                    json!(1),
                    FieldOrigin {
                        cut_by: Some(CutBy::Node),
                        ..built_in
                    },
                )),
                most(1),
            ),
            ("memory.mib", Some((json!(2048), built_in)), most(4096)),
            ("autostart.enabled", Some((json!(false), built_in)), None),
            (
                "agent.install",
                Some((json!("off"), SettingOrigin::Fleet.into())),
                Some((json!(["off"]), SettingOrigin::Node)),
            ),
            (
                "persistent",
                Some((json!(false), SettingOrigin::Fleet.into())),
                Some((json!(false), SettingOrigin::Node)),
            ),
            (
                "deleteAfterSeconds",
                Some((
                    json!(1800),
                    FieldOrigin {
                        from: SettingOrigin::Limit,
                        cut_by: Some(CutBy::Node),
                    },
                )),
                most(1800),
            ),
            // Only a VM that stays is stopped, and here it has to say when.
            ("ttlSeconds", None, most(3600)),
            ("disks", None, most(100)),
        ] {
            assert_eq!(of(path), (default, limit), "{path}");
        }
        // The timers count for whoever makes an ephemeral VM, also where new ones stay by default.
        let timers = VmDefaults {
            persistent: Some(true),
            ..DEFAULTS
        };
        let settings = in_force(&[Level::new(SettingOrigin::Project, Some(&timers), None)]);
        let project = FieldOrigin::from(SettingOrigin::Project);
        for (path, default) in [
            ("persistent", Some((json!(true), project))),
            ("idleTimeoutSeconds", Some((json!(1200), project))),
            ("keepStoppedSeconds", Some((json!(60), project))),
        ] {
            let mut settings = settings.iter();
            let setting = settings.find(|setting| setting.path == path).unwrap();
            assert_eq!(setting.default, default, "{path}");
        }
        // Nobody says anything about these.
        for setting in in_force(&[]) {
            assert!(!["ttlSeconds", "disks", "deleteAfterSeconds"].contains(&setting.path));
            if setting.path == "persistent" {
                assert_eq!(setting.default, Some((json!(false), built_in)));
            }
        }
    }
}
