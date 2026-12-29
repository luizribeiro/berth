use std::{
    fs::File,
    io::Write,
    num::{NonZeroU32, NonZeroU64},
    ops::Range,
    os::unix::fs::FileExt,
};

use anyhow::{Context, anyhow, ensure};
use roost_image_codec::abi_v1::{
    EXTERNAL_IMAGE, INVALID_ARGUMENT, INVALID_IMAGE, MAX_TRANSFER, QCOW2, RAW, UNSUPPORTED_FEATURE,
    WRONG_EXPECTED_SIZE, valid_virtual_size,
};
use roost_image_codec::{MAX_HEADER, worker_v1::ImportBudget};
use roost_types::ImageFormat;
use sha2::{Digest, Sha256};
use wasmi::{
    Caller, CompilationMode, Config, Engine, Error, Extern, Linker, Memory, Module, Store,
    StoreLimits, StoreLimitsBuilder, TrapCode, TypedFunc,
};

const ABI: &str = "roost_image_v1";
const PAGE_BYTES: usize = 64 << 10;
const INSPECT_SPAN: u64 = MAX_HEADER as u64;
const MAX_MODULE_BYTES: usize = 4 << 20;

#[derive(Clone, Copy)]
pub enum Job {
    Inspect { format: ImageFormat },
    Expand { digest: [u8; 32], size: u64 },
}

#[derive(Debug, PartialEq, Eq)]
pub enum Success {
    Inspected(u64),
    Expanded,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    Invalid,
    External,
    Unsupported,
    SizeMismatch,
}

#[derive(Debug)]
pub enum RunError {
    Refused(Refusal),
    Resource,
    Failure(anyhow::Error),
}

fn charge(budget: &mut ImportBudget, read: u64, write: u64) -> Result<(), Error> {
    budget.calls = budget
        .calls
        .checked_sub(1)
        .ok_or_else(|| Error::host(Exhausted))?;
    budget.read_bytes = budget
        .read_bytes
        .checked_sub(read)
        .ok_or_else(|| Error::host(Exhausted))?;
    budget.write_bytes = budget
        .write_bytes
        .checked_sub(write)
        .ok_or_else(|| Error::host(Exhausted))?;
    Ok(())
}

#[derive(Debug)]
struct Exhausted;

impl std::fmt::Display for Exhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("image broker budget exhausted")
    }
}

impl wasmi::errors::HostError for Exhausted {}

struct Io<'a> {
    input: &'a File,
    input_span: u64,
    output: &'a mut dyn Write,
    output_limit: u64,
    written: u64,
    output_hash: Sha256,
    budget: ImportBudget,
}

struct State<'a> {
    limits: StoreLimits,
    io: Option<Io<'a>>,
}

pub struct Prepared<'a> {
    store: Store<State<'a>>,
    inspect: TypedFunc<(i32, i64), i64>,
    expand: TypedFunc<(i64, i64), i32>,
    job: Job,
    budget: ImportBudget,
}

