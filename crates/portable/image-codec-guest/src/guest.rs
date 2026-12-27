use std::io::{self, Write};

use berth_image_codec::{
    CodecError, ReadAt,
    abi_v1::{self, INVALID_ARGUMENT},
    expand_qcow2, inspect,
};

use super::transfer::{emit_chunk, read_chunks};

// SAFETY: these imports use the reserved ABI v1 signatures and borrow guest buffers synchronously.
#[link(wasm_import_module = "berth_image_v1")]
#[allow(unsafe_code)]
unsafe extern "C" {
    #[link_name = "read_at"]
    fn host_read_at(offset: u64, ptr: *mut u8, len: u32);
    #[link_name = "emit"]
    fn host_emit(ptr: *const u8, len: u32);
}

struct Input(u64);

impl ReadAt for Input {
    fn len(&self) -> u64 {
        self.0
    }

    fn read_exact_at(&self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        read_chunks(self.0, offset, bytes, |offset, chunk| {
            let len = u32::try_from(chunk.len()).expect("bounded transfer");
            // SAFETY: the import fills this exact live slice during the call or traps.
            #[allow(unsafe_code)]
            unsafe {
                host_read_at(offset, chunk.as_mut_ptr(), len);
            }
        })
    }
}

struct Output;

impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        Ok(emit_chunk(bytes, |chunk| {
            let len = u32::try_from(chunk.len()).expect("bounded transfer");
            // SAFETY: the import reads this exact live slice during the call or traps.
            #[allow(unsafe_code)]
            unsafe {
                host_emit(chunk.as_ptr(), len);
            }
        }))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn status(error: &CodecError) -> i32 {
    match abi_v1::refusal(error) {
        Some(code) => code,
        None => core::arch::wasm32::unreachable(),
    }
}

// SAFETY: this symbol is reserved by ABI v1 and is the only inspection export.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn inspect_v1(format: i32, input_len: u64) -> i64 {
    let Some(format) = abi_v1::format(format) else {
        return i64::from(INVALID_ARGUMENT);
    };
    if input_len > i64::MAX as u64 {
        return i64::from(INVALID_ARGUMENT);
    }
    match inspect(&Input(input_len), format) {
        Ok(size) => i64::try_from(size).expect("bounded virtual size"),
        Err(error) => i64::from(status(&error)),
    }
}

// SAFETY: this symbol is reserved by ABI v1 and is the only expansion export.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn expand_qcow2_v1(input_len: u64, expected_raw_len: u64) -> i32 {
    if input_len > i64::MAX as u64 || !abi_v1::valid_virtual_size(expected_raw_len) {
        return INVALID_ARGUMENT;
    }
    match expand_qcow2(&Input(input_len), Some(expected_raw_len), &mut Output) {
        Ok(()) => 0,
        Err(error) => status(&error),
    }
}
