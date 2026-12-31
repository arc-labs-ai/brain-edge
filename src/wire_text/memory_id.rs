use std::fmt;

use brain_db_sdk::wire::types::WireMemoryId;

/// A 128-bit memory id in its HTTP text form: an unsigned decimal string.
///
/// The decimal form is used because a memory id exceeds the JavaScript
/// safe-integer range. A memory row, a graph memory node and a statement's
/// memory reference all render the same id the same way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryIdText(WireMemoryId);

impl MemoryIdText {
    /// Parse a caller's decimal memory id. Surrounding whitespace is ignored.
    ///
    /// # Errors
    /// Text that is not an unsigned 128-bit decimal integer.
    pub fn parse(text: &str) -> Result<Self, MemoryIdTextError> {
        text.trim()
            .parse::<WireMemoryId>()
            .map(Self)
            .map_err(|_| MemoryIdTextError {
                input: text.to_owned(),
            })
    }

    /// The id from its 16-byte big-endian wire form.
    pub const fn from_be_bytes(bytes: [u8; 16]) -> Self {
        Self(WireMemoryId::from_be_bytes(bytes))
    }

    /// The decimal text of a 16-byte big-endian wire id.
    pub fn render(bytes: &[u8; 16]) -> String {
        Self::from_be_bytes(*bytes).to_string()
    }

    /// The id as the wire's 128-bit integer.
    pub const fn wire(self) -> WireMemoryId {
        self.0
    }

    /// The id as the wire's 16-byte big-endian form.
    pub const fn be_bytes(self) -> [u8; 16] {
        self.0.to_be_bytes()
    }
}

impl fmt::Display for MemoryIdText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

/// Text that does not name a memory id; carries the text as the caller sent it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryIdTextError {
    input: String,
}

impl fmt::Display for MemoryIdTextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "`{}` is not a valid memory id", self.input)
    }
}

impl std::error::Error for MemoryIdTextError {}

impl From<MemoryIdTextError> for String {
    fn from(error: MemoryIdTextError) -> Self {
        error.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_decimal_memory_id_parses_to_the_wire_integer() {
        assert_eq!(MemoryIdText::parse("42").unwrap().wire(), 42);
        assert_eq!(MemoryIdText::parse(" 42 ").unwrap().wire(), 42);
        assert_eq!(MemoryIdText::parse("0").unwrap().wire(), 0);
    }

    #[test]
    fn the_largest_128_bit_id_parses_and_one_past_it_is_refused() {
        let max = u128::MAX.to_string();
        assert_eq!(MemoryIdText::parse(&max).unwrap().wire(), u128::MAX);
        let past = "340282366920938463463374607431768211456";
        assert!(MemoryIdText::parse(past).is_err());
    }

    #[test]
    fn a_malformed_memory_id_is_refused_naming_the_text_as_sent() {
        let err = MemoryIdText::parse(" abc ").expect_err("not decimal");
        assert_eq!(err.to_string(), "` abc ` is not a valid memory id");
        assert!(MemoryIdText::parse("").is_err());
        assert!(MemoryIdText::parse("-1").is_err());
        assert!(MemoryIdText::parse("1.5").is_err());
        assert_eq!(String::from(err), "` abc ` is not a valid memory id");
    }

    #[test]
    fn a_memory_id_renders_its_big_endian_bytes_as_decimal() {
        let mut bytes = [0u8; 16];
        bytes[15] = 1;
        assert_eq!(MemoryIdText::render(&bytes), "1");
        assert_eq!(MemoryIdText::render(&[0xff; 16]), u128::MAX.to_string());
    }

    #[test]
    fn a_memory_id_round_trips_through_text_and_bytes() {
        let id = MemoryIdText::parse("123456789012345678901234567890").unwrap();
        assert_eq!(MemoryIdText::from_be_bytes(id.be_bytes()), id);
        assert_eq!(MemoryIdText::parse(&id.to_string()).unwrap(), id);
    }
}
