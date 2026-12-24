//! Fuzz read + macro-expand + lower, without running anything.
//!
//! Reaches the compiler's special-form handlers and the macro expander
//! (`pcase`, `cl-loop`, backquote, `setf` places, lambda lists) on shapes a
//! program would never contain: wrong arity, improper lists, non-symbol
//! binders, circular quoted data.
//!
//! Run under cargo-fuzz:
//!   cargo +nightly fuzz run compile
#![no_main]
#![allow(non_upper_case_globals)]

use libfuzzer_sys::fuzz_target;

#[allow(dead_code)]
#[path = "shared.rs"]
mod shared;

fuzz_target!(|data: &[u8]| {
    let Some(src) = shared::source(data) else {
        return;
    };
    let src = src.to_string();
    shared::on_interp_stack(move || {
        let _ = elisprs::compile_str(&src);
    });
});
