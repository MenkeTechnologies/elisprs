//! Coding systems: coding.c's encoders and decoders, and the primitives over
//! unibyte text that go with them.
//!
//! The names, aliases and plists of the coding systems are Lisp data in the
//! prelude; this module converts. It covers the UTF-8 and UTF-16 families, raw
//! text, and the one-byte charsets of `src/charset_data.rs`. A coding system of
//! another type (ISO-2022, Shift-JIS, Big5, CCL, ...) signals an error.

use crate::builtins::{self, as_fixnum_named, as_string};
use crate::chars;
use crate::charset_data::CHARSETS;
use crate::host::{el_truthy, ElispHost, MarkerData, Obj};
use fusevm::Value;
use std::cell::RefCell;
use std::rc::Rc;

type R = Result<Value, String>;
type Charset = &'static (&'static str, &'static str, [u16; 128]);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Eol {
    Unix,
    Dos,
    Mac,
}

impl Eol {
    fn suffix(self) -> &'static str {
        match self {
            Eol::Unix => "-unix",
            Eol::Dos => "-dos",
            Eol::Mac => "-mac",
        }
    }
}

#[derive(Clone, Copy)]
enum Kind {
    /// `binary`: no conversion at all, not even of line ends.
    Binary,
    RawText,
    Utf8 {
        bom: bool,
    },
    Utf16 {
        big: bool,
        bom: bool,
    },
    /// Little or big endian, as the byte order mark says.
    Utf16Auto,
    Charset(Charset),
    /// Detected from the text: `undecided`, `prefer-utf-8`, `utf-8-auto`.
    Detect,
}

/// A coding system argument: its name without an end-of-line suffix, the base
/// system that names, and the end-of-line type when the name fixes one.
struct Coding {
    stem: String,
    base: String,
    eol: Option<Eol>,
}

fn strip_eol(name: &str) -> (&str, Option<Eol>) {
    if name == "emacs-internal" {
        return ("utf-8-emacs", Some(Eol::Unix));
    }
    for eol in [Eol::Unix, Eol::Dos, Eol::Mac] {
        if let Some(stem) = name.strip_suffix(eol.suffix()) {
            return (stem, Some(eol));
        }
        if name == &eol.suffix()[1..] {
            return ("undecided", Some(eol));
        }
    }
    (name, None)
}

fn list_value(h: &mut ElispHost, name: &str) -> Vec<Value> {
    let v = builtins::symbol_value_or_nil(h, name);
    h.list_vec(&v).unwrap_or_default()
}

/// `CHECK_CODING_SYSTEM`, and the base system V names. nil is `no-conversion`.
fn resolve(h: &mut ElispHost, v: &Value) -> Result<Coding, String> {
    let name = if el_truthy(v) {
        h.sym_name(v).unwrap_or_default()
    } else {
        "no-conversion".to_string()
    };
    let (stem, eol) = strip_eol(&name);
    let known = list_value(h, "coding-system--all")
        .iter()
        .any(|s| h.sym_name(s).as_deref() == Some(stem));
    if !known {
        return Err(builtins::signal_with_data(
            h,
            "coding-system-error",
            vec![v.clone()],
        ));
    }
    let base = list_value(h, "coding-system--alias-alist")
        .iter()
        .find_map(|pair| match h.obj(pair) {
            Some(Obj::Cons(alias, base)) if h.sym_name(alias).as_deref() == Some(stem) => {
                h.sym_name(base)
            }
            _ => None,
        });
    Ok(Coding {
        stem: stem.to_string(),
        base: base.unwrap_or_else(|| stem.to_string()),
        eol,
    })
}

fn kind_of(base: &str) -> Result<Kind, String> {
    Ok(match base {
        "no-conversion" | "no-conversion-multibyte" => Kind::Binary,
        "raw-text" => Kind::RawText,
        "utf-8" | "utf-8-emacs" | "emacs-internal" => Kind::Utf8 { bom: false },
        "utf-8-with-signature" => Kind::Utf8 { bom: true },
        "utf-16le" | "utf-16be" => Kind::Utf16 {
            big: base == "utf-16be",
            bom: false,
        },
        "utf-16le-with-signature" | "utf-16be-with-signature" => Kind::Utf16 {
            big: base == "utf-16be-with-signature",
            bom: true,
        },
        "utf-16" => Kind::Utf16Auto,
        "undecided" | "prefer-utf-8" | "utf-8-auto" => Kind::Detect,
        _ => match CHARSETS.iter().find(|(name, ..)| *name == base) {
            Some(charset) => Kind::Charset(charset),
            None => return Err(format!("error: Coding system not supported: {base}")),
        },
    })
}

