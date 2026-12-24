//! Libraries programs `require`: each is Emacs 31.1's own file, loaded on
//! demand, and these forms run through the parts scripts use.
//!
//! Every expectation is the output of `emacs -Q --batch` (GNU Emacs 31.1) for
//! the same form in a fresh process: `=` and the printed value, or `!` and the
//! printed error object.

use elisprs::{eval_str, print, reset_host, with_interpreter_stack};

fn check(form: &str, expected: &str) {
    let src = format!(
        "(let ((print-escape-newlines t) (print-circle t)) \
           (condition-case e (eval '{form} t) \
             (:success (concat \"=\" (prin1-to-string e))) \
             (error (concat \"!\" (prin1-to-string e)))))"
    );
    // On the stack the `elisp` binary runs on: loading a library nests deeper
    // than a test thread allows.
    let got = with_interpreter_stack(move || {
        reset_host();
        print(&eval_str(&src).expect("eval failed"), false)
    });
    assert_eq!(got, expected, "{form}");
}

/// `require` finds the file, and its feature is there afterwards.
#[test]
fn every_bundled_library_loads() {
    check(
        r#"(mapcar (lambda (f) (require f) (featurep f)) '(align ansi-color avl-tree derived dom elp ewoc format-spec hex-util hierarchy icons imenu inline outline range regexp-opt regi ring skeleton sort soundex svg tabify tempo text-property-search thingatpt time-stamp trace))"#,
        r#"=(t t t t t t t t t t t t t t t t t t t t t t t t t t t t)"#,
    );
    check(
        r#"(mapcar (lambda (f) (require f) (featurep f)) '(auth-source cal-iso cal-julian calendar epg holidays lisp-mnt password-cache))"#,
        r#"=(t t t t t t t t)"#,
    );
}

/// dom.el and svg.el.
#[test]
fn documents_and_drawings() {
    check(
        r#"(progn (require 'dom) (let ((d '(html nil (body ((class . "x y")) (p ((id . "a")) "one" (b nil "two")) (p nil "three"))))) (list (dom-texts d) (length (dom-by-tag d 'p)) (dom-by-id d "a") (dom-attr (car (dom-by-class d "x")) 'class) (car (dom-parent d (car (dom-by-tag d 'b)))))))"#,
        r#"=("one two three" 2 ((p ((id . "a")) "one" (b nil "two"))) "x y" p)"#,
    );
    check(
        r#"(with-temp-buffer (require 'dom) (dom-print '(a ((h . "1")) "x<y" (b nil "z"))) (buffer-string))"#,
        r#"="<a h=\"1\">x&lt;y<b>z</b></a>""#,
    );
    check(
        r#"(let ((s (progn (require 'svg) (svg-create 10 20 :stroke "red")))) (svg-rectangle s 1 2 3 4 :fill "blue") (svg-circle s 5 5 2) (with-temp-buffer (svg-print s) (buffer-string)))"#,
        r#"="<svg width=\"10\" height=\"20\" version=\"1.1\" xmlns=\"http://www.w3.org/2000/svg\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" stroke=\"red\"><rect width=\"3\" height=\"4\" x=\"1\" y=\"2\" fill=\"blue\"></rect><circle cx=\"5\" cy=\"5\" r=\"2\"></circle></svg>""#,
    );
}

