//! Images that the node which was asked does not have, and what their names mean then.

use std::collections::{BTreeMap, BTreeSet};

use berth_api::{Problem, ProblemCode};
use berth_fleet_core::{AdvertFacts, Candidate, ImageFacts, Roster, unsuitable};
use berth_spec::{DiskSource, ImageRef, PlacementSpec, VmSpec};
use berth_types::{Name, Sha256};

use crate::FleetNode;

type Pins = BTreeMap<Name, Sha256>;

impl FleetNode {
    /// What the names mean here, as far as they mean anything here.
    pub(super) async fn own_pins(&self, spec: &VmSpec) -> Result<Pins, Problem> {
        let mut pins = Pins::new();
        for name in spec.image_names() {
            let storage = self.deps.late.storage()?;
            match storage.pin_images(&[name.clone()].into()).await {
                Ok(pin) => pins.extend(pin),
                Err(problem) if problem.code == ProblemCode::NotFound => {}
                Err(problem) => return Err(problem),
            }
        }
        Ok(pins)
    }
}

/// The images that this node cannot give to another one.
pub(super) fn unknown(
    spec: &VmSpec,
    pins: &Pins,
    here: &BTreeMap<ImageRef, ImageFacts>,
) -> BTreeSet<ImageRef> {
    let images = spec.disks.values().filter_map(|disk| match &disk.source {
        DiskSource::Image(image) => Some(image),
        DiskSource::Blank | DiskSource::Volume(_) => None,
    });
    let unknown = images.filter(|image| match image {
        ImageRef::Name(name) => !pins.contains_key(name),
        ImageRef::Digest(_) => !here.contains_key(image),
    });
    unknown.cloned().collect()
}

/// What the names mean on a node that has all of the images, or `None` if it lacks one.
fn meaning(images: &BTreeSet<ImageRef>, facts: &AdvertFacts) -> Option<Pins> {
    let mut pins = Pins::new();
    for image in images {
        match image {
            ImageRef::Name(name) => {
                pins.insert(name.clone(), *facts.image_names.get(name)?);
            }
            ImageRef::Digest(digest) => {
                facts.images.get(digest)?;
            }
        }
    }
    Some(pins)
}

/// Whether a node has all of the images. One that does not answer has none.
pub(super) fn has_all(images: &BTreeSet<ImageRef>, candidate: &Candidate) -> bool {
    let facts = candidate.facts.as_ref();
    facts.is_ok_and(|facts| meaning(images, facts).is_some())
}

fn listed(names: impl IntoIterator<Item = impl ToString>) -> String {
    let names: Vec<_> = names.into_iter().map(|name| name.to_string()).collect();
    names.join(" and ")
}

/// Leaves the VM only to nodes that have these images, and says what their names mean there.
///
/// What a node says about a name counts for VMs on that node alone. Otherwise each node of the fleet
/// could choose what runs on all others.
pub(super) fn elsewhere(
    images: &BTreeSet<ImageRef>,
    placement: &PlacementSpec,
    candidates: &mut [Candidate],
    roster: &Roster,
) -> Result<Pins, Problem> {
    if images.is_empty() {
        return Ok(Pins::new());
    }
    let mut meanings = BTreeMap::<Pins, Vec<Name>>::new();
    let (mut others, mut silent, mut lacking) = (Vec::new(), Vec::new(), Vec::new());
    for candidate in candidates {
        let Some(record) = roster.node(&candidate.node) else {
            continue;
        };
        let name = record.name.clone();
        let is_suitable = unsuitable(placement, record).is_empty();
        match candidate.facts.as_ref().map(|facts| meaning(images, facts)) {
            Ok(Some(pins)) if is_suitable => meanings.entry(pins).or_default().push(name),
            // What a node has that takes only VMs which name it is not meant for the others.
            Ok(Some(_)) if !record.explicit_only => others.push(name),
            Ok(None) if is_suitable => lacking.push(candidate),
            Err(_) if is_suitable => silent.push(name),
            Ok(_) | Err(_) => {}
        }
    }
    let wanted = listed(images);
    let mut meanings = meanings.into_iter();
    let Some((pins, holders)) = meanings.next() else {
        // It may be there without a name, which no node says.
        if images
            .iter()
            .all(|image| matches!(image, ImageRef::Digest(_)))
        {
            return Ok(Pins::new());
        }
        let mut detail = match roster.nodes().count() {
            1 => format!("there is no image {wanted}"),
            _ => format!("no node that may run the VM has the image {wanted}"),
        };
        if !silent.is_empty() {
            detail = format!("{detail}; no answer from {}", listed(silent));
        }
        let hint = match others.first() {
            Some(node) => format!(
                "{node} has it and gives it to others: ask that node for the VM, there or with \
                 `--via {node}` from a device that is logged in"
            ),
            None => "`berth image pull` gets one".to_owned(),
        };
        return Err(Problem::new(ProblemCode::NotFound, detail).with_hint(hint));
    };
    if let Some((_, rivals)) = meanings.next() {
        let detail = format!(
            "{} and {} do not mean the same by the image {wanted}",
            listed(holders),
            listed(rivals)
        );
        let hint = "say which one with `--on`, or name the image by its digest";
        return Err(Problem::new(ProblemCode::Conflict, detail).with_hint(hint));
    }
    for candidate in lacking {
        candidate.facts = Err(format!("does not have the image {wanted}"));
    }
    Ok(pins)
}
