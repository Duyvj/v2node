//! Go `encoding/json/jsontext.Decoder` as `GetUserList` drives it (ReadToken, PeekKind,
//! ReadValue) and as `json/v2.Unmarshal` checks a whole value: strict syntax (no invalid
//! UTF-8, no lone surrogates, no duplicate member names), with jsontext's error texts.
//! The texts are reproduced where recorded; other malformed input words its error best-effort
//! (ADR-019).

use std::collections::HashSet;

use crate::gofmt;

#[derive(Debug, PartialEq)]
pub enum JErr {
    /// `io.EOF`: the stream ended cleanly between top-level values.
    Eof,
    Syntax {
        msg: String,
        pointer: String,
        offset: usize,
    },
}

impl std::fmt::Display for JErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JErr::Eof => f.write_str("EOF"),
            JErr::Syntax {
                msg,
                pointer,
                offset,
            } => {
                f.write_str("jsontext: ")?;
                f.write_str(msg)?;
                if !pointer.is_empty() {
                    let q = gofmt::quote(pointer.as_bytes());
                    write!(f, " within {}", String::from_utf8_lossy(&q))?;
                }
                if *offset > 0 {
                    write!(f, " after offset {offset}")?;
                }
                Ok(())
            }
        }
    }
}

/// `jsonwire.InvalidTextError` rendering of the offending text.
fn render_what(what: &[u8]) -> String {
    let s = String::from_utf8_lossy(what);
    if s.chars().count() == 1 {
        return quote_rune(what);
    }
    let need_escape = std::str::from_utf8(what).is_err()
        || s.chars()
            .any(|r| r == '`' || r.is_whitespace() || !gofmt::is_print(r));
    if need_escape {
        String::from_utf8_lossy(&gofmt::quote(what)).into_owned()
    } else {
        format!("`{s}`")
    }
}

/// `jsonwire.QuoteRune`: the first rune, an invalid byte as `'\xNN'`.
fn quote_rune(b: &[u8]) -> String {
    match b.utf8_chunks().next() {
        Some(chunk) if !chunk.valid().is_empty() => {
            let r = chunk.valid().chars().next().unwrap_or('\u{fffd}');
            String::from_utf8_lossy(&gofmt::quote_rune(r)).into_owned()
        }
        _ => format!("'\\x{:x}'", b.first().copied().unwrap_or(0)),
    }
}

/// The first rune (or byte) at `b`, for invalid-character errors.
fn first_rune(b: &[u8]) -> &[u8] {
    match b.utf8_chunks().next() {
        Some(chunk) if !chunk.valid().is_empty() => {
            let n = chunk.valid().chars().next().map_or(1, char::len_utf8);
            &b[..n]
        }
        _ => &b[..b.len().min(1)],
    }
}

/// JSON pointer token escaping (`~` -> `~0`, `/` -> `~1`).
fn ptr_token(name: &str) -> String {
    name.replace('~', "~0").replace('/', "~1")
}

enum Frame {
    Obj {
        names: HashSet<String>,
        /// The member name read last (the value's pointer token).
        name: Option<String>,
        /// 0: just opened, 1: name read, 2: value read.
        state: u8,
    },
    Arr {
        count: usize,
        /// The element being read is `count - 1`.
        started: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    ObjStart,
    ObjEnd,
    ArrStart,
    ArrEnd,
    Str,
    Num,
    Lit,
}

pub struct Token {
    pub kind: Kind,
    /// The decoded string for `Str`.
    pub text: String,
    pub start: usize,
    pub end: usize,
}

pub struct Decoder<'a> {
    pub b: &'a [u8],
    pub i: usize,
    stack: Vec<Frame>,
}

