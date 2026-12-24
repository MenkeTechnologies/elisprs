//! Elisp reader. Builds forms directly as ElispHost heap objects (cons cells,
//! symbols) so the compiler can walk them and quoted literals can be emitted as
//! `Value::Obj` constants.
//!
//! nil → fusevm `Undef`, t → fusevm `T`. Reads: ints/floats/strings, symbols
//! (incl. `1+`, `<=`, `:keywords`), `'quote`, `#'function`, `?c` char literals,
//! `;` comments, backquote/unquote (`` ` `` `,` `,@`), and dotted pairs (`a . b`).

use crate::host::{
    el_truthy, CharTable, CtAscii, CtSlot, ElHashTable, ElispHost, Obj, SubCharTable, CT_CHARS,
    CT_SIZE, MAX_CHAR,
};
use fusevm::Value;
use num_bigint::BigInt;
use std::collections::{HashMap, HashSet};

pub fn read_all(h: &mut ElispHost, src: &str) -> Result<Vec<Value>, String> {
    let chars: Vec<char> = src.chars().collect();
    let mut r = Reader::new(chars, 0);
    let mut out = Vec::new();
    loop {
        r.skip_ws();
        if r.pos >= r.chars.len() {
            break;
        }
        // Emacs rebuilds `read_objects_map` for every top-level read, so a
        // label is scoped to ONE form: `#1=(1) #1#` is two reads and the
        // second one is invalid syntax, not a reference back into the first.
        r.labels.clear();
        r.completed.clear();
        r.sub_labels.clear();
        out.push(r.read_form(h)?);
    }
    Ok(out)
}

/// The forms of a source read one at a time, as lread.c's `readevalloop` reads
/// them: each form is read only after the previous one has run, so a file whose
/// tail does not read still runs everything before it.
pub struct FormStream {
    r: Reader,
}

impl FormStream {
    pub fn new(src: &str) -> FormStream {
        FormStream {
            r: Reader::new(src.chars().collect(), 0),
        }
    }

    /// The character index the next read starts at.
    pub fn position(&self) -> usize {
        self.r.pos
    }

    /// Continue reading at character index `position`.
    pub fn seek(&mut self, position: usize) {
        self.r.pos = position;
    }

    /// The next top-level form, or `None` at the end of the source.
    pub fn next_form(&mut self, h: &mut ElispHost) -> Result<Option<Value>, String> {
        self.r.skip_ws();
        if self.r.pos >= self.r.chars.len() {
            return Ok(None);
        }
        // `read_objects_map` is per top-level read (see `read_all`).
        self.r.labels.clear();
        self.r.completed.clear();
        self.r.sub_labels.clear();
        self.r.read_form(h).map(Some)
    }
}

/// Read a single form starting at char index `start`, returning it together
/// with the char index just past it (for `read-from-string`).
pub fn read_one(h: &mut ElispHost, src: &str, start: usize) -> Result<(Value, usize), String> {
    let chars: Vec<char> = src.chars().collect();
    let pos = start.min(chars.len());
    let mut r = Reader::new(chars, pos);
    r.skip_ws();
    if r.pos >= r.chars.len() {
        return Err("end-of-file".into());
    }
    let form = r.read_form(h)?;
    Ok((form, r.pos))
}

/// What a `#@` in the input does (see `Reader::lazy_string_skip`).
enum LazySkip {
    /// Skip to this position and read the next object.
    Skip(usize),
    /// `#@00`: read nil and skip the rest of the input.
    ToEndNil,
    /// The count overflowed: `(invalid-read-syntax "#@")`.
    Overflow,
}

struct Reader {
    chars: Vec<char>,
    pos: usize,
    /// Sorted char-indices of every `\n`, so `line_at` is an O(log n) lookup
    /// instead of rescanning from the start for each form (the DAP needs a
    /// source line for every list it reads).
    newlines: Vec<usize>,
    /// lread.c `read_objects_map`: label number → the object (or, while the
    /// labelled object is still being read, its placeholder cons) that `#N#`
    /// resolves to. Emacs allocates this table fresh per top-level read
    /// (lread.c:2744-2775), so `read_all` clears it between forms and each
    /// `read_one` starts empty.
    labels: HashMap<i64, Value>,
    /// lread.c `read_objects_completed`: the arena ids of objects that came in
    /// through a `#N=`, so `substitute_object_recurse` knows which nodes can be
    /// the entry point of a cycle and must be marked seen before descending.
    completed: HashSet<u32>,
    /// `#N=#^^[…]` labels inside a char-table literal: a sub-char-table is
    /// not a heap object here, so `#N#` copies it.
    sub_labels: HashMap<i64, SubCharTable>,
}

impl Reader {
    fn new(chars: Vec<char>, pos: usize) -> Reader {
        Reader {
            newlines: newline_positions(&chars),
            chars,
            pos,
            labels: HashMap::new(),
            completed: HashSet::new(),
            sub_labels: HashMap::new(),
        }
    }
}

/// Char-indices of every newline in `chars` (ascending), for `Reader::line_at`.
fn newline_positions(chars: &[char]) -> Vec<usize> {
    chars
        .iter()
        .enumerate()
        .filter_map(|(i, &c)| (c == '\n').then_some(i))
        .collect()
}

/// `digit_to_number` (lread.c:3095-3113): the value CHARACTER stands for in
/// RADIX. `None` is the C `-2` — not a digit character in ANY radix, so the
/// literal ends here — and `Some(None)` is the C `-1`: a letter or digit that
/// this radix does not have, which is consumed and invalidates the literal.
#[allow(clippy::unnecessary_wraps)]
fn digit_to_number(c: char, radix: u32) -> Option<Option<u32>> {
    let digit = match c {
        '0'..='9' => c as u32 - '0' as u32,
        'a'..='z' => c as u32 - 'a' as u32 + 10,
        'A'..='Z' => c as u32 - 'A' as u32 + 10,
        _ => return None,
    };
    Some((digit < radix).then_some(digit))
}

fn is_delim(c: char) -> bool {
    c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | '"' | '\'' | '`' | ',' | ';')
}

