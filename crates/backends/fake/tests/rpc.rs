#![allow(clippy::unwrap_used)]

//! Correlation, time limits and reconnects of the shared request translator.

mod common;

use proptest::{collection::vec, prelude::*};
use roost_backend_fake::{
    FakeCodec, FakeEvent, FakeIn, FakeOut, FakeReply, FakeRequest, FakeRun, FakeTranslate, Mood,
};
use roost_translate::{ChannelId, Codec, CodecError, In, NativeIn, Out, TimerId, Translate};
use roost_types::{Millis, SemVer};
use roost_vmm_proto::{
    Ack, BackendError, CloseReason, CmdId, ErrorKind, Hint, Phase, RunClass, StopMode, VmmCommand,
    VmmEvent,
};

struct Rig {
    translator: FakeTranslate,
    now: Millis,
}

impl Rig {
    fn new() -> Self {
        let plan = common::plan(Mood::Nominal);
        Self {
            translator: FakeTranslate::attach(&plan, &common::runtime()),
            now: Millis(0),
        }
    }

    fn put(&mut self, input: In<'_, FakeIn>) -> Vec<Out<FakeOut>> {
        let mut out = Vec::new();
        self.translator.handle(self.now, input, &mut out);
        out
    }

    fn native(&mut self, channel: ChannelId, input: NativeIn<'_, FakeIn>) -> Vec<Out<FakeOut>> {
        self.put(In::Native(channel, input))
    }

    fn reply(&mut self, serial: u64, reply: FakeReply) -> Vec<Out<FakeOut>> {
        let message = FakeIn::Reply {
            serial,
            result: Ok(reply),
        };
        self.native(ChannelId::Control, NativeIn::Msg(&message))
    }

    fn event(&mut self, channel: ChannelId, event: FakeEvent) -> Vec<Out<FakeOut>> {
        self.native(channel, NativeIn::Msg(&FakeIn::Event(event)))
    }

    /// Connects and answers the handshake with serial 1 and the first query with serial 2.
    fn running() -> Self {
        let mut rig = Self::new();
        let sent = requests(&rig.native(ChannelId::Control, NativeIn::Connected));
        assert_eq!(
            sent,
            [(1, FakeRequest::Negotiate), (2, FakeRequest::Status)]
        );
        rig.reply(1, FakeReply::Done);
        rig.reply(2, status(FakeRun::Running));
        rig
    }
}

fn status(run: FakeRun) -> FakeReply {
    FakeReply::Status {
        run,
        version: SemVer::new(1, 0, 0),
    }
}

fn requests(out: &[Out<FakeOut>]) -> Vec<(u64, FakeRequest)> {
    let requests = out.iter().filter_map(|out| match out {
        Out::Native { msg, .. } => Some((msg.serial, msg.request)),
        _ => None,
    });
    requests.collect()
}

fn events(out: &[Out<FakeOut>]) -> Vec<&VmmEvent> {
    let events = out.iter().filter_map(|out| match out {
        Out::Event(event) => Some(event),
        _ => None,
    });
    events.collect()
}

fn redials(out: &[Out<FakeOut>]) -> Vec<(ChannelId, Millis)> {
    let redials = out.iter().filter_map(|out| match out {
        Out::Reconnect { channel, after } => Some((*channel, *after)),
        _ => None,
    });
    redials.collect()
}

fn loses_control(out: &[Out<FakeOut>]) -> bool {
    let lost = matches!(events(out)[..], [VmmEvent::ControlLost { .. }]);
    assert_eq!(lost, redials(out) == [(ChannelId::Control, Millis(100))]);
    lost
}

#[test]
fn a_reply_with_the_wrong_number_ends_the_connection() {
    for serial in [0, 1, 4, u64::MAX] {
        let mut rig = Rig::running();
        let sent = rig.put(In::Cmd(CmdId(1), &VmmCommand::Pause));
        assert_eq!(requests(&sent), [(3, FakeRequest::Stop)]);
        let out = rig.reply(serial, FakeReply::Done);
        assert!(loses_control(&out), "{serial}");
        let failed = out.iter().any(|out| {
            matches!(out, Out::Ack(CmdId(1), Err(error)) if error.kind == ErrorKind::Indeterminate)
        });
        assert!(failed);
    }
    let mut rig = Rig::running();
    assert!(loses_control(&rig.reply(3, FakeReply::Done)));
}

#[test]
fn a_vmm_that_does_not_answer_is_dialed_again() {
    let mut rig = Rig::running();
    rig.put(In::Cmd(CmdId(1), &VmmCommand::QueryStats));
    while !loses_control(&rig.put(In::Timer(TimerId(0)))) {
        rig.now.0 += 1;
        assert!(rig.now <= Millis(10_000));
    }
    assert_eq!(rig.now, Millis(10_000));
}

#[test]
fn dialing_slows_down_until_the_vmm_answers() {
    let mut rig = Rig::new();
    let closed = || NativeIn::Closed(CloseReason::Refused);
    let mut waits = Vec::new();
    for _ in 0..8 {
        let out = rig.native(ChannelId::Control, closed());
        assert_eq!(events(&out), [] as [&VmmEvent; 0]);
        waits.extend(redials(&out).into_iter().map(|(_, after)| after.0));
    }
    assert_eq!(waits, [100, 200, 400, 800, 1600, 3200, 5000, 5000]);
    rig.native(ChannelId::Control, NativeIn::Connected);
    rig.reply(1, FakeReply::Done);
    rig.reply(2, status(FakeRun::Prelaunch));
    assert!(loses_control(&rig.native(ChannelId::Control, closed())));
}

