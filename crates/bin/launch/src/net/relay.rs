//! Carries frames between a VMM and passt, which both put the length in front of each.

use std::{
    collections::HashSet,
    io::{self, Read, Write},
    net::{IpAddr, Shutdown},
    ops::Range,
    os::unix::net::{UnixListener, UnixStream},
    process::Child,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    thread,
    time::Instant,
};

use anyhow::{Context, bail};
use roost_types::Reach;

use super::{
    RESOLVERS, ROUTERS,
    frames::{Target, pong, refuse},
    judge::{Callers, Limits, Places, Rules, Verdict},
    mark::Mark,
    names::{Names, Question},
    place::Place,
};
use crate::FAILED;

/// The length in front of a frame.
const LENGTH: usize = 4;
/// passt gives up on whoever sends a longer frame.
const LONGEST: usize = u16::MAX as usize;
/// For several of the longest frames.
const ROOM: usize = 256 << 10;
/// Whoever sends more at once does not wait for all the answers.
const ANSWERS: usize = 64 << 10;

/// Cuts what comes from a stream into frames.
struct Frames {
    buffer: Vec<u8>,
    /// Where the start of a frame is whose end has not come yet.
    rest: Range<usize>,
    /// How much of a frame that is too long is still to come.
    skip: usize,
}

impl Frames {
    fn new() -> Self {
        Self {
            buffer: vec![0; ROOM],
            rest: 0..0,
            skip: 0,
        }
    }

    /// Waits for frames, and returns those that pass, with their lengths. `None` at the end.
    fn next(
        &mut self,
        mut stream: impl Read,
        mut passes: impl FnMut(&[u8]) -> bool,
    ) -> io::Result<Option<&[u8]>> {
        self.buffer.copy_within(self.rest.clone(), 0);
        let held = self.rest.len();
        self.rest = 0..held;
        let count = stream.read(&mut self.buffer[held..])?;
        if count == 0 {
            return Ok(None);
        }
        let bytes = &mut self.buffer[..held + count];
        let (mut at, mut kept) = (0, 0);
        loop {
            let skipped = self.skip.min(bytes.len() - at);
            at += skipped;
            self.skip -= skipped;
            let Some(&length) = bytes[at..].first_chunk::<LENGTH>() else {
                break;
            };
            let length = usize::try_from(u32::from_be_bytes(length)).unwrap_or(usize::MAX);
            if length > LONGEST {
                self.skip = length.saturating_add(LENGTH);
                continue;
            }
            let end = at + LENGTH + length;
            let Some(frame) = bytes.get(at + LENGTH..end) else {
                break;
            };
            if passes(frame) {
                if at != kept {
                    bytes.copy_within(at..end, kept);
                }
                kept += end - at;
            }
            at = end;
        }
        self.rest = at..bytes.len();
        Ok(Some(&self.buffer[..kept]))
    }
}

struct Shared {
    /// The VMM, if one is there. Only whole frames may be written while this is held.
    client: Mutex<Option<UnixStream>>,
    callers: Callers,
    rules: Rules,
}

impl Shared {
    fn client(&self) -> MutexGuard<'_, Option<UnixStream>> {
        self.client.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn send(&self, frames: &[u8]) {
        if let Some(client) = &mut *self.client()
            && client.write_all(frames).is_err()
        {
            // It may have got a part of a frame, and could not tell where the next one starts.
            let _ = client.shutdown(Shutdown::Both);
        }
    }

    fn to_guest(&self, mut passt: UnixStream, mark: &mut Mark) -> io::Result<()> {
        let mut frames = Frames::new();
        while let Some(all) = frames.next(&mut passt, |frame| {
            let now = Instant::now();
            if self.rules.listen(frame, &self.callers, now) {
                mark.renew(now);
            }
            true
        })? {
            self.send(all);
        }
        Ok(())
    }