impl Reader {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }
    /// 1-based source line of char index `pos` (number of preceding newlines + 1).
    fn line_at(&self, pos: usize) -> u32 {
        self.newlines.partition_point(|&p| p < pos) as u32 + 1
    }
    fn peek_at(&self, n: usize) -> Option<char> {
        self.chars.get(self.pos + n).copied()
    }
    /// With the current char a `.`, is it the dotted-pair separator rather than
    /// the start of a symbol/number? Emacs (`lread.c` `read1`) treats `.` as the
    /// separator only when the following char is end-of-input, whitespace, or one
    /// of `"';([#?` `` ` `` `,` — notably NOT `)`/`]`, so `(a .)` and `(.)` read
    /// the `.` as the symbol `\.`, while `.5`/`...`/`a.b` stay atoms.
    fn dot_is_separator(&self) -> bool {
        match self.peek_at(1) {
            None => true,
            Some(c) => {
                c.is_whitespace()
                    || matches!(c, '"' | '\'' | ';' | '(' | '[' | '#' | '?' | '`' | ',')
            }
        }
    }
    fn skip_ws(&mut self) {
        loop {
            match self.peek() {
                Some(c) if c.is_whitespace() => self.pos += 1,
                Some(';') => self.skip_line(),
                // `#!` at the start of a token comments out the rest of the line
                // (a script's shebang), as `;` does.
                Some('#') if self.peek_at(1) == Some('!') => self.skip_line(),
                // `#@NNN` skips the lazily-loaded text after it and reads the
                // next object, which is what whitespace does too. `#@00` and
                // an overflowing count are `read_form`'s to answer.
                Some('#') if self.peek_at(1) == Some('@') => match self.lazy_string_skip() {
                    LazySkip::Skip(end) => self.pos = end,
                    LazySkip::ToEndNil | LazySkip::Overflow => break,
                },
                _ => break,
            }
        }
    }

    /// lread.c `skip_lazy_string` at a `#@`. The count is digits; the character
    /// after them is consumed when the count is positive. The source here is a
    /// string or a buffer, never a file stream, so `skip_dyn_bytes` ignores the
    /// count and skips through the next `\037` (or to the end): the skipped text
    /// is always a dynamic docstring or bytecode string that ends in one.
    fn lazy_string_skip(&self) -> LazySkip {
        let mut pos = self.pos + 2;
        let mut nskip: i64 = 0;
        let mut digits = 0;
        loop {
            match self.chars.get(pos).and_then(|c| c.to_digit(10)) {
                Some(d) => {
                    pos += 1;
                    match nskip.checked_mul(10).and_then(|n| n.checked_add(d as i64)) {
                        Some(n) => nskip = n,
                        None => return LazySkip::Overflow,
                    }
                    digits += 1;
                    if digits == 2 && nskip == 0 {
                        // `#@00` reads as nil and skips to the end.
                        return LazySkip::ToEndNil;
                    }
                }
                None => {
                    if nskip > 0 && pos < self.chars.len() {
                        pos += 1;
                    }
                    break;
                }
            }
        }
        while let Some(&c) = self.chars.get(pos) {
            pos += 1;
            if c == '\x1f' {
                break;
            }
        }
        LazySkip::Skip(pos)
    }

    /// Consume through the end of the current line.
    fn skip_line(&mut self) {
        while let Some(c) = self.peek() {
            self.pos += 1;
            if c == '\n' {
                break;
            }
        }
    }

    /// Read one form. Recursive descent nests one Rust frame per `(`, `[`, `'`,
    /// etc., so deeply-nested input (`((((…))))` thousands deep) would overflow
    /// the fixed OS thread stack. `stacker::maybe_grow` extends the stack on the
    /// same thread when it runs low, so the reader stays unbounded like Emacs's
    /// (which reads 500k-deep nesting without error) while keeping the
    /// thread-local host reachable.
    fn read_form(&mut self, h: &mut ElispHost) -> Result<Value, String> {
        stacker::maybe_grow(128 * 1024, 16 * 1024 * 1024, || self.read_form_inner(h))
    }

    fn read_form_inner(&mut self, h: &mut ElispHost) -> Result<Value, String> {
        self.skip_ws();
        let c = self.peek().ok_or("end-of-file")?;
        match c {
            '(' => self.read_list(h),
            ')' => Err("invalid-read-syntax: )".to_string()),
            // A separator `.` reaching `read_form` is misplaced: the valid dotted
            // position is handled inside `read_list`. Top-level `(read ".")`, a
            // vector element `[a . b]`, or a quoted `'.` all signal invalid syntax.
            '.' if self.dot_is_separator() => Err("invalid-read-syntax: .".to_string()),
            '[' => self.read_vector(h),
            ']' => Err("invalid-read-syntax: ]".to_string()),
            '`' => {
                self.pos += 1;
                let f = self.read_form(h)?;
                Ok(marker(h, "`", f))
            }
            ',' => {
                self.pos += 1;
                if self.peek() == Some('@') {
                    self.pos += 1;
                    let f = self.read_form(h)?;
                    Ok(marker(h, ",@", f))
                } else {
                    let f = self.read_form(h)?;
                    Ok(marker(h, ",", f))
                }
            }
            // A string LITERAL is an object, allocated once by the reader: Emacs
            // has no pure space since 30, so `(progn (defun f () "ab")
            // (aset (f) 0 ?z) (f))` answers "zb" — the literal a function
            // returns is one mutable cell, not a fresh copy per evaluation.
            // `read_string` builds the text as a transient; promoting it here
            // means every string that reaches the compiler is already a cell.
            '"' => {
                let s = self.read_string()?;
                Ok(h.promote_string(s))
            }
            '?' => self.read_char_literal(),
            '\'' => {
                self.pos += 1;
                let f = self.read_form(h)?;
                Ok(quoted(h, "quote", f))
            }
            '#' if self.peek_at(1) == Some('\'') => {
                self.pos += 2;
                let f = self.read_form(h)?;
                Ok(quoted(h, "function", f))
            }
            // #s(hash-table …) / #s(RECORD …) literal.
            '#' if self.peek_at(1) == Some('s') && self.peek_at(2) == Some('(') => {
                self.pos += 2;
                self.read_record(h)
            }
            // `#s` not followed by `(`: `invalid_syntax_with_buffer`, whose
            // buffer holds the character read after the `s`.
            '#' if self.peek_at(1) == Some('s') => Err(match self.peek_at(2) {
                Some(c) => format!("invalid-read-syntax: #s{c}"),
                None => "invalid-read-syntax: #s".to_string(),
            }),
            '#' if self.peek_at(1) == Some('^') => self.read_char_table_literal(h),
            // `#$` is the value of `load-file-name` (`Vload_file_name`).
            '#' if self.peek_at(1) == Some('$') => {
                self.pos += 2;
                let sym = h.intern("load-file-name");
                Ok(h.get_value(&sym).unwrap_or(Value::Undef))
            }
            // `#@NNN` reaching here is `#@00` (nil, and the rest of the input is
            // skipped) or a count that overflows; `skip_ws` skipped every other.
            '#' if self.peek_at(1) == Some('@') => match self.lazy_string_skip() {
                LazySkip::ToEndNil => {
                    self.pos = self.chars.len();
                    Ok(Value::Undef)
                }
                _ => Err("invalid-read-syntax: #@".to_string()),
            },
            // #&N"…" — a bool-vector literal.
            '#' if self.peek_at(1) == Some('&') => self.read_bool_vector(h),
            // #("string" START END PLIST …) — a string with text-property intervals.
            '#' if self.peek_at(1) == Some('(') => {
                self.pos += 1;
                self.read_propertized_string(h)
            }
            '#' if matches!(
                self.peek_at(1),
                Some('x' | 'X' | 'o' | 'O' | 'b' | 'B' | '0'..='9')
            ) =>
            {
                self.read_radix(h)
            }
            // `##` is the interned symbol whose name is empty:
            // `(eq (read "##") (intern ""))` is t. It reached `read_atom` and
            // came back as a two-character symbol named "##".
            '#' if self.peek_at(1) == Some('#') => {
                self.pos += 2;
                Ok(h.intern(""))
            }
            // `#_NAME` is the symbol NAME read without shorthand expansion. The
            // token is always a symbol (`#_1` is the symbol named "1") and may be
            // empty (`#_` alone is `##`).
            '#' if self.peek_at(1) == Some('_') => {
                self.pos += 2;
                let mut name = String::new();
                while let Some(c) = self.peek() {
                    if c == '\\' {
                        self.pos += 1;
                        name.push(self.peek().ok_or("end-of-file")?);
                    } else if is_delim(c) {
                        break;
                    } else {
                        name.push(c);
                    }
                    self.pos += 1;
                }
                Ok(h.intern(&name))
            }
            // `#:NAME` is an *uninterned* symbol named NAME — `read_atom` used to
            // produce an interned one whose name still carried the `#:`.
            '#' if self.peek_at(1) == Some(':') => {
                self.pos += 2;
                let mut name = String::new();
                while let Some(c) = self.peek() {
                    if is_delim(c) {
                        break;
                    }
                    name.push(c);
                    self.pos += 1;
                }
                Ok(h.make_symbol(&name))
            }
            // Every other `#` dispatch is invalid syntax, and the datum is the
            // `#` together with the character that followed it (just `"#"` at end
            // of input). Falling through to `read_atom` silently produced a
            // symbol named `#z` / `#` instead of signalling.
            '#' => Err(match self.peek_at(1) {
                Some(c2) => format!("invalid-read-syntax: #{c2}"),
                None => "invalid-read-syntax: #".to_string(),
            }),
            _ => self.read_atom(h),
        }
    }

    fn read_list(&mut self, h: &mut ElispHost) -> Result<Value, String> {
        // Line of the opening `(`, recorded on the resulting head cons so the
        // compiler can emit a DAP statement marker for this form.
        let line = self.line_at(self.pos);
        self.pos += 1; // consume '('
        let mut items = Vec::new();
        loop {
            self.skip_ws();
            match self.peek() {
                None => return Err("end-of-file".to_string()),
                Some(')') => {
                    self.pos += 1;
                    break;
                }
                Some('.') if self.dot_is_separator() => {
                    // dotted tail: (a b . c). A separator `.` with no preceding car
                    // (`(. a)`) is invalid read syntax; so is a missing cdr (`(a . )`)
                    // or a second `.`/extra form before the close (`(a . b . c)`).
                    if items.is_empty() {
                        return Err("invalid-read-syntax: .".to_string());
                    }
                    self.pos += 1; // consume '.'
                    self.skip_ws();
                    if self.peek() == Some(')') {
                        return Err("invalid-read-syntax: )".to_string());
                    }
                    let tail = self.read_form(h)?;
                    self.skip_ws();
                    if self.peek() != Some(')') {
                        return Err("invalid-read-syntax: expected )".to_string());
                    }
                    self.pos += 1;
                    let mut acc = tail;
                    for x in items.into_iter().rev() {
                        acc = h.cons(x, acc);
                    }
                    h.record_form_line(&acc, line);
                    return Ok(acc);
                }
                _ => items.push(self.read_form(h)?),
            }
        }
        let form = h.list_from(items);
        h.record_form_line(&form, line);
        Ok(form)
    }

    fn read_vector(&mut self, h: &mut ElispHost) -> Result<Value, String> {
        self.pos += 1; // consume '['
        let mut items = Vec::new();
        loop {
            self.skip_ws();
            match self.peek() {
                None => return Err("end-of-file".to_string()),
                Some(']') => {
                    self.pos += 1;
                    break;
                }
                // A vector literal is self-evaluating; its elements are read
                // verbatim (not evaluated), matching elisp `[a b c]` semantics.
                _ => items.push(self.read_form(h)?),
            }
        }
        Ok(h.alloc(Obj::Vector(items)))
    }

    fn read_string(&mut self) -> Result<Value, String> {
        self.pos += 1;
        let mut s = String::new();
        loop {
            match self.peek() {
                None => return Err("end-of-file".to_string()),
                Some('"') => {
                    self.pos += 1;
                    break;
                }
                Some('\\') => {
                    self.pos += 1;
                    let e = self.peek().ok_or("end-of-file")?;
                    let dash = self.peek_at(1) == Some('-');
                    let scalar = match e {
                        // Control: `\^X` and `\C-X` fold like char literals. The
                        // target is read as a plain char (or nested escape), not
                        // re-interpreted as an escape letter (so `\^a` is C-a, not
                        // control of the bell `\a`).
                        '^' => {
                            self.pos += 1;
                            apply_control(self.read_control_target()?)
                        }
                        'C' if dash => {
                            self.pos += 2;
                            apply_control(self.read_control_target()?)
                        }
                        // `\M-X` sets bit 7 of the (unibyte) character, as
                        // lread.c does for a meta-modified escape in a string.
                        'M' if dash => {
                            self.pos += 2;
                            let target = self.read_control_target()?;
                            if !(0..128).contains(&target) {
                                return Err(
                                    "invalid-read-syntax: Invalid modifier in string".to_string()
                                );
                            }
                            target | 0x80
                        }
                        // `\s` (not `\s-`) is the space character.
                        's' if !dash => {
                            self.pos += 1;
                            32
                        }
                        // `\<newline>` (line continuation) and `\ ` are both elided
                        // in a string literal (lread.c read_string_literal).
                        '\n' | ' ' => {
                            self.pos += 1;
                            continue;
                        }
                        // elisprs strings hold no raw bytes: a raw-byte escape
                        // keeps the character of the same code, as before.
                        _ => match self.read_escape_scalar()? {
                            r if (BYTE8_OFFSET + 0x80..=BYTE8_OFFSET + 0xff).contains(&r) => {
                                r - BYTE8_OFFSET
                            }
                            r => r,
                        },
                    };
                    match char::from_u32(scalar as u32) {
                        Some(c) => s.push(c),
                        None => return Err(format!("invalid character code {scalar} in string")),
                    }
                }
                Some(c) => {
                    self.pos += 1;
                    s.push(c);
                }
            }
        }
        Ok(Value::str(s))
    }

    fn read_char_literal(&mut self) -> Result<Value, String> {
        self.pos += 1; // consume '?'
        let ch = self.read_char_spec()?;
        // A raw-byte character stands for its byte (`CHAR_TO_BYTE8`), keeping
        // any modifier bits.
        let ch = match ch & !C_MODMASK {
            c if c >= BYTE8_OFFSET + 0x80 => (c - BYTE8_OFFSET) | (ch & C_MODMASK),
            _ => ch,
        };
        // lread.c `read_char_literal`: the character must be followed by a
        // delimiter, so `?ab` is not 97 followed by the symbol `b`.
        match self.peek() {
            Some(c)
                if !(c as u32 <= 32
                    || matches!(
                        c,
                        '"' | '\'' | ';' | '(' | ')' | '[' | ']' | '#' | '?' | '`' | ',' | '.'
                    )) =>
            {
                Err("invalid-read-syntax: ?".to_string())
            }
            _ => Ok(Value::Int(ch)),
        }
    }

    /// Read one character specification (after `?`), honoring the modifier
    /// prefixes `\C-` / `\^` (control), `\M-` (meta), `\S-` (shift), `\H-`,
    /// `\s-`, `\A-`, which may nest: `?\C-\M-a` => control+meta a.
    fn read_char_spec(&mut self) -> Result<i64, String> {
        let c = self.peek().ok_or("end-of-file")?;
        self.pos += 1;
        if c != '\\' {
            return Ok(c as i64);
        }
        let e = self.peek().ok_or("end-of-file")?;
        let dash = self.peek_at(1) == Some('-');
        match e {
            'C' if dash => {
                self.pos += 2;
                Ok(apply_control(self.read_char_spec()?))
            }
            '^' => {
                self.pos += 1;
                Ok(apply_control(self.read_char_spec()?))
            }
            'M' if dash => {
                self.pos += 2;
                Ok(self.read_char_spec()? | C_META)
            }
            'S' if dash => {
                self.pos += 2;
                Ok(self.read_char_spec()? | C_SHIFT)
            }
            'H' if dash => {
                self.pos += 2;
                Ok(self.read_char_spec()? | C_HYPER)
            }
            's' if dash => {
                self.pos += 2;
                Ok(self.read_char_spec()? | C_SUPER)
            }
            'A' if dash => {
                self.pos += 2;
                Ok(self.read_char_spec()? | C_ALT)
            }
            // `?\s` not followed by `-` is the space character.
            's' => {
                self.pos += 1;
                Ok(32)
            }
            // `\xHH…` / `\uHHHH` / `\U00HHHHHH` / octal `\OOO` / named escapes.
            _ => self.read_escape_scalar(),
        }
    }

    /// Read a numeric/named escape, `self.pos` pointing at the char right after
    /// the backslash: hex `xHH…`, unicode `uHHHH` / `U00HHHHHH`, octal `OOO`
    /// (1–3 digits), or a single-letter escape via `unescape`.
    fn read_escape_scalar(&mut self) -> Result<i64, String> {
        let e = self.peek().ok_or("end-of-file")?;
        match e {
            // lread.c `read_char_escape`, `case 'x'`: any number of hex digits,
            // up to `CHAR_META | (CHAR_META - 1)` (values carry modifier bits),
            // and one or two digits naming 0x80..0xff are a raw byte.
            'x' => {
                self.pos += 1;
                let mut n: i64 = 0;
                let mut count = 0;
                while let Some(d) = self.peek().and_then(|c| c.to_digit(16)) {
                    n = n * 16 + d as i64;
                    self.pos += 1;
                    if n > C_META | (C_META - 1) {
                        return Err(format!("error: Hex character out of range: \\x{n:x}..."));
                    }
                    count += usize::from(count < 3);
                }
                if count == 0 {
                    return Err(
                        "error: Invalid escape char syntax: \\x not followed by hex digit"
                            .to_string(),
                    );
                }
                if count < 3 && n >= 0x80 {
                    n += BYTE8_OFFSET;
                }
                Ok(n)
            }
            'u' => {
                self.pos += 1;
                self.read_fixed_hex(4)
            }
            'U' => {
                self.pos += 1;
                self.read_fixed_hex(8)
            }
            // `case 'N'`: `\N{NAME}`, where NAME collapses runs of whitespace,
            // is ASCII, and is either `U+HEX` or a Unicode character name.
            'N' => {
                self.pos += 1;
                if self.peek() != Some('{') {
                    return Err("invalid-read-syntax: Expected opening brace after \\N".to_string());
                }
                self.pos += 1;
                let mut name = String::new();
                let mut whitespace = false;
                loop {
                    let c = self.peek().ok_or("end-of-file")?;
                    self.pos += 1;
                    if c == '}' {
                        break;
                    }
                    if c as u32 >= 0x80 {
                        return Err(format!(
                            "invalid-read-syntax: Invalid character U+{:04X} in character name",
                            c as u32
                        ));
                    }
                    let c = if c.is_ascii_whitespace() || c == '\x0b' {
                        if whitespace {
                            continue;
                        }
                        whitespace = true;
                        ' '
                    } else {
                        whitespace = false;
                        c
                    };
                    name.push(c);
                    if name.len() >= 201 {
                        return Err("invalid-read-syntax: Character name too long".to_string());
                    }
                }
                if name.is_empty() {
                    return Err("invalid-read-syntax: Empty character name".to_string());
                }
                // `character_name_to_code`: "U+" is `string_to_number` of the
                // rest in base 16, which must consume all of it and name a
                // Unicode scalar value.
                match name.strip_prefix("U+") {
                    Some(hex) => match i64::from_str_radix(hex, 16) {
                        Ok(n)
                            if !hex.starts_with(['+', '-'])
                                && (0..=0x10FFFF).contains(&n)
                                && !(0xD800..=0xDFFF).contains(&n) =>
                        {
                            Ok(n)
                        }
                        _ => Err(format!("invalid-read-syntax: \\N{{{name}}}")),
                    },
                    None => Err(format!("unsupported character name: {name}")),
                }
            }
            '0'..='7' => {
                let mut n: i64 = 0;
                let mut count = 0;
                while count < 3 {
                    match self.peek().and_then(|c| c.to_digit(8)) {
                        Some(d) => {
                            n = n * 8 + d as i64;
                            self.pos += 1;
                            count += 1;
                        }
                        None => break,
                    }
                }
                Ok(n)
            }
            other => {
                self.pos += 1;
                Ok(unescape(other) as i64)
            }
        }
    }

    /// Read the target of a control prefix (`\^`/`\C-`): a plain character, or a
    /// nested `\…` escape if the next char is a backslash.
    fn read_control_target(&mut self) -> Result<i64, String> {
        let nc = self.peek().ok_or("unterminated escape")?;
        if nc == '\\' {
            self.pos += 1;
            self.read_escape_scalar()
        } else {
            self.pos += 1;
            Ok(nc as i64)
        }
    }

    /// lread.c's `\u` / `\U`: exactly `n` hex digits naming a Unicode scalar
    /// value, with its three diagnostics.
    fn read_fixed_hex(&mut self, n: usize) -> Result<i64, String> {
        let letter = if n == 4 { 'u' } else { 'U' };
        let mut val: u32 = 0;
        for _ in 0..n {
            let Some(c) = self.peek() else {
                return Err(format!(
                    "error: Malformed Unicode escape: \\{letter}{val:x}"
                ));
            };
            self.pos += 1;
            let Some(d) = c.to_digit(16) else {
                return Err(format!(
                    "error: Non-hex character used for Unicode escape: {c} ({})",
                    c as u32
                ));
            };
            val = (val << 4) + d;
        }
        if val > 0x10FFFF {
            return Err(format!("error: Non-Unicode character: 0x{val:x}"));
        }
        Ok(i64::from(val))
    }

    /// Read a `#`-then-digits form: `#NNr…` (a radix-N integer, e.g. `#16rFF`),
    /// `#N=OBJ` (label OBJ with N) or `#N#` (the object labelled N). `#x1f` /
    /// `#b101` / `#o17` (and uppercase) come here too, as the fixed-base
    /// spellings of the radix form.
    ///
    /// Port of `read0`'s `case '#'` digit arm (lread.c:4225-4289, emacs-30.2):
    /// the digits are scanned first and the character that ENDS them picks the
    /// form, which is why `#1r0` is a radix error and `#1=` is not.
    fn read_radix(&mut self, h: &mut ElispHost) -> Result<Value, String> {
        self.pos += 1; // consume '#'
        let c = self.peek().ok_or("unterminated radix literal")?;
        let base: u32 = match c {
            'x' | 'X' => {
                self.pos += 1;
                16
            }
            'o' | 'O' => {
                self.pos += 1;
                8
            }
            'b' | 'B' => {
                self.pos += 1;
                2
            }
            '0'..='9' => {
                // lread.c:4226-4237. The first digit is already consumed by the
                // dispatch; each further character is read and APPENDED TO THE
                // ERROR BUFFER before it is tested, which is why an overflowing
                // `#99999999999999999999=` reports `#9999999999999999999` — the
                // digits up to and including the one that overflowed, and no `=`.
                let dstart = self.pos;
                let mut n: i64 = c.to_digit(10).unwrap_or(0) as i64;
                self.pos += 1;
                let ended: char;
                loop {
                    let Some(ch) = self.peek() else {
                        return Err(self.hash_syntax_err(dstart));
                    };
                    self.pos += 1;
                    let Some(d) = ch.to_digit(10) else {
                        ended = ch;
                        break;
                    };
                    match n.checked_mul(10).and_then(|v| v.checked_add(d as i64)) {
                        Some(v) => n = v,
                        None => return Err(self.hash_syntax_err(dstart)),
                    }
                }
                // `#N=` and `#N#` are syntax only while `read-circle` is non-nil.
                let read_circle = {
                    let sym = h.intern("read-circle");
                    h.get_value(&sym).map(|v| el_truthy(&v)).unwrap_or(true)
                };
                match ended {
                    // `#NrDIGITS` — a radix-N integer.
                    //
                    // ORACLE DRIFT, pinned to 30.2. The gate here is
                    // `if (n < 0 || n > 36)` in emacs-30.2 (lread.c:4241-4242)
                    // and `if (n < 2 || n > 36)` in emacs-31.1 (lread.c:4026-4027),
                    // so radix 0 and 1 reach `read_integer` on the pin and are
                    // rejected at the gate on 31.1. The two agree on every
                    // spelling whose digits the radix cannot supply — `#1r1` is
                    // `integer, radix 1` either way — and differ only for `#0r0`
                    // and `#1r0`, where 30.2 goes on to `string_to_number`.
                    // `n` is built from digits, so it is never negative; the
                    // lower half of the 30.2 test can never fire.
                    'r' | 'R' => {
                        if n > 36 {
                            return Err(format!("invalid-read-syntax: integer, radix {n}"));
                        }
                        return self.read_integer(h, n as u32);
                    }
                    // `#N=OBJ` — assign number N to OBJ.
                    '=' if n <= crate::host::MOST_POSITIVE_FIXNUM && read_circle => {
                        return self.read_labelled(h, n);
                    }
                    // `#N#` — a reference to the object already numbered N.
                    '#' if n <= crate::host::MOST_POSITIVE_FIXNUM && read_circle => {
                        return self
                            .labels
                            .get(&n)
                            .cloned()
                            .ok_or_else(|| self.hash_syntax_err(dstart));
                    }
                    _ => return Err(self.hash_syntax_err(dstart)),
                }
            }
            _ => return Err(format!("unsupported reader macro #{c}")),
        };
        self.read_integer(h, base)
    }

    /// `invalid_syntax (read_buffer, …)` for the `#`-then-digits form
    /// (lread.c:3931-3935): the datum is every character the reader had buffered,
    /// which is the `#`, the digits scanned so far, and the character that ended
    /// them — `self.pos` already stands past that character. `dstart` is the index
    /// of the first digit.
    fn hash_syntax_err(&self, dstart: usize) -> String {
        let seen: String = self.chars[dstart..self.pos].iter().collect();
        format!("invalid-read-syntax: #{seen}")
    }

    /// Port of `read_integer` (lread.c:3129-3185): the digits of a radix-RADIX
    /// integer, with an optional leading sign.
    ///
    /// The loop runs while `digit_to_number` is `>= -1`, which is the whole of the
    /// behaviour worth porting: `-1` is "a letter or digit that this radix does
    /// not have" — it is CONSUMED and marks the literal invalid — while `-2` is
    /// "not a digit character at all", which ends the literal without consuming
    /// it. So `#x1.5` reads the integer `1` and leaves `.5` for the next read,
    /// where scanning to the next delimiter instead made the whole `1.5` a bad
    /// token, and `#2r2` is an error rather than the integer `2`.
    ///
    /// A failure is always `invalid-read-syntax` with `invalid_radix_integer`'s
    /// text (lread.c:3115-3122) — the radix, never the digits — so a radix of 0
    /// or 1, which no digit can satisfy, reports the same way `#2r2` does.
    fn read_integer(&mut self, h: &mut ElispHost, radix: u32) -> Result<Value, String> {
        let bad = || format!("invalid-read-syntax: integer, radix {radix}");
        let mut digits = String::new();
        // `-1` is lread.c's "incomplete": no digit has been accepted yet.
        let mut valid: i8 = -1;
        let mut sign = 1i64;
        let mut c = self.peek();
        if c == Some('-') || c == Some('+') {
            if c == Some('-') {
                sign = -1;
            }
            self.pos += 1;
            c = self.peek();
        }
        if c == Some('0') {
            digits.push('0');
            valid = 1;
            // "Ignore redundant leading zeros, so the buffer doesn't fill up
            // with them" (lread.c:3152-3156).
            loop {
                self.pos += 1;
                c = self.peek();
                if c != Some('0') {
                    break;
                }
            }
        }
        while let Some(ch) = c {
            match digit_to_number(ch, radix) {
                None => break,
                Some(d) => {
                    if d.is_none() {
                        valid = 0;
                    }
                    if valid < 0 {
                        valid = 1;
                    }
                    digits.push(ch);
                }
            }
            self.pos += 1;
            c = self.peek();
        }
        if valid != 1 {
            return Err(bad());
        }
        // `string_to_number (buffer, radix, NULL)` with a radix under 2, which
        // only 30.2's gate lets through and only for the all-zeros spelling the
        // leading-zero branch above accepted. `string_to_number` reads its own
        // leading digit with the same `digit_to_number`: in radix 1 a `0` is
        // still digit 0, so the value is 0, and in radix 0 nothing is a digit,
        // so there is no numeric prefix and the result is nil.
        if radix < 2 {
            return Ok(if radix == 1 {
                h.make_integer(BigInt::from(0))
            } else {
                Value::Undef
            });
        }
        // An integer literal has no width limit: `#xFFFFFFFFFFFFFFFF` is a bignum
        // in Emacs, not a reader error, so parse into a `BigInt` and let
        // `make_integer` decide whether it fits a fixnum.
        let n = BigInt::parse_bytes(digits.as_bytes(), radix).ok_or_else(bad)?;
        Ok(h.make_integer(n * sign))
    }

    /// `#N=OBJ` — read OBJ and give it label N. Port of `read0`'s `RE_numbered`
    /// push (lread.c:4248-4268) and the matching pop (lread.c:4552-4606).
    ///
    /// The label has to be resolvable *while* OBJ is still being read, or
    /// `#1=(1 2 . #1#)` could not name its own tail. Emacs binds the number to a
    /// fresh placeholder cons first, reads OBJ with that in the table, and then
    /// closes the loop one of two ways:
    ///
    /// * OBJ is a cons — the placeholder is already a cons, so Emacs repurposes
    ///   it: copy OBJ's car and cdr into the placeholder and hand the
    ///   *placeholder* back as the value. Every `#N#` inside OBJ already points
    ///   at it, so nothing needs rewriting.
    /// * OBJ is anything else — the placeholder cannot become it, so every
    ///   reference to the placeholder inside OBJ is rewritten to OBJ
    ///   ([`Reader::substitute`]) and the table is repointed at OBJ.
    fn read_labelled(&mut self, h: &mut ElispHost, n: i64) -> Result<Value, String> {
        let placeholder = h.cons(Value::Undef, Value::Undef);
        let Value::Obj(ph_id) = placeholder else {
            return Err("invalid-read-syntax: #".to_string());
        };
        self.labels.insert(n, placeholder.clone());
        let obj = self.read_form(h)?;
        let obj_cons = matches!(h.obj(&obj), Some(Obj::Cons(_, _)));
        if obj_cons {
            if obj == placeholder {
                // lread.c:4558-4560 — "Catch silly games like #1=#1#".
                return Err("invalid-read-syntax: nonsensical self-reference".to_string());
            }
            let Some(Obj::Cons(car, cdr)) = h.obj(&obj) else {
                return Err("invalid-read-syntax: #".to_string());
            };
            let (car, cdr) = (car.clone(), cdr.clone());
            if let Some(Obj::Cons(a, d)) = h.arena.get_mut(ph_id as usize) {
                *a = car;
                *d = cdr;
            }
            self.completed.insert(ph_id);
            return Ok(placeholder);
        }
        // lread.c:4582-4583 — a symbol, a number or a string with no text
        // properties cannot contain another object, so it can never be the entry
        // point of a cycle and is not recorded.
        if let Value::Obj(id) = &obj {
            if Reader::can_contain(h, &obj) {
                self.completed.insert(*id);
            }
        }
        let mut seen: HashSet<u32> = HashSet::new();
        self.substitute(h, &obj, ph_id, &obj.clone(), &mut seen);
        self.labels.insert(n, obj.clone());
        Ok(obj)
    }

    /// lread.c:4582-4583 / 4641-4644: can this object hold a reference to
    /// another one? Symbols, numbers and property-free strings cannot.
    fn can_contain(h: &ElispHost, v: &Value) -> bool {
        match h.obj(v) {
            Some(Obj::Symbol(_)) => false,
            Some(Obj::Str(a)) => h
                .string_props_vec(a)
                .is_some_and(|p| p.iter().any(el_truthy)),
            Some(_) => true,
            None => false,
        }
    }

    /// Port of `substitute_object_recurse` (lread.c:4632-4708): inside `subtree`,
    /// replace every reference to the placeholder at `ph_id` with `object`.
    ///
    /// `seen` is `subst->seen`: a node is remembered only when it is in
    /// `completed` — i.e. only a node that arrived through a `#N=` can close a
    /// cycle — which is what keeps the walk finite without paying a set insert
    /// per node.
    ///
    /// The containers walked are the ones the reader can BUILD: conses, vectors,
    /// records and a string's text-property intervals. A hash table is
    /// deliberately not walked, which is not an omission: measured on the
    /// installed Emacs, `#1=#s(hash-table data (a #1#))` reads back as
    /// `#s(hash-table data (a (nil)))` — Emacs leaves the raw placeholder cons in
    /// the table, because `substitute_object_recurse` walks the hash table's
    /// pseudovector *header* slots and not its key/value storage.
    fn substitute(
        &self,
        h: &mut ElispHost,
        object: &Value,
        ph_id: u32,
        subtree: &Value,
        seen: &mut HashSet<u32>,
    ) -> Value {
        let Value::Obj(id) = *subtree else {
            return subtree.clone();
        };
        if id == ph_id {
            return object.clone();
        }
        if !Reader::can_contain(h, subtree) {
            return subtree.clone();
        }
        if seen.contains(&id) {
            return subtree.clone();
        }
        if self.completed.contains(&id) {
            seen.insert(id);
        }
        match h.arena.get(id as usize) {
            Some(Obj::Cons(car, cdr)) => {
                let (car, cdr) = (car.clone(), cdr.clone());
                let car = self.substitute(h, object, ph_id, &car, seen);
                let cdr = self.substitute(h, object, ph_id, &cdr, seen);
                if let Some(Obj::Cons(a, d)) = h.arena.get_mut(id as usize) {
                    *a = car;
                    *d = cdr;
                }
            }
            Some(Obj::Vector(items)) | Some(Obj::Record(items)) => {
                let items = items.clone();
                let next: Vec<Value> = items
                    .iter()
                    .map(|x| self.substitute(h, object, ph_id, x, seen))
                    .collect();
                match h.arena.get_mut(id as usize) {
                    Some(Obj::Vector(slots)) | Some(Obj::Record(slots)) => *slots = next,
                    _ => {}
                }
            }
            // lread.c:4693-4702 — a string recurses into each interval's plist.
            Some(Obj::Str(a)) => {
                let a = a.clone();
                if let Some(props) = h.string_props_vec(&a) {
                    let next: Vec<Value> = props
                        .iter()
                        .map(|x| self.substitute(h, object, ph_id, x, seen))
                        .collect();
                    h.string_set_props_vec(&a, next);
                }
            }
            _ => {}
        }
        subtree.clone()
    }

    /// Read a `#s(…)` literal: a hash-table (`#s(hash-table test … data (k v …))`)
    /// or a record (`#s(NAME slot…)`, an `Obj::Record` with NAME in slot 0).
    /// `self.pos` is at the `(`.
    fn read_record(&mut self, h: &mut ElispHost) -> Result<Value, String> {
        let lst = self.read_list(h)?;
        let items = h.list_vec(&lst).ok_or("malformed #s(...) literal")?;
        // lread.c `RE_record`: `#s()` is `invalid_syntax ("#s")`.
        if items.is_empty() {
            return Err("invalid-read-syntax: #s".to_string());
        }
        if h.sym_name(&items[0]).as_deref() == Some("hash-table") {
            let mut test = 1u8; // eql
            let mut weakness = Value::Undef;
            let mut data: Vec<Value> = Vec::new();
            let mut i = 1;
            while i + 1 < items.len() {
                match h.sym_name(&items[i]).as_deref() {
                    Some("weakness") => {
                        weakness = crate::builtins::hash_table_weakness_arg(h, &items[i + 1])?;
                    }
                    Some("test") => {
                        test = match h.sym_name(&items[i + 1]).as_deref() {
                            Some("eq") => 0,
                            Some("equal") => 2,
                            _ => 1,
                        };
                    }
                    Some("data") => data = h.list_vec(&items[i + 1]).unwrap_or_default(),
                    _ => {}
                }
                i += 2;
            }
            // Built without an index: the reader has no `hash_key`, so the
            // table arrives the way a deserialized one does and the first
            // lookup indexes it (see `ElHashTable::needs_index`).
            let mut slots = Vec::new();
            let mut j = 0;
            while j + 1 < data.len() {
                slots.push(Some((data[j].clone(), data[j + 1].clone())));
                j += 2;
            }
            let size = slots.len();
            Ok(h.alloc(Obj::HashTable(ElHashTable::from_slots(
                test,
                slots,
                Vec::new(),
                size,
                weakness,
            ))))
        } else {
            // A record literal `#s(TYPE slot…)`: `record_from_list` keeps slot
            // 0 exactly as written, whatever object it is.
            Ok(h.alloc(Obj::Record(items)))
        }
    }

    /// Read a `#("STRING" START END PLIST …)` propertized-string literal.
    /// `self.pos` is at the `(`.
    ///
    /// Port of lread.c `read1`'s `#(` arm: read the string, then read triples
    /// until the closing paren, applying each with `Fset_text_properties`. A
    /// first element that is not a string — including `#()` — is
    /// `invalid-read-syntax "#"`, and a trailing group of one or two elements is
    /// `invalid-read-syntax "Invalid string property list"`. Both diagnostics are
    /// lread.c's own text.
    ///
    /// The properties matter beyond `read`: `make_error_object` reconstructs a
    /// condition's DATA by re-reading the printed message, so dropping them here
    /// made `(car (propertize "foo" 'a 1))` report
    /// `(wrong-type-argument listp "foo")` where Emacs reports
    /// `(wrong-type-argument listp #("foo" 0 3 (a 1)))`.
    fn read_propertized_string(&mut self, h: &mut ElispHost) -> Result<Value, String> {
        let lst = self.read_list(h)?;
        let items = h
            .list_vec(&lst)
            .ok_or_else(|| "invalid-read-syntax: #".to_string())?;
        let Some(head) = items.first().cloned() else {
            return Err("invalid-read-syntax: #".to_string());
        };
        let Some(s) = h.str_arc(&head) else {
            return Err("invalid-read-syntax: #".to_string());
        };
        let len = s.chars().count() as i64;
        let mut rest = &items[1..];
        while !rest.is_empty() {
            if rest.len() < 3 {
                return Err("invalid-read-syntax: Invalid string property list".to_string());
            }
            let (beg, end) = (int_or_marker(h, &rest[0])?, int_or_marker(h, &rest[1])?);
            let plist = validate_plist(h, &rest[2])?;
            rest = &rest[3..];
            // textprop.c `validate_interval_range`: an inverted range is swapped
            // before the bounds check, and the check reports the *swapped* pair.
            let (lo, hi) = if beg > end { (end, beg) } else { (beg, end) };
            if !(0 <= lo && lo <= hi && hi <= len) {
                return Err(format!("args-out-of-range: {lo} {hi}"));
            }
            if lo != hi {
                h.string_set_props(&s, lo as usize, hi as usize, &plist);
            }
        }
        Ok(head)
    }

    /// Read a `#&N"PACKED"` bool-vector literal: N is the bit count, PACKED a
    /// unibyte string of `ceil(N/8)` bytes holding the bits LSB-first. `self.pos`
    /// is at the leading `#`.
    fn read_bool_vector(&mut self, h: &mut ElispHost) -> Result<Value, String> {
        self.pos += 2; // consume `#&`
        let mut num = String::new();
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() {
                num.push(c);
                self.pos += 1;
            } else {
                break;
            }
        }
        let len: usize = num
            .parse()
            .map_err(|_| "invalid-read-syntax: #&".to_string())?;
        if self.peek() != Some('"') {
            return Err("invalid-read-syntax: #&".to_string());
        }
        // The packed byte string reads with normal string-escape rules (`\OOO`
        // octal for bytes >= 128); each resulting code point is one packed byte.
        let packed: Vec<u32> = match self.read_string()? {
            Value::Str(s) => s.chars().map(|c| c as u32).collect(),
            _ => unreachable!("read_string returns a transient string"),
        };
        let mut bits = Vec::with_capacity(len);
        for i in 0..len {
            let byte = packed.get(i / 8).copied().unwrap_or(0);
            bits.push((byte >> (i % 8)) & 1 == 1);
        }
        Ok(h.alloc(Obj::BoolVector(bits)))
    }

    fn read_atom(&mut self, h: &mut ElispHost) -> Result<Value, String> {
        let mut tok = String::new();
        // A `\` escapes the next char into the symbol name (so `foo\ bar`, `\,`,
        // `\#x` are single symbols). Any escape also forces the token to be a
        // symbol — never a number or `nil`/`t`.
        let mut had_escape = false;
        while let Some(c) = self.peek() {
            if c == '\\' {
                self.pos += 1;
                match self.peek() {
                    Some(e) => {
                        tok.push(e);
                        self.pos += 1;
                        had_escape = true;
                    }
                    None => return Err("end-of-file".to_string()),
                }
            } else if is_delim(c) {
                break;
            } else {
                tok.push(c);
                self.pos += 1;
            }
        }
        if had_escape {
            Ok(h.intern(&tok))
        } else {
            Ok(classify(h, &tok))
        }
    }
}

