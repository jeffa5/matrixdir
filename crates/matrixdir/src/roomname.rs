/// Encode a Matrix room name for use as a filesystem directory name.
///
/// Characters not in `[a-zA-Z0-9!._-]` are percent-encoded. `%` itself is
/// always encoded to make the encoding reversible.
pub fn encode(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'!' | b'.' | b'_' | b'-') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(char::from_digit((b >> 4) as u32, 16).unwrap().to_ascii_uppercase());
            out.push(char::from_digit((b & 0xf) as u32, 16).unwrap().to_ascii_uppercase());
        }
    }
    out
}

/// Decode a percent-encoded room directory name back to the original room name.
pub fn decode(encoded: &str) -> String {
    let bytes = encoded.as_bytes();
    let mut out = Vec::with_capacity(encoded.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push(((hi << 4) | lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_matrix_room_id() {
        let id = "!abc123:matrix.org";
        assert_eq!(decode(&encode(id)), id);
    }

    #[test]
    fn encodes_colon_and_slash() {
        assert_eq!(encode("!abc:server.com"), "!abc%3Aserver.com");
        assert_eq!(encode("has/slash"), "has%2Fslash");
    }

    #[test]
    fn plain_names_unchanged() {
        assert_eq!(encode("general"), "general");
        assert_eq!(decode("general"), "general");
    }
}