// ── encoding ──

/// The character written for one the charset does not have
/// (`coding_attr_default_char`).
fn default_char(charset: Charset) -> u8 {
    if charset.0 == "us-ascii" {
        b'?'
    } else {
        b' '
    }
}

fn encode(text: &str, kind: Kind, eol: Option<Eol>) -> Vec<u8> {
    let converted;
    let text = match eol {
        Some(Eol::Dos) => {
            converted = text.replace('\n', "\r\n");
            &converted
        }
        Some(Eol::Mac) => {
            converted = text.replace('\n', "\r");
            &converted
        }
        _ => text,
    };
    match kind {
        Kind::Binary | Kind::RawText | Kind::Utf8 { bom: false } | Kind::Detect => {
            chars::to_bytes(text).into_owned()
        }
        Kind::Utf8 { bom: true } => [b"\xEF\xBB\xBF", &*chars::to_bytes(text)].concat(),
        Kind::Utf16 { big, bom } => encode_utf16(text, big, bom),
        Kind::Utf16Auto => encode_utf16(text, true, true),
        Kind::Charset(charset) => text
            .chars()
            .map(|c| {
                if c.is_ascii() {
                    return c as u8;
                }
                chars::raw_byte(c).unwrap_or_else(|| {
                    let found = charset.2.iter().position(|&x| u32::from(x) == c as u32);
                    found.map_or(default_char(charset), |i| i as u8 + 0x80)
                })
            })
            .collect(),
    }
}

fn encode_utf16(text: &str, big: bool, bom: bool) -> Vec<u8> {
    let mark = bom.then_some('\u{FEFF}');
    let mut out = Vec::with_capacity(text.len() * 2);
    for c in mark.into_iter().chain(text.chars()) {
        let c = chars::raw_byte(c).map_or(c, |_| ' ');
        for unit in c.encode_utf16(&mut [0; 2]) {
            out.extend(if big {
                unit.to_be_bytes()
            } else {
                unit.to_le_bytes()
            });
        }
    }
    out
}

// ── decoding ──

/// What decoding produced. The text of a raw-text decode is unibyte.
struct Decoded {
    text: String,
    /// The coding system detected, when that is not the one asked for.
    found: Option<&'static str>,
    eol: Option<Eol>,
    /// The `charset` text property `decode_coding_charset` puts on the text.
    charset: Option<&'static str>,
}

/// `detect_coding_utf_8`: whether BYTES can be UTF-8. It checks only the shape
/// of each sequence. One cut off by the end of the text is refused only in the
/// LAST block, which a file's text is not read as.
fn looks_utf8(bytes: &[u8], last: bool) -> bool {
    let mut i = 0;
    while let Some(&lead) = bytes.get(i) {
        i += 1;
        if lead < 0x80 {
            continue;
        }
        let mut len = 1;
        loop {
            let Some(&b) = bytes.get(i) else {
                return !last;
            };
            i += 1;
            len += 1;
            if b & 0xC0 != 0x80 {
                return false;
            }
            let complete = match len {
                2 => lead & 0xE0 == 0xC0,
                3 => lead & 0xF0 == 0xE0,
                4 => lead & 0xF8 == 0xF0,
                _ => lead == 0xF8,
            };
            if complete {
                break;
            }
            if len == 5 {
                return false;
            }
        }
    }
    true
}

