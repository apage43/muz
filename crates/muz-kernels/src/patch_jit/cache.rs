//! Compiled code shared between kernels that run the same program.
//!
//! Generated code is a function of the program alone: compile-time constants
//! (constant operands, envelope times, delay `max_s`, tables, zone key ranges)
//! are part of the program, while sample rate, parameter values, sample data
//! and every other per-kernel quantity are read from the frame at run time.
//! So the program's digest is the cache key, and instances whose constants
//! differ never share.

use serde::{
    Serialize,
    ser::{self, Serializer},
};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fmt,
    sync::{Arc, Mutex, Weak},
};

pub(crate) type Key = [u8; 32];

/// The digest of everything that reaches generated code. Floats are hashed by
/// their bits, so `0.0` and `-0.0`, or two NaN payloads, are different keys.
pub(crate) fn key<T: Serialize>(program: &T) -> Key {
    let mut h = Hasher(Sha256::new());
    // Serialization into a hasher cannot fail.
    let _ = program.serialize(&mut h);
    h.0.finalize().into()
}

/// Live compiled programs by key. Entries hold no code alive: a program's code
/// is freed with the last kernel that runs it.
pub(crate) struct Cache<T>(Mutex<BTreeMap<Key, Weak<T>>>);

impl<T> Cache<T> {
    pub(crate) const fn new() -> Self {
        Self(Mutex::new(BTreeMap::new()))
    }

    /// The code another kernel already compiled for `key`, or `compile`'s.
    /// Compilation runs outside the lock.
    pub(crate) fn get_or_compile<E>(
        &self,
        key: Key,
        compile: impl FnOnce() -> Result<T, E>,
    ) -> Result<Arc<T>, E> {
        if let Some(code) = self.lock().get(&key).and_then(Weak::upgrade) {
            return Ok(code);
        }
        let code = Arc::new(compile()?);
        let mut map = self.lock();
        map.retain(|_, entry| entry.strong_count() > 0);
        // A kernel that compiled the same program meanwhile keeps its own code.
        map.insert(key, Arc::downgrade(&code));
        Ok(code)
    }

    pub(crate) fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<Key, Weak<T>>> {
        // The map stays consistent even if a holder panicked.
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

struct Hasher(Sha256);

#[derive(Debug)]
pub(crate) struct Never;
impl fmt::Display for Never {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("unreachable")
    }
}
impl std::error::Error for Never {}
impl ser::Error for Never {
    fn custom<M: fmt::Display>(_: M) -> Self {
        Self
    }
}

impl Hasher {
    fn tag(&mut self, tag: u8) {
        self.0.update([tag]);
    }
    fn len(&mut self, len: usize) {
        self.0.update((len as u64).to_le_bytes());
    }
}

macro_rules! bytes {
    ($($name:ident: $ty:ty => $tag:expr;)*) => {
        $(fn $name(self, v: $ty) -> Result<(), Never> {
            self.tag($tag);
            self.0.update(v.to_le_bytes());
            Ok(())
        })*
    };
}

impl<'a> Serializer for &'a mut Hasher {
    type Ok = ();
    type Error = Never;
    type SerializeSeq = Self;
    type SerializeTuple = Self;
    type SerializeTupleStruct = Self;
    type SerializeTupleVariant = Self;
    type SerializeMap = Self;
    type SerializeStruct = Self;
    type SerializeStructVariant = Self;

