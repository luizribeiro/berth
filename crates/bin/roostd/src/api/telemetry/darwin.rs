use std::{
    collections::BTreeMap,
    fs::File,
    io::{ErrorKind, Read},
    mem::offset_of,
    os::{
        fd::AsRawFd,
        unix::fs::{FileTypeExt, MetadataExt},
    },
    path::Path,
    str::FromStr,
};

use nix::{
    libc,
    sys::socket::{self, AddressFamily, SockFlag, SockType, UnixAddr, sockopt},
};
use roost_api::{HostUsage, VmUsage};
use roost_hostfx::{
    Backend, HostError, Paths, Runner, StartRecord, Vz,
    darwin::{owned_directory, owned_file},
};
use roost_privd_proto::{BundleProgram, ExitRecord, HostMode, MAX_LAUNCH, RenderedLaunch};
use roost_types::{Generation, RuntimeId, VmId};
use rustix::{
    io::{FdFlags, fcntl_setfd, ioctl_fionbio},
    process::geteuid,
};

pub(super) fn sample(paths: &Paths, ids: &[VmId]) -> (HostUsage, BTreeMap<VmId, VmUsage>) {
    let host = host_usage();
    let vms = ids
        .iter()
        .map(|id| (*id, hvf_usage(paths, id).unwrap_or_default()))
        .collect();
    (host, vms)
}

fn host_usage() -> HostUsage {
    let (cpu_busy, cpu_total) = native::ticks().map(cpu).unzip();
    let memory_total_bytes = native::sysctl(&mut [libc::CTL_HW, libc::HW_MEMSIZE])
        .and_then(|bytes| bytes.try_into().ok())
        .map(u64::from_ne_bytes);
    let memory_used_bytes =
        memory_total_bytes.and_then(|total| total.checked_sub(native::free_bytes()?));
    // NET_RT_IFLIST2 can lose the high bits of byte counters even in if_data64.
    let (rx_bytes, tx_bytes) = native::sysctl(&mut [
        libc::CTL_NET,
        libc::PF_LINK,
        libc::NETLINK_GENERIC,
        libc::IFMIB_IFALLDATA,
        0,
        libc::IFDATA_GENERAL,
    ])
    .and_then(|bytes| network(&bytes))
    .unzip();
    HostUsage {
        cpu_busy,
        cpu_total,
        memory_used_bytes,
        memory_total_bytes,
        rx_bytes,
        tx_bytes,
        ..HostUsage::default()
    }
}

fn cpu([user, system, idle, nice]: [u32; 4]) -> (u64, u64) {
    let busy = u64::from(user) + u64::from(system) + u64::from(nice);
    (busy, busy + u64::from(idle))
}

fn network(bytes: &[u8]) -> Option<(u64, u64)> {
    use libc::ifmibdata as Row;
    let (rows, rest) = bytes.as_chunks::<{ size_of::<Row>() }>();
    if !rest.is_empty() {
        return None;
    }
    let mut links = BTreeMap::new();
    for row in rows {
        let flags = offset_of!(Row, ifmd_flags);
        if u32::from_ne_bytes(row[flags..flags + 4].try_into().ok()?) & libc::IFF_LOOPBACK as u32
            != 0
        {
            continue;
        }
        let name = std::ffi::CStr::from_bytes_until_nul(&row[..libc::IFNAMSIZ]).ok()?;
        // Darwin packs 64-bit counters on four-byte boundaries.
        let counter =
            |offset: usize| Some(u64::from_ne_bytes(row[offset..offset + 8].try_into().ok()?));
        let rx = counter(offset_of!(Row, ifmd_data.ifi_ibytes))?;
        let tx = counter(offset_of!(Row, ifmd_data.ifi_obytes))?;
        if name.is_empty() || links.insert(name, (rx, tx)).is_some() {
            return None;
        }
    }
    let mut counters = links.into_values();
    let first = counters.next()?;
    counters.try_fold(first, |(rx, tx), (r, t)| {
        Some((rx.checked_add(r)?, tx.checked_add(t)?))
    })
}

