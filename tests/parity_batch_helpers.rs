//! What batch scripts reach for: condition handlers, temporary files, directory
//! walks, subprocess filters, commands called as such, timers and customs.
//!
//! Every expectation is the output of `emacs -Q --batch` (GNU Emacs 31.1) for
//! the same form in a fresh process: `=` and the printed value, or `!` and the
//! printed error object. Forms that touch files make their own temporary
//! directory and report names relative to it.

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

/// Handlers run innermost first, inside the signal, and do not stop it unless they exit.
#[test]
fn handler_bind_runs_before_unwinding() {
    check(
        r#"(let (l) (list (condition-case e (handler-bind ((error (lambda (e) (push e l)))) (error "x %d" 1)) (error e)) l))"#,
        r#"=(#1=(error "x 1") (#1#))"#,
    );
    check(
        r#"(catch 'out (handler-bind ((error (lambda (e) (throw 'out (list 'thrown e))))) (car 1) 'unreached))"#,
        r#"=(thrown (wrong-type-argument listp 1))"#,
    );
    check(
        r#"(let (l) (condition-case nil (handler-bind ((error (lambda (_) (push 'outer l)))) (handler-bind ((error (lambda (_) (push 'inner l)))) (error "z"))) (error l)))"#,
        r#"=(outer inner)"#,
    );
    check(
        r#"(let (l) (handler-bind ((error (lambda (_) (push 'outer l)))) (condition-case nil (error "caught inside") (error l))))"#,
        r#"=nil"#,
    );
    check(
        r#"(condition-case e (handler-bind ((error (lambda (_) (signal 'wrong-type-argument '(a b))))) (error "z")) (error e))"#,
        r#"=(wrong-type-argument a b)"#,
    );
    check(
        r#"(let (l) (list (condition-case e (handler-bind (((wrong-type-argument arith-error) (lambda (e) (push (car e) l)))) (/ 1 0)) (error e)) l))"#,
        r#"=((arith-error) (arith-error))"#,
    );
}

