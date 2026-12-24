//! Fuzz the runtime: build an elisp program from the input and run it.
//!
//! The read and compile targets stop before anything executes, so nothing they
//! reach can find a panic in a *builtin* — and the builtins are where the
//! crashes are: `format`'s width, `substring`'s bounds, a regexp, a numeric
//! conversion. `shared::program` turns the bytes into fixed call skeletons with
//! the bytes as their arguments, so almost every input reaches the VM.
//!
//! Run under cargo-fuzz:
//!   cargo +nightly fuzz run eval
#![no_main]
#![allow(non_upper_case_globals)]

use libfuzzer_sys::fuzz_target;

#[allow(dead_code)]
#[path = "shared.rs"]
mod shared;

fuzz_target!(|data: &[u8]| {
    if data.len() > shared::MAX_INPUT {
        return;
    }
    let src = shared::program(data);
    shared::on_interp_stack(move || {
        let _ = elisprs::eval_str(&src);
    });
});