fn identifier<T: FromStr>(path: &Path) -> Option<T> {
    let bytes = contents(owned_file(path, false).ok()?, 64)?;
    std::str::from_utf8(&bytes).ok()?.trim_end().parse().ok()
}

fn contents(file: File, limit: usize) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() <= limit).then_some(bytes)
}

fn live_run(paths: &Paths, vm: &VmId) -> Option<StartRecord> {
    let record = paths.vm_record(vm);
    let incarnation = identifier(&record.join("incarnation"))?;
    let generation = Generation(identifier(&record.join("generation"))?);
    match owned_file(&record.join("exit.bin"), false) {
        Err(HostError::Io { source, .. }) if source.kind() == ErrorKind::NotFound => {}
        Ok(file) => {
            if ExitRecord::from_bytes(&contents(file, 4096)?)
                .ok()?
                .incarnation
                == incarnation
            {
                return None;
            }
        }
        Err(_) => return None,
    }
    Some(StartRecord {
        incarnation,
        generation,
    })
}

fn peer(path: &Path) -> Option<i32> {
    let info = path.symlink_metadata().ok()?;
    let uid = geteuid().as_raw();
    if !info.file_type().is_socket()
        || info.uid() != uid
        || info.mode() & 0o077 != 0
        || info.nlink() != 1
    {
        return None;
    }
    let fd = socket::socket(
        AddressFamily::Unix,
        SockType::Stream,
        SockFlag::empty(),
        None,
    )
    .ok()?;
    fcntl_setfd(&fd, FdFlags::CLOEXEC).ok()?;
    ioctl_fionbio(&fd, true).ok()?;
    // Sending a greeting would compete with the daemon for its control session.
    socket::connect(fd.as_raw_fd(), &UnixAddr::new(path).ok()?).ok()?;
    if socket::getsockopt(&fd, sockopt::LocalPeerCred).ok()?.uid() != uid {
        return None;
    }
    socket::getsockopt(&fd, sockopt::LocalPeerPid)
        .ok()
        .filter(|pid| *pid > 1)
}

const MAX_RUNTIME: usize = 1 << 20;

fn pinned_vz(path: &Path, runtime: &RuntimeId) -> Option<Vz> {
    // Darwin can canonicalize /dev/fd/N to a nonexistent /dev/fd/<basename>.
    let file = owned_file(path, false).ok()?;
    let text = String::from_utf8(contents(file, MAX_RUNTIME)?).ok()?;
    Vz::from_pinned(path, text, runtime).ok()
}

fn hvf_usage(paths: &Paths, vm: &VmId) -> Option<VmUsage> {
    if paths.mode() != HostMode::User {
        return None;
    }
    let runtime = paths.vm_runtime(vm);
    for dir in [
        paths.runtime(),
        runtime.parent()?,
        &runtime,
        &paths.vm_record(vm),
        &paths.vm_shared(vm),
        paths.state(),
        &paths.vms(),
        &paths.vm_state(vm),
    ] {
        owned_directory(dir).ok()?;
    }
    if identifier::<u32>(&paths.uid_file(vm))? != geteuid().as_raw() {
        return None;
    }
    let start = live_run(paths, vm)?;
    owned_directory(&paths.generations(vm)).ok()?;
    owned_directory(&paths.generation(vm, start.generation)).ok()?;
    let file = owned_file(&paths.launch_file(vm, start.generation), false).ok()?;
    let launch = RenderedLaunch::from_bytes(&contents(file, MAX_LAUNCH)?).ok()?;
    let measured = match launch.backend.parse().ok().and_then(Backend::runner) {
        Some((_, Runner::Hvf)) => true,
        // Virtualization.framework runs the guest outside the Swift helper process.
        Some((_, Runner::Vz)) | None => false,
    };
    if launch.vm != *vm
        || launch.generation != start.generation
        || !measured
        || launch.vmm.program != BundleProgram::Qemu
    {
        return None;
    }
    owned_directory(&paths.runtimes()).ok()?;
    let programs = pinned_vz(&paths.runtime_file(&launch.runtime), &launch.runtime)?;
    let directory = owned_directory(&paths.vm_private(vm))
        .ok()?
        .metadata()
        .ok()?;
    let proxy = peer(&paths.control_socket(vm))?;
    let birth = native::usage(proxy)?.ri_proc_start_abstime;
    let parent = native::process(proxy, &programs.vmm_proxy)?;
    let child = native::only_child(proxy)?;
    let before = native::usage(child)?;
    let qemu = native::process(child, programs.hvf().ok()?.qemu)?;
    if qemu.pbi_ppid != proxy as u32
        || !native::in_directory(child, &directory)?
        || !started_between(&parent, start, &qemu)
    {
        return None;
    }
    let usage = native::usage(child)?;
    if before.ri_proc_start_abstime != usage.ri_proc_start_abstime
        || native::usage(proxy)?.ri_proc_start_abstime != birth
        || live_run(paths, vm)? != start
    {
        return None;
    }
    Some(VmUsage {
        cpu_usec: native::cpu_usec(usage.ri_user_time, usage.ri_system_time),
        memory_bytes: Some(usage.ri_resident_size),
        read_bytes: Some(usage.ri_diskio_bytesread),
        write_bytes: Some(usage.ri_diskio_byteswritten),
    })
}

