//! Demo dynamic plugin — injects `X-Demo-Dyn-Plugin` into every outbound
//! request. Built as a `cdylib` the gateway loads at runtime.
//!
//! Uses `abi_stable`'s `#[export_root_module]` so the gateway picks up
//! a typed, layout-hash-validated prefix type rather than a hand-rolled
//! C function pointer table.

use abi_stable::export_root_module;
use abi_stable::prefix_type::PrefixTypeTrait;
use abi_stable::sabi_extern_fn;
use abi_stable::sabi_types::RMut;
use abi_stable::std_types::{RSlice, RStr};
use nanogateway_plugin_dyn::{DECISION_CONTINUE, DynPluginMod, DynPluginRef, DynRequestContext};

#[export_root_module]
pub fn get_module() -> DynPluginRef {
    DynPluginMod {
        id: RStr::from_str("demo.dyn.greeting"),
        on_request,
    }
    .leak_into_prefix()
}

/// `sabi_extern_fn` widens this to `extern "C"` while wrapping the body
/// in `extern_fn_panic_handling!`, so a panic inside the guest doesn't
/// escape across the FFI boundary uncaught.
#[sabi_extern_fn]
fn on_request(ctx: RMut<'_, DynRequestContext>) -> i32 {
    let ctx = ctx.into_mut();
    let name: &[u8] = b"x-demo-dyn-plugin";
    let value: &[u8] = b"hello-from-cdylib";
    (ctx.add_header)(RSlice::from_slice(name), RSlice::from_slice(value), ctx.headers);
    DECISION_CONTINUE
}
