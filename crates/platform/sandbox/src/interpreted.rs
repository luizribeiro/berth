use std::{
    io::{self, Write},
    num::{NonZeroU32, NonZeroU64},
    process::Command,
    str::FromStr,
    time::Duration,
};

use crate::{MemoryLimit, SetupError, WorkerInput};

const VERSION: &str = "1";
pub(super) const MAGIC: [u8; 4] = *b"BRI\x01";

#[cfg_attr(
    all(
        target_os = "linux",
        target_pointer_width = "64",
        target_endian = "little",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    path = "linux_interpreted.rs"
)]
#[cfg_attr(
    all(target_os = "macos", target_arch = "aarch64"),
    path = "darwin_interpreted.rs"
)]
#[cfg(any(
    all(
        target_os = "linux",
        target_pointer_width = "64",
        target_endian = "little",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "macos", target_arch = "aarch64")
))]
mod platform;

#[cfg(not(any(
    all(
        target_os = "linux",
        target_pointer_width = "64",
        target_endian = "little",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "macos", target_arch = "aarch64")
)))]
mod platform {
    use super::{Command, InterpretedLimits, SetupError, WorkerInput, io};

    pub(super) fn configure_launch(_: &mut Command) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(super) fn validate(_: InterpretedLimits) -> Result<(), SetupError> {
        Err(SetupError::Unsupported)
    }

    #[allow(unsafe_code)]
    pub(super) unsafe fn enter(_: InterpretedLimits) -> Result<WorkerInput, SetupError> {
        Err(SetupError::Unsupported)
    }
}

pub(super) fn configure_launch(command: &mut Command) -> io::Result<()> {
    platform::configure_launch(command)
}

impl MemoryLimit {
    /// Selects the native memory requirement for an interpreted worker on this host.
    pub const fn for_interpreted_host(
        linux_data_bytes: NonZeroU64,
        darwin_address_space_headroom: NonZeroU64,
    ) -> Self {
        if cfg!(target_os = "macos") {
            Self::AddressSpaceHeadroom(darwin_address_space_headroom.get())
        } else {
            Self::DataBytes(linux_data_bytes.get())
        }
    }
}

/// Process ceilings and the limits the trusted interpreter must enforce on its guest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InterpretedLimits {
    pub cpu_seconds: NonZeroU64,
    pub native_memory: MemoryLimit,
    pub linear_memory_pages: NonZeroU32,
    pub fuel: NonZeroU64,
}

impl InterpretedLimits {
    fn checked(self) -> Result<Self, SetupError> {
        if self.cpu_seconds.get() == u64::MAX
            || matches!(
                self.native_memory,
                MemoryLimit::DataBytes(0 | u64::MAX)
                    | MemoryLimit::AddressSpaceHeadroom(0 | u64::MAX)
            )
            || self.linear_memory_pages.get() > 65_536
            || self.fuel.get() == u64::MAX
        {
            return Err(SetupError::InvalidLimits);
        }
        Ok(self)
    }

    pub(super) fn validate(self) -> Result<(), SetupError> {
        platform::validate(self.checked()?)
    }

    pub(super) fn encode(self) -> String {
        let (kind, bytes) = match self.native_memory {
            MemoryLimit::DataBytes(bytes) => ("data", bytes),
            MemoryLimit::AddressSpaceHeadroom(bytes) => ("as-headroom", bytes),
        };
        format!(
            "{VERSION}:{}:{kind}:{bytes}:{}:{}",
            self.cpu_seconds, self.linear_memory_pages, self.fuel,
        )
    }
}

#[derive(Clone, Copy, Debug)]
pub struct InterpretedRequirements {
    pub worker: InterpretedLimits,
    pub wall_time: Duration,
    pub max_stdout: u64,
}

/// Value passed to the immutable worker in its hidden `--sandbox-interpreted` option.
#[derive(Clone, Copy, Debug)]
pub struct ManagedInterpreted(InterpretedLimits);

