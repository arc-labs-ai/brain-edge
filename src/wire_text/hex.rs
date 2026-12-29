use std::fmt::{self, Write as _};

/// The lowercase-hex text form of opaque bytes: keyset cursors, fingerprints,
/// blobs and trace ids.
///
/// Encoding always yields lowercase. Decoding accepts either case and ignores
/// surrounding whitespace; every other character must be a hex digit.
#[derive(Clone, Copy, Debug)]
pub struct Hex;

impl Hex {
    /// The lowercase hex text of `bytes`, two digits per byte.
    pub fn encode(bytes: &[u8]) -> String {
        bytes
            .iter()
            .fold(String::with_capacity(bytes.len() * 2), |mut text, byte| {
                let _ = write!(text, "{byte:02x}");
                text
            })
    }

    /// The bytes a hex text names.
    ///
    /// # Errors
    /// An odd number of digits, or a character that is not a hex digit.
    pub fn decode(text: &str) -> Result<Vec<u8>, HexError> {
        let digits = text.trim().as_bytes();
        if !digits.len().is_multiple_of(2) {
            return Err(HexError::OddLength);
        }
        let (pairs, _) = digits.as_chunks::<2>();
        pairs
            .iter()
            .map(|&[high, low]| match (nibble(high), nibble(low)) {
                (Some(high), Some(low)) => Ok((high << 4) | low),
                _ => Err(HexError::InvalidDigit),
            })
            .collect()
    }
}

/// The value of one hex digit, either case.
const fn nibble(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        b'A'..=b'F' => Some(digit - b'A' + 10),
        _ => None,
    }
}

/// Why a hex text names no bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HexError {
    /// The text has an odd number of characters, so its last byte is partial.
    OddLength,
    /// A character is not a hex digit.
    InvalidDigit,
}

impl fmt::Display for HexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::OddLength => "cursor: odd-length hex",
            Self::InvalidDigit => "cursor: invalid hex",
        })
    }
}

impl std::error::Error for HexError {}

impl From<HexError> for String {
    fn from(error: HexError) -> Self {
        error.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_round_trip_through_lowercase_hex() {
        let bytes = vec![0x2a, 0x00, 0xff, 0x18, 0x7b];
        let text = Hex::encode(&bytes);
        assert_eq!(text, "2a00ff187b");
        assert_eq!(Hex::decode(&text).unwrap(), bytes);
    }

    #[test]
    fn empty_bytes_are_empty_text_and_back() {
        assert_eq!(Hex::encode(&[]), "");
        assert_eq!(Hex::decode("").unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn decoding_accepts_uppercase_and_surrounding_whitespace() {
        assert_eq!(Hex::decode(" 2A0F ").unwrap(), vec![0x2a, 0x0f]);
    }

    #[test]
    fn an_odd_number_of_digits_is_refused() {
        assert_eq!(Hex::decode("abc"), Err(HexError::OddLength));
        assert_eq!(HexError::OddLength.to_string(), "cursor: odd-length hex");
    }

    #[test]
    fn a_character_that_is_not_a_hex_digit_is_refused() {
        assert_eq!(Hex::decode("zz"), Err(HexError::InvalidDigit));
        assert_eq!(Hex::decode("+f"), Err(HexError::InvalidDigit));
        assert_eq!(Hex::decode("a b0"), Err(HexError::InvalidDigit));
        assert_eq!(String::from(HexError::InvalidDigit), "cursor: invalid hex");
    }

    #[test]
    fn a_multibyte_character_is_refused_not_split() {
        // Four bytes, so the length check passes and the pairs straddle `é`.
        assert_eq!(Hex::decode("a\u{e9}b"), Err(HexError::InvalidDigit));
    }
}
