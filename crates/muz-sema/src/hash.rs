//! Span-stripped `SemanticHash`, layout fingerprints and stable structural `DefId`s.
//!
//! The semantic hash of a declaration is computed from its serialized syntax tree with
//! every `ByteSpan` left out, so it covers every field of the tree, including fields
//! added later, without a hand-written list. Editing comments, blank lines or indentation
//! above a declaration never changes its `DefId` or `SemanticHash`.
//!
//! The same walk yields two more things the query database needs:
//! - the identifiers the declaration reads (`ExprKind::Ident` roots), so a memoised result
//!   is keyed only on the environment entries it can look up;
//! - a layout fingerprint: the declaration's spans relative to its own start. Two copies
//!   with equal semantic hash and equal layout differ only by where they start, so any
//!   diagnostic span inside one maps exactly onto the other.

use muz_syntax::*;
use muz_types::{DefId, SemanticHash};
use serde::Serialize;
use serde::ser::{self, SerializeMap, SerializeSeq, SerializeStruct, SerializeStructVariant};
use serde::ser::{SerializeTuple, SerializeTupleStruct, SerializeTupleVariant};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::hash::{DefaultHasher, Hasher};

struct SemanticHasher {
    h: Sha256,
}

impl SemanticHasher {
    fn new(tag: &str) -> Self {
        let mut h = Sha256::new();
        h.update(tag.as_bytes());
        h.update([0]);
        Self { h }
    }

    fn str(&mut self, s: &str) {
        self.h.update((s.len() as u32).to_le_bytes());
        self.h.update(s.as_bytes());
    }

    fn u32(&mut self, v: u32) {
        self.h.update(v.to_le_bytes());
    }

    fn i64(&mut self, v: i64) {
        self.h.update(v.to_le_bytes());
    }

    fn finish_u64(self) -> u64 {
        let digest = self.h.finalize();
        u64::from_le_bytes(digest[..8].try_into().unwrap())
    }
}

/// Computes a stable structural `DefId` for a top-level declaration from its
/// file path, declaration kind, logical name, and occurrence index (no byte spans).
pub fn structural_def_id(file: &str, kind: &str, name: &str, occurrence: u32) -> DefId {
    let mut h = SemanticHasher::new("def_id");
    h.str(file);
    h.str(kind);
    h.str(name);
    h.u32(occurrence);
    DefId(h.finish_u64())
}

pub fn module_def_id(file: &str) -> DefId {
    let mut h = SemanticHasher::new("module_id");
    h.str(file);
    DefId(h.finish_u64())
}

/// Returns a deterministic `(kind_tag, logical_name)` pair for a top-level item.
pub fn item_identity(item: &Item) -> (&'static str, String) {
    match item {
        Item::Piece(d) => ("piece", d.name.name.clone()),
        Item::Use(d) => ("use", d.path.clone()),
        Item::Asset(d) => ("asset", d.name.name.clone()),
        Item::Let(d) => ("let", d.name.name.clone()),
        Item::Fn(d) => ("fn", d.name.name.clone()),
        Item::Pickup(_) => ("pickup", "pickup".to_owned()),
        Item::Tail(_) => ("tail", "tail".to_owned()),
        Item::Meter(_) => ("meter", "meter".to_owned()),
        Item::Tempo(_) => ("tempo", "tempo".to_owned()),
        Item::Key(_) => ("key", "key".to_owned()),
        Item::Form(_) => ("form", "form".to_owned()),
        Item::Harmony(d) => ("harmony", d.section.display_key()),
        Item::Patch(d) => ("patch", d.name.name.clone()),
        Item::Part(d) => {
            let key = match &d.section {
                Some(sec) => format!("{}@{}", d.name.name, sec.display_key()),
                None => d.name.name.clone(),
            };
            ("part", key)
        }
        Item::Override(d) => {
            let bars = d
                .bars
                .as_ref()
                .map(|b| format!("[{}..{}]", b.start_bar, b.end_bar))
                .unwrap_or_default();
            (
                "override",
                format!("{}/{}{}", d.section.display_key(), d.part.name, bars),
            )
        }
        Item::Track(d) => ("track", d.name.name.clone()),
        Item::Bus(d) => ("bus", d.name.name.clone()),
        Item::Automate(d) => {
            let p: Vec<&str> = d.target_path.iter().map(|i| i.name.as_str()).collect();
            let sec = d
                .section
                .as_ref()
                .map(SectionRef::display_key)
                .unwrap_or_else(|| "global".to_owned());
            ("automate", format!("{}@{sec}", p.join(".")))
        }
        Item::Mute(d) => {
            let ts: Vec<String> = d
                .targets
                .iter()
                .map(|p| {
                    p.iter()
                        .map(|i| i.name.as_str())
                        .collect::<Vec<_>>()
                        .join(".")
                })
                .collect();
            ("mute", ts.join(","))
        }
        Item::Check(d) => match &d.kind {
            CheckKind::Rules { target, .. } => ("check", target.name.clone()),
            CheckKind::Assert { .. } => ("check_assert", "assert".to_owned()),
        },
    }
}