/// `detect_coding`, over the systems this module has: the base system BYTES are
/// in, or None for ASCII, which stays `undecided`.
fn detect(bytes: &[u8], last: bool) -> Option<&'static str> {
    // `latin-extra-code-table`: the C1 codes that do not rule out Latin-1.
    let latin1 = |b: &u8| !matches!(b, 0x80..=0x90 | 0x97..=0x9F);
    let utf16 = match bytes {
        [0xFF, 0xFE, ..] => Some("utf-16le-with-signature"),
        [0xFE, 0xFF, ..] => Some("utf-16be-with-signature"),
        _ => None,
    }
    .filter(|_| !last || bytes.len().is_multiple_of(2));
    if bytes.contains(&0) {
        return utf16.or(Some("no-conversion"));
    }
    if bytes.is_ascii() {
        return None;
    }
    if looks_utf8(bytes, last) {
        let signed = bytes.len() > 3 && bytes.starts_with(b"\xEF\xBB\xBF");
        return Some(if signed {
            "utf-8-with-signature"
        } else {
            "utf-8"
        });
    }
    if bytes.iter().all(latin1) {
        return utf16.or(Some("iso-latin-1"));
    }
    utf16.or(Some("raw-text"))
}

/// `detect_eol`: the line ends of TEXT, judged by the first three. A stray
/// carriage return does not stop a text from being DOS; a mix with plain
/// newlines is Unix.
fn detect_eol(text: &str) -> Option<Eol> {
    let mut seen = None;
    let mut total = 0;
    let mut it = text.chars().peekable();
    while let Some(c) = it.next() {
        let this = match c {
            '\n' => Eol::Unix,
            '\r' if it.peek() == Some(&'\n') => {
                it.next();
                Eol::Dos
            }
            '\r' => Eol::Mac,
            _ => continue,
        };
        match seen {
            None => seen = Some(this),
            Some(s) if s == this => {}
            Some(s) if s != Eol::Unix && this != Eol::Unix => seen = Some(Eol::Dos),
            Some(_) => return Some(Eol::Unix),
        }
        total += 1;
        if total == 3 {
            break;
        }
    }
    seen
}

/// `check_ascii` and `check_utf_8` in `decode_coding_gap`: a file whose text
/// needs no conversion has all its line ends looked at, not the first three.
fn file_eol(text: &str) -> Option<Eol> {
    let crlf = text.contains("\r\n");
    let rest = text.replace("\r\n", "");
    if rest.contains('\n') {
        Some(Eol::Unix)
    } else if crlf {
        Some(Eol::Dos)
    } else {
        rest.contains('\r').then_some(Eol::Mac)
    }
}

/// Decode TEXT, which is all there is of a string, or a whole file's.
fn decode(text: &str, coding: &Coding, file: bool) -> Result<Decoded, String> {
    let last = !file;
    let bytes = chars::to_bytes(text);
    let mut kind = kind_of(&coding.base)?;
    let mut found = None;
    if let Kind::Detect = kind {
        found = match (coding.base.as_str(), detect(&bytes, last)) {
            ("utf-8-auto", Some("utf-8-with-signature")) => Some("utf-8-with-signature"),
            ("utf-8-auto", _) => Some("utf-8"),
            (_, found) => found,
        };
        kind = kind_of(found.unwrap_or("utf-8"))?;
    }
    if let Kind::Utf16Auto = kind {
        let little = bytes.starts_with(b"\xFF\xFE");
        let bom = little || bytes.starts_with(b"\xFE\xFF");
        found = bom.then_some(if little {
            "utf-16le-with-signature"
        } else {
            "utf-16be-with-signature"
        });
        kind = Kind::Utf16 { big: !little, bom };
    }
    let mut charset = None;
    let decoded = match kind {
        Kind::Binary | Kind::RawText => chars::unibyte_string(&bytes),
        Kind::Utf8 { bom } => {
            let body = bytes.strip_prefix(b"\xEF\xBB\xBF").filter(|_| bom);
            chars::from_utf8(body.unwrap_or(&bytes))
        }
        Kind::Utf16 { big, bom } => decode_utf16(&bytes, big, bom),
        Kind::Charset(cs) => {
            charset = (!bytes.is_ascii() && cs.1 != "ascii").then_some(cs.1);
            let char_of = |b: u8| match cs.2[usize::from(b) - 0x80] {
                0 => chars::eight_bit_char(b),
                c => char::from_u32(u32::from(c)).expect("a charset table holds characters"),
            };
            text.chars()
                .map(|c| chars::raw_byte(c).map_or(c, char_of))
                .collect()
        }
        Kind::Detect | Kind::Utf16Auto => unreachable!("resolved above"),
    };
    let as_is = match kind {
        Kind::Utf8 { .. } => std::str::from_utf8(&bytes).is_ok(),
        Kind::Utf16 { .. } => false,
        _ => bytes.is_ascii(),
    };
    let eol = match kind {
        Kind::Binary => Some(Eol::Unix),
        _ => coding.eol.or_else(|| match file && as_is {
            true => file_eol(&decoded),
            false => detect_eol(&decoded),
        }),
    };
    let text = match eol {
        Some(Eol::Dos) => decoded.replace("\r\n", "\n"),
        Some(Eol::Mac) => decoded.replace('\r', "\n"),
        _ => decoded,
    };
    Ok(Decoded {
        text,
        found,
        eol,
        charset,
    })
}