    fn to_passt(
        &self,
        mut client: &UnixStream,
        mut passt: &UnixStream,
        places: &mut impl Places,
        names: &mut Names,
        refusals: &mut Refusals,
    ) -> io::Result<End> {
        let mut frames = Frames::new();
        let (mut answers, mut needs_new_start) = (Vec::new(), false);
        while let Some(passed) = frames.next(&mut client, |frame| {
            let now = Instant::now();
            let verdict = self.rules.judge(frame, places, &self.callers, now);
            let verdict = match verdict {
                Verdict::Resolve(packet) => match names.ask(packet.to, now) {
                    Question::IsAnswered => Verdict::Pass,
                    Question::IsLost => Verdict::Refuse(packet),
                    Question::NeedsNewStart => {
                        needs_new_start = true;
                        Verdict::Drop
                    }
                },
                verdict => verdict,
            };
            let has_room = answers.len() < ANSWERS;
            match verdict {
                Verdict::Refuse(packet) => {
                    if let Some(line) = refusals.note(packet.target(), self.rules.reach, places) {
                        eprintln!("roost-launch: {line}");
                    }
                    if has_room {
                        refuse(frame, &packet, &mut answers);
                    }
                }
                Verdict::Pong(packet) if has_room => pong(frame, &packet, &mut answers),
                Verdict::Pong(_) | Verdict::Resolve(_) | Verdict::Pass | Verdict::Drop => {}
            }
            verdict == Verdict::Pass
        })? {
            if needs_new_start {
                return Ok(End::NewResolvers);
            }
            passt.write_all(passed)?;
            if !answers.is_empty() {
                self.send(&answers);
                answers.clear();
            }
        }
        Ok(End::HungUp)
    }
}

/// Why nothing comes from the guest any more.
enum End {
    HungUp,
    NewResolvers,
}

/// Where the guest wanted to go. Whoever wonders why a program in it finds nobody reads this in the log.
#[derive(Default)]
struct Refusals(HashSet<IpAddr>);

impl Refusals {
    /// A guest can try any number of addresses.
    const MOST: usize = 50;

    /// What to say about an address the first time.
    fn note(&mut self, target: Target, reach: Reach, places: &mut impl Places) -> Option<String> {
        let to = target.address;
        let is_ours = ROUTERS.contains(&to) || RESOLVERS.contains(&to);
        if is_ours || self.0.len() >= Self::MOST || !self.0.insert(to) {
            return None;
        }
        let what = match places.place(target) {
            Place::Internet => "which is on the internet",
            Place::Lan => "which is in the local network of the host",
            Place::Host | Place::Loopback => "which only the host reaches",
            Place::Nowhere => "to which the host has no route",
        };
        let last = if self.0.len() == Self::MOST {
            ". More refusals are not in this log"
        } else {
            ""
        };
        Some(format!(
            "refused {to}, {what}: the VM has reach {reach}{last}"
        ))
    }
}

/// Ends the program together with a thread, however that ends. With one direction alone it would look
/// like a slow network, and nobody would start it again.
struct EndsTogether;

impl Drop for EndsTogether {
    fn drop(&mut self) {
        std::process::exit(FAILED.into());
    }
}

/// A passt that runs, and this program's end of its frames.
pub struct Passt {
    pub child: Child,
    pub stream: UnixStream,
}

