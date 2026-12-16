use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum WolError {
    #[error("invalid MAC address `{0}`: expected 6 hex octets separated by `:` or `-`")]
    InvalidMac(String),
}

/// Parses a MAC address like `AA:BB:CC:DD:EE:FF` or `AA-BB-CC-DD-EE-FF`.
pub fn parse_mac(mac: &str) -> Result<[u8; 6], WolError> {
    let parts: Vec<&str> = mac.trim().split([':', '-']).collect();
    if parts.len() != 6 {
        return Err(WolError::InvalidMac(mac.to_string()));
    }
    let mut bytes = [0u8; 6];
    for (idx, part) in parts.iter().enumerate() {
        if part.len() != 2 {
            return Err(WolError::InvalidMac(mac.to_string()));
        }
        bytes[idx] =
            u8::from_str_radix(part, 16).map_err(|_| WolError::InvalidMac(mac.to_string()))?;
    }
    Ok(bytes)
}

/// Builds a standard 102-byte Wake-on-LAN magic packet (6x 0xFF + 16x MAC).
pub fn build_magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut packet = [0u8; 102];
    packet[..6].fill(0xFF);
    for i in 0..16 {
        let start = 6 + i * 6;
        packet[start..start + 6].copy_from_slice(&mac);
    }
    packet
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_valid_102_byte_magic_packet() {
        let mac = parse_mac("AA:BB:CC:DD:EE:FF").unwrap();
        assert_eq!(mac, [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);

        let dash_mac = parse_mac("00-11-22-33-44-55").unwrap();
        assert_eq!(dash_mac, [0x00, 0x11, 0x22, 0x33, 0x44, 0x55]);

        let packet = build_magic_packet(mac);
        assert_eq!(&packet[..6], &[0xFF; 6]);
        for i in 0..16 {
            let start = 6 + i * 6;
            assert_eq!(&packet[start..start + 6], &mac);
        }
    }

    #[test]
    fn rejects_malformed_mac() {
        assert!(parse_mac("AA:BB:CC").is_err());
        assert!(parse_mac("ZZ:BB:CC:DD:EE:FF").is_err());
        assert!(parse_mac("A:BB:CC:DD:EE:FF").is_err());
    }
}
