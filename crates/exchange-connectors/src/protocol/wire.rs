//! The tokens one wire frame is decoded into, in the single pass over its
//! bytes: scalars borrowed from the frame, and price levels as string pairs.
//! Typed frames (`market`, `private`) are built from these directly; no
//! frame is held as a `serde_json::Value`.
//!
//! `Item::write` is the frame's normalized JSON: byte for byte what
//! `serde_json::to_vec` gives for the `serde_json::Value` of the same text
//! (keys ordered, numbers as `serde_json` keeps them under
//! `arbitrary_precision`). The public payload identity
//! (`PublicObservation::payload_sha256`) is the hash of that text.
use crate::Result;
use serde::de::{self, Deserialize, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use std::{borrow::Cow, collections::BTreeMap, fmt, io::Write, marker::PhantomData};

/// The key under which `serde_json` (`arbitrary_precision`) hands a number
/// that is neither a `u64` nor an `i64` to a self-describing visitor, as its
/// text. `serde_json::Value` reads numbers through the same key.
const NUMBER: &str = "$serde_json::private::Number";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item<'a> {
    Null,
    Bool(bool),
    U64(u64),
    /// Any other number, as `serde_json` keeps its text.
    Number(String),
    Str(Cow<'a, str>),
    Rows(Vec<Row<'a>>),
    Object(BTreeMap<String, Item<'a>>),
}
/// One element of an array. A price level is `["price","quantity"]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Row<'a> {
    Pair(Cow<'a, str>, Cow<'a, str>),
    Other(Item<'a>),
}
impl Item<'_> {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(text) => Some(text),
            _ => None,
        }
    }
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Self::U64(n) => Some(*n),
            _ => None,
        }
    }
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }
    /// A decimal sent as a string or as a number.
    pub fn text(&self) -> Option<Cow<'_, str>> {
        match self {
            Self::Str(text) => Some(Cow::Borrowed(text)),
            Self::U64(n) => Some(Cow::Owned(n.to_string())),
            Self::Number(text) => Some(Cow::Borrowed(text)),
            _ => None,
        }
    }
    pub fn write(&self, out: &mut Vec<u8>) {
        match self {
            Self::Null => out.extend_from_slice(b"null"),
            Self::Bool(true) => out.extend_from_slice(b"true"),
            Self::Bool(false) => out.extend_from_slice(b"false"),
            Self::U64(n) => {
                let _ = write!(out, "{n}");
            }
            Self::Number(text) => out.extend_from_slice(text.as_bytes()),
            Self::Str(text) => write_str(text, out),
            Self::Rows(rows) => {
                out.push(b'[');
                for (index, row) in rows.iter().enumerate() {
                    if index > 0 {
                        out.push(b',');
                    }
                    match row {
                        Row::Pair(first, second) => {
                            out.push(b'[');
                            write_str(first, out);
                            out.push(b',');
                            write_str(second, out);
                            out.push(b']');
                        }
                        Row::Other(item) => item.write(out),
                    }
                }
                out.push(b']');
            }
            Self::Object(entries) => {
                write_object(entries.iter().map(|(key, item)| (key.as_str(), item)), out)
            }
        }
    }
}
pub fn write_str(text: &str, out: &mut Vec<u8>) {
    // Writing a string to a `Vec` cannot fail.
    let _ = serde_json::to_writer(&mut *out, text);
}
/// `entries` in key order.
pub fn write_object<'i, 'a: 'i>(
    entries: impl Iterator<Item = (&'i str, &'i Item<'a>)>,
    out: &mut Vec<u8>,
) {
    out.push(b'{');
    for (index, (key, item)) in entries.enumerate() {
        if index > 0 {
            out.push(b',');
        }
        write_str(key, out);
        out.push(b':');
        item.write(out);
    }
    out.push(b'}');
}
/// Atoms of a decimal sent as a string or as a number.
pub fn decimal(item: Option<&Item<'_>>, scale: u8) -> Result<i64> {
    match item.and_then(Item::text) {
        Some(text) => mm_core::atoms(&text, scale),
        None => Err("missing exact decimal".into()),
    }
}
fn number<'a>(text: String) -> Item<'a> {
    match text.parse() {
        Ok(unsigned) => Item::U64(unsigned),
        Err(_) => Item::Number(text),
    }
}

