use std::collections::BTreeSet;

use berth_auth::{OwnerChain, Signed, SignedPayload, VerifyError};
use berth_types::{Blake3, Epoch, NodeId, ReservationId, UnixMillis, VmId};

use crate::{HandOver, Roster, VmRecord};

/// The destination allocates a fresh id for each attempt. Otherwise an old signature could
/// release another copy of the same disks after an interrupted move.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MoveReservation {
    pub id: ReservationId,
    pub vm: VmId,
    pub from: NodeId,
    pub to: NodeId,
    pub content: Blake3,
}

impl MoveReservation {
    fn check(&self, roster: &Roster, source: &Signed<VmRecord>) -> Result<VmRecord, VerifyError> {
        let from = roster.node(&self.from).ok_or(VerifyError::UnknownSigner)?;
        if self.from == self.to || roster.node(&self.to).is_none() {
            return Err(VerifyError::WrongTarget);
        }
        let mut record = source.verify(&from.sign_key)?.into_inner();
        if record.fleet != roster.fleet_id() {
            return Err(VerifyError::WrongFleet);
        }
        if record.node != self.from || record.vm != self.vm || !record.is_consistent() {
            return Err(VerifyError::Mismatch("the VM at the source"));
        }
        if record.chain.is_child() {
            return Err(VerifyError::Mismatch("a VM created by a guest cannot move"));
        }
        // The extra step, including its encoded signature, must fit before the old node gives up its copy.
        if source.payload_bytes().len() + 2 * HandOver::MAX_LEN > VmRecord::MAX_LEN {
            return Err(VerifyError::TooLarge);
        }
        // Repeated visits to a node collapse into its last departure. Each retained departure
        // has to reach the current node, even across gaps left by those round trips.
        let mut history = Vec::new();
        for previous in record.hand_overs {
            let past = HandOver::checked(&previous).ok_or(VerifyError::BadSignature)?;
            if (past.fleet, past.vm) != (record.fleet, record.vm) {
                return Err(VerifyError::Mismatch("a previous move"));
            }
            history.push((past, previous));
        }
        history.sort_by_key(|(past, _)| std::cmp::Reverse(past.epoch));
        let latest = history.first().map_or(Epoch(1), |(past, _)| past.epoch);
        if latest != record.epoch {
            return Err(VerifyError::Mismatch("the last move"));
        }
        // A node cannot leave twice in a row. The two most recent departures must both survive compaction.
        if latest.0 > 2 && history.get(1).map(|(past, _)| past.epoch.0) != Some(latest.0 - 1) {
            return Err(VerifyError::Mismatch("the previous move"));
        }
        let mut reached = BTreeSet::new();
        let mut newer = None;
        record.hand_overs = Vec::new();
        for (past, signed) in history {
            let leads_here = if newer.is_none() {
                past.to == self.from
            } else {
                reached.contains(&past.to)
            };
            if past.from == past.to
                || past.epoch.0 < 2
                || newer == Some(past.epoch)
                || !leads_here
                || !reached.insert(past.from)
            {
                return Err(VerifyError::Mismatch("the history of this VM"));
            }
            newer = Some(past.epoch);
            // When the VM returns to a node, earlier owners still need its previous departure
            // to bridge the gap between the two visits. Only a newer departure supersedes it.
            if past.from != self.from {
                record.hand_overs.push(signed);
            }
        }
        record.hand_overs.reverse();
        Ok(record)
    }

    fn step(
        &self,
        source: &Signed<VmRecord>,
        record: &VmRecord,
        at: UnixMillis,
    ) -> Result<HandOver, VerifyError> {
        let next = record
            .epoch
            .0
            .checked_add(1)
            .ok_or(VerifyError::Mismatch("the next VM epoch"))?;
        let content = Blake3::of(
            &[
                b"berth/move/v1\0".as_slice(),
                source.digest().as_bytes(),
                self.id.as_uuid().as_bytes(),
                self.content.as_bytes(),
            ]
            .concat(),
        );
        Ok(HandOver {
            fleet: record.fleet,
            vm: self.vm,
            from: self.from,
            to: self.to,
            epoch: Epoch(next),
            content,
            at,
        })
    }

    /// The source must persist its decision to give the VM up before the signature leaves it.
    pub fn hand_over(
        &self,
        roster: &Roster,
        source: &Signed<VmRecord>,
        at: UnixMillis,
    ) -> Result<HandOver, VerifyError> {
        let record = self.check(roster, source)?;
        self.step(source, &record, at)
    }

