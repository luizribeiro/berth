//! Writes small ISO 9660 images with Joliet names, which Linux, the BSDs and Windows all read.

const SECTOR: usize = 2048;
/// The first sectors are left for boot loaders.
const DESCRIPTORS: usize = 16;
const PATH_TABLES: usize = DESCRIPTORS + 3;
const ROOTS: usize = PATH_TABLES + 4;
const FILES: usize = ROOTS + 2;

const DESCRIPTOR_ID: &[u8] = b"CD001";
/// Selects UCS-2 level 3.
const JOLIET: &[u8] = b"%/E";
const DIRECTORY: u8 = 2;
const SELF: &[u8] = &[0];
const PARENT: &[u8] = &[1];
/// 1980-01-01 in UTC, so equal files make equal images.
const DATE: [u8; 7] = [80, 1, 1, 0, 0, 0, 0];
const NO_DATE: &[u8; 17] = b"0000000000000000\0";

#[derive(Clone, Copy)]
enum Names {
    /// Capital letters, digits and underscores, which is all that every reader has to accept.
    Plain,
    Joliet,
}

impl Names {
    fn text(self, text: &str, length: usize) -> Vec<u8> {
        let mut bytes = match self {
            Self::Plain => text.as_bytes().to_vec(),
            Self::Joliet => ucs2(text),
        };
        while bytes.len() < length {
            match self {
                Self::Plain => bytes.push(b' '),
                Self::Joliet => bytes.extend([0, b' ']),
            }
        }
        bytes.truncate(length);
        bytes
    }

    fn file(self, name: &str) -> Vec<u8> {
        match self {
            Self::Plain => {
                let short = name.bytes().take(8).map(|byte| match byte {
                    byte if byte.is_ascii_alphanumeric() => byte.to_ascii_uppercase(),
                    _ => b'_',
                });
                short.chain(*b".;1").collect()
            }
            Self::Joliet => ucs2(name),
        }
    }
}

fn ucs2(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_be_bytes).collect()
}

/// Numbers come in both byte orders.
fn both32(number: usize) -> [u8; 8] {
    let number = number as u32;
    let mut bytes = [0; 8];
    bytes[..4].copy_from_slice(&number.to_le_bytes());
    bytes[4..].copy_from_slice(&number.to_be_bytes());
    bytes
}

fn both16(number: u16) -> [u8; 4] {
    let ([a, b], [c, d]) = (number.to_le_bytes(), number.to_be_bytes());
    [a, b, c, d]
}

/// An entry of a directory.
fn record(id: &[u8], sector: usize, length: usize, flags: u8) -> Vec<u8> {
    let mut record = vec![0, 0];
    record.extend(both32(sector));
    record.extend(both32(length));
    record.extend(DATE);
    record.extend([flags, 0, 0]);
    record.extend(both16(1));
    record.push(id.len() as u8);
    record.extend(id);
    if record.len() % 2 == 1 {
        record.push(0);
    }
    record[0] = record.len() as u8;
    record
}

fn put(sector: &mut [u8], at: usize, bytes: &[u8]) {
    sector[at..at + bytes.len()].copy_from_slice(bytes);
}

const PATH_TABLE_LENGTH: usize = 10;

/// Both byte orders of a table whose only entry is the root directory, each in its own sector.
fn path_tables(root: usize) -> [Vec<u8>; 2] {
    let root = root as u32;
    let table =
        |sector: [u8; 4], parent: [u8; 2]| [&[1, 0], &sector[..], &parent, &[0, 0]].concat();
    [
        table(root.to_le_bytes(), 1u16.to_le_bytes()),
        table(root.to_be_bytes(), 1u16.to_be_bytes()),
    ]
}

fn descriptor(names: Names, label: &str, sectors: usize) -> Vec<u8> {
    let (kind, tables, root, escape) = match names {
        Names::Plain => (1, PATH_TABLES, ROOTS, &b""[..]),
        Names::Joliet => (2, PATH_TABLES + 2, ROOTS + 1, JOLIET),
    };
    let mut sector = vec![0; SECTOR];
    put(&mut sector, 0, &[kind]);
    put(&mut sector, 1, DESCRIPTOR_ID);
    put(&mut sector, 6, &[1]);
    put(&mut sector, 8, &names.text("", 32));
    put(&mut sector, 40, &names.text(label, 32));
    put(&mut sector, 80, &both32(sectors));
    put(&mut sector, 88, escape);
    put(&mut sector, 120, &both16(1));
    put(&mut sector, 124, &both16(1));
    put(&mut sector, 128, &both16(SECTOR as u16));
    put(&mut sector, 132, &both32(PATH_TABLE_LENGTH));
    put(&mut sector, 140, &(tables as u32).to_le_bytes());
    put(&mut sector, 148, &(tables as u32 + 1).to_be_bytes());
    put(&mut sector, 156, &record(SELF, root, SECTOR, DIRECTORY));
    for at in [190, 318, 446, 574] {
        put(&mut sector, at, &names.text("", 128));
    }
    for at in [702, 739, 776] {
        put(&mut sector, at, &names.text("", 37));
    }
    for at in [813, 830, 847, 864] {
        put(&mut sector, at, NO_DATE);
    }
    put(&mut sector, 881, &[1]);
    sector
}

