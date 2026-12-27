use std::io;

use berth_image_codec::abi_v1::MAX_TRANSFER;

pub(super) fn read_chunks(
    input_len: u64,
    mut offset: u64,
    bytes: &mut [u8],
    mut read: impl FnMut(u64, &mut [u8]),
) -> io::Result<()> {
    if offset
        .checked_add(bytes.len() as u64)
        .is_none_or(|end| end > input_len)
    {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    for chunk in bytes.chunks_mut(MAX_TRANSFER) {
        read(offset, chunk);
        offset += chunk.len() as u64;
    }
    Ok(())
}

pub(super) fn emit_chunk(bytes: &[u8], emit: impl FnOnce(&[u8])) -> usize {
    let chunk = &bytes[..bytes.len().min(MAX_TRANSFER)];
    if !chunk.is_empty() {
        emit(chunk);
    }
    chunk.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_large_transfers_without_narrowing_offsets() {
        let mut bytes = vec![0; (2 << 20) + 1];
        let offset = (1 << 32) - 1;
        let input_len = offset + bytes.len() as u64;
        let mut reads = Vec::new();
        read_chunks(input_len, offset, &mut bytes, |offset, chunk| {
            reads.push((offset, chunk.len()));
            chunk.fill(37);
        })
        .unwrap();
        assert_eq!(reads.len(), 9);
        for (index, &(at, size)) in reads[..8].iter().enumerate() {
            assert_eq!(
                (at, size),
                (offset + (index * MAX_TRANSFER) as u64, MAX_TRANSFER)
            );
        }
        assert_eq!(reads[8], (input_len - 1, 1));

        let mut writes = Vec::new();
        let mut remaining = &bytes[..];
        while !remaining.is_empty() {
            let count = emit_chunk(remaining, |chunk| {
                assert!(chunk.iter().all(|&byte| byte == 37));
                writes.push(chunk.len());
            });
            remaining = &remaining[count..];
        }
        assert_eq!(writes[..8], [MAX_TRANSFER; 8]);
        assert_eq!(writes[8..], [1]);
    }

    #[test]
    fn rejects_the_entire_invalid_request_before_import() {
        let mut bytes = [0; 2];
        for (length, offset) in [(4, 3), (u64::MAX, u64::MAX - 1)] {
            let error = read_chunks(length, offset, &mut bytes, |_, _| panic!("unexpected read"))
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        }
        read_chunks(0, 0, &mut [], |_, _| panic!("empty read")).unwrap();
        assert_eq!(emit_chunk(&[], |_| panic!("empty emit")), 0);
    }
}