struct ItemVisitor<'a>(PhantomData<&'a ()>);
impl<'de: 'a, 'a> Visitor<'de> for ItemVisitor<'a> {
    type Value = Item<'a>;
    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a JSON value")
    }
    fn visit_unit<E: de::Error>(self) -> std::result::Result<Item<'a>, E> {
        Ok(Item::Null)
    }
    fn visit_bool<E: de::Error>(self, value: bool) -> std::result::Result<Item<'a>, E> {
        Ok(Item::Bool(value))
    }
    fn visit_u64<E: de::Error>(self, value: u64) -> std::result::Result<Item<'a>, E> {
        Ok(Item::U64(value))
    }
    fn visit_i64<E: de::Error>(self, value: i64) -> std::result::Result<Item<'a>, E> {
        Ok(number(value.to_string()))
    }
    fn visit_f64<E: de::Error>(self, value: f64) -> std::result::Result<Item<'a>, E> {
        Ok(serde_json::Number::from_f64(value).map_or(Item::Null, |n| number(n.to_string())))
    }
    fn visit_borrowed_str<E: de::Error>(self, value: &'de str) -> std::result::Result<Item<'a>, E> {
        Ok(Item::Str(Cow::Borrowed(value)))
    }
    fn visit_str<E: de::Error>(self, value: &str) -> std::result::Result<Item<'a>, E> {
        Ok(Item::Str(Cow::Owned(value.to_owned())))
    }
    fn visit_string<E: de::Error>(self, value: String) -> std::result::Result<Item<'a>, E> {
        Ok(Item::Str(Cow::Owned(value)))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Item<'a>, A::Error> {
        let mut rows = Vec::with_capacity(seq.size_hint().unwrap_or(0));
        while let Some(row) = seq.next_element()? {
            rows.push(row);
        }
        Ok(Item::Rows(rows))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<Item<'a>, A::Error> {
        let mut entries = BTreeMap::new();
        let Some(first) = map.next_key::<String>()? else {
            return Ok(Item::Object(entries));
        };
        if first == NUMBER {
            let text: String = map.next_value()?;
            let parsed: serde_json::Number = text.parse().map_err(de::Error::custom)?;
            return Ok(number(parsed.to_string()));
        }
        entries.insert(first, map.next_value()?);
        // A repeated key keeps its last value, as in `serde_json::Value`.
        while let Some((key, item)) = map.next_entry()? {
            entries.insert(key, item);
        }
        Ok(Item::Object(entries))
    }
}
impl<'de: 'a, 'a> Deserialize<'de> for Item<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        deserializer.deserialize_any(ItemVisitor(PhantomData))
    }
}

struct RowVisitor<'a>(PhantomData<&'a ()>);
impl<'de: 'a, 'a> Visitor<'de> for RowVisitor<'a> {
    type Value = Row<'a>;
    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a JSON value")
    }
    fn visit_unit<E: de::Error>(self) -> std::result::Result<Row<'a>, E> {
        ItemVisitor(PhantomData).visit_unit().map(Row::Other)
    }
    fn visit_bool<E: de::Error>(self, value: bool) -> std::result::Result<Row<'a>, E> {
        ItemVisitor(PhantomData).visit_bool(value).map(Row::Other)
    }
    fn visit_u64<E: de::Error>(self, value: u64) -> std::result::Result<Row<'a>, E> {
        ItemVisitor(PhantomData).visit_u64(value).map(Row::Other)
    }
    fn visit_i64<E: de::Error>(self, value: i64) -> std::result::Result<Row<'a>, E> {
        ItemVisitor(PhantomData).visit_i64(value).map(Row::Other)
    }
    fn visit_f64<E: de::Error>(self, value: f64) -> std::result::Result<Row<'a>, E> {
        ItemVisitor(PhantomData).visit_f64(value).map(Row::Other)
    }
    fn visit_borrowed_str<E: de::Error>(self, value: &'de str) -> std::result::Result<Row<'a>, E> {
        ItemVisitor(PhantomData).visit_borrowed_str(value).map(Row::Other)
    }
    fn visit_str<E: de::Error>(self, value: &str) -> std::result::Result<Row<'a>, E> {
        ItemVisitor(PhantomData).visit_str(value).map(Row::Other)
    }
    fn visit_string<E: de::Error>(self, value: String) -> std::result::Result<Row<'a>, E> {
        ItemVisitor(PhantomData).visit_string(value).map(Row::Other)
    }
    fn visit_map<A: MapAccess<'de>>(self, map: A) -> std::result::Result<Row<'a>, A::Error> {
        ItemVisitor(PhantomData).visit_map(map).map(Row::Other)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Row<'a>, A::Error> {
        let first: Option<Item<'a>> = seq.next_element()?;
        let second: Option<Item<'a>> = match first {
            Some(_) => seq.next_element()?,
            None => None,
        };
        let third: Option<Item<'a>> = match second {
            Some(_) => seq.next_element()?,
            None => None,
        };
        match (first, second, third) {
            (Some(Item::Str(first)), Some(Item::Str(second)), None) => Ok(Row::Pair(first, second)),
            (first, second, third) => {
                let more = third.is_some();
                let mut rows: Vec<Row<'a>> =
                    [first, second, third].into_iter().flatten().map(Row::Other).collect();
                if more {
                    while let Some(item) = seq.next_element()? {
                        rows.push(Row::Other(item));
                    }
                }
                Ok(Row::Other(Item::Rows(rows)))
            }
        }
    }
}
impl<'de: 'a, 'a> Deserialize<'de> for Row<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        deserializer.deserialize_any(RowVisitor(PhantomData))
    }
}

