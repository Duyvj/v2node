//! User list (`GetUserList`, msgpack or JSON) and alive list (`GetUserAlive`) bodies, decoded
//! like `api/v2board/user.go`: vmihailenco/msgpack v5, jsontext token scan + `json/v2`.

use super::jsontext::{Decoder, JErr, Kind};
use crate::gojson::{self, Node, Raw};

#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct UserInfo {
    pub id: i64,
    pub uuid: String,
    pub speed_limit: i64,
    pub device_limit: i64,
}

// ---------------------------------------------------------------- msgpack

struct Mp<'a> {
    b: &'a [u8],
    i: usize,
}

impl Mp<'_> {
    fn code(&mut self) -> Result<u8, String> {
        let c = *self.b.get(self.i).ok_or("EOF")?;
        self.i += 1;
        Ok(c)
    }

    /// `io.ReadFull`: nothing left is `EOF`, a short read `unexpected EOF`.
    fn take(&mut self, n: usize) -> Result<&[u8], String> {
        let left = self.b.len() - self.i;
        if left < n {
            self.i = self.b.len();
            return Err(if left == 0 { "EOF" } else { "unexpected EOF" }.into());
        }
        let s = &self.b[self.i..self.i + n];
        self.i += n;
        Ok(s)
    }

    fn uint(&mut self, n: usize) -> Result<u64, String> {
        Ok(self
            .take(n)?
            .iter()
            .fold(0u64, |a, &b| (a << 8) | u64::from(b)))
    }

    /// Length of a map (`None` for nil), or an error naming the code.
    fn map_len(&mut self, c: u8) -> Result<Option<usize>, String> {
        match c {
            0xc0 => Ok(None),
            0x80..=0x8f => Ok(Some(usize::from(c & 0x0f))),
            0xde => Ok(Some(self.uint(2)? as usize)),
            0xdf => Ok(Some(self.uint(4)? as usize)),
            _ => Err(format!(
                "msgpack: unexpected code={c:x} decoding map length"
            )),
        }
    }

    fn array_len(&mut self, c: u8) -> Result<Option<usize>, String> {
        match c {
            0xc0 => Ok(None),
            0x90..=0x9f => Ok(Some(usize::from(c & 0x0f))),
            0xdc => Ok(Some(self.uint(2)? as usize)),
            0xdd => Ok(Some(self.uint(4)? as usize)),
            _ => Err(format!("msgpack: invalid code={c:x} decoding array length")),
        }
    }

    fn bytes_len(&mut self, c: u8) -> Result<Option<usize>, String> {
        match c {
            0xc0 => Ok(None),
            0xa0..=0xbf => Ok(Some(usize::from(c & 0x1f))),
            0xd9 | 0xc4 => Ok(Some(self.uint(1)? as usize)),
            0xda | 0xc5 => Ok(Some(self.uint(2)? as usize)),
            0xdb | 0xc6 => Ok(Some(self.uint(4)? as usize)),
            _ => Err(format!(
                "msgpack: invalid code={c:x} decoding string/bytes length"
            )),
        }
    }

    fn string(&mut self) -> Result<String, String> {
        let c = self.code()?;
        match self.bytes_len(c)? {
            Some(n) if n > 0 => Ok(String::from_utf8_lossy(self.take(n)?).into_owned()),
            _ => Ok(String::new()),
        }
    }

    fn int(&mut self) -> Result<i64, String> {
        let c = self.code()?;
        Ok(match c {
            0xc0 => 0,
            0x00..=0x7f | 0xe0..=0xff => i64::from(c as i8),
            0xcc => self.uint(1)? as i64,
            0xd0 => i64::from(self.uint(1)? as u8 as i8),
            0xcd => self.uint(2)? as i64,
            0xd1 => i64::from(self.uint(2)? as u16 as i16),
            0xce => self.uint(4)? as i64,
            0xd2 => i64::from(self.uint(4)? as u32 as i32),
            0xcf | 0xd3 => self.uint(8)? as i64,
            _ => return Err(format!("msgpack: invalid code={c:x} decoding int64")),
        })
    }

    /// `Decoder.Skip`.
    fn skip(&mut self) -> Result<(), String> {
        let c = self.code()?;
        let n = match c {
            0x00..=0x7f | 0xe0..=0xff | 0xc0 | 0xc2 | 0xc3 => 0,
            0x80..=0x8f | 0xde | 0xdf => {
                let n = self.map_len(c)?.unwrap_or(0);
                for _ in 0..n * 2 {
                    self.skip()?;
                }
                return Ok(());
            }
            0x90..=0x9f | 0xdc | 0xdd => {
                let n = self.array_len(c)?.unwrap_or(0);
                for _ in 0..n {
                    self.skip()?;
                }
                return Ok(());
            }
            0xa0..=0xbf | 0xd9..=0xdb | 0xc4..=0xc6 => self.bytes_len(c)?.unwrap_or(0),
            0xcc | 0xd0 => 1,
            0xcd | 0xd1 => 2,
            0xce | 0xd2 | 0xca => 4,
            0xcf | 0xd3 | 0xcb => 8,
            0xd4 => 2,
            0xd5 => 3,
            0xd6 => 5,
            0xd7 => 9,
            0xd8 => 17,
            0xc7 => self.uint(1)? as usize + 1,
            0xc8 => self.uint(2)? as usize + 1,
            0xc9 => self.uint(4)? as usize + 1,
            _ => return Err(format!("msgpack: unknown code {c:x}")),
        };
        if n > 0 {
            self.take(n)?;
        }
        Ok(())
    }

    /// A struct with `fields` decoders (map form by exact name, or array form of the same arity).
    fn decode_struct(
        &mut self,
        names: &[&str],
        field: &mut dyn FnMut(&mut Self, usize) -> Result<(), String>,
        reset: &mut dyn FnMut(),
    ) -> Result<(), String> {
        let c = self.code()?;
        let map_err = match self.map_len(c) {
            Ok(None) => {
                reset();
                return Ok(());
            }
            Ok(Some(n)) => {
                for _ in 0..n {
                    let name = self.string()?;
                    match names.iter().position(|f| *f == name) {
                        Some(k) => field(self, k)?,
                        None => self.skip()?,
                    }
                }
                return Ok(());
            }
            Err(e) => e,
        };
        let n = match self.array_len(c) {
            Ok(Some(n)) => n,
            Ok(None) => {
                reset();
                return Ok(());
            }
            Err(_) => return Err(map_err),
        };
        if n == 0 {
            reset();
            return Ok(());
        }
        if n != names.len() {
            return Err("msgpack: number of fields in array-encoded struct has changed".into());
        }
        for k in 0..n {
            field(self, k)?;
        }
        Ok(())
    }

    fn user(&mut self, u: &mut UserInfo) -> Result<(), String> {
        let mut cell = std::mem::take(u);
        let mut zero = false;
        let r = self.decode_struct(
            &["id", "uuid", "speed_limit", "device_limit"],
            &mut |d, k| {
                match k {
                    0 => cell.id = d.int()?,
                    1 => cell.uuid = d.string()?,
                    2 => cell.speed_limit = d.int()?,
                    _ => cell.device_limit = d.int()?,
                }
                Ok(())
            },
            &mut || zero = true,
        );
        *u = if zero { UserInfo::default() } else { cell };
        r
    }

    /// `[]UserInfo` (`decodeSliceValue`): elements decode into the ones already there.
    fn users(&mut self, list: &mut Option<Vec<UserInfo>>) -> Result<(), String> {
        let c = self.code()?;
        let Some(n) = self.array_len(c)? else {
            *list = None;
            return Ok(());
        };
        let v = list.get_or_insert_with(Vec::new);
        v.resize(n.max(v.len()), UserInfo::default());
        v.truncate(n);
        for u in v.iter_mut() {
            self.user(u)?;
        }
        Ok(())
    }
}

