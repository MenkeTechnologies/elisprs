//! Fuzz the reader.
//!
//! Needs no Emacs: the property under test is that arbitrary text either reads
//! to forms or produces an error, and never panics, hangs or overflows the
//! stack. The differential fuzzer (`scripts/fuzz_parity.sh`) only feeds elisprs
//! text a grammar produced, so it never sees a lone `?`, a truncated `#[`, an
//! unterminated `#1=` label, or thousands of nested parentheses.
//!
//! Run under cargo-fuzz:
//!   cargo +nightly fuzz run read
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
        let _ = elisprs::read_forms(&src);
    });
});
