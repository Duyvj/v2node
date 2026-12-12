//! xray's `geoip.dat` / `geosite.dat` (`common/geodata`): protobuf lists read entry by entry,
//! keeping only the requested codes. Files come from the asset location as xray finds them
//! (`platform.GetAssetLocation`): `$xray.location.asset` / `$XRAY_LOCATION_ASSET`, else the
//! executable's directory, then `/usr/share/xray`, `/usr/local/share/xray`, `/opt/share/xray`.

use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::PathBuf;

use ipnetwork::IpNetwork;

use super::matcher::{DomainKind, DomainPattern};

/// Tests point the asset location at the installed data files.
#[cfg(test)]
pub(super) static TEST_ASSET_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

pub(super) fn asset_path(file: &str) -> PathBuf {
    #[cfg(test)]
    if let Some(dir) = TEST_ASSET_DIR.get() {
        return dir.join(file);
    }
    let base = std::env::var_os("xray.location.asset")
        .or_else(|| std::env::var_os("XRAY_LOCATION_ASSET"))
        .map(PathBuf::from)
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(PathBuf::from))
        })
        .unwrap_or_default();
    let default = base.join(file);
    for candidate in [
        default.clone(),
        PathBuf::from("/usr/share/xray").join(file),
        PathBuf::from("/usr/local/share/xray").join(file),
        PathBuf::from("/opt/share/xray").join(file),
    ] {
        if candidate.exists() {
            return candidate;
        }
    }
    default
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn read_varint<R: Read>(reader: &mut R) -> io::Result<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let mut byte = [0u8];
        reader.read_exact(&mut byte)?;
        if shift == 63 && byte[0] > 1 {
            break;
        }
        value |= u64::from(byte[0] & 0x7f) << shift;
        if byte[0] & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err(invalid("varint overflow"))
}

/// xray `seek` + read: the body of the list entry whose code (field 1) is `code`. Other
/// entries are skipped without being read into memory.
pub(super) fn find_entry(path: &PathBuf, code: &str) -> io::Result<Vec<u8>> {
    let file = File::open(path)?;
    let size = file.metadata()?.len();
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let code = code.as_bytes();
    if code.is_empty() {
        return Err(invalid("empty code"));
    }
    let need = 2 + code.len();
    loop {
        let mut tag = [0u8];
        match reader.read_exact(&mut tag) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                return Err(io::Error::new(io::ErrorKind::NotFound, "code not found"));
            }
            Err(e) => return Err(e),
        }
        let length = read_varint(&mut reader)?;
        if length == 0 || length > size {
            return Err(invalid(format!("invalid body length: {length}")));
        }
        let length = length as usize;
        if tag[0] == 0x0a && length >= need {
            let mut prefix = vec![0u8; need];
            reader.read_exact(&mut prefix)?;
            if prefix[0] == 0x0a && usize::from(prefix[1]) == code.len() && &prefix[2..] == code {
                let mut body = prefix;
                body.resize(length, 0);
                reader.read_exact(&mut body[need..])?;
                return Ok(body);
            }
            reader.seek_relative((length - need) as i64)?;
        } else {
            reader.seek_relative(length as i64)?;
        }
    }
}

/// One protobuf field of a message.
struct Field<'a> {
    number: u64,
    varint: u64,
    bytes: &'a [u8],
}

fn next_field<'a>(data: &mut &'a [u8]) -> io::Result<Field<'a>> {
    let key = read_varint(data)?;
    let number = key >> 3;
    let skip = |data: &mut &'a [u8], n: usize| -> io::Result<()> {
        if data.len() < n {
            return Err(invalid("truncated field"));
        }
        *data = &data[n..];
        Ok(())
    };
    match key & 7 {
        0 => Ok(Field {
            number,
            varint: read_varint(data)?,
            bytes: &[],
        }),
        2 => {
            let length = usize::try_from(read_varint(data)?).unwrap_or(usize::MAX);
            if length > data.len() {
                return Err(invalid("truncated field"));
            }
            let (bytes, rest) = data.split_at(length);
            *data = rest;
            Ok(Field {
                number,
                varint: 0,
                bytes,
            })
        }
        1 => skip(data, 8).map(|()| Field {
            number,
            varint: 0,
            bytes: &[],
        }),
        5 => skip(data, 4).map(|()| Field {
            number,
            varint: 0,
            bytes: &[],
        }),
        wire => Err(invalid(format!("unsupported wire type {wire}"))),
    }
}

