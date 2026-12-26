//! Reads an export of an NBD server: as much of the protocol as QEMU speaks to somebody who only
//! reads. <https://github.com/NetworkBlockDevice/nbd/blob/master/doc/proto.md>

use std::io::{self, Read, Write};

use crate::disk::Content;

const GREETING: &[u8] = b"NBDMAGICIHAVEOPT";
/// The newest handshake, and no zeros behind it.
const CLIENT_FLAGS: u32 = 3;
const HAS_FIXED_NEWSTYLE: u16 = 1;

const OPTION: &[u8] = b"IHAVEOPT";
const OPTION_REPLY: u64 = 0x0003_e889_0455_65a9;
const GO: u32 = 7;
const STRUCTURED_REPLY: u32 = 8;
const SET_META_CONTEXT: u32 = 10;
const ACK: u32 = 1;
const INFO: u32 = 3;
const META_CONTEXT: u32 = 4;
const IS_ERROR: u32 = 1 << 31;
const INFO_EXPORT: u16 = 0;

const REQUEST: u32 = 0x2560_9513;
const READ: u16 = 0;
const BLOCK_STATUS: u16 = 7;
const SIMPLE_REPLY: u32 = 0x6744_6698;
const CHUNK_REPLY: u32 = 0x668e_33ef;
const DONE: u16 = 1;
const OFFSET_DATA: u16 = 1;
const OFFSET_HOLE: u16 = 2;
const STATUS: u16 = 5;
const IS_ERROR_CHUNK: u16 = 1 << 15;

const ALLOCATION: &str = "base:allocation";
const READS_AS_ZERO: u32 = 2;

/// The server answers in units that every client may ask for.
const SECTOR: u64 = 512;
const ONE_ANSWER: u64 = 1 << 30;
/// More than any answer has that is not data.
const MAX_SMALL: usize = 1 << 20;

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("the NBD server {what}"))
}

/// One connection to one export.
pub struct Client<S> {
    stream: S,
    size: u64,
    context: u32,
    cookie: u64,
    /// The last answer: from where to where the disk is the same, and whether it is zero there.
    extents: Vec<(u64, u64, bool)>,
}