/// A byte pair that is no code unit of a character is dropped, and an odd last
/// byte stands for itself (`decode_coding_utf_16`).
fn decode_utf16(bytes: &[u8], big: bool, bom: bool) -> String {
    let (pairs, rest) = bytes.as_chunks::<2>();
    let units = pairs.iter().map(|&p| {
        if big {
            u16::from_be_bytes(p)
        } else {
            u16::from_le_bytes(p)
        }
    });
    let mut out: String = char::decode_utf16(units).filter_map(Result::ok).collect();
    if bom && out.starts_with('\u{FEFF}') {
        out.remove(0);
    }
    out.extend(rest.iter().map(|&b| chars::eight_bit_char(b)));
    out
}

// ── the primitives ──

fn arg(a: &[Value], i: usize) -> Value {
    a.get(i).cloned().unwrap_or(Value::Undef)
}

fn set_last_coding_system(h: &mut ElispHost, name: &str) -> Result<(), String> {
    let var = h.intern("last-coding-system-used");
    let sym = h.intern(name);
    h.set_dynamic_value(&var, sym)
}

/// The name of the coding system a decode used: what was asked for or what was
/// detected, with the line ends when they are known.
fn used_name(coding: &Coding, decoded: &Decoded) -> String {
    let stem = decoded.found.unwrap_or(&coding.stem);
    match decoded.eol {
        Some(eol) if !matches!(stem, "no-conversion" | "binary") => {
            format!("{stem}{}", eol.suffix())
        }
        _ => stem.to_string(),
    }
}

/// The new string, or with a BUFFER the count of characters inserted there.
fn deliver(h: &mut ElispHost, text: String, charset: Option<&str>, buffer: &Value) -> R {
    let (out, arc) = h.new_string_keyed(text);
    let n = arc.chars().count();
    if let Some(cs) = charset {
        let plist = vec![h.intern("charset"), h.intern(cs)];
        let plist = h.list_from(plist);
        h.string_set_props(&arc, 0, n, &plist);
    }
    if !el_truthy(buffer) || matches!(buffer, Value::Bool(true)) {
        return Ok(out);
    }
    let Some(target) = h.resolve_buffer(buffer) else {
        return Err(h.signal_wrong_type("bufferp", buffer));
    };
    let saved = std::mem::replace(&mut h.current, target);
    h.cur_insert(arc.chars().collect(), false);
    h.current = saved;
    Ok(Value::Int(n as i64))
}