/// A nested object decoded as `T`. A value of any other kind is `None`, as
/// a field looked up in a non-object is absent; it is never a decode error.
#[derive(Debug, Clone, Default)]
pub struct Nested<T>(pub Option<T>);
struct NestedVisitor<T>(PhantomData<T>);
impl<'de, T: Deserialize<'de>> Visitor<'de> for NestedVisitor<T> {
    type Value = Nested<T>;
    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a JSON value")
    }
    fn visit_unit<E: de::Error>(self) -> std::result::Result<Nested<T>, E> {
        Ok(Nested(None))
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Nested<T>, E> {
        Ok(Nested(None))
    }
    fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Nested<T>, E> {
        Ok(Nested(None))
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Nested<T>, E> {
        Ok(Nested(None))
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Nested<T>, E> {
        Ok(Nested(None))
    }
    fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Nested<T>, E> {
        Ok(Nested(None))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Nested<T>, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(Nested(None))
    }
    fn visit_map<A: MapAccess<'de>>(self, map: A) -> std::result::Result<Nested<T>, A::Error> {
        T::deserialize(de::value::MapAccessDeserializer::new(map)).map(|value| Nested(Some(value)))
    }
}
impl<'de, T: Deserialize<'de>> Deserialize<'de> for Nested<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        deserializer.deserialize_any(NestedVisitor(PhantomData))
    }
}
/// An array of nested objects; `None` when the value is not an array.
#[derive(Debug, Clone, Default)]
pub struct NestedRows<T>(pub Option<Vec<Nested<T>>>);
struct NestedRowsVisitor<T>(PhantomData<T>);
impl<'de, T: Deserialize<'de>> Visitor<'de> for NestedRowsVisitor<T> {
    type Value = NestedRows<T>;
    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a JSON value")
    }
    fn visit_unit<E: de::Error>(self) -> std::result::Result<NestedRows<T>, E> {
        Ok(NestedRows(None))
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<NestedRows<T>, E> {
        Ok(NestedRows(None))
    }
    fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<NestedRows<T>, E> {
        Ok(NestedRows(None))
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<NestedRows<T>, E> {
        Ok(NestedRows(None))
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<NestedRows<T>, E> {
        Ok(NestedRows(None))
    }
    fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<NestedRows<T>, E> {
        Ok(NestedRows(None))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<NestedRows<T>, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(NestedRows(None))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<NestedRows<T>, A::Error> {
        let mut rows = Vec::with_capacity(seq.size_hint().unwrap_or(0));
        while let Some(row) = seq.next_element()? {
            rows.push(row);
        }
        Ok(NestedRows(Some(rows)))
    }
}
impl<'de, T: Deserialize<'de>> Deserialize<'de> for NestedRows<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        deserializer.deserialize_any(NestedRowsVisitor(PhantomData))
    }
}