/// ring.el, avl-tree.el, range.el, ewoc.el and hierarchy.el.
#[test]
fn containers() {
    check(
        r#"(let ((r (make-ring 2))) (require 'ring) (dolist (x '(1 2 3)) (ring-insert r x)) (ring-insert-at-beginning r 0) (list (ring-elements r) (ring-member r 3) (ring-remove r) (ring-size r) r))"#,
        r#"=((2 0) nil 0 2 (0 1 . [2 nil]))"#,
    );
    check(
        r#"(let ((tr (progn (require 'avl-tree) (avl-tree-create #'<)))) (dolist (x '(5 2 8 1 9 3)) (avl-tree-enter tr x)) (avl-tree-delete tr 5) (list (avl-tree-flatten tr) (avl-tree-first tr) (avl-tree-last tr) (avl-tree-member tr 8) (avl-tree-size tr)))"#,
        r#"=((1 2 3 8 9) 1 9 8 5)"#,
    );
    check(
        r#"(progn (require 'range) (list (range-compress-list '(1 2 3 5)) (range-uncompress '((1 . 3) 5)) (range-difference '((1 . 10)) '((3 . 4))) (range-intersection '((1 . 5)) '((3 . 9))) (range-remove '((1 . 5)) '(2))))"#,
        r#"=(((1 . 3) 5) (1 2 3 5) ((1 . 2) (5 . 10)) (3 . 5) (1 (3 . 5)))"#,
    );
    check(
        r#"(with-temp-buffer (require 'ewoc) (let ((e (ewoc-create (lambda (x) (insert (format "<%s>" x))) "H" "F"))) (ewoc-enter-last e 1) (ewoc-enter-first e 0) (list (buffer-string) (ewoc-collect e #'identity))))"#,
        r#"=("H\n<0>\n<1>\nF\n" (0 1))"#,
    );
    check(
        r#"(let ((h (progn (require 'hierarchy) (hierarchy-new)))) (hierarchy-add-tree h 'c (lambda (x) (cdr (assq x '((c . b) (b . a)))))) (list (hierarchy-roots h) (hierarchy-leafs h) (hierarchy-children h 'a) (hierarchy-length h)))"#,
        r#"=((a) (c) (b) 3)"#,
    );
}

/// align.el, sort.el, thingatpt.el, imenu.el and text-property-search.el.
#[test]
fn text_commands() {
    check(
        r#"(with-temp-buffer (insert "x=1\nlong=2\n") (align-regexp (point-min) (point-max) "\\(\\s-*\\)=") (buffer-string))"#,
        r#"="x	=1\nlong	=2\n""#,
    );
    check(
        r#"(with-temp-buffer (insert "b 1\n\na 2\n\n") (sort-paragraphs nil 1 (point-max)) (buffer-string))"#,
        r#"="a 2\n\nb 1\n\n""#,
    );
    check(
        r#"(with-temp-buffer (insert "x3\nx1\n") (sort-regexp-fields nil "x\\([0-9]\\)" "\\1" 1 (point-max)) (buffer-string))"#,
        r#"="x1\nx3\n""#,
    );
    check(
        r#"(with-temp-buffer (insert "a 2\nb 1\n") (sort-columns nil 3 (1- (point-max))) (buffer-string))"#,
        r#"="b 1\na 2\n""#,
    );
    check(
        r#"(with-temp-buffer (insert "f http://x.org/a \"s t\" 42 /tmp/x a@b.c") (mapcar (lambda (p) (goto-char (car p)) (thing-at-point (cdr p))) '((5 . url) (20 . string) (26 . number) (29 . filename) (35 . email) (1 . word))))"#,
        r#"=("http://x.org/a" "\"s t\"" 42 "/tmp/x" "a@b.c" "f")"#,
    );
    check(
        r#"(with-temp-buffer (require 'imenu) (emacs-lisp-mode) (insert "(defun f ())\n(defvar v 1)\n") (mapcar #'car (funcall imenu-create-index-function)))"#,
        r#"=("Variables" "f")"#,
    );
    check(
        r#"(with-temp-buffer (insert (propertize "a" 'x 1) "b" (propertize "c" 'x 2)) (goto-char 1) (let (r m) (while (setq m (text-property-search-forward 'x)) (push (list (prop-match-beginning m) (prop-match-end m) (prop-match-value m)) r)) r))"#,
        r#"=((3 4 2) (1 2 1))"#,
    );
    check(
        r#"(with-temp-buffer (define-skeleton sk "d" nil "a" _ "b") (sk) (buffer-string))"#,
        r#"="ab""#,
    );
    check(
        r#"(with-temp-buffer (outline-mode) (insert "* a\nx\n** b\ny\n* c\n") (goto-char 1) (list (outline-on-heading-p) (outline-level) (progn (outline-next-heading) (point)) (outline-level) (progn (outline-up-heading 1) (point)) (progn (outline-hide-body) (outline-invisible-p 5)) (progn (outline-show-all) (outline-invisible-p 5)) (let (r) (outline-map-region (lambda () (push (point) r)) 1 (point-max)) r)))"#,
        r#"=(t 1 7 2 1 t nil (14 7 1))"#,
    );
}