/// `CHECK_FIXNUM_COERCE_MARKER`: an interval bound is an integer or a marker,
/// and anything else is `(wrong-type-argument integer-or-marker-p X)`.
fn int_or_marker(h: &ElispHost, v: &Value) -> Result<i64, String> {
    match v {
        Value::Int(n) => Ok(*n),
        _ => match h.marker_position(v) {
            Some(p) => Ok(p as i64),
            None => Err(format!(
                "wrong-type-argument: integer-or-marker-p {}",
                h.print(v, true)
            )),
        },
    }
}

/// textprop.c `validate_plist`: nil and an even-length list pass through, an
/// odd-length list is `error "Odd length text property list"`, and a non-list is
/// wrapped as the single pair `(PLIST nil)`.
fn validate_plist(h: &mut ElispHost, v: &Value) -> Result<Value, String> {
    if !el_truthy(v) {
        return Ok(Value::Undef);
    }
    if matches!(h.obj(v), Some(Obj::Cons(..))) {
        let mut tail = v.clone();
        while let Some(Obj::Cons(_, d)) = h.obj(&tail) {
            let d = d.clone();
            let Some(Obj::Cons(_, d2)) = h.obj(&d) else {
                return Err("error: Odd length text property list".to_string());
            };
            tail = d2.clone();
        }
        return Ok(v.clone());
    }
    let nil = h.cons(Value::Undef, Value::Undef);
    Ok(h.cons(v.clone(), nil))
}

