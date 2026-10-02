//! Human-friendly byte size values.
//!
//! Byte sizes can be written in configuration files either as plain integers
//! (or hexadecimal integers) or as strings with a unit suffix, for example
//! `"64MiB"`, `"1GiB"` or `"512kb"`. Binary units (`KiB`, `MiB`, ...) and
//! decimal units (`kB`, `MB`, ...) are both supported.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A byte size parsed from a configuration value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ByteSize(pub u64);

impl ByteSize {
    pub const fn bytes(self) -> u64 {
        self.0
    }
}

impl From<u64> for ByteSize {
    fn from(value: u64) -> Self {
        ByteSize(value)
    }
}

impl From<ByteSize> for u64 {
    fn from(value: ByteSize) -> Self {
        value.0
    }
}

impl fmt::Display for ByteSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const KIB: u64 = 1024;
        const MIB: u64 = 1024 * KIB;
        const GIB: u64 = 1024 * MIB;
        const TIB: u64 = 1024 * GIB;
        let value = self.0;
        if value == 0 {
            write!(f, "0B")
        } else if value % TIB == 0 {
            write!(f, "{}TiB", value / TIB)
        } else if value % GIB == 0 {
            write!(f, "{}GiB", value / GIB)
        } else if value % MIB == 0 {
            write!(f, "{}MiB", value / MIB)
        } else if value % KIB == 0 {
            write!(f, "{}KiB", value / KIB)
        } else {
            write!(f, "{value}B")
        }
    }
}

impl std::str::FromStr for ByteSize {
    type Err = String;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let input = input.trim();
        if input.is_empty() {
            return Err("empty byte size value".to_string());
        }
        if let Some(hex) = input
            .strip_prefix("0x")
            .or_else(|| input.strip_prefix("0X"))
        {
            return u64::from_str_radix(hex, 16)
                .map(ByteSize)
                .map_err(|e| format!("invalid hexadecimal byte size '{input}': {e}"));
        }
        let split = input
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(input.len());
        let (number, unit) = input.split_at(split);
        let number: f64 = number
            .parse()
            .map_err(|_| format!("invalid byte size '{input}'"))?;
        let multiplier: u64 = match unit.trim().to_ascii_lowercase().as_str() {
            "" | "b" => 1,
            "k" | "kb" => 1_000,
            "m" | "mb" => 1_000_000,
            "g" | "gb" => 1_000_000_000,
            "t" | "tb" => 1_000_000_000_000,
            "ki" | "kib" => 1024,
            "mi" | "mib" => 1024 * 1024,
            "gi" | "gib" => 1024 * 1024 * 1024,
            "ti" | "tib" => 1024_u64.pow(4),
            other => return Err(format!("unknown byte size unit '{other}' in '{input}'")),
        };
        let value = number * multiplier as f64;
        if value < 0.0 || value > u64::MAX as f64 {
            return Err(format!("byte size '{input}' is out of range"));
        }
        Ok(ByteSize(value.round() as u64))
    }
}

impl Serialize for ByteSize {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for ByteSize {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl serde::de::Visitor<'_> for Visitor {
            type Value = ByteSize;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a byte size as an integer or a string such as \"64MiB\"")
            }

            fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Self::Value, E> {
                Ok(ByteSize(value))
            }

            fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Self::Value, E> {
                u64::try_from(value)
                    .map(ByteSize)
                    .map_err(|_| E::custom("byte size cannot be negative"))
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                value.parse().map_err(E::custom)
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_units() {
        assert_eq!("1024".parse::<ByteSize>().unwrap(), ByteSize(1024));
        assert_eq!(
            "0x4000000".parse::<ByteSize>().unwrap(),
            ByteSize(0x4000000)
        );
        assert_eq!("64MiB".parse::<ByteSize>().unwrap(), ByteSize(64 << 20));
        assert_eq!("1GiB".parse::<ByteSize>().unwrap(), ByteSize(1 << 30));
        assert_eq!("512kb".parse::<ByteSize>().unwrap(), ByteSize(512_000));
        assert_eq!("1.5MiB".parse::<ByteSize>().unwrap(), ByteSize(1_572_864));
    }

    #[test]
    fn rejects_garbage() {
        assert!("".parse::<ByteSize>().is_err());
        assert!("12XiB".parse::<ByteSize>().is_err());
        assert!("abc".parse::<ByteSize>().is_err());
    }

    #[test]
    fn round_trips_through_string() {
        for value in [0u64, 1, 1024, 1024 * 1024, 3 * 1024 * 1024 + 5] {
            let size = ByteSize(value);
            assert_eq!(size.to_string().parse::<ByteSize>().unwrap(), size);
        }
    }
}
