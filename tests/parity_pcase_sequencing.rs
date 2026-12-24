//! `pcase` runs a pattern left to right, binds its variables only where a
//! sub-pattern has matched, and rejects what is not a pattern.
//!
//! Every expectation is the output of `emacs -Q --batch` (GNU Emacs 31.1) for
//! the same form in a fresh process: `=` and the printed value, or `!` and the
//! printed error object.

use elisprs::{eval_str, print, reset_host};

fn check(form: &str, expected: &str) {
    reset_host();
    let src = format!(
        "(let ((print-escape-newlines t) (print-circle t)) \
           (condition-case e (eval '{form} t) \
             (:success (concat \"=\" (prin1-to-string e))) \
             (error (concat \"!\" (prin1-to-string e)))))"
    );
    let v = eval_str(&src).expect("eval failed");
    assert_eq!(print(&v, false), expected, "{form}");
}

/// An alternative that fails after capturing does not shadow the one that matches.
#[test]
fn or_binds_from_the_alternative_that_matched() {
    check(
        r#"(pcase '((a b) c) (`(,(or `(,var ,exp) (and (pred symbolp) var (let exp var))) . ,tl) (list var exp tl)))"#,
        r#"=(a b (c))"#,
    );
    check(
        r#"(pcase '(foo) (`(,(or `(,var ,exp) (and (pred symbolp) var (let exp var))) . ,tl) (list var exp tl)))"#,
        r#"=(foo foo nil)"#,
    );
    check(
        r#"(pcase 5 ((or (and (pred stringp) (let k 'str)) (and (pred integerp) (let k 'int))) k))"#,
        r#"=int"#,
    );
}

/// A `guard` before a binder sees the outer variable, one after it the matched value, and `app` runs once.
#[test]
fn variables_are_visible_from_their_binding_on() {
    check(
        r#"(let ((x 10)) (pcase 5 ((and (guard (= x 10)) x) (list 'got x))))"#,
        r#"=(got 5)"#,
    );
    check(
        r#"(let ((x 10)) (pcase 5 ((and x (pred (= x))) (list 'eq x))))"#,
        r#"=(eq 5)"#,
    );
    check(
        r#"(let ((n 0)) (list (pcase 5 ((app (lambda (v) (setq n (1+ n)) (* v 2)) (and ten (guard (= ten 10)))) ten)) n))"#,
        r#"=(10 1)"#,
    );
    check(
        r#"(pcase 5 ((pred (lambda (v) (> v 9))) 'big) ((app 1+ 6) 'six))"#,
        r#"=six"#,
    );
    check(
        r#"(pcase "s" ((and (pred consp) (app car a) (guard (car a))) 1) (_ 'safe))"#,
        r#"=safe"#,
    );
}

/// A float, a bare `nil` and an unknown head are errors; `t` matches anything.
#[test]
fn what_is_not_a_pattern() {
    check(
        r#"(pcase 1.5 (1.5 'float) (_ 'o))"#,
        r#"!(error "Unknown pattern ‘1.5’")"#,
    );
    check(
        r#"(pcase nil (nil 1))"#,
        r#"!(error "Unknown pattern ‘nil’")"#,
    );
    check(r#"(pcase 7 (t 'dflt))"#, r#"=dflt"#);
    check(
        r#"(pcase 3 ((foo bar) 1))"#,
        r#"!(error "Unknown foo pattern: (foo bar)")"#,
    );
    check(
        r#"(pcase-exhaustive 3 ('4 1))"#,
        r#"!(error "No clause matching ‘3’")"#,
    );
}

/// `pcase-let`, `pcase-setq`, `pcase-dolist` and `pcase-lambda` take the value to match.
#[test]
fn destructuring() {
    check(
        r#"(pcase-let ((`(,a ,b) nil)) (list a b))"#,
        r#"=(nil nil)"#,
    );
    check(
        r#"(pcase-let* ((`(,a ,b) '(1 2)) (`[,c] (vector (+ a b)))) (list a b c))"#,
        r#"=(1 2 3)"#,
    );
    check(
        r#"(let (a b) (pcase-setq `(,a . ,b) '(1 2 3)) (list a b))"#,
        r#"=(1 (2 3))"#,
    );
    check(
        r#"(let (o) (pcase-dolist (`(,k . ,v) '((a . 1) (b . 2))) (push (list v k) o)) o)"#,
        r#"=((2 b) (1 a))"#,
    );
    check(
        r#"(funcall (pcase-lambda (`(,a ,b) &optional c) (list a b c)) '(1 2) 3)"#,
        r#"=(1 2 3)"#,
    );
}
