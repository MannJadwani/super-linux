mod kernel;
mod protocol;
mod shell;
mod symbols;

use kernel::KERNEL;
use protocol::{dispatch, response};

pub fn dispatch_json(input: &str) -> String {
    let result = serde_json::from_str(input)
        .map_err(|e| e.to_string())
        .and_then(|request| {
            let mut kernel = KERNEL
                .get_or_init(Default::default)
                .lock()
                .map_err(|_| "kernel lock poisoned")?;
            dispatch(&mut kernel, &request)
        });
    response(result).to_string()
}

#[no_mangle]
pub extern "C" fn super_alloc(len: usize) -> *mut u8 {
    Box::into_raw(vec![0u8; len].into_boxed_slice()).cast()
}

/// # Safety
/// Pass a live buffer returned by super_alloc or super_dispatch, with its exact length, once.
#[no_mangle]
pub unsafe extern "C" fn super_free(ptr: *mut u8, len: usize) {
    if !ptr.is_null() {
        unsafe { drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, len))) }
    }
}

/// # Safety
/// The input must be readable for len bytes until return. Caller owns both buffers.
/// On wasm32 the high 32 bits are the output pointer, the low 32 bits its length.
#[no_mangle]
pub unsafe extern "C" fn super_dispatch(ptr: *const u8, len: usize) -> u64 {
    let bytes = if ptr.is_null() {
        &[][..]
    } else {
        unsafe { std::slice::from_raw_parts(ptr, len) }
    };
    let output = match std::str::from_utf8(bytes) {
        Ok(input) => dispatch_json(input),
        Err(_) => response(Err("invalid UTF-8".into())).to_string(),
    }
    .into_bytes()
    .into_boxed_slice();
    let len = output.len();
    let ptr = Box::into_raw(output).cast::<u8>();
    ((ptr as u64) << 32) | len as u64
}

#[cfg(test)]
mod tests;