fn for_fields<'a>(
    mut data: &'a [u8],
    mut f: impl FnMut(Field<'a>) -> io::Result<()>,
) -> io::Result<()> {
    while !data.is_empty() {
        f(next_field(&mut data)?)?;
    }
    Ok(())
}

fn load_error(file: &str, code: &str, e: io::Error) -> io::Error {
    io::Error::new(
        e.kind(),
        format!("failed to load code {code} from {file}: {e}"),
    )
}

/// The domains of a geosite code that carry every attribute in `attrs` (`@`-separated).
pub(super) fn load_site(file: &str, code: &str, attrs: &str) -> io::Result<Vec<DomainPattern>> {
    let body = find_entry(&asset_path(file), code).map_err(|e| load_error(file, code, e))?;
    let wanted: Vec<&str> = if attrs.is_empty() {
        Vec::new()
    } else {
        attrs.split('@').collect()
    };
    let mut out = Vec::new();
    for_fields(&body, |field| {
        if field.number != 2 {
            return Ok(());
        }
        let mut kind = 0;
        let mut value: &[u8] = &[];
        let mut has = vec![false; wanted.len()];
        for_fields(field.bytes, |inner| {
            match inner.number {
                1 => kind = inner.varint,
                2 => value = inner.bytes,
                3 => for_fields(inner.bytes, |attr| {
                    if attr.number == 1 {
                        for (index, want) in wanted.iter().enumerate() {
                            if attr.bytes == want.as_bytes() {
                                has[index] = true;
                            }
                        }
                    }
                    Ok(())
                })?,
                _ => {}
            }
            Ok(())
        })?;
        if !has.iter().all(|h| *h) {
            return Ok(());
        }
        let kind = match kind {
            0 => DomainKind::Substr,
            1 => DomainKind::Regex,
            2 => DomainKind::Domain,
            3 => DomainKind::Full,
            other => return Err(invalid(format!("unknown domain type: {other}"))),
        };
        let value = std::str::from_utf8(value)
            .map_err(|_| invalid("domain is not UTF-8"))?
            .to_string();
        out.push(DomainPattern { kind, value });
        Ok(())
    })?;
    Ok(out)
}

/// The CIDRs of a geoip code.
pub(super) fn load_ip(file: &str, code: &str) -> io::Result<Vec<IpNetwork>> {
    let body = find_entry(&asset_path(file), code).map_err(|e| load_error(file, code, e))?;
    let mut out = Vec::new();
    for_fields(&body, |field| {
        if field.number != 2 {
            return Ok(());
        }
        let mut ip: &[u8] = &[];
        let mut prefix = 0u64;
        for_fields(field.bytes, |inner| {
            match inner.number {
                1 => ip = inner.bytes,
                2 => prefix = inner.varint,
                _ => {}
            }
            Ok(())
        })?;
        let network = match ip.len() {
            4 => {
                let addr = std::net::Ipv4Addr::new(ip[0], ip[1], ip[2], ip[3]);
                IpNetwork::new(addr.into(), prefix.min(32) as u8)
            }
            16 => {
                let mut octets = [0u8; 16];
                octets.copy_from_slice(ip);
                IpNetwork::new(
                    std::net::Ipv6Addr::from(octets).into(),
                    prefix.min(128) as u8,
                )
            }
            _ => return Err(invalid("invalid IP length")),
        };
        out.push(network.map_err(|e| invalid(e.to_string()))?);
        Ok(())
    })?;
    Ok(out)
}
