//! Round 53: error data objects, generator.el, malformed `let` bindings,
//! `cl-macrolet` environments, and assorted primitives.
//!
//! Every expectation below is GNU Emacs 31.1 evaluating the same form under
//! `emacs -Q --batch -l FILE` (lexical binding, after `(require 'cl-lib)`,
//! `(require 'generator)` and the `zz-mac` macro in [`PRELUDE`]), printed
//! with `%S`.

use elisprs::{eval_str, print, reset_host};

/// Top-level forms evaluated before each case, as in the oracle file.
const PRELUDE: &str = "(require 'generator) (defmacro zz-mac (x) (list 'foo x))";

fn check(cases: &[(&str, &str)]) {
    for (form, want) in cases {
        reset_host();
        let v = eval_str(&format!("{PRELUDE} {form}")).expect("eval failed");
        assert_eq!(print(&v, true), *want, "{form}");
    }
}

/// A type error's data is the offending object itself, not a re-read of its
/// printed form, so `print-length` in effect at the signal does not truncate
/// it and `eq` still holds.
#[test]
fn error_data_carries_the_signalled_object() {
    check(&[
        (
            r#"(condition-case e (let ((print-length 0)) (car (record 'fzr 1))) (error e))"#,
            r#"(wrong-type-argument listp #s(fzr 1))"#,
        ),
        (
            r#"(condition-case e (let ((print-length 0)) (car [1 2])) (error e))"#,
            r#"(wrong-type-argument listp [1 2])"#,
        ),
        (
            r#"(let ((s (list 1 2))) (condition-case e (aref s 0) (error (eq (nth 2 e) s))))"#,
            r#"t"#,
        ),
        (
            r#"(condition-case e (car (point-marker)) (error (markerp (nth 2 e))))"#,
            r#"t"#,
        ),
    ]);
}

/// `subr-arity` takes the subr object and reports `unevalled` for a special
/// form; subr.el's `primitive-function-p` / `subr-primitive-p` and data.c's
/// `native-comp-function-p`.
#[test]
fn subr_arity_and_primitive_predicates() {
    check(&[
        (
            r#"(list (subr-arity (symbol-function 'if)) (subr-arity (symbol-function 'let)) (subr-arity (symbol-function 'setq)) (subr-arity (symbol-function 'car)) (subr-arity (symbol-function '+)))"#,
            r#"((2 . unevalled) (1 . unevalled) (0 . unevalled) (1 . 1) (0 . many))"#,
        ),
        (
            r#"(condition-case e (subr-arity 'car) (error e))"#,
            r#"(wrong-type-argument subrp car)"#,
        ),
        (
            r#"(list (primitive-function-p (symbol-function 'if)) (primitive-function-p (symbol-function 'car)) (primitive-function-p 'car) (primitive-function-p (lambda () 1)))"#,
            r#"(nil t nil nil)"#,
        ),
        (
            r#"(list (subr-primitive-p (symbol-function 'if)) (subr-primitive-p (symbol-function 'car)) (native-comp-function-p (symbol-function 'car)) (subr-native-elisp-p (symbol-function 'car)) (native-comp-available-p))"#,
            r#"(t t nil nil nil)"#,
        ),
    ]);
}

/// `(atan Y nil)` is the one-argument arc tangent; seq.el's list method of
/// `seq-empty-p` is `null`.
#[test]
fn atan_nil_x_and_seq_empty_p_on_improper_lists() {
    check(&[
        (
            r#"(list (atan 1 nil) (atan 1 1) (atan 1))"#,
            r#"(0.7853981633974483 0.7853981633974483 0.7853981633974483)"#,
        ),
        (
            r#"(list (seq-empty-p '(1 . 2)) (seq-empty-p nil) (seq-empty-p "") (seq-empty-p [1]))"#,
            r#"(nil t t nil)"#,
        ),
    ]);
}

/// files.el `file-size-human-readable` and `file-size-human-readable-iec`.
#[test]
fn file_size_human_readable() {
    check(&[(
        r#"(list (file-size-human-readable 123456789) (file-size-human-readable 1024 'iec) (file-size-human-readable 1500 'si " ") (file-size-human-readable-iec 5000000) (file-size-human-readable 9.97) (file-size-human-readable 0) (file-size-human-readable 2048 nil " " "B"))"#,
        r#"("118M" "1KiB" "1.5 k" "4.8 MiB" "10" "0" "2 kB")"#,
    )]);
}

/// buffer.c `Fkill_buffer`: an unknown name is `nsberror`, a non-string
/// fails `CHECK_STRING`, a dead buffer answers nil.
#[test]
fn kill_buffer_checks_its_argument() {
    check(&[
        (
            r#"(condition-case e (kill-buffer "no-such-buffer-zz") (error e))"#,
            r#"(error "No buffer named no-such-buffer-zz")"#,
        ),
        (
            r#"(condition-case e (kill-buffer 5) (error e))"#,
            r#"(wrong-type-argument stringp 5)"#,
        ),
        (
            r#"(let ((b (generate-new-buffer "zz-killed"))) (kill-buffer b) (kill-buffer b))"#,
            r#"nil"#,
        ),
        (
            r#"(let ((b (generate-new-buffer "zz-named"))) (list (kill-buffer "zz-named") (buffer-live-p b)))"#,
            r#"(t nil)"#,
        ),
    ]);
}

