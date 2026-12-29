//! QCOW2 images shared with the confined tests in `tests/worker.rs`.

/// The header of an image with one L1 entry and one cluster for the refcount table.
pub fn header(cluster_bits: u32, size: u64, l1: u64, refcounts: u64) -> [u8; 112] {
    let mut header = [0; 112];
    for (at, bytes) in [
        (0, roost_image_codec::MAGIC),
        (4, &3u32.to_be_bytes()),
        (20, &cluster_bits.to_be_bytes()),
        (24, &size.to_be_bytes()),
        (36, &1u32.to_be_bytes()),
        (40, &l1.to_be_bytes()),
        (48, &refcounts.to_be_bytes()),
        (56, &1u32.to_be_bytes()),
        (96, &4u32.to_be_bytes()),
        (100, &104u32.to_be_bytes()),
    ] {
        header[at..at + bytes.len()].copy_from_slice(bytes);
    }
    header
}

/// An image of a zeroed 512-byte disk.
pub fn zeros() -> Vec<u8> {
    let mut image = header(9, 512, 1536, 512).to_vec();
    image.resize(2048, 0);
    image
}

/// An image and its 8 MiB disk. All clusters share one DEFLATE stream.
pub fn compressed() -> (Vec<u8>, Vec<u8>) {
    const CLUSTER: usize = 64 << 10;
    const TABLE: usize = 2 * CLUSTER;
    const DATA: usize = 4 * CLUSTER;

    let disk = vec![0x42u8; 8 << 20];
    let packed = miniz_oxide::deflate::compress_to_vec(&disk[..CLUSTER], 6);
    assert!(packed.len() <= 512);
    let header = header(16, disk.len() as u64, CLUSTER as u64, 3 * CLUSTER as u64);
    let entry = ((1u64 << 62) | DATA as u64).to_be_bytes();

    let mut image = vec![0; DATA + 512];
    for (at, bytes) in [
        (0, header.as_slice()),
        (CLUSTER, &(TABLE as u64).to_be_bytes()),
        (TABLE, entry.repeat(disk.len() / CLUSTER).as_slice()),
        (DATA, packed.as_slice()),
    ] {
        image[at..at + bytes.len()].copy_from_slice(bytes);
    }
    (image, disk)
}