/// Serves one VMM after the other for as long as passt runs and asks the right resolvers.
pub fn run(
    listener: &UnixListener,
    passt: Passt,
    rules: Rules,
    limits: Limits,
    mut names: Names,
    mut places: impl Places,
    mut mark: Mark,
) -> anyhow::Result<()> {
    let shared = Arc::new(Shared {
        client: Mutex::new(None),
        callers: Callers::new(limits),
        rules,
    });
    let Passt {
        mut child,
        stream: passt,
    } = passt;
    let (other, from_passt) = (Arc::clone(&shared), passt.try_clone()?);
    let mut refusals = Refusals::default();
    let to_guest = move || {
        let _ends = EndsTogether;
        let result = other.to_guest(from_passt, &mut mark);
        // It closes its side when it ends.
        eprintln!("roost-launch: passt ended: {result:?}, {:?}", child.wait());
    };
    thread::Builder::new().spawn(to_guest)?;
    loop {
        let (client, _) = listener.accept().context("waiting for the VMM")?;
        *shared.client() = Some(client.try_clone()?);
        match shared.to_passt(&client, &passt, &mut places, &mut names, &mut refusals) {
            Ok(End::HungUp) => {}
            // The VMM connects again, and the guest asks again.
            Ok(End::NewResolvers) => {
                bail!("the host has other resolvers now, so passt starts again")
            }
            Err(error) => eprintln!("roost-launch: the VMM hung up: {error}"),
        }
        *shared.client() = None;
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use proptest::{collection::vec, prelude::*};

    use super::{super::frames::testing::*, *};

    /// Gives as much at a time as it is told to.
    struct Pieces<'a>(&'a [u8], std::vec::IntoIter<usize>);

    impl Read for Pieces<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let count = self.1.next().unwrap_or(usize::MAX);
            let (now, rest) = self.0.split_at(count.min(buffer.len()).min(self.0.len()));
            buffer[..now.len()].copy_from_slice(now);
            self.0 = rest;
            Ok(now.len())
        }
    }

    fn with_length(frame: &[u8]) -> Vec<u8> {
        let length = u32::try_from(frame.len()).unwrap();
        [&length.to_be_bytes(), frame].concat()
    }

    struct Everywhere(Place);

    impl Places for Everywhere {
        fn refresh(&mut self) {}

        fn place(&mut self, _: Target) -> Place {
            self.0
        }
    }

    #[test]
    fn the_log_says_once_what_was_refused_and_does_not_fill_up() {
        let mut refusals = Refusals::default();
        let mut note = |to: IpAddr| {
            let target = Target::tcp(to, Some(443));
            refusals.note(target, Reach::Internet, &mut Everywhere(Place::Lan))
        };
        let line = "refused 192.168.7.9, which is in the local network of the host: \
                    the VM has reach internet";
        assert_eq!(note([192, 168, 7, 9].into()).as_deref(), Some(line));
        assert_eq!(note([192, 168, 7, 9].into()), None);
        for own in ROUTERS.into_iter().chain(RESOLVERS) {
            assert_eq!(note(own), None);
        }
        let lines: Vec<_> = (0..200)
            .filter_map(|n| note([10, 0, 0, n].into()))
            .collect();
        assert_eq!(lines.len(), Refusals::MOST - 1);
        assert!(
            lines
                .last()
                .unwrap()
                .ends_with("More refusals are not in this log")
        );
    }

    /// shows net.forward-use on any
    #[test]
    fn what_somebody_sends_to_a_port_arrives_whether_or_not_it_can_be_noted() {
        let address = |last| IpAddr::from([10, 0, 2, last]);
        let segment = segment(5000, 22, ACK_ONLY);
        let sent = with_length(&frame(address(2), address(15), 6, &segment)).repeat(3);
        let directory = tempfile::tempdir().unwrap();
        for parent in [directory.path().to_owned(), directory.path().join("none")] {
            let (vmm, client) = UnixStream::pair().unwrap();
            let shared = Shared {
                client: Mutex::new(Some(client)),
                callers: Callers::default(),
                rules: Rules {
                    reach: Reach::Internet,
                    tcp: vec![22],
                    udp: Vec::new(),
                },
            };
            let file = parent.join("mark");
            let mut mark = Mark::new(file.clone());
            let made = fs::metadata(&file).and_then(|made| made.modified()).ok();
            assert_eq!(made.is_some(), parent == directory.path());

            let (passt, mut other) = UnixStream::pair().unwrap();
            other.write_all(&sent).unwrap();
            drop(other);
            shared.to_guest(passt, &mut mark).unwrap();
            drop(shared);
            let mut arrived = Vec::new();
            (&vmm).read_to_end(&mut arrived).unwrap();
            assert!(arrived == sent);
            let marked = fs::metadata(&file).and_then(|marked| marked.modified());
            assert!(made.is_none_or(|made| marked.unwrap() != made));
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// However the stream is cut, and whatever does not pass in between.
        #[test]
        fn exactly_the_frames_that_pass_come_out(
            frames in vec((prop_oneof![0usize..100, 65_000usize..70_000], any::<u8>()), 0..12),
            pieces in vec(1usize..100_000, 0..40),
        ) {
            let frames: Vec<_> = frames.iter().map(|&(length, byte)| vec![byte; length]).collect();
            let stream = frames.iter().flat_map(|frame| with_length(frame)).collect::<Vec<_>>();
            let passes = |frame: &[u8]| frame.first().is_some_and(|byte| byte % 3 != 0);
            let expected = frames.iter().filter(|frame| frame.len() <= LONGEST && passes(frame));
            let expected = expected.flat_map(|frame| with_length(frame)).collect::<Vec<_>>();

            let mut pieces = Pieces(&stream, pieces.into_iter());
            let (mut reader, mut out) = (Frames::new(), Vec::<u8>::new());
            while let Some(passed) = reader.next(&mut pieces, passes).unwrap() {
                out.extend(passed);
            }
            prop_assert!(out == expected);
        }

        #[test]
        fn no_stream_makes_it_panic(stream in vec(any::<u8>(), 0..4000), piece in 1usize..500) {
            let mut pieces = Pieces(&stream, vec![piece; 4000].into_iter());
            let mut reader = Frames::new();
            while reader.next(&mut pieces, |_| true).unwrap().is_some() {}
        }
    }
}
