//! cl-generic.el dispatch, struct inheritance, EIEIO and the generalized places
//! of gv.el, all loaded from the verbatim Emacs 31.1 files.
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

/// A method on a parent struct applies to a child, the child's runs first, and `cl-call-next-method` reaches the parent's.
#[test]
fn methods_dispatch_on_struct_inheritance() {
    check(
        r#"(progn (cl-defstruct zanimal name) (cl-defstruct (zdog (:include zanimal)) breed)
       (cl-defgeneric zspeak (x) "Speak.")
       (cl-defmethod zspeak ((x zanimal)) (list 'animal (zanimal-name x)))
       (cl-defmethod zspeak ((x zdog)) (list 'dog (zdog-breed x) (cl-call-next-method)))
       (list (zspeak (make-zanimal :name "a")) (zspeak (make-zdog :name "b" :breed 'lab))))"#,
        r#"=((animal "a") (dog lab (animal "b")))"#,
    );
    check(
        r#"(progn (cl-defgeneric zg (x)) (cl-defmethod zg ((_ integer)) 'int) (cl-defmethod zg ((_ number)) 'num)
       (cl-defmethod zg ((_ symbol)) 'sym) (cl-defmethod zg ((_ null)) 'nul) (cl-defmethod zg ((_ sequence)) 'seq)
       (list (zg 1) (zg 1.5) (zg 'a) (zg nil) (zg "s") (zg [1])))"#,
        r#"=(int num sym nul seq seq)"#,
    );
    check(
        r#"(progn (cl-defgeneric zn (x)) (cl-defmethod zn ((_ string)) 1) (zn 5))"#,
        r#"!(cl-no-applicable-method zn 5)"#,
    );
    check(
        r#"(progn (cl-defmethod zm ((x integer)) (cl-call-next-method)) (condition-case e (zm 1) (error (list (car e) (nth 1 e) (nth 3 e)))))"#,
        r#"=(cl-no-next-method zm 1)"#,
    );
}

/// `:before`, `:after`, `:around`, `eql`, `head`, `&context` and `(setf F)` methods.
#[test]
fn method_qualifiers_and_specializers() {
    check(
        r#"(let (l) (cl-defgeneric zq (x)) (cl-defmethod zq ((x integer)) (push 'primary l) x)
     (cl-defmethod zq :before ((_ integer)) (push 'before l)) (cl-defmethod zq :after ((_ integer)) (push 'after l))
     (cl-defmethod zq :around ((_ integer)) (push 'in l) (prog1 (list (cl-call-next-method)) (push 'out l)))
     (list (zq 3) (nreverse l)))"#,
        r#"=((3) (in before primary after out))"#,
    );
    check(
        r#"(progn (cl-defgeneric ze (x) 'default) (cl-defmethod ze ((_ (eql 5))) 'five) (cl-defmethod ze ((x (head add))) (+ (nth 1 x) (nth 2 x))) (list (ze 5) (ze '(add 1 2)) (ze 'c)))"#,
        r#"=(five 3 default)"#,
    );
    check(
        r#"(cl-defmethod zem ((_ (member a b))) 'a-or-b)"#,
        r#"!(error "Unknown specializer (member a b)")"#,
    );
    check(
        r#"(progn (defvar zctx nil) (cl-defgeneric zc () 'plain) (cl-defmethod zc (&context (zctx (eql on))) 'on)
       (list (zc) (let ((zctx 'on)) (zc))))"#,
        r#"=(plain on)"#,
    );
    check(
        r#"(let ((v (list 1 2))) (cl-defmethod (setf zfirst) (new (x cons)) (setcar x new)) (list (setf (zfirst v) 9) v))"#,
        r#"=(9 (9 2))"#,
    );
}

/// `defclass`, `make-instance`, accessors, slot access and multiple inheritance.
#[test]
fn eieio_classes_and_objects() {
    check(
        r#"(progn (require 'eieio) (defclass zp () ((x :initarg :x :initform 1 :accessor zp-x) (y :initarg :y :initform 2)) "Point.")
       (let ((p (make-instance 'zp :x 5))) (cl-incf (zp-x p) 10) (oset p y 7)
            (list (zp-x p) (oref p x) (oref p y) (eieio-object-p p) (zp-p p) (type-of p) (slot-value p 'x))))"#,
        r#"=(15 15 7 t t zp 15)"#,
    );
    check(
        r#"(progn (require 'eieio) (defclass za () ((n :initarg :n))) (defclass zb (za) ())
       (cl-defmethod zwho ((o za)) (list 'a (oref o n))) (cl-defmethod zwho ((_ zb)) (cons 'b (cl-call-next-method)))
       (list (zwho (zb :n 3)) (child-of-class-p 'zb 'za) (slot-boundp (za) 'n)))"#,
        r#"=((b a 3) t nil)"#,
    );
    check(
        r#"(progn (require 'eieio) (defclass zc1 () ((s :initarg :s :type integer))) (condition-case e (zc1 :s "no") (error (car e))))"#,
        r#"=invalid-slot-type"#,
    );
    check(
        r#"(progn (require 'eieio) (defclass zd () ((k :allocation :class :initform 4))) (let ((a (zd)) (b (zd))) (oset a k 8) (list (oref b k) (oref-default 'zd k))))"#,
        r#"=(8 8)"#,
    );
    check(
        r#"(progn (require 'eieio) (defclass zi () ((v :initarg :v))) (cl-defmethod initialize-instance :after ((o zi) &rest _) (oset o v (* 2 (oref o v)))) (with-slots (v) (zi :v 21) (setq v (1+ v)) v))"#,
        r#"=43"#,
    );
}

/// Places declared by `gv-setter`, `gv-expander` and compiler macros, each evaluated once.
#[test]
fn places_come_from_gv_el() {
    check(
        r#"(let ((l (list 1 2 3 4))) (setf (caddr l) 'c (cl-first l) 'a (cl-fifth (append l '(5))) 0) (cl-incf (nth 1 l) 10) l)"#,
        r#"=(a 12 c 4)"#,
    );
    check(
        r#"(let ((p (list 'a 1 'b 2)) (s "hello") (al (list (cons 'x 1)))) (setf (cl-getf p 'b) 5 (substring s 0 1) "J" (alist-get 'y al) 2) (list p s al))"#,
        r#"=((a 1 b 5) "Jello" ((y . 2) (x . 1)))"#,
    );
    check(
        r#"(let ((i 0) (v (vector 1 2 3))) (cl-incf (aref v (cl-incf i))) (list i v))"#,
        r#"=(1 [1 3 3])"#,
    );
    check(
        r#"(let ((x (list 1 2 3))) (cl-rotatef (car x) (nth 2 x)) (cl-shiftf (nth 1 x) (car x) 9) x)"#,
        r#"=(9 3 1)"#,
    );
    check(
        r#"(let ((v (list 0 1))) (cl-symbol-macrolet ((a (car v))) (setq a 5) (let ((f (lambda (a) (* a 2)))) (list a v (funcall f 3)))))"#,
        r#"=(5 (5 1) 6)"#,
    );
    check(
        r#"(let ((x 5)) (cl-letf (((symbol-function 'zlf) (lambda () 'temp))) (list (zlf) x)))"#,
        r#"=(temp 5)"#,
    );
    check(
        r#"(setf (zundefined-place 1) 2)"#,
        r#"!(void-function \(setf\ zundefined-place\))"#,
    );
    check(
        r#"(let ((d (decode-time 0 t))) (setf (decoded-time-year d) 1999) (decoded-time-year d))"#,
        r#"=1999"#,
    );
}

/// A `(:documentation FORM)` in a lambda or `defun` body is evaluated.
#[test]
fn closure_documentation_form() {
    check(
        r#"(let ((n 3)) (documentation (lambda (x) (:documentation (format "Adds %d." n)) (+ x n))))"#,
        r#"="Adds 3.""#,
    );
    check(
        r#"(progn (defun zdoc () (:documentation (concat "a" "b")) 5) (list (documentation 'zdoc) (zdoc)))"#,
        r#"=("ab" 5)"#,
    );
}

/// `macroexpand-all` turns `(funcall #'F ...)` into a call unless F is a macro or special form, and an alias of a special form is one.
#[test]
fn calls_expansion_rewrites() {
    check(
        r#"(mapcar #'macroexpand-all '((funcall #'car x) (funcall #'caddr x) (funcall 'car x) (funcall #'when x 2) (funcall #'if x 2) (funcall #'funcall #'car (when 1 2))))"#,
        r#"=((car x) (car (cdr (cdr x))) (funcall 'car x) (funcall #'when x 2) (funcall #'if x 2) (car (if 1 (progn 2))))"#,
    );
    check(
        r#"(list (cl-locally 1 2) (macroexpand-all '(when a b)))"#,
        r#"=(2 (if a (progn b)))"#,
    );
}

/// `-e` evaluates like `emacs --eval`: a call is expanded when it is reached,
/// so a constructor defined by the same form is called, not inlined.
#[test]
fn the_command_line_expression_goes_through_eval() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_elisp"))
        .args([
            "-e",
            "(progn (cl-defstruct r (w 1) (h (* w 2))) (make-r :w 5))",
        ])
        .output()
        .expect("run elisp");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "#s(r 5 10)\n");
}
