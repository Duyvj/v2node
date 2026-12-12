use std::fmt::Write;

use aws_lc_rs::rand::{SecureRandom, SystemRandom};

/// Parse a UUID v4 string (with or without dashes) into 16 bytes.
/// Validates that the UUID has version 4 and RFC 4122 variant.
#[inline]
pub fn parse_uuid(uuid_str: &str) -> std::io::Result<Vec<u8>> {
    let bytes = parse_uuid_any(uuid_str)?;

    // Validate version 4: upper nibble of byte 6 must be 4
    if (bytes[6] >> 4) != 4 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("UUID is not version 4: {uuid_str}"),
        ));
    }

    // Validate variant (RFC 4122): upper 2 bits of byte 8 must be 10
    if (bytes[8] >> 6) != 2 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("UUID does not have RFC 4122 variant: {uuid_str}"),
        ));
    }

    Ok(bytes)
}

/// Parse a UUID of any version/variant (with or without dashes) into 16 bytes, as xray does
/// for client (outbound) ids: its ids derived from text are version 5.
#[inline]
pub fn parse_uuid_any(uuid_str: &str) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(16);
    let mut first_nibble: Option<u8> = None;
    for &c in uuid_str.as_bytes() {
        let hex = match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'f' => c - b'a' + 10,
            b'A'..=b'F' => c - b'A' + 10,
            b'-' => continue,
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("Invalid uuid: {uuid_str}"),
                ));
            }
        };
        if let Some(first) = first_nibble.take() {
            bytes.push((first << 4) | hex);
        } else {
            first_nibble = Some(hex);
        }
    }
    if first_nibble.is_some() || bytes.len() != 16 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Invalid uuid: {uuid_str}"),
        ));
    }
    Ok(bytes)
}

/// xray's `uuid.ParseString`, used for every user id of its inbounds (VLESS, VMess, TUIC): a
/// UUID of any version and variant (32 to 36 characters, hex groups with optional dashes), or
/// a text of 1 to 30 bytes mapped to a version 5 UUID (SHA-1 of 16 zero bytes and the text).
pub fn parse_uuid_xray(text: &str) -> std::io::Result<[u8; 16]> {
    let len = text.len();
    if !(32..=36).contains(&len) {
        if len == 0 || len > 30 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid UUID: {text}"),
            ));
        }
        let mut input = vec![0u8; 16];
        input.extend_from_slice(text.as_bytes());
        let digest =
            aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA1_FOR_LEGACY_USE_ONLY, &input);
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(&digest.as_ref()[..16]);
        uuid[6] = (uuid[6] & 0x0f) | (5 << 4);
        uuid[8] = (uuid[8] & 0x3f) | 0x80;
        return Ok(uuid);
    }
    let bytes = parse_uuid_any(text)?;
    let mut uuid = [0u8; 16];
    uuid.copy_from_slice(&bytes);
    Ok(uuid)
}