fn quoted(h: &mut ElispHost, head: &str, form: Value) -> Value {
    let q = h.intern(head);
    h.list_from(vec![q, form])
}

/// Build `(NAME FORM)` for the reader constructs `` ` ``, `,` and `,@`, which
/// Emacs reads as `` (\` FORM) ``, `(\, FORM)` and `(\,@ FORM)`; the `` \` ``
/// macro (`crate::backquote`) expands them.
fn marker(h: &mut ElispHost, name: &str, form: Value) -> Value {
    let s = h.intern(name);
    h.list_from(vec![s, form])
}

// Emacs character modifier bits (see `Character Type` in the manual).
const C_META: i64 = 1 << 27;
const C_CTL: i64 = 1 << 26;
const C_SHIFT: i64 = 1 << 25;
const C_HYPER: i64 = 1 << 24;
const C_SUPER: i64 = 1 << 23;
const C_ALT: i64 = 1 << 22;
const C_MODMASK: i64 = C_META | C_CTL | C_SHIFT | C_HYPER | C_SUPER | C_ALT;
/// `BYTE8_TO_CHAR`: raw byte B (0x80..0xff) is character B + 0x3FFF00.
const BYTE8_OFFSET: i64 = 0x3F_FF00;

/// Apply the control modifier to a (possibly already modified) character: fold
/// ASCII letters / `@A-Z[\]^_` into 0–31, `?` into 127, and otherwise set the
/// control bit. Any non-control modifier bits already present are preserved.
fn apply_control(c: i64) -> i64 {
    let mods = c & C_MODMASK;
    let base = c & !C_MODMASK;
    let ctrl = if base == '?' as i64 {
        127
    } else if (b'a' as i64..=b'z' as i64).contains(&base) {
        base - b'a' as i64 + 1
    } else if (64..=95).contains(&base) {
        base ^ 64
    } else {
        return c | C_CTL;
    };
    ctrl | mods
}