    /// The destination must use its own pending reservation and the digest of its verified copy.
    /// Consuming the reservation and saving the new record need one transaction.
    pub fn accept(
        &self,
        roster: &Roster,
        source: &Signed<VmRecord>,
        signed: Signed<HandOver>,
        spec_hash: Blake3,
    ) -> Result<VmRecord, VerifyError> {
        let mut record = self.check(roster, source)?;
        let step = signed.verify(source.claimed_key())?.into_inner();
        if step != self.step(source, &record, step.at)? {
            return Err(VerifyError::Mismatch("the reserved move"));
        }
        record.hand_overs.push(signed);
        record.node = self.to;
        record.chain = OwnerChain::new(record.chain.root, self.vm, self.to);
        record.epoch = step.epoch;
        record.reservation = self.id;
        record.spec_hash = spec_hash;
        record.at = step.at;
        Ok(record)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{ATTIC, CELLAR, HOME, Lab, NOBODY, NOW, node, sign, vm, vm_record};

    fn pending(from: u8, to: u8, attempt: u8) -> MoveReservation {
        MoveReservation {
            id: ReservationId::new(NOW, [attempt; 10]),
            vm: vm(1),
            from: node(from),
            to: node(to),
            content: Blake3::of(b"verified definition and disks"),
        }
    }

    #[test]
    fn a_vm_can_move_back_and_forth_without_losing_its_history() {
        let lab = Lab::new();
        let roster = lab.roster();
        let mut records = vec![vm_record(1, HOME, "web")];
        for (i, (from, to)) in [
            (HOME, ATTIC),
            (ATTIC, CELLAR),
            (CELLAR, ATTIC),
            (ATTIC, HOME),
            (HOME, CELLAR),
        ]
        .into_iter()
        .enumerate()
        {
            let previous = records.last().unwrap();
            let source = sign(from, previous);
            let ticket = pending(from, to, i as u8);
            let step = ticket.hand_over(roster, &source, NOW).unwrap();
            let signed = sign(from, &step);
            let hash = Blake3::of(&[i as u8]);
            let moved = ticket
                .accept(roster, &source, signed.clone(), hash)
                .unwrap();
            assert_eq!(ticket.accept(roster, &source, signed, hash).unwrap(), moved);
            assert_eq!(moved.chain.root, previous.chain.root);
            assert_eq!(moved.spec_hash, hash);
            assert_eq!(moved.node, node(to));
            assert_eq!(moved.reservation, ticket.id);
            assert_eq!(moved.epoch, Epoch(i as u64 + 2));
            assert!(moved.is_consistent());
            assert!(moved.hand_overs.len() <= 3);
            for old in &records {
                assert!(moved.received_from(old.node, old.epoch));
                if old.node != moved.node {
                    assert!(old.gave_way_to(&moved));
                    assert!(!moved.gave_way_to(old));
                }
            }
            records.push(moved);
        }
    }

    #[test]
    fn an_incomplete_history_cannot_be_passed_to_the_next_node() {
        let lab = Lab::new();
        let roster = lab.roster();
        let source = sign(HOME, &vm_record(1, HOME, "web"));
        let ticket = pending(HOME, ATTIC, 2);
        let to_attic = ticket.hand_over(roster, &source, NOW).unwrap();
        let other = HandOver {
            to: node(CELLAR),
            ..to_attic.clone()
        };
        let next = pending(ATTIC, CELLAR, 3);
        let mut missing = vm_record(1, ATTIC, "web");
        missing.epoch = Epoch(3);
        let last = HandOver {
            epoch: Epoch(3),
            ..to_attic.clone()
        };
        missing.hand_overs = vec![sign(HOME, &last)];
        assert!(next.hand_over(roster, &sign(ATTIC, &missing), NOW).is_err());
        let same = HandOver {
            from: node(ATTIC),
            ..to_attic.clone()
        };
        for steps in [
            vec![],
            vec![sign(HOME, &other)],
            vec![sign(ATTIC, &same)],
            vec![sign(HOME, &to_attic), sign(HOME, &to_attic)],
            vec![sign(ATTIC, &to_attic)],
        ] {
            let mut bad = vm_record(1, ATTIC, "web");
            bad.epoch = Epoch(2);
            bad.hand_overs = steps;
            assert!(next.hand_over(roster, &sign(ATTIC, &bad), NOW).is_err());
        }
    }

    #[test]
    fn only_the_source_can_release_the_exact_copy_that_was_reserved() {
        let lab = Lab::new();
        let roster = lab.roster();
        let original = vm_record(1, HOME, "web");
        let source = sign(HOME, &original);
        let ticket = pending(HOME, ATTIC, 2);
        let step = ticket.hand_over(roster, &source, NOW).unwrap();
        let hash = original.spec_hash;
        let signed = sign(HOME, &step);
        for other in [
            pending(HOME, ATTIC, 3),
            pending(HOME, CELLAR, 2),
            MoveReservation {
                vm: vm(2),
                ..ticket
            },
            MoveReservation {
                content: Blake3::of(b"a different disk"),
                ..ticket
            },
        ] {
            assert!(other.accept(roster, &source, signed.clone(), hash).is_err());
        }
        let changed = sign(HOME, &vm_record(1, HOME, "other"));
        assert!(
            ticket
                .accept(roster, &changed, signed.clone(), hash)
                .is_err()
        );
        assert!(
            ticket
                .accept(roster, &source, sign(ATTIC, &step), hash)
                .is_err()
        );
        let later = HandOver {
            epoch: Epoch(3),
            ..step
        };
        assert!(
            ticket
                .accept(roster, &source, sign(HOME, &later), hash)
                .is_err()
        );
        assert!(
            ticket
                .hand_over(roster, &sign(ATTIC, &original), NOW)
                .is_err()
        );
        for to in [HOME, NOBODY] {
            assert!(
                pending(HOME, to, 2)
                    .hand_over(roster, &source, NOW)
                    .is_err()
            );
        }
        let mut last = original;
        last.epoch = Epoch(u64::MAX);
        assert!(ticket.hand_over(roster, &sign(HOME, &last), NOW).is_err());
    }
}
