//! A guest can write anything into its own volume, and an image comes from anywhere. QEMU would
//! believe a header that names another file of the host, so a header may say only what berth knows.

use std::{fs::File, os::unix::fs::FileExt};

use anyhow::Context;
use berth_types::{GiB, Sha256};

use crate::refused;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Expected {
    /// An image with nothing under it.
    Base,
    Overlay {
        base: Sha256,
        /// The most that the disk may have. A VMM that makes it larger does so while it runs.
        size: GiB,
    },
}

const MAGIC: &[u8] = b"QFI\xfb";
/// Version 2 has no feature bits. berth imports no such images.
const VERSION: u32 = 3;
const MIN_HEADER: usize = 104;
/// The largest clusters are 2 MiB, but no header that anybody writes needs more than this.
const MAX_HEADER: usize = 64 << 10;
const CLUSTER_BITS: std::ops::RangeInclusive<u32> = 9..=21;

/// The dirty bit, another compression and extended L2 entries. Not among them: a corrupt file, an
/// external data file, and whatever a later QEMU invents.
const HARMLESS_FEATURES: u64 = 1 | 1 << 3 | 1 << 4;

const END_OF_EXTENSIONS: u32 = 0;
const DATA_FILE: u32 = 0x4441_5441;
const ENCRYPTION: u32 = 0x0537_be77;

pub fn check(file: &File, expected: &Expected) -> anyhow::Result<()> {
    let mut header = vec![0; MAX_HEADER];
    let mut filled = 0;
    while filled < header.len() {
        match file.read_at(&mut header[filled..], filled as u64) {
            Ok(0) => break,
            Ok(count) => filled += count,
            Err(error) => return Err(error).context("reading the qcow2 header"),
        }
    }
    header.truncate(filled);
    check_header(&header, expected).map_err(|reason| refused(format!("qcow2: {reason}")))
}

struct Header<'a>(&'a [u8]);

impl Header<'_> {
    fn bytes<const N: usize>(&self, at: usize) -> Result<[u8; N], String> {
        let part = at.checked_add(N).and_then(|end| self.0.get(at..end));
        part.and_then(|part| part.try_into().ok())
            .ok_or_else(|| "the header is cut off".to_owned())
    }

    fn u32(&self, at: usize) -> Result<u32, String> {
        self.bytes(at).map(u32::from_be_bytes)
    }

    fn u64(&self, at: usize) -> Result<u64, String> {
        self.bytes(at).map(u64::from_be_bytes)
    }

    fn offset(number: u64) -> Result<usize, String> {
        usize::try_from(number).map_err(|_| "an offset is out of range".to_owned())
    }
}

fn check_header(bytes: &[u8], expected: &Expected) -> Result<(), String> {
    let header = Header(bytes);
    if !bytes.starts_with(MAGIC) {
        return Err("this is another format".into());
    }
    if header.u32(32)? != 0 {
        return Err("it is encrypted".into());
    }
    let version = header.u32(4)?;
    if version != VERSION {
        return Err(format!("version {version} is not supported"));
    }
    let length = header_length(&header)?;
    let cluster_bits = header.u32(20)?;
    if !CLUSTER_BITS.contains(&cluster_bits) {
        return Err(format!("clusters of 2^{cluster_bits} bytes"));
    }

    let backing_at = Header::offset(header.u64(8)?)?;
    let backing_len = Header::offset(header.u32(16)?.into())?;
    // QEMU looks for extensions up to here.
    let end = match backing_at {
        0 => 1 << cluster_bits,
        at => at,
    };
    check_extensions(&header, length, end)?;

    match expected {
        Expected::Base if (backing_at, backing_len) != (0, 0) => {
            Err("an image has another file under it".into())
        }
        Expected::Base => Ok(()),
        Expected::Overlay { base, size } => {
            let name = backing_at
                .checked_add(backing_len)
                .and_then(|end| bytes.get(backing_at..end));
            if name != Some(base.to_string().as_bytes()) {
                return Err(format!("the file under it is not {base}"));
            }
            let actual = header.u64(24)?;
            if size.checked_bytes().is_none_or(|most| actual > most) {
                return Err(format!("it has {actual} bytes, more than {size} GiB"));
            }
            Ok(())
        }
    }
}

fn header_length(header: &Header<'_>) -> Result<usize, String> {
    let unknown = header.u64(72)? & !HARMLESS_FEATURES;
    if unknown != 0 {
        return Err(format!("it needs the features {unknown:#x}"));
    }
    let length = Header::offset(header.u32(100)?.into())?;
    if length < MIN_HEADER || length % 8 != 0 {
        return Err(format!("a header of {length} bytes"));
    }
    Ok(length)
}