/// `code_convert_string` for `encode-coding-string` and `decode-coding-string`.
fn convert_string(h: &mut ElispHost, a: &[Value], encoding: bool) -> R {
    let text = as_string(h, &a[0])?;
    let (nocopy, buffer) = (el_truthy(&arg(a, 2)), arg(a, 3));
    let coding = resolve(h, &a[1])?;
    if !el_truthy(&a[1]) && !el_truthy(&buffer) {
        set_last_coding_system(h, "no-conversion")?;
        return Ok(if nocopy {
            a[0].clone()
        } else {
            h.new_string(text)
        });
    }
    let kind = kind_of(&coding.base)?;
    let ascii_compatible = !matches!(
        kind,
        Kind::Utf16 { .. } | Kind::Utf16Auto | Kind::Utf8 { bom: true }
    );
    let line_end = if encoding { '\n' } else { '\r' };
    let same = ascii_compatible
        && text.is_ascii()
        && (coding.eol == Some(Eol::Unix) || !text.contains(line_end));
    if same && nocopy && !el_truthy(&buffer) {
        let name = h.sym_name(&a[1]).unwrap_or_default();
        set_last_coding_system(h, &name)?;
        return Ok(a[0].clone());
    }
    if encoding {
        let bytes = encode(&text, kind, coding.eol);
        let name = h.sym_name(&a[1]).unwrap_or_default();
        set_last_coding_system(h, &name)?;
        return deliver(h, chars::unibyte_string(&bytes), None, &buffer);
    }
    let decoded = decode(&text, &coding, false)?;
    set_last_coding_system(h, &used_name(&coding, &decoded))?;
    deliver(h, decoded.text, decoded.charset, &buffer)
}

/// `(encode-coding-string STRING CODING-SYSTEM &optional NOCOPY BUFFER)`
pub fn encode_coding_string(h: &mut ElispHost, a: &[Value]) -> R {
    convert_string(h, a, true)
}

/// `(decode-coding-string STRING CODING-SYSTEM &optional NOCOPY BUFFER)`
pub fn decode_coding_string(h: &mut ElispHost, a: &[Value]) -> R {
    convert_string(h, a, false)
}

/// `(--detect-coding STRING)`: the coding system detected for the text, with
/// its line ends when they are known.
pub fn detect_coding(h: &mut ElispHost, a: &[Value]) -> R {
    let text = as_string(h, &a[0])?;
    let sym = h.intern("undecided");
    let coding = resolve(h, &sym)?;
    let decoded = decode(&text, &coding, false)?;
    let name = used_name(&coding, &decoded);
    Ok(h.intern(&name))
}

/// `(--decode-file-text-- BYTES CODING-SYSTEM)`: `decode-coding-string` over
/// what was read from a file, as `decode_coding_gap` does it.
pub fn decode_file_text(h: &mut ElispHost, a: &[Value]) -> R {
    let text = as_string(h, &a[0])?;
    let coding = resolve(h, &a[1])?;
    let decoded = decode(&text, &coding, true)?;
    set_last_coding_system(h, &used_name(&coding, &decoded))?;
    deliver(h, decoded.text, decoded.charset, &Value::Undef)
}

/// TEXT as the bytes CODING-SYSTEM encodes it to.
pub fn encode_output(h: &mut ElispHost, text: &str, coding: &Value) -> Result<Vec<u8>, String> {
    let coding = resolve(h, coding)?;
    Ok(encode(text, kind_of(&coding.base)?, coding.eol))
}

/// The output of a process as `call_process` decodes it into a buffer.
pub fn decode_process_output(h: &mut ElispHost, bytes: &[u8]) -> Result<String, String> {
    let mut system = builtins::symbol_value_or_nil(h, "coding-system-for-read");
    if !el_truthy(&system) {
        let default = builtins::symbol_value_or_nil(h, "default-process-coding-system");
        if let Some(Obj::Cons(decoding, _)) = h.obj(&default) {
            system = decoding.clone();
        }
    }
    let coding = resolve(h, &system)?;
    let decoded = decode(&chars::unibyte_string(bytes), &coding, true)?;
    set_last_coding_system(h, &used_name(&coding, &decoded))?;
    Ok(decoded.text)
}

// ── unibyte and multibyte strings ──

/// `(multibyte-string-p OBJECT)`. A string that holds only ASCII is unibyte: a
/// string has no flag of its own here.
pub fn multibyte_string_p(h: &mut ElispHost, a: &[Value]) -> R {
    Ok(builtins::nil_or(
        h.str_text(&a[0]).is_some_and(chars::is_multibyte),
    ))
}

/// `(string-bytes STRING)`
pub fn string_bytes(h: &mut ElispHost, a: &[Value]) -> R {
    Ok(Value::Int(chars::byte_len(&as_string(h, &a[0])?) as i64))
}

