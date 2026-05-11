//! Demo WASM plugin — injects `X-Demo-Wasm-Plugin: hello-from-wasm`
//! into every outbound request.
//!
//! Build:
//! ```sh
//! cargo build --target wasm32-unknown-unknown -p nanogateway-plugin-wasm-example
//! # → target/wasm32-unknown-unknown/debug/nanogateway_plugin_wasm_example.wasm
//! ```
//!
//! Linear memory layout for this demo: the first 4 KB are a scratch
//! region the host writes the request path into; the next 64 B hold the
//! static header strings. No heap, no allocator — purpose-built for the
//! demo, not a general plugin SDK pattern.

#![no_std]
#![allow(unsafe_code)]

// Host import: `nanogateway.add_header(name_ptr, name_len, value_ptr,
// value_len)`. Defined by the gateway's `nanogateway-plugin-wasm`
// loader.
#[link(wasm_import_module = "nanogateway")]
unsafe extern "C" {
    fn add_header(name_ptr: u32, name_len: u32, value_ptr: u32, value_len: u32);
}

/// Static scratch region the host writes the request path into. 4 KB is
/// plenty for an LLM-gateway URL.
static mut SCRATCH: [u8; 4096] = [0; 4096];

/// Static header strings the guest hands back to the host via
/// `add_header`. Lives in `.rodata`; their addresses are stable for the
/// lifetime of the module.
static HEADER_NAME: &[u8] = b"x-demo-wasm-plugin";
static HEADER_VALUE: &[u8] = b"hello-from-wasm";

/// Host-callable allocator that just returns a pointer into the static
/// scratch region. `size` is ignored beyond the bounds check — the host
/// only ever writes the path here, which fits comfortably under 4 KB.
#[unsafe(no_mangle)]
pub extern "C" fn alloc(_size: u32) -> u32 {
    let scratch_ptr = &raw const SCRATCH as *const u8;
    scratch_ptr as u32
}

/// Called by the host once per request. Receives the request path as
/// (ptr, len) into our linear memory. Returns 0 to continue (allow), 1
/// to reject with 403.
#[unsafe(no_mangle)]
pub extern "C" fn on_request(_path_ptr: u32, _path_len: u32) -> i32 {
    unsafe {
        add_header(
            HEADER_NAME.as_ptr() as u32,
            HEADER_NAME.len() as u32,
            HEADER_VALUE.as_ptr() as u32,
            HEADER_VALUE.len() as u32,
        );
    }
    0 // continue
}

#[panic_handler]
fn panic_handler(_info: &core::panic::PanicInfo) -> ! {
    core::arch::wasm32::unreachable()
}