impl FromStr for ManagedInterpreted {
    type Err = SetupError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut fields = text.split(':');
        let (Some(VERSION), Some(cpu), Some(kind), Some(bytes), Some(pages), Some(fuel), None) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            return Err(SetupError::Protocol);
        };
        let bytes = bytes.parse().map_err(|_| SetupError::InvalidLimits)?;
        let native_memory = match kind {
            "data" => MemoryLimit::DataBytes(bytes),
            "as-headroom" => MemoryLimit::AddressSpaceHeadroom(bytes),
            _ => return Err(SetupError::Protocol),
        };
        let limits = InterpretedLimits {
            cpu_seconds: cpu.parse().map_err(|_| SetupError::InvalidLimits)?,
            native_memory,
            linear_memory_pages: pages.parse().map_err(|_| SetupError::InvalidLimits)?,
            fuel: fuel.parse().map_err(|_| SetupError::InvalidLimits)?,
        };
        Ok(Self(limits.checked()?))
    }
}

/// Sets up the worker and acknowledges only after the trusted interpreter is ready.
///
/// `prepare` installs the guest limits and validates and instantiates the bundled module.
/// The input descriptor is withheld until it returns successfully.
///
/// # Safety
///
/// Call only once during trusted single-threaded process startup. The process must have
/// valid standard descriptors, no other owner of stdin, no live owners or borrows of
/// descriptors above stderr, and no signal handlers that use them. Setup may take stdin,
/// close inherited descriptors, and lower process-wide limits. `prepare` must honor
/// `expected` and must not read untrusted input. Exit on any setup error.
#[allow(unsafe_code)]
pub unsafe fn enter_interpreted<T>(
    managed: ManagedInterpreted,
    expected: InterpretedLimits,
    prepare: impl FnOnce() -> Result<T, SetupError>,
) -> Result<(WorkerInput, T), SetupError> {
    let result = (|| {
        if managed.0 != expected {
            return Err(SetupError::InvalidLimits);
        }
        expected.validate()?;
        // SAFETY: the caller owns the trusted bootstrap and descriptor table.
        let input = unsafe { platform::enter(expected) }?;
        Ok((input, prepare()?))
    })();
    let mut output = io::stdout().lock();
    output.write_all(&SetupError::prefix(MAGIC, &result))?;
    output.flush()?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_kinds_round_trip_without_aliasing() {
        for spec in [
            "1:5:data:67108864:256:16000000",
            "1:5:as-headroom:134217728:256:16000000",
        ] {
            assert_eq!(spec.parse::<ManagedInterpreted>().unwrap().0.encode(), spec);
        }
        for spec in [
            "2:5:data:67108864:256:16000000",
            "1:5:other:67108864:256:16000000",
            "1:5:67108864:256:16000000",
            "1:5:data:67108864:256:16000000:extra",
        ] {
            assert!(matches!(
                spec.parse::<ManagedInterpreted>(),
                Err(SetupError::Protocol)
            ));
        }
        for spec in [
            "1:0:data:67108864:256:16000000",
            "1:5:data:0:256:16000000",
            "1:5:data:18446744073709551615:256:16000000",
            "1:5:data:67108864:0:16000000",
            "1:5:data:67108864:65537:16000000",
            "1:5:data:67108864:256:0",
        ] {
            assert!(matches!(
                spec.parse::<ManagedInterpreted>(),
                Err(SetupError::InvalidLimits)
            ));
        }
    }

    #[test]
    fn readiness_cannot_be_confused_with_native_setup() {
        let ready = SetupError::prefix(MAGIC, &Ok(()));
        assert_eq!(&ready[..4], b"BRI\x01");
        SetupError::check_prefix(MAGIC, ready).unwrap();
        assert!(matches!(
            SetupError::check_prefix(crate::MAGIC, ready),
            Err(SetupError::Protocol)
        ));
        let error = SetupError::prefix(MAGIC, &Err::<(), _>(SetupError::Unsupported));
        assert!(matches!(
            SetupError::check_prefix(MAGIC, error),
            Err(SetupError::Unsupported)
        ));
    }
}
