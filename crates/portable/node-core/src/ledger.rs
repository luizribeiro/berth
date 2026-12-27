use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    net::Ipv4Addr,
    ops::RangeInclusive,
};

use roost_fleet_core::{Capacity, Refusal, RefusalClass};
use roost_spec::{FieldError, Share, ShareLimit};
use roost_types::{Blake3, Millis, Name, Protocol, ReservationId, VmId};

/// The node's only record of promised capacity and host ports. How often the node gives out what it
/// has is up to whoever says what the capacity is. Beyond that, every request is refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ledger {
    capacity: Capacity,
    dynamic: RangeInclusive<u16>,
    entries: BTreeMap<VmId, Entry>,
    /// Ports in the dynamic range that some other program on this host uses.
    foreign: BTreeSet<(Protocol, u16)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    holding: Holding,
    reservation: Option<ReservationId>,
    state: LedgerState,
}

/// Who asked for a VM, and with which request. A repeated request is the same one only if both
/// match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Origin(Blake3);

impl Origin {
    pub fn new(principal: &str, body: &Blake3) -> Self {
        let mut input = body.as_bytes().to_vec();
        input.extend(principal.as_bytes());
        Self(Blake3::of(&input))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Demand {
    pub capacity: Capacity,
    pub ports: Vec<PortDemand>,
    pub project: Name,
    pub share: Share,
    /// For all VMs of the project together.
    pub most: ShareLimit,
}

/// Of the network card and of the forward itself, which is unique only there.
pub type ForwardName = (Name, Name);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortDemand {
    pub forward: ForwardName,
    pub protocol: Protocol,
    pub address: Ipv4Addr,
    /// The ledger chooses one if absent.
    pub port: Option<u16>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct HostPort {
    pub protocol: Protocol,
    pub address: Ipv4Addr,
    pub port: u16,
}

impl HostPort {
    /// The unspecified address stands for all of them.
    fn conflicts(&self, other: &Self) -> bool {
        self.protocol == other.protocol
            && self.port == other.port
            && (self.address == other.address
                || self.address.is_unspecified()
                || other.address.is_unspecified())
    }

    fn conflicts_with_any(&self, others: &[Self]) -> bool {
        others.iter().any(|other| self.conflicts(other))
    }
}

impl fmt::Display for HostPort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let protocol = match self.protocol {
            Protocol::Tcp => "tcp",
            Protocol::Udp => "udp",
        };
        write!(f, "{protocol} port {} on {}", self.port, self.address)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Holding {
    pub origin: Origin,
    pub capacity: Capacity,
    /// In the order of the demand.
    pub ports: Vec<HostPort>,
    /// Those of them that the ledger chose. The VM keeps them, also when others are chosen from
    /// another range by now.
    pub chosen: Vec<(ForwardName, HostPort)>,
    pub project: Name,
    /// What counts for the project, also while the VM does without its CPUs and memory.
    pub share: Share,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LedgerState {
    /// Lapses at this point of the node's monotonic clock.
    Reserved {
        id: ReservationId,
        until: Millis,
    },
    Committed,
}

/// What a request got, now or the first time it was made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Held {
    pub state: LedgerState,
    pub ports: Vec<HostPort>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LedgerError {
    /// Says nothing about the VM, because the caller may not know that it exists.
    #[error("the VM id is taken")]
    Taken,
    #[error("not enough {what}: {wanted} wanted, {free} free")]
    Capacity {
        what: &'static str,
        wanted: u64,
        free: u64,
    },
    #[error("{}", texts(.0))]
    ProjectLimit(Vec<FieldError>),
    #[error("{0} is in use")]
    PortTaken(HostPort),
    #[error("no host port from {} to {} is free", .0.start(), .0.end())]
    NoFreePort(RangeInclusive<u16>),
    #[error("the reservation lapsed")]
    Lapsed,
}

fn texts(errors: &[FieldError]) -> String {
    let texts: Vec<_> = errors.iter().map(ToString::to_string).collect();
    texts.join("; ")
}

impl From<LedgerError> for Refusal {
    fn from(error: LedgerError) -> Self {
        let class = match error {
            LedgerError::Capacity { .. }
            | LedgerError::ProjectLimit(_)
            | LedgerError::PortTaken(_)
            | LedgerError::NoFreePort(_) => RefusalClass::Capacity,
            LedgerError::Lapsed => RefusalClass::Busy,
            LedgerError::Taken => RefusalClass::Invalid,
        };
        Self {
            class,
            reason: error.to_string(),
            field: None,
            unsupported: Vec::new(),
        }
    }
}

impl Ledger {
    /// `dynamic` is where ports come from that nobody chose.
    pub fn new(capacity: Capacity, dynamic: RangeInclusive<u16>) -> Self {
        Self {
            capacity,
            dynamic,
            entries: BTreeMap::new(),
            foreign: BTreeSet::new(),
        }
    }

    pub fn capacity(&self) -> Capacity {
        self.capacity
    }

    /// What VMs hold already stays theirs, also when it is more than that.
    pub fn set_capacity(&mut self, capacity: Capacity) {
        self.capacity = capacity;
    }

    /// Ports that were chosen before stay with their VMs.
    pub fn set_dynamic(&mut self, dynamic: RangeInclusive<u16>) {
        self.dynamic = dynamic;
    }

    pub fn state(&self, vm: &VmId) -> Option<LedgerState> {
        self.entries.get(vm).map(|entry| entry.state)
    }

    /// `None` for a VM that was there before this ledger.
    pub fn reservation(&self, vm: &VmId) -> Option<ReservationId> {
        self.entries.get(vm)?.reservation
    }

    pub fn holding(&self, vm: &VmId) -> Option<&Holding> {
        self.entries.get(vm).map(|entry| &entry.holding)
    }

    /// What each VM was promised.
    pub fn promised(&self, now: Millis) -> impl Iterator<Item = Capacity> {
        self.live(now).map(|(_, entry)| entry.holding.capacity)
    }

    pub fn free(&self, now: Millis) -> Capacity {
        self.free_without(None, now)
    }

    fn live(&self, now: Millis) -> impl Iterator<Item = (&VmId, &Entry)> {
        self.entries
            .iter()
            .filter(move |(_, entry)| !lapsed(entry, now))
    }

    fn free_without(&self, vm: Option<&VmId>, now: Millis) -> Capacity {
        self.live(now).filter(|(other, _)| Some(*other) != vm).fold(
            self.capacity,
            |free, (_, entry)| {
                let used = entry.holding.capacity;
                Capacity {
                    vcpus: free.vcpus.saturating_sub(used.vcpus),
                    memory: free.memory.saturating_sub(used.memory),
                    disk: free.disk.saturating_sub(used.disk),
                }
            },
        )
    }

    /// A repeated request gets the same answer, and its reservation lasts longer.
    pub fn reserve(
        &mut self,
        vm: VmId,
        origin: Origin,
        id: ReservationId,
        demand: &Demand,
        now: Millis,
        ttl: Millis,
    ) -> Result<Held, LedgerError> {
        self.expire(now);
        let until = now.saturating_add(ttl);
        if let Some(entry) = self.entries.get_mut(&vm) {
            if entry.holding.origin != origin {
                return Err(LedgerError::Taken);
            }
            if let LedgerState::Reserved { until: old, .. } = &mut entry.state {
                *old = until.max(*old);
            }
            return Ok(entry.held());
        }
        let holding = self.fit(&vm, origin, demand, now)?;
        let entry = Entry {
            holding,
            reservation: Some(id),
            state: LedgerState::Reserved { id, until },
        };
        let held = entry.held();
        self.entries.insert(vm, entry);
        Ok(held)
    }

    /// Checks a demand against everything that other VMs hold. What the VM has already stays its own,
    /// also if the node has less by now: its owner could change nothing about it any more.
    fn fit(
        &self,
        vm: &VmId,
        origin: Origin,
        demand: &Demand,
        now: Millis,
    ) -> Result<Holding, LedgerError> {
        let free = self.free_without(Some(vm), now);
        let wanted = demand.capacity;
        let has = self.holding(vm).map(|holding| holding.capacity);
        let has = has.unwrap_or_default();
        for (what, wanted, free, has) in [
            (
                "vCPUs",
                wanted.vcpus.into(),
                free.vcpus.into(),
                has.vcpus.into(),
            ),
            (
                "MiB of memory",
                wanted.memory.0,
                free.memory.0,
                has.memory.0,
            ),
            ("GiB of disk", wanted.disk.0, free.disk.0, has.disk.0),
        ] {
            if wanted > free.max(has) {
                return Err(LedgerError::Capacity { what, wanted, free });
            }
        }
        // To the project it comes into, a VM is a new one.
        let before = self.holding(vm);
        let before = before.filter(|holding| holding.project == demand.project);
        let before = before.map(|holding| holding.share);
        let others = self.share(&demand.project, vm, now);
        let over = (demand.most).over(&demand.project, others, before, demand.share);
        if !over.is_empty() {
            return Err(LedgerError::ProjectLimit(over));
        }
        let ports = self.choose_ports(vm, &demand.ports, now)?;
        let wants = demand.ports.iter().zip(&ports);
        let chosen = wants.filter(|(want, _)| want.port.is_none());
        Ok(Holding {
            origin,
            capacity: wanted,
            chosen: chosen
                .map(|(want, port)| (want.forward.clone(), *port))
                .collect(),
            ports,
            project: demand.project.clone(),
            share: before.map_or(demand.share, |before| before.or_larger(demand.share)),
        })
    }

    /// What all other VMs of the project have together.
    fn share(&self, project: &Name, without: &VmId, now: Millis) -> Share {
        let others = self.live(now).filter(|(vm, _)| *vm != without);
        let shares = others.filter(|(_, entry)| entry.holding.project == *project);
        shares.fold(Share::default(), |sum, (_, entry)| {
            sum.plus(entry.holding.share)
        })
    }

    fn choose_ports(
        &self,
        vm: &VmId,
        demand: &[PortDemand],
        now: Millis,
    ) -> Result<Vec<HostPort>, LedgerError> {
        let of_others: Vec<HostPort> = self
            .live(now)
            .filter(|(other, _)| *other != vm)
            .flat_map(|(_, entry)| entry.holding.ports.iter().copied())
            .collect();
        let holding = self.holding(vm);
        let (has, mut own) = holding.map_or((&[][..], Vec::new()), |holding| {
            (&holding.ports[..], holding.chosen.clone())
        });
        let mut given = Vec::new();
        let mut chosen = vec![None; demand.len()];
        // Chosen by somebody, so they go before those that can be any port.
        for (slot, want) in chosen.iter_mut().zip(demand) {
            let Some(port) = want.port.map(|port| want.at(port)) else {
                continue;
            };
            let of_another = port.conflicts_with_any(&of_others) && !has.contains(&port);
            if of_another || port.conflicts_with_any(&given) {
                return Err(LedgerError::PortTaken(port));
            }
            given.push(port);
            *slot = Some(port);
        }
        let is_usable = |port: &HostPort, given: &[HostPort]| {
            !self.foreign.contains(&(port.protocol, port.port)) && !port.conflicts_with_any(given)
        };
        // Each keeps the port it has, so clients find it where it was. One with a new name gets a port
        // that another one leaves, and only then a new one.
        for has_name in [true, false] {
            for (slot, want) in chosen.iter_mut().zip(demand) {
                if slot.is_some() {
                    continue;
                }
                let ours = own.iter().position(|(forward, port)| {
                    (*forward == want.forward || !has_name)
                        && (port.protocol, port.address) == (want.protocol, want.address)
                        && is_usable(port, &given)
                });
                let port = match ours {
                    Some(index) => own.remove(index).1,
                    None if has_name => continue,
                    None => (self.dynamic.clone().map(|port| want.at(port)))
                        .find(|port| {
                            is_usable(port, &given) && !port.conflicts_with_any(&of_others)
                        })
                        .ok_or_else(|| self.no_free_port())?,
                };
                given.push(port);
                *slot = Some(port);
            }
        }
        Ok(chosen.into_iter().flatten().collect())
    }

    fn no_free_port(&self) -> LedgerError {
        LedgerError::NoFreePort(self.dynamic.clone())
    }

    /// May be repeated.
    pub fn commit(
        &mut self,
        vm: &VmId,
        id: &ReservationId,
        now: Millis,
    ) -> Result<(), LedgerError> {
        self.expire(now);
        let entry = self
            .entries
            .get_mut(vm)
            .filter(|entry| entry.reservation == Some(*id))
            .ok_or(LedgerError::Lapsed)?;
        entry.state = LedgerState::Committed;
        Ok(())
    }

    /// For what a VM has already. Never refused, even above capacity.
    pub fn adopt(&mut self, vm: VmId, holding: Holding) {
        let entry = Entry {
            holding,
            reservation: None,
            state: LedgerState::Committed,
        };
        self.entries.insert(vm, entry);
    }

    /// All or nothing. Returns the ports the VM has from now on. The project gets nothing back before
    /// [`Self::adopt`]: a change that fails gives the VM what it had.
    pub fn resize(
        &mut self,
        vm: &VmId,
        demand: &Demand,
        now: Millis,
    ) -> Result<Vec<HostPort>, LedgerError> {
        self.expire(now);
        let origin = self.holding(vm).ok_or(LedgerError::Lapsed)?.origin;
        let holding = self.fit(vm, origin, demand, now)?;
        let entry = self.entries.get_mut(vm).ok_or(LedgerError::Lapsed)?;
        entry.holding = holding;
        Ok(entry.holding.ports.clone())
    }

    /// Chooses another port for a VM because some other program uses this one. Only for ports that
    /// the ledger chose.
    pub fn reassign_port(&mut self, vm: &VmId, port: HostPort) -> Result<HostPort, LedgerError> {
        self.foreign.insert((port.protocol, port.port));
        let entry = self.entries.get(vm).ok_or(LedgerError::Lapsed)?;
        let index = entry
            .holding
            .ports
            .iter()
            .position(|held| *held == port)
            .ok_or(LedgerError::Lapsed)?;
        let taken = |port: &HostPort| {
            let mut held = self.entries.values().flat_map(|entry| &entry.holding.ports);
            held.any(|other| other.conflicts(port))
        };
        let next = self
            .dynamic
            .clone()
            .map(|number| HostPort {
                port: number,
                ..port
            })
            .find(|port| !self.foreign.contains(&(port.protocol, port.port)) && !taken(port))
            .ok_or_else(|| self.no_free_port())?;
        if let Some(entry) = self.entries.get_mut(vm) {
            let Holding { ports, chosen, .. } = &mut entry.holding;
            ports[index] = next;
            for (_, own) in chosen.iter_mut().filter(|(_, own)| *own == port) {
                *own = next;
            }
        }
        Ok(next)
    }

    pub fn release(&mut self, vm: &VmId) -> bool {
        self.entries.remove(vm).is_some()
    }

    /// Drops lapsed reservations and names them.
    pub fn expire(&mut self, now: Millis) -> Vec<VmId> {
        self.entries
            .extract_if(.., |_, entry| lapsed(entry, now))
            .map(|(vm, _)| vm)
            .collect()
    }
}

impl PortDemand {
    fn at(&self, port: u16) -> HostPort {
        HostPort {
            protocol: self.protocol,
            address: self.address,
            port,
        }
    }
}

impl Entry {
    fn held(&self) -> Held {
        Held {
            state: self.state,
            ports: self.holding.ports.clone(),
        }
    }
}

fn lapsed(entry: &Entry, now: Millis) -> bool {
    matches!(entry.state, LedgerState::Reserved { until, .. } if until <= now)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use roost_spec::Level;
    use roost_types::{GiB, MiB, SettingLimits, SettingOrigin, UnixMillis};
    use serde_json::json;

    use super::*;

    const TTL: Millis = Millis(15_000);
    const CAPACITY: Capacity = Capacity {
        vcpus: 8,
        memory: MiB(8_192),
        disk: GiB(100),
    };

    fn ledger() -> Ledger {
        Ledger::new(CAPACITY, 20_000..=20_003)
    }

    fn vm(n: u8) -> VmId {
        VmId::new(UnixMillis(1), [n; 10])
    }

    fn reservation(n: u8) -> ReservationId {
        ReservationId::new(UnixMillis(1), [n; 10])
    }

    fn origin(who: &str) -> Origin {
        Origin::new(who, &Blake3::of(b"body"))
    }

    fn port(address: Ipv4Addr, port: Option<u16>) -> PortDemand {
        PortDemand {
            forward: forward("ssh"),
            protocol: Protocol::Tcp,
            address,
            port,
        }
    }

    fn forward(name: &str) -> ForwardName {
        ("lan".parse().unwrap(), name.parse().unwrap())
    }

    fn demand(vcpus: u32, ports: Vec<PortDemand>) -> Demand {
        Demand {
            capacity: Capacity {
                vcpus,
                memory: MiB(1_024),
                disk: GiB(1),
            },
            ports,
            project: project("lab"),
            share: Share::default(),
            most: ShareLimit::default(),
        }
    }

    fn project(name: &str) -> Name {
        name.parse().unwrap()
    }

    fn numbers(ports: &[HostPort]) -> Vec<u16> {
        ports.iter().map(|port| port.port).collect()
    }

    #[test]
    fn a_repeated_request_changes_nothing_and_another_one_learns_nothing() {
        let mut ledger = ledger();
        let want = demand(4, vec![port(Ipv4Addr::LOCALHOST, None)]);
        let first = ledger
            .reserve(vm(1), origin("ana"), reservation(1), &want, Millis(0), TTL)
            .unwrap();
        let again = ledger
            .reserve(vm(1), origin("ana"), reservation(2), &want, Millis(9), TTL)
            .unwrap();
        assert_eq!(again.ports, first.ports);
        let until = Millis(15_009);
        let id = reservation(1);
        assert_eq!(again.state, LedgerState::Reserved { id, until });
        ledger.commit(&vm(1), &id, Millis(10)).unwrap();
        ledger.commit(&vm(1), &id, Millis(90_000)).unwrap();

        for origin in [
            origin("eve"),
            Origin::new("ana", &Blake3::of(b"other body")),
        ] {
            let error = ledger
                .reserve(vm(1), origin, reservation(3), &want, Millis(20), TTL)
                .unwrap_err();
            assert_eq!(error, LedgerError::Taken);
        }
        let held = ledger
            .reserve(vm(1), origin("ana"), reservation(4), &want, Millis(20), TTL)
            .unwrap();
        assert_eq!(held.state, LedgerState::Committed);
        assert_eq!(ledger.reservation(&vm(1)), Some(id));
    }

    #[test]
    fn less_capacity_takes_nothing_from_a_vm() {
        let mut ledger = ledger();
        let want = demand(4, Vec::new());
        ledger
            .reserve(vm(1), origin("a"), reservation(1), &want, Millis(0), TTL)
            .unwrap();
        ledger.set_capacity(Capacity {
            vcpus: 2,
            ..CAPACITY
        });
        ledger.commit(&vm(1), &reservation(1), Millis(1)).unwrap();
        assert_eq!(ledger.free(Millis(1)).vcpus, 0);
        assert!(ledger.holding(&vm(1)).is_some());
    }

    #[test]
    fn a_vm_can_always_be_changed_to_need_no_more_than_it_has() {
        let mut ledger = ledger();
        let (chosen, any) = (
            port(Ipv4Addr::LOCALHOST, Some(443)),
            port(Ipv4Addr::LOCALHOST, None),
        );
        let has = demand(4, vec![chosen.clone(), any.clone()]);
        for n in [1, 2] {
            // Both, as after a change that failed when the other one had its port already.
            let ports = [443, 20_000].map(|number| chosen.at(number));
            let holding = Holding {
                origin: origin("a"),
                capacity: has.capacity,
                ports: ports.to_vec(),
                chosen: vec![(forward("ssh"), ports[1])],
                project: project("lab"),
                share: Share::default(),
            };
            ledger.adopt(vm(n), holding);
        }
        ledger.set_capacity(Capacity::default());
        let mut resize = |vcpus, ports| ledger.resize(&vm(1), &demand(vcpus, ports), Millis(0));
        let same = resize(4, vec![chosen.clone(), any.clone()]).unwrap();
        assert_eq!(numbers(&same), [443, 20_000]);
        let more = resize(5, vec![chosen.clone(), any.clone()]);
        assert!(matches!(more, Err(LedgerError::Capacity { .. })));
        assert_eq!(numbers(&resize(1, vec![any.clone()]).unwrap()), [20_000]);
        // It gave that up.
        assert!(resize(4, vec![any]).is_err());
        let again = resize(1, vec![chosen]);
        assert!(matches!(again, Err(LedgerError::PortTaken(_))));
    }

    #[test]
    fn a_project_gets_no_more_than_its_limit_and_keeps_what_it_has() {
        let limits: SettingLimits =
            serde_json::from_value(json!({ "perNode": { "vms": 2, "vcpus": 6 } })).unwrap();
        let limits = [Level::new(SettingOrigin::Fleet, None, Some(&limits))];
        let want = |of: &str, vcpus: u32| Demand {
            project: project(of),
            share: Share {
                vms: 1,
                vcpus: vcpus.into(),
                ..Share::default()
            },
            most: ShareLimit::of(&limits),
            ..demand(1, Vec::new())
        };
        let mut ledger = ledger();
        let mut reserve = |n: u8, want: &Demand, now: Millis| {
            ledger.reserve(vm(n), origin("a"), reservation(n), want, now, TTL)
        };
        reserve(1, &want("lab", 4), Millis(0)).unwrap();
        // A reservation counts, and those of another project do not.
        let over = reserve(2, &want("lab", 3), Millis(0)).unwrap_err();
        assert_eq!(
            over.to_string(),
            "cpu.vcpus: the limits of the fleet allow at most 6 vCPUs for all VMs of the project lab \
             on one node, and here it would have 7"
        );
        reserve(3, &want("yard", 6), Millis(0)).unwrap();
        reserve(2, &want("lab", 2), Millis(0)).unwrap();
        let over = reserve(4, &want("lab", 0), Millis(0)).unwrap_err();
        assert!(over.to_string().starts_with("project: "), "{over}");
        // Nor does one that lapsed.
        reserve(4, &want("lab", 6), TTL).unwrap();

        let mut resize = |want: &Demand| ledger.resize(&vm(4), want, TTL);
        resize(&want("lab", 7)).unwrap_err();
        let unlimited = Demand {
            most: ShareLimit::default(),
            ..want("lab", 9)
        };
        resize(&unlimited).unwrap();
        // It can stay above a limit that came later, but not go on from there.
        resize(&want("lab", 9)).unwrap();
        resize(&want("lab", 10)).unwrap_err();
        // What it gives back may be needed again.
        resize(&want("lab", 8)).unwrap();
        resize(&want("lab", 9)).unwrap();
        resize(&want("lab", 8)).unwrap();
        let less = Holding {
            share: want("lab", 8).share,
            ..ledger.holding(&vm(4)).unwrap().clone()
        };
        ledger.adopt(vm(4), less);
        ledger.resize(&vm(4), &want("lab", 9), TTL).unwrap_err();

        // There is room for one VM more in the other project, but not for this one.
        let six = want("yard", 6);
        ledger
            .reserve(vm(3), origin("a"), reservation(3), &six, TTL, TTL)
            .unwrap();
        let over = ledger.resize(&vm(4), &want("yard", 1), TTL).unwrap_err();
        assert!(over.to_string().ends_with("it would have 7"), "{over}");
        ledger.resize(&vm(4), &want("yard", 0), TTL).unwrap();
        assert_eq!(ledger.holding(&vm(4)).unwrap().share.vcpus, 0);
    }

    #[test]
    fn a_lapsed_reservation_cannot_be_committed() {
        let mut ledger = ledger();
        let want = demand(8, Vec::new());
        ledger
            .reserve(vm(1), origin("a"), reservation(1), &want, Millis(0), TTL)
            .unwrap();
        let refused = ledger.reserve(vm(2), origin("a"), reservation(2), &want, Millis(1), TTL);
        assert!(matches!(
            refused,
            Err(LedgerError::Capacity { what: "vCPUs", .. })
        ));
        ledger
            .reserve(vm(2), origin("a"), reservation(2), &want, TTL, TTL)
            .unwrap();
        let late = ledger.commit(&vm(1), &reservation(1), TTL);
        assert_eq!(late, Err(LedgerError::Lapsed));
        let stolen = ledger.commit(&vm(2), &reservation(1), TTL);
        assert_eq!(stolen, Err(LedgerError::Lapsed));
    }

    #[test]
    fn an_adopted_vm_may_exceed_what_the_node_has() {
        let mut ledger = ledger();
        let holding = Holding {
            origin: origin("a"),
            capacity: Capacity {
                vcpus: u32::MAX,
                memory: MiB(u64::MAX),
                disk: GiB(1),
            },
            ports: Vec::new(),
            chosen: Vec::new(),
            project: project("lab"),
            share: Share::default(),
        };
        ledger.adopt(vm(1), holding.clone());
        ledger.adopt(vm(2), holding);
        let free = ledger.free(Millis(0));
        assert_eq!((free.vcpus, free.memory, free.disk), (0, MiB(0), GiB(98)));
    }

    #[test]
    fn ports_are_kept_apart_and_kept() {
        let mut ledger = ledger();
        let (local, any) = (Ipv4Addr::LOCALHOST, Ipv4Addr::UNSPECIFIED);
        let mut reserve = |n, ports| {
            let want = demand(1, ports);
            ledger
                .reserve(vm(n), origin("a"), reservation(n), &want, Millis(0), TTL)
                .map(|held| numbers(&held.ports))
        };
        // The chosen port wins over one that can be anything.
        assert_eq!(
            reserve(1, vec![port(local, None), port(local, Some(20_000))]),
            Ok(vec![20_001, 20_000])
        );
        let clash = reserve(2, vec![port(any, Some(20_001))]);
        assert!(matches!(clash, Err(LedgerError::PortTaken(_))));
        let twice = reserve(2, vec![port(any, Some(80)), port(local, Some(80))]);
        assert!(matches!(twice, Err(LedgerError::PortTaken(_))));
        assert_eq!(reserve(2, vec![port(any, None)]), Ok(vec![20_002]));
        assert_eq!(reserve(3, vec![port(local, None)]), Ok(vec![20_003]));
        assert_eq!(
            reserve(4, vec![port(local, None)]),
            Err(LedgerError::NoFreePort(20_000..=20_003))
        );

        ledger.release(&vm(1));
        let more = demand(2, vec![port(any, Some(443)), port(any, None)]);
        let ports = ledger.resize(&vm(2), &more, Millis(0)).unwrap();
        assert_eq!(numbers(&ports), [443, 20_002]);

        let moved = ledger.reassign_port(&vm(2), ports[1]).unwrap();
        assert_eq!(moved.port, 20_000);
        ledger.release(&vm(2));
        let want = demand(1, vec![port(local, None); 2]);
        let held = ledger.reserve(vm(5), origin("a"), reservation(5), &want, Millis(0), TTL);
        assert_eq!(numbers(&held.unwrap().ports), [20_000, 20_001]);

        ledger.set_dynamic(20_010..=20_011);
        let other = ledger.reserve(vm(6), origin("a"), reservation(6), &want, Millis(0), TTL);
        assert_eq!(numbers(&other.unwrap().ports), [20_010, 20_011]);
        let more = demand(1, vec![port(local, None); 3]);
        ledger.release(&vm(6));
        let kept = ledger.resize(&vm(5), &more, Millis(0)).unwrap();
        assert_eq!(numbers(&kept), [20_000, 20_001, 20_010]);
        // Somebody chose this one, so it goes with whoever chose it.
        let named = demand(1, vec![port(local, Some(20_011))]);
        ledger.resize(&vm(5), &named, Millis(0)).unwrap();
        let any = demand(1, vec![port(local, None)]);
        let new = ledger.resize(&vm(5), &any, Millis(0)).unwrap();
        assert_eq!(numbers(&new), [20_010]);
    }

    #[test]
    fn a_forward_keeps_its_port_when_others_come_and_go() {
        let mut ledger = ledger();
        let named = |names: &[&str]| {
            let ports = names.iter().map(|name| PortDemand {
                forward: forward(name),
                ..port(Ipv4Addr::LOCALHOST, None)
            });
            demand(1, ports.collect())
        };
        let two = named(&["dns", "web"]);
        ledger
            .reserve(vm(1), origin("a"), reservation(1), &two, Millis(0), TTL)
            .unwrap();
        for (names, ports) in [
            (&["web"][..], &[20_001][..]),
            (&["ssh", "web"], &[20_000, 20_001]),
            (&["dns", "ssh", "web"], &[20_002, 20_000, 20_001]),
            // The same one, as far as anybody can tell.
            (&["dns", "ssh", "www"], &[20_002, 20_000, 20_001]),
        ] {
            let now = ledger.resize(&vm(1), &named(names), Millis(0)).unwrap();
            assert_eq!(numbers(&now), ports, "{names:?}");
        }
    }

    #[derive(Clone, Debug)]
    enum Step {
        Reserve(u8, u8, Demand),
        Commit(u8),
        Resize(u8, Demand),
        Release(u8),
        Reassign(u8),
        Wait(u64),
    }

    fn steps() -> impl Strategy<Value = Vec<Step>> {
        let address = prop_oneof![Just(Ipv4Addr::LOCALHOST), Just(Ipv4Addr::UNSPECIFIED)];
        let port = (address, prop::option::of(20_000..20_006u16))
            .prop_map(|(address, number)| port(address, number));
        let demand = (0..6u32, prop::collection::vec(port, 0..3))
            .prop_map(|(vcpus, ports)| demand(vcpus, ports))
            .boxed();
        let vm = 0..5u8;
        let step = prop_oneof![
            4 => (vm.clone(), 0..2u8, demand.clone()).prop_map(|(n, who, d)| Step::Reserve(n, who, d)),
            3 => vm.clone().prop_map(Step::Commit),
            2 => (vm.clone(), demand).prop_map(|(n, d)| Step::Resize(n, d)),
            1 => vm.clone().prop_map(Step::Release),
            1 => vm.prop_map(Step::Reassign),
            2 => (0..20_000u64).prop_map(Step::Wait),
        ];
        prop::collection::vec(step, 0..60)
    }

    fn check(ledger: &Ledger, now: Millis) {
        let live: Vec<_> = ledger.live(now).map(|(_, entry)| &entry.holding).collect();
        let vcpus: u32 = live.iter().map(|holding| holding.capacity.vcpus).sum();
        assert_eq!(ledger.free(now).vcpus, CAPACITY.vcpus - vcpus);
        let ports: Vec<_> = live.iter().flat_map(|holding| &holding.ports).collect();
        for (index, port) in ports.iter().enumerate() {
            assert!(
                ports[index + 1..]
                    .iter()
                    .all(|other| !other.conflicts(port))
            );
        }
    }

    proptest! {
        #[test]
        fn nothing_is_promised_twice(steps in steps()) {
            let mut ledger = ledger();
            let mut now = Millis(0);
            for step in steps {
                ledger.expire(now);
                let before = ledger.clone();
                let result = match step {
                    Step::Reserve(n, who, demand) => ledger
                        .reserve(vm(n), origin(&who.to_string()), reservation(n), &demand, now, TTL)
                        .map(|held| assert_eq!(held.ports, ledger.holding(&vm(n)).unwrap().ports)),
                    Step::Commit(n) => ledger.commit(&vm(n), &reservation(n), now),
                    Step::Resize(n, demand) => ledger
                        .resize(&vm(n), &demand, now)
                        .map(|ports| assert_eq!(ports.len(), demand.ports.len())),
                    Step::Release(n) => {
                        ledger.release(&vm(n));
                        assert_eq!(ledger.state(&vm(n)), None);
                        Ok(())
                    }
                    Step::Reassign(n) => {
                        let held = ledger.holding(&vm(n)).and_then(|h| h.ports.first().copied());
                        if let Some(port) = held {
                            let moved = ledger.reassign_port(&vm(n), port);
                            assert_ne!(moved, Ok(port));
                        }
                        Ok(())
                    }
                    Step::Wait(time) => {
                        now = now.saturating_add(Millis(time));
                        Ok(())
                    }
                };
                if result.is_err() {
                    assert_eq!(ledger, before, "a refusal changes nothing");
                }
                check(&ledger, now);
            }
        }
    }
}
