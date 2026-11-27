//! Exact binary identity keys for in-memory memo tables.
//!
//! `to_key` writes a value's serde data model as tagged raw bytes: every
//! value carries its kind, floats their IEEE bits, strings and byte strings
//! their length, sequences and maps explicit start and end markers, and
//! struct fields their names (so a skipped optional field cannot alias the
//! next one). Two values get equal keys exactly when their serde
//! representations are equal, the same equivalence as their round-trip JSON
//! (which also separates -0.0 from 0.0), without formatting any number.
//! The bytes are a process-local key, never a wire or hash format.

use serde::ser::{self, Serialize};

#[derive(Debug)]
pub struct KeyError(String);

impl std::fmt::Display for KeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for KeyError {}
impl ser::Error for KeyError {
    fn custom<T: std::fmt::Display>(msg: T) -> Self {
        KeyError(msg.to_string())
    }
}

mod tag {
    pub const BOOL: u8 = 1;
    pub const I64: u8 = 2;
    pub const U64: u8 = 3;
    pub const I128: u8 = 4;
    pub const U128: u8 = 5;
    pub const F32: u8 = 6;
    pub const F64: u8 = 7;
    pub const CHAR: u8 = 8;
    pub const STR: u8 = 9;
    pub const BYTES: u8 = 10;
    pub const NONE: u8 = 11;
    pub const SOME: u8 = 12;
    pub const UNIT: u8 = 13;
    pub const VARIANT: u8 = 14;
    pub const SEQ: u8 = 15;
    pub const MAP: u8 = 16;
    pub const STRUCT: u8 = 17;
    pub const FIELD: u8 = 18;
    pub const SKIP: u8 = 19;
    pub const END: u8 = 20;
}

/// The exact binary identity key of `value`.
pub fn to_key<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, KeyError> {
    let mut out = KeyWriter { out: Vec::with_capacity(256) };
    value.serialize(&mut out)?;
    Ok(out.out)
}

struct KeyWriter {
    out: Vec<u8>,
}

impl KeyWriter {
    fn bytes(&mut self, tag: u8, bytes: &[u8]) {
        self.out.push(tag);
        self.out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        self.out.extend_from_slice(bytes);
    }
    fn variant(&mut self, index: u32, name: &str) {
        self.out.push(tag::VARIANT);
        self.out.extend_from_slice(&index.to_le_bytes());
        self.bytes(tag::STR, name.as_bytes());
    }
}

impl<'a> ser::Serializer for &'a mut KeyWriter {
    type Ok = ();
    type Error = KeyError;
    type SerializeSeq = Self;
    type SerializeTuple = Self;
    type SerializeTupleStruct = Self;
    type SerializeTupleVariant = Self;
    type SerializeMap = Self;
    type SerializeStruct = Self;
    type SerializeStructVariant = Self;