/// calendar.el and its calendars.
#[test]
fn calendar_dates() {
    check(
        r#"(progn (require 'calendar) (list (calendar-date-string '(1 2 2024)) (calendar-day-of-week '(1 2 2024)) (calendar-absolute-from-gregorian '(12 25 2023)) (calendar-gregorian-from-absolute 738000) (calendar-last-day-of-month 2 2024) (calendar-nth-named-day 3 4 11 2024)))"#,
        r#"=("Tuesday, January 2, 2024" 2 738879 (7 29 2021) 29 (11 21 2024))"#,
    );
    check(
        r#"(progn (require 'cal-iso) (require 'cal-julian) (list (calendar-iso-from-absolute 738000) (calendar-julian-date-string '(1 2 2024))))"#,
        r#"=((30 4 2021) "December 20, 2023")"#,
    );
}

/// format-spec.el, hex-util.el, ansi-color.el, url-util.el, auth-source.el and lisp-mnt.el.
#[test]
fn strings_and_credentials() {
    check(
        r#"(progn (require 'format-spec) (list (format-spec "%-5a|%05b|%^c|%%" '((?a . "abc") (?b . 42) (?c . "up"))) (condition-case e (format-spec "%z" nil) (error e))))"#,
        r#"=("abc  |00042|UP|%" (error "Invalid format character: ‘%z’"))"#,
    );
    check(
        r#"(progn (require 'hex-util) (require 'soundex) (list (encode-hex-string "abz") (decode-hex-string "616263") (soundex "Robert") (progn (require 'ansi-color) (ansi-color-filter-apply "\e[1;31mred\e[0m n"))))"#,
        r#"=("61627a" "abc" "R163" "red n")"#,
    );
    check(
        r#"(progn (require 'url-util nil t) (list (url-parse-query-string "a=1&b=2&a=3") (url-build-query-string '((a 1) (b "x y"))) (url-insert-entities-in-string "<a&b>")))"#,
        r#"=((("b" "2") ("a" "3" "1")) "a=1&b=x%20y" "&lt;a&amp;b&gt;")"#,
    );
    check(
        r#"(progn (require 'auth-source) (let ((auth-sources (list (make-temp-file "au" nil nil "machine h login u password p port 22\n")))) (let ((r (car (auth-source-search :host "h" :max 1)))) (prog1 (list (plist-get r :user) (funcall (plist-get r :secret)) (plist-get r :port)) (delete-file (car auth-sources))))))"#,
        r#"=("u" "p" "22")"#,
    );
    check(
        r#"(with-temp-buffer (require 'lisp-mnt) (insert ";;; x.el --- sum\n;; Version: 1.2\n;; Keywords: k, l\n;;; Commentary:\n;; hi\n;;; Code:\n") (list (lm-version) (lm-summary) (lm-keywords-list) (lm-commentary)))"#,
        r#"=("1.2" "sum" ("k" "l") "hi")"#,
    );
}

/// A menu item's keymap is a prefix, and `:filter` computes a binding.
#[test]
fn menu_items_in_keymaps() {
    check(
        r#"(let ((m (make-sparse-keymap))) (define-key m [menu-bar c] (cons "C" (make-sparse-keymap "C"))) (define-key m [menu-bar c x] '("X" . foo)) (list m (lookup-key m [menu-bar c x])))"#,
        r#"=((keymap (menu-bar keymap (c "C" keymap (x "X" . foo) "C"))) foo)"#,
    );
    check(
        r#"(let ((m (make-sparse-keymap))) (define-key m [h] '(menu-item "H" (keymap (120 . y)))) (define-key m [h ?z] 'q) (list m (lookup-key m [h ?x])))"#,
        r#"=((keymap (h menu-item "H" (keymap (122 . q) (120 . y)))) y)"#,
    );
    check(
        r#"(let ((m (make-sparse-keymap))) (define-key m "a" '(menu-item "A" foo :filter (lambda (x) (list x 'bar)))) (lookup-key m "a"))"#,
        r#"=(foo bar)"#,
    );
}

/// `dlet` makes its variables special for its body only.
#[test]
fn dlet_binds_dynamically() {
    check(
        r#"(let ((f (lambda (v) (dlet ((my-dv v)) (mapcar #'eval '(my-dv)))))) (list (funcall f 3) (special-variable-p 'my-dv) (boundp 'my-dv)))"#,
        r#"=((3) nil nil)"#,
    );
    check(
        r#"(let ((my-lv 1)) (let ((g (lambda () my-lv))) (dlet ((my-lv 2)) (list (funcall g) my-lv (symbol-value 'my-lv)))))"#,
        r#"=(1 1 2)"#,
    );
}
