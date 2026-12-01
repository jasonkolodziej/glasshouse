//! A YAML document as a tree of values, for the hand-written decoders in [`crate::yaml`]: they
//! read keys one at a time, in Swift's order, to report the first missing key by its path.
//!
//! serde-saphyr (safe Rust) parses into any `Deserialize` type and has no value tree of its own,
//! so this is one: what `serde_yaml_ng::Value` gave before, minus tags.

use std::fmt;

use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};

/// A YAML node.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Value {
    Null,
    Bool(bool),
    Number(Number),
    String(String),
    Sequence(Vec<Value>),
    Mapping(Mapping),
}

/// A YAML number, integer or float.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Number {
    Int(i64),
    UInt(u64),
    Float(f64),
}

impl Number {
    pub(crate) fn as_f64(self) -> Option<f64> {
        Some(match self {
            Number::Int(n) => n as f64,
            Number::UInt(n) => n as f64,
            Number::Float(n) => n,
        })
    }

    pub(crate) fn as_i64(self) -> Option<i64> {
        match self {
            Number::Int(n) => Some(n),
            Number::UInt(n) => i64::try_from(n).ok(),
            Number::Float(_) => None,
        }
    }
}

/// As `serde_yaml` wrote numbers: floats in their shortest form that keeps a fractional part or
/// an exponent (`14.0`, `0.25`, `1e-100`), and the specials as `.inf`, `-.inf` and `.nan`.
impl fmt::Display for Number {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Number::Int(n) => write!(f, "{n}"),
            Number::UInt(n) => write!(f, "{n}"),
            Number::Float(n) if n.is_nan() => f.write_str(".nan"),
            Number::Float(n) if n.is_infinite() => {
                f.write_str(if n > 0.0 { ".inf" } else { "-.inf" })
            }
            // Debug is Rust's shortest round-trip form, which never drops to fixed-point
            // expansions like Display does (`1e-100`, not a hundred zeros).
            Number::Float(n) => write!(f, "{n:?}"),
        }
    }
}

/// A YAML mapping in document order.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Mapping(Vec<(Value, Value)>);

impl Mapping {
    /// The value of string key `key`, the last one if it repeats.
    pub(crate) fn get(&self, key: &str) -> Option<&Value> {
        self.0
            .iter()
            .rev()
            .find(|(k, _)| matches!(k, Value::String(s) if s == key))
            .map(|(_, v)| v)
    }
}

impl<'de> Deserialize<'de> for Value {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(ValueVisitor)
    }
}

struct ValueVisitor;

impl<'de> Visitor<'de> for ValueVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any YAML value")
    }

    fn visit_bool<E: de::Error>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Value, E> {
        Ok(Value::Number(Number::Int(v)))
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Value, E> {
        Ok(Value::Number(match i64::try_from(v) {
            Ok(n) => Number::Int(n),
            Err(_) => Number::UInt(v),
        }))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Value, E> {
        Ok(Value::Number(Number::Float(v)))
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Value, E> {
        Ok(Value::String(v.to_owned()))
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<Value, E> {
        Ok(Value::String(v))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_none<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        Value::deserialize(deserializer)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element()? {
            items.push(item);
        }
        Ok(Value::Sequence(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut entries = Vec::new();
        while let Some(entry) = map.next_entry()? {
            entries.push(entry);
        }
        Ok(Value::Mapping(Mapping(entries)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Value {
        serde_saphyr::from_str(text).expect("YAML")
    }

    #[test]
    fn scalars_should_keep_their_yaml_types() {
        let Value::Mapping(map) = parse("a: 1\nb: 1.5\nc: true\nd: text\ne: \"#ff0000\"\nf: ~\n")
        else {
            panic!("a mapping");
        };
        assert_eq!(map.get("a"), Some(&Value::Number(Number::Int(1))));
        assert_eq!(map.get("b"), Some(&Value::Number(Number::Float(1.5))));
        assert_eq!(map.get("c"), Some(&Value::Bool(true)));
        assert_eq!(map.get("d"), Some(&Value::String("text".into())));
        assert_eq!(map.get("e"), Some(&Value::String("#ff0000".into())));
        assert_eq!(map.get("f"), Some(&Value::Null));
        assert_eq!(map.get("missing"), None);
    }

    #[test]
    fn nested_mappings_and_sequences_should_parse() {
        let Value::Mapping(map) = parse("outer:\n  inner: [1, 2]\n") else {
            panic!("a mapping");
        };
        let Some(Value::Mapping(outer)) = map.get("outer") else {
            panic!("a nested mapping");
        };
        assert_eq!(
            outer.get("inner"),
            Some(&Value::Sequence(vec![
                Value::Number(Number::Int(1)),
                Value::Number(Number::Int(2)),
            ]))
        );
    }

    #[test]
    fn numbers_should_print_as_yaml_writes_them() {
        assert_eq!(Number::Int(14).to_string(), "14");
        assert_eq!(Number::Float(14.0).to_string(), "14.0");
        assert_eq!(Number::Float(0.25).to_string(), "0.25");
        assert_eq!(Number::Float(1e-100).to_string(), "1e-100");
        assert_eq!(Number::Float(1e20).to_string(), "1e20");
        assert_eq!(Number::Float(f64::INFINITY).to_string(), ".inf");
    }
}