#[test]
fn hints_wait_for_the_first_observation() {
    let mut rig = Rig::new();
    rig.native(ChannelId::Control, NativeIn::Connected);
    let early = rig.event(ChannelId::Control, FakeEvent::Panicked);
    assert_eq!(events(&early), [] as [&VmmEvent; 0]);
    rig.reply(1, FakeReply::Done);
    let out = rig.reply(2, status(FakeRun::Running));
    assert!(matches!(
        events(&out)[..],
        [
            VmmEvent::Observed(_),
            VmmEvent::Hint(Hint::GuestPanicked { .. })
        ]
    ));
}

#[test]
fn events_count_once_although_both_connections_carry_them() {
    let mut rig = Rig::running();
    let both = |rig: &mut Rig| {
        let control = rig.event(ChannelId::Control, FakeEvent::Reset);
        let events_too = rig.event(ChannelId::Events, FakeEvent::Reset);
        events(&control).len() + events(&events_too).len()
    };
    assert_eq!(both(&mut rig), 1);
    rig.native(ChannelId::Events, NativeIn::Connected);
    assert_eq!(both(&mut rig), 1);
    rig.native(ChannelId::Events, NativeIn::Closed(CloseReason::PeerClosed));
    assert_eq!(both(&mut rig), 1);
}

#[test]
fn a_change_during_a_query_is_looked_up_again() {
    let mut rig = Rig::running();
    let first = rig.event(ChannelId::Control, FakeEvent::StateChanged);
    assert_eq!(requests(&first), [(3, FakeRequest::Status)]);
    assert_eq!(
        requests(&rig.event(ChannelId::Control, FakeEvent::StateChanged)),
        []
    );
    let out = rig.reply(3, status(FakeRun::Running));
    assert_eq!(requests(&out), [(4, FakeRequest::Status)]);
    assert_eq!(events(&out), [] as [&VmmEvent; 0]);
    let out = rig.reply(4, status(FakeRun::Paused));
    let [VmmEvent::State(run)] = events(&out)[..] else {
        panic!("{out:?}");
    };
    assert_eq!(run.class(), RunClass::Paused);
}

#[test]
fn the_state_is_polled_while_events_cannot_arrive() {
    let mut rig = Rig::running();
    let mut polls = 0;
    for _ in 0..10 {
        rig.now.0 += 500;
        for (serial, request) in requests(&rig.put(In::Timer(TimerId(0)))) {
            assert_eq!(request, FakeRequest::Status);
            rig.reply(serial, status(FakeRun::Running));
            polls += 1;
        }
    }
    assert_eq!(polls, 10);
}

#[test]
fn quitting_is_done_when_the_connection_closes() {
    let mut rig = Rig::running();
    rig.put(In::Cmd(CmdId(1), &VmmCommand::Stop(StopMode::Quit)));
    let accepted = rig.reply(3, FakeReply::Done);
    assert!(!accepted.iter().any(|out| matches!(out, Out::Ack(..))));
    let closed = NativeIn::Closed(CloseReason::PeerClosed);
    let out = rig.native(ChannelId::Control, closed);
    assert!(out.contains(&Out::Ack(CmdId(1), Ok(Ack::Done))));
}

#[test]
fn a_quit_that_times_out_is_not_acknowledged_again_when_control_closes() {
    let mut rig = Rig::running();
    rig.put(In::Cmd(CmdId(1), &VmmCommand::Stop(StopMode::Quit)));
    rig.reply(3, FakeReply::Done);
    rig.now = Millis(5_000);
    let timed_out = rig.put(In::Timer(TimerId(0)));
    let error = BackendError::timeout(Phase::Stop);
    assert!(timed_out.contains(&Out::Ack(CmdId(1), Err(error))));
    let closed = rig.native(
        ChannelId::Control,
        NativeIn::Closed(CloseReason::PeerClosed),
    );
    assert!(!closed.iter().any(|out| matches!(out, Out::Ack(..))));
}

#[test]
fn messages_survive_the_codec_and_huge_ones_are_refused() {
    let messages = [FakeIn::Greeting, FakeIn::Event(FakeEvent::Reset)];
    let mut bytes = Vec::new();
    for message in &messages {
        bytes.extend(serde_json::to_vec(message).unwrap());
        bytes.push(b'\n');
    }
    for chunk in 1..bytes.len() {
        let (mut codec, mut out) = (FakeCodec::default(), Vec::new());
        for part in bytes.chunks(chunk) {
            codec.decode(part, &mut out).unwrap();
        }
        assert_eq!(out, messages);
    }
    let endless = [b' '; 1000];
    let mut codec = FakeCodec::default();
    let refused = (0..100).find_map(|_| codec.decode(&endless, &mut Vec::new()).err());
    assert_eq!(refused, Some(CodecError::TooLarge));
}

proptest! {
    #[test]
    fn garbage_never_panics(bytes in vec(any::<u8>(), 0..200)) {
        let _ = FakeCodec::default().decode(&bytes, &mut Vec::new());
    }
}
