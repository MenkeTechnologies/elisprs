//! Unibyte strings and eight-bit characters: a byte of a string that is no
//! character, in the strings, buffers, regexps and printer that meet one.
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

/// A raw-byte escape makes a unibyte string, unless a multibyte character is
/// beside it: then it is the eight-bit character `#x3FFF00` above the byte.
#[test]
fn raw_bytes_and_eight_bit_characters() {
    check(&[
        (r#"(multibyte-string-p "\377")"#, "nil"),
        (r#"(multibyte-string-p "é\377")"#, "t"),
        ("(multibyte-string-p (string 255))", "t"),
        ("(multibyte-string-p (string 4194303))", "t"),
        ("(multibyte-string-p (concat [4194303]))", "nil"),
        ("(multibyte-string-p (char-to-string 4194303))", "t"),
        ("(multibyte-string-p (make-string 2 4194303))", "t"),
        (r#"(multibyte-string-p (substring "é\377" 1))"#, "t"),
        (r#"(multibyte-string-p (format "%s" "\377"))"#, "nil"),
        (r#"(multibyte-string-p (format "%c" 4194303))"#, "t"),
        (r#"(append "é\377" nil)"#, "(233 4194303)"),
        (r#"(append "\377" nil)"#, "(255)"),
        (r#"(aref "é\377" 1)"#, "4194303"),
        (r#"(string-bytes "é\377")"#, "4"),
        (r#"(string-bytes "\377")"#, "1"),
        (r#"(string-to-vector "\377é")"#, "[4194303 233]"),
        (r#"(vconcat "\377")"#, "[255]"),
        (r#"(string-to-list "\341")"#, "(225)"),
        (r#"(string-to-list "\201")"#, "(129)"),
    ]);
}

/// `aset` keeps an ASCII or unibyte string unibyte and refuses a character
/// that is no byte.
#[test]
fn storing_into_a_unibyte_string() {
    check(&[
        (
            r#"(let ((s (copy-sequence "abc"))) (aset s 0 200) (list s (multibyte-string-p s) (aref s 0)))"#,
            r#"("\310bc" nil 200)"#,
        ),
        (
            r#"(let ((s (copy-sequence "a\377c"))) (aset s 0 200) (list s (multibyte-string-p s) (aref s 0)))"#,
            r#"("\310\377c" nil 200)"#,
        ),
        (
            r#"(let ((s (copy-sequence "a\377c"))) (aset s 0 26085) (list s (multibyte-string-p s) (append s nil)))"#,
            r#"(ERR (error "Attempt to store non-byte value into unibyte string"))"#,
        ),
        (
            r#"(let ((s (copy-sequence "a\377c"))) (fillarray s 200) (list s (multibyte-string-p s)))"#,
            r#"("\310\310\310" nil)"#,
        ),
    ]);
}

/// A byte is not the Latin-1 character of the same code.
#[test]
fn bytes_do_not_equal_characters() {
    check(&[
        (r#"(equal "\377" (string-to-multibyte "\377"))"#, "nil"),
        (r#"(string= "\377" (string-to-multibyte "\377"))"#, "nil"),
        (r#"(equal "\351" "é")"#, "nil"),
        (r#"(string-lessp "\351" "é")"#, "nil"),
        (r#"(string-lessp "\351" "ê")"#, "t"),
        (r#"(compare-strings "\351" nil nil "é" nil nil)"#, "1"),
        (
            r#"(= (sxhash-equal "\377") (sxhash-equal (string-to-multibyte "\377")))"#,
            "nil",
        ),
        (
            r#"(let ((h (make-hash-table :test 'equal))) (puthash "\377" 1 h) (gethash (string-to-multibyte "\377") h))"#,
            "nil",
        ),
        (r#"(string-search "\251" "©")"#, "nil"),
        (r#"(string-search "\251" "\303\251")"#, "1"),
        (r#"(string-prefix-p "\303" "\303\251")"#, "t"),
        (r#"(string-search "a" "\377a")"#, "1"),
    ]);
}

/// The conversions between the two kinds of string.
#[test]
fn converting_strings() {
    check(&[
        (r#"(string-to-unibyte "a\377")"#, r#""a\377""#),
        (
            r#"(string-to-unibyte "é")"#,
            r#"(ERR (error "Cannot convert character at index 0 to unibyte"))"#,
        ),
        (
            r#"(string-to-unibyte (string-to-multibyte "\377"))"#,
            r#""\377""#,
        ),
        (r#"(append (string-to-multibyte "\377") nil)"#, "(4194303)"),
        (r#"(string-as-unibyte "é\377")"#, r#""\303\251\377""#),
        (r#"(string-as-multibyte "\303\251")"#, r#""é""#),
        (r#"(string-as-multibyte "\303")"#, r#""\303""#),
        (r#"(string-make-multibyte "\351")"#, r#""\351""#),
        (r#"(string-make-unibyte "é")"#, r#""\351""#),
        ("(byte-to-string 97)", r#""a""#),
        ("(byte-to-string 256)", r#"(ERR (error "Invalid byte"))"#),
        ("(unibyte-string 97 98)", r#""ab""#),
        (
            "(unibyte-string 256)",
            "(ERR (args-out-of-range 256 0 255))",
        ),
        ("(unibyte-string)", r#""""#),
        ("(unibyte-string 200 97)", r#""\310a""#),
        (r#"(get-byte 0 "\377")"#, "255"),
        (
            r#"(get-byte 0 "é")"#,
            r#"(ERR (error "Not an ASCII nor an 8-bit character: 233"))"#,
        ),
        (r#"(get-byte 0 (string-to-multibyte "\377"))"#, "255"),
        (r#"(apply #'unibyte-string (append "é" nil))"#, r#""\351""#),
    ]);
}

/// A raw byte matches itself in either kind of string, and a range of bytes
/// matches no character.
#[test]
fn regexps_over_raw_bytes() {
    check(&[
        (r#"(string-match "\351" "é")"#, "nil"),
        (r#"(string-match "é" "\351")"#, "nil"),
        (r#"(string-match "\377" "a\377")"#, "1"),
        (r#"(string-match "\377" "é\377")"#, "1"),
        (r#"(string-match "[\200-\377]" "a\377")"#, "1"),
        (r#"(string-match "[^[:ascii:]]" "a\377")"#, "1"),
        (r#"(string-match "[\200-\377]" "aé")"#, "nil"),
        (r#"(string-match "[[:multibyte:]]" "a\377é")"#, "2"),
        (r#"(string-match "[[:unibyte:]]" "é\377")"#, "nil"),
        (r#"(string-match "[[:nonascii:]]" "a\377")"#, "nil"),
        (r#"(string-match "." "\377")"#, "0"),
        (r#"(string-match "\\w" "\377")"#, "0"),
        (
            r#"(progn (insert "\377x") (goto-char 1) (list (search-forward "\377" nil t) (progn (goto-char 1) (re-search-forward "[\200-\377]" nil t))))"#,
            "(2 2)",
        ),
    ]);
}

/// A multibyte buffer holds a byte as its eight-bit character; a unibyte one
/// holds bytes, and `set-buffer-multibyte` converts between them.
#[test]
fn buffers_hold_bytes() {
    check(&[
        (
            r#"(progn (insert "\377é") (list (char-after 1) (buffer-string) (multibyte-string-p (buffer-string)) (point-max) (position-bytes 3)))"#,
            r#"(4194303 "\377é" t 3 5)"#,
        ),
        (
            r#"(progn (insert "\377") (multibyte-string-p (buffer-string)))"#,
            "t",
        ),
        ("(progn (insert 255) (append (buffer-string) nil))", "(255)"),
        (
            "(progn (insert-byte 255 2) (append (buffer-string) nil))",
            "(4194303 4194303)",
        ),
        (
            "(progn (insert 4194303) (append (buffer-string) nil))",
            "(4194303)",
        ),
        (
            r#"(progn (set-buffer-multibyte nil) (insert "\377é日") (list (char-after 1) (buffer-string) (multibyte-string-p (buffer-string)) (point-max)))"#,
            r#"(255 "\377\351\345" nil 4)"#,
        ),
        (
            "(progn (set-buffer-multibyte nil) (insert 255) (list (char-after 1) (buffer-string)))",
            r#"(255 "\377")"#,
        ),
        (
            r#"(progn (set-buffer-multibyte nil) (insert "a\303\251") (set-buffer-multibyte t) (list (buffer-string) (point) enable-multibyte-characters))"#,
            r#"("aé" 3 t)"#,
        ),
        (
            r#"(progn (insert "aé\377") (goto-char 3) (set-buffer-multibyte nil) (list (buffer-string) (point) enable-multibyte-characters))"#,
            r#"("a\303\251\377" 4 nil)"#,
        ),
        (
            r#"(progn (insert "aé\377") (set-buffer-multibyte 'to) (list (buffer-string) (point)))"#,
            r#"("aé\377" 4)"#,
        ),
        (
            r#"(progn (set-buffer-multibyte nil) (insert "a\303\251") (set-buffer-multibyte 'to) (list (buffer-string) (point)))"#,
            r#"("a\303\251" 4)"#,
        ),
    ]);
}

/// A raw byte prints as its octal escape under `prin1`, and into a buffer also
/// under `princ`.
#[test]
fn printing_raw_bytes() {
    check(&[
        (r#"(prin1-to-string "a\377")"#, r#""\"a\\377\"""#),
        (r#"(prin1-to-string "é\377")"#, r#""\"é\\377\"""#),
        (
            r#"(let ((print-escape-nonascii t)) (prin1-to-string "é\377日"))"#,
            r#""\"é\\377日\"""#,
        ),
        (
            r#"(let ((print-escape-nonascii t)) (prin1-to-string "a\3771"))"#,
            r#""\"a\\3771\"""#,
        ),
        (
            r#"(let ((print-escape-multibyte t)) (prin1-to-string "é\3771"))"#,
            r#""\"\\x00e9\\3771\"""#,
        ),
        (r#"(append (format "%s" "a\377") nil)"#, "(97 255)"),
        (
            r#"(append (format "%s é" "a\377") nil)"#,
            "(97 4194303 32 233)",
        ),
        (
            r#"(append (with-output-to-string (princ "\377")) nil)"#,
            "(92 51 55 55)",
        ),
        (
            r#"(append (with-output-to-string (princ "é\377")) nil)"#,
            "(233 92 51 55 55)",
        ),
        (
            "(let ((v (make-bool-vector 9 t))) (prin1-to-string v))",
            "\"#&9\\\"\\\\377\x01\\\"\"",
        ),
        (
            "(prin1-to-string (bool-vector t nil nil nil nil nil nil t))",
            r##""#&8\"\\201\"""##,
        ),
    ]);
}

/// Digests and base64 take the bytes of a string, whichever way it holds them.
#[test]
fn digests_and_base64() {
    check(&[
        (r#"(md5 "\351")"#, r#""3406877694691ddd1dfb0aca54681407""#),
        (
            r#"(md5 (string-to-multibyte "\351"))"#,
            r#""3406877694691ddd1dfb0aca54681407""#,
        ),
        (r#"(md5 "é")"#, r#""66ddcd97cfdeabb2f6fb8a999b4bc76f""#),
        (
            r#"(secure-hash 'sha1 "\303\251")"#,
            r#""bf15be717ac1b080b4f1c456692825891ff5073d""#,
        ),
        (
            r#"(secure-hash 'md5 "ab" nil nil t)"#,
            "\"\x18~\\364Ca\\\"\\321\\314/@\\334+\\222\\360\\353\\240\"",
        ),
        (
            r#"(md5 "é" nil nil 'latin-1)"#,
            r#""3406877694691ddd1dfb0aca54681407""#,
        ),
        (
            r#"(md5 "é日" nil nil 'utf-8)"#,
            r#""376f9b4caf919adc5758c5ae3549a812""#,
        ),
        (r#"(base64-encode-string "\303\251")"#, r#""w6k=""#),
        (
            r#"(base64-encode-string (string-to-multibyte "\303\251"))"#,
            r#""w6k=""#,
        ),
        (r#"(base64url-encode-string "\377\376")"#, r#""__4=""#),
        (
            r#"(multibyte-string-p (base64-decode-string "w6k="))"#,
            "nil",
        ),
        (
            r#"(progn (insert "\303\251") (base64-encode-region 1 (point-max)) (buffer-string))"#,
            r#""w6k=""#,
        ),
        (
            r#"(progn (insert "xw6k=y") (list (base64-decode-region 2 6) (buffer-string) (point)))"#,
            r#"(2 "x\303\251y" 5)"#,
        ),
        (
            r#"(progn (insert "hello world foo bar hello") (list (base64url-encode-region 1 (point-max) t) (buffer-string)))"#,
            r#"(34 "aGVsbG8gd29ybGQgZm9vIGJhciBoZWxsbw")"#,
        ),
    ]);
}

/// URL escapes and JSON text are bytes.
#[test]
fn url_and_json_bytes() {
    check(&[
        (r#"(url-unhex-string "a%20b%0Ac")"#, r#""a b c""#),
        (r#"(url-unhex-string "a%0Ab" t)"#, "\"a\nb\""),
        (r#"(url-unhex-string "é%C3%A9")"#, r#""é\303\251""#),
        (r#"(url-hexify-string "\303\251")"#, r#""%C3%A9""#),
        (r#"(url-hexify-string "é\377")"#, r#""%C3%A9%FF""#),
        (r#"(json-serialize "é")"#, r#""\"\303\251\"""#),
        (
            r#"(json-serialize '(:a "日"))"#,
            r#""{\"a\":\"\346\227\245\"}""#,
        ),
        (r#"(json-parse-string "\"\303\251\"")"#, r#""é""#),
        (r#"(json-parse-string "\"é\"")"#, r#""é""#),
    ]);
}

/// A raw byte is four columns wide in multibyte text.
#[test]
fn raw_byte_width() {
    check(&[
        (r#"(string-width "\377")"#, "1"),
        (r#"(string-width "é\377")"#, "5"),
        ("(char-width 4194303)", "4"),
    ]);
}