/// `(string-to-multibyte STRING)`: bytes become eight-bit characters.
pub fn string_to_multibyte(h: &mut ElispHost, a: &[Value]) -> R {
    let text = as_string(h, &a[0])?;
    if chars::is_multibyte(&text) || text.is_empty() {
        return Ok(a[0].clone());
    }
    Ok(h.new_string(chars::to_multibyte(&text)))
}

/// `(string-to-unibyte STRING)`: the inverse, an error for any other character.
pub fn string_to_unibyte(h: &mut ElispHost, a: &[Value]) -> R {
    let text = as_string(h, &a[0])?;
    if !chars::is_multibyte(&text) {
        return Ok(a[0].clone());
    }
    let bytes: Result<Vec<u8>, usize> = text
        .chars()
        .enumerate()
        .map(|(i, c)| match chars::raw_byte(c) {
            Some(b) => Ok(b),
            None => u8::try_from(c).ok().filter(u8::is_ascii).ok_or(i),
        })
        .collect();
    match bytes {
        Ok(bytes) => Ok(h.new_string(chars::unibyte_string(&bytes))),
        Err(i) => Err(format!(
            "error: Cannot convert character at index {i} to unibyte"
        )),
    }
}

/// `(string-make-unibyte STRING)`: each character as the byte `CHAR_TO_BYTE8`
/// gives (`copy_text`).
pub fn string_make_unibyte(h: &mut ElispHost, a: &[Value]) -> R {
    let text = as_string(h, &a[0])?;
    if !chars::is_multibyte(&text) {
        return Ok(a[0].clone());
    }
    let byte = |c: char| chars::raw_byte(c).unwrap_or(c as u32 as u8);
    let bytes: Vec<u8> = text.chars().map(byte).collect();
    Ok(h.new_string(chars::unibyte_string(&bytes)))
}

/// `(string-as-unibyte STRING)`: the bytes of its internal encoding.
pub fn string_as_unibyte(h: &mut ElispHost, a: &[Value]) -> R {
    let text = as_string(h, &a[0])?;
    if !chars::is_multibyte(&text) {
        return Ok(a[0].clone());
    }
    Ok(h.new_string(chars::unibyte_string(&chars::to_bytes(&text))))
}

/// `(string-as-multibyte STRING)`: its bytes read as the internal encoding.
pub fn string_as_multibyte(h: &mut ElispHost, a: &[Value]) -> R {
    let text = as_string(h, &a[0])?;
    if chars::is_multibyte(&text) || text.is_ascii() {
        return Ok(a[0].clone());
    }
    Ok(h.new_string(chars::from_utf8(&chars::to_bytes(&text))))
}

fn check_byte(h: &mut ElispHost, v: &Value) -> Result<u8, String> {
    let n = as_fixnum_named(h, v, "fixnump")?;
    u8::try_from(n).map_err(|_| {
        let data = vec![v.clone(), Value::Int(0), Value::Int(255)];
        builtins::signal_with_data(h, "args-out-of-range", data)
    })
}

/// `(unibyte-string &rest BYTES)`
pub fn unibyte_string(h: &mut ElispHost, a: &[Value]) -> R {
    let bytes = a
        .iter()
        .map(|v| check_byte(h, v))
        .collect::<Result<Vec<u8>, _>>()?;
    Ok(h.new_string(chars::unibyte_string(&bytes)))
}

/// `(byte-to-string BYTE)`
pub fn byte_to_string(h: &mut ElispHost, a: &[Value]) -> R {
    let n = as_fixnum_named(h, &a[0], "fixnump")?;
    let b = u8::try_from(n).map_err(|_| "error: Invalid byte".to_string())?;
    Ok(h.new_string(chars::unibyte_string(&[b])))
}