impl<'a> Prepared<'a> {
    pub fn new(
        bytes: &[u8],
        job: Job,
        linear_memory_pages: NonZeroU32,
        fuel: NonZeroU64,
        budget: ImportBudget,
    ) -> anyhow::Result<Self> {
        ensure!(
            bytes.len() <= MAX_MODULE_BYTES,
            "image module exceeds size limit"
        );
        let memory_bytes = usize::try_from(linear_memory_pages.get())?
            .checked_mul(PAGE_BYTES)
            .context("invalid image module memory limit")?;
        let mut config = Config::default();
        config
            .allow_start_fn(false)
            .compilation_mode(CompilationMode::Eager)
            .consume_fuel(true)
            .set_max_recursion_depth(128)
            .set_max_stack_height(256 << 10)
            .wasm_custom_page_sizes(false)
            .wasm_multi_memory(false);
        let engine = Engine::new(&config);
        let module = Module::new(&engine, bytes).context("compiling image module")?;
        let mut read_import = false;
        let mut emit_import = false;
        for import in module.imports() {
            ensure!(
                import.module() == ABI,
                "unexpected image module import namespace"
            );
            let seen = match import.name() {
                "read_at" => &mut read_import,
                "emit" => &mut emit_import,
                other => anyhow::bail!("unexpected image module import {other}"),
            };
            ensure!(!*seen, "duplicate image module import");
            *seen = true;
        }
        ensure!(read_import && emit_import, "missing image module imports");

        let limits = StoreLimitsBuilder::new()
            .memory_size(memory_bytes)
            .memories(1)
            .instances(1)
            .tables(1)
            .table_elements(1024)
            .trap_on_grow_failure(true)
            .build();
        let mut store = Store::new(&engine, State { limits, io: None });
        store.limiter(|state| &mut state.limits);
        store.set_fuel(fuel.get())?;
        let mut linker = Linker::new(&engine);
        linker.func_wrap(ABI, "read_at", read_at)?;
        linker.func_wrap(ABI, "emit", emit)?;
        let instance = linker
            .instantiate_and_start(&mut store, &module)
            .context("linking image module")?;
        instance
            .get_memory(&store, "memory")
            .context("missing image module memory export")?;
        let inspect = instance.get_typed_func(&store, "inspect_v1")?;
        let expand = instance.get_typed_func(&store, "expand_qcow2_v1")?;
        Ok(Self {
            store,
            inspect,
            expand,
            job,
            budget,
        })
    }

    // The caller keeps this read-only input stable through digest and decoding.
    pub fn run(
        mut self,
        input: &'a File,
        len: u64,
        output: &'a mut impl Write,
    ) -> Result<Success, RunError> {
        let input_len = i64::try_from(len).map_err(|_| RunError::Resource)?;
        let budget = self.budget;
        let output_limit = match self.job {
            Job::Inspect { .. } => 0,
            Job::Expand { digest, size } => {
                i64::try_from(size).map_err(|_| RunError::Resource)?;
                if digest != hash_input(input, len)? {
                    return Err(RunError::Failure(anyhow!("image input digest mismatch")));
                }
                size
            }
        };
        self.store.data_mut().io = Some(Io {
            input,
            input_span: match self.job {
                Job::Inspect { .. } => len.min(INSPECT_SPAN),
                Job::Expand { .. } => len,
            },
            output,
            output_limit,
            written: 0,
            output_hash: Sha256::new(),
            budget,
        });
        match self.job {
            Job::Inspect { format } => {
                let tag = match format {
                    ImageFormat::Raw => RAW,
                    ImageFormat::Qcow2 => QCOW2,
                };
                let size = self
                    .inspect
                    .call(&mut self.store, (tag, input_len))
                    .map_err(execution_error)?;
                if size <= 0 {
                    return Err(status_error(size));
                }
                let size = size as u64;
                if !valid_virtual_size(size) {
                    return Err(RunError::Failure(anyhow!("invalid inspected virtual size")));
                }
                if matches!(format, ImageFormat::Raw) && size != len {
                    return Err(RunError::Failure(anyhow!(
                        "raw report does not match the input length"
                    )));
                }
                Ok(Success::Inspected(size))
            }
            Job::Expand { size, .. } => {
                let result = self
                    .expand
                    .call(&mut self.store, (input_len, size as i64))
                    .map_err(execution_error)?;
                if result != 0 {
                    return Err(status_error(i64::from(result)));
                }
                let io = self
                    .store
                    .data_mut()
                    .io
                    .take()
                    .ok_or_else(|| RunError::Failure(anyhow!("missing image broker state")))?;
                if io.written != size {
                    return Err(RunError::Failure(anyhow!("incomplete raw image stream")));
                }
                io.output
                    .write_all(&io.output_hash.finalize())
                    .map_err(|error| RunError::Failure(error.into()))?;
                Ok(Success::Expanded)
            }
        }
    }
}