    bytes! {
        serialize_i8: i8 => 1;
        serialize_i16: i16 => 2;
        serialize_i32: i32 => 3;
        serialize_i64: i64 => 4;
        serialize_u8: u8 => 5;
        serialize_u16: u16 => 6;
        serialize_u32: u32 => 7;
        serialize_u64: u64 => 8;
        serialize_i128: i128 => 9;
        serialize_u128: u128 => 10;
    }
    fn serialize_bool(self, v: bool) -> Result<(), Never> {
        self.tag(11);
        self.tag(u8::from(v));
        Ok(())
    }
    fn serialize_f32(self, v: f32) -> Result<(), Never> {
        self.tag(12);
        self.0.update(v.to_bits().to_le_bytes());
        Ok(())
    }
    fn serialize_f64(self, v: f64) -> Result<(), Never> {
        self.tag(13);
        self.0.update(v.to_bits().to_le_bytes());
        Ok(())
    }
    fn serialize_char(self, v: char) -> Result<(), Never> {
        self.serialize_u32(u32::from(v))
    }
    fn serialize_str(self, v: &str) -> Result<(), Never> {
        self.serialize_bytes(v.as_bytes())
    }
    fn serialize_bytes(self, v: &[u8]) -> Result<(), Never> {
        self.tag(14);
        self.len(v.len());
        self.0.update(v);
        Ok(())
    }
    fn serialize_none(self) -> Result<(), Never> {
        self.tag(15);
        Ok(())
    }
    fn serialize_some<T: ?Sized + Serialize>(self, value: &T) -> Result<(), Never> {
        self.tag(16);
        value.serialize(self)
    }
    fn serialize_unit(self) -> Result<(), Never> {
        self.tag(17);
        Ok(())
    }
    fn serialize_unit_struct(self, _: &'static str) -> Result<(), Never> {
        self.serialize_unit()
    }
    fn serialize_unit_variant(
        self,
        _: &'static str,
        index: u32,
        _: &'static str,
    ) -> Result<(), Never> {
        self.tag(18);
        self.0.update(index.to_le_bytes());
        Ok(())
    }
    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _: &'static str,
        value: &T,
    ) -> Result<(), Never> {
        value.serialize(self)
    }
    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _: &'static str,
        index: u32,
        _: &'static str,
        value: &T,
    ) -> Result<(), Never> {
        self.tag(19);
        self.0.update(index.to_le_bytes());
        value.serialize(self)
    }
    fn serialize_seq(self, len: Option<usize>) -> Result<Self, Never> {
        // Sequences without a known length are closed by `end`.
        self.tag(20);
        self.len(len.unwrap_or(usize::MAX));
        Ok(self)
    }
    fn serialize_tuple(self, len: usize) -> Result<Self, Never> {
        self.tag(21);
        self.len(len);
        Ok(self)
    }
    fn serialize_tuple_struct(self, _: &'static str, len: usize) -> Result<Self, Never> {
        self.serialize_tuple(len)
    }
    fn serialize_tuple_variant(
        self,
        _: &'static str,
        index: u32,
        _: &'static str,
        len: usize,
    ) -> Result<Self, Never> {
        self.tag(22);
        self.0.update(index.to_le_bytes());
        self.len(len);
        Ok(self)
    }
    fn serialize_map(self, len: Option<usize>) -> Result<Self, Never> {
        self.tag(23);
        self.len(len.unwrap_or(usize::MAX));
        Ok(self)
    }
    fn serialize_struct(self, _: &'static str, len: usize) -> Result<Self, Never> {
        self.serialize_tuple(len)
    }
    fn serialize_struct_variant(
        self,
        name: &'static str,
        index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Self, Never> {
        self.serialize_tuple_variant(name, index, variant, len)
    }
}

macro_rules! compound {
    ($($trait:ident { $($method:ident($($skip:ty),*);)* })*) => {
        $(impl ser::$trait for &mut Hasher {
            type Ok = ();
            type Error = Never;
            $(fn $method<T: ?Sized + Serialize>(&mut self, $(_: $skip,)* value: &T) -> Result<(), Never> {
                value.serialize(&mut **self)
            })*
            fn end(self) -> Result<(), Never> {
                self.tag(24);
                Ok(())
            }
        })*
    };
}

compound! {
    SerializeSeq { serialize_element(); }
    SerializeTuple { serialize_element(); }
    SerializeTupleStruct { serialize_field(); }
    SerializeTupleVariant { serialize_field(); }
    SerializeMap { serialize_key(); serialize_value(); }
    SerializeStruct { serialize_field(&'static str); }
    SerializeStructVariant { serialize_field(&'static str); }
}