impl<'a> Decoder<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Decoder {
            b,
            i: 0,
            stack: Vec::new(),
        }
    }

    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    /// Pointer of the container stack (the containers themselves).
    fn container_pointer(&self) -> String {
        let mut p = String::new();
        for (k, f) in self.stack.iter().enumerate() {
            // Each container but the innermost contributes the token of its current child.
            if k + 1 == self.stack.len() {
                break;
            }
            match f {
                Frame::Obj { name, .. } => {
                    p.push('/');
                    p.push_str(&ptr_token(name.as_deref().unwrap_or("")));
                }
                Frame::Arr { count, .. } => {
                    p.push('/');
                    p.push_str(&count.saturating_sub(1).to_string());
                }
            }
        }
        p
    }

    /// Pointer of the value being read now.
    fn value_pointer(&self) -> String {
        let mut p = self.container_pointer();
        match self.stack.last() {
            Some(Frame::Obj { name, .. }) => {
                p.push('/');
                p.push_str(&ptr_token(name.as_deref().unwrap_or("")));
            }
            Some(Frame::Arr { count, .. }) => {
                p.push('/');
                p.push_str(&count.saturating_sub(1).to_string());
            }
            None => {}
        }
        p
    }

    fn syntax(&self, msg: String, pointer: String, offset: usize) -> JErr {
        JErr::Syntax {
            msg,
            pointer,
            offset,
        }
    }

    fn eof(&self, pointer: String) -> JErr {
        self.syntax("unexpected EOF".into(), pointer, self.b.len())
    }

    fn invalid_char(&self, at: usize, where_: &str, pointer: String) -> JErr {
        let what = render_what(first_rune(&self.b[at..]));
        self.syntax(format!("invalid character {what} {where_}"), pointer, at)
    }

    fn hex4(&self, at: usize) -> Option<u32> {
        let h = self.b.get(at..at + 4)?;
        let s = std::str::from_utf8(h).ok()?;
        if !s.bytes().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        u32::from_str_radix(s, 16).ok()
    }

    /// A string at `self.i` (which is `"`), strictly validated.
    fn string(&mut self, pointer: &str) -> Result<String, JErr> {
        let mut out = String::new();
        let mut i = self.i + 1;
        loop {
            let Some(&c) = self.b.get(i) else {
                return Err(self.eof(pointer.to_string()));
            };
            match c {
                b'"' => {
                    self.i = i + 1;
                    return Ok(out);
                }
                b'\\' => {
                    let Some(&e) = self.b.get(i + 1) else {
                        return Err(self.eof(pointer.to_string()));
                    };
                    let simple = match e {
                        b'"' => Some('"'),
                        b'\\' => Some('\\'),
                        b'/' => Some('/'),
                        b'b' => Some('\u{8}'),
                        b'f' => Some('\u{c}'),
                        b'n' => Some('\n'),
                        b'r' => Some('\r'),
                        b't' => Some('\t'),
                        _ => None,
                    };
                    if let Some(ch) = simple {
                        out.push(ch);
                        i += 2;
                        continue;
                    }
                    if e != b'u' {
                        let what = render_what(&self.b[i..i + 2]);
                        return Err(self.syntax(
                            format!("invalid escape sequence {what} in string"),
                            pointer.into(),
                            i,
                        ));
                    }
                    let Some(hi) = self.hex4(i + 2) else {
                        if self.b.len() < i + 6 {
                            return Err(self.eof(pointer.to_string()));
                        }
                        let what = render_what(&self.b[i..i + 6]);
                        return Err(self.syntax(
                            format!("invalid escape sequence {what} in string"),
                            pointer.into(),
                            i,
                        ));
                    };
                    if (0xD800..0xDC00).contains(&hi) {
                        let lo = (self.b.get(i + 6..i + 8) == Some(b"\\u"))
                            .then(|| self.hex4(i + 8))
                            .flatten();
                        match lo {
                            Some(lo) if (0xDC00..0xE000).contains(&lo) => {
                                out.push(
                                    char::from_u32(0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00))
                                        .unwrap_or('\u{fffd}'),
                                );
                                i += 12;
                            }
                            _ => {
                                if self.b.len() < i + 12
                                    && lo.is_none()
                                    && self.b[i + 6..].iter().all(|&c| c != b'"')
                                {
                                    return Err(self.eof(pointer.to_string()));
                                }
                                let end = (i + 12).min(self.b.len());
                                let what = render_what(&self.b[i..end]);
                                return Err(self.syntax(
                                    format!("invalid surrogate pair {what} in string"),
                                    pointer.into(),
                                    i,
                                ));
                            }
                        }
                    } else if (0xDC00..0xE000).contains(&hi) {
                        let what = render_what(&self.b[i..i + 6]);
                        return Err(self.syntax(
                            format!("invalid escape sequence {what} in string"),
                            pointer.into(),
                            i,
                        ));
                    } else {
                        out.push(char::from_u32(hi).unwrap_or('\u{fffd}'));
                        i += 6;
                    }
                }
                0..=0x1F => {
                    return Err(self.invalid_char(
                        i,
                        "in string (expecting non-control character)",
                        pointer.into(),
                    ));
                }
                0x80.. => {
                    let rest = &self.b[i..];
                    let chunk = rest.utf8_chunks().next();
                    match chunk {
                        Some(ch) if !ch.valid().is_empty() => {
                            let r = ch.valid().chars().next().unwrap_or('\u{fffd}');
                            out.push(r);
                            i += r.len_utf8();
                        }
                        Some(ch)
                            if ch.invalid().len() < 4
                                && i + ch.invalid().len() == self.b.len()
                                && valid_prefix(ch.invalid()) =>
                        {
                            return Err(self.eof(pointer.to_string()));
                        }
                        _ => {
                            return Err(self.syntax("invalid UTF-8".into(), pointer.into(), i));
                        }
                    }
                }
                _ => {
                    out.push(c as char);
                    i += 1;
                }
            }
        }
    }

    fn number(&mut self, pointer: &str) -> Result<(), JErr> {
        let b = self.b;
        let mut i = self.i;
        let digit = |i: usize| b.get(i).is_some_and(u8::is_ascii_digit);
        let need_digit = |i: usize, d: &Self| -> Result<(), JErr> {
            match b.get(i) {
                None => Err(d.eof(pointer.to_string())),
                Some(c) if c.is_ascii_digit() => Ok(()),
                Some(_) => Err(d.invalid_char(i, "in number (expecting digit)", pointer.into())),
            }
        };
        if b[i] == b'-' {
            i += 1;
        }
        need_digit(i, self)?;
        if b[i] == b'0' {
            i += 1;
        } else {
            while digit(i) {
                i += 1;
            }
        }
        if b.get(i) == Some(&b'.') {
            i += 1;
            need_digit(i, self)?;
            while digit(i) {
                i += 1;
            }
        }
        if matches!(b.get(i), Some(b'e' | b'E')) {
            i += 1;
            if matches!(b.get(i), Some(b'+' | b'-')) {
                i += 1;
            }
            need_digit(i, self)?;
            while digit(i) {
                i += 1;
            }
        }
        self.i = i;
        Ok(())
    }

    fn literal(&mut self, word: &str, pointer: &str) -> Result<(), JErr> {
        for (k, &want) in word.as_bytes().iter().enumerate() {
            match self.b.get(self.i + k) {
                None => return Err(self.eof(pointer.to_string())),
                Some(&got) if got == want => {}
                Some(_) => {
                    let quoted =
                        String::from_utf8_lossy(&gofmt::quote_rune(want as char)).into_owned();
                    return Err(self.invalid_char(
                        self.i + k,
                        &format!("in literal {word} (expecting {quoted})"),
                        pointer.into(),
                    ));
                }
            }
        }
        self.i += word.len();
        Ok(())
    }

    /// The start of a value at `self.i` (whitespace skipped).
    fn value_token(&mut self) -> Result<Token, JErr> {
        let pointer = self.value_pointer();
        let start = self.i;
        let Some(&c) = self.b.get(self.i) else {
            return Err(self.eof(pointer));
        };
        let (kind, text) = match c {
            b'{' => {
                self.i += 1;
                self.stack.push(Frame::Obj {
                    names: HashSet::new(),
                    name: None,
                    state: 0,
                });
                (Kind::ObjStart, String::new())
            }
            b'[' => {
                self.i += 1;
                self.stack.push(Frame::Arr {
                    count: 0,
                    started: false,
                });
                (Kind::ArrStart, String::new())
            }
            b'"' => (Kind::Str, self.string(&pointer)?),
            b't' => {
                self.literal("true", &pointer)?;
                (Kind::Lit, String::new())
            }
            b'f' => {
                self.literal("false", &pointer)?;
                (Kind::Lit, String::new())
            }
            b'n' => {
                self.literal("null", &pointer)?;
                (Kind::Lit, String::new())
            }
            b'-' | b'0'..=b'9' => {
                self.number(&pointer)?;
                (Kind::Num, String::new())
            }
            _ => return Err(self.invalid_char(self.i, "at start of value", pointer)),
        };
        Ok(Token {
            kind,
            text,
            start,
            end: self.i,
        })
    }

    /// `Decoder.ReadToken`.
    pub fn read_token(&mut self) -> Result<Token, JErr> {
        enum Top {
            None,
            Arr(bool),
            Obj(u8),
        }
        self.ws();
        let at = self.i;
        let at_end = at >= self.b.len();
        let top = match self.stack.last() {
            None => Top::None,
            Some(Frame::Arr { started, .. }) => Top::Arr(*started),
            Some(Frame::Obj { state, .. }) => Top::Obj(*state),
        };
        match top {
            Top::None => {
                if at_end {
                    return Err(JErr::Eof);
                }
                self.value_token()
            }
            Top::Arr(started) => {
                let p = self.container_pointer();
                if at_end {
                    return Err(self.eof(p));
                }
                let c = self.b[at];
                if c == b']' {
                    self.stack.pop();
                    self.i += 1;
                    self.after_value();
                    return Ok(Token {
                        kind: Kind::ArrEnd,
                        text: String::new(),
                        start: at,
                        end: at + 1,
                    });
                }
                if started {
                    if c != b',' {
                        return Err(self.invalid_char(
                            at,
                            "after array element (expecting ',' or ']')",
                            p,
                        ));
                    }
                    self.i += 1;
                    self.ws();
                    if matches!(self.b.get(self.i), Some(b']' | b'}')) {
                        return Err(self.invalid_char(at, "at start of value", p));
                    }
                }
                if let Some(Frame::Arr { count, started }) = self.stack.last_mut() {
                    *count += 1;
                    *started = true;
                }
                let t = self.value_token()?;
                if !matches!(t.kind, Kind::ObjStart | Kind::ArrStart) {
                    self.after_value();
                }
                Ok(t)
            }
            Top::Obj(1) => {
                if at_end {
                    let p = self.value_pointer();
                    return Err(self.eof(p));
                }
                if self.b[at] != b':' {
                    let p = self.value_pointer();
                    return Err(self.invalid_char(at, "after object name (expecting ':')", p));
                }
                self.i += 1;
                self.ws();
                if let Some(Frame::Obj { state, .. }) = self.stack.last_mut() {
                    *state = 2;
                }
                let t = self.value_token()?;
                if !matches!(t.kind, Kind::ObjStart | Kind::ArrStart) {
                    self.after_value();
                }
                Ok(t)
            }
            Top::Obj(state) => {
                let p = self.container_pointer();
                if at_end {
                    return Err(self.eof(p));
                }
                let c = self.b[at];
                if c == b'}' {
                    self.stack.pop();
                    self.i += 1;
                    self.after_value();
                    return Ok(Token {
                        kind: Kind::ObjEnd,
                        text: String::new(),
                        start: at,
                        end: at + 1,
                    });
                }
                if state == 3 {
                    if c != b',' {
                        return Err(self.invalid_char(
                            at,
                            "after object value (expecting ',' or '}')",
                            p,
                        ));
                    }
                    self.i += 1;
                    self.ws();
                }
                match self.b.get(self.i) {
                    None => return Err(self.eof(p)),
                    Some(b'"') => {}
                    Some(_) => {
                        return Err(self.invalid_char(
                            self.i,
                            "at start of string (expecting '\"')",
                            p,
                        ));
                    }
                }
                let start = self.i;
                let name = self.string(&p)?;
                let mut dup = false;
                if let Some(Frame::Obj {
                    names,
                    name: last,
                    state,
                }) = self.stack.last_mut()
                {
                    dup = !names.insert(name.clone());
                    *last = Some(name.clone());
                    *state = 1;
                }
                if dup {
                    let q = gofmt::quote(name.as_bytes());
                    return Err(self.syntax(
                        format!(
                            "duplicate object member name {}",
                            String::from_utf8_lossy(&q)
                        ),
                        p,
                        0,
                    ));
                }
                Ok(Token {
                    kind: Kind::Str,
                    text: name,
                    start,
                    end: self.i,
                })
            }
        }
    }
    /// A value just completed inside the innermost container.
    fn after_value(&mut self) {
        if let Some(Frame::Obj { state, .. }) = self.stack.last_mut() {
            *state = 3;
        }
    }

    /// `Decoder.PeekKind` reporting only whether the next token closes an array.
    pub fn peek_is_arr_end(&mut self) -> bool {
        self.ws();
        self.b.get(self.i) == Some(&b']')
    }

    /// `Decoder.ReadValue`: the next complete value's byte span.
    pub fn read_value(&mut self) -> Result<(usize, usize), JErr> {
        let depth = self.stack.len();
        let first = self.read_token()?;
        if matches!(first.kind, Kind::ObjStart | Kind::ArrStart) {
            loop {
                let t = self.read_token()?;
                if self.stack.len() == depth && matches!(t.kind, Kind::ObjEnd | Kind::ArrEnd) {
                    return Ok((first.start, t.end));
                }
            }
        }
        Ok((first.start, first.end))
    }

    /// `json/v2.Unmarshal`'s whole-input check: one value, then only whitespace.
    pub fn check_whole(b: &'a [u8]) -> Result<(), JErr> {
        let mut d = Decoder::new(b);
        match d.read_value() {
            Ok(_) => {}
            Err(JErr::Eof) => return Err(d.eof(String::new())),
            Err(e) => return Err(e),
        }
        d.ws();
        if d.i < b.len() {
            return Err(d.invalid_char(d.i, "after top-level value", String::new()));
        }
        Ok(())
    }
}

/// Whether `b` could start a valid UTF-8 sequence that was cut off.
fn valid_prefix(b: &[u8]) -> bool {
    let Some(&first) = b.first() else {
        return false;
    };
    let need = match first {
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => return false,
    };
    b.len() < need && b[1..].iter().all(|&c| (0x80..0xC0).contains(&c))
}