/// An image with these files in its root directory. There may only be a few of them, sorted by name,
/// and their names have to differ in the first eight characters.
pub fn image(label: &str, files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut next = FILES;
    let places: Vec<usize> = files
        .iter()
        .map(|(_, content)| {
            let place = next;
            next += content.len().div_ceil(SECTOR);
            place
        })
        .collect();
    let sectors = next;

    let root = |names: Names, own: usize| {
        let mut directory = record(SELF, own, SECTOR, DIRECTORY);
        directory.extend(record(PARENT, own, SECTOR, DIRECTORY));
        for ((name, content), place) in files.iter().zip(&places) {
            directory.extend(record(&names.file(name), *place, content.len(), 0));
        }
        debug_assert!(directory.len() <= SECTOR, "a directory has one sector");
        directory
    };

    let mut image = vec![0; DESCRIPTORS * SECTOR];
    let mut add = |bytes: &[u8]| {
        image.extend(bytes);
        image.resize(image.len().next_multiple_of(SECTOR), 0);
    };
    add(&descriptor(Names::Plain, label, sectors));
    add(&descriptor(Names::Joliet, label, sectors));
    add(&[&[255], DESCRIPTOR_ID, &[1]].concat());
    for table in [ROOTS, ROOTS + 1].into_iter().flat_map(path_tables) {
        add(&table);
    }
    add(&root(Names::Plain, ROOTS));
    add(&root(Names::Joliet, ROOTS + 1));
    for (_, content) in files {
        add(content);
    }
    image
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG: &[u8] = &[b'x'; 5000];

    fn example() -> Vec<u8> {
        image("cidata", &[("meta-data", b"one"), ("user-data", LONG)])
    }

    /// Follows one descriptor to its files, as a driver does.
    fn read(image: &[u8], descriptor: usize) -> Vec<(Vec<u8>, Vec<u8>)> {
        let le = |at: usize| u32::from_le_bytes(image[at..at + 4].try_into().unwrap()) as usize;
        let root = descriptor * SECTOR + 156;
        let (mut at, end) = (le(root + 2) * SECTOR, le(root + 10));
        let end = at + end;
        let mut found = Vec::new();
        while at < end && image[at] != 0 {
            let id = &image[at + 33..at + 33 + usize::from(image[at + 32])];
            if image[at + 25] & DIRECTORY == 0 {
                let start = le(at + 2) * SECTOR;
                found.push((id.to_vec(), image[start..start + le(at + 10)].to_vec()));
            }
            at += usize::from(image[at]);
        }
        found
    }

    #[test]
    fn both_directories_lead_to_the_same_files() {
        let image = example();
        assert_eq!(
            read(&image, DESCRIPTORS),
            [
                (b"META_DAT.;1".to_vec(), b"one".to_vec()),
                (b"USER_DAT.;1".to_vec(), LONG.to_vec()),
            ]
        );
        assert_eq!(
            read(&image, DESCRIPTORS + 1),
            [
                (ucs2("meta-data"), b"one".to_vec()),
                (ucs2("user-data"), LONG.to_vec()),
            ]
        );
        assert_eq!(image.len(), (FILES + 1 + 3) * SECTOR);
    }

    /// Everything before the files, without rows that repeat the one before.
    fn layout(image: &[u8]) -> String {
        let mut text = String::new();
        let mut last = &[][..];
        let start = DESCRIPTORS * SECTOR;
        for (row, bytes) in image[start..FILES * SECTOR].chunks(16).enumerate() {
            if bytes != last {
                let shown = bytes.iter().map(|&byte| match byte {
                    b' '..=b'~' => char::from(byte),
                    _ => '.',
                });
                let shown: String = shown.collect();
                text.push_str(&format!(
                    "{:05x} {bytes:02x?} |{shown}|\n",
                    start + row * 16
                ));
            }
            last = bytes;
        }
        text
    }

    /// xorriso and cloud-init in Debian 13 read images with this layout.
    #[test]
    fn the_layout_does_not_change_by_accident() {
        insta::assert_snapshot!(layout(&example()));
    }
}
