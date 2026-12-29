//! Darwin resource and descriptor setup for the trusted interpreter worker.
//!
//! Guest capabilities are confined by the interpreter and its import table.
//! Native code in this process retains the host privileges of its user.

use std::{
    ffi::{CStr, c_int},
    fs::File,
    io,
    mem::{MaybeUninit, size_of, size_of_val},
    os::fd::FromRawFd,
    process::Command,
    ptr,
};

use crate::{MemoryLimit, SetupError, WorkerInput, WorkerLimits, input_length};

const STDIO: [c_int; 3] = [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO];

pub(super) fn configure_launch(_command: &mut Command) -> io::Result<()> {
    require_unprivileged()
}

pub(super) fn validate(limits: WorkerLimits) -> Result<(), SetupError> {
    headroom(limits)?;
    require_unprivileged()?;
    Ok(())
}

/// Applies process-wide restrictions before interpreter preparation.
///
/// # Safety
///
/// The caller must be a freshly exec'd bootstrap, with no threads or descriptor
/// owners above stderr. The launcher supplies stable input and stdin has no
/// existing owner. Any error is terminal.
#[allow(unsafe_code)]
pub(super) unsafe fn enter(
    limits: WorkerLimits,
    _managed: bool,
) -> Result<WorkerInput, SetupError> {
    let headroom = headroom(limits)?;
    require_unprivileged()?;
    single_thread(task_info()?)?;
    validate_stdio()?;
    // SAFETY: stdin is open and the bootstrap contract guarantees unique ownership.
    let file = unsafe { File::from_raw_fd(libc::STDIN_FILENO) };
    let length = input_length(&file, true)?;
    // SAFETY: the bootstrap owns the descriptor table and has no owners for extra fds.
    unsafe { close_extra_fds()? };

    reset_limit_signals()?;
    for (resource, limit) in [
        (libc::RLIMIT_CORE, 0),
        (libc::RLIMIT_CPU, limits.cpu_seconds),
        (libc::RLIMIT_FSIZE, 0),
        (libc::RLIMIT_NPROC, 0),
        (libc::RLIMIT_NOFILE, 0),
    ] {
        set_limit(resource, limit)?;
    }
    verify_stdio_only()?;

    let task = task_info()?;
    single_thread(task)?;
    let ceiling = address_ceiling(task.pti_virtual_size, headroom)?;
    set_limit(libc::RLIMIT_AS, ceiling)?;
    Ok(WorkerInput { file, length })
}

fn single_thread(task: libc::proc_taskinfo) -> Result<(), SetupError> {
    if task.pti_threadnum != 1 {
        return Err(io::Error::other("the interpreter bootstrap must be single-threaded").into());
    }
    Ok(())
}

fn address_ceiling(baseline: u64, headroom: u64) -> Result<libc::rlim_t, SetupError> {
    baseline
        .checked_add(headroom)
        .filter(|limit| *limit < libc::RLIM_INFINITY)
        .ok_or(SetupError::InvalidLimits)
}

#[allow(unsafe_code)]
fn headroom(limits: WorkerLimits) -> Result<u64, SetupError> {
    let (MemoryLimit::AddressSpaceHeadroom(headroom), Some(_)) =
        (limits.memory, limits.interpreter)
    else {
        return Err(SetupError::Unsupported);
    };
    check_interpreted_kernel()?;
    // SAFETY: _SC_PAGESIZE only queries a system constant.
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page_size = u64::try_from(page_size)
        .ok()
        .filter(|size| *size > 0)
        .ok_or_else(|| io::Error::other("could not read the Darwin page size"))?;
    validate_limits(limits.cpu_seconds, headroom, page_size)?;
    Ok(headroom)
}

fn validate_limits(cpu: u64, headroom: u64, page_size: u64) -> Result<(), SetupError> {
    if cpu == 0
        || cpu >= libc::RLIM_INFINITY
        || headroom == 0
        || headroom >= libc::RLIM_INFINITY
        || !headroom.is_multiple_of(page_size)
    {
        return Err(SetupError::InvalidLimits);
    }
    Ok(())
}

#[allow(unsafe_code)]
fn require_unprivileged() -> io::Result<()> {
    // SAFETY: These calls read the current process's credentials.
    if unsafe {
        libc::geteuid() == 0 || libc::getuid() != libc::geteuid() || libc::issetugid() != 0
    } {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the Darwin interpreter worker must be unprivileged",
        ));
    }
    Ok(())
}

