use std::{
    fs::File,
    io::{self, Read, Write},
    os::unix::fs::FileExt,
};

use roost_image_codec::{CodecError, MAX_HEADER, ReadAt, expand_qcow2};
use roost_types::Sha256;
use sha2::Digest;

struct Image<'a>(&'a File, u64);

impl ReadAt for Image<'_> {
    fn len(&self) -> u64 {
        self.1
    }

    fn read_exact_at(&self, offset: u64, dst: &mut [u8]) -> io::Result<()> {
        self.0.read_exact_at(dst, offset)
    }
}

struct HashOutput<W> {
    writer: W,
    hash: sha2::Sha256,
}

impl<W: Write> Write for HashOutput<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = self.writer.write(bytes)?;
        self.hash.update(&bytes[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

#[doc(alias = "image.expand")]
pub fn expand(
    mut image: &File,
    length: u64,
    expected: Sha256,
    size: u64,
    out: impl Write,
) -> io::Result<Sha256> {
    let mut buffer = vec![0; MAX_HEADER];
    let mut hash = sha2::Sha256::new();
    loop {
        let count = image.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    if Sha256::new(hash.finalize().into()) != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the image does not match its digest",
        ));
    }
    drop(buffer);
    let mut output = HashOutput {
        writer: out,
        hash: sha2::Sha256::new(),
    };
    expand_qcow2(&Image(image, length), Some(size), &mut output).map_err(|error| match error {
        CodecError::Io(error) => error,
        CodecError::Truncated => io::Error::new(io::ErrorKind::UnexpectedEof, error),
        error => io::Error::new(io::ErrorKind::InvalidData, error),
    })?;
    Ok(Sha256::new(output.hash.finalize().into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Seek;

    #[test]
    fn rejects_wrong_input_digest_and_hashes_exact_output() {
        let input = super::super::probe_image();
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&input).unwrap();
        file.rewind().unwrap();

        let (length, expected) = (input.len() as u64, Sha256::of(&input));
        let mut bytes = Vec::new();
        let error = expand(&file, length, Sha256::of(&[]), 512, &mut bytes).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(error.to_string(), "the image does not match its digest");
        assert!(bytes.is_empty());

        file.rewind().unwrap();
        let error = expand(&file, length, expected, 1024, &mut bytes).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(error.to_string(), "the image has the wrong virtual size");
        assert!(bytes.is_empty());

        file.rewind().unwrap();
        let digest = expand(&file, length, expected, 512, &mut bytes).unwrap();
        assert_eq!(bytes, [0; 512]);
        assert_eq!(digest, Sha256::of(&bytes));
    }
}
