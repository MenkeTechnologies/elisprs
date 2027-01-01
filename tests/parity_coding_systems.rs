//! Coding systems: `encode-coding-string`, `decode-coding-string`, and the text
//! `insert-file-contents`, `write-region` and `call-process` convert.
//!
//! Every expectation was printed by GNU Emacs 31.1 (`emacs -Q --batch`).

use elisprs::{eval_str, print, reset_host};

/// SRC evaluated in a temporary buffer, printed; `(ERR DATA)` for an error.
fn eval(src: &str) -> String {
    let wrapped = format!("(with-temp-buffer (condition-case e {src} (error (list 'ERR e))))");
    print(&eval_str(&wrapped).expect("eval failed"), true)
}

fn check(cases: &[(&str, &str)]) {
    reset_host();
    for (src, want) in cases {
        assert_eq!(eval(src), *want, "{src}");
    }
}

/// Encoding answers a unibyte string.
#[test]
fn encoding() {
    check(&[
        (
            r#"(encode-coding-string "aé日" 'utf-8-unix)"#,
            r#""a\303\251\346\227\245""#,
        ),
        (
            r#"(encode-coding-string "aé日\377" 'utf-8)"#,
            r#""a\303\251\346\227\245\377""#,
        ),
        (r#"(encode-coding-string "é日" 'latin-1)"#, r#""\351 ""#),
        (r#"(encode-coding-string "é日" 'us-ascii)"#, r#""??""#),
        (
            r#"(encode-coding-string "é" 'utf-8-with-signature)"#,
            r#""\357\273\277\303\251""#,
        ),
        (
            r#"(encode-coding-string "é日😀" 'utf-16le)"#,
            "\"\\351\x00\\345e=\\330\x00\\336\"",
        ),
        (
            r#"(encode-coding-string "é日😀" 'utf-16be)"#,
            "\"\x00\\351e\\345\\330=\\336\x00\"",
        ),
        (
            r#"(encode-coding-string "é日😀" 'utf-16-le)"#,
            "\"\\377\\376\\351\x00\\345e=\\330\x00\\336\"",
        ),
        (
            r#"(encode-coding-string "é日😀" 'utf-16)"#,
            "\"\\376\\377\x00\\351e\\345\\330=\\336\x00\"",
        ),
        (
            "(encode-coding-string \"a\nb\r\n\" 'dos)",
            "\"a\r\nb\r\r\n\"",
        ),
        ("(encode-coding-string \"a\nb\" 'mac)", "\"a\rb\""),
        ("(encode-coding-string \"a\nb\" 'utf-8-mac)", "\"a\rb\""),
        (
            "(encode-coding-string \"a\nb\" 'utf-16le-dos)",
            "\"a\x00\r\x00\n\x00b\x00\"",
        ),
        (
            r#"(encode-coding-string "é\377" 'binary)"#,
            r#""\303\251\377""#,
        ),
        (
            r#"(encode-coding-string "é\377" 'raw-text)"#,
            r#""\303\251\377""#,
        ),
        (
            r#"(encode-coding-string "é\377" 'undecided)"#,
            r#""\303\251\377""#,
        ),
        (r#"(encode-coding-string "é" nil)"#, r#""é""#),
        (
            r#"(encode-coding-string "é" 'foo)"#,
            "(ERR (coding-system-error foo))",
        ),
        (
            "(encode-coding-string 5 'utf-8)",
            "(ERR (wrong-type-argument stringp 5))",
        ),
        (
            r#"(multibyte-string-p (encode-coding-string "abc" 'utf-8))"#,
            "nil",
        ),
        (
            r#"(encode-coding-string "é€" 'windows-1252)"#,
            r#""\351\200""#,
        ),
        (
            r#"(encode-coding-string "é€" 'iso-8859-15)"#,
            r#""\351\244""#,
        ),
        (r#"(encode-coding-string "Ж" 'koi8-r)"#, r#""\366""#),
        (r#"(encode-coding-string "é" 'cp437)"#, r#""\202""#),
    ]);
}

/// A byte that decodes to no character is kept as the eight-bit character.
#[test]
fn decoding_utf_8() {
    check(&[
        (
            r#"(decode-coding-string "a\303\251\377b" 'utf-8)"#,
            r#""aé\377b""#,
        ),
        (
            r#"(append (decode-coding-string "a\303" 'utf-8) nil)"#,
            "(97 4194243)",
        ),
        (
            r#"(append (decode-coding-string "\355\240\200" 'utf-8) nil)"#,
            "(4194285 4194208 4194176)",
        ),
        (
            r#"(append (decode-coding-string "\300\200" 'utf-8) nil)"#,
            "(4194240 4194176)",
        ),
        (
            r#"(append (decode-coding-string "\360\237\230" 'utf-8) nil)"#,
            "(4194288 4194207 4194200)",
        ),
        (
            r#"(append (decode-coding-string "\360\237\230\200" 'utf-8) nil)"#,
            "(128512)",
        ),
        (r#"(decode-coding-string "\357\273\277a" 'utf-8)"#, r#""﻿a""#),
        (
            r#"(decode-coding-string "\357\273\277a" 'utf-8-with-signature)"#,
            r#""a""#,
        ),
        (
            r#"(decode-coding-string "\357\273\277a" 'utf-8-auto)"#,
            r#""a""#,
        ),
        (
            "(decode-coding-string \"a\r\nb\nc\r\" 'utf-8-dos)",
            "\"a\nb\nc\r\"",
        ),
        ("(decode-coding-string \"a\r\nb\r\n\" 'utf-8)", "\"a\nb\n\""),
        ("(decode-coding-string \"a\r\nb\n\" 'utf-8)", "\"a\r\nb\n\""),
        ("(decode-coding-string \"a\rb\" 'utf-8)", "\"a\nb\""),
        ("(decode-coding-string \"a\rb\" 'utf-8-mac)", "\"a\nb\""),
        ("(decode-coding-string \"a\r\nb\" 'binary)", "\"a\r\nb\""),
        (
            r#"(append (decode-coding-string "a\377" 'raw-text) nil)"#,
            "(97 255)",
        ),
        (
            r#"(multibyte-string-p (decode-coding-string "a\377" 'binary))"#,
            "nil",
        ),
        (r#"(decode-coding-string "é" 'utf-8)"#, r#""é""#),
        (r#"(decode-coding-string "é\303\251" 'utf-8)"#, r#""éé""#),
    ]);
}

/// UTF-16 in both byte orders, with and without a signature.
#[test]
fn decoding_utf_16() {
    check(&[
        (
            "(decode-coding-string \"\\376\\377\x00a\" 'utf-16)",
            r#""a""#,
        ),
        (
            "(decode-coding-string \"a\x00\\351\x00\" 'utf-16le)",
            r#""aé""#,
        ),
        (
            "(decode-coding-string \"\x00a\x00\\351\" 'utf-16be)",
            r#""aé""#,
        ),
        (
            "(decode-coding-string \"\\377\\376a\x00\" 'utf-16)",
            r#""a""#,
        ),
        ("(decode-coding-string \"\x00a\x00b\" 'utf-16)", r#""ab""#),
        (
            "(append (decode-coding-string \"\\330=\\336\x00\" 'utf-16be) nil)",
            "(128512)",
        ),
        (
            "(append (decode-coding-string \"a\x00b\" 'utf-16le) nil)",
            "(97 98)",
        ),
        (
            "(append (decode-coding-string \"\x00\\330\" 'utf-16le) nil)",
            "nil",
        ),
    ]);
}

/// One-byte charsets; decoded text carries the `charset` property.
#[test]
fn decoding_charsets() {
    check(&[
        (
            r#"(append (substring-no-properties (decode-coding-string "\200\351" 'latin-1)) nil)"#,
            "(128 233)",
        ),
        (
            r#"(append (substring-no-properties (decode-coding-string "a\351" 'us-ascii)) nil)"#,
            "(97 4194281)",
        ),
        (
            r#"(append (substring-no-properties (decode-coding-string "\200\223" 'windows-1252)) nil)"#,
            "(8364 8220)",
        ),
        (
            r#"(append (substring-no-properties (decode-coding-string "\200\301" 'koi8-r)) nil)"#,
            "(9472 1072)",
        ),
        (
            r#"(append (substring-no-properties (decode-coding-string "\200\244" 'iso-8859-15)) nil)"#,
            "(128 8364)",
        ),
        (
            r#"(decode-coding-string "ab\351c" 'latin-1)"#,
            r#"#("abéc" 0 4 (charset iso-8859-1))"#,
        ),
    ]);
}

/// `undecided` looks at the bytes.
#[test]
fn detection() {
    check(&[
        (r#"(decode-coding-string "\303\251" 'undecided)"#, r#""é""#),
        (
            "(decode-coding-string \"\\303\\251\r\n\" 'undecided)",
            "\"é\n\"",
        ),
        (
            r#"(append (decode-coding-string "a\377b" 'undecided) nil)"#,
            "(97 255 98)",
        ),
        (r#"(detect-coding-string "\303\251" t)"#, "utf-8"),
        (r#"(detect-coding-string "abc")"#, "(undecided)"),
        (r#"(detect-coding-string "\377" t)"#, "iso-latin-1"),
        ("(detect-coding-string \"a\r\n\" t)", "undecided-dos"),
    ]);
}

/// `encode-coding-region` and `decode-coding-region` keep point with the text.
#[test]
fn regions() {
    check(&[
        (
            r#"(progn (insert "h\303\251llo") (decode-coding-region 1 (point-max) 'utf-8) (list (buffer-string) (point)))"#,
            r#"("héllo" 6)"#,
        ),
        (
            r#"(progn (insert "héllo") (encode-coding-region 1 (point-max) 'utf-8) (list (buffer-string) (point) (multibyte-string-p (buffer-string))))"#,
            r#"("h\303\251llo" 7 t)"#,
        ),
        (
            r#"(progn (insert "h\303\251llo") (decode-coding-region 1 (point-max) 'utf-8 t))"#,
            r#""héllo""#,
        ),
    ]);
}

/// What `define-coding-system` recorded.
#[test]
fn coding_system_properties() {
    check(&[
        ("(coding-system-get 'latin-1 :mime-charset)", "iso-8859-1"),
        ("(coding-system-get 'utf-8 :ascii-compatible-p)", "t"),
        ("(coding-system-get 'utf-8 'mime-charset)", "utf-8"),
        ("(coding-system-type 'latin-1)", "charset"),
        ("(coding-system-type 'binary)", "raw-text"),
        ("(coding-system-type 'undecided)", "undecided"),
        ("(coding-system-type 'utf-16)", "utf-16"),
        ("(coding-system-type 'sjis)", "shift-jis"),
        ("(coding-system-type 'iso-2022-jp)", "iso-2022"),
        ("(coding-system-type 'big5)", "big5"),
        (
            "(coding-system-aliases 'utf-8)",
            "(utf-8 mule-utf-8 cp65001)",
        ),
        (
            "(coding-system-aliases 'latin-1)",
            "(iso-latin-1 iso-8859-1 latin-1)",
        ),
        ("(coding-system-mnemonic 'utf-8)", "85"),
        (
            "(coding-system-doc-string 'utf-8)",
            r#""UTF-8 (no signature (BOM))""#,
        ),
        (r#"(unencodable-char-position 0 2 'latin-1 nil "é日")"#, "1"),
        ("(encode-coding-char 233 'utf-8)", r#""\303\251""#),
        ("(encode-coding-char 26085 'latin-1)", "nil"),
    ]);
}

/// `insert-file-contents` of a file holding BYTES, as `(COUNT CHARACTERS
/// BUFFER-FILE-CODING-SYSTEM LAST-CODING-SYSTEM-USED)`.
const FILE_TEXT: &str = r#"(defun zt (bytes) (let ((f (make-temp-file "zz"))) (unwind-protect (progn (let ((coding-system-for-write 'no-conversion)) (write-region bytes nil f nil 'silent)) (with-temp-buffer (let ((r (cdr (insert-file-contents f)))) (list r (append (substring-no-properties (buffer-string)) nil) buffer-file-coding-system last-coding-system-used (coding-system-change-eol-conversion last-coding-system-used 'unix))))) (delete-file f))))"#;

/// A file's text is decoded by what its bytes are, its line ends included.
#[test]
fn reading_files() {
    reset_host();
    eval(FILE_TEXT);
    for (src, want) in [
        (r#"(zt "abc")"#, "((3) (97 98 99) utf-8-unix undecided undecided-unix)"),
        ("(zt \"a\nb\")", "((3) (97 10 98) undecided-unix undecided-unix undecided-unix)"),
        ("(zt \"a\r\nb\r\n\")", "((4) (97 10 98 10) undecided-dos undecided-dos undecided-unix)"),
        ("(zt \"a\r\nb\n\")", "((5) (97 13 10 98 10) undecided-unix undecided-unix undecided-unix)"),
        ("(zt \"a\rb\")", "((3) (97 10 98) undecided-mac undecided-mac undecided-unix)"),
        (r#"(zt "\303\251")"#, "((1) (233) utf-8-unix utf-8 utf-8-unix)"),
        ("(zt \"\\303\\251\r\n\")", "((2) (233 10) utf-8-dos utf-8-dos utf-8-unix)"),
        (r#"(zt "a\351b")"#, "((3) (97 233 98) iso-latin-1-unix iso-latin-1 iso-latin-1-unix)"),
        (r#"(zt "a\200b")"#, "((3) (97 4194176 98) raw-text-unix raw-text raw-text-unix)"),
        ("(zt \"a\\351 b\n\\374\n\")", "((7) (97 233 32 98 10 252 10) iso-latin-1-unix iso-latin-1-unix iso-latin-1-unix)"),
        ("(zt \"a\x00b\")", "((3) (97 0 98) no-conversion no-conversion no-conversion)"),
        ("(zt \"a\x00\\351\")", "((3) (97 0 4194281) no-conversion no-conversion no-conversion)"),
        ("(zt \"\\377\\376a\x00b\x00\")", "((2) (97 98) utf-16le-with-signature-unix utf-16le-with-signature utf-16le-with-signature-unix)"),
        (r#"(zt "\357\273\277abc")"#, "((3) (97 98 99) utf-8-with-signature-unix utf-8-with-signature utf-8-with-signature-unix)"),
        ("(zt \"\\357\\273\\277abc\r\n\")", "((4) (97 98 99 10) utf-8-with-signature-dos utf-8-with-signature-dos utf-8-with-signature-unix)"),
        (r#"(zt "ab\377")"#, "((3) (97 98 4194303) utf-8-unix utf-8 utf-8-unix)"),
        (r#"(zt "\303\251 \351")"#, "((3) (233 32 4194281) utf-8-unix utf-8 utf-8-unix)"),
        (r#"(zt "abc\303")"#, "((4) (97 98 99 4194243) utf-8-unix utf-8 utf-8-unix)"),
        (r#"(zt "")"#, "((0) nil utf-8-unix undecided undecided-unix)"),
        ("(zt \"a\r\nb\r\nc\r\nd\ne\")", "((12) (97 13 10 98 13 10 99 13 10 100 10 101) undecided-unix undecided-unix undecided-unix)"),
    ] {
        assert_eq!(eval(src), want, "{src}");
    }
}

/// Like [`check`], with the variable `f` a fresh file name for each form.
fn check_files(cases: &[(&str, &str)]) {
    reset_host();
    for (src, want) in cases {
        let src =
            format!("(let ((f (make-temp-file \"zz\"))) (unwind-protect {src} (delete-file f)))");
        assert_eq!(eval(&src), *want, "{src}");
    }
}

/// BEG and END are byte offsets, REPLACE keeps point, and visiting sets the
/// buffer up for the file.
#[test]
fn insert_file_contents_arguments() {
    check_files(&[
        ("(progn (write-region \"aé日\n\" nil f nil 'silent) (list last-coding-system-used (with-temp-buffer (insert-file-contents f nil 1 4) (list (append (buffer-string) nil) buffer-file-name)) (with-temp-buffer (insert-file-contents-literally f) (append (buffer-string) nil)) (with-temp-buffer (insert-file-contents f nil 0 1) (buffer-string)) (with-temp-buffer (let ((coding-system-for-read 'latin-1)) (insert-file-contents f)) (buffer-string))))", "(utf-8-unix ((233 4194278) nil) (97 4194243 4194217 4194278 4194199 4194213 10) \"a\" #(\"aÃ©æ¥\n\" 0 7 (charset iso-8859-1)))"),
        ("(progn (write-region \"hello\" nil f nil 'silent) (with-temp-buffer (insert \"abcd\") (goto-char 3) (let ((r (insert-file-contents f nil nil nil t))) (list (cadr r) (buffer-string) (point)))))", "(5 \"hello\" 3)"),
        ("(progn (write-region \"hello\" nil f nil 'silent) (with-temp-buffer (let ((r (insert-file-contents f t))) (list (equal (car r) f) (equal buffer-file-name f) (buffer-modified-p) buffer-undo-list (buffer-string) (verify-visited-file-modtime) buffer-file-coding-system))))", "(t t nil t \"hello\" t utf-8-unix)"),
        ("(progn (write-region \"hello\" nil f nil 'silent) (with-temp-buffer (insert-file-contents f nil 2 99) (buffer-string)))", "\"llo\""),
        ("(progn (write-region \"hello\" nil f nil 'silent) (with-temp-buffer (insert-file-contents f t 2 3) (buffer-string)))", "(ERR (error \"Attempt to visit less than an entire file\"))"),
        ("(progn (write-region \"hello\" nil f nil 'silent) (with-temp-buffer (insert \"x\") (insert-file-contents f t) (buffer-string)))", "(ERR (error \"Cannot do file visiting in a non-empty buffer\"))"),
    ]);
}

/// APPEND as an offset, VISIT, `excl`, and the coding system a write uses.
#[test]
fn write_region_arguments() {
    check_files(&[
        ("(progn (write-region \"hello\" nil f nil 'silent) (write-region \"XY\" nil f 2 'silent) (with-temp-buffer (insert-file-contents f) (buffer-string)))", "\"heXYo\""),
        ("(progn (write-region \"hello\" nil f nil 'silent) (condition-case e (write-region \"XY\" nil f nil 'silent nil 'excl) (file-already-exists (car e))))", "file-already-exists"),
        ("(with-temp-buffer (insert \"hello\") (list (write-region 2 4 f nil 'silent) (write-region nil nil f t 'silent) (write-region (point-min) (point-max) f t 'silent) (buffer-modified-p) (progn (erase-buffer) (insert-file-contents f) (buffer-string))))", "(nil nil nil t \"elhellohello\")"),
        ("(with-temp-buffer (insert \"hello\") (write-region nil nil f nil t) (list (equal buffer-file-name f) (buffer-modified-p)))", "(t nil)"),
        ("(with-temp-buffer (insert \"é\n\") (let ((coding-system-for-write 'latin-1-dos)) (write-region nil nil f nil 'silent)) (list (file-attribute-size (file-attributes f)) last-coding-system-used (progn (erase-buffer) (insert-file-contents-literally f) (append (buffer-string) nil))))", "(3 latin-1-dos (4194281 13 10))"),
        ("(with-temp-buffer (insert \"é\n\") (setq buffer-file-coding-system 'utf-16le-dos) (write-region nil nil f nil 'silent) (list (file-attribute-size (file-attributes f)) last-coding-system-used))", "(6 utf-16le-dos)"),
        ("(with-temp-buffer (insert \"a日\n\") (let ((coding-system-for-write 'latin-1)) (write-region nil nil f nil 'silent)) (erase-buffer) (insert-file-contents-literally f) (append (buffer-string) nil))", "(97 32 10)"),
    ]);
}

/// Process output is decoded with the default process coding system, which
/// leaves carriage returns alone.
#[cfg(unix)]
#[test]
fn process_output() {
    check(&[
        ("(with-temp-buffer (call-process \"printf\" nil t nil \"a\\\\303\\\\251\\\\377b\") (append (buffer-string) nil))", "(97 233 4194303 98)"),
        ("(with-temp-buffer (call-process \"printf\" nil t nil \"a\\\\303\\\\251b\\\\r\\\\n\") (append (buffer-string) nil))", "(97 233 98 13 10)"),
        ("(append (shell-command-to-string \"printf '\\\\377a'\") nil)", "(4194303 97)"),
    ]);
}