#[allow(unsafe_code)]
fn reset_limit_signals() -> io::Result<()> {
    // SAFETY: Zero initializes the flags, mask, and default-handler representation.
    let mut action = unsafe { std::mem::zeroed::<libc::sigaction>() };
    action.sa_sigaction = libc::SIG_DFL;
    let mut unblock = MaybeUninit::<libc::sigset_t>::uninit();
    // SAFETY: The signal sets have writable storage of the required type.
    if unsafe { libc::sigemptyset(&mut action.sa_mask) } != 0
        || unsafe { libc::sigemptyset(unblock.as_mut_ptr()) } != 0
    {
        return Err(io::Error::last_os_error());
    }
    // Ignored dispositions and blocked signals can survive exec.
    for signal in [libc::SIGXCPU, libc::SIGXFSZ] {
        // SAFETY: Both signals have valid dispositions and unblock is initialized.
        if unsafe { libc::sigaction(signal, &action, ptr::null_mut()) } != 0
            || unsafe { libc::sigaddset(unblock.as_mut_ptr(), signal) } != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    // SAFETY: unblock is initialized and the old mask is intentionally discarded.
    let error =
        unsafe { libc::pthread_sigmask(libc::SIG_UNBLOCK, unblock.as_ptr(), ptr::null_mut()) };
    if error != 0 {
        return Err(io::Error::from_raw_os_error(error));
    }
    Ok(())
}

#[allow(unsafe_code)]
fn check_interpreted_kernel() -> Result<(), SetupError> {
    let mut name = MaybeUninit::<libc::utsname>::uninit();
    // SAFETY: uname writes a utsname to the supplied storage on success.
    if unsafe { libc::uname(name.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: uname initialized the structure.
    let name = unsafe { name.assume_init() };
    // SAFETY: uname NUL-terminated the release field.
    let release = unsafe { CStr::from_ptr(name.release.as_ptr()) };
    check_kernel_release(release.to_bytes())
}

fn check_kernel_release(release: &[u8]) -> Result<(), SetupError> {
    if release.starts_with(b"27.") {
        Ok(())
    } else {
        Err(SetupError::Unsupported)
    }
}

#[allow(unsafe_code)]
fn task_info() -> io::Result<libc::proc_taskinfo> {
    let mut info = MaybeUninit::<libc::proc_taskinfo>::uninit();
    let size = size_of::<libc::proc_taskinfo>() as c_int;
    // SAFETY: The query targets this process and receives a buffer for one proc_taskinfo.
    let count = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if count != size {
        return Err(io::Error::other(
            "could not read Darwin worker task information",
        ));
    }
    // SAFETY: The kernel returned the complete structure.
    Ok(unsafe { info.assume_init() })
}

#[allow(unsafe_code)]
fn validate_stdio() -> Result<(), SetupError> {
    let stdout = fd_stat(libc::STDOUT_FILENO)?;
    let stderr = fd_stat(libc::STDERR_FILENO)?;
    let mut null = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: The path is NUL-terminated and stat writes one structure on success.
    if unsafe { libc::stat(c"/dev/null".as_ptr(), null.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: stat succeeded.
    let null = unsafe { null.assume_init() };
    let input_flags = fd_flags(libc::STDIN_FILENO)?;
    if input_flags & (libc::O_ACCMODE | libc::O_EVTONLY) != libc::O_RDONLY {
        return Err(SetupError::InvalidInput);
    }
    // SAFETY: SEEK_CUR with zero displacement checks position without changing it.
    if unsafe { libc::lseek(libc::STDIN_FILENO, 0, libc::SEEK_CUR) } != 0 {
        return Err(SetupError::InvalidInput);
    }
    if stdout.st_mode & libc::S_IFMT != libc::S_IFIFO
        || fd_flags(libc::STDOUT_FILENO)? & (libc::O_ACCMODE | libc::O_EVTONLY) != libc::O_WRONLY
    {
        return Err(SetupError::InvalidInput);
    }
    if stderr.st_mode & libc::S_IFMT != libc::S_IFCHR
        || null.st_mode & libc::S_IFMT != libc::S_IFCHR
        || stderr.st_rdev != null.st_rdev
        || !matches!(
            fd_flags(libc::STDERR_FILENO)? & (libc::O_ACCMODE | libc::O_EVTONLY),
            libc::O_WRONLY | libc::O_RDWR
        )
    {
        return Err(SetupError::InvalidInput);
    }
    Ok(())
}

#[allow(unsafe_code)]
fn fd_stat(fd: c_int) -> io::Result<libc::stat> {
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: fstat writes a stat structure to the supplied storage on success.
    if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } == 0 {
        // SAFETY: fstat succeeded.
        return Ok(unsafe { stat.assume_init() });
    }
    Err(io::Error::last_os_error())
}

#[allow(unsafe_code)]
fn fd_flags(fd: c_int) -> io::Result<c_int> {
    // SAFETY: F_GETFL has no variadic argument and does not modify the descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(flags)
}

#[allow(unsafe_code)]
unsafe fn close_extra_fds() -> io::Result<()> {
    let mut fds = fd_buffer();
    for fd in fd_snapshot(&mut fds)? {
        if !STDIO.contains(&fd.proc_fd) {
            // SAFETY: The single-threaded bootstrap has not taken ownership of these fds.
            if unsafe { libc::close(fd.proc_fd) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

fn verify_stdio_only() -> Result<(), SetupError> {
    let mut fds = fd_buffer();
    let remaining = fd_snapshot(&mut fds)?;
    if remaining.len() != STDIO.len()
        || !STDIO
            .iter()
            .all(|fd| remaining.iter().any(|entry| entry.proc_fd == *fd))
    {
        return Err(
            io::Error::other("could not isolate the worker's inherited descriptors").into(),
        );
    }
    if !remaining.iter().any(|entry| {
        entry.proc_fd == libc::STDOUT_FILENO && entry.proc_fdtype == libc::PROX_FDTYPE_PIPE as u32
    }) {
        return Err(SetupError::InvalidInput);
    }
    Ok(())
}

fn fd_buffer() -> [libc::proc_fdinfo; 256] {
    // The open fd count is bounded independently of the highest inherited number.
    [libc::proc_fdinfo {
        proc_fd: -1,
        proc_fdtype: 0,
    }; 256]
}

#[allow(unsafe_code)]
fn fd_snapshot(fds: &mut [libc::proc_fdinfo]) -> io::Result<&[libc::proc_fdinfo]> {
    let capacity = size_of_val(fds) as c_int;
    // SAFETY: The kernel can write at most capacity bytes into the supplied array.
    let count = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDLISTFDS,
            0,
            fds.as_mut_ptr().cast(),
            capacity,
        )
    };
    let record = size_of::<libc::proc_fdinfo>() as c_int;
    if count <= 0 || count >= capacity || count % record != 0 {
        return Err(io::Error::other(
            "could not enumerate all inherited worker descriptors",
        ));
    }
    let entries = &fds[..(count / record) as usize];
    if entries.iter().any(|entry| entry.proc_fd < 0) {
        return Err(io::Error::other("invalid inherited worker descriptor"));
    }
    Ok(entries)
}

#[allow(unsafe_code)]
fn set_limit(resource: c_int, value: libc::rlim_t) -> io::Result<()> {
    let wanted = libc::rlimit {
        rlim_cur: value,
        rlim_max: value,
    };
    // SAFETY: wanted is initialized and the kernel only reads it.
    if unsafe { libc::setrlimit(resource, &wanted) } != 0 {
        return Err(io::Error::last_os_error());
    }
    verify_limit(resource, value)
}

#[allow(unsafe_code)]
fn verify_limit(resource: c_int, value: libc::rlim_t) -> io::Result<()> {
    let mut actual = MaybeUninit::<libc::rlimit>::uninit();
    // SAFETY: getrlimit writes one rlimit structure to valid storage.
    if unsafe { libc::getrlimit(resource, actual.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: getrlimit succeeded.
    let actual = unsafe { actual.assume_init() };
    if actual.rlim_cur != value || actual.rlim_max != value {
        return Err(io::Error::other("unexpected interpreter resource limit"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interpreted_bootstrap_is_limited_to_verified_darwin() {
        assert!(check_kernel_release(b"27.0.0").is_ok());
        for release in [b"22.6.0", b"26.0.0", b"28.0.0"] {
            assert!(matches!(
                check_kernel_release(release),
                Err(SetupError::Unsupported)
            ));
        }
    }

    #[test]
    fn limits_must_be_finite_and_headroom_is_page_aligned() {
        let page = 16 * 1024;
        assert!(validate_limits(1, page, page).is_ok());
        for (cpu, headroom) in [
            (0, page),
            (libc::RLIM_INFINITY, page),
            (1, 0),
            (1, page + 1),
            (1, libc::RLIM_INFINITY),
        ] {
            assert!(matches!(
                validate_limits(cpu, headroom, page),
                Err(SetupError::InvalidLimits)
            ));
        }
        assert_eq!(address_ceiling(page, page).ok(), Some(2 * page));
        assert!(matches!(
            address_ceiling(libc::RLIM_INFINITY - page, page),
            Err(SetupError::InvalidLimits)
        ));
        assert!(matches!(
            address_ceiling(u64::MAX, page),
            Err(SetupError::InvalidLimits)
        ));
    }
}