fn started_between(
    proxy: &libc::proc_bsdinfo,
    run: StartRecord,
    qemu: &libc::proc_bsdinfo,
) -> bool {
    let millis = |p: &libc::proc_bsdinfo| {
        p.pbi_start_tvsec
            .saturating_mul(1000)
            .saturating_add(p.pbi_start_tvusec / 1000)
    };
    (millis(proxy)..=millis(qemu)).contains(&run.incarnation.time().0)
}

#[allow(unsafe_code, deprecated)]
mod native {
    use nix::libc;
    use std::{
        ffi::{CStr, OsStr},
        fs::Metadata,
        mem::{size_of_val, zeroed},
        os::unix::{ffi::OsStrExt, fs::MetadataExt},
        path::Path,
        ptr::{from_mut, null_mut},
        sync::OnceLock,
    };

    fn host() -> libc::mach_port_t {
        // mach_host_self returns a send right. Retain just one for this process.
        static PORT: OnceLock<libc::mach_port_t> = OnceLock::new();
        *PORT.get_or_init(|| unsafe { libc::mach_host_self() })
    }

    pub(super) fn ticks() -> Option<[u32; 4]> {
        let mut ticks = [0u32; 4];
        let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
        // SAFETY: HOST_CPU_LOAD_INFO is exactly CPU_STATE_MAX natural_t counters.
        let status = unsafe {
            libc::host_statistics(
                host(),
                libc::HOST_CPU_LOAD_INFO,
                ticks.as_mut_ptr().cast(),
                &mut count,
            )
        };
        (status == libc::KERN_SUCCESS && count == 4).then_some(ticks)
    }

    pub(super) fn free_bytes() -> Option<u64> {
        let mut count = libc::HOST_VM_INFO64_COUNT;
        // SAFETY: integer fields accept zero. Older kernels fill only the prefix, in integer_t units.
        let (status, info, page_size) = unsafe {
            let mut info: libc::vm_statistics64 = zeroed();
            let status = libc::host_statistics64(
                host(),
                libc::HOST_VM_INFO64,
                from_mut(&mut info).cast(),
                &mut count,
            );
            (status, info, libc::sysconf(libc::_SC_PAGESIZE))
        };
        if status != libc::KERN_SUCCESS || count == 0 || page_size <= 0 {
            return None;
        }
        // free_count includes speculative pages. Inactive caches still consume RAM.
        u64::from(info.free_count).checked_mul(page_size as u64)
    }

