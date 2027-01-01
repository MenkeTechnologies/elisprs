//! The rkyv script cache must restore a heap image that behaves like the heap it
//! replaced.
//!
//! A cache hit skips the prelude and re-imports a serialized heap instead. The
//! image records symbols by name, and it used to re-intern *every* one of them
//! into the global obarray on import — including the uninterned ones (a lambda
//! parameter, a `let` binding inside a macro). The prelude binds a local named
//! `exp`, so a warm cache rebound the global `exp` to that copy, which has no
//! function cell:
//!
//! ```text
//! $ elisp script.el     # cold: 0.36787944117144233
//! $ elisp script.el     # warm: Symbol's function definition is void: exp
//! ```
//!
//! Only a symbol the obarray actually maps to *itself* may claim its name back on
//! import (`SerObj::Symbol::interned`). The bug was invisible to a chunk that
//! baked in the builtin's handle at compile time and only bit code that resolved
//! the name at *runtime* — `(eval (read "..."))`, `intern`, `symbol-function` on a
//! read symbol — which is why the fuzz harness found it and the unit tests did not.

use std::process::Command;

/// Run the built `elisp` binary on a script, twice: once cold, once warm.
/// Returns `(cold_stdout, warm_stdout)`.
fn run_cold_then_warm(tag: &str, script: &str) -> (String, String) {
    let exe = env!("CARGO_BIN_EXE_elisp");
    // Per-test directory: the tests run in parallel and each needs its own HOME
    // (and therefore its own cache shard).
    let dir = std::env::temp_dir().join(format!("elisprs-cache-{}-{}", tag, std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("script.el");
    std::fs::write(&path, script).expect("write script");

    // Isolate HOME so the test uses its own `~/.elisprs/scripts.rkyv` and never
    // reads or clobbers the developer's cache.
    let run = || -> String {
        let out = Command::new(exe)
            .arg(&path)
            .env("HOME", &dir)
            .output()
            .expect("run elisp");
        assert!(
            out.status.success(),
            "elisp failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let cold = run();
    let warm = run();
    let _ = std::fs::remove_dir_all(&dir);
    (cold, warm)
}

/// A builtin whose name the prelude also uses as a local variable must still be
/// the global function binding after a cache hit.
#[test]
fn warm_cache_does_not_shadow_a_builtin_with_an_uninterned_prelude_local() {
    // `exp` is the case that broke: the prelude binds a local of that name.
    // Resolving it through the *reader* is what exposes the shadowing — a
    // compiled `(exp -1.0)` bakes in the handle and would pass either way.
    let script = r#"
(princ (format "%S %S %S\n"
               (eval (car (read-from-string "(exp -1.0)")) t)
               (eq (car (read-from-string "exp")) 'exp)
               (fboundp (car (read-from-string "exp")))))
"#;
    let (cold, warm) = run_cold_then_warm("shadow", script);
    assert_eq!(cold, "0.36787944117144233 t t\n", "cold run");
    assert_eq!(
        warm, cold,
        "a warm cache hit must behave exactly like a cold run"
    );
}

/// The heap image round-trips the *values* the prelude defined, too — the
/// interning fix must not drop the symbols that legitimately own their names.
#[test]
fn warm_cache_preserves_prelude_definitions() {
    let script = r#"
(princ (format "%S %S %S\n"
               (funcall (car (read-from-string "seq-uniq")) (list 1 1 2))
               (eval (car (read-from-string "(cl-evenp 4)")) t)
               (eval (car (read-from-string "most-positive-fixnum")) t)))
"#;
    let (cold, warm) = run_cold_then_warm("prelude", script);
    assert_eq!(cold, "(1 2) t 2305843009213693951\n", "cold run");
    assert_eq!(warm, cold, "warm cache diverged from cold");
}

/// A cache hit replays the file's chunks onto the restored image, so the image has
/// to be the heap as it stood BEFORE the file ran. Exporting the *post-run* heap
/// double-applied every effect the file had:
///
///   - `make-variable-buffer-local` left `buffer_local_auto` set, so replaying the
///     file's own `(defvar bl-y nil)` created a buffer-local binding the cold run
///     never had, and `local-variable-p` answered t instead of nil;
///   - a prelude object the file mutated came back already mutated — the
///     symbol-plist table returned the previous run's entries and the replay
///     appended to them again.
#[test]
fn warm_cache_does_not_double_apply_the_files_own_effects() {
    let script = r#"
(defvar bl-y nil)
(make-variable-buffer-local 'bl-y)
(put 'pg 'custom-group '(one))
(princ (format "%S %S %S\n"
               (local-variable-p 'bl-y)
               (local-variable-if-set-p 'bl-y)
               (get 'pg 'custom-group)))
"#;
    let (cold, warm) = run_cold_then_warm("effects", script);
    assert_eq!(cold, "nil t (one)\n", "cold run");
    assert_eq!(warm, cold, "a warm cache re-applied the file's own effects");
}

/// The OClosure side table and a closure's captured environment are built when the
/// PRELUDE runs — which a cache hit skips — so both must ride in the image. Without
/// the table every prelude OClosure came back a plain closure
/// (`oclosure--copy: "not an OClosure"`); without the captured env its accessors
/// signalled `void-variable index`.
#[test]
fn warm_cache_restores_oclosures_and_captured_environments() {
    let script = r#"
(oclosure-define oc-pt x y)
(let ((o (oclosure-lambda (oc-pt (x 3) (y 4)) () (+ x y))))
  (princ (format "%S %S %S\n" (funcall o) (oc-pt--x o) (oclosure-type o))))
"#;
    let (cold, warm) = run_cold_then_warm("oclosure", script);
    assert_eq!(cold, "7 3 oc-pt\n", "cold run");
    assert_eq!(
        warm, cold,
        "warm cache lost the OClosure metadata or its captures"
    );
}

/// A closure's *printable source* — its arglist as written and its body forms —
/// has to survive the image too. `SerObj::Closure` carried the compiled body
/// chunk, the params and the captured env, but not `ClosureSrc`, and the
/// importer rebuilt every closure with `ClosureSrc::default()`. The closure
/// still ran, so nothing errored; it just printed as `#[nil () ...]`:
///
/// ```text
/// $ emacs --batch -l script.el     # ground truth (GNU Emacs 30.2)
/// #[(x) ((* x 2)) (t)]
/// $ elisp script.el                # cold
/// #[(x) ((* x 2)) (t)]
/// $ elisp script.el                # warm — source gone
/// #[nil () (t)]
/// ```
///
/// A silent wrong answer on the *default* path from the second run onward, and
/// identically on `--aot-exe` (same importer). Emacs prints the arglist and body
/// for an interpreted closure, so the cold run is the correct answer and the warm
/// run must equal it.
#[test]
fn warm_cache_preserves_closure_printed_source() {
    let script = r#";;; -*- lexical-binding: t -*-
(princ (prin1-to-string (lambda (x) (* x 2))))
(terpri)
(let ((n 5)) (princ (prin1-to-string (lambda () n))))
(terpri)
(defun keeps-src (a &optional b) (list a b))
(princ (prin1-to-string (symbol-function 'keeps-src)))
(terpri)
"#;
    let (cold, warm) = run_cold_then_warm("closure-src", script);
    // Byte-for-byte what `emacs --batch -l` prints for this script.
    assert_eq!(
        cold, "#[(x) ((* x 2)) (t)]\n#[nil (n) ((n . 5))]\n#[(a &optional b) ((list a b)) (t)]\n",
        "cold run must match Emacs"
    );
    assert_eq!(
        warm, cold,
        "warm cache lost the closures' printed source (arglist/body)"
    );
}

/// The initial buffer's syntax table is buffer-local, so the heap image does not
/// carry it — and a cache hit, which skips the prelude, used to leave the buffer
/// on `standard-syntax-table`. Every syntax-derived observable followed:
///
/// ```text
/// $ elisp probe.el   # cold: (char-syntax ?.) => 95   (emacs-lisp-mode table)
/// $ elisp probe.el   # warm: (char-syntax ?.) => 46   (standard table)
/// ```
///
/// 95 is what `emacs -Q --batch -l FILE` answers, because it evaluates the file
/// in `*scratch*` under `lisp-interaction-mode`. `scan-sexps` is in the probe
/// because it is the family that made the drift load-bearing: `.` being
/// punctuation instead of a symbol constituent ends a sexp early.
#[test]
fn warm_cache_keeps_the_initial_buffers_syntax_table() {
    let script = r#"
(insert "foo.bar ;c")
(princ (format "%s %s %s %s\n"
               (char-syntax ?.) (char-syntax ?\;)
               (scan-sexps 1 1) (eq (syntax-table) (standard-syntax-table))))
"#;
    let (cold, warm) = run_cold_then_warm("syntax-table", script);
    assert_eq!(cold, "95 60 8 nil\n", "cold run");
    assert_eq!(warm, cold, "a warm cache must not change the syntax table");
}

/// Round 19 baked *subr values* into the prelude's chunks: inside the prelude, a
/// call to one of the primitives Emacs's byte compiler open-codes loads the subr
/// itself rather than the symbol, so `advice-add` on that symbol cannot reach the
/// advice machinery's own internals. Those constants ride the heap image, so the
/// behaviour has to survive a cache hit — a warm run skips the prelude entirely
/// and never re-lowers a single one of those calls.
///
/// `cdr` and `nth` are in the probe as the negative control: advice on `car` must
/// not reach them, cold or warm. Matches `emacs -Q --batch -l` exactly.
#[test]
fn warm_cache_keeps_advice_working_on_an_open_coded_subr() {
    let script = r#"
(advice-add 'car :filter-return #'1+)
(princ (format "%S %S %S\n" (car '(1 2)) (cdr '(1 2)) (nth 0 '(5 6))))
(advice-remove 'car #'1+)
(princ (format "%S\n" (car '(1 2))))
"#;
    let (cold, warm) = run_cold_then_warm("advice-subr", script);
    assert_eq!(cold, "2 (2) 5\n1\n", "cold run");
    assert_eq!(warm, cold, "a warm cache must not change advice on a subr");
}

/// ERT's own two round-19 behaviours cross the same boundary: `ert-run-tests-batch`
/// is a prelude `defun`, so a cache hit restores it from the image instead of
/// re-compiling it. Tests must still run in *name* order (`aaa-a` before `zzz-b`)
/// and each body inside `with-temp-buffer` — where `(char-syntax ?.)` is 46,
/// against 95 at top level in `*scratch*`.
///
/// Measured identical under `emacs -Q --batch -l`.
#[test]
fn warm_cache_keeps_ert_ordering_and_its_temp_buffer() {
    let script = r#"
(princ (format "top %S %S\n" (buffer-name) (char-syntax ?.)))
(ert-deftest zzz-b () (princ (format "zzz-b %S %S\n" (buffer-name) (char-syntax ?.))))
(ert-deftest aaa-a () (princ "aaa-a\n"))
(ert-run-tests-batch)
"#;
    let (cold, warm) = run_cold_then_warm("ert-order", script);
    assert_eq!(
        cold, "top \"*scratch*\" 95\naaa-a\nzzz-b \" *temp*\" 46\n",
        "cold run"
    );
    assert_eq!(
        warm, cold,
        "a warm cache must not change ERT's ordering or buffer"
    );
}

/// The introspection function cells of the compiler intrinsics live in a side
/// table on the host, not in the arena — so the heap image alone does not carry
/// them, and a cache hit (which skips the prelude that registers them) used to
/// come back with none:
///
/// ```text
/// $ elisp script.el     # cold: (t t (macro . #[(cond &rest body) …]))
/// $ elisp script.el     # warm: (nil t nil)
/// ```
///
/// `Entry::introspection_cells` (shard format v8) now carries it, so `fboundp`
/// and `symbol-function` answer the same on both runs. `macrop` was already
/// right on both — it reads a name table, not the cell — which is why the split
/// showed up as an *inconsistency* between two answers about the same symbol.
///
/// The special forms are covered too, from the other direction: their cells are
/// installed by `builtins::install`, which runs on every startup, so they must be
/// present on a warm run without the image having to carry them.
#[test]
fn warm_cache_keeps_the_introspection_function_cells() {
    let script = r#"
(princ (format "%S %S %S %S %S\n"
               (fboundp 'when) (macrop 'when) (consp (symbol-function 'when))
               (fboundp 'if) (subr-name (symbol-function 'if))))
"#;
    let (cold, warm) = run_cold_then_warm("introspection-cells", script);
    assert_eq!(cold, "t t t t \"if\"\n", "cold run");
    assert_eq!(
        warm, cold,
        "a warm cache must not lose the intrinsic-macro / special-form cells"
    );
}

/// A cell the prelude installs on a symbol that already existed when
/// `builtins::install` finished must survive a cache hit.
///
/// The image `heap` deliberately starts at `builtin_count`: a builtin object is
/// rebuilt by `install` on every run, and an `Obj::Subr` has a function pointer
/// that `SerObj` cannot represent at all. But the prelude *writes* to symbols
/// below that line — `save-current-buffer`, `save-excursion` and
/// `save-restriction` are installed as special forms and then given a macro
/// function cell by the prelude — and those writes were dropped from the image:
///
/// ```text
/// $ elisp probe.el      # cold: (macrop 'save-current-buffer) => t
/// $ elisp probe.el      # warm: (macrop 'save-current-buffer) => nil
/// ```
///
/// The disagreement was not cosmetic. The macro that lowers those forms was gone
/// on a warm run, so anything compiled *after* the hit — `eval` of a read form,
/// a macro expanding into `with-current-buffer` — failed outright with "special
/// form `save-current-buffer` not yet lowered".
#[test]
fn warm_cache_keeps_the_prelude_cells_on_builtin_symbols() {
    let (cold, warm) = run_cold_then_warm(
        "builtin-cells",
        "(prin1 (mapcar (lambda (s) (and (macrop s) t))\n\
         '(save-current-buffer save-excursion save-restriction interactive)))",
    );
    assert_eq!(cold, warm, "cold and warm disagree");
    // `interactive` is a pure special form (eval.c `Finteractive`) with no
    // prelude macro cell, so it stays non-macro on both runs, as in Emacs 31.1.
    assert_eq!(cold, "(t t t nil)");
}

/// The same gap, at the point where it actually broke a program: a form the
/// compiler lowers by macro-expansion, compiled at *run* time so the cached
/// chunks cannot cover it.
#[test]
fn warm_cache_can_still_compile_a_lowered_special_form() {
    let (cold, warm) = run_cold_then_warm(
        "lowered-special",
        "(prin1 (eval (read \"(with-temp-buffer (insert \\\"ab\\\") (buffer-string))\") t))",
    );
    assert_eq!(cold, warm, "cold and warm disagree");
    assert_eq!(cold, "\"ab\"");
}

/// A symbol the *running program* interns must not be baked into the image.
///
/// The image re-claims the global obarray name of every symbol it carries, and
/// it carried the ones the run created too — so one invocation's data leaked
/// into the next invocation of the same script, with input the script had never
/// seen. The script below interns a name only when its argument says to, and
/// then asks whether that name exists; the second run says no, and so does
/// Emacs. Only symbols interned while READING or COMPILING the file — its
/// literals, whose handles the cached chunks reference — belong in the image.
#[test]
fn warm_cache_does_not_leak_a_symbol_the_run_interned() {
    let exe = env!("CARGO_BIN_EXE_elisp");
    let dir = std::env::temp_dir().join(format!("elisprs-cache-leak-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("script.el");
    // The name is built at run time so it is not a literal of the file: the
    // reader must never see the token `zq-leaked` while reading this source.
    std::fs::write(
        &path,
        "(let ((n (concat \"zq\" \"-leaked\")))\n\
           (when (getenv \"DO_INTERN\") (intern n))\n\
           (prin1 (and (intern-soft n) t)))\n",
    )
    .expect("write script");
    let run = |do_intern: bool| -> String {
        let mut cmd = std::process::Command::new(exe);
        cmd.arg(&path).env("HOME", &dir);
        if do_intern {
            cmd.env("DO_INTERN", "1");
        }
        let out = cmd.output().expect("run elisp");
        assert!(
            out.status.success(),
            "elisp failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    assert_eq!(
        run(true),
        "t",
        "the interning run should find its own symbol"
    );
    assert_eq!(
        run(false),
        "nil",
        "a later run must not inherit the previous run's obarray entry"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Shard format v13: the post-prelude heap is stored ONCE per shard, not once
/// per entry.
///
/// Through v12 every entry carried its own copy. Measured with
/// `ELISPRS_CACHE_DEBUG=1` on `examples/arithmetic.el`: `heap=6694994` against
/// `forms=1208` of actual bytecode, and the shard file grew 6,703,176 →
/// 13,475,288 → 20,424,240 bytes over three unrelated scripts. Since `put`
/// rewrites the whole file, that made every run pay for every script ever
/// cached, and the 64 MiB budget was reached at nine entries.
///
/// The base is `arena[builtin_count, prelude_end)`, which running the prelude is
/// the only thing that produces — so it is the same bytes for every script this
/// binary compiles, which is what makes hoisting it sound. This test pins the
/// consequence that matters: N scripts in one shard cost ONE base, not N.
#[test]
fn the_shard_stores_one_post_prelude_image_for_all_of_its_entries() {
    let exe = env!("CARGO_BIN_EXE_elisp");
    let dir = std::env::temp_dir().join(format!("elisprs-cache-share-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");

    let shard = dir.join(".elisprs/scripts.rkyv");
    let run = |name: &str, body: &str| {
        let p = dir.join(name);
        std::fs::write(&p, body).expect("write script");
        let out = Command::new(exe)
            .arg(&p)
            .env("HOME", &dir)
            .output()
            .expect("run elisp");
        assert!(
            out.status.success(),
            "elisp failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    assert_eq!(run("one.el", "(princ (+ 1 2))"), "3");
    let one = std::fs::metadata(&shard).expect("shard after 1").len();
    for i in 2..=5 {
        assert_eq!(
            run(&format!("s{i}.el"), &format!("(princ (* {i} 10))")),
            format!("{}", i * 10)
        );
    }
    let five = std::fs::metadata(&shard).expect("shard after 5").len();

    // Four more entries must not cost four more heap images. The images measured
    // ~6.6 MB each, so a per-entry image would put `five` above 4x `one`; a
    // shared base puts the growth in the tails, which are tens of kB.
    assert!(
        five < one + one / 4,
        "five entries cost {five} bytes where one cost {one}: the post-prelude \
         image is still being stored per entry"
    );

    // And the entries all still serve: a warm hit on the FIRST script, whose
    // base was written by that run and has since been read by four others.
    assert_eq!(run("one.el", "(princ (+ 1 2))"), "3");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A v12 shard must not be read as v13.
///
/// `Entry` lost `heap` and gained `heap_tail` + `base_fingerprint`, and rkyv
/// reads its archive positionally — so a v12 shard interpreted as v13 is not a
/// partial answer but a wrong one. The guard is `format_version` in the header,
/// checked before any entry is touched; the effect a user sees is one cold
/// compile, silently. This test writes a shard whose bytes are not v13 at all
/// and requires the run to succeed anyway and to replace it.
#[test]
fn a_shard_from_an_older_format_is_rebuilt_rather_than_misread() {
    let exe = env!("CARGO_BIN_EXE_elisp");
    let dir = std::env::temp_dir().join(format!("elisprs-cache-v12-{}", std::process::id()));
    std::fs::create_dir_all(dir.join(".elisprs")).expect("temp dir");
    let shard = dir.join(".elisprs/scripts.rkyv");
    // Not a v13 archive: an old shard, a truncated one and a corrupt one all
    // reach `get` the same way — as bytes that must not be trusted.
    std::fs::write(&shard, vec![0xABu8; 4096]).expect("write shard");

    let p = dir.join("x.el");
    std::fs::write(&p, "(princ (list 'a (member 1 '(0 1))))").expect("write script");
    let run = || {
        let out = Command::new(exe)
            .arg(&p)
            .env("HOME", &dir)
            .output()
            .expect("run elisp");
        assert!(
            out.status.success(),
            "elisp failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    assert_eq!(run(), "(a (1))", "a stale shard must not break the run");
    assert_eq!(run(), "(a (1))", "the rebuilt shard must serve a warm hit");
    assert_ne!(
        std::fs::read(&shard).expect("shard"),
        vec![0xABu8; 4096],
        "the stale shard was left in place"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `emacs-build-time` is a constant of the BUILD, not of the run.
///
/// `lisp/version.el` says `(defconst emacs-build-time (if emacs-build-system
/// (current-time)))`, and that `current-time` is evaluated while the binary is
/// being dumped — so one Emacs answers the same list forever:
///
/// ```text
///   $ for i in 1 2 3; do emacs -Q --batch --eval '(prin1 emacs-build-time)'; done
///   (27285 4897 897505 0)(27285 4897 897505 0)(27285 4897 897505 0)
/// ```
///
/// elisprs has no dump step and called `current-time` when the prelude ran, so
/// every invocation answered differently — and a cache hit, which does not run
/// the prelude, replayed whichever value the compiling run happened to see. It
/// now comes from the executable's mtime (`--build-time--`), which is the same
/// fixed point.
///
/// This lives beside the cache tests because it is also what makes the shared
/// post-prelude image possible: a value that differs per process cannot go in an
/// image that every entry replays.
#[test]
fn emacs_build_time_is_fixed_for_the_binary_and_survives_a_cache_hit() {
    let script = "(prin1 emacs-build-time)";
    let (cold, warm) = run_cold_then_warm("build-time", script);
    assert_eq!(warm, cold, "a cache hit replayed a different build time");
    // A second *cold* process (its own HOME, so its own empty shard) must agree
    // too — that is the property `current-time` did not have.
    let (cold2, _) = run_cold_then_warm("build-time2", script);
    assert_eq!(
        cold2, cold,
        "two runs of one binary disagree on emacs-build-time"
    );
    assert!(
        cold.starts_with('(') && cold.matches(' ').count() == 3,
        "expected a `current-time' 4-list, got {cold}"
    );
}

/// A symbol the RUNNING program interned and the COMPILER then referenced has to
/// come back interned, or the chunk and the replay resolve the same name to two
/// different objects.
///
/// `compile_interned` decides which symbols the image re-claims their name for,
/// and it was recorded only where `intern` ALLOCATES. That made membership turn
/// on which phase reached a name first rather than on whether a chunk baked in
/// its handle. `gv`'s function-setter fallback hits the losing order every time:
/// `(defalias (gv-setter 'bx) …)` interns `(setf bx)` while the program runs,
/// one form before the compiler lowers `(setf (bx …) …)` to a call through that
/// symbol's handle.
///
/// So the image restored the symbol with no obarray entry and no function cell,
/// the warm run's own `gv-setter` call interned a SECOND symbol and gave that one
/// the definition, and the chunk went on calling the first:
///
/// ```text
/// $ elisp setter.el     # cold: 7
/// $ elisp setter.el     # warm: (void-function (setf bx))
/// ```
///
/// Every `(setf FN)` setter reached the cache through that path — `gv`'s
/// fallback, and so every `cl-defstruct` and `oclosure` mutable slot with it.
#[test]
fn warm_cache_keeps_a_setter_symbol_the_run_interned_and_the_compiler_used() {
    let script = r#"
(defvar box (list 0))
(defun bx (o) (car o))
(defalias (gv-setter 'bx) (lambda (v o) (setcar o v) v))
(setf (bx box) 7)
(princ (format "%S %S\n"
               (car box)
               (eq (gv-setter 'bx) (intern-soft "(setf bx)"))))
"#;
    let (cold, warm) = run_cold_then_warm("setter-sym", script);
    assert_eq!(cold, "7 t\n", "cold run");
    assert_eq!(warm, cold, "a cache hit lost the (setf bx) setter");
}

/// `default-directory` and the other always-local slots live in the buffer
/// structs, not the arena. A hit skips the prelude that fills them, so the
/// initial buffer used to start without a working directory and every
/// file-name function signalled `(wrong-type-argument arrayp nil)` warm.
#[test]
fn warm_cache_keeps_default_directory_and_the_always_local_slots() {
    let script = r#"
(princ (format "%S %S %S %S\n"
               (stringp default-directory)
               (file-name-absolute-p (expand-file-name "a"))
               (local-variable-p 'default-directory)
               (local-variable-p 'major-mode)))
"#;
    let (cold, warm) = run_cold_then_warm("alwayslocal", script);
    assert_eq!(cold, "t t t t\n", "cold run");
    assert_eq!(warm, cold, "a warm cache hit must behave like a cold run");
}

/// An abbrev table is an obarray, and the image must carry it: `emacs-lisp-mode`
/// signaled `(wrong-type-argument obarrayp ...)` on a warm run.
#[test]
fn warm_cache_keeps_the_preludes_obarrays() {
    let script = r#"
(with-temp-buffer
  (emacs-lisp-mode)
  (insert "(defun f (x)\n(car x))")
  (indent-region (point-min) (point-max))
  (princ (format "%S %S" (buffer-string) (abbrev-table-p local-abbrev-table))))
"#;
    let (cold, warm) = run_cold_then_warm("obarrays", script);
    assert_eq!(cold, "\"(defun f (x)\n  (car x))\" t", "cold run");
    assert_eq!(warm, cold, "warm cache diverged from cold");
}