/// Computes a strictly span-stripped `SemanticHash` for a single AST `Item`.
pub fn hash_item(item: &Item) -> SemanticHash {
    semantic_hash_of("item", item)
}

/// Combines per-item `SemanticHash`es into a module-level `SemanticHash`.
pub fn combine_hashes(hashes: &[SemanticHash]) -> SemanticHash {
    let mut h = SemanticHasher::new("module_hash");
    h.u32(hashes.len() as u32);
    for sh in hashes {
        h.i64(sh.0 as i64);
    }
    SemanticHash(h.finish_u64())
}

/// What one walk over a declaration yields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fingerprint {
    /// Span-free hash of every field.
    pub semantic_hash: SemanticHash,
    /// Every name read through `ExprKind::Ident`, the roots of dotted paths included.
    /// A superset of what evaluation can look up by name: parameters and locals that
    /// shadow a global are listed too.
    pub reads: BTreeSet<String>,
    /// Hash of every span relative to the anchor passed in (normally the declaration's
    /// own start).
    pub layout: u64,
}

/// Fingerprints a top-level item, its spans taken relative to its own start.
pub fn item_fingerprint(item: &Item) -> Fingerprint {
    fingerprint_of("item", item, item.span().start)
}

/// Span-free semantic hash of any syntax value (or any serializable value).
///
/// Panics when the `Serialize` impl of `value` itself fails, as it does for a path that
/// is not UTF-8: hash such a path as bytes.
pub fn semantic_hash_of<T: Serialize + ?Sized>(tag: &str, value: &T) -> SemanticHash {
    let mut w = Walker::new(tag, 0, false);
    // The walker has no failure path of its own.
    value
        .serialize(&mut w)
        .expect("semantic hashing cannot fail");
    w.finish().semantic_hash
}

/// Semantic hash, identifiers read and layout fingerprint (spans relative to `anchor`).
pub fn fingerprint_of<T: Serialize + ?Sized>(tag: &str, value: &T, anchor: u32) -> Fingerprint {
    let mut w = Walker::new(tag, anchor, true);
    value
        .serialize(&mut w)
        .expect("semantic hashing cannot fail");
    w.finish()
}

/// A `serde::Serializer` that hashes instead of encoding.
///
/// Every value is framed by a type tag, every variant by its index and every compound by
/// an end marker, so distinct trees of one type cannot produce one byte stream. Type and
/// field names are left out: the static type of the tree fixes them. Values inside a
/// `ByteSpan` struct go to the layout stream instead of the semantic one.
struct Walker {
    /// The semantic byte stream, hashed once at the end: the walk writes a few bytes at a
    /// time, and feeding those to a hasher one by one cost more than the walk itself.
    sem: Vec<u8>,
    /// Span offsets relative to the anchor, hashed once at the end.
    layout: Vec<u8>,
    anchor: i64,
    collect: bool,
    reads: BTreeSet<String>,
    /// Inside a `ByteSpan`.
    in_span: bool,
    /// The next string is the payload of `ExprKind::Ident`.
    ident_next: bool,
}

const END: u8 = 0xFE;

impl Walker {
    fn new(tag: &str, anchor: u32, collect: bool) -> Self {
        let mut sem = Vec::with_capacity(1024);
        sem.extend_from_slice(tag.as_bytes());
        sem.push(0);
        Self {
            sem,
            layout: Vec::with_capacity(256),
            anchor: i64::from(anchor),
            collect,
            reads: BTreeSet::new(),
            in_span: false,
            ident_next: false,
        }
    }