    pub(super) fn sysctl(mib: &mut [i32]) -> Option<Vec<u8>> {
        let mut len = 0;
        // SAFETY: a null output queries the length. The second call gets exactly that capacity.
        let mut read = |buffer, len: &mut usize| unsafe {
            libc::sysctl(mib.as_mut_ptr(), mib.len() as _, buffer, len, null_mut(), 0)
        };
        if read(null_mut(), &mut len) != 0 || !(1..=1 << 20).contains(&len) {
            return None;
        }
        let mut data = vec![0; len];
        if read(data.as_mut_ptr().cast(), &mut len) != 0 || len > data.len() {
            return None;
        }
        data.truncate(len);
        Some(data)
    }

    pub(super) fn only_child(pid: i32) -> Option<i32> {
        let mut children = [0i32; 2];
        // SAFETY: libproc takes the capacity in bytes and returns a count of PIDs.
        let count = unsafe {
            libc::proc_listchildpids(
                pid,
                children.as_mut_ptr().cast(),
                size_of_val(&children) as _,
            )
        };
        (count == 1 && children[0] > 1).then_some(children[0])
    }

    pub(super) fn process(pid: i32, program: &Path) -> Option<libc::proc_bsdinfo> {
        let mut path = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        // SAFETY: both buffers match the requested SDK layouts and lengths. proc_bsdinfo contains only integers.
        let (len, count, info) = unsafe {
            let len = libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as _);
            let mut info: libc::proc_bsdinfo = zeroed();
            let count = libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                from_mut(&mut info).cast(),
                size_of_val(&info) as _,
            );
            (len, count, info)
        };
        let uid = rustix::process::geteuid().as_raw();
        if len <= 0
            || len as usize >= path.len()
            || count as usize != size_of_val(&info)
            || info.pbi_pid != pid as u32
            || info.pbi_uid != uid
            || info.pbi_ruid != uid
            || info.pbi_status == libc::SZOMB
        {
            return None;
        }
        let path = CStr::from_bytes_with_nul(&path[..=len as usize]).ok()?;
        (Path::new(OsStr::from_bytes(path.to_bytes())) == program.canonicalize().ok()?)
            .then_some(info)
    }

    pub(super) fn in_directory(pid: i32, directory: &Metadata) -> Option<bool> {
        // SAFETY: PROC_PIDVNODEPATHINFO accepts this buffer of integers and byte arrays, with its size in bytes.
        let (count, info) = unsafe {
            let mut info: libc::proc_vnodepathinfo = zeroed();
            let count = libc::proc_pidinfo(
                pid,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                from_mut(&mut info).cast(),
                size_of_val(&info) as _,
            );
            (count, info)
        };
        let stat = info.pvi_cdir.vip_vi.vi_stat;
        (count as usize == size_of_val(&info)).then_some(
            u64::from(stat.vst_dev) == directory.dev() && stat.vst_ino == directory.ino(),
        )
    }

    pub(super) fn usage(pid: i32) -> Option<libc::rusage_info_v2> {
        // SAFETY: libproc requires a pointer to the versioned integer record cast to rusage_info_t *.
        let (status, info) = unsafe {
            let mut info: libc::rusage_info_v2 = zeroed();
            let status =
                libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, from_mut(&mut info).cast());
            (status, info)
        };
        (status == 0 && info.ri_proc_start_abstime != 0 && info.ri_proc_exit_abstime == 0)
            .then_some(info)
    }

    pub(super) fn cpu_usec(user: u64, system: u64) -> Option<u64> {
        let mut time = libc::mach_timebase_info { numer: 0, denom: 0 };
        // SAFETY: the timebase record is initialized and writable for the duration of the call.
        if unsafe { libc::mach_timebase_info(&mut time) } != libc::KERN_SUCCESS {
            return None;
        }
        super::micros(user, system, time.numer, time.denom)
    }
}

