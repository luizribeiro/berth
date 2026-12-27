use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};

use anyhow::Context;
use rustix::io::{FdFlags, dup2, fcntl_dupfd_cloexec, fcntl_getfd, fcntl_setfd};

const FIRST: RawFd = 3;

/// Whatever started this program may have left descriptors open that no child should get.
pub fn close_inherited_on_exec() -> anyhow::Result<()> {
    let listing = std::fs::read_dir("/proc/self/fd").context("listing descriptors")?;
    let names = listing.filter_map(|entry| entry.ok()?.file_name().into_string().ok());
    let numbers: Vec<RawFd> = names.filter_map(|name| name.parse().ok()).collect();
    for number in numbers.into_iter().filter(|number| *number >= FIRST) {
        // SAFETY: this process has one thread, and the borrow ends before anything else runs.
        #[allow(unsafe_code)]
        let descriptor = unsafe { BorrowedFd::borrow_raw(number) };
        // The one that read the listing is closed by now.
        if let Ok(flags) = fcntl_getfd(descriptor) {
            fcntl_setfd(descriptor, flags | FdFlags::CLOEXEC).context("closing a descriptor")?;
        }
    }
    Ok(())
}

/// Gives the k-th descriptor the number 3 + k, and lets the next program keep exactly these.
pub fn place(descriptors: Vec<OwnedFd>) -> anyhow::Result<()> {
    let beyond = FIRST + RawFd::try_from(descriptors.len())?;
    // First out of the way, or one could land on a number that another still has.
    let moved = descriptors
        .iter()
        .map(|descriptor| fcntl_dupfd_cloexec(descriptor, beyond))
        .collect::<Result<Vec<_>, _>>()
        .context("moving descriptors")?;
    drop(descriptors);
    for (source, number) in moved.iter().zip(FIRST..) {
        // SAFETY: every descriptor that this program owns is at `beyond` or above, so nobody else
        // believes to own this number. `dup2` makes it valid, and it is never dropped.
        #[allow(unsafe_code)]
        let mut target = std::mem::ManuallyDrop::new(unsafe { OwnedFd::from_raw_fd(number) });
        dup2(source.as_fd(), &mut target).context("placing a descriptor")?;
        debug_assert_eq!(target.as_raw_fd(), number);
    }
    Ok(())
}