/// `make-temp-file`, `with-temp-file`, `append-to-file` and the directory walkers.
#[test]
fn temporary_and_expanded_files() {
    check(
        r#"(let* ((d (make-temp-file "elt" t)) (f (expand-file-name "a.txt" d)))
  (unwind-protect
      (progn (with-temp-file f (insert "one\n")) (append-to-file "two\n" nil f)
             (list (file-modes d) (with-temp-buffer (insert-file-contents f) (buffer-string)) (directory-empty-p d)))
    (delete-directory d t)))"#,
        r#"=(448 "one\ntwo\n" nil)"#,
    );
    check(
        r#"(let ((f (make-temp-file "elt" nil ".sfx" "text")))
  (unwind-protect (list (file-modes f) (string-suffix-p ".sfx" f) (with-temp-buffer (insert-file-contents f) (buffer-string)))
    (delete-file f)))"#,
        r#"=(384 t "text")"#,
    );
    check(
        r#"(let* ((d (file-name-as-directory (make-temp-file "elt" t))) (default-directory d) (rel (lambda (l) (mapcar (lambda (f) (string-replace d "" f)) l))))
  (unwind-protect
      (progn (make-directory "s/t" t) (dolist (f '("s/t/x.el" "s/y.el" "s/z.elc")) (make-empty-file f)) (copy-directory "s" "c")
             (list (funcall rel (directory-files-recursively d "\\.el\\'")) (file-expand-wildcards "s/*.el*")
                   (funcall rel (directory-files-recursively (concat d "c") "t\\|y" t))
                   (funcall rel (list (locate-dominating-file (concat d "s/t/") "y.el")))
                   (file-in-directory-p (concat d "s/t") d) (sort (file-name-all-completions "" "s") #'string<)
                   (file-name-completion "" "s") (file-name-completion "y" "s") (directory-files "s" nil "el" nil 1)))
    (delete-directory d t)))"#,
        r#"=(("c/t/x.el" "c/y.el" "s/t/x.el" "s/y.el") ("s/y.el" "s/z.elc") ("c/t" "c/y.el") ("s/") t ("../" "./" "t/" "y.el" "z.elc") "" "y.el" ("y.el"))"#,
    );
    check(
        r#"(make-temp-file "/nonexistent-dir/x")"#,
        r#"!(file-missing "Creating file with prefix" "No such file or directory" "/nonexistent-dir/x")"#,
    );
    check(
        r#"(list (let ((re (wildcard-to-regexp "*.[ch]"))) (list (string-match-p re "x.c") (string-match-p re "x.o"))) (file-modes-symbolic-to-number "u=rwx,go=rx") (file-modes-symbolic-to-number "+x" #o644) (file-modes-number-to-symbolic #o4755))"#,
        r#"=((0 nil) 493 493 "-rwsr-xr-x")"#,
    );
    check(
        r#"(let ((old (default-file-modes))) (list (with-file-modes #o700 (default-file-modes)) (= old (default-file-modes))))"#,
        r#"=(448 t)"#,
    );
    check(
        r#"(let ((f (make-temp-file "elt"))) (unwind-protect (progn (set-file-times f 1000000000) (format-time-string "%s" (file-attribute-modification-time (file-attributes f)))) (delete-file f)))"#,
        r#"="1000000000""#,
    );
}

/// `call-process-region` and the shell commands over it.
#[test]
fn regions_through_processes() {
    check(
        r#"(with-temp-buffer (insert "b\na\nc\n") (list (call-process-region (point-min) (point-max) "sort" t t) (buffer-string)))"#,
        r#"=(0 "a\nb\nc\n")"#,
    );
    check(
        r#"(with-temp-buffer (insert "one two") (shell-command-on-region 1 4 "tr a-z A-Z" nil t) (buffer-string))"#,
        r#"="ONE two""#,
    );
    check(
        r#"(with-temp-buffer (list (call-process-shell-command "echo hi; exit 3" nil t) (buffer-string)))"#,
        r#"=(3 "hi\n")"#,
    );
    check(
        r#"(with-temp-buffer (insert "abc") (call-process-region 1 99 "cat"))"#,
        r#"!(args-out-of-range #<killed buffer> 1 99)"#,
    );
}

/// `call-interactively` reads the spec, and `called-interactively-p` knows.
#[test]
fn commands_called_interactively() {
    check(
        r#"(progn (defun zci (a b) (interactive "p\nP") (list a b)) (let ((current-prefix-arg 4)) (call-interactively 'zci)))"#,
        r#"=(4 4)"#,
    );
    check(
        r#"(with-temp-buffer (insert "abcdef") (set-mark 2) (goto-char 5) (defun zcr (b e p) (interactive "r\nd") (list b e p)) (call-interactively 'zcr))"#,
        r#"=(2 5 5)"#,
    );
    check(
        r#"(progn (defun zcp () (interactive) (called-interactively-p 'any)) (list (zcp) (call-interactively 'zcp) (funcall-interactively 'zcp) (funcall 'zcp)))"#,
        r#"=(nil t t nil)"#,
    );
    check(
        r#"(call-interactively 'car)"#,
        r#"!(wrong-type-argument commandp car)"#,
    );
}

/// `sleep-for` and `sit-for` run the timers that come due.
#[test]
fn timers_run_while_sleeping() {
    check(
        r#"(let ((n 0) tm) (setq tm (run-at-time 0 0.02 (lambda () (setq n (1+ n)) (when (= n 3) (cancel-timer tm))))) (sleep-for 0.5) (list n timer-list))"#,
        r#"=(3 nil)"#,
    );
    check(
        r#"(let (l) (run-at-time 0.05 nil (lambda (x) (push x l)) 'b) (run-at-time 0.01 nil (lambda () (push 'a l))) (sit-for 0.4) l)"#,
        r#"=(b a)"#,
    );
}

/// `setopt` through wid-edit.el, `text-mode`, tty colors, XML and `pp`.
#[test]
fn customs_and_colors() {
    check(
        r#"(progn (defcustom ztcv 1 "Doc." :type 'integer) (setopt ztcv 5) ztcv)"#,
        r#"=5"#,
    );
    check(
        r#"(progn (defcustom ztcs 1 "Doc." :type 'integer :set (lambda (s v) (set-default s (* 2 v)))) (customize-set-variable 'ztcs 5) ztcs)"#,
        r#"=10"#,
    );
    check(
        r#"(with-temp-buffer (text-mode) (list major-mode mode-name (derived-mode-p 'text-mode) (char-syntax ?\")))"#,
        r#"=(text-mode "Text" text-mode 46)"#,
    );
    check(
        r##"(list (color-values "red") (color-values "#ff8800") (color-values "nosuch") (color-name-to-rgb "blue"))"##,
        r##"=((65535 0 0) (65535 65535 0) nil (0.0 0.0 1.0))"##,
    );
    check(
        r##"(mapcar #'color-values-from-color-spec '("#123" "#111222333" "#12" "red" "rgb:1/22/333" "rgb:1/2" "rgbi:.25/1e-1/0.0" "rgbi:2/0/0"))"##,
        r##"=((4369 8738 13107) (4369 8738 13107) nil nil (4369 8738 13107) nil (16384 6554 0) nil)"##,
    );
    check(
        r#"(with-temp-buffer (insert "<a x=\"1\"><b>t &amp; u</b><c/></a>") (xml-parse-region (point-min) (point-max)))"#,
        r#"=((a ((x . "1")) (b nil "t & u") (c nil)))"#,
    );
    check(
        r#"(pp-to-string '(defun foo (a b) "Doc." (let ((x 1)) (when (> a b) (message "hello world %s" (list a b x))))))"#,
        r#"="(defun foo (a b)\n  \"Doc.\"\n  (let ((x 1)) (when (> a b) (message \"hello world %s\" (list a b x)))))\n""#,
    );
    check(
        r#"(list (cl-prin1-to-string [1 2 (3)]) (length (benchmark-run 3 (+ 1 2))))"#,
        r#"=("[1 2 (3)]" 3)"#,
    );
}
