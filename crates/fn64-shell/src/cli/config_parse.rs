//! Forward/backward-compatible `fn64.toml` parsing that ignores unknown or
//! deprecated keys while collecting their dotted paths for a single diagnostic
//! warning.

use std::fmt;
use std::path::Path;

use serde::de::{
    Deserialize, DeserializeSeed, Deserializer, EnumAccess, MapAccess, SeqAccess, Visitor,
};

use super::FileConfig;

/// Outcome of parsing an `fn64.toml` document with forward/backward
/// compatibility for unknown keys.
#[derive(Debug)]
pub struct ParsedFileConfig {
    pub config: FileConfig,
    pub ignored_keys: Vec<String>,
}

/// Parse `fn64.toml`, preserving all valid fields and collecting the dotted
/// paths of any unknown or deprecated keys instead of rejecting the file.
pub fn parse_file_config(text: &str) -> Result<ParsedFileConfig, toml::de::Error> {
    let mut path = Vec::new();
    let mut ignored = Vec::new();
    let de = toml::de::Deserializer::new(text);
    let config = FileConfig::deserialize(TrackingDeserializer {
        inner: de,
        path: &mut path,
        ignored: &mut ignored,
    })?;

    // `FileNetplay` uses `#[serde(flatten)]` for `NetplayCliRaw`, which causes
    // serde to buffer entries through `deserialize_any` instead of calling
    // `deserialize_ignored_any` on the outer deserializer. Inspect the
    // `[netplay]` table directly with the same tracker so unknown netplay keys
    // are reported too without maintaining a manual allowlist.
    if config.netplay.is_some() {
        if let Ok(root) = toml::from_str::<toml::Table>(text) {
            if let Some(toml::Value::Table(netplay_table)) = root.get("netplay") {
                let mut session_table = netplay_table.clone();
                session_table.remove("relay-url");
                let mut netplay_path = vec!["netplay".to_owned()];
                let _ = crate::netplay::NetplayCliRaw::deserialize(TrackingDeserializer {
                    inner: toml::Value::Table(session_table),
                    path: &mut netplay_path,
                    ignored: &mut ignored,
                })?;
            }
        }
    }

    ignored.sort();
    ignored.dedup();
    Ok(ParsedFileConfig {
        config,
        ignored_keys: ignored,
    })
}

/// Format a single concise warning line naming all ignored unknown keys.
pub fn format_ignored_keys_warning(path: &Path, ignored_keys: &[String]) -> String {
    format!(
        "[fn64-shell] WARNING: ignoring unknown keys in {}: {}",
        path.display(),
        ignored_keys.join(", ")
    )
}

struct TrackingDeserializer<'a, D> {
    inner: D,
    path: &'a mut Vec<String>,
    ignored: &'a mut Vec<String>,
}

impl<'de, D> Deserializer<'de> for TrackingDeserializer<'_, D>
where
    D: Deserializer<'de>,
{
    type Error = D::Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_any(visitor)
    }

    fn deserialize_bool<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_bool(visitor)
    }

    fn deserialize_i8<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_i8(visitor)
    }

    fn deserialize_i16<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_i16(visitor)
    }

    fn deserialize_i32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_i32(visitor)
    }

    fn deserialize_i64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_i64(visitor)
    }

    fn deserialize_i128<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_i128(visitor)
    }

    fn deserialize_u8<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_u8(visitor)
    }

    fn deserialize_u16<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_u16(visitor)
    }

    fn deserialize_u32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_u32(visitor)
    }

    fn deserialize_u64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_u64(visitor)
    }

    fn deserialize_u128<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_u128(visitor)
    }

    fn deserialize_f32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_f32(visitor)
    }

    fn deserialize_f64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_f64(visitor)
    }

    fn deserialize_char<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_char(visitor)
    }

    fn deserialize_str<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_str(visitor)
    }

    fn deserialize_string<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_string(visitor)
    }

    fn deserialize_bytes<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_bytes(visitor)
    }

    fn deserialize_byte_buf<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_byte_buf(visitor)
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_option(TrackingVisitor {
            visitor,
            path: self.path,
            ignored: self.ignored,
        })
    }

    fn deserialize_unit<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_unit(visitor)
    }

    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_unit_struct(name, visitor)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_newtype_struct(
            name,
            TrackingVisitor {
                visitor,
                path: self.path,
                ignored: self.ignored,
            },
        )
    }

    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_seq(visitor)
    }

    fn deserialize_tuple<V: Visitor<'de>>(
        self,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_tuple(len, visitor)
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_tuple_struct(name, len, visitor)
    }

    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_map(TrackingVisitor {
            visitor,
            path: self.path,
            ignored: self.ignored,
        })
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        if name.starts_with("$toml_") {
            return self.inner.deserialize_struct(name, fields, visitor);
        }
        self.inner.deserialize_struct(
            name,
            fields,
            TrackingVisitor {
                visitor,
                path: self.path,
                ignored: self.ignored,
            },
        )
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_enum(name, variants, visitor)
    }

    fn deserialize_identifier<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_identifier(visitor)
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        if !self.path.is_empty() {
            self.ignored.push(self.path.join("."));
        }
        self.inner.deserialize_ignored_any(visitor)
    }
}

