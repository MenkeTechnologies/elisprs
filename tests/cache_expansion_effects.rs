//! Expanding a form can change the interpreter: `cl-defstruct` registers its
//! class, `defclass` its slots, a user's macro may push onto a list. A bytecode
//! cache hit runs compiled expansions, so those changes have to be there too.
//! Each program here runs through the binary cold and then warm, and both runs
//! must print what `emacs -Q --batch -l` (GNU Emacs 31.1) prints for it.

use std::process::{Command, Output};

/// Run `script` twice under a private HOME, so under a private cache.
fn cold_then_warm(tag: &str, script: &str) -> [Output; 2] {
    let dir = std::env::temp_dir().join(format!("elisprs-effects-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("script.el");
    std::fs::write(&path, script).expect("write script");
    let outputs = [(), ()].map(|()| {
        Command::new(env!("CARGO_BIN_EXE_elisp"))
            .arg(&path)
            .env("HOME", &dir)
            .env("ELISPRS_CACHE_DEBUG", "1")
            .output()
            .expect("run elisp")
    });
    let _ = std::fs::remove_dir_all(&dir);
    outputs
}

/// Both runs print `expected`, the second from the cache, expanding `again`
/// says how many of the forms.
fn check(tag: &str, script: &str, expected: &str, again: impl Fn(usize) -> bool) {
    let [cold, warm] = cold_then_warm(tag, script);
    for (run, out) in [("cold", &cold), ("warm", &warm)] {
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{run} run failed: {stderr}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            expected,
            "{run} run; stderr: {stderr}"
        );
    }
    let stderr = String::from_utf8_lossy(&warm.stderr);
    let count = stderr
        .split(" forms, ")
        .nth(1)
        .and_then(|s| s.split(' ').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("the second run was not a cache hit: {stderr}"));
    assert!(again(count), "{count} forms were expanded again");
}

#[test]
fn generics_classes_and_structs_survive_a_cache_hit() {
    let script = r#";;; -*- lexical-binding: t -*-
(require 'cl-lib)
(require 'eieio)
(cl-defstruct shape name)
(cl-defstruct (circle (:include shape)) (r 1 :read-only t))
(cl-defgeneric area (s &rest r) "Area of S.")
(cl-defmethod area ((c circle) &rest _) (* 3 (circle-r c)))
(cl-defmethod area ((_ shape) &rest _) 0)
(cl-defmethod area :around ((c circle) &rest _) (1+ (cl-call-next-method)))
(cl-defmethod area ((x (eql 5)) &rest r) (list 'five r))
(cl-defmethod area ((x (head foo)) &rest _) (list 'head x))
(princ (format "%S\n" (list (area (make-circle :r 2)) (area (make-shape)) (area 5 6)
                            (area '(foo 1)) (type-of (cl--find-class 'circle)))))
(princ (format "%S\n" (condition-case e (make-circle :z 1) (error e))))
(defclass base () ((a :initarg :a :initform 1 :type integer)) :abstract t)
(defclass deriv (base) ((b :initform (list 1 2) :accessor dv-b)))
(cl-defmethod initialize-instance :after ((o deriv) &rest _) (push 0 (dv-b o)))
(cl-defmethod area ((d deriv) &rest _) (oref d a))
(princ (format "%S\n" (list (area (deriv :a 4)) (dv-b (make-instance 'deriv))
                            (cl-typep (deriv) 'base) (object-of-class-p (deriv) 'deriv))))
(cl-deftype small () '(integer 0 9))
(princ (format "%S\n" (list (cl-typep 3 'small) (cl-typep 33 'small))))
"#;
    let expected = "(7 0 (five (6)) (head (foo 1)) cl-structure-class)\n\
                    (error \"Keyword argument :z not one of (:name :r)\")\n\
                    (4 (0 1 2) t t)\n\
                    (t nil)\n";
    check("generic", script, expected, |n| n > 0);
}

#[test]
fn what_a_users_macro_changes_survives_a_cache_hit() {
    let script = r#";;; -*- lexical-binding: t -*-
(let ((n 0)) (defun bump () (setq n (1+ n)) n))
(defmacro next-id () (bump))
(princ (format "%S %S\n" (next-id) (next-id)))
(princ (format "%S\n" (next-id)))
(progn (defmacro both (x) `(list ,x ,x)) (princ (format "%S\n" (both 1)))
       (eval-and-compile (defvar tbl (make-hash-table)) (defun twice (x) (* 2 x)))
       (princ "x\n"))
(defmacro rec (k) (puthash k (1+ (hash-table-count tbl)) tbl) (twice 4))
(rec a) (rec b)
(princ (format "%S %S %S\n" (gethash 'b tbl) (hash-table-count tbl) (twice 5)))
(put 'zork 'a '(1 2))
(defmacro props () (setcar (get 'zork 'a) 9) (put 'zork 'b 2) nil)
(props)
(princ (format "%S\n" (symbol-plist 'zork)))
(defvar vec (vector 1 2))
(defmacro fill-vec () (aset vec 0 'z) nil)
(fill-vec)
(princ (format "%S\n" vec))
(defmacro define-now (n) (eval `(defun ,n () ',n)) `(,n))
(princ (format "%S\n" (define-now zz)))
(defmacro loud (x) (princ "loud\n") x)
(loud 3)
(defmacro put-in-buffer () (with-current-buffer (get-buffer-create "keep") (insert "q")) nil)
(put-in-buffer) (put-in-buffer)
(princ (format "%S\n" (with-current-buffer "keep" (buffer-string))))
(defvar-local loc 1)
(defmacro set-loc () (setq loc 8) nil)
(set-loc)
(princ (format "%S %S\n" loc (default-value 'loc)))
"#;
    let expected = "1 2\n3\n(1 1)\nx\n2 2 10\n(a (9 2) b 2)\n[z 2]\nzz\nloud\n\"qq\"\n8 1\n";
    check("macro", script, expected, |n| n > 0);
}

/// A variable the file declares special, `gensym-counter` and the match data
/// are carried by the entry: none of these forms has to be expanded again. The
/// variable is special from its `defvar` on, not before.
#[test]
fn replayed_expansion_effects_need_no_second_expansion() {
    let script = r#";;; -*- lexical-binding: t -*-
(defun before () (let ((later 1)) (lambda () later)))
(princ (format "%S\n" (funcall (before))))
(defvar later 5)
(defun after () (let ((later 1)) (lambda () later)))
(princ (format "%S %S\n" (funcall (after)) (funcall (before))))
(string-match "b" "abc")
(defmacro search-it () (string-match "c+" "abccc") nil)
(search-it)
(princ (format "%S\n" (match-data)))
(defmacro fresh () (let ((s (gensym))) `(let ((,s 1)) ,s)))
(princ (format "%S %S\n" (fresh) gensym-counter))
(defmacro in-temp (s) (with-temp-buffer (insert s) (goto-char 1) (forward-char 3) (point)))
(princ (format "%S\n" (in-temp "hello")))
(princ (format "%S\n" (list (special-variable-p 'later) (special-variable-p 'other))))
"#;
    let expected = "1\n5 5\n(2 5)\n1 1\n4\n(t nil)\n";
    check("replay", script, expected, |n| n == 0);
}