    fn finish(self) -> Fingerprint {
        // SipHash over the whole stream; the hash keys memo entries inside one process.
        let hash = |bytes: &[u8]| {
            let mut h = DefaultHasher::new();
            h.write(bytes);
            h.finish()
        };
        Fingerprint {
            semantic_hash: SemanticHash(hash(&self.sem)),
            reads: self.reads,
            layout: hash(&self.layout),
        }
    }

    fn tag(&mut self, t: u8) {
        self.sem.push(t);
    }

    fn name(&mut self, s: &str) {
        self.sem.extend_from_slice(&(s.len() as u32).to_le_bytes());
        self.sem.extend_from_slice(s.as_bytes());
    }

    fn int(&mut self, t: u8, v: i128) {
        if self.in_span {
            // Span offsets: only their position relative to the anchor matters.
            self.layout
                .extend_from_slice(&(v - i128::from(self.anchor)).to_le_bytes());
        } else if let Ok(v) = i64::try_from(v) {
            self.tag(t);
            self.sem.extend_from_slice(&v.to_le_bytes());
        } else {
            self.tag(t | 0x80);
            self.sem.extend_from_slice(&v.to_le_bytes());
        }
    }
}

#[derive(Debug)]
struct HashError(String);

impl std::fmt::Display for HashError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HashError {}

impl ser::Error for HashError {
    fn custom<T: std::fmt::Display>(msg: T) -> Self {
        Self(msg.to_string())
    }
}

type R = Result<(), HashError>;

impl ser::Serializer for &mut Walker {
    type Ok = ();
    type Error = HashError;
    type SerializeSeq = Self;
    type SerializeTuple = Self;
    type SerializeTupleStruct = Self;
    type SerializeTupleVariant = Self;
    type SerializeMap = Self;
    type SerializeStruct = Self;
    type SerializeStructVariant = Self;

    fn serialize_bool(self, v: bool) -> R {
        self.int(1, i128::from(v));
        Ok(())
    }
    fn serialize_i8(self, v: i8) -> R {
        self.int(2, i128::from(v));
        Ok(())
    }
    fn serialize_i16(self, v: i16) -> R {
        self.int(2, i128::from(v));
        Ok(())
    }
    fn serialize_i32(self, v: i32) -> R {
        self.int(2, i128::from(v));
        Ok(())
    }
    fn serialize_i64(self, v: i64) -> R {
        self.int(2, i128::from(v));
        Ok(())
    }
    fn serialize_i128(self, v: i128) -> R {
        self.int(2, v);
        Ok(())
    }
    fn serialize_u8(self, v: u8) -> R {
        self.int(2, i128::from(v));
        Ok(())
    }
    fn serialize_u16(self, v: u16) -> R {
        self.int(2, i128::from(v));
        Ok(())
    }
    fn serialize_u32(self, v: u32) -> R {
        self.int(2, i128::from(v));
        Ok(())
    }
    fn serialize_u64(self, v: u64) -> R {
        self.int(2, i128::from(v));
        Ok(())
    }
    fn serialize_u128(self, v: u128) -> R {
        self.tag(3);
        self.sem.extend_from_slice(&v.to_le_bytes());
        Ok(())
    }
    fn serialize_f32(self, v: f32) -> R {
        self.tag(4);
        self.sem.extend_from_slice(&v.to_bits().to_le_bytes());
        Ok(())
    }
    fn serialize_f64(self, v: f64) -> R {
        self.tag(5);
        self.sem.extend_from_slice(&v.to_bits().to_le_bytes());
        Ok(())
    }
    fn serialize_char(self, v: char) -> R {
        self.tag(6);
        self.sem.extend_from_slice(&u32::from(v).to_le_bytes());
        Ok(())
    }
    fn serialize_str(self, v: &str) -> R {
        if std::mem::take(&mut self.ident_next) && self.collect {
            self.reads.insert(v.to_owned());
        }
        self.tag(7);
        self.name(v);
        Ok(())
    }
    fn serialize_bytes(self, v: &[u8]) -> R {
        self.tag(8);
        self.sem.extend_from_slice(&(v.len() as u64).to_le_bytes());
        self.sem.extend_from_slice(v);
        Ok(())
    }
    fn serialize_none(self) -> R {
        self.tag(9);
        Ok(())
    }
    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> R {
        self.tag(10);
        value.serialize(self)
    }
    fn serialize_unit(self) -> R {
        self.tag(11);
        Ok(())
    }
    fn serialize_unit_struct(self, name: &'static str) -> R {
        self.tag(12);
        self.name(name);
        Ok(())
    }
    fn serialize_unit_variant(self, _name: &'static str, index: u32, _variant: &'static str) -> R {
        self.tag(13);
        self.sem.extend_from_slice(&index.to_le_bytes());
        Ok(())
    }
    fn serialize_newtype_struct<T: Serialize + ?Sized>(self, _name: &'static str, value: &T) -> R {
        self.tag(14);
        value.serialize(self)
    }
    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        name: &'static str,
        index: u32,
        variant: &'static str,
        value: &T,
    ) -> R {
        self.tag(15);
        self.sem.extend_from_slice(&index.to_le_bytes());
        self.ident_next = name == "ExprKind" && variant == "Ident";
        let r = value.serialize(&mut *self);
        self.ident_next = false;
        r
    }
    fn serialize_seq(self, _len: Option<usize>) -> Result<Self, HashError> {
        self.tag(16);
        Ok(self)
    }
    fn serialize_tuple(self, _len: usize) -> Result<Self, HashError> {
        self.tag(17);
        Ok(self)
    }
    fn serialize_tuple_struct(self, _name: &'static str, _len: usize) -> Result<Self, HashError> {
        self.tag(18);
        Ok(self)
    }
    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self, HashError> {
        self.tag(19);
        self.sem.extend_from_slice(&index.to_le_bytes());
        Ok(self)
    }
    fn serialize_map(self, _len: Option<usize>) -> Result<Self, HashError> {
        self.tag(20);
        Ok(self)
    }
    fn serialize_struct(self, name: &'static str, _len: usize) -> Result<Self, HashError> {
        if name == "ByteSpan" {
            self.in_span = true;
        } else {
            self.tag(21);
        }
        Ok(self)
    }
    fn serialize_struct_variant(
        self,
        _name: &'static str,
        index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self, HashError> {
        self.tag(22);
        self.sem.extend_from_slice(&index.to_le_bytes());
        Ok(self)
    }
}