struct TrackingVisitor<'a, V> {
    visitor: V,
    path: &'a mut Vec<String>,
    ignored: &'a mut Vec<String>,
}

impl<'de, V> Visitor<'de> for TrackingVisitor<'_, V>
where
    V: Visitor<'de>,
{
    type Value = V::Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.visitor.expecting(formatter)
    }

    fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
        self.visitor.visit_bool(v)
    }

    fn visit_i8<E: serde::de::Error>(self, v: i8) -> Result<Self::Value, E> {
        self.visitor.visit_i8(v)
    }

    fn visit_i16<E: serde::de::Error>(self, v: i16) -> Result<Self::Value, E> {
        self.visitor.visit_i16(v)
    }

    fn visit_i32<E: serde::de::Error>(self, v: i32) -> Result<Self::Value, E> {
        self.visitor.visit_i32(v)
    }

    fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
        self.visitor.visit_i64(v)
    }

    fn visit_i128<E: serde::de::Error>(self, v: i128) -> Result<Self::Value, E> {
        self.visitor.visit_i128(v)
    }

    fn visit_u8<E: serde::de::Error>(self, v: u8) -> Result<Self::Value, E> {
        self.visitor.visit_u8(v)
    }

    fn visit_u16<E: serde::de::Error>(self, v: u16) -> Result<Self::Value, E> {
        self.visitor.visit_u16(v)
    }

    fn visit_u32<E: serde::de::Error>(self, v: u32) -> Result<Self::Value, E> {
        self.visitor.visit_u32(v)
    }

    fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
        self.visitor.visit_u64(v)
    }

    fn visit_u128<E: serde::de::Error>(self, v: u128) -> Result<Self::Value, E> {
        self.visitor.visit_u128(v)
    }

    fn visit_f32<E: serde::de::Error>(self, v: f32) -> Result<Self::Value, E> {
        self.visitor.visit_f32(v)
    }

    fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> {
        self.visitor.visit_f64(v)
    }

    fn visit_char<E: serde::de::Error>(self, v: char) -> Result<Self::Value, E> {
        self.visitor.visit_char(v)
    }

    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
        self.visitor.visit_str(v)
    }

    fn visit_borrowed_str<E: serde::de::Error>(self, v: &'de str) -> Result<Self::Value, E> {
        self.visitor.visit_borrowed_str(v)
    }

    fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
        self.visitor.visit_string(v)
    }

    fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<Self::Value, E> {
        self.visitor.visit_bytes(v)
    }

    fn visit_borrowed_bytes<E: serde::de::Error>(self, v: &'de [u8]) -> Result<Self::Value, E> {
        self.visitor.visit_borrowed_bytes(v)
    }

    fn visit_byte_buf<E: serde::de::Error>(self, v: Vec<u8>) -> Result<Self::Value, E> {
        self.visitor.visit_byte_buf(v)
    }

    fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        self.visitor.visit_none()
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        self.visitor.visit_some(TrackingDeserializer {
            inner: deserializer,
            path: self.path,
            ignored: self.ignored,
        })
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        self.visitor.visit_unit()
    }

    fn visit_newtype_struct<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        self.visitor.visit_newtype_struct(TrackingDeserializer {
            inner: deserializer,
            path: self.path,
            ignored: self.ignored,
        })
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        self.visitor.visit_seq(seq)
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        self.visitor.visit_map(TrackingMapAccess {
            map,
            path: self.path,
            ignored: self.ignored,
            current_key: None,
        })
    }

    fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<Self::Value, A::Error> {
        self.visitor.visit_enum(data)
    }
}

