//! Go `encoding/json` v1 API (GOEXPERIMENT=jsonv2 build) syntax pass: the whole input is
//! checked first, with Go's syntax error texts, and kept as a tree that remembers duplicate
//! members, number literals and each value's byte span (for `json.RawMessage`).

pub enum Raw {
    Null,
    Bool(bool),
    /// The literal as written.
    Num(String),
    Str(String),
    Arr(Vec<Node>),
    /// Members in input order, duplicates kept.
    Obj(Vec<(String, Node)>),
}

pub struct Node {
    pub v: Raw,
    pub start: usize,
    pub end: usize,
}

impl Node {
    /// Go's name for the JSON kind in v1 type errors.
    pub fn kind(&self) -> &'static str {
        match self.v {
            Raw::Null => "null",
            Raw::Bool(_) => "bool",
            Raw::Num(_) => "number",
            Raw::Str(_) => "string",
            Raw::Arr(_) => "array",
            Raw::Obj(_) => "object",
        }
    }
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
}

pub const EOF: &str = "unexpected end of JSON input";

/// Go `quoteChar` on a rune.
fn quote_char(c: char) -> String {
    match c {
        '\'' => "'\\''".into(),
        '"' => "'\"'".into(),
        _ => {
            let q = crate::gofmt::quote(c.to_string().as_bytes());
            let inner = String::from_utf8_lossy(&q[1..q.len() - 1]).into_owned();
            format!("'{inner}'")
        }
    }
}

