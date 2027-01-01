//! How a batch run ends: its exit status, the message of an uncaught error, and
//! `kill-emacs-hook`. Expectations are from GNU Emacs 31.1 (`emacs --script`);
//! the `error: ` before the message is this program's own.

use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

fn run(src: &str) -> Output {
    static COUNT: AtomicUsize = AtomicUsize::new(0);
    let n = COUNT.fetch_add(1, Ordering::Relaxed);
    let file = std::env::temp_dir().join(format!("elisprs-exit-{}-{n}.el", std::process::id()));
    std::fs::write(&file, src).expect("write the script");
    let out = Command::new(env!("CARGO_BIN_EXE_elisp"))
        .arg("--script")
        .arg(&file)
        .output()
        .expect("run elisp");
    let _ = std::fs::remove_file(&file);
    out
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// `(kill-emacs -1)`, so 255.
#[test]
fn an_uncaught_error_exits_255() {
    let out = run("(princ \"out\") (car 5)");
    assert_eq!(out.status.code(), Some(255));
    assert_eq!(out.stdout, b"out");
    assert_eq!(stderr(&out), "error: Wrong type argument: listp, 5\n");
}

/// The message is made from the error's data, not from its printed form.
#[test]
fn an_uncaught_error_keeps_its_data() {
    let out = run("(define-error 'my-e \"My error\") (signal 'my-e (list \"a\" 2))");
    assert_eq!(stderr(&out), "error: My error: \"a\", 2\n");
    let out = run("(throw 'a 1)");
    assert_eq!(stderr(&out), "error: No catch for tag: a, 1\n");
}

/// The hook runs at the end of the script and after an uncaught error.
#[test]
fn kill_emacs_hook_runs_at_exit() {
    let hook = "(add-hook 'kill-emacs-hook (lambda () (princ \"bye\")))";
    let out = run(hook);
    assert_eq!((out.status.code(), &*out.stdout), (Some(0), &b"bye"[..]));
    let out = run(&format!("{hook} (error \"no\")"));
    assert_eq!((out.status.code(), &*out.stdout), (Some(255), &b"bye"[..]));
}

/// `message` writes a raw byte as itself, `princ` in the two-byte internal form.
#[test]
fn raw_bytes_reach_the_standard_streams() {
    let out = run("(princ \"a\\377\") (message \"b\\376\")");
    assert_eq!(out.stdout, b"a\xc1\xbf");
    assert_eq!(out.stderr, b"\nb\xfe\n");
}
