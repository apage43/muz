//! DAWproject CLAP preset envelope observed in Bitwig exports. The CLAP
//! state extension itself receives only the opaque bytes after the ID.

use std::io;

pub const MAGIC: &[u8; 4] = b"clap";

fn valid_id(id: &str) -> bool {
    !id.is_empty() && !id.contains('\0')
}

/// Wrap one raw plugin state stream. The length counts UTF-8 bytes.
pub fn encode(device_id: &str, state: &[u8]) -> io::Result<Vec<u8>> {
    let size = u32::try_from(device_id.len())
        .ok()
        .filter(|_| valid_id(device_id))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid CLAP device ID"))?;
    let mut bytes = Vec::with_capacity(8 + device_id.len() + state.len());
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&size.to_be_bytes());
    bytes.extend_from_slice(device_id.as_bytes());
    bytes.extend_from_slice(state);
    Ok(bytes)
}

/// Read a preset without allocating or interpreting the plugin's bytes.
pub fn decode(bytes: &[u8]) -> Option<(&str, &[u8])> {
    let (size, rest) = bytes.strip_prefix(MAGIC)?.split_first_chunk::<4>()?;
    let (id, state) = rest.split_at_checked(u32::from_be_bytes(*size) as usize)?;
    let id = std::str::from_utf8(id).ok()?;
    valid_id(id).then_some((id, state))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_header_counts_bytes_and_bounds_checks_the_id() {
        let bytes = b"clap\0\0\0\x05a.\xe2\x99\xab\0\xff";
        assert_eq!(encode("a.♫", b"\0\xff").unwrap(), bytes);
        assert_eq!(decode(bytes), Some(("a.♫", &b"\0\xff"[..])));
        for end in 0..13 {
            assert_eq!(decode(&bytes[..end]), None);
        }
        for invalid in [
            &b"clap\xff\xff\xff\xff"[..],
            b"clap\0\0\0\0",
            b"clap\0\0\0\x01\xff",
            b"clap\0\0\0\x01\0",
            b"MZDS\0\0\0\x01a",
        ] {
            assert_eq!(decode(invalid), None);
        }
    }
}
