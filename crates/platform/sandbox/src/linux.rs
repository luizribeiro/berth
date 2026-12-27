use std::{fs::File, io, mem::offset_of, os::fd::AsRawFd as _, process::Command};

use crate::{MemoryLimit, SetupError, WorkerInput, WorkerLimits, input_length};
use libc::{self as c, sock_filter};
use rustix::{
    io::fcntl_dupfd_cloexec,
    process::{DumpableBehavior, Resource, Rlimit, set_dumpable_behavior, setrlimit},
    stdio::stdin,
    thread::set_no_new_privs,
};

pub(super) fn configure_launch(_command: &mut Command) -> io::Result<()> {
    Ok(())
}

pub(super) fn validate(limits: WorkerLimits) -> Result<(), SetupError> {
    match limits.memory {
        MemoryLimit::DataBytes(_) => Ok(()),
        MemoryLimit::AddressSpaceHeadroom(_) => Err(SetupError::Unsupported),
    }
}

#[allow(unsafe_code)]
pub(super) unsafe fn enter(limits: WorkerLimits, managed: bool) -> Result<WorkerInput, SetupError> {
    let MemoryLimit::DataBytes(data) = limits.memory else {
        return Err(SetupError::Unsupported);
    };
    // SAFETY: worker startup owns its single-threaded descriptor table. Only stdio
    // is part of the launch contract, so no live Rust owner uses descriptors above it.
    let closed = unsafe { c::syscall(c::SYS_close_range, 3_u32, u32::MAX, 0_u32) };
    if closed < 0 {
        return Err(io::Error::last_os_error().into());
    }
    let file = File::from(fcntl_dupfd_cloexec(stdin(), 3).map_err(io::Error::from)?);
    let length = input_length(&file, managed)?;
    let filter = Filter::worker(file.as_raw_fd() as u32);
    if managed {
        reset_limit_signals()?;
    }
    set_no_new_privs(true).map_err(io::Error::from)?;
    // Piped core handlers can ignore RLIMIT_CORE.
    set_dumpable_behavior(DumpableBehavior::NotDumpable).map_err(io::Error::from)?;
    for (resource, limit) in [
        (Resource::Cpu, limits.cpu_seconds),
        (Resource::Data, data),
        (Resource::Core, 0),
        (Resource::Fsize, 0),
        (Resource::Nproc, 0),
        (Resource::Nofile, 0),
    ] {
        setrlimit(
            resource,
            Rlimit {
                current: Some(limit),
                maximum: Some(limit),
            },
        )
        .map_err(io::Error::from)?;
    }
    filter.install()?;
    Ok(WorkerInput { file, length })
}

