#![allow(clippy::unwrap_used)]

use berth_privd_proto::{
    AdmitImage, ArchiveJob, ArchiveKind, CoreRequest, FrameBuffer, FrameError, HostMode,
    HostRefusal, HostReply, HostRequest, HostResult, MAX_FRAME, MAX_SEED, PROTO, PoolId,
    RefusalKind, StorageRequest, UnitVerb, VolumeOp, encode,
};
use berth_types::{GiB, ImageFormat, MiB, Millis, OperationId, Sha256, UnixMillis, VmId, VolumeId};
use proptest::prelude::*;

fn requests() -> Vec<HostRequest> {
    let vm = VmId::new(UnixMillis(1), [1; 10]);
    let id = VolumeId::new(UnixMillis(2), [2; 10]);
    let pool = PoolId("default".parse().unwrap());
    let operation = OperationId::new(UnixMillis(6), [6; 10]);
    let verb = UnitVerb::Stop {
        graceful: Millis(5),
    };
    vec![
        CoreRequest::Hello { proto: PROTO }.into(),
        CoreRequest::AllocateUid { vm }.into(),
        CoreRequest::Unit { vm, verb }.into(),
        CoreRequest::Relay { run: true }.into(),
        CoreRequest::SetAutostart {
            vm,
            autostart: None,
        }
        .into(),
        CoreRequest::SetShutdownLimit { limit: Millis(6) }.into(),
        CoreRequest::SetMemoryLimit {
            limit: Some(MiB(7)),
        }
        .into(),
        CoreRequest::Archive {
            vm,
            job: ArchiveJob {
                kind: ArchiveKind::Read,
                volumes: vec![VolumeId::new(UnixMillis(3), [4; 10])],
            },
        }
        .into(),
        CoreRequest::BlockMove { vm, operation }.into(),
        CoreRequest::RetireMove { vm, operation }.into(),
        CoreRequest::ReleaseMove { vm, operation }.into(),
        StorageRequest::PutPool {
            pool: pool.clone(),
            path: Some("/srv/vms".into()),
        }
        .into(),
        StorageRequest::AdmitImage(AdmitImage {
            pool: pool.clone(),
            staged: "upload".parse().unwrap(),
            sha256: Sha256::of(b"image"),
            format: ImageFormat::Qcow2,
            virtual_size: 1 << 30,
        })
        .into(),
        VolumeOp::CreateBlank {
            id,
            vm: None,
            pool: pool.clone(),
            size: GiB(1),
        }
        .into(),
        VolumeOp::WriteSeed {
            id,
            vm,
            pool,
            iso: vec![7; MAX_SEED],
        }
        .into(),
    ]
}

#[test]
fn frames_survive_any_split_of_the_stream() {
    let requests = requests();
    let stream: Vec<u8> = requests.iter().flat_map(|r| encode(r).unwrap()).collect();
    for chunk in [1000, 4096, stream.len()] {
        let mut buffer = FrameBuffer::default();
        let mut read = Vec::new();
        for bytes in stream.chunks(chunk) {
            buffer.push(bytes);
            while let Some(request) = buffer.take::<HostRequest>().unwrap() {
                read.push(request);
            }
        }
        assert_eq!(read, requests);
        assert!(buffer.is_empty());
    }
}

#[test]
fn replies_and_refusals_round_trip() {
    let results: [HostResult; 3] = [
        Ok(HostReply::Hello {
            proto: PROTO,
            mode: HostMode::System,
            version: "0.1.0".into(),
        }),
        Ok(HostReply::Uid(900_001)),
        Err(HostRefusal::new(RefusalKind::WrongInstance, "not here")),
    ];
    for result in results {
        let mut buffer = FrameBuffer::default();
        buffer.push(&encode(&result).unwrap());
        assert_eq!(buffer.take::<HostResult>().unwrap(), Some(result));
    }
}

#[test]
fn oversized_frames_are_refused_before_they_are_read() {
    let mut buffer = FrameBuffer::default();
    buffer.push(&u32::try_from(MAX_FRAME + 1).unwrap().to_be_bytes());
    assert_eq!(buffer.take::<HostRequest>(), Err(FrameError::TooLarge));
    assert_eq!(encode(&vec![1u8; MAX_FRAME]), Err(FrameError::TooLarge));
}

#[test]
fn trailing_bytes_in_a_frame_are_refused() {
    let mut frame = encode(&requests()[0]).unwrap();
    frame[3] += 1;
    frame.push(0);
    let mut buffer = FrameBuffer::default();
    buffer.push(&frame);
    assert_eq!(buffer.take::<HostRequest>(), Err(FrameError::Malformed));
}

proptest! {
    #[test]
    fn arbitrary_bytes_never_panic(bytes in prop::collection::vec(any::<u8>(), 0..512)) {
        let mut raw = FrameBuffer::default();
        raw.push(&bytes);
        let _ = raw.take::<HostRequest>();
        let mut framed = FrameBuffer::default();
        framed.push(&u32::try_from(bytes.len()).unwrap().to_be_bytes());
        framed.push(&bytes);
        let _ = framed.take::<HostRequest>();
        let _ = framed.take::<HostResult>();
    }
}