fn hash_input(input: &File, len: u64) -> Result<[u8; 32], RunError> {
    let mut hash = Sha256::new();
    let mut buffer = vec![0; MAX_TRANSFER];
    let mut offset = 0;
    while offset < len {
        let amount = (len - offset).min(MAX_TRANSFER as u64) as usize;
        input
            .read_exact_at(&mut buffer[..amount], offset)
            .map_err(|error| RunError::Failure(error.into()))?;
        hash.update(&buffer[..amount]);
        offset += amount as u64;
    }
    let mut extra = [0];
    if input
        .read_at(&mut extra, len)
        .map_err(|error| RunError::Failure(error.into()))?
        != 0
    {
        return Err(RunError::Failure(anyhow!(
            "extra bytes after declared image input"
        )));
    }
    Ok(hash.finalize().into())
}

fn status_error(status: i64) -> RunError {
    RunError::Refused(match i32::try_from(status) {
        Ok(INVALID_IMAGE) => Refusal::Invalid,
        Ok(EXTERNAL_IMAGE) => Refusal::External,
        Ok(UNSUPPORTED_FEATURE) => Refusal::Unsupported,
        Ok(WRONG_EXPECTED_SIZE) => Refusal::SizeMismatch,
        Ok(INVALID_ARGUMENT) => {
            return RunError::Failure(anyhow!("image module rejected worker arguments"));
        }
        _ => return RunError::Failure(anyhow!("invalid image module result {status}")),
    })
}

fn execution_error(error: Error) -> RunError {
    if error.downcast_ref::<Exhausted>().is_some()
        || matches!(
            error.as_trap_code(),
            Some(TrapCode::OutOfFuel | TrapCode::StackOverflow | TrapCode::GrowthOperationLimited)
        )
    {
        RunError::Resource
    } else {
        RunError::Failure(error.into())
    }
}

fn range(ptr: i32, len: i32) -> Result<Range<usize>, Error> {
    let ptr = usize::try_from(ptr).map_err(|_| Error::new("negative guest pointer"))?;
    let len = usize::try_from(len).map_err(|_| Error::new("negative guest transfer"))?;
    if len == 0 {
        return Err(Error::new("empty guest transfer"));
    }
    if len > MAX_TRANSFER {
        return Err(Error::host(Exhausted));
    }
    let end = ptr
        .checked_add(len)
        .ok_or_else(|| Error::new("invalid guest range"))?;
    Ok(ptr..end)
}

fn memory(caller: &Caller<'_, State<'_>>) -> Result<Memory, Error> {
    caller
        .get_export("memory")
        .and_then(Extern::into_memory)
        .ok_or_else(|| Error::new("missing guest memory"))
}

fn read_at(
    mut caller: Caller<'_, State<'_>>,
    offset: i64,
    ptr: i32,
    len: i32,
) -> Result<(), Error> {
    let range = range(ptr, len)?;
    let amount = range.len() as u64;
    let offset = u64::try_from(offset).map_err(|_| Error::new("negative image offset"))?;
    let memory = memory(&caller)?;
    let (guest, state) = memory.data_and_store_mut(&mut caller);
    let io = state
        .io
        .as_mut()
        .ok_or_else(|| Error::new("image I/O is unavailable"))?;
    let destination = guest
        .get_mut(range)
        .ok_or_else(|| Error::new("guest read out of bounds"))?;
    if offset
        .checked_add(amount)
        .is_none_or(|end| end > io.input_span)
    {
        return Err(Error::new("read outside admitted image span"));
    }
    charge(&mut io.budget, amount, 0)?;
    io.input
        .read_exact_at(destination, offset)
        .map_err(|error| Error::new(error.to_string()))
}