fn unescape(e: char) -> char {
    match e {
        'n' => '\n',
        't' => '\t',
        'r' => '\r',
        '0' => '\0',
        'e' => '\u{1b}', // escape
        'a' => '\u{7}',  // bell
        'b' => '\u{8}',  // backspace
        'v' => '\u{b}',  // vertical tab
        'f' => '\u{c}',  // formfeed
        'd' => '\u{7f}', // delete
        other => other,
    }
}

fn classify(h: &mut ElispHost, tok: &str) -> Value {
    match tok {
        "nil" => return Value::Undef,
        "t" => return Value::Bool(true),
        _ => {}
    }
    if !tok.starts_with(':') {
        if let Ok(i) = tok.parse::<i64>() {
            return h.make_integer(BigInt::from(i));
        }
        // Too big for an i64 but still all digits: a bignum, exactly as in Emacs.
        // Reading it as an f64 (the `looks_numeric` fallback below) would both
        // lose precision and change the type from integer to float.
        if let Ok(b) = tok.parse::<BigInt>() {
            return h.make_integer(b);
        }
        // A trailing decimal point with no fractional digits is an integer in
        // elisp: `1.` => 1, `-3.` => -3 (but `1.5`/`1.e3` are floats).
        if let Some(intpart) = tok.strip_suffix('.') {
            if let Ok(i) = intpart.parse::<i64>() {
                return Value::Int(i);
            }
            if let Ok(b) = intpart.parse::<BigInt>() {
                return h.make_integer(b);
            }
        }
        if looks_numeric(tok) {
            if let Ok(f) = tok.parse::<f64>() {
                return Value::Float(f);
            }
        }
        // Emacs read syntax for the non-finite floats: a float mantissa followed
        // by `e+INF` or `e+NaN` (e.g. `1.0e+INF`, `-0.0e+NaN`).
        if let Some(mant) = split_nonfinite(tok, "INF") {
            let inf = if mant.starts_with('-') {
                f64::NEG_INFINITY
            } else {
                f64::INFINITY
            };
            return Value::Float(inf);
        }
        if let Some(mant) = split_nonfinite(tok, "NaN") {
            return Value::Float(nan_with_payload(
                leading_integer(mant),
                mant.starts_with('-'),
            ));
        }
    }
    h.intern(tok)
}