impl Parser<'_> {
    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    fn peek_char(&self) -> char {
        let rest = &self.b[self.i..];
        match rest.utf8_chunks().next() {
            Some(chunk) if !chunk.valid().is_empty() => {
                chunk.valid().chars().next().unwrap_or('\u{fffd}')
            }
            _ => '\u{fffd}',
        }
    }

    fn invalid(&self, context: &str) -> String {
        format!(
            "invalid character {} {context}",
            quote_char(self.peek_char())
        )
    }

    fn value(&mut self) -> Result<Node, String> {
        self.ws();
        let start = self.i;
        let Some(&c) = self.b.get(self.i) else {
            return Err(EOF.into());
        };
        let v = match c {
            b'{' => self.object()?,
            b'[' => self.array()?,
            b'"' => Raw::Str(self.string()?),
            b't' => self.literal("true", Raw::Bool(true))?,
            b'f' => self.literal("false", Raw::Bool(false))?,
            b'n' => self.literal("null", Raw::Null)?,
            b'-' | b'0'..=b'9' => self.number()?,
            _ => return Err(self.invalid("looking for beginning of value")),
        };
        Ok(Node {
            v,
            start,
            end: self.i,
        })
    }

    fn literal(&mut self, word: &str, v: Raw) -> Result<Raw, String> {
        for (k, &want) in word.as_bytes().iter().enumerate() {
            match self.b.get(self.i) {
                None => return Err(EOF.into()),
                Some(&got) if got == want => self.i += 1,
                Some(_) if k == 0 => return Err(self.invalid("looking for beginning of value")),
                Some(_) => {
                    return Err(format!(
                        "invalid character {} in literal {word} (expecting {})",
                        quote_char(self.peek_char()),
                        quote_char(want as char)
                    ));
                }
            }
        }
        Ok(v)
    }

    fn digits(&mut self) {
        while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
            self.i += 1;
        }
    }

    fn number(&mut self) -> Result<Raw, String> {
        let start = self.i;
        if self.b[self.i] == b'-' {
            self.i += 1;
            match self.b.get(self.i) {
                None => return Err(EOF.into()),
                Some(c) if c.is_ascii_digit() => {}
                Some(_) => return Err(self.invalid("in numeric literal")),
            }
        }
        if self.b[self.i] == b'0' {
            self.i += 1;
        } else {
            self.digits();
        }
        if self.b.get(self.i) == Some(&b'.') {
            self.i += 1;
            match self.b.get(self.i) {
                None => return Err(EOF.into()),
                Some(c) if c.is_ascii_digit() => self.digits(),
                Some(_) => return Err(self.invalid("after decimal point in numeric literal")),
            }
        }
        if matches!(self.b.get(self.i), Some(b'e' | b'E')) {
            self.i += 1;
            if matches!(self.b.get(self.i), Some(b'+' | b'-')) {
                self.i += 1;
            }
            match self.b.get(self.i) {
                None => return Err(EOF.into()),
                Some(c) if c.is_ascii_digit() => self.digits(),
                Some(_) => return Err(self.invalid("in exponent of numeric literal")),
            }
        }
        Ok(Raw::Num(
            String::from_utf8_lossy(&self.b[start..self.i]).into_owned(),
        ))
    }

    fn hex4(&mut self) -> Option<u32> {
        let h = self.b.get(self.i..self.i + 4)?;
        let s = std::str::from_utf8(h).ok()?;
        if !s.bytes().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        self.i += 4;
        u32::from_str_radix(s, 16).ok()
    }

    fn string(&mut self) -> Result<String, String> {
        self.i += 1;
        let mut out: Vec<u8> = Vec::new();
        loop {
            let Some(&c) = self.b.get(self.i) else {
                return Err(EOF.into());
            };
            match c {
                b'"' => {
                    self.i += 1;
                    return Ok(String::from_utf8_lossy(&out).into_owned());
                }
                b'\\' => {
                    let esc_start = self.i;
                    self.i += 1;
                    let Some(&e) = self.b.get(self.i) else {
                        return Err(EOF.into());
                    };
                    self.i += 1;
                    match e {
                        b'"' => out.push(b'"'),
                        b'\\' => out.push(b'\\'),
                        b'/' => out.push(b'/'),
                        b'b' => out.push(8),
                        b'f' => out.push(12),
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'u' => {
                            let Some(hi) = self.hex4() else {
                                if self.b.len() < self.i + 4 {
                                    return Err(EOF.into());
                                }
                                let seq = String::from_utf8_lossy(&self.b[esc_start..self.i + 4]);
                                return Err(format!("invalid escape sequence `{seq}` in string"));
                            };
                            let mut ch = char::from_u32(hi);
                            if (0xD800..0xDC00).contains(&hi) {
                                let save = self.i;
                                ch = None;
                                if self.b.get(self.i..self.i + 2) == Some(b"\\u") {
                                    self.i += 2;
                                    match self.hex4() {
                                        Some(lo) if (0xDC00..0xE000).contains(&lo) => {
                                            ch = char::from_u32(
                                                0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00),
                                            );
                                        }
                                        _ => self.i = save,
                                    }
                                }
                            }
                            let ch = ch.unwrap_or('\u{fffd}');
                            let mut buf = [0u8; 4];
                            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                        }
                        _ => {
                            let seq = String::from_utf8_lossy(&self.b[esc_start..self.i]);
                            return Err(format!("invalid escape sequence `{seq}` in string"));
                        }
                    }
                }
                0..=0x1F => return Err(self.invalid("in string")),
                _ => {
                    out.push(c);
                    self.i += 1;
                }
            }
        }
    }

    fn object(&mut self) -> Result<Raw, String> {
        self.i += 1;
        let mut members = Vec::new();
        self.ws();
        if self.b.get(self.i) == Some(&b'}') {
            self.i += 1;
            return Ok(Raw::Obj(members));
        }
        loop {
            self.ws();
            match self.b.get(self.i) {
                None => return Err(EOF.into()),
                Some(b'"') => {}
                Some(_) => return Err(self.invalid("looking for beginning of object key string")),
            }
            let key = self.string()?;
            self.ws();
            match self.b.get(self.i) {
                None => return Err(EOF.into()),
                Some(b':') => self.i += 1,
                Some(_) => return Err(self.invalid("after object key")),
            }
            let v = self.value()?;
            members.push((key, v));
            self.ws();
            match self.b.get(self.i) {
                None => return Err(EOF.into()),
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    return Ok(Raw::Obj(members));
                }
                Some(_) => return Err(self.invalid("after object key:value pair")),
            }
        }
    }

    fn array(&mut self) -> Result<Raw, String> {
        self.i += 1;
        let mut items = Vec::new();
        self.ws();
        if self.b.get(self.i) == Some(&b']') {
            self.i += 1;
            return Ok(Raw::Arr(items));
        }
        loop {
            items.push(self.value()?);
            self.ws();
            match self.b.get(self.i) {
                None => return Err(EOF.into()),
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    return Ok(Raw::Arr(items));
                }
                Some(_) => return Err(self.invalid("after array element")),
            }
        }
    }
}

/// One complete JSON value with nothing but whitespace after it, or Go's syntax error text.
pub fn parse(b: &[u8]) -> Result<Node, String> {
    let mut p = Parser { b, i: 0 };
    let v = p.value()?;
    p.ws();
    if p.i < b.len() {
        return Err(p.invalid("after top-level value"));
    }
    Ok(v)
}

/// v1 type error location: `Go value`, `Go struct field T.a.b`, or `T.a.0` when the last
/// path token is an index.
pub fn type_error(what: &str, root: &str, path: &[String], go_type: &str) -> String {
    if path.is_empty() {
        return format!("json: cannot unmarshal {what} into Go value of type {go_type}");
    }
    let joined = path.join(".");
    let last = path.last().map(String::as_str).unwrap_or("");
    let numeric = !last.is_empty() && last.bytes().all(|c| c.is_ascii_digit());
    let field = if numeric { "" } else { "Go struct field " };
    format!("json: cannot unmarshal {what} into {field}{root}.{joined} of type {go_type}")
}