fn emit(mut caller: Caller<'_, State<'_>>, ptr: i32, len: i32) -> Result<(), Error> {
    let range = range(ptr, len)?;
    let memory = memory(&caller)?;
    let (guest, state) = memory.data_and_store_mut(&mut caller);
    let io = state
        .io
        .as_mut()
        .ok_or_else(|| Error::new("image I/O is unavailable"))?;
    let bytes = guest
        .get(range)
        .ok_or_else(|| Error::new("guest emit out of bounds"))?;
    let end = io
        .written
        .checked_add(bytes.len() as u64)
        .filter(|end| *end <= io.output_limit)
        .ok_or_else(|| Error::new("output exceeds admitted image length"))?;
    charge(&mut io.budget, 0, bytes.len() as u64)?;
    io.output
        .write_all(bytes)
        .map_err(|error| Error::new(error.to_string()))?;
    io.output_hash.update(bytes);
    io.written = end;
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::io::Write;

    use super::*;

    const BUDGET: ImportBudget = ImportBudget {
        calls: 8,
        read_bytes: 8,
        write_bytes: 8,
    };
    const INSPECT: Job = Job::Inspect {
        format: ImageFormat::Raw,
    };
    const COPY: &str = "
        i64.const 0 i32.const 0 i32.const 3 call $read
        i32.const 0 i32.const 3 call $emit
        i32.const 0
    ";

    fn module(inspect: &str, expand: &str, extra: &str) -> Vec<u8> {
        wat::parse_str(format!(
            "(module
                (import \"roost_image_v1\" \"read_at\" (func $read (param i64 i32 i32)))
                (import \"roost_image_v1\" \"emit\" (func $emit (param i32 i32)))
                (memory (export \"memory\") 1)
                (func (export \"inspect_v1\") (param i32 i64) (result i64) {inspect})
                (func (export \"expand_qcow2_v1\") (param i64 i64) (result i32) {expand})
                {extra})"
        ))
        .unwrap()
    }

    fn prepare<'a>(
        bytes: &[u8],
        job: Job,
        fuel: u64,
        budget: ImportBudget,
    ) -> anyhow::Result<Prepared<'a>> {
        Prepared::new(
            bytes,
            job,
            NonZeroU32::new(1).unwrap(),
            NonZeroU64::new(fuel).unwrap(),
            budget,
        )
    }

    pub(super) fn input(bytes: &[u8]) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(bytes).unwrap();
        file
    }

    fn expand(bytes: &[u8], size: u64) -> Job {
        Job::Expand {
            digest: Sha256::digest(bytes).into(),
            size,
        }
    }

    #[test]
    fn inspection_passes_format_and_length_without_output() {
        let bytes = module(
            "local.get 0 i64.extend_i32_s local.get 1 i64.add i64.const 1 i64.sub",
            "i32.const 0",
            "",
        );
        let source = input(&[0; 512]);
        let file = File::open(source.path()).unwrap();
        let mut output = Vec::new();
        assert_eq!(
            prepare(&bytes, INSPECT, 10_000, BUDGET)
                .unwrap()
                .run(&file, 512, &mut output)
                .unwrap(),
            Success::Inspected(512)
        );
        assert!(output.is_empty());
    }

    #[test]
    fn a_raw_report_must_match_the_checked_input_length() {
        let source = input(&[0; 512]);
        let file = File::open(source.path()).unwrap();
        let bytes = module("i64.const 1024", "i32.const 0", "");
        assert!(matches!(
            prepare(&bytes, INSPECT, 10_000, BUDGET)
                .unwrap()
                .run(&file, 512, &mut Vec::new()),
            Err(RunError::Failure(_))
        ));
    }

    #[test]
    fn expansion_checks_digest_and_appends_only_host_trailer() {
        let bytes = module("i64.const 1", COPY, "");
        let source = input(b"abc");
        let file = File::open(source.path()).unwrap();
        let mut output = Vec::new();
        assert_eq!(
            prepare(&bytes, expand(b"abc", 3), 10_000, BUDGET)
                .unwrap()
                .run(&file, 3, &mut output)
                .unwrap(),
            Success::Expanded
        );
        assert_eq!(&output[..3], b"abc");
        assert_eq!(&output[3..], &Sha256::digest(b"abc")[..]);

        let mut output = Vec::new();
        assert!(matches!(
            prepare(&bytes, expand(b"xyz", 3), 10_000, BUDGET)
                .unwrap()
                .run(&file, 3, &mut output),
            Err(RunError::Failure(_))
        ));
        assert!(output.is_empty());
    }

    #[test]
    fn expansion_rejects_short_and_excess_output() {
        let bytes = module("i64.const 1", COPY, "");
        let source = input(b"abc");
        let file = File::open(source.path()).unwrap();
        for (size, expected_partial) in [(2, 0), (4, 3)] {
            let mut output = Vec::new();
            assert!(matches!(
                prepare(&bytes, expand(b"abc", size), 10_000, BUDGET)
                    .unwrap()
                    .run(&file, 3, &mut output),
                Err(RunError::Failure(_))
            ));
            assert_eq!(output.len(), expected_partial);
        }
    }

    #[test]
    fn rejects_start_and_import_with_wrong_signature() {
        let bytes = module("i64.const 1", COPY, "(func $startup) (start $startup)");
        assert!(prepare(&bytes, INSPECT, 10_000, BUDGET).is_err());

        let bytes = wat::parse_str(
            "(module
                (import \"roost_image_v1\" \"read_at\" (func (param i32 i32 i32)))
                (import \"roost_image_v1\" \"emit\" (func (param i32 i32)))
                (memory (export \"memory\") 1)
                (func (export \"inspect_v1\") (param i32 i64) (result i64) i64.const 1)
                (func (export \"expand_qcow2_v1\") (param i64 i64) (result i32) i32.const 0))",
        )
        .unwrap();
        assert!(prepare(&bytes, INSPECT, 10_000, BUDGET).is_err());
    }

    #[test]
    fn rejects_negative_empty_and_out_of_bounds_reads() {
        let source = input(&vec![0; INSPECT_SPAN as usize + 1]);
        let file = File::open(source.path()).unwrap();
        for (offset, ptr, len) in [
            (-1, 0, 1),
            (0, -1, 1),
            (0, 0, -1),
            (0, 0, 0),
            (0, 65536, 1),
            (65536, 0, 1),
        ] {
            let inspect = format!(
                "i64.const {offset} i32.const {ptr} i32.const {len} call $read i64.const 1"
            );
            let bytes = module(&inspect, "i32.const 0", "");
            assert!(
                matches!(
                    prepare(&bytes, INSPECT, 10_000, BUDGET).unwrap().run(
                        &file,
                        INSPECT_SPAN + 1,
                        &mut Vec::new()
                    ),
                    Err(RunError::Failure(_))
                ),
                "read at {offset} into {ptr} for {len} bytes"
            );
        }
    }

    #[test]
    fn charges_read_write_and_call_budgets_independently() {
        let bytes = module("i64.const 1", COPY, "");
        let source = input(b"abc");
        let file = File::open(source.path()).unwrap();
        for budget in [
            ImportBudget {
                read_bytes: 2,
                ..BUDGET
            },
            ImportBudget {
                write_bytes: 2,
                ..BUDGET
            },
            ImportBudget { calls: 1, ..BUDGET },
        ] {
            assert!(matches!(
                prepare(&bytes, expand(b"abc", 3), 10_000, budget)
                    .unwrap()
                    .run(&file, 3, &mut Vec::new()),
                Err(RunError::Resource)
            ));
        }
    }

    #[test]
    fn fuel_and_memory_growth_are_resource_errors() {
        let source = input(b"a");
        let file = File::open(source.path()).unwrap();
        for inspect in [
            "loop br 0 end i64.const 1",
            "i32.const 1 memory.grow drop i64.const 1",
        ] {
            let bytes = module(inspect, "i32.const 0", "");
            assert!(matches!(
                prepare(&bytes, INSPECT, 1000, BUDGET)
                    .unwrap()
                    .run(&file, 1, &mut Vec::new()),
                Err(RunError::Resource)
            ));
        }
    }
}

#[cfg(test)]
mod guest_tests;
