//! Emacs characters inside Rust strings.
//!
//! An Emacs character code runs to `#x3FFFFF`; its top 128 codes,
//! `#x3FFF80`-`#x3FFFFF`, are the *eight-bit* characters, raw bytes that decode
//! to no character (character.h, `BYTE8_TO_CHAR`). A *unibyte* string has no
//! characters at all: its elements are the bytes 0-255. A Rust `char` holds
//! neither, so each has a block of 128 code points in the plane-16 private use
//! area:
//!
//! ```text
//! element                            Rust char        `aref`
//! byte B >= 0x80, unibyte string     U+10F800 + B     B
//! byte B >= 0x80, multibyte string   U+10F900 + B     #x3FFF00 + B
//! ```
//!
//! A string holding a unibyte byte is unibyte and has no other non-ASCII
//! character. [`normalize`] keeps that true where strings are joined: a byte
//! next to a multibyte character becomes the eight-bit character, as
//! `str_to_multibyte` makes it.

use std::borrow::Cow;

const UNIBYTE: u32 = 0x10_F800;
const EIGHT_BIT: u32 = 0x10_F900;
/// `BYTE8_OFFSET` (character.h).
const BYTE8_OFFSET: u32 = 0x3F_FF00;

fn byte_in(c: char, block: u32) -> Option<u8> {
    let b = (c as u32).wrapping_sub(block);
    (0x80..=0xff).contains(&b).then_some(b as u8)
}

fn char_in(b: u8, block: u32) -> char {
    if b < 0x80 {
        b as char
    } else {
        char::from_u32(block + u32::from(b)).expect("a private use code point")
    }
}

/// The element of a unibyte string that is the byte B.
pub fn unibyte_char(b: u8) -> char {
    char_in(b, UNIBYTE)
}

/// The character of a multibyte string that is the raw byte B
/// (`BYTE8_TO_CHAR`; an ASCII byte is its own character).
pub fn eight_bit_char(b: u8) -> char {
    char_in(b, EIGHT_BIT)
}

/// Whether C is a non-ASCII byte of a unibyte string.
pub fn is_unibyte_byte(c: char) -> bool {
    byte_in(c, UNIBYTE).is_some()
}

/// The byte C stands for, whichever kind of string it is in.
pub fn raw_byte(c: char) -> Option<u8> {
    byte_in(c, UNIBYTE).or_else(|| byte_in(c, EIGHT_BIT))
}

/// The Lisp code of the string element C.
pub fn code(c: char) -> u32 {
    if let Some(b) = byte_in(c, UNIBYTE) {
        u32::from(b)
    } else if let Some(b) = byte_in(c, EIGHT_BIT) {
        BYTE8_OFFSET + u32::from(b)
    } else {
        c as u32
    }
}

/// The multibyte string character with the Lisp code N. `None` for the codes
/// between Unicode and the eight-bit characters, and for surrogates.
pub fn from_code(n: u32) -> Option<char> {
    match n.checked_sub(BYTE8_OFFSET) {
        Some(b @ 0x80..=0xff) => Some(eight_bit_char(b as u8)),
        _ => char::from_u32(n),
    }
}

/// Whether S is a multibyte string. An ASCII-only string answers false: a
/// string carries no flag of its own.
pub fn is_multibyte(s: &str) -> bool {
    !s.is_ascii() && s.chars().any(|c| !c.is_ascii() && !is_unibyte_byte(c))
}

/// Every private use byte here starts with this UTF-8 lead byte, which ordinary
/// text never has.
fn may_hold_bytes(s: &str) -> bool {
    !s.is_ascii() && s.as_bytes().contains(&0xF4)
}

/// `str_to_multibyte`: the bytes of a unibyte string as eight-bit characters.
/// The UTF-8 length of each is unchanged.
pub fn to_multibyte(s: &str) -> Cow<'_, str> {
    if !may_hold_bytes(s) {
        return Cow::Borrowed(s);
    }
    Cow::Owned(
        s.chars()
            .map(|c| byte_in(c, UNIBYTE).map_or(c, eight_bit_char))
            .collect(),
    )
}

/// The text as it must be stored: `None` when it is fine as it is, else the
/// multibyte form of a string that mixes unibyte bytes with characters.
pub fn normalize(s: &str) -> Option<String> {
    (may_hold_bytes(s) && is_multibyte(s) && s.chars().any(is_unibyte_byte))
        .then(|| to_multibyte(s).into_owned())
}

/// The bytes of S in Emacs's internal encoding, with each raw byte as itself:
/// what `SSDATA` holds for a unibyte string, and what encoding a multibyte one
/// as UTF-8 writes.
pub fn to_bytes(s: &str) -> Cow<'_, [u8]> {
    if !may_hold_bytes(s) {
        return Cow::Borrowed(s.as_bytes());
    }
    let mut out = Vec::with_capacity(s.len());
    for c in s.chars() {
        match raw_byte(c) {
            Some(b) => out.push(b),
            None => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    Cow::Owned(out)
}

/// The bytes of S in Emacs's internal encoding, where a raw byte takes two
/// (`CHAR_STRING`): what `princ` writes to standard output.
pub fn to_internal(s: &str) -> Cow<'_, [u8]> {
    if !may_hold_bytes(s) {
        return Cow::Borrowed(s.as_bytes());
    }
    let mut out = Vec::with_capacity(s.len());
    for c in s.chars() {
        match raw_byte(c) {
            Some(b) => out.extend([0xC0 | (b >> 6 & 1), 0x80 | (b & 0x3F)]),
            None => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    Cow::Owned(out)
}

/// The unibyte string whose bytes are BYTES.
pub fn unibyte_string(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| unibyte_char(b)).collect()
}

/// BYTES read as UTF-8, each byte of an invalid sequence an eight-bit character.
pub fn from_utf8(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        out.push_str(chunk.valid());
        out.extend(chunk.invalid().iter().map(|&b| eight_bit_char(b)));
    }
    out
}

/// `SBYTES`: an eight-bit character takes two bytes in a multibyte string, a
/// byte of a unibyte string one.
pub fn byte_len(s: &str) -> usize {
    if !may_hold_bytes(s) {
        return s.len();
    }
    s.chars()
        .map(|c| match () {
            _ if is_unibyte_byte(c) => 1,
            _ if raw_byte(c).is_some() => 2,
            _ => c.len_utf8(),
        })
        .sum()
}