    fn serialize_bool(self, v: bool) -> Result<(), KeyError> {
        self.out.push(tag::BOOL);
        self.out.push(u8::from(v));
        Ok(())
    }
    fn serialize_i8(self, v: i8) -> Result<(), KeyError> { self.serialize_i64(i64::from(v)) }
    fn serialize_i16(self, v: i16) -> Result<(), KeyError> { self.serialize_i64(i64::from(v)) }
    fn serialize_i32(self, v: i32) -> Result<(), KeyError> { self.serialize_i64(i64::from(v)) }
    fn serialize_i64(self, v: i64) -> Result<(), KeyError> {
        self.out.push(tag::I64);
        self.out.extend_from_slice(&v.to_le_bytes());
        Ok(())
    }
    fn serialize_i128(self, v: i128) -> Result<(), KeyError> {
        self.out.push(tag::I128);
        self.out.extend_from_slice(&v.to_le_bytes());
        Ok(())
    }
    fn serialize_u8(self, v: u8) -> Result<(), KeyError> { self.serialize_u64(u64::from(v)) }
    fn serialize_u16(self, v: u16) -> Result<(), KeyError> { self.serialize_u64(u64::from(v)) }
    fn serialize_u32(self, v: u32) -> Result<(), KeyError> { self.serialize_u64(u64::from(v)) }
    fn serialize_u64(self, v: u64) -> Result<(), KeyError> {
        self.out.push(tag::U64);
        self.out.extend_from_slice(&v.to_le_bytes());
        Ok(())
    }
    fn serialize_u128(self, v: u128) -> Result<(), KeyError> {
        self.out.push(tag::U128);
        self.out.extend_from_slice(&v.to_le_bytes());
        Ok(())
    }
    fn serialize_f32(self, v: f32) -> Result<(), KeyError> {
        self.out.push(tag::F32);
        self.out.extend_from_slice(&v.to_bits().to_le_bytes());
        Ok(())
    }
    fn serialize_f64(self, v: f64) -> Result<(), KeyError> {
        self.out.push(tag::F64);
        self.out.extend_from_slice(&v.to_bits().to_le_bytes());
        Ok(())
    }
    fn serialize_char(self, v: char) -> Result<(), KeyError> {
        self.out.push(tag::CHAR);
        self.out.extend_from_slice(&u32::from(v).to_le_bytes());
        Ok(())
    }
    fn serialize_str(self, v: &str) -> Result<(), KeyError> {
        self.bytes(tag::STR, v.as_bytes());
        Ok(())
    }
    fn serialize_bytes(self, v: &[u8]) -> Result<(), KeyError> {
        self.bytes(tag::BYTES, v);
        Ok(())
    }
    fn serialize_none(self) -> Result<(), KeyError> {
        self.out.push(tag::NONE);
        Ok(())
    }
    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<(), KeyError> {
        self.out.push(tag::SOME);
        value.serialize(self)
    }
    fn serialize_unit(self) -> Result<(), KeyError> {
        self.out.push(tag::UNIT);
        Ok(())
    }
    fn serialize_unit_struct(self, _: &'static str) -> Result<(), KeyError> {
        self.out.push(tag::UNIT);
        Ok(())
    }
    fn serialize_unit_variant(self, _: &'static str, index: u32, name: &'static str) -> Result<(), KeyError> {
        self.variant(index, name);
        Ok(())
    }
    fn serialize_newtype_struct<T: Serialize + ?Sized>(self, _: &'static str, value: &T) -> Result<(), KeyError> {
        value.serialize(self)
    }
    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self, _: &'static str, index: u32, name: &'static str, value: &T,
    ) -> Result<(), KeyError> {
        self.variant(index, name);
        value.serialize(self)
    }
    fn serialize_seq(self, _: Option<usize>) -> Result<Self, KeyError> {
        self.out.push(tag::SEQ);
        Ok(self)
    }
    fn serialize_tuple(self, _: usize) -> Result<Self, KeyError> {
        self.out.push(tag::SEQ);
        Ok(self)
    }
    fn serialize_tuple_struct(self, _: &'static str, _: usize) -> Result<Self, KeyError> {
        self.out.push(tag::SEQ);
        Ok(self)
    }
    fn serialize_tuple_variant(
        self, _: &'static str, index: u32, name: &'static str, _: usize,
    ) -> Result<Self, KeyError> {
        self.variant(index, name);
        self.out.push(tag::SEQ);
        Ok(self)
    }
    fn serialize_map(self, _: Option<usize>) -> Result<Self, KeyError> {
        self.out.push(tag::MAP);
        Ok(self)
    }
    fn serialize_struct(self, _: &'static str, _: usize) -> Result<Self, KeyError> {
        self.out.push(tag::STRUCT);
        Ok(self)
    }
    fn serialize_struct_variant(
        self, _: &'static str, index: u32, name: &'static str, _: usize,
    ) -> Result<Self, KeyError> {
        self.variant(index, name);
        self.out.push(tag::STRUCT);
        Ok(self)
    }
}

macro_rules! sequence {
    ($trait:ident, $method:ident) => {
        impl<'a> ser::$trait for &'a mut KeyWriter {
            type Ok = ();
            type Error = KeyError;
            fn $method<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), KeyError> {
                value.serialize(&mut **self)
            }
            fn end(self) -> Result<(), KeyError> {
                self.out.push(tag::END);
                Ok(())
            }
        }
    };
}
sequence!(SerializeSeq, serialize_element);
sequence!(SerializeTuple, serialize_element);
sequence!(SerializeTupleStruct, serialize_field);
sequence!(SerializeTupleVariant, serialize_field);

impl<'a> ser::SerializeMap for &'a mut KeyWriter {
    type Ok = ();
    type Error = KeyError;
    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), KeyError> {
        key.serialize(&mut **self)
    }
    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), KeyError> {
        value.serialize(&mut **self)
    }
    fn end(self) -> Result<(), KeyError> {
        self.out.push(tag::END);
        Ok(())
    }
}

macro_rules! fields {
    ($trait:ident) => {
        impl<'a> ser::$trait for &'a mut KeyWriter {
            type Ok = ();
            type Error = KeyError;
            fn serialize_field<T: Serialize + ?Sized>(&mut self, key: &'static str, value: &T) -> Result<(), KeyError> {
                self.bytes(tag::FIELD, key.as_bytes());
                value.serialize(&mut **self)
            }
            fn skip_field(&mut self, key: &'static str) -> Result<(), KeyError> {
                self.bytes(tag::SKIP, key.as_bytes());
                Ok(())
            }
            fn end(self) -> Result<(), KeyError> {
                self.out.push(tag::END);
                Ok(())
            }
        }
    };
}
fields!(SerializeStruct);
fields!(SerializeStructVariant);
