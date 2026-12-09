//! Go's text formatting where it reaches output: `strconv.Quote` (`%q`), `strconv.QuoteRune`,
//! `%#q` on a `[]string`, and `unicode.IsPrint`. Go strings are bytes, so these take bytes.

use unicode_general_category::{GeneralCategory as G, get_general_category};

/// Go `strconv.IsPrint` / `unicode.IsPrint`: letters, marks, numbers, punctuation, symbols and the
/// ASCII space.
pub fn is_print(c: char) -> bool {
    let r = u32::from(c);
    if r <= 0xFF {
        return (0x20..=0x7E).contains(&r) || ((0xA1..=0xFF).contains(&r) && r != 0xAD);
    }
    matches!(
        get_general_category(c),
        G::UppercaseLetter
            | G::LowercaseLetter
            | G::TitlecaseLetter
            | G::ModifierLetter
            | G::OtherLetter
            | G::NonspacingMark
            | G::SpacingMark
            | G::EnclosingMark
            | G::DecimalNumber
            | G::LetterNumber
            | G::OtherNumber
            | G::ConnectorPunctuation
            | G::DashPunctuation
            | G::OpenPunctuation
            | G::ClosePunctuation
            | G::InitialPunctuation
            | G::FinalPunctuation
            | G::OtherPunctuation
            | G::MathSymbol
            | G::CurrencySymbol
            | G::ModifierSymbol
            | G::OtherSymbol
    )
}

const HEX: &[u8; 16] = b"0123456789abcdef";

fn escaped_rune(out: &mut Vec<u8>, c: char, quote: char) {
    if c == quote || c == '\\' {
        out.push(b'\\');
        push_char(out, c);
        return;
    }
    if is_print(c) {
        push_char(out, c);
        return;
    }
    let r = u32::from(c);
    match c {
        '\u{7}' => out.extend_from_slice(b"\\a"),
        '\u{8}' => out.extend_from_slice(b"\\b"),
        '\u{c}' => out.extend_from_slice(b"\\f"),
        '\n' => out.extend_from_slice(b"\\n"),
        '\r' => out.extend_from_slice(b"\\r"),
        '\t' => out.extend_from_slice(b"\\t"),
        '\u{b}' => out.extend_from_slice(b"\\v"),
        _ if r < 0x20 || r == 0x7F => {
            out.extend_from_slice(b"\\x");
            out.push(HEX[(r >> 4) as usize & 0xF]);
            out.push(HEX[r as usize & 0xF]);
        }
        _ if r < 0x10000 => {
            out.extend_from_slice(b"\\u");
            for shift in [12, 8, 4, 0] {
                out.push(HEX[(r >> shift) as usize & 0xF]);
            }
        }
        _ => {
            out.extend_from_slice(b"\\U");
            for shift in [28, 24, 20, 16, 12, 8, 4, 0] {
                out.push(HEX[(r >> shift) as usize & 0xF]);
            }
        }
    }
}

fn push_char(out: &mut Vec<u8>, c: char) {
    let mut buf = [0u8; 4];
    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
}

/// Go `strconv.Quote`: each invalid UTF-8 byte becomes `\xNN`.
pub fn quote(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() + 2);
    out.push(b'"');
    for chunk in s.utf8_chunks() {
        for c in chunk.valid().chars() {
            escaped_rune(&mut out, c, '"');
        }
        for &b in chunk.invalid() {
            out.extend_from_slice(b"\\x");
            out.push(HEX[(b >> 4) as usize]);
            out.push(HEX[(b & 0xF) as usize]);
        }
    }
    out.push(b'"');
    out
}

/// Go `strconv.QuoteRune` (`%q` of a rune).
pub fn quote_rune(c: char) -> Vec<u8> {
    let mut out = vec![b'\''];
    escaped_rune(&mut out, c, '\'');
    out.push(b'\'');
    out
}