fn reset_limit_signals() -> io::Result<()> {
    use std::mem::MaybeUninit;

    let mut empty = MaybeUninit::<c::sigset_t>::uninit();
    // SAFETY: startup is single-threaded and sigemptyset initializes the mask
    // before sigprocmask reads it. Only resource limit dispositions are reset.
    #[allow(unsafe_code)]
    let failed = unsafe {
        c::signal(c::SIGXCPU, c::SIG_DFL) == c::SIG_ERR
            || c::signal(c::SIGXFSZ, c::SIG_DFL) == c::SIG_ERR
            || c::sigemptyset(empty.as_mut_ptr()) != 0
            || c::sigprocmask(c::SIG_SETMASK, empty.as_ptr(), std::ptr::null_mut()) != 0
    };
    if failed {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

// AUDIT_ARCH values include the ELF machine, 64-bit, and little-endian flags.
#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH: u32 = 0xc000_003e;
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH: u32 = 0xc000_00b7;

const ALLOW: u32 = c::SECCOMP_RET_ALLOW;
const DENY: u32 = c::SECCOMP_RET_ERRNO | c::EPERM as u32;
const KILL: u32 = c::SECCOMP_RET_KILL_PROCESS;
const NUMBER: u32 = offset_of!(c::seccomp_data, nr) as u32;
const ARCH: u32 = offset_of!(c::seccomp_data, arch) as u32;

const fn arg(index: u32) -> u32 {
    offset_of!(c::seccomp_data, args) as u32 + index * 8
}

const fn stmt(code: u32, k: u32) -> sock_filter {
    sock_filter {
        code: code as u16,
        jt: 0,
        jf: 0,
        k,
    }
}

const fn jump(op: u32, k: u32, jt: u8, jf: u8) -> sock_filter {
    sock_filter {
        code: (c::BPF_JMP | op | c::BPF_K) as u16,
        jt,
        jf,
        k,
    }
}

const fn load(offset: u32) -> sock_filter {
    stmt(c::BPF_LD | c::BPF_W | c::BPF_ABS, offset)
}

const fn ret(action: u32) -> sock_filter {
    stmt(c::BPF_RET | c::BPF_K, action)
}

struct Filter(Vec<sock_filter>);

impl Filter {
    fn worker(input: u32) -> Self {
        let mut filter = Self(vec![
            load(ARCH),
            jump(c::BPF_JEQ, AUDIT_ARCH, 1, 0),
            ret(KILL),
            load(NUMBER),
        ]);
        #[cfg(target_arch = "x86_64")]
        filter
            .0
            .extend([jump(c::BPF_JGE, 0x4000_0000, 0, 1), ret(KILL)]);

        for syscall in [
            c::SYS_read,
            c::SYS_pread64,
            c::SYS_fstat,
            c::SYS_lseek,
            c::SYS_close,
        ] {
            filter.allow_values(syscall, 0, &[input]);
        }
        filter.allow_values(c::SYS_write, 0, &[1, 2]);
        filter.allow_values(c::SYS_writev, 0, &[1, 2]);

        // Anonymous, private allocations keep the allocator independent of host files.
        filter.rule(
            c::SYS_mmap,
            &[
                load(arg(2)),
                jump(c::BPF_JEQ, (c::PROT_READ | c::PROT_WRITE) as u32, 0, 3),
                load(arg(3)),
                jump(c::BPF_JEQ, (c::MAP_PRIVATE | c::MAP_ANONYMOUS) as u32, 0, 1),
                ret(ALLOW),
                ret(DENY),
            ],
        );
        filter.allow_values(
            c::SYS_madvise,
            2,
            &[c::MADV_DONTNEED as u32, c::MADV_FREE as u32],
        );
        filter.allow_values(c::SYS_mremap, 3, &[0, c::MREMAP_MAYMOVE as u32]);
        for syscall in [
            c::SYS_brk,
            c::SYS_munmap,
            c::SYS_gettid,
            c::SYS_rt_sigreturn,
            c::SYS_exit,
            c::SYS_exit_group,
        ] {
            filter.rule(syscall, &[ret(ALLOW)]);
        }
        filter.0.push(ret(DENY));
        filter
    }

    fn rule(&mut self, syscall: c::c_long, body: &[sock_filter]) {
        self.0
            .push(jump(c::BPF_JEQ, syscall as u32, 0, body.len() as u8));
        self.0.extend_from_slice(body);
    }

    fn allow_values(&mut self, syscall: c::c_long, index: u32, values: &[u32]) {
        self.0.extend([
            jump(c::BPF_JEQ, syscall as u32, 0, (values.len() + 3) as u8),
            load(arg(index)),
        ]);
        for (offset, &value) in values.iter().enumerate() {
            self.0
                .push(jump(c::BPF_JEQ, value, (values.len() - offset) as u8, 0));
        }
        self.0.extend([ret(DENY), ret(ALLOW)]);
    }

    fn install(mut self) -> io::Result<()> {
        let program = c::sock_fprog {
            len: self.0.len() as u16,
            filter: self.0.as_mut_ptr(),
        };
        // SAFETY: the kernel reads the filter synchronously while its backing vector is alive.
        #[allow(unsafe_code)]
        let installed = unsafe {
            c::syscall(
                c::SYS_seccomp,
                c::SECCOMP_SET_MODE_FILTER,
                0_u32,
                &raw const program,
            )
        };
        if installed < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}