fn check_extensions(header: &Header<'_>, start: usize, end: usize) -> Result<(), String> {
    let mut at = start;
    while at < end {
        let kind = header.u32(at)?;
        let length = Header::offset(header.u32(at + 4)?.into())?;
        match kind {
            END_OF_EXTENSIONS => return Ok(()),
            DATA_FILE => return Err("its data is in another file".into()),
            ENCRYPTION => return Err("it is encrypted".into()),
            _ => {}
        }
        at = length
            .checked_next_multiple_of(8)
            .and_then(|length| at.checked_add(8)?.checked_add(length))
            .ok_or("an extension is too long")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use proptest::prelude::*;

    use super::*;

    const SIZE: GiB = GiB(10);

    fn digest() -> Sha256 {
        Sha256::of(b"image")
    }

    fn overlay() -> Expected {
        Expected::Overlay {
            base: digest(),
            size: SIZE,
        }
    }

    /// As `qemu-img create` and berth write it.
    fn header(extensions: &[(u32, &[u8])], backing: Option<&str>) -> Vec<u8> {
        let mut bytes = vec![0; 112];
        bytes[..4].copy_from_slice(MAGIC);
        bytes[4..8].copy_from_slice(&3u32.to_be_bytes());
        bytes[20..24].copy_from_slice(&16u32.to_be_bytes());
        bytes[24..32].copy_from_slice(&(SIZE.0 << 30).to_be_bytes());
        bytes[96..100].copy_from_slice(&4u32.to_be_bytes());
        bytes[100..104].copy_from_slice(&112u32.to_be_bytes());
        for (kind, data) in extensions {
            bytes.extend(kind.to_be_bytes());
            bytes.extend(u32::try_from(data.len()).unwrap().to_be_bytes());
            bytes.extend(*data);
            bytes.resize(bytes.len().next_multiple_of(8), 0);
        }
        bytes.extend([0; 8]);
        if let Some(name) = backing {
            let at = bytes.len() as u64;
            bytes[8..16].copy_from_slice(&at.to_be_bytes());
            bytes[16..20].copy_from_slice(&u32::try_from(name.len()).unwrap().to_be_bytes());
            bytes.extend(name.as_bytes());
        }
        bytes.resize(1 << 16, 0);
        bytes
    }

    fn valid() -> Vec<u8> {
        header(
            &[(0xe279_2aca, b"qcow2"), (0x6803_f857, &[7; 48])],
            Some(&digest().to_string()),
        )
    }

    fn patched(at: usize, bytes: &[u8]) -> Vec<u8> {
        let mut header = valid();
        header[at..at + bytes.len()].copy_from_slice(bytes);
        header
    }

    #[test]
    fn what_berth_writes_is_accepted() {
        assert_eq!(check_header(&valid(), &overlay()), Ok(()));
        assert_eq!(check_header(&header(&[], None), &Expected::Base), Ok(()));
        for harmless in [0u8, 1, 8, 16, 25] {
            let features = patched(79, &[harmless]);
            assert_eq!(check_header(&features, &overlay()), Ok(()));
        }
        let before_it_grew = patched(24, &(1u64 << 30).to_be_bytes());
        assert_eq!(check_header(&before_it_grew, &overlay()), Ok(()));
    }

    #[test]
    fn whatever_could_lead_elsewhere_is_refused() {
        let cases = [
            ("no magic", patched(0, b"QCOW")),
            ("an older version", patched(4, &2u32.to_be_bytes())),
            ("a newer version", patched(4, &4u32.to_be_bytes())),
            ("AES", patched(32, &1u32.to_be_bytes())),
            ("LUKS", patched(32, &2u32.to_be_bytes())),
            ("corrupt", patched(79, &[2])),
            ("data file bit", patched(79, &[4])),
            ("unknown bit", patched(72, &[0x80])),
            ("cluster size", patched(20, &40u32.to_be_bytes())),
            ("short header", patched(100, &72u32.to_be_bytes())),
            ("odd header", patched(100, &113u32.to_be_bytes())),
            ("far backing name", patched(8, &u64::MAX.to_be_bytes())),
            (
                "a larger disk",
                patched(24, &((SIZE.0 << 30) + 1).to_be_bytes()),
            ),
            ("no backing", header(&[], None)),
            ("backing path", header(&[], Some("/etc/shadow"))),
            (
                "json backing",
                header(&[], Some("json:{\"driver\":\"nbd\"}")),
            ),
            (
                "another image",
                header(&[], Some(&Sha256::of(b"other").to_string())),
            ),
            (
                "data file name",
                header(&[(DATA_FILE, b"/dev/sda")], Some(&digest().to_string())),
            ),
            (
                "LUKS header",
                header(&[(ENCRYPTION, &[0; 16])], Some(&digest().to_string())),
            ),
        ];
        for (what, bytes) in cases {
            check_header(&bytes, &overlay()).expect_err(what);
        }
        check_header(&valid(), &Expected::Base).unwrap_err();
        let mut old = header(&[], None);
        old[4..8].copy_from_slice(&2u32.to_be_bytes());
        check_header(&old, &Expected::Base).unwrap_err();
        let data_file = header(&[(DATA_FILE, b"/etc/shadow")], None);
        check_header(&data_file, &Expected::Base).unwrap_err();
    }

    #[test]
    fn a_file_that_ends_early_is_refused() {
        let bytes = valid();
        for length in [0, 3, 4, 8, 72, 103, 111, 113, 200] {
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(&bytes[..length]).unwrap();
            let error = check(&file, &overlay()).unwrap_err();
            assert!(crate::is_refusal(&error), "{length}: {error:#}");
        }
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&bytes).unwrap();
        check(&file, &overlay()).unwrap();
    }

    proptest! {
        #[test]
        fn no_header_makes_it_panic(
            changes in proptest::collection::vec((0usize..400, any::<u8>()), 0..12),
            cut in 0usize..500,
        ) {
            let mut bytes = valid();
            for (at, byte) in changes {
                bytes[at] = byte;
            }
            bytes.truncate(cut);
            let _ = check_header(&bytes, &overlay());
            let _ = check_header(&bytes, &Expected::Base);
        }
    }
}
