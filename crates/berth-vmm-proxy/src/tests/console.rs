use berth_host::ctl::{CtlStream, FrameReader, FrameWriter, split};
use berth_hostfx::Ring;
use berth_vmm_proto::{
    Ack, CmdId, ErrorKind, Fetch, FromBackend, PROTO, StreamId, StreamKind, ToBackend, VmmCommand,
    encode,
};

use super::*;

async fn open(client: &CtlClient, replay: u32) -> CtlStream {
    let kind = StreamKind::Serial { port: 0, replay };
    client.open_stream(kind).await.unwrap()
}

/// Reads until the output ends with `text`.
async fn read_until(stream: &mut (impl AsyncReadExt + Unpin), text: &str) -> String {
    let mut seen = Vec::new();
    while !seen.ends_with(text.as_bytes()) {
        let read = within(stream.read_buf(&mut seen)).await.unwrap();
        assert!(
            read > 0,
            "it ended after {:?}",
            String::from_utf8_lossy(&seen)
        );
    }
    String::from_utf8(seen).unwrap()
}

#[tokio::test]
async fn output_is_kept_from_the_start_and_everyone_gets_it() {
    local(async {
        let (mut rig, _proxy) = Rig::started().await;
        let mut serial = rig.vmm().serial().await;
        serial.write_all(b"booting\nlogin: ").await.unwrap();
        let (client, _events) = rig.connect().await;
        let (mut first, mut second) = loop {
            let mut first = open(&client, 1000).await;
            let second = open(&client, 7).await;
            // Until the proxy has read it.
            let read = timeout(Duration::from_millis(50), read_until(&mut first, "login: ")).await;
            if let Ok(seen) = read {
                assert_eq!(seen, "booting\nlogin: ");
                break (first, second);
            }
        };
        assert_eq!(read_until(&mut second, "login: ").await, "login: ");

        first.write_all(b"root\n").await.unwrap();
        assert_eq!(read_until(&mut serial, "root\n").await, "root\n");
        second.write_all(b"ls\n").await.unwrap();
        assert_eq!(read_until(&mut serial, "ls\n").await, "ls\n");
        serial.write_all(b"a b c\n").await.unwrap();
        for stream in [&mut first, &mut second] {
            assert_eq!(read_until(stream, "c\n").await, "a b c\n");
        }

        // One that leaves does not take the others with it.
        drop(first);
        serial.write_all(b"more\n").await.unwrap();
        assert_eq!(read_until(&mut second, "more\n").await, "more\n");
    })
    .await;
}

#[tokio::test]
async fn output_survives_a_crash_of_the_proxy() {
    local(async {
        let (mut rig, proxy) = Rig::started().await;
        let mut serial = rig.vmm().serial().await;
        let (client, _events) = rig.connect().await;
        let mut stream = open(&client, 0).await;
        serial.write_all(b"before\n").await.unwrap();
        read_until(&mut stream, "before\n").await;
        drop((proxy, serial));
        assert_eq!(within(stream.read(&mut [0; 9])).await.unwrap(), 0);

        let _proxy = rig.start_proxy().await;
        let mut serial = rig.vmm().serial().await;
        serial.write_all(b"after\n").await.unwrap();
        let mut stream = open(&client, 1000).await;
        assert_eq!(read_until(&mut stream, "after\n").await, "before\nafter\n");
    })
    .await;
}

/// What the end of one direction means for the other.
#[tokio::test]
async fn a_client_that_has_typed_everything_still_gets_the_answer() {
    local(async {
        let (mut rig, _proxy) = Rig::started().await;
        let mut serial = rig.vmm().serial().await;
        let (client, _events) = rig.connect().await;
        let mut stream = open(&client, 0).await;
        stream.write_all(b"date\n").await.unwrap();
        stream.shutdown().await.unwrap();
        read_until(&mut serial, "date\n").await;
        sleep(Duration::from_millis(50)).await;
        serial.write_all(b"Thu\n").await.unwrap();
        assert_eq!(read_until(&mut stream, "Thu\n").await, "Thu\n");
    })
    .await;
}

