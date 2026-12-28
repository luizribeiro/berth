#![allow(clippy::unwrap_used)]

use std::io;

use roost_image_codec::worker_v1::{import_budget, policy};

use super::*;

const CLUSTER: u64 = 2 << 20;

fn prepare_real<'a>(job: Job) -> Prepared<'a> {
    let size = match job {
        Job::Inspect { .. } => None,
        Job::Expand { size, .. } => Some(size),
    };
    let budget = import_budget(size).unwrap();
    let limits = policy(size.is_some());
    Prepared::new(
        crate::guest().unwrap(),
        job,
        limits.linear_memory_pages,
        limits.fuel,
        budget,
    )
    .unwrap()
}

#[test]
#[ignore = "requires ROOST_IMAGE_WORKER_GUEST and hashes a sparse 4 GiB input; shows image.expand on any when wasmi-image-worker"]
fn max_cluster_is_read_past_four_gibibytes() {
    const L1: u64 = CLUSTER;
    const L2: u64 = 2 * CLUSTER;
    const DATA: u64 = (1 << 32) + CLUSTER;
    const LEN: u64 = DATA + CLUSTER;

    let mut header = [0; 112];
    for (at, bytes) in [
        (0, roost_image_codec::MAGIC),
        (4, &3u32.to_be_bytes()),
        (20, &21u32.to_be_bytes()),
        (24, &CLUSTER.to_be_bytes()),
        (36, &1u32.to_be_bytes()),
        (40, &L1.to_be_bytes()),
        (48, &(3 * CLUSTER).to_be_bytes()),
        (56, &1u32.to_be_bytes()),
        (96, &4u32.to_be_bytes()),
        (100, &104u32.to_be_bytes()),
    ] {
        header[at..at + bytes.len()].copy_from_slice(bytes);
    }

    let sparse = tempfile::NamedTempFile::new().unwrap();
    let writer = sparse.as_file();
    writer.set_len(LEN).unwrap();
    writer.write_all_at(&header, 0).unwrap();
    writer.write_all_at(&L2.to_be_bytes(), L1).unwrap();
    writer.write_all_at(&DATA.to_be_bytes(), L2).unwrap();
    let mut expected = vec![0; CLUSTER as usize];
    for (offset, value) in [(0, 0x51), (MAX_TRANSFER, 0x33), (expected.len() - 1, 0x7a)] {
        expected[offset] = value;
        writer.write_all_at(&[value], DATA + offset as u64).unwrap();
    }
    let path = sparse.into_temp_path();
    let input = File::open(&path).unwrap();

    let mut output = Vec::new();
    let job = Job::Expand {
        digest: hash_input(&input, LEN).unwrap(),
        size: CLUSTER,
    };
    assert_eq!(
        prepare_real(job).run(&input, LEN, &mut output).unwrap(),
        Success::Expanded,
    );
    assert_eq!(&output[..expected.len()], expected);
    assert_eq!(output.len(), expected.len() + 32);
    assert_eq!(&output[expected.len()..], &Sha256::digest(&expected)[..]);
}

#[test]
fn short_input_read_is_failure_but_invalid_image_is_refusal() {
    let sparse = tempfile::NamedTempFile::new().unwrap();
    sparse.as_file().set_len(512).unwrap();
    let path = sparse.into_temp_path();
    let input = File::open(&path).unwrap();
    let job = Job::Inspect {
        format: Format::Qcow2,
    };
    assert!(matches!(
        prepare_real(job).run(&input, 512, &mut io::sink()),
        Err(RunError::Refused(Refusal::Invalid))
    ));
    assert!(matches!(
        prepare_real(job).run(&input, 1024, &mut io::sink()),
        Err(RunError::Failure(_))
    ));
}