/// eval.c `Flet`/`FletX` signal a malformed binding when they reach it,
/// after earlier inits ran and inside any enclosing `condition-case`.
#[test]
fn let_signals_a_malformed_binding_at_runtime() {
    check(&[
        (
            r#"(condition-case e (let ((x 1 2)) x) (error e))"#,
            r#"(error "`let' bindings can have only one value-form" x 1 2)"#,
        ),
        (
            r#"(condition-case e (let* ((x 1 2)) x) (error e))"#,
            r#"(error "`let' bindings can have only one value-form" x 1 2)"#,
        ),
        (
            r#"(condition-case e (let ((x . 1)) x) (error e))"#,
            r#"(wrong-type-argument listp 1)"#,
        ),
        (
            r#"(condition-case e (let* ((x . 1)) x) (error e))"#,
            r#"(wrong-type-argument listp 1)"#,
        ),
        (
            r#"(condition-case e (let ((x 1 . 2)) x) (error e))"#,
            r#"(error "`let' bindings can have only one value-form" (x 1 . 2))"#,
        ),
        (
            r#"(condition-case e (let (1) 2) (error e))"#,
            r#"(wrong-type-argument listp 1)"#,
        ),
        (
            r#"(condition-case e (let ("a") 2) (error e))"#,
            r#"(wrong-type-argument listp "a")"#,
        ),
        (
            r#"(let ((z 0)) (list (condition-case nil (let ((a (setq z 5)) (b 1 2)) a) (error z))))"#,
            r#"(5)"#,
        ),
        (
            r#"(let ((x 1) y (z 3) (w)) (list x y z w))"#,
            r#"(1 nil 3 nil)"#,
        ),
    ]);
}

/// font-lock.el's MODE branch of `font-lock-add-keywords` and
/// `font-lock-remove-keywords`.
#[test]
fn font_lock_add_keywords_for_a_mode() {
    check(&[
        (
            r#"(progn (font-lock-add-keywords 'zz-mode '(("a" . 1))) (font-lock-add-keywords 'zz-mode '(("b" . 2)) t) (font-lock-remove-keywords 'zz-mode '(("a" . 1))) (list (assq 'zz-mode font-lock-keywords-alist) (assq 'zz-mode font-lock-removed-keywords-alist)))"#,
            r#"((zz-mode ((("b" . 2)) . t)) (zz-mode ("a" . 1)))"#,
        ),
        (
            r#"(progn (font-lock-add-keywords 'zz-mode2 '(("a" . 1))) (font-lock-add-keywords 'zz-mode2 '(("c" . 3)) 'set) (assq 'zz-mode2 font-lock-keywords-alist))"#,
            r#"(zz-mode2 ((("c" . 3)) . set))"#,
        ),
    ]);
}

/// generator.el, bundled verbatim: `iter-defun`, `iter-lambda`, `iter-next`
/// with a sent value, `iter-do`, `iter-yield-from`, unwind cleanups.
#[test]
fn generator_el_is_bundled() {
    check(&[
        (
            r#"(progn (iter-defun zz-gen () (iter-yield 1) (iter-yield 2) 99) (let ((it (zz-gen)) r) (push (iter-next it) r) (push (iter-next it) r) (push (condition-case e (iter-next it) (iter-end-of-sequence e)) r) r))"#,
            r#"((iter-end-of-sequence . 99) 2 1)"#,
        ),
        (
            r#"(progn (iter-defun zz-g2 () (iter-yield (+ 1 (iter-yield 0)))) (let ((it (zz-g2))) (list (iter-next it) (iter-next it 10))))"#,
            r#"(0 11)"#,
        ),
        (
            r#"(progn (iter-defun zz-g3 (n) (let ((i 0)) (while (< i n) (iter-yield (* i i)) (setq i (1+ i))))) (list (let (r) (iter-do (x (zz-g3 4)) (push x r)) (nreverse r)) (cl-loop for x iter-by (zz-g3 3) collect x)))"#,
            r#"((0 1 4 9) (0 1 4))"#,
        ),
        (
            r#"(progn (let ((it (funcall (iter-lambda (a) (condition-case nil (iter-yield a) (error 'caught)) (unwind-protect (iter-yield (1+ a)) (setq a 0))) 5))) (list (iter-next it) (iter-next it) (condition-case e (iter-next it) (iter-end-of-sequence (car e))))))"#,
            r#"(5 6 iter-end-of-sequence)"#,
        ),
        (
            r#"(progn (iter-defun zz-g4 () (iter-yield 1) (iter-yield-from (zz-g5)) (iter-yield 4)) (iter-defun zz-g5 () (iter-yield 2) (iter-yield 3)) (let (r) (iter-do (x (zz-g4)) (push x r)) (nreverse r)))"#,
            r#"(1 2 3 4)"#,
        ),
        (r#"(progn (featurep 'generator))"#, r#"t"#),
    ]);
}

/// cl-macs.el `cl-macrolet` expands BODY under `macroexpand-all-environment`,
/// so a local macro call that another macro's expansion produces is expanded.
#[test]
fn cl_macrolet_expands_calls_produced_by_other_macros() {
    check(&[(
        r#"(list (cl-macrolet ((foo (x) (list 'quote (list 'local x)))) (zz-mac 1)) (cl-macrolet ((dbl (x) (list '* 2 x)) (tr (x) (list 'dbl (list 'dbl x)))) (tr 3)) (cl-macrolet ((k (a &key b) (list 'list a b))) (k 1 :b 2)) (cl-macrolet () 5) (cl-macrolet ((m () ''inner)) (list (m) '(m))))"#,
        r#"((local 1) 12 (1 2) 5 (inner (m)))"#,
    )]);
}

/// alloc.c `Fmake_finalizer`.
#[test]
fn make_finalizer() {
    check(&[(
        r#"(list (make-finalizer #'ignore) (type-of (make-finalizer #'ignore)) (condition-case e (make-finalizer 1) (error e)) (func-arity 'make-finalizer))"#,
        r#"(#<finalizer> finalizer (wrong-type-argument functionp 1) (1 . 1))"#,
    )]);
}