impl SerializeSeq for &mut Walker {
    type Ok = ();
    type Error = HashError;
    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> R {
        value.serialize(&mut **self)
    }
    fn end(self) -> R {
        self.tag(END);
        Ok(())
    }
}

impl SerializeTuple for &mut Walker {
    type Ok = ();
    type Error = HashError;
    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> R {
        value.serialize(&mut **self)
    }
    fn end(self) -> R {
        self.tag(END);
        Ok(())
    }
}

impl SerializeTupleStruct for &mut Walker {
    type Ok = ();
    type Error = HashError;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> R {
        value.serialize(&mut **self)
    }
    fn end(self) -> R {
        self.tag(END);
        Ok(())
    }
}

impl SerializeTupleVariant for &mut Walker {
    type Ok = ();
    type Error = HashError;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> R {
        value.serialize(&mut **self)
    }
    fn end(self) -> R {
        self.tag(END);
        Ok(())
    }
}

impl SerializeMap for &mut Walker {
    type Ok = ();
    type Error = HashError;
    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> R {
        key.serialize(&mut **self)
    }
    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> R {
        value.serialize(&mut **self)
    }
    fn end(self) -> R {
        self.tag(END);
        Ok(())
    }
}

impl SerializeStruct for &mut Walker {
    type Ok = ();
    type Error = HashError;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, _key: &'static str, value: &T) -> R {
        value.serialize(&mut **self)
    }
    fn skip_field(&mut self, key: &'static str) -> R {
        if !self.in_span {
            self.tag(23);
            self.name(key);
        }
        Ok(())
    }
    fn end(self) -> R {
        if self.in_span {
            self.in_span = false;
        } else {
            self.tag(END);
        }
        Ok(())
    }
}

impl SerializeStructVariant for &mut Walker {
    type Ok = ();
    type Error = HashError;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, _key: &'static str, value: &T) -> R {
        value.serialize(&mut **self)
    }
    fn end(self) -> R {
        self.tag(END);
        Ok(())
    }
}