/// Generate a random UUID v4 and return it as a formatted string.
#[inline]
pub fn generate_uuid() -> String {
    let rng = SystemRandom::new();
    let mut bytes = [0u8; 16];
    rng.fill(&mut bytes).expect("RNG failed");

    // Set version (4) in bits 12-15 of byte 6
    bytes[6] = (bytes[6] & 0x0f) | 0x40;

    // Set variant (RFC 4122) in bits 6-7 of byte 8
    bytes[8] = (bytes[8] & 0x3f) | 0x80;

    let mut s = String::with_capacity(36);
    for (i, &b) in bytes.iter().enumerate() {
        if i == 4 || i == 6 || i == 8 || i == 10 {
            s.push('-');
        }
        write!(s, "{:02x}", b).unwrap();
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_uuid_format() {
        let uuid = generate_uuid();
        // Check format: 8-4-4-4-12
        assert_eq!(uuid.len(), 36);
        assert_eq!(uuid.chars().nth(8), Some('-'));
        assert_eq!(uuid.chars().nth(13), Some('-'));
        assert_eq!(uuid.chars().nth(18), Some('-'));
        assert_eq!(uuid.chars().nth(23), Some('-'));

        // Check version (4) at position 14
        assert_eq!(uuid.chars().nth(14), Some('4'));

        // Check variant at position 19 (must be 8, 9, a, or b)
        let variant_char = uuid.chars().nth(19).unwrap();
        assert!(
            variant_char == '8'
                || variant_char == '9'
                || variant_char == 'a'
                || variant_char == 'b'
        );
    }

    #[test]
    fn test_generate_uuid_roundtrip() {
        let uuid = generate_uuid();
        let bytes = parse_uuid(&uuid).unwrap();
        assert_eq!(bytes.len(), 16);

        // Verify version nibble
        assert_eq!(bytes[6] >> 4, 4);

        // Verify variant bits
        assert_eq!(bytes[8] >> 6, 2);
    }

    #[test]
    fn test_parse_uuid_with_dashes() {
        // Valid v4 UUID (version=4, variant=10xx)
        let uuid = "550e8400-e29b-41d4-a716-446655440000";
        let bytes = parse_uuid(uuid).unwrap();
        assert_eq!(bytes.len(), 16);
        assert_eq!(bytes[0], 0x55);
        assert_eq!(bytes[1], 0x0e);
    }

    #[test]
    fn test_parse_uuid_without_dashes() {
        // Valid v4 UUID (version=4, variant=10xx)
        let uuid = "550e8400e29b41d4a716446655440000";
        let bytes = parse_uuid(uuid).unwrap();
        assert_eq!(bytes.len(), 16);
        assert_eq!(bytes[0], 0x55);
        assert_eq!(bytes[1], 0x0e);
    }

    #[test]
    fn test_parse_uuid_rejects_non_v4() {
        // Version 1 UUID (version nibble = 1)
        let uuid = "550e8400-e29b-11d4-a716-446655440000";
        assert!(parse_uuid(uuid).is_err());
    }

    #[test]
    fn test_parse_uuid_any_accepts_other_versions() {
        let bytes = parse_uuid_any("feb54431-301b-52bb-a6dd-e1e93e81bb9e").unwrap();
        assert_eq!(bytes[6] >> 4, 5);
        assert!(parse_uuid_any("feb54431-301b").is_err());
    }

    #[test]
    fn test_parse_uuid_rejects_wrong_variant() {
        // Wrong variant (upper 2 bits of byte 8 = 11 instead of 10)
        let uuid = "550e8400-e29b-41d4-c716-446655440000";
        assert!(parse_uuid(uuid).is_err());
    }
}

#[cfg(test)]
mod xray_tests {
    use super::parse_uuid_xray;

    #[test]
    fn xray_parse_string_rules() {
        // Any version and variant.
        assert_eq!(
            parse_uuid_xray("6ba7b810-9dad-11d1-80b4-00c04fd430c8").unwrap()[6] >> 4,
            1
        );
        assert_eq!(
            parse_uuid_xray("01890a5dac967b4c8ab24f6f2e1d3c4b").unwrap()[6] >> 4,
            7
        );
        // xray-core common/uuid TestParseString: "example" is feb54431-301b-52bb-a6dd-e1e93e81bb9e.
        let derived = parse_uuid_xray("example").unwrap();
        assert_eq!(
            derived,
            [
                0xfe, 0xb5, 0x44, 0x31, 0x30, 0x1b, 0x52, 0xbb, 0xa6, 0xdd, 0xe1, 0xe9, 0x3e, 0x81,
                0xbb, 0x9e
            ]
        );
        assert!(parse_uuid_xray("").is_err());
        assert!(parse_uuid_xray(&"a".repeat(31)).is_err());
        assert!(parse_uuid_xray(&"a".repeat(37)).is_err());
    }
}