/// Go `strconv.CanBackquote`.
fn can_backquote(s: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(s) else {
        return false;
    };
    text.chars().all(|c| {
        let r = u32::from(c);
        c != '\u{feff}' && !(r < 0x20 && c != '\t') && c != '`' && r != 0x7F
    })
}

/// Go `%#q` of a `[]string`: `[` elements joined by a space `]`, each back-quoted when it can be.
pub fn quote_slice_sharp(items: &[Vec<u8>]) -> Vec<u8> {
    let mut out = vec![b'['];
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(b' ');
        }
        if can_backquote(item) {
            out.push(b'`');
            out.extend_from_slice(item);
            out.push(b'`');
        } else {
            out.extend_from_slice(&quote(item));
        }
    }
    out.push(b']');
    out
}

/// Go `strings.ToLower`: simple per-rune mapping; an invalid byte becomes U+FFFD.
pub fn to_lower(s: &[u8]) -> Vec<u8> {
    if s.is_ascii() {
        return s.to_ascii_lowercase();
    }
    let mut out = Vec::with_capacity(s.len());
    for chunk in s.utf8_chunks() {
        for c in chunk.valid().chars() {
            // Rust's full mapping differs only for U+0130 ("i\u{307}"); Go maps it to 'i'.
            let lower = c.to_lowercase().next().unwrap_or(c);
            push_char(&mut out, lower);
        }
        for _ in chunk.invalid() {
            out.extend_from_slice("\u{fffd}".as_bytes());
        }
    }
    out
}

/// The shortest decimal digits of a finite `f` and the exponent `e` with
/// `|f| = 0.d1d2... * 10^e` (Go's `decimalSlice.dp`).
fn shortest(f: f64) -> (bool, String, i32) {
    let s = format!("{:e}", f.abs());
    let (mantissa, exp) = s.split_once('e').unwrap_or((&s, "0"));
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let exp: i32 = exp.parse().unwrap_or(0);
    let digits = if digits.chars().all(|c| c == '0') {
        "0".to_string()
    } else {
        digits
    };
    (f.is_sign_negative(), digits, exp + 1)
}

fn special(f: f64) -> Option<&'static str> {
    if f.is_nan() {
        Some("NaN")
    } else if f == f64::INFINITY {
        Some("+Inf")
    } else if f == f64::NEG_INFINITY {
        Some("-Inf")
    } else {
        None
    }
}

fn layout_f(neg: bool, digits: &str, dp: i32) -> String {
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    if digits == "0" {
        out.push('0');
        return out;
    }
    let n = digits.len() as i32;
    if dp <= 0 {
        out.push_str("0.");
        out.extend(std::iter::repeat_n('0', (-dp) as usize));
        out.push_str(digits);
    } else if dp >= n {
        out.push_str(digits);
        out.extend(std::iter::repeat_n('0', (dp - n) as usize));
    } else {
        out.push_str(&digits[..dp as usize]);
        out.push('.');
        out.push_str(&digits[dp as usize..]);
    }
    out
}

fn layout_e(neg: bool, digits: &str, dp: i32) -> String {
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    out.push_str(&digits[..1]);
    if digits.len() > 1 {
        out.push('.');
        out.push_str(&digits[1..]);
    }
    let exp = if digits == "0" { 0 } else { dp - 1 };
    out.push('e');
    out.push(if exp < 0 { '-' } else { '+' });
    out.push_str(&format!("{:02}", exp.abs()));
    out
}

/// Go `strconv.FormatFloat(f, 'f', -1, 64)`.
pub fn format_float_f(f: f64) -> String {
    if let Some(s) = special(f) {
        return s.into();
    }
    let (neg, digits, dp) = shortest(f);
    layout_f(neg, &digits, dp)
}

/// Go `strconv.FormatFloat(f, 'g', -1, 64)` (logrus float fields).
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "logrus float fields, used by the server port")
)]
pub fn format_float_g(f: f64) -> String {
    if let Some(s) = special(f) {
        return s.into();
    }
    let (neg, digits, dp) = shortest(f);
    let exp = dp - 1;
    if digits != "0" && !(-4..6).contains(&exp) {
        layout_e(neg, &digits, dp)
    } else {
        layout_f(neg, &digits, dp)
    }
}