/// `msgpack.NewDecoder(body).Decode(&UserListBody{})`.
pub fn decode_msgpack(b: &[u8]) -> Result<Option<Vec<UserInfo>>, String> {
    let mut d = Mp { b, i: 0 };
    let mut users: Option<Vec<UserInfo>> = None;
    let mut reset = false;
    d.decode_struct(&["users"], &mut |d, _| d.users(&mut users), &mut || {
        reset = true
    })?;
    if reset {
        users = None;
    }
    Ok(users)
}

// ---------------------------------------------------------------- JSON

/// The modal verb of `json/v2` semantic errors (Go picks `cannot` or `unable to` per process).
const VERB: &str = "cannot";

fn v2_kind(n: &Node) -> &'static str {
    match n.v {
        Raw::Null => "JSON null",
        Raw::Bool(_) => "JSON boolean",
        Raw::Num(_) => "JSON number",
        Raw::Str(_) => "JSON string",
        Raw::Arr(_) => "JSON array",
        Raw::Obj(_) => "JSON object",
    }
}

fn v2_err(what: &str, go: &str, pointer: &str, cause: &str) -> String {
    let mut s = format!("json: {VERB} unmarshal {what} into Go {go}");
    if !pointer.is_empty() {
        let q = crate::gofmt::quote(pointer.as_bytes());
        s.push_str(&format!(" within {}", String::from_utf8_lossy(&q)));
    }
    if !cause.is_empty() {
        s.push_str(": ");
        s.push_str(cause);
    }
    s
}

/// JSON integer grammar, then `strconv.ParseInt` range.
fn v2_int(text: &str) -> Result<i64, &'static str> {
    let digits = text.strip_prefix('-').unwrap_or(text);
    let ok = !digits.is_empty()
        && digits.bytes().all(|c| c.is_ascii_digit())
        && (digits == "0" || !digits.starts_with('0'));
    if !ok {
        return Err("invalid syntax");
    }
    text.parse().map_err(|_| "value out of range")
}

