use std::{collections::BTreeMap, fmt::Write as _};

use roost_types::Sha256;

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

/// Larger disks have larger pieces, or there would be too many files to look after.
pub const fn piece_size(disk: u64) -> u32 {
    if disk > 256 * GIB {
        4 * MIB as u32
    } else {
        MIB as u32
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("line {line} of the list of pieces is wrong: {reason}")]
pub struct ListError {
    pub line: usize,
    pub reason: &'static str,
}

/// Which piece holds which part of a disk. A part that has none is zero.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PieceList {
    /// In bytes, like the next one.
    pub size: u64,
    pub chunk: u32,
    /// By their number from the start of the disk.
    pub pieces: BTreeMap<u64, Sha256>,
}

impl PieceList {
    pub fn new(size: u64) -> Self {
        Self {
            size,
            chunk: piece_size(size),
            pieces: BTreeMap::new(),
        }
    }

    /// How many parts the disk has. The last one can be shorter.
    pub fn parts(&self) -> u64 {
        self.size.div_ceil(u64::from(self.chunk))
    }

    pub fn to_text(&self) -> String {
        let mut text = format!("size {}\nchunk {}\n", self.size, self.chunk);
        for (part, piece) in &self.pieces {
            // Writing into a string cannot fail.
            let _ = writeln!(text, "{part} {piece}");
        }
        text
    }

    pub fn parse(text: &str) -> Result<Self, ListError> {
        let wrong = |line, reason| ListError { line, reason };
        let mut lines = text.lines().zip(1..);
        let mut number = |what: &str| {
            let (line, _) = lines.next()?;
            line.strip_prefix(what)?.strip_prefix(' ')?.parse().ok()
        };
        let size: u64 = number("size").ok_or(wrong(1, "it must say the size of the disk"))?;
        let chunk = number("chunk")
            .and_then(|chunk| u32::try_from(chunk).ok())
            .filter(|chunk| (512..=64 * MIB as u32).contains(chunk) && chunk.is_power_of_two())
            .ok_or(wrong(2, "it must say the size of a piece"))?;
        let mut list = Self {
            size,
            chunk,
            pieces: BTreeMap::new(),
        };
        for (text, line) in lines {
            let (part, piece) = text
                .split_once(' ')
                .and_then(|(part, piece)| Some((part.parse().ok()?, piece.parse().ok()?)))
                .ok_or(wrong(line, "it must have a number and the name of a piece"))?;
            if part >= list.parts() {
                return Err(wrong(line, "the disk ends before this piece"));
            }
            if (list.pieces.last_key_value()).is_some_and(|(last, _)| *last >= part) {
                return Err(wrong(line, "the pieces are not in order"));
            }
            list.pieces.insert(part, piece);
        }
        Ok(list)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn a_list_that_cannot_be_right_is_refused() {
        let piece = Sha256::of(b"a");
        let list = |lines: &str| PieceList::parse(&format!("size 2097153\nchunk 1048576\n{lines}"));
        assert_eq!(list("").unwrap().parts(), 3);
        assert!(list(&format!("0 {piece}\n2 {piece}\n")).is_ok());
        for (line, wrong) in [
            (3, format!("3 {piece}\n")),
            (3, format!("-1 {piece}\n")),
            (3, "0 ../../etc/passwd\n".to_owned()),
            (4, format!("1 {piece}\n0 {piece}\n")),
            (4, format!("1 {piece}\n1 {piece}\n")),
        ] {
            assert_eq!(list(&wrong).unwrap_err().line, line, "{wrong}");
        }
        for (line, wrong) in [
            (1, ""),
            (1, "size many\n"),
            (2, "size 1\n"),
            (2, "size 1\nchunk 0\n"),
            (2, "size 1\nchunk 1000000\n"),
        ] {
            assert_eq!(PieceList::parse(wrong).unwrap_err().line, line, "{wrong}");
        }
    }

    #[test]
    fn only_large_disks_have_large_pieces() {
        assert_eq!(piece_size(0), 1 << 20);
        assert_eq!(piece_size(256 * GIB), 1 << 20);
        assert_eq!(piece_size(257 * GIB), 4 << 20);
    }

    proptest! {
        #[test]
        fn a_list_survives_its_text(
            size in 0..(600 * GIB),
            parts in proptest::collection::btree_map(0..600_u64, any::<[u8; 32]>(), 0..20),
        ) {
            let mut list = PieceList::new(size);
            let parts = parts.into_iter().filter(|(part, _)| *part < list.parts());
            let parts = parts.map(|(part, piece)| (part, Sha256::new(piece)));
            list.pieces = parts.collect::<Vec<_>>().into_iter().collect();
            prop_assert_eq!(PieceList::parse(&list.to_text()), Ok(list));
        }
    }
}
