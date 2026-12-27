//! Native image adapters and the standalone qcow2 writer.

mod expand;
mod pack;
pub use expand::expand;
pub use pack::pack;

use roost_image_codec::{MAGIC, SECTOR, VERSION};

const MIN_HEADER: u32 = 104;

pub fn probe_image() -> [u8; 2048] {
    let mut image = [0; 2048];
    let fields: [(usize, &[u8]); 11] = [
        (0, MAGIC),
        (4, &VERSION.to_be_bytes()),
        (20, &9u32.to_be_bytes()),
        (24, &SECTOR.to_be_bytes()),
        (36, &1u32.to_be_bytes()),
        (40, &512u64.to_be_bytes()),
        (48, &1024u64.to_be_bytes()),
        (56, &1u32.to_be_bytes()),
        (96, &4u32.to_be_bytes()),
        (100, &MIN_HEADER.to_be_bytes()),
        (1024, &1536u64.to_be_bytes()),
    ];
    for (at, bytes) in fields {
        image[at..at + bytes.len()].copy_from_slice(bytes);
    }
    for count in image[1536..1544].as_chunks_mut::<2>().0 {
        *count = 1u16.to_be_bytes();
    }
    image
}

#[cfg(test)]
pub mod tests {
    use roost_image_codec::{MAGIC, VERSION};

    /// What `qemu-img create -f qcow2 x 10G` writes, as far as it matters.
    pub fn header() -> Vec<u8> {
        let mut header = vec![0; 4 << 16];
        put(&mut header, 0, MAGIC);
        put(&mut header, 4, &VERSION.to_be_bytes());
        put(&mut header, 20, &16u32.to_be_bytes());
        put(&mut header, 24, &(10u64 << 30).to_be_bytes());
        put(&mut header, 36, &20u32.to_be_bytes());
        put(&mut header, 40, &(3u64 << 16).to_be_bytes());
        put(&mut header, 48, &(1u64 << 16).to_be_bytes());
        put(&mut header, 56, &1u32.to_be_bytes());
        put(&mut header, 96, &4u32.to_be_bytes());
        put(&mut header, 100, &112u32.to_be_bytes());
        header
    }

    pub fn put(header: &mut [u8], at: usize, bytes: &[u8]) {
        header[at..at + bytes.len()].copy_from_slice(bytes);
    }
}