struct TrackingMapAccess<'a, A> {
    map: A,
    path: &'a mut Vec<String>,
    ignored: &'a mut Vec<String>,
    current_key: Option<String>,
}

impl<'de, A> MapAccess<'de> for TrackingMapAccess<'_, A>
where
    A: MapAccess<'de>,
{
    type Error = A::Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Self::Error> {
        self.current_key = None;
        self.map.next_key_seed(KeyCaptureSeed {
            seed,
            key_slot: &mut self.current_key,
        })
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> Result<V::Value, Self::Error> {
        let pushed = if let Some(key) = self.current_key.take() {
            self.path.push(key);
            true
        } else {
            false
        };
        let result = self.map.next_value_seed(ValueTrackingSeed {
            seed,
            path: self.path,
            ignored: self.ignored,
        });
        if pushed {
            self.path.pop();
        }
        result
    }
}

struct ValueTrackingSeed<'a, S> {
    seed: S,
    path: &'a mut Vec<String>,
    ignored: &'a mut Vec<String>,
}

impl<'de, S> DeserializeSeed<'de> for ValueTrackingSeed<'_, S>
where
    S: DeserializeSeed<'de>,
{
    type Value = S::Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        self.seed.deserialize(TrackingDeserializer {
            inner: deserializer,
            path: self.path,
            ignored: self.ignored,
        })
    }
}

struct KeyCaptureSeed<'a, S> {
    seed: S,
    key_slot: &'a mut Option<String>,
}

impl<'de, S> DeserializeSeed<'de> for KeyCaptureSeed<'_, S>
where
    S: DeserializeSeed<'de>,
{
    type Value = S::Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        self.seed.deserialize(KeyCaptureDeserializer {
            inner: deserializer,
            key_slot: self.key_slot,
        })
    }
}

struct KeyCaptureDeserializer<'a, D> {
    inner: D,
    key_slot: &'a mut Option<String>,
}

impl<'de, D> Deserializer<'de> for KeyCaptureDeserializer<'_, D>
where
    D: Deserializer<'de>,
{
    type Error = D::Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_any(KeyCaptureVisitor {
            visitor,
            key_slot: self.key_slot,
        })
    }

    fn deserialize_str<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_str(KeyCaptureVisitor {
            visitor,
            key_slot: self.key_slot,
        })
    }

    fn deserialize_string<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_string(KeyCaptureVisitor {
            visitor,
            key_slot: self.key_slot,
        })
    }

    fn deserialize_identifier<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_identifier(KeyCaptureVisitor {
            visitor,
            key_slot: self.key_slot,
        })
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_enum(name, variants, visitor)
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char bytes byte_buf
        option unit unit_struct newtype_struct seq tuple tuple_struct map struct
        ignored_any
    }
}

struct KeyCaptureVisitor<'a, V> {
    visitor: V,
    key_slot: &'a mut Option<String>,
}

impl<'de, V> Visitor<'de> for KeyCaptureVisitor<'_, V>
where
    V: Visitor<'de>,
{
    type Value = V::Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.visitor.expecting(formatter)
    }

    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
        *self.key_slot = Some(v.to_owned());
        self.visitor.visit_str(v)
    }

    fn visit_borrowed_str<E: serde::de::Error>(self, v: &'de str) -> Result<Self::Value, E> {
        *self.key_slot = Some(v.to_owned());
        self.visitor.visit_borrowed_str(v)
    }

    fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
        *self.key_slot = Some(v.clone());
        self.visitor.visit_string(v)
    }

    fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<Self::Value, E> {
        *self.key_slot = Some(String::from_utf8_lossy(v).into_owned());
        self.visitor.visit_bytes(v)
    }

    fn visit_borrowed_bytes<E: serde::de::Error>(self, v: &'de [u8]) -> Result<Self::Value, E> {
        *self.key_slot = Some(String::from_utf8_lossy(v).into_owned());
        self.visitor.visit_borrowed_bytes(v)
    }

    fn visit_byte_buf<E: serde::de::Error>(self, v: Vec<u8>) -> Result<Self::Value, E> {
        *self.key_slot = Some(String::from_utf8_lossy(&v).into_owned());
        self.visitor.visit_byte_buf(v)
    }
}
