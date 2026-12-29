#![allow(clippy::unwrap_used)]

use std::io;

use roost_image_codec::worker_v1::{import_budget, policy};

use super::{tests::input, *};

mod fixtures;

const CLUSTER: u64 = 2 << 20;

fn prepare_real<'a>(job: Job) -> Prepared<'a> {
    let size = match job {
        Job::Inspect { .. } => None,
        Job::Expand { size, .. } => Some(size),
    };
    let budget = import_budget(size).unwrap();
    let limits = policy(size.is_some());
    Prepared::new(
        crate::guest(crate::GUEST).expect("requires a build with ROOST_IMAGE_WORKER_GUEST"),
        job,
        limits.linear_memory_pages,
        limits.fuel,
        budget,
    )
    .unwrap()
}

fn inspect_real(format: ImageFormat, image: &File, len: u64) -> Result<Success, RunError> {
    prepare_real(Job::Inspect { format }).run(image, len, &mut io::sink())
}

fn expand_real(image: &File, size: u64) -> (Result<Success, RunError>, Vec<u8>) {
    let len = image.metadata().unwrap().len();
    let job = Job::Expand {
        digest: hash_input(image, len).unwrap(),
        size,
    };
    let mut output = Vec::new();
    let result = prepare_real(job).run(image, len, &mut output);
    (result, output)
}

fn assert_expands(image: &File, disk: &[u8]) {
    let (result, output) = expand_real(image, disk.len() as u64);
    assert_eq!(result.unwrap(), Success::Expanded);
    let (raw, digest) = output.split_at(disk.len());
    assert!(raw == disk);
    assert_eq!(digest, &Sha256::digest(disk)[..]);
}

#[test]
#[ignore = "requires ROOST_IMAGE_WORKER_GUEST and hashes a sparse 4 GiB input; shows image.expand on any"]
fn max_cluster_is_read_past_four_gibibytes() {
    const L1: u64 = CLUSTER;
    const L2: u64 = 2 * CLUSTER;
    const DATA: u64 = (1 << 32) + CLUSTER;
    const LEN: u64 = DATA + CLUSTER;

    let header = fixtures::header(21, CLUSTER, L1, 3 * CLUSTER);
    let sparse = tempfile::tempfile().unwrap();
    sparse.set_len(LEN).unwrap();
    sparse.write_all_at(&header, 0).unwrap();
    sparse.write_all_at(&L2.to_be_bytes(), L1).unwrap();
    sparse.write_all_at(&DATA.to_be_bytes(), L2).unwrap();
    let mut disk = vec![0; CLUSTER as usize];
    for (offset, value) in [(0, 0x51), (MAX_TRANSFER, 0x33), (disk.len() - 1, 0x7a)] {
        disk[offset] = value;
        sparse.write_all_at(&[value], DATA + offset as u64).unwrap();
    }
    assert_expands(&sparse, &disk);
}

#[test]
#[ignore = "requires ROOST_IMAGE_WORKER_GUEST; shows image.inspect on any"]
fn short_input_read_is_failure_but_invalid_image_is_refusal() {
    let image = input(&[0; 512]);
    assert!(matches!(
        inspect_real(ImageFormat::Qcow2, image.as_file(), 512),
        Err(RunError::Refused(Refusal::Invalid))
    ));
    assert!(matches!(
        inspect_real(ImageFormat::Qcow2, image.as_file(), 1024),
        Err(RunError::Failure(_))
    ));
}

#[test]
#[ignore = "requires ROOST_IMAGE_WORKER_GUEST; shows image.inspect on any"]
fn raw_and_qcow2_inspection_reports_the_disk_size() {
    for (format, bytes) in [
        (ImageFormat::Raw, vec![0; 512]),
        (ImageFormat::Qcow2, fixtures::zeros()),
    ] {
        let image = input(&bytes);
        let result = inspect_real(format, image.as_file(), bytes.len() as u64);
        assert_eq!(result.unwrap(), Success::Inspected(512));
    }
}

#[test]
#[ignore = "requires ROOST_IMAGE_WORKER_GUEST; shows image.expand on any"]
fn expansion_streams_the_disk_only_at_its_expected_size() {
    let image = input(&fixtures::zeros());
    assert_expands(image.as_file(), &[0; 512]);

    let (result, output) = expand_real(image.as_file(), 1024);
    assert!(matches!(
        result,
        Err(RunError::Refused(Refusal::SizeMismatch))
    ));
    assert!(output.is_empty());
}

#[test]
#[ignore = "requires ROOST_IMAGE_WORKER_GUEST; shows image.expand on any"]
fn compressed_expansion_fits_the_approved_fuel_in_debug_builds() {
    let (image, disk) = fixtures::compressed();
    assert_expands(input(&image).as_file(), &disk);
}