impl<S: Read + Write> Client<S> {
    pub fn new(mut stream: S, export: &str) -> io::Result<Self> {
        let mut greeting = [0; 16];
        stream.read_exact(&mut greeting)?;
        if greeting != GREETING || u16::from_be_bytes(array(&mut stream)?) & HAS_FIXED_NEWSTYLE == 0
        {
            return Err(invalid("is too old"));
        }
        stream.write_all(&CLIENT_FLAGS.to_be_bytes())?;
        let mut client = Self {
            stream,
            size: 0,
            context: 0,
            cookie: 0,
            extents: Vec::new(),
        };
        client.option(STRUCTURED_REPLY, &[], |_, _| Ok(()))?;

        let length = |text: &str| u32::try_from(text.len()).map_err(io::Error::other);
        let mut query = Vec::new();
        for (count, text) in [(None, export), (Some(1_u32), ALLOCATION)] {
            query.extend(count.map(u32::to_be_bytes).into_iter().flatten());
            query.extend(length(text)?.to_be_bytes());
            query.extend(text.as_bytes());
        }
        let mut context = None;
        client.option(SET_META_CONTEXT, &query, |reply, data| {
            if reply == META_CONTEXT {
                context = Some(u32::from_be_bytes(*first(data)?.0));
            }
            Ok(())
        })?;
        client.context = context.ok_or_else(|| invalid("does not say what is allocated"))?;

        let mut go = length(export)?.to_be_bytes().to_vec();
        go.extend(export.as_bytes());
        go.extend(0_u16.to_be_bytes());
        let mut size = None;
        client.option(GO, &go, |reply, data| {
            if reply == INFO {
                let (kind, data) = first(data)?;
                if u16::from_be_bytes(*kind) == INFO_EXPORT {
                    size = Some(u64::from_be_bytes(*first(data)?.0));
                }
            }
            Ok(())
        })?;
        client.size = size.ok_or_else(|| invalid("does not say how large the disk is"))?;
        Ok(client)
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    /// Sends an option and hands every reply before the last one to `reply`.
    fn option(
        &mut self,
        option: u32,
        data: &[u8],
        mut reply: impl FnMut(u32, &[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        let length = u32::try_from(data.len()).map_err(io::Error::other)?;
        let mut message = OPTION.to_vec();
        message.extend(option.to_be_bytes());
        message.extend(length.to_be_bytes());
        message.extend(data);
        self.stream.write_all(&message)?;
        loop {
            let magic = u64::from_be_bytes(array(&mut self.stream)?);
            let answers = u32::from_be_bytes(array(&mut self.stream)?);
            let kind = u32::from_be_bytes(array(&mut self.stream)?);
            let data = self.small()?;
            if magic != OPTION_REPLY || answers != option {
                return Err(invalid("answers something else"));
            }
            match kind {
                ACK => return Ok(()),
                kind if kind & IS_ERROR != 0 => {
                    let reason = String::from_utf8_lossy(&data);
                    return Err(invalid(&format!("refuses option {option}: {reason}")));
                }
                kind => reply(kind, &data)?,
            }
        }
    }

    /// A length and that many bytes.
    fn small(&mut self) -> io::Result<Vec<u8>> {
        let length = u32::from_be_bytes(array(&mut self.stream)?) as usize;
        if length > MAX_SMALL {
            return Err(invalid("sends too much"));
        }
        let mut data = vec![0; length];
        self.stream.read_exact(&mut data)?;
        Ok(data)
    }

    fn request(&mut self, kind: u16, offset: u64, length: u32) -> io::Result<()> {
        self.cookie += 1;
        let mut message = REQUEST.to_be_bytes().to_vec();
        message.extend(0_u16.to_be_bytes());
        message.extend(kind.to_be_bytes());
        message.extend(self.cookie.to_be_bytes());
        message.extend(offset.to_be_bytes());
        message.extend(length.to_be_bytes());
        self.stream.write_all(&message)
    }

    /// The next part of an answer: whether it is the last one, its kind and its length.
    fn chunk(&mut self) -> io::Result<(bool, u16, usize)> {
        match u32::from_be_bytes(array(&mut self.stream)?) {
            CHUNK_REPLY => {}
            SIMPLE_REPLY => {
                let error = u32::from_be_bytes(array(&mut self.stream)?);
                return Err(invalid(&format!("fails with error {error}")));
            }
            _ => return Err(invalid("lost its place")),
        }
        let flags = u16::from_be_bytes(array(&mut self.stream)?);
        let kind = u16::from_be_bytes(array(&mut self.stream)?);
        if u64::from_be_bytes(array(&mut self.stream)?) != self.cookie {
            return Err(invalid("answers something else"));
        }
        if kind & IS_ERROR_CHUNK != 0 {
            let data = self.small()?;
            let (error, _) = first(&data)?;
            let error = io::Error::from_raw_os_error(i32::from_be_bytes(*error));
            return Err(io::Error::new(
                error.kind(),
                format!("reading the disk: {error}"),
            ));
        }
        let length = u32::from_be_bytes(array(&mut self.stream)?) as usize;
        Ok((flags & DONE != 0, kind, length))
    }

    /// Asks what is at `from`, which must be inside the disk.
    fn look(&mut self, from: u64) -> io::Result<()> {
        let from = from / SECTOR * SECTOR;
        let length = (self.size - from).min(ONE_ANSWER);
        self.request(
            BLOCK_STATUS,
            from,
            u32::try_from(length).map_err(io::Error::other)?,
        )?;
        self.extents.clear();
        loop {
            let (is_last, kind, length) = self.chunk()?;
            if length > MAX_SMALL {
                return Err(invalid("sends too much"));
            }
            let mut data = vec![0; length];
            self.stream.read_exact(&mut data)?;
            if kind == STATUS {
                let (context, mut data) = first(&data)?;
                let mut at = from;
                while u32::from_be_bytes(*context) == self.context && !data.is_empty() {
                    let (length, rest) = first(data)?;
                    let (flags, rest) = first(rest)?;
                    let end = at + u64::from(u32::from_be_bytes(*length));
                    let is_zero = u32::from_be_bytes(*flags) & READS_AS_ZERO != 0;
                    self.extents.push((at, end, is_zero));
                    (at, data) = (end, rest);
                }
            }
            if is_last {
                break;
            }
        }
        if self.extents.first().is_none_or(|(_, end, _)| *end <= from) {
            return Err(invalid("does not say what is allocated"));
        }
        Ok(())
    }
}

impl<S: Read + Write + Send> Content for Client<S> {
    fn read_at(&mut self, buffer: &mut [u8], offset: u64) -> io::Result<()> {
        let length = u32::try_from(buffer.len()).map_err(io::Error::other)?;
        self.request(READ, offset, length)?;
        let mut missing = buffer.len();
        loop {
            let (is_last, kind, length) = self.chunk()?;
            match kind {
                OFFSET_DATA if length >= 8 => {
                    let at = u64::from_be_bytes(array(&mut self.stream)?);
                    let place = place(buffer, offset, at, length - 8)?;
                    self.stream.read_exact(place)?;
                    missing = missing.saturating_sub(length - 8);
                }
                OFFSET_HOLE if length == 12 => {
                    let at = u64::from_be_bytes(array(&mut self.stream)?);
                    let length = u32::from_be_bytes(array(&mut self.stream)?) as usize;
                    place(buffer, offset, at, length)?.fill(0);
                    missing = missing.saturating_sub(length);
                }
                _ if length == 0 => {}
                _ => return Err(invalid("sends something else than data")),
            }
            if is_last {
                break;
            }
        }
        match missing {
            0 => Ok(()),
            _ => Err(invalid("sends less than was asked for")),
        }
    }

    fn next_data(&mut self, from: u64) -> io::Result<Option<u64>> {
        let mut from = from;
        while from < self.size {
            let known = self
                .extents
                .iter()
                .find(|(at, end, _)| (*at..*end).contains(&from));
            match known {
                Some((_, _, false)) => return Ok(Some(from)),
                Some((_, end, true)) => from = *end,
                None => self.look(from)?,
            }
        }
        Ok(None)
    }
}

/// Where in `buffer`, which begins at `offset` of the disk, `length` bytes from `at` go.
fn place(buffer: &mut [u8], offset: u64, at: u64, length: usize) -> io::Result<&mut [u8]> {
    let start = at
        .checked_sub(offset)
        .and_then(|start| usize::try_from(start).ok());
    start
        .and_then(|start| buffer.get_mut(start..start.checked_add(length)?))
        .ok_or_else(|| invalid("sends what nobody asked for"))
}

fn array<const N: usize>(stream: &mut impl Read) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    stream.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn first<const N: usize>(data: &[u8]) -> io::Result<(&[u8; N], &[u8])> {
    data.split_first_chunk()
        .ok_or_else(|| invalid("sends too little"))
}

#[cfg(test)]
mod tests {
    use std::{os::unix::net::UnixStream, thread};

    use super::*;

    /// A part of a disk: its length and the byte that it is full of.
    type Parts = &'static [(u32, u8)];

    /// Serves reads and questions the way QEMU does.
    fn serve(mut stream: UnixStream, parts: Parts) -> io::Result<()> {
        let reply = |option: u32, kind: u32, data: &[u8]| {
            let mut bytes = OPTION_REPLY.to_be_bytes().to_vec();
            for number in [option, kind, u32::try_from(data.len()).unwrap()] {
                bytes.extend(number.to_be_bytes());
            }
            [&bytes, data].concat()
        };
        let content: Vec<u8> = parts
            .iter()
            .flat_map(|(length, byte)| vec![*byte; *length as usize])
            .collect();
        stream.write_all(&[GREETING, &3_u16.to_be_bytes()].concat())?;
        assert_eq!(array(&mut stream)?, CLIENT_FLAGS.to_be_bytes());
        loop {
            assert_eq!(array(&mut stream)?, *b"IHAVEOPT");
            let option = u32::from_be_bytes(array(&mut stream)?);
            let mut data = vec![0; u32::from_be_bytes(array(&mut stream)?) as usize];
            stream.read_exact(&mut data)?;
            let size = u64::try_from(content.len()).unwrap().to_be_bytes();
            let answer = match option {
                SET_META_CONTEXT => {
                    assert_eq!(data, b"\0\0\0\x04disk\0\0\0\x01\0\0\0\x0fbase:allocation");
                    [&9_u32.to_be_bytes()[..], b"base:allocation"].concat()
                }
                GO => [&INFO_EXPORT.to_be_bytes()[..], &size, &[0, 1]].concat(),
                _ => Vec::new(),
            };
            let kind = if option == GO { INFO } else { META_CONTEXT };
            if !answer.is_empty() {
                stream.write_all(&reply(option, kind, &answer))?;
            }
            stream.write_all(&reply(option, ACK, &[]))?;
            if option == GO {
                break;
            }
        }
        loop {
            let mut request = [0; 28];
            stream.read_exact(&mut request)?;
            let kind = u16::from_be_bytes([request[6], request[7]]);
            let offset = u64::from_be_bytes(request[16..24].try_into().unwrap());
            let length = u32::from_be_bytes(request[24..].try_into().unwrap());
            let chunk = |flags: u16, kind: u16, data: &[u8]| {
                let mut bytes = CHUNK_REPLY.to_be_bytes().to_vec();
                bytes.extend(flags.to_be_bytes());
                bytes.extend(kind.to_be_bytes());
                bytes.extend(&request[8..16]);
                bytes.extend(u32::try_from(data.len()).unwrap().to_be_bytes());
                [&bytes, data].concat()
            };
            let at = usize::try_from(offset).unwrap();
            if kind == READ {
                let (first, second) = content[at..at + length as usize].split_at(1);
                let data = [&offset.to_be_bytes()[..], first].concat();
                stream.write_all(&chunk(0, OFFSET_DATA, &data))?;
                let offset = (offset + 1).to_be_bytes();
                if second.iter().all(|byte| *byte == 0) {
                    let length = u32::try_from(second.len()).unwrap().to_be_bytes();
                    let hole = [&offset[..], &length].concat();
                    stream.write_all(&chunk(0, OFFSET_HOLE, &hole))?;
                } else {
                    stream.write_all(&chunk(0, OFFSET_DATA, &[&offset[..], second].concat()))?;
                }
                stream.write_all(&chunk(DONE, 0, &[]))?;
            } else {
                // One part for each question, so the client has to ask again.
                let mut end = 0;
                let part = parts.iter().find(|(length, _)| {
                    end += u64::from(*length);
                    offset < end
                });
                let flags = part.map_or(0, |(_, byte)| if *byte == 0 { 3 } else { 0 });
                let length = u32::try_from(end - offset).unwrap();
                let mut data = 9_u32.to_be_bytes().to_vec();
                data.extend(length.to_be_bytes());
                data.extend(u32::to_be_bytes(flags));
                stream.write_all(&chunk(DONE, STATUS, &data))?;
            }
        }
    }

    #[test]
    fn a_disk_is_read_with_its_holes() {
        const PARTS: Parts = &[(1024, 7), (4096, 0), (512, 0), (2048, 9), (512, 0)];
        let (ours, theirs) = UnixStream::pair().unwrap();
        thread::spawn(move || serve(theirs, PARTS));
        let mut disk = Client::new(ours, "disk").unwrap();
        assert_eq!(disk.size(), 8192);
        assert_eq!(disk.next_data(0).unwrap(), Some(0));
        assert_eq!(disk.next_data(1000).unwrap(), Some(1000));
        assert_eq!(disk.next_data(1024).unwrap(), Some(5632));
        assert_eq!(disk.next_data(7680).unwrap(), None);
        assert_eq!(disk.next_data(8192).unwrap(), None);
        let mut buffer = vec![1; 2048];
        disk.read_at(&mut buffer, 0).unwrap();
        assert!(buffer[..1024].iter().all(|byte| *byte == 7));
        assert!(buffer[1024..].iter().all(|byte| *byte == 0));
        disk.read_at(&mut buffer, 1024).unwrap();
        assert!(buffer.iter().all(|byte| *byte == 0));
    }

    struct Fixed<'a>(&'a [u8]);

    impl Read for Fixed<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.0.read(buffer)
        }
    }

