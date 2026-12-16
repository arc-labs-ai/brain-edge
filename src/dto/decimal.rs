use std::{fmt, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

const EXPECTED: &str = "a canonical unsigned 64-bit decimal string";

/// An unsigned 64-bit identifier or LSN encoded as a decimal string.
///
/// Accepts ASCII digits in the `u64` range, with no leading zero except `"0"`.
/// Refuses JSON numbers, signs, whitespace, and fractional forms.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DecimalU64(u64);

impl DecimalU64 {
    /// Returns the numeric identifier or LSN.
    pub fn get(self) -> u64 {
        self.0
    }
}

impl From<u64> for DecimalU64 {
    fn from(value: u64) -> Self {
        Self(value)
    }
}

/// A string outside the canonical unsigned 64-bit decimal form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidDecimalU64;

impl fmt::Display for InvalidDecimalU64 {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "expected {EXPECTED}")
    }
}

impl std::error::Error for InvalidDecimalU64 {}

impl FromStr for DecimalU64 {
    type Err = InvalidDecimalU64;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.is_empty()
            || (value.len() > 1 && value.starts_with('0'))
            || !value.bytes().all(|byte| byte.is_ascii_digit())
        {
            return Err(InvalidDecimalU64);
        }
        value.parse().map(Self).map_err(|_| InvalidDecimalU64)
    }
}

impl<'de> Deserialize<'de> for DecimalU64 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DecimalVisitor;

        impl de::Visitor<'_> for DecimalVisitor {
            type Value = DecimalU64;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(EXPECTED)
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                value.parse().map_err(E::custom)
            }
        }

        deserializer.deserialize_str(DecimalVisitor)
    }
}

impl Serialize for DecimalU64 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.0)
    }
}

#[cfg(test)]
mod decimal_tests {
    use super::*;

    #[test]
    fn parses_only_canonical_decimal_strings() {
        for (raw, expected) in [("0", 0), ("8", 8), ("18446744073709551615", u64::MAX)] {
            assert_eq!(raw.parse::<DecimalU64>().unwrap().get(), expected);
            let json = format!(r#""{raw}""#);
            assert_eq!(
                serde_json::from_str::<DecimalU64>(&json).unwrap().get(),
                expected
            );
        }
        assert_eq!(DecimalU64::default().get(), 0);

        for raw in [
            "",
            "08",
            "+1",
            "-1",
            " 1",
            "1 ",
            "1.0",
            "18446744073709551616",
        ] {
            assert_eq!(raw.parse::<DecimalU64>(), Err(InvalidDecimalU64), "{raw:?}");
            let json = format!(r#""{raw}""#);
            let error = serde_json::from_str::<DecimalU64>(&json).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("expected a canonical unsigned 64-bit decimal string")
            );
        }

        let error = serde_json::from_str::<DecimalU64>("8").unwrap_err();
        assert!(error.to_string().contains("invalid type"));
        assert!(
            error
                .to_string()
                .contains("expected a canonical unsigned 64-bit decimal string")
        );
    }

    #[test]
    fn round_trips_max_as_a_string() {
        let value = DecimalU64::from(u64::MAX);
        let json = serde_json::to_string(&value).unwrap();
        assert_eq!(json, r#""18446744073709551615""#);
        assert_eq!(serde_json::from_str::<DecimalU64>(&json).unwrap(), value);
    }
}