#[tokio::test]
async fn a_slow_reader_is_dropped_and_holds_nobody_up() {
    local(async {
        let (mut rig, _proxy) = Rig::started().await;
        let mut serial = rig.vmm().serial().await;
        let (client, mut events) = rig.connect().await;
        let mut slow = open(&client, 0).await;
        let mut fast = open(&client, 0).await;
        let total = 8 << 20;
        let flood = async {
            for _ in 0..total >> 12 {
                within(serial.write_all(&[b'x'; 4096])).await.unwrap();
            }
        };
        let read = async {
            let mut buffer = vec![0; 1 << 16];
            let mut seen = 0;
            while seen < total {
                let count = within(fast.read(&mut buffer)).await.unwrap();
                assert!(count > 0, "the fast one was dropped after {seen}");
                seen += count;
            }
        };
        tokio::join!(flood, read);
        assert_eq!(stream_closed(&mut events).await, CloseReason::TooSlow);
        let mut rest = Vec::new();
        within(slow.read_to_end(&mut rest)).await.unwrap();
        assert!(rest.len() < Ring::REPLAY as usize);

        // The whole replay is still to be had.
        let mut stream = open(&client, u32::MAX).await;
        let mut replay = vec![0; Ring::REPLAY as usize];
        within(stream.read_exact(&mut replay)).await.unwrap();
        assert!(replay.iter().all(|byte| *byte == b'x'));
    })
    .await;
}

#[tokio::test]
async fn output_that_comes_byte_by_byte_is_gathered() {
    const BYTES: usize = 5000;
    local(async {
        let (mut rig, _proxy) = Rig::started().await;
        let mut serial = rig.vmm().serial().await;
        let (client, _events) = rig.connect().await;
        let mut stream = open(&client, 0).await;
        let start = Instant::now();
        let flood = async {
            for _ in 0..BYTES {
                serial.write_all(b"x").await.unwrap();
            }
        };
        let read = async {
            let (mut seen, mut pieces) = (0, 0);
            while seen < BYTES {
                let count = within(stream.read(&mut [0; BYTES])).await.unwrap();
                assert!(count > 0, "it ended after {seen}");
                seen += count;
                pieces += 1;
            }
            pieces
        };
        let ((), pieces) = tokio::join!(flood, read);
        let time = start.elapsed();
        assert!(pieces <= 1 + time.as_millis(), "{pieces} in {time:?}");
    })
    .await;
}

#[tokio::test]
async fn there_is_one_port() {
    local(async {
        let (rig, _proxy) = Rig::started().await;
        let (client, _events) = rig.connect().await;
        let kind = StreamKind::Serial { port: 1, replay: 0 };
        let error = client.open_stream(kind).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Refused);
    })
    .await;
}

/// A guest whose console is full of input must not keep anything else waiting.
#[tokio::test]
async fn a_guest_that_does_not_read_stalls_only_its_input() {
    local(async {
        let (mut rig, _proxy) = Rig::started().await;
        let mut serial = rig.vmm().serial().await;
        let (client, _events) = rig.connect().await;
        let mut stream = open(&client, 0).await;
        fill(&mut stream, &[b'x'; 4096]).await;
        let mut other = open(&client, 0).await;
        serial.write_all(b"alive\n").await.unwrap();
        assert_eq!(read_until(&mut other, "alive\n").await, "alive\n");
    })
    .await;
}

/// Its input is stuck, so reading more of that would never tell that it has left.
#[tokio::test]
async fn a_client_that_leaves_while_the_guest_does_not_read_is_noticed() {
    local(async {
        let (mut rig, _proxy) = Rig::started().await;
        let _serial = rig.vmm().serial().await;
        let (client, mut events) = rig.connect().await;
        let mut stays = open(&client, 0).await;
        fill(&mut stays, &[b'x'; 4096]).await;
        let mut leaves = open(&client, 0).await;
        fill(&mut leaves, &[b'x'; 4096]).await;
        drop(leaves);
        assert_eq!(stream_closed(&mut events).await, CloseReason::Requested);
        let more = timeout(Duration::from_secs(1), stream_closed(&mut events)).await;
        assert!(more.is_err(), "the other one was closed as well");
    })
    .await;
}