/// The mantissa of a non-finite float token — `MANTISSA` in `MANTISSA e+WORD`,
/// where WORD is `INF` or `NaN` — or `None` if TOK is not spelled that way.
///
/// lread.c accepts either case of the exponent marker (`*cp == 'e' || *cp ==
/// 'E'`) but only an explicit `+` and only the exact words `INF` and `NaN`. So
/// `1.0E+INF` is the same float as `1.0e+INF`, while `1.0e-INF`, `1.0eINF` and
/// `1.0e+inf` are symbols. Matching only the lowercase `e` read `1.0E+INF` back
/// as a *symbol*.
fn split_nonfinite<'a>(tok: &'a str, word: &str) -> Option<&'a str> {
    let mant = tok
        .strip_suffix(word)?
        .strip_suffix('+')?
        .strip_suffix(['e', 'E'])?;
    // The mantissa still has to be a number: `e+INF` alone is a symbol.
    mant.parse::<f64>().ok().map(|_| mant)
}

/// The 51 significand bits Emacs stores in a NaN written `MANTISSA e+NaN`.
///
/// lread.c packs the token's *leading integer* into `ieee754_double.ieee_nan`
/// (`mantissa0:19` + `mantissa1:32`) and print.c reads it back out as
/// `(mantissa0 << 32) + mantissa1`, so the payload is observable: `3.7e+NaN`
/// reads and prints as `3.0e+NaN`, and `2251799813685248.0e+NaN` (2^51, one bit
/// too wide) comes back as `0.0e+NaN`.
pub(crate) const NAN_PAYLOAD_MASK: u64 = 0x0007_FFFF_FFFF_FFFF;

