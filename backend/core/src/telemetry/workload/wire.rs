//! Strict JSON inputs for workload experiments.
//!
//! Records tolerate unknown fields. A new instruction cannot silently lose a field, accept
//! two spellings for the same key or interpret null as an absent observation.

use std::fmt;

use serde::{
    Deserialize, Deserializer, Serialize,
    de::{self, DeserializeOwned, MapAccess, SeqAccess, Visitor},
};
use serde_json::{Map, Value};

pub(super) fn parse<T: DeserializeOwned>(bytes: &[u8], max: usize) -> Result<T, &'static str> {
    if bytes.len() > max {
        return Err("workload input exceeds byte limit");
    }
    let input: Strict = serde_json::from_slice(bytes).map_err(|_| "invalid workload JSON")?;
    serde_json::from_value(input.0).map_err(|_| "invalid workload fields")
}

/// Round-tripping exposes fields that the forward-compatible record decoder would discard.
pub(super) fn proto<'de, D: Deserializer<'de>, T: DeserializeOwned + Serialize>(
    decoder: D,
) -> Result<T, D::Error> {
    let input = Value::deserialize(decoder)?;
    canonical(input).map_err(de::Error::custom)
}

pub(super) fn canonical<T: DeserializeOwned + Serialize>(input: Value) -> Result<T, &'static str> {
    let parsed: T = serde_json::from_value(input.clone()).map_err(|_| "invalid record fields")?;
    if serde_json::to_value(&parsed).ok().as_ref() != Some(&input) {
        return Err("unexpected record field or encoding");
    }
    Ok(parsed)
}

pub(super) fn expand(value: &mut Value, prefix: &str) -> Result<(), &'static str> {
    let name = value.as_str().ok_or("expected a named value")?;
    if !name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') || name == "unspecified" {
        return Err("invalid named value");
    }
    *value = Value::String(format!("{prefix}_{}", name.to_ascii_uppercase()));
    Ok(())
}

struct Strict(Value);

impl<'de> Deserialize<'de> for Strict {
    fn deserialize<D: Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        decoder.deserialize_any(StrictVisitor)
    }
}

struct StrictVisitor;

impl<'de> Visitor<'de> for StrictVisitor {
    type Value = Strict;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a workload value")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut values = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if values.contains_key(&key) {
                return Err(de::Error::custom("duplicate workload key"));
            }
            values.insert(key, map.next_value::<Strict>()?.0);
        }
        Ok(Strict(Value::Object(values)))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut values = Vec::new();
        while let Some(value) = seq.next_element::<Strict>()? {
            if values.len() == 512 {
                return Err(de::Error::custom("oversize workload array"));
            }
            values.push(value.0);
        }
        Ok(Strict(Value::Array(values)))
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
        Ok(Strict(Value::from(value)))
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
        Ok(Strict(Value::from(value)))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
        Ok(Strict(Value::from(value)))
    }
}
