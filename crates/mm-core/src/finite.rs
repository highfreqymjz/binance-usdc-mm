//! Durable encodings carry finite numbers only.
//!
//! `serde_json` writes a NaN or an infinity as `null` without an error, and
//! the reader then refuses the record (`invalid type: null, expected f64`).
//! A WAL record or checkpoint written that way is durable but unreadable:
//! recovery and the independent Watchdog cannot read past it. This walk
//! visits every value a `Serialize` produces, writes nothing, and refuses
//! the first non-finite float with the path of fields and indices that
//! leads to it, so the writer refuses the record before it is durable and
//! names the producer of the value.

use serde::ser::{self, Serialize};
use std::fmt;

#[derive(Debug)]
pub struct NonFinite(pub String);

impl fmt::Display for NonFinite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for NonFinite {}
impl ser::Error for NonFinite {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        Self(msg.to_string())
    }
}

/// Ok when every float `value` serializes is finite; otherwise the path to
/// the first one that is not.
pub fn check<T: Serialize + ?Sized>(value: &T) -> Result<(), String> {
    value.serialize(Walk).map_err(|NonFinite(path)| format!("non-finite number at {path}: refused before it is durable"))
}

fn located<T: Serialize + ?Sized>(value: &T, at: impl FnOnce() -> String) -> Result<(), NonFinite> {
    value.serialize(Walk).map_err(|NonFinite(inner)| {
        let at = at();
        NonFinite(if inner.is_empty() { at } else if inner.starts_with('[') { format!("{at}{inner}") } else { format!("{at}.{inner}") })
    })
}

fn float(value: f64) -> Result<(), NonFinite> {
    if value.is_finite() { Ok(()) } else { Err(NonFinite(String::new())) }
}

#[derive(Clone, Copy)]
struct Walk;

struct Seq(usize);
struct Map;
struct Fields;

impl ser::Serializer for Walk {
    type Ok = ();
    type Error = NonFinite;
    type SerializeSeq = Seq;
    type SerializeTuple = Seq;
    type SerializeTupleStruct = Seq;
    type SerializeTupleVariant = Seq;
    type SerializeMap = Map;
    type SerializeStruct = Fields;
    type SerializeStructVariant = Fields;

    fn serialize_bool(self, _: bool) -> Result<(), NonFinite> { Ok(()) }
    fn serialize_i8(self, _: i8) -> Result<(), NonFinite> { Ok(()) }
    fn serialize_i16(self, _: i16) -> Result<(), NonFinite> { Ok(()) }
    fn serialize_i32(self, _: i32) -> Result<(), NonFinite> { Ok(()) }
    fn serialize_i64(self, _: i64) -> Result<(), NonFinite> { Ok(()) }
    fn serialize_i128(self, _: i128) -> Result<(), NonFinite> { Ok(()) }
    fn serialize_u8(self, _: u8) -> Result<(), NonFinite> { Ok(()) }
    fn serialize_u16(self, _: u16) -> Result<(), NonFinite> { Ok(()) }
    fn serialize_u32(self, _: u32) -> Result<(), NonFinite> { Ok(()) }
    fn serialize_u64(self, _: u64) -> Result<(), NonFinite> { Ok(()) }
    fn serialize_u128(self, _: u128) -> Result<(), NonFinite> { Ok(()) }
    fn serialize_f32(self, v: f32) -> Result<(), NonFinite> { float(f64::from(v)) }
    fn serialize_f64(self, v: f64) -> Result<(), NonFinite> { float(v) }
    fn serialize_char(self, _: char) -> Result<(), NonFinite> { Ok(()) }
    fn serialize_str(self, _: &str) -> Result<(), NonFinite> { Ok(()) }
    fn serialize_bytes(self, _: &[u8]) -> Result<(), NonFinite> { Ok(()) }
    fn serialize_none(self) -> Result<(), NonFinite> { Ok(()) }
    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<(), NonFinite> { value.serialize(self) }
    fn serialize_unit(self) -> Result<(), NonFinite> { Ok(()) }
    fn serialize_unit_struct(self, _: &'static str) -> Result<(), NonFinite> { Ok(()) }
    fn serialize_unit_variant(self, _: &'static str, _: u32, _: &'static str) -> Result<(), NonFinite> { Ok(()) }
    fn serialize_newtype_struct<T: Serialize + ?Sized>(self, _: &'static str, value: &T) -> Result<(), NonFinite> {
        value.serialize(self)
    }
    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self, _: &'static str, _: u32, variant: &'static str, value: &T,
    ) -> Result<(), NonFinite> {
        located(value, || variant.to_owned())
    }
    fn serialize_seq(self, _: Option<usize>) -> Result<Seq, NonFinite> { Ok(Seq(0)) }
    fn serialize_tuple(self, _: usize) -> Result<Seq, NonFinite> { Ok(Seq(0)) }
    fn serialize_tuple_struct(self, _: &'static str, _: usize) -> Result<Seq, NonFinite> { Ok(Seq(0)) }
    fn serialize_tuple_variant(self, _: &'static str, _: u32, _: &'static str, _: usize) -> Result<Seq, NonFinite> {
        Ok(Seq(0))
    }
    fn serialize_map(self, _: Option<usize>) -> Result<Map, NonFinite> { Ok(Map) }
    fn serialize_struct(self, _: &'static str, _: usize) -> Result<Fields, NonFinite> { Ok(Fields) }
    fn serialize_struct_variant(self, _: &'static str, _: u32, _: &'static str, _: usize) -> Result<Fields, NonFinite> {
        Ok(Fields)
    }
}

impl Seq {
    fn element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), NonFinite> {
        let index = self.0;
        self.0 += 1;
        located(value, || format!("[{index}]"))
    }
}
impl ser::SerializeSeq for Seq {
    type Ok = ();
    type Error = NonFinite;
    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), NonFinite> { self.element(value) }
    fn end(self) -> Result<(), NonFinite> { Ok(()) }
}
impl ser::SerializeTuple for Seq {
    type Ok = ();
    type Error = NonFinite;
    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), NonFinite> { self.element(value) }
    fn end(self) -> Result<(), NonFinite> { Ok(()) }
}
impl ser::SerializeTupleStruct for Seq {
    type Ok = ();
    type Error = NonFinite;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), NonFinite> { self.element(value) }
    fn end(self) -> Result<(), NonFinite> { Ok(()) }
}
impl ser::SerializeTupleVariant for Seq {
    type Ok = ();
    type Error = NonFinite;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), NonFinite> { self.element(value) }
    fn end(self) -> Result<(), NonFinite> { Ok(()) }
}
impl ser::SerializeMap for Map {
    type Ok = ();
    type Error = NonFinite;
    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), NonFinite> {
        located(key, || "<map key>".into())
    }
    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), NonFinite> {
        // No key text is formed on the write path: the value is named by
        // the fields around its map.
        located(value, || "<map value>".into())
    }
    fn end(self) -> Result<(), NonFinite> { Ok(()) }
}
impl ser::SerializeStruct for Fields {
    type Ok = ();
    type Error = NonFinite;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, key: &'static str, value: &T) -> Result<(), NonFinite> {
        located(value, || key.to_owned())
    }
    fn end(self) -> Result<(), NonFinite> { Ok(()) }
}
impl ser::SerializeStructVariant for Fields {
    type Ok = ();
    type Error = NonFinite;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, key: &'static str, value: &T) -> Result<(), NonFinite> {
        located(value, || key.to_owned())
    }
    fn end(self) -> Result<(), NonFinite> { Ok(()) }
}