#[tokio::test]
async fn what_was_typed_just_before_leaving_arrives() {
    local(async {
        let (mut rig, _proxy) = Rig::started().await;
        let mut serial = rig.vmm().serial().await;
        let (client, _events) = rig.connect().await;
        let mut stream = open(&client, 0).await;
        let typed = fill(&mut stream, &[b'x'; 4096]).await;
        drop(stream);
        // The proxy has noticed by then.
        sleep(Duration::from_millis(1500)).await;
        within(serial.read_exact(&mut vec![0; typed]))
            .await
            .unwrap();
    })
    .await;
}

struct Raw {
    reader: FrameReader,
    writer: FrameWriter,
}

impl Raw {
    async fn connect(rig: &Rig) -> Self {
        let (reader, writer) = split(rig.host.connect_ctl(rig.vm).await.unwrap());
        let mut raw = Self { reader, writer };
        let hello = ToBackend::Hello {
            proto: PROTO,
            client: ClientRole::Controller,
        };
        raw.writer.write(&hello).await.unwrap();
        raw
    }

    /// Opens a stream and leaves it where it is.
    async fn offered(&mut self, rig: &Rig, stream: StreamId) {
        let kind = StreamKind::Serial { port: 0, replay: 0 };
        let cmd = ToBackend::Cmd {
            id: CmdId(stream.0.into()),
            vm: rig.vm,
            timeout: None,
            cmd: VmmCommand::OpenStream { stream, kind },
        };
        self.writer.write(&cmd).await.unwrap();
        loop {
            let frame = within(self.reader.read()).await.unwrap();
            if let Some(FromBackend::Ack { result, .. }) = frame.message().unwrap() {
                return assert_eq!(result, Ok(Ack::Stream(stream)));
            }
        }
    }
}

/// Asks for a stream and types at once.
async fn fetch(rig: &Rig, incarnation: Incarnation, what: Fetch, typed: &[u8]) -> UnixStream {
    let mut stream = rig.host.connect_ctl(rig.vm).await.unwrap();
    let first = encode(&ToBackend::Fetch { incarnation, what }).unwrap();
    stream.write_all(&[&first, typed].concat()).await.unwrap();
    stream
}

#[tokio::test]
async fn a_stream_is_fetched_once_and_only_in_its_run() {
    local(async {
        let (mut rig, _proxy) = Rig::started().await;
        let mut serial = rig.vmm().serial().await;
        let mut client = Raw::connect(&rig).await;
        client.offered(&rig, StreamId(1)).await;
        client.offered(&rig, StreamId(2)).await;

        let own = rig.incarnation();
        let other = Incarnation::new(UnixMillis(1), [99; 10]);
        for (run, what) in [
            (other, Fetch::Stream(StreamId(1))),
            (own, Fetch::Stream(StreamId(3))),
            (own, Fetch::Guest { conn: 1 }),
        ] {
            let mut nothing = fetch(&rig, run, what, b"no").await;
            // Closed, whatever comes before that.
            let read = within(nothing.read(&mut [0; 8])).await;
            assert!(!matches!(read, Ok(1..)), "{what:?}");
        }

        let first = Fetch::Stream(StreamId(1));
        let mut stream = fetch(&rig, own, first, b"root\n").await;
        assert_eq!(read_until(&mut serial, "root\n").await, "root\n");
        serial.write_all(b"# ").await.unwrap();
        assert_eq!(read_until(&mut stream, "# ").await, "# ");
        let mut again = fetch(&rig, own, first, b"no").await;
        let read = within(again.read(&mut [0; 8])).await;
        assert!(!matches!(read, Ok(1..)));

        let _second = fetch(&rig, own, Fetch::Stream(StreamId(2)), b"ls\n").await;
        assert_eq!(read_until(&mut serial, "ls\n").await, "ls\n");
    })
    .await;
}