/// Build the NaN for a `MANTISSA e+NaN` token: quiet-NaN exponent plus PAYLOAD.
pub(crate) fn nan_with_payload(payload: u64, negative: bool) -> f64 {
    let f = f64::from_bits(0x7ff8_0000_0000_0000 | (payload & NAN_PAYLOAD_MASK));
    if negative {
        -f
    } else {
        f
    }
}

/// lread.c's `n` for a float token: the digits *before* the decimal point,
/// wrapping on overflow the way its `uintmax_t` accumulator does.
///
/// With no leading digit, lread.c keeps whatever `digit_to_number' returned and
/// widens it: `uintmax_t n = leading_digit'. That function answers **-2** for a
/// non-alphanumeric character (and -1 for an alphanumeric one that is too large
/// for the base), so `.5e+NaN' carries payload `(-2 as u64) & MASK' —
/// 2251799813685246, one below the saturated value. Returning -1 here printed
/// 2251799813685247 and was the last divergence in this surface.
pub(crate) fn leading_integer(mant: &str) -> u64 {
    let digits = mant.strip_prefix(['+', '-']).unwrap_or(mant);
    let mut chars = digits.chars();
    let Some(first) = chars.next().and_then(|c| c.to_digit(10)) else {
        return -2i64 as u64;
    };
    let mut n = first as u64;
    for c in chars {
        match c.to_digit(10) {
            Some(d) => n = n.wrapping_mul(10).wrapping_add(d as u64),
            None => break,
        }
    }
    n
}

/// Does this token read back as an elisp number (integer or float)? Used by the
/// printer to decide whether a symbol name needs a leading escape.
pub(crate) fn token_is_number(tok: &str) -> bool {
    // Mirror the reader's numeric paths above: bignum-sized integers, a
    // trailing-dot integer (`1.`), ordinary floats, and the non-finite float
    // read syntax (`1.0e+INF` / `0.0e+NaN`) all read back as numbers, so a
    // symbol spelled that way needs the leading escape.
    if tok.parse::<BigInt>().is_ok() {
        return true;
    }
    if let Some(intpart) = tok.strip_suffix('.') {
        if intpart.parse::<BigInt>().is_ok() {
            return true;
        }
    }
    if looks_numeric(tok) && tok.parse::<f64>().is_ok() {
        return true;
    }
    ["INF", "NaN"]
        .iter()
        .any(|word| split_nonfinite(tok, word).is_some())
}

fn looks_numeric(tok: &str) -> bool {
    let mut seen_digit = false;
    for c in tok.chars() {
        match c {
            '0'..='9' => seen_digit = true,
            '+' | '-' | '.' | 'e' | 'E' => {}
            _ => return false,
        }
    }
    seen_digit
}

/// A lexical token of elisp surface syntax, produced by [`tokenize`] to back
/// `elisp --dump-tokens`. The `read`/`read_all` reader goes straight from
/// characters to heap forms (no intermediate token list), so this is a separate
/// lexical scan over the same grammar — it reuses the reader's delimiter,
/// comment, string, and dotted-pair rules (`is_delim`, `token_is_number`,
/// `dot_is_separator`) and exposes the token layer on its own.
#[derive(Debug, Clone, PartialEq)]
pub enum Tok {
    /// `(`
    LParen,
    /// `)`
    RParen,
    /// `[`
    LBracket,
    /// `]`
    RBracket,
    /// `'` (quote)
    Quote,
    /// `` ` `` (backquote)
    Backquote,
    /// `,` (unquote)
    Unquote,
    /// `,@` (unquote-splicing)
    UnquoteSplice,
    /// `#'` (function quote)
    FunctionQuote,
    /// A `#` reader-macro dispatch lexeme: `#s`, `#x10`, `#o17`, `#b101`, `#(`
    /// leaves a bare `#`. Holds the raw `#…` text.
    Hash(String),
    /// A dotted-pair separator `.`.
    Dot,
    /// A `?c` / `?\C-a` character literal; holds the raw lexeme after the `?`.
    Char(String),
    /// A `"…"` string; holds the raw contents (escape sequences preserved).
    Str(String),
    /// An integer or float atom.
    Number(String),
    /// A symbol or keyword atom.
    Symbol(String),
}

/// One [`Tok`] plus its 1-based source line.
#[derive(Debug, Clone)]
pub struct Token {
    pub tok: Tok,
    pub line: u32,
}

/// Is the `.` at `chars[pos]` a dotted-pair separator (vs. the start of a
/// symbol/number)? Free-function mirror of `Reader::dot_is_separator`.
fn dot_is_sep(chars: &[char], pos: usize) -> bool {
    match chars.get(pos + 1) {
        None => true,
        Some(c) => {
            c.is_whitespace() || matches!(c, '"' | '\'' | ';' | '(' | '[' | '#' | '?' | '`' | ',')
        }
    }
}

