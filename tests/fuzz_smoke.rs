//! Stable-Rust smoke test for the cargo-fuzz targets.
//!
//! cargo-fuzz needs nightly. These tests replay each target's logic on its
//! committed seed corpus under stable, so a regression in the fuzz scaffolding —
//! a seed that stopped reading, a target that no longer builds against the
//! library's API — is caught by `cargo test` rather than the next time somebody
//! runs the fuzzer.
//!
//! The assertion is only that the call does not panic. What a given input reads
//! or compiles to is not constrained here; that is what the differential suites
//! are for.
//!
//! When adding a target under `fuzz/fuzz_targets/`, add its
//! `<target>_corpus_does_not_panic` test here. A target is a `[[bin]]` in
//! `fuzz/Cargo.toml`; `shared.rs` is not one, and is included below for the
//! input decoder the `eval` seeds need.

use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;

#[allow(dead_code, non_upper_case_globals)]
#[path = "../fuzz/fuzz_targets/shared.rs"]
mod shared;

fn corpus(target: &str) -> Vec<(PathBuf, Vec<u8>)> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("fuzz")
        .join("corpus")
        .join(target);
    let mut entries: Vec<(PathBuf, Vec<u8>)> = fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .map(|p| {
            let bytes = fs::read(&p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()));
            (p, bytes)
        })
        .collect();
    entries.sort();
    assert!(
        !entries.is_empty(),
        "fuzz/corpus/{target} must have seed files"
    );
    entries
}

/// Run `f` over every seed on one interpreter thread and report every input that
/// panicked, rather than dying on the first one.
fn no_panics(target: &'static str, f: fn(&[u8])) {
    let panicked = elisprs::with_interpreter_stack(move || {
        let mut panicked = Vec::new();
        for (path, bytes) in corpus(target) {
            elisprs::reset_host();
            if catch_unwind(AssertUnwindSafe(|| f(&bytes))).is_err() {
                panicked.push(path);
            }
        }
        panicked
    });
    assert!(
        panicked.is_empty(),
        "{} seed(s) panicked: {:?}",
        panicked.len(),
        panicked
    );
}

fn read(bytes: &[u8]) {
    if let Some(src) = shared::source(bytes) {
        let _ = elisprs::read_forms(src);
    }
}

fn compile(bytes: &[u8]) {
    if let Some(src) = shared::source(bytes) {
        let _ = elisprs::compile_str(src);
    }
}

fn eval(bytes: &[u8]) {
    let _ = elisprs::eval_str(&shared::program(bytes));
}

#[test]
fn read_corpus_does_not_panic() {
    no_panics("read", read);
}

#[test]
fn compile_corpus_does_not_panic() {
    no_panics("compile", compile);
}

#[test]
fn eval_corpus_does_not_panic() {
    no_panics("eval", eval);
}

/// The eval seeds are only worth having if the decoder turns them into programs
/// the reader accepts: a skeleton that stopped parsing would make the target
/// spend every execution on a read error and reach no builtin.
#[test]
fn every_skeleton_reads() {
    let bad = elisprs::with_interpreter_stack(|| {
        let mut bad = Vec::new();
        for (i, skeleton) in shared::SKELETONS.iter().enumerate() {
            // Two bytes per fragment header, a short payload per slot.
            let data = [i as u8, 6, b'1', b'2', b'a', b'b', b'c', b'd'];
            let src = shared::program(&data);
            elisprs::reset_host();
            if elisprs::read_forms(&src).is_err() {
                bad.push(*skeleton);
            }
        }
        bad
    });
    assert!(bad.is_empty(), "skeletons that do not read: {bad:?}");
}