    impl Write for Fixed<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A read that is cut short, or that fails, must never look like a disk full of zeros.
    #[test]
    fn an_answer_that_is_not_whole_is_an_error() {
        let read = |answer: &[u8]| {
            let mut client = Client {
                stream: Fixed(answer),
                size: 4096,
                context: 9,
                cookie: 0,
                extents: Vec::new(),
            };
            client.read_at(&mut [0; 4], 512)
        };
        let chunk = |flags: u16, kind: u16, data: &[u8]| {
            let mut bytes = CHUNK_REPLY.to_be_bytes().to_vec();
            bytes.extend(flags.to_be_bytes());
            bytes.extend(kind.to_be_bytes());
            bytes.extend(1_u64.to_be_bytes());
            bytes.extend(u32::try_from(data.len()).unwrap().to_be_bytes());
            [&bytes, data].concat()
        };
        let at = |offset: u64, data: &[u8]| [&offset.to_be_bytes()[..], data].concat();
        read(&chunk(DONE, OFFSET_DATA, &at(512, b"abcd"))).unwrap();
        for wrong in [
            chunk(DONE, OFFSET_DATA, &at(512, b"abc")),
            chunk(DONE, OFFSET_DATA, &at(513, b"abcd")),
            chunk(DONE, OFFSET_DATA, &at(0, b"abcd")),
            chunk(DONE, 0, b""),
            chunk(DONE, IS_ERROR_CHUNK | 1, &[0, 0, 0, 5, 0, 0]),
            [SIMPLE_REPLY.to_be_bytes(), 5_u32.to_be_bytes()].concat(),
            Vec::new(),
        ] {
            read(&wrong).unwrap_err();
        }
    }
}