/// An `int` field: `null` leaves it.
fn dec_int(n: &Node, src: &[u8], slot: &mut i64, pointer: &str) -> Result<(), String> {
    match &n.v {
        Raw::Null => Ok(()),
        Raw::Num(lit) => match v2_int(lit) {
            Ok(v) => {
                *slot = v;
                Ok(())
            }
            Err(cause) => {
                let raw = String::from_utf8_lossy(&src[n.start..n.end]);
                Err(v2_err(&format!("JSON number {raw}"), "int", pointer, cause))
            }
        },
        _ => Err(v2_err(v2_kind(n), "int", pointer, "")),
    }
}

/// `json.Unmarshal(val, &UserInfo{})` (v2: exact names).
fn user_v2(n: &Node, src: &[u8]) -> Result<UserInfo, String> {
    let mut u = UserInfo::default();
    let members = match &n.v {
        Raw::Null => return Ok(u),
        Raw::Obj(m) => m,
        _ => return Err(v2_err(v2_kind(n), "panel.UserInfo", "", "")),
    };
    for (k, v) in members {
        let pointer = format!("/{}", k.replace('~', "~0").replace('/', "~1"));
        match k.as_str() {
            "id" => dec_int(v, src, &mut u.id, &pointer)?,
            "speed_limit" => dec_int(v, src, &mut u.speed_limit, &pointer)?,
            "device_limit" => dec_int(v, src, &mut u.device_limit, &pointer)?,
            "uuid" => match &v.v {
                Raw::Null => u.uuid.clear(),
                Raw::Str(s) => s.clone_into(&mut u.uuid),
                _ => return Err(v2_err(v2_kind(v), "string", &pointer, "")),
            },
            _ => {}
        }
    }
    Ok(u)
}

/// The JSON branch of `GetUserList`: scan tokens to the first string `users`, then read the
/// array's elements one by one. Nothing after the array is read.
pub fn decode_json(b: &[u8]) -> Result<Option<Vec<UserInfo>>, String> {
    let wrap = |e: JErr| format!("decode user list error: {e}");
    let mut d = Decoder::new(b);
    loop {
        let t = d.read_token().map_err(wrap)?;
        if t.kind == Kind::Str && t.text == "users" {
            break;
        }
    }
    let t = d.read_token().map_err(wrap)?;
    if t.kind != Kind::ArrStart {
        return Err("decode user list error: expected \"users\" array".into());
    }
    let mut users: Option<Vec<UserInfo>> = None;
    while !d.peek_is_arr_end() {
        let (start, end) = d
            .read_value()
            .map_err(|e| format!("decode user list error: read user object: {e}"))?;
        let val = &b[start..end];
        let tree = gojson::parse(val)
            .map_err(|e| format!("decode user list error: unmarshal user error: {e}"))?;
        let u = user_v2(&tree, val)
            .map_err(|e| format!("decode user list error: unmarshal user error: {e}"))?;
        users.get_or_insert_with(Vec::new).push(u);
    }
    Ok(users)
}

/// `json/v2.Unmarshal(body, &AliveMap{})`: `Ok(None)` is a nil map.
pub fn decode_alive(b: &[u8]) -> Result<Option<Vec<(i64, i64)>>, String> {
    Decoder::check_whole(b).map_err(|e| e.to_string())?;
    let tree = gojson::parse(b).map_err(|e| e.to_string())?;
    let members = match &tree.v {
        Raw::Null => return Ok(None),
        Raw::Obj(m) => m,
        _ => return Err(v2_err(v2_kind(&tree), "panel.AliveMap", "", "")),
    };
    let mut alive: Option<Vec<(i64, i64)>> = None;
    for (k, v) in members {
        if k != "alive" {
            continue;
        }
        match &v.v {
            Raw::Null => alive = None,
            Raw::Obj(entries) => {
                let m = alive.get_or_insert_with(Vec::new);
                for (key, val) in entries {
                    let pointer = format!("/alive/{}", key.replace('~', "~0").replace('/', "~1"));
                    let id = v2_int(key).map_err(|cause| {
                        let raw = String::from_utf8_lossy(&crate::gofmt::quote(key.as_bytes()))
                            .into_owned();
                        v2_err(&format!("JSON string {raw}"), "int", &pointer, cause)
                    })?;
                    let mut n = 0;
                    dec_int(val, b, &mut n, &pointer)?;
                    match m.iter_mut().find(|(k2, _)| *k2 == id) {
                        Some(slot) => slot.1 = n,
                        None => m.push((id, n)),
                    }
                }
            }
            _ => return Err(v2_err(v2_kind(v), "map[int]int", "/alive", "")),
        }
    }
    Ok(alive)
}