/// `(get-byte &optional POSITION STRING)`
pub fn get_byte(h: &mut ElispHost, a: &[Value]) -> R {
    let (pos, string) = (arg(a, 0), arg(a, 1));
    let c = if el_truthy(&string) {
        let text = as_string(h, &string)?;
        let i = match pos {
            Value::Undef | Value::Bool(false) => 0,
            _ => builtins::as_integer(h, &pos)?,
        };
        let c = usize::try_from(i).ok().and_then(|i| text.chars().nth(i));
        c.ok_or_else(|| builtins::signal_with_data(h, "args-out-of-range", vec![string, pos]))?
    } else {
        let b = h.cur_buf_ref();
        let (point, begv, zv) = (b.point as i64, b.begv as i64, b.zv as i64);
        let at = if el_truthy(&pos) {
            builtins::fix_position(h, &pos)?
        } else {
            point
        };
        if at < begv || at >= zv {
            let data = vec![pos, Value::Int(begv), Value::Int(zv)];
            return Err(builtins::signal_with_data(h, "args-out-of-range", data));
        }
        h.cur_buf_ref().text[at as usize - 1]
    };
    match chars::raw_byte(c) {
        Some(b) => Ok(Value::Int(i64::from(b))),
        None if c.is_ascii() => Ok(Value::Int(c as i64)),
        None => Err(format!(
            "error: Not an ASCII nor an 8-bit character: {}",
            c as u32
        )),
    }
}

/// `(set-buffer-multibyte FLAG)`. Turning it off leaves the bytes of the text's
/// internal encoding; turning it on reads them back as characters, or with FLAG
/// `to` makes each an eight-bit character. Every position moves with its text.
pub fn set_buffer_multibyte(h: &mut ElispHost, a: &[Value]) -> R {
    let on = el_truthy(&a[0]);
    let multibyte = h.cur_buf_ref().multibyte;
    if on == multibyte {
        return Ok(a[0].clone());
    }
    let to = h.sym_name(&a[0]).as_deref() == Some("to");
    let old = std::mem::take(&mut h.cur_buf().text);
    let old_props = std::mem::take(&mut h.cur_buf().props);
    let mut text = Vec::with_capacity(old.len());
    let mut props = Vec::with_capacity(old.len());
    // `moved[i]`: the new 0-based index of what was at index I. A position
    // inside what becomes one character moves past it.
    let mut moved = Vec::with_capacity(old.len() + 1);
    let mut i = 0;
    while i < old.len() {
        let (taken, new): (usize, Vec<char>) = if !on {
            let one = old[i].to_string();
            let bytes = chars::to_bytes(&one).into_owned();
            (1, bytes.iter().map(|&b| chars::unibyte_char(b)).collect())
        } else {
            read_multibyte(&old[i..], to)
        };
        moved.push(text.len());
        moved.extend(std::iter::repeat_n(text.len() + new.len(), taken - 1));
        props.extend(std::iter::repeat_n(old_props[i].clone(), new.len()));
        text.extend(new);
        i += taken;
    }
    moved.push(text.len());
    let at = |pos: usize| moved[(pos - 1).min(old.len())] + 1;
    let b = h.cur_buf();
    b.multibyte = on;
    b.point = at(b.point);
    b.begv = at(b.begv);
    b.zv = at(b.zv);
    for pos in &mut b.se_markers {
        *pos = at(*pos);
    }
    for (lo, hi) in &mut b.restrict_stack {
        (*lo, *hi) = (at(*lo), at(*hi));
    }
    for m in &b.markers {
        let m: &Rc<RefCell<MarkerData>> = m;
        let pos = m.borrow().pos;
        m.borrow_mut().pos = at(pos);
    }
    for o in &b.overlays {
        let mut o = o.borrow_mut();
        (o.start, o.end) = (at(o.start), at(o.end));
    }
    for bound in &mut b.prop_bounds {
        *bound = moved[(*bound as usize).min(old.len())] as u32;
    }
    b.text = text;
    b.props = props;
    let var = h.intern("enable-multibyte-characters");
    h.set_slot(&var, builtins::nil_or(on));
    Ok(a[0].clone())
}

/// The character at the start of unibyte TEXT, and how many bytes it takes.
fn read_multibyte(text: &[char], to: bool) -> (usize, Vec<char>) {
    let bytes: Vec<u8> = text
        .iter()
        .take(4)
        .map(|&c| chars::raw_byte(c).unwrap_or(c as u8))
        .collect();
    if !to {
        for n in 1..=bytes.len() {
            if let Ok(s) = std::str::from_utf8(&bytes[..n]) {
                return (n, s.chars().collect());
            }
        }
    }
    (1, vec![chars::eight_bit_char(bytes[0])])
}
