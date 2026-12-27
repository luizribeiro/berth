use std::{fs::File, os::unix::fs::FileExt};

use roost_archive::pretend::Pretend;
use roost_host::FakeEffects;
use roost_hostfx::Paths;
use roost_privd_proto::{HostMode, PoolId, StorageRequest, VolumeOp};
use roost_types::{OperationId, UnixMillis};
use tempfile::TempDir;

use super::*;

struct Site {
    _home: TempDir,
    host: FakeEffects,
    volumes: Volumes,
}

impl Site {
    async fn new(seed: u8) -> Self {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().to_str().unwrap().to_owned();
        let env = ["HOME", "XDG_RUNTIME_DIR"].map(|name| (name.to_owned(), path.clone()));
        let paths = Paths::new(HostMode::User, None, &BTreeMap::from(env)).unwrap();
        let host = FakeEffects::new(paths).unwrap();
        host.play_archive(Pretend);
        let now = UnixMillis(1);
        let vm = VmId::new(now, [1; 10]);
        host.call(CoreRequest::AllocateUid { vm }.into())
            .await
            .unwrap();
        let disk = VolumeId::new(now, [seed; 10]);
        let nvram = VolumeId::new(now, [seed + 1; 10]);
        let pool = PoolId(Name::default_storage());
        let put = StorageRequest::PutPool {
            pool: pool.clone(),
            path: None,
        };
        host.call(put.into()).await.unwrap();
        let size = GiB(1);
        let blank = VolumeOp::CreateBlank {
            id: disk,
            vm: Some(vm),
            pool: pool.clone(),
            size,
        };
        host.call(blank.into()).await.unwrap();
        let vars = VolumeOp::CreateNvram {
            id: nvram,
            vm,
            pool,
        };
        host.call(vars.into()).await.unwrap();
        let disks = BTreeMap::from([(Name::root_disk(), (disk, size))]);
        Self {
            _home: home,
            host,
            volumes: Volumes {
                vm,
                disks,
                nvram,
                fresh_efi_for: None,
            },
        }
    }

    fn file(&self, volume: VolumeId) -> File {
        let pool = PoolId(Name::default_storage());
        let path = self.host.paths().volume(&pool, &volume);
        File::options().read(true).write(true).open(path).unwrap()
    }

    fn disk(&self) -> File {
        self.file(self.volumes.disks[&Name::root_disk()].0)
    }

    fn firmware(&self) -> File {
        self.file(self.volumes.nvram)
    }

    async fn send(&self) -> (Vec<u8>, Blake3) {
        let mut bytes = Vec::new();
        let digest = send(&self.host, &self.volumes, &mut bytes).await.unwrap();
        (bytes, digest)
    }

    async fn receive(&self, mut bytes: &[u8]) -> Result<Blake3, Problem> {
        receive(&self.host, &self.volumes, &mut bytes).await
    }
}

fn mark(file: &File, at: u64) -> u8 {
    let mut byte = [0];
    file.read_exact_at(&mut byte, at).unwrap();
    byte[0]
}

#[tokio::test]
async fn a_retry_replaces_a_partial_copy_including_holes_and_firmware() {
    let source = Site::new(2).await;
    let target = Site::new(4).await;
    let vm = source.volumes.vm;
    let operation = OperationId::new(UnixMillis(2), [1; 10]);
    source
        .host
        .call(CoreRequest::BlockMove { vm, operation }.into())
        .await
        .unwrap();
    let last = (1 << 30) - 1;
    source.disk().write_all_at(&[42], last).unwrap();
    source.firmware().write_all_at(&[87], 0).unwrap();
    let (bytes, digest) = source.send().await;
    assert!(bytes.len() < 2 << 20);
    assert!(target.receive(&bytes[..bytes.len() - 1]).await.is_err());
    let mut damaged = bytes.clone();
    damaged[32 + 8 + 8 + wire::BLOCK as usize - 1] ^= 1;
    assert!(target.receive(&damaged).await.is_err());

    target.disk().write_all_at(&[83], 0).unwrap();
    let (mut writer, mut reader) = tokio::io::duplex(4096);
    let sending = send(&source.host, &source.volumes, &mut writer);
    let receiving = receive(&target.host, &target.volumes, &mut reader);
    let (sent, received) = tokio::try_join!(sending, receiving).unwrap();
    assert_eq!(sent, digest);
    assert_eq!(received, digest);
    assert_eq!(mark(&target.disk(), 0), 0);
    assert_eq!(mark(&target.disk(), last), 42);
    assert_eq!(mark(&target.firmware(), 0), 87);
    assert_eq!(mark(&source.disk(), last), 42);
    writer.write_all(b"next").await.unwrap();
    let mut after = [0; 4];
    reader.read_exact(&mut after).await.unwrap();
    assert_eq!(&after, b"next");
}

#[tokio::test]
async fn another_layout_or_firmware_cannot_receive_the_vm() {
    let source = Site::new(2).await;
    let mut target = Site::new(4).await;
    let (bytes, _) = source.send().await;
    let original = target.volumes.clone();
    target.volumes.disks.clear();
    assert!(target.receive(&bytes).await.is_err());
    target.volumes = original.clone();
    target.volumes.nvram = target.volumes.disks[&Name::root_disk()].0;
    assert!(target.receive(&bytes).await.is_err());
    target.volumes = original;
    target.firmware().set_len(1).unwrap();
    assert!(target.receive(&bytes).await.is_err());
    assert_eq!(target.firmware().metadata().unwrap().len(), 1);

    source.disk().set_len(512).unwrap();
    let mut out = Vec::new();
    let error = send(&source.host, &source.volumes, &mut out)
        .await
        .unwrap_err();
    assert_eq!(error.code, ProblemCode::Conflict);
    assert!(error.detail.contains("512 bytes"), "{error:?}");
}

#[tokio::test]
async fn an_interrupted_portable_copy_never_imports_the_sources_efi_variables() {
    let mut source = Site::new(2).await;
    let mut target = Site::new(4).await;
    source.volumes.fresh_efi_for = Some("vz".parse().unwrap());
    source.firmware().write_all_at(&[87], 0).unwrap();
    target.firmware().write_all_at(&[93], 0).unwrap();
    source.disk().write_all_at(&[42], 0).unwrap();
    let (bytes, digest) = source.send().await;
    assert!(target.receive(&bytes).await.is_err());
    target.volumes.fresh_efi_for = Some("qemu".parse().unwrap());
    assert!(target.receive(&bytes).await.is_err());
    target.volumes.fresh_efi_for = source.volumes.fresh_efi_for.clone();
    assert!(target.receive(&bytes[..bytes.len() - 1]).await.is_err());
    target.disk().write_all_at(&[58], 1 << 26).unwrap();
    assert_eq!(target.receive(&bytes).await.unwrap(), digest);
    assert_eq!(mark(&target.disk(), 0), 42);
    assert_eq!(mark(&target.disk(), 1 << 26), 0);
    assert_eq!(mark(&target.firmware(), 0), 93);
    assert_eq!(mark(&source.firmware(), 0), 87);
}