/// Go `fmt.Sprint` of a float64 (`%v`).
pub fn format_float_v(f: f64) -> String {
    if let Some(s) = special(f) {
        return s.into();
    }
    let (neg, digits, dp) = shortest(f);
    let exp = dp - 1;
    if digits != "0" && !(-4..21).contains(&exp) {
        layout_e(neg, &digits, dp)
    } else {
        layout_f(neg, &digits, dp)
    }
}

/// Go `int64(f)` on amd64 (`CVTTSD2SQ`): out of range and NaN give `i64::MIN`.
pub fn f64_to_i64_amd64(f: f64) -> i64 {
    if f.is_nan() || f >= 9_223_372_036_854_775_808.0 || f < -9_223_372_036_854_775_808.0 {
        i64::MIN
    } else {
        f as i64
    }
}

/// Go `int64(f)` on the build's architecture: amd64 as above; arm64 (`FCVTZS`) saturates and gives 0 for NaN,
/// which is Rust's `as`.
pub fn f64_to_i64(f: f64) -> i64 {
    if cfg!(target_arch = "aarch64") {
        f as i64
    } else {
        f64_to_i64_amd64(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floats_like_go() {
        assert_eq!(format_float_f(1e21), "1000000000000000000000");
        assert_eq!(format_float_f(-0.0), "-0");
        assert_eq!(format_float_f(1e-7), "0.0000001");
        assert_eq!(
            format_float_f(12345678901234567890.0),
            "12345678901234567000"
        );
        assert_eq!(format_float_f(-12345.6), "-12345.6");
        assert_eq!(format_float_f(0.1), "0.1");
        assert_eq!(format_float_g(1e6), "1e+06");
        assert_eq!(format_float_g(123456.0), "123456");
        assert_eq!(format_float_g(1.5e-7), "1.5e-07");
        assert_eq!(format_float_v(1e6), "1000000");
        assert_eq!(format_float_v(1e21), "1e+21");
        assert_eq!(f64_to_i64_amd64(1e20), i64::MIN);
        assert_eq!(f64_to_i64_amd64(-1.9), -1);
        assert_eq!(to_lower("NODE\u{130}D".as_bytes()), b"nodeid");
        assert_eq!(to_lower("Api\u{212a}ey".as_bytes()), b"apikey");
    }

    fn q(s: &[u8]) -> String {
        String::from_utf8(quote(s)).unwrap()
    }

    #[test]
    fn quotes_like_go() {
        assert_eq!(q(b"plain"), "\"plain\"");
        assert_eq!(q("a\u{a0}b".as_bytes()), "\"a\\u00a0b\"");
        assert_eq!(q("a\u{200d}b".as_bytes()), "\"a\\u200db\"");
        assert_eq!(q("héllo 日本語 👍🏽".as_bytes()), "\"héllo 日本語 👍🏽\"");
        assert_eq!(q(b"t\tn\n\x01\x7f\"\\'"), "\"t\\tn\\n\\x01\\x7f\\\"\\\\'\"");
        assert_eq!(q(b"\xff\xe2\x82A"), "\"\\xff\\xe2\\x82A\"");
        assert_eq!(q("\u{e0001}".as_bytes()), "\"\\U000e0001\"");
    }

    #[test]
    fn quotes_runes_and_slices() {
        assert_eq!(quote_rune('x'), b"'x'");
        assert_eq!(quote_rune('\''), b"'\\''");
        assert_eq!(quote_rune('"'), b"'\"'");
        assert_eq!(quote_rune('\u{1}'), b"'\\x01'");
        assert_eq!(
            quote_slice_sharp(&[b"foo".to_vec(), b"a`b".to_vec(), b"t\tx".to_vec()]),
            b"[`foo` \"a`b\" `t\tx`]"
        );
    }
}