fn micros(user: u64, system: u64, numer: u32, denom: u32) -> Option<u64> {
    if numer == 0 || denom == 0 {
        return None;
    }
    let nanos = (u128::from(user) + u128::from(system)) * u128::from(numer) / u128::from(denom);
    (nanos / 1000).try_into().ok()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use roost_hostfx::Bundle;
    use roost_types::{Incarnation, UnixMillis};
    use std::{
        fs,
        os::unix::{
            fs::{PermissionsExt, symlink},
            net::UnixListener,
        },
    };
    use tempfile::tempdir_in;

    #[test]
    fn the_hvf_runtime_must_be_an_owned_file_matching_the_launch() {
        let dir = tempdir_in("/tmp").unwrap();
        let path = dir.path().join("runtime.toml");
        let helper = std::env::current_exe().unwrap();
        let text = format!(
            "vz={helper:?}\nvmm-proxy={helper:?}\nqemu={helper:?}\novmf-code={helper:?}\novmf-vars={helper:?}\n"
        );
        fs::write(&path, &text).unwrap();
        let id = Bundle::load(&path).unwrap().id();
        let programs = pinned_vz(&path, &id).unwrap();
        assert_eq!(programs.hvf().unwrap().qemu, helper);
        assert_eq!(programs.vmm_proxy, helper);

        let alias = dir.path().join("alias");
        symlink(&path, &alias).unwrap();
        assert!(pinned_vz(&alias, &id).is_none());
        fs::hard_link(&path, dir.path().join("link")).unwrap();
        assert!(pinned_vz(&path, &id).is_none());
        fs::remove_file(dir.path().join("link")).unwrap();
        fs::write(&path, format!("{text}\n")).unwrap();
        assert!(pinned_vz(&path, &id).is_none());
        let oversized = format!("{text}#{}", "x".repeat(MAX_RUNTIME));
        fs::write(&path, &oversized).unwrap();
        let id = RuntimeId(roost_types::Blake3::of(oversized.as_bytes()));
        assert!(pinned_vz(&path, &id).is_none());
    }

    #[test]
    fn counters_widen_before_conversion() {
        let max = u64::from(u32::MAX);
        assert_eq!(cpu([u32::MAX; 4]), (max * 3, max * 4));
        assert_eq!(cpu([1, 2, 10, 4]), (7, 17));
        assert_eq!(micros(12, 12, 125, 3), Some(1));
        assert_eq!(micros(12, 11, 125, 3), Some(0));
        assert_eq!(micros(1, 2, 0, 1), None);
        assert_eq!(micros(1, 2, 1, 0), None);
        assert_eq!(micros(u64::MAX, u64::MAX, 1000, 1), None);
        assert_eq!(micros(u64::MAX, 1, 1, 1), Some(u64::MAX / 1000));
    }

    fn link(index: u8, flags: i32, rx: u64, tx: u64) -> Vec<u8> {
        use libc::ifmibdata as Row;
        let mut row = vec![0; size_of::<Row>()];
        row[..3].copy_from_slice(&[b'e', b'n', b'0' + index]);
        for (offset, bytes) in [
            (offset_of!(Row, ifmd_flags), flags.to_ne_bytes().as_slice()),
            (
                offset_of!(Row, ifmd_data.ifi_ibytes),
                rx.to_ne_bytes().as_slice(),
            ),
            (
                offset_of!(Row, ifmd_data.ifi_obytes),
                tx.to_ne_bytes().as_slice(),
            ),
        ] {
            row[offset..offset + bytes.len()].copy_from_slice(bytes);
        }
        row
    }

    #[test]
    fn network_excludes_loopback_and_rejects_partial_or_ambiguous_totals() {
        let lo = link(1, libc::IFF_LOOPBACK, 100, 100);
        let a = link(2, 0, 1 << 40, 42);
        let b = link(3, 0, 5, 1 << 44);
        assert_eq!(
            network(&[lo.clone(), a.clone(), b.clone()].concat()),
            Some(((1 << 40) + 5, (1 << 44) + 42))
        );
        assert_eq!(network(&lo), None);
        assert_eq!(network(&[a.clone(), a.clone()].concat()), None);
        assert_eq!(
            network(&[a.clone(), link(4, 0, u64::MAX, 0)].concat()),
            None
        );
        for end in 0..b.len() {
            assert_eq!(network(&b[..end]), None);
        }
        assert_eq!(network(&[a, vec![0; 4]].concat()), None);
    }

    #[test]
    fn kernel_identifies_only_the_expected_program_and_directory() {
        let pid = std::process::id() as i32;
        let program = std::env::current_exe().unwrap();
        let info = native::process(pid, &program).unwrap();
        assert_eq!(info.pbi_pid, std::process::id());
        assert!(native::process(pid, Path::new("/bin/ls")).is_none());
        let dir = tempdir_in("/tmp").unwrap();
        assert_eq!(
            native::in_directory(pid, &fs::metadata(".").unwrap()),
            Some(true)
        );
        assert_eq!(
            native::in_directory(pid, &fs::metadata(dir.path()).unwrap()),
            Some(false)
        );
        let first = native::usage(pid).unwrap();
        let second = native::usage(pid).unwrap();
        assert_eq!(first.ri_proc_start_abstime, second.ri_proc_start_abstime);
        assert!(second.ri_resident_size > 0);
        assert!(native::cpu_usec(second.ri_user_time, second.ri_system_time).unwrap() > 0);
    }

    #[test]
    fn private_control_socket_identifies_the_peer_without_a_greeting() {
        let dir = tempdir_in("/tmp").unwrap();
        let path = dir.path().join("ctl.sock");
        let listener = UnixListener::bind(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(peer(&path), Some(std::process::id() as i32));
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_nonblocking(true).unwrap();
        assert_eq!(stream.read(&mut [0]).unwrap(), 0);
        let alias = dir.path().join("other");
        symlink(&path, &alias).unwrap();
        assert!(peer(&alias).is_none());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o660)).unwrap();
        assert!(peer(&path).is_none());
    }

    #[test]
    fn stops_follow_the_incarnation_and_damaged_records_are_never_live() {
        let dir = tempdir_in("/tmp").unwrap();
        let env = BTreeMap::from([
            (
                "XDG_STATE_HOME".to_string(),
                dir.path().join("s").to_str().unwrap().to_string(),
            ),
            (
                "XDG_RUNTIME_DIR".to_string(),
                dir.path().join("r").to_str().unwrap().to_string(),
            ),
        ]);
        let paths = Paths::new(HostMode::User, None, &env).unwrap();
        let vm = VmId::new(UnixMillis(1), [1; 10]);
        assert_eq!(sample(&paths, &[vm]).1.get(&vm), Some(&VmUsage::default()));
        let records = paths.vm_record(&vm);
        fs::create_dir_all(&records).unwrap();
        let mut run = StartRecord {
            generation: Generation(1),
            incarnation: Incarnation::new(UnixMillis(2), [2; 10]),
        };
        roost_hostfx::write_start(&paths, &vm, &run).unwrap();
        assert_eq!(live_run(&paths, &vm), Some(run));
        roost_hostfx::write_exit(
            &paths,
            &vm,
            &ExitRecord {
                incarnation: run.incarnation,
                code: Some(0),
                signal: None,
                oom: false,
                at: UnixMillis(3),
                stop: None,
            },
        )
        .unwrap();
        assert!(live_run(&paths, &vm).is_none());
        run.incarnation = Incarnation::new(UnixMillis(4), [4; 10]);
        roost_hostfx::write_start(&paths, &vm, &run).unwrap();
        assert_eq!(live_run(&paths, &vm), Some(run));
        fs::write(records.join("exit.bin"), [1]).unwrap();
        assert!(live_run(&paths, &vm).is_none());
        fs::remove_file(records.join("exit.bin")).unwrap();
        symlink("missing", records.join("exit.bin")).unwrap();
        assert!(live_run(&paths, &vm).is_none());
        fs::remove_file(records.join("exit.bin")).unwrap();
        fs::hard_link(records.join("incarnation"), records.join("alias")).unwrap();
        assert!(live_run(&paths, &vm).is_none());
    }
}
