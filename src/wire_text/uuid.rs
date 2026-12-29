use std::fmt;

use super::Hex;

/// A 16-byte id in its HTTP text form: a canonical UUID string.
///
/// Entity, statement, relation, space and generation ids are rendered as
/// hyphenated lowercase UUIDs. A caller may send one hyphenated or not, in
/// either case; the 32 hex digits are what identify it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UuidText([u8; 16]);

impl UuidText {
    /// Parse a caller's UUID: 32 hex digits, hyphens anywhere ignored,
    /// surrounding whitespace ignored.
    ///
    /// # Errors
    /// Anything other than exactly 32 hex digits once hyphens are removed.
    pub fn parse(text: &str) -> Result<Self, UuidTextError> {
        let invalid = || UuidTextError {
            input: text.to_owned(),
        };
        let digits: String = text.trim().chars().filter(|c| *c != '-').collect();
        if digits.len() != 32 {
            return Err(invalid());
        }
        let bytes = Hex::decode(&digits).map_err(|_| invalid())?;
        <[u8; 16]>::try_from(bytes.as_slice())
            .map(Self)
            .map_err(|_| invalid())
    }

    /// The id from its 16 wire bytes.
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// The canonical UUID text of 16 wire bytes.
    pub fn render(bytes: &[u8; 16]) -> String {
        Self::from_bytes(*bytes).to_string()
    }

    /// The id's 16 wire bytes.
    pub const fn bytes(self) -> [u8; 16] {
        self.0
    }
}

impl fmt::Display for UuidText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, byte) in self.0.iter().enumerate() {
            if matches!(index, 4 | 6 | 8 | 10) {
                f.write_str("-")?;
            }
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

/// Text that does not name a UUID; carries the text as the caller sent it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UuidTextError {
    input: String,
}

impl fmt::Display for UuidTextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "`{}` is not a valid UUID", self.input)
    }
}

impl std::error::Error for UuidTextError {}

impl From<UuidTextError> for String {
    fn from(error: UuidTextError) -> Self {
        error.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> [u8; 16] {
        let mut bytes = [0u8; 16];
        bytes[0] = 0x11;
        bytes[15] = 0x2a;
        bytes
    }

    #[test]
    fn a_uuid_renders_hyphenated_lowercase() {
        assert_eq!(
            UuidText::render(&sample()),
            "11000000-0000-0000-0000-00000000002a"
        );
        assert_eq!(
            UuidText::render(&[0xab; 16]),
            "abababab-abab-abab-abab-abababababab"
        );
    }

    #[test]
    fn a_uuid_round_trips_through_its_text() {
        let text = UuidText::render(&sample());
        assert_eq!(UuidText::parse(&text).unwrap().bytes(), sample());
    }

    #[test]
    fn hyphen_free_uppercase_and_padded_forms_name_the_same_id() {
        for text in [
            "1100000000000000000000000000002a",
            "11000000-0000-0000-0000-00000000002A",
            "  11000000-0000-0000-0000-00000000002a\n",
        ] {
            assert_eq!(UuidText::parse(text).unwrap().bytes(), sample(), "{text:?}");
        }
    }

    #[test]
    fn exactly_32_digits_are_required() {
        // 31 and 33 digits.
        assert!(UuidText::parse("11000000-0000-0000-0000-00000000002").is_err());
        assert!(UuidText::parse("11000000-0000-0000-0000-00000000002a0").is_err());
        assert!(UuidText::parse("").is_err());
    }

    #[test]
    fn a_malformed_uuid_is_refused_naming_the_text_as_sent() {
        let err = UuidText::parse("zz000000-0000-0000-0000-00000000002a").expect_err("non-hex");
        assert_eq!(
            err.to_string(),
            "`zz000000-0000-0000-0000-00000000002a` is not a valid UUID"
        );
        assert_eq!(
            String::from(UuidText::parse("not-a-uuid").expect_err("short")),
            "`not-a-uuid` is not a valid UUID"
        );
    }

    #[test]
    fn a_multibyte_character_is_refused_not_split() {
        // 32 bytes long, but `é` is two of them.
        let text = format!("{}\u{e9}", "0".repeat(30));
        assert_eq!(text.len(), 32);
        assert!(UuidText::parse(&text).is_err());
    }
}