/// Scan `src` into its lexical token stream, for `elisp --dump-tokens`. Skips
/// whitespace and `;` line comments; each token carries its 1-based source line.
pub fn tokenize(src: &str) -> Result<Vec<Token>, String> {
    let chars: Vec<char> = src.chars().collect();
    let newlines = newline_positions(&chars);
    let line_at = |p: usize| newlines.partition_point(|&x| x < p) as u32 + 1;
    let mut pos = 0usize;
    let mut out: Vec<Token> = Vec::new();

    loop {
        // Skip whitespace and `;` line comments (mirrors `Reader::skip_ws`).
        loop {
            match chars.get(pos) {
                Some(c) if c.is_whitespace() => pos += 1,
                Some(';') => {
                    while let Some(&c) = chars.get(pos) {
                        pos += 1;
                        if c == '\n' {
                            break;
                        }
                    }
                }
                _ => break,
            }
        }
        let Some(&c) = chars.get(pos) else { break };
        let line = line_at(pos);
        let tok = match c {
            '(' => {
                pos += 1;
                Tok::LParen
            }
            ')' => {
                pos += 1;
                Tok::RParen
            }
            '[' => {
                pos += 1;
                Tok::LBracket
            }
            ']' => {
                pos += 1;
                Tok::RBracket
            }
            '\'' => {
                pos += 1;
                Tok::Quote
            }
            '`' => {
                pos += 1;
                Tok::Backquote
            }
            ',' => {
                pos += 1;
                if chars.get(pos) == Some(&'@') {
                    pos += 1;
                    Tok::UnquoteSplice
                } else {
                    Tok::Unquote
                }
            }
            '"' => {
                pos += 1;
                let mut s = String::new();
                loop {
                    match chars.get(pos) {
                        None => return Err("end-of-file".to_string()),
                        Some('"') => {
                            pos += 1;
                            break;
                        }
                        Some('\\') => {
                            s.push('\\');
                            pos += 1;
                            match chars.get(pos) {
                                Some(&e) => {
                                    s.push(e);
                                    pos += 1;
                                }
                                None => return Err("end-of-file".to_string()),
                            }
                        }
                        Some(&ch) => {
                            s.push(ch);
                            pos += 1;
                        }
                    }
                }
                Tok::Str(s)
            }
            '?' => {
                pos += 1;
                let mut s = String::new();
                match chars.get(pos) {
                    None => return Err("end-of-file".to_string()),
                    // `?\…` escape (incl. modifier prefixes `\C-`, `\M-`, `\x41`):
                    // consume the escape body up to the next delimiter.
                    Some('\\') => {
                        s.push('\\');
                        pos += 1;
                        while let Some(&ch) = chars.get(pos) {
                            if is_delim(ch) {
                                break;
                            }
                            s.push(ch);
                            pos += 1;
                        }
                    }
                    Some(&ch) => {
                        s.push(ch);
                        pos += 1;
                    }
                }
                Tok::Char(s)
            }
            '#' if chars.get(pos + 1) == Some(&'\'') => {
                pos += 2;
                Tok::FunctionQuote
            }
            '#' => {
                let mut s = String::from("#");
                pos += 1;
                while let Some(&ch) = chars.get(pos) {
                    if is_delim(ch) {
                        break;
                    }
                    s.push(ch);
                    pos += 1;
                }
                Tok::Hash(s)
            }
            '.' if dot_is_sep(&chars, pos) => {
                pos += 1;
                Tok::Dot
            }
            _ => {
                // A symbol/number atom. A `\` escapes the next char into the name
                // and forces a symbol classification (mirrors `Reader::read_atom`).
                let mut s = String::new();
                let mut escaped = false;
                while let Some(&ch) = chars.get(pos) {
                    if ch == '\\' {
                        pos += 1;
                        match chars.get(pos) {
                            Some(&e) => {
                                s.push(e);
                                pos += 1;
                                escaped = true;
                            }
                            None => return Err("end-of-file".to_string()),
                        }
                    } else if is_delim(ch) {
                        break;
                    } else {
                        s.push(ch);
                        pos += 1;
                    }
                }
                if !escaped && token_is_number(&s) {
                    Tok::Number(s)
                } else {
                    Tok::Symbol(s)
                }
            }
        };
        out.push(Token { tok, line });
    }
    Ok(out)
}

/// One element of a `#^[…]` or `#^^[…]` literal: a sub-char-table is kept
/// as one, since it lives inside its char-table rather than on the heap.
enum CtItem {
    Val(Value),
    Sub(SubCharTable),
}

impl Reader {
    /// `#^[…]` (char-table) or `#^^[…]` (sub-char-table): read0's `#^`
    /// dispatch, with `char_table_from_rev_list` /
    /// `sub_char_table_from_rev_list`. `self.pos` is at the `#`.
    fn read_char_table_literal(&mut self, h: &mut ElispHost) -> Result<Value, String> {
        self.pos += 2;
        let mut seen = String::from("#^");
        let sub = self.peek() == Some('^');
        if sub {
            self.pos += 1;
            seen.push('^');
        }
        match self.peek() {
            Some('[') => self.pos += 1,
            Some(c) => return Err(format!("invalid-read-syntax: {seen}{c}")),
            None => return Err(format!("invalid-read-syntax: {seen}")),
        }
        if sub {
            self.read_sub_char_table(h)?;
            return Err(
                "error: elisprs keeps sub-char-tables inside their char-table; \
                 a #^^[...] outside one is not readable"
                    .to_string(),
            );
        }
        let items = self.read_ct_items(h)?;
        // CHAR_TABLE_STANDARD_SLOTS: defalt, parent, purpose, ascii and the
        // 64 top-level slots; the rest are extra slots.
        if items.len() < 4 + CT_SIZE[0] {
            return Err("invalid-read-syntax: Invalid size char-table".to_string());
        }
        let mut items = items.into_iter();
        let val = |item: Option<CtItem>| match item {
            Some(CtItem::Val(v)) => Ok(v),
            _ => Err(CT_NESTING.to_string()),
        };
        let default = val(items.next())?;
        let parent = val(items.next())?;
        let subtype = val(items.next())?;
        let ascii = match items.next() {
            Some(CtItem::Sub(_)) => CtAscii::Tree,
            Some(CtItem::Val(v)) => CtAscii::Val(v),
            None => CtAscii::Val(Value::Undef),
        };
        let mut contents = Vec::with_capacity(CT_SIZE[0]);
        for i in 0..CT_SIZE[0] {
            contents.push(ct_slot(items.next(), 0, i as u32 * CT_CHARS[0])?);
        }
        let extra = items
            .map(|item| val(Some(item)))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(h.alloc(Obj::CharTable(CharTable {
            subtype,
            default,
            parent,
            extra,
            contents,
            ascii,
        })))
    }

    /// The elements of a `#^[` or `#^^[` literal up to its `]`. A nested
    /// `#^^[…]`, also one labelled `#N=` by `print-circle` and referred to
    /// again as `#N#`, is read as a sub-char-table.
    fn read_ct_items(&mut self, h: &mut ElispHost) -> Result<Vec<CtItem>, String> {
        let mut items = Vec::new();
        loop {
            self.skip_ws();
            let Some(c) = self.peek() else {
                return Err("end-of-file".to_string());
            };
            if c == ']' {
                self.pos += 1;
                return Ok(items);
            }
            let rest = &self.chars[self.pos..];
            let digits = rest
                .iter()
                .skip(1)
                .take_while(|c| c.is_ascii_digit())
                .count();
            let label = (c == '#' && digits > 0)
                .then(|| {
                    rest[1..=digits]
                        .iter()
                        .collect::<String>()
                        .parse::<i64>()
                        .ok()
                })
                .flatten();
            let after = rest.get(1 + digits).copied();
            let is_sub = |at: usize| rest.get(at..at + 4) == Some(&['#', '^', '^', '['][..]);
            if is_sub(0) {
                self.pos += 4;
                items.push(CtItem::Sub(self.read_sub_char_table(h)?));
            } else if let (Some(n), Some('='), true) = (label, after, is_sub(digits + 2)) {
                self.pos += digits + 2 + 4;
                let sub = self.read_sub_char_table(h)?;
                self.sub_labels.insert(n, sub.clone());
                items.push(CtItem::Sub(sub));
            } else if let Some(sub) = label
                .filter(|_| after == Some('#'))
                .and_then(|n| self.sub_labels.get(&n))
            {
                items.push(CtItem::Sub(sub.clone()));
                self.pos += digits + 2;
            } else {
                items.push(CtItem::Val(self.read_form(h)?));
            }
        }
    }

    /// `sub_char_table_from_rev_list`, after the `#^^[`.
    fn read_sub_char_table(&mut self, h: &mut ElispHost) -> Result<SubCharTable, String> {
        let items = self.read_ct_items(h)?;
        if items.len() < 2 {
            return Err("error: Invalid size of sub-char-table".to_string());
        }
        let mut items = items.into_iter();
        let depth = match items.next() {
            Some(CtItem::Val(Value::Int(d))) if (1..=3).contains(&d) => d as usize,
            _ => return Err("error: Invalid depth in sub-char-table".to_string()),
        };
        if CT_SIZE[depth] != items.len() - 1 {
            return Err("error: Invalid size in sub-char-table".to_string());
        }
        let min_char = match items.next() {
            Some(CtItem::Val(Value::Int(m))) if (0..=i64::from(MAX_CHAR)).contains(&m) => m as u32,
            _ => return Err("error: Invalid minimum character in sub-char-table".to_string()),
        };
        let contents = (0..CT_SIZE[depth])
            .map(|i| ct_slot(items.next(), depth, min_char + i as u32 * CT_CHARS[depth]))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(SubCharTable {
            depth: depth as u8,
            min_char,
            contents,
        })
    }
}

/// Emacs takes any object in any slot; elisprs's char-table is chartab.c's
/// tree and needs each sub-char-table at the depth and first character of
/// the slot it fills.
const CT_NESTING: &str = "error: elisprs needs each sub-char-table at its own slot of the tree";

/// The slot of a table at DEPTH that starts at character FIRST.
fn ct_slot(item: Option<CtItem>, depth: usize, first: u32) -> Result<CtSlot, String> {
    match item {
        Some(CtItem::Val(v)) => Ok(CtSlot::Val(v)),
        Some(CtItem::Sub(s)) if usize::from(s.depth) == depth + 1 && s.min_char == first => {
            Ok(CtSlot::Sub(Box::new(s)))
        }
        _ => Err(CT_NESTING.to_string()),
    }
}
