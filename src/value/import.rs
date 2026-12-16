//! Iterative import of host values into a call's budget.
//!
//! Containers are copied with an explicit frame stack held in a [`Buffer`], so the frame
//! storage is charged to the importing call and released with every other partial result
//! when an import fails. Native recursion only remains for leaf kinds whose own import
//! routines recurse through environments, which are bounded separately by
//! `MAX_ENVIRONMENT_DEPTH`.

use super::{Bytes, Heap, Kind, Value, plain::Plain};
use crate::checked::Checked;
use crate::{
    CallContext, ErrorKind, Result,
    budget::{Buffer, CHUNK, MAX_VALUE_DEPTH},
    hash::Hash,
    memo::Memo,
    range::Range,
};

enum Frame<'a> {
    Array {
        source: &'a Heap<Value>,
        out: Buffer<Value>,
    },
    Hash {
        source: &'a Hash,
        out: Buffer<(Value, Value)>,
        key: Option<Value>,
    },
}

impl<'a> Frame<'a> {
    fn next_child(&self) -> Option<&'a Value> {
        match self {
            Self::Array { source, out } => source.get(out.data.len()),
            Self::Hash { source, out, key } => {
                let (k, v) = source.buffer.data.get(out.data.len())?;
                Some(if key.is_none() { k } else { v })
            }
        }
    }

    fn accept(&mut self, value: Value) {
        // Output capacity was reserved for every entry when the frame was opened.
        match self {
            Self::Array { out, .. } => out.data.push(value),
            Self::Hash { out, key, .. } => match key.take() {
                None => *key = Some(value),
                Some(k) => out.data.push((k, value)),
            },
        }
    }

    fn finish(self, ctx: &mut CallContext) -> Result<Value> {
        match self {
            Self::Array { out, .. } => Value::from_array(ctx, out),
            Self::Hash { source, out, .. } => {
                // Any hash exposes a stored callable to scripts by its key, as
                // an object does, so the key must spell a method; data keys may
                // hold anything.
                for (key, value) in &out.data {
                    if let (Kind::Host(_) | Kind::Function(_), Some(name)) =
                        (&value.0, key.as_bytes())
                    {
                        crate::capability::member_name(
                            &crate::compilation::Meter::new(ctx),
                            crate::syntax::HostName::METHOD,
                            name,
                            value,
                        )?;
                    }
                }
                let mut hash = Hash::from_entries(ctx, out)?;
                hash.set_object(source.is_object());
                hash.tag = source.tag;
                Value::from_hash(ctx, hash)
            }
        }
    }
}

/// The hash keys one import has copied, which the rest of it shares: the
/// records of a JSON-shaped document repeat the same few keys. Short keys
/// of small hashes are kept in a small table by a hash of their bytes, so
/// each lookup reads one slot, and a key another key displaced is simply
/// copied again.
struct Keys {
    slots: Buffer<Option<Value>>,
    /// How many records the import has started, up to two.
    records: u8,
}

impl Keys {
    /// Counts a record whose next key is its first when `first`, and reports
    /// whether the table is in use: from the second record on, when keys
    /// can repeat.
    #[inline(never)]
    fn records(&mut self, first: bool) -> bool {
        if first && self.records < 2 {
            self.records += 1;
        }
        self.records == 2
    }

    const SLOTS: usize = 64;
    const LENGTH: usize = 64;
    /// Hashes with fewer entries than this are records, whose keys the table
    /// shares; larger ones are dictionaries, whose keys it does not look up.
    const RECORD: usize = 16;

    fn new() -> Self {
        Self {
            slots: Buffer::empty(),
            records: 0,
        }
    }

    /// Imports the hash key `key`, sharing an equal key imported before.
    #[inline(never)]
    fn import(&mut self, ctx: &mut CallContext, key: &Value) -> Result<Value> {
        let Kind::Bytes(bytes) = &key.0 else {
            return ctx.import_scalar(key);
        };
        if bytes.is_inline() || ctx.owns(bytes.charge()) || bytes.data().len() > Self::LENGTH {
            return ctx.import_scalar(key);
        }
        let slot = crate::numeric::hash_word(
            bytes
                .data()
                .iter()
                .fold(0xcbf2_9ce4_8422_2325_u64, |hash, &byte| {
                    (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
                }),
        ) % Self::SLOTS;
        if let Some(Some(imported)) = self.slots.data.get(slot)
            && imported.as_bytes() == Some(bytes.data())
        {
            return Ok(imported.clone());
        }
        let imported = ctx.import_scalar(key)?;
        if self.slots.data.is_empty() {
            self.slots.ensure(ctx, Self::SLOTS)?;
            self.slots.data.resize(Self::SLOTS, None);
        }
        *self.slots.at_mut(slot)? = Some(imported.clone());
        Ok(imported)
    }
}

impl CallContext {
    pub(crate) fn import_value(&mut self, value: &Value, rooted: bool) -> Result<Value> {
        self.charge(1)?;
        if value.depth() > MAX_VALUE_DEPTH {
            return self.guard(ErrorKind::Recursion, "value nesting too deep");
        }
        let mut frames: Buffer<Frame> = Buffer::empty();
        let mut keys = Keys::new();
        // The borrowed input keeps every source address valid for this copy.
        let mut copies: Memo<_, Value> = Memo::new();
        let mut produced = self.open(value, rooted, &mut frames)?;
        while let Some(frame) = frames.data.last_mut() {
            if let Some(value) = produced.take() {
                frame.accept(value);
            }
            if let Frame::Array { source, out } = frame {
                let rest = source.tail(out.data.len())?;
                let scalars = Plain::prefix(rest, CHUNK)?;
                let count = scalars.len();
                if count > 0 {
                    self.charge_each(count as u64)?;
                    scalars.append(&mut out.data)?;
                    continue;
                }
            }
            // Records, unlike dictionaries, repeat their keys.
            let key = matches!(
                frame,
                Frame::Hash { key: None, source, out, .. }
                    if source.buffer.data.len() < Keys::RECORD && keys.records(out.data.is_empty())
            );
            match frame.next_child() {
                Some(child) => {
                    self.charge(1)?;
                    if key {
                        produced = Some(keys.import(self, child)?);
                    } else if let Some(copy) =
                        child.shared_container(1).and_then(|id| copies.get(id))
                    {
                        produced = Some(copy.clone());
                    } else {
                        produced = self.open(child, rooted, &mut frames)?;
                    }
                }
                None => {
                    let frame = frames
                        .data
                        .pop()
                        .ok_or(crate::checked::violation("import frame expected"))?;
                    let copy = frame.finish(self)?;
                    // The parent still points at this child until accept().
                    // The root itself cannot recur in its own descendants.
                    if let Some(source) = frames.data.last().and_then(Frame::next_child)
                        && let Some(id) = source.shared_container(1)
                    {
                        copies.insert(self, id, copy.clone())?;
                    }
                    produced = Some(copy);
                }
            }
        }
        match produced {
            Some(value) => Ok(value),
            None => Err(crate::checked::internal(
                "import ended without a root value",
            )),
        }
    }

    /// Imports a leaf, shares a container already charged to this call, or opens a frame.
    fn open<'a>(
        &mut self,
        value: &'a Value,
        rooted: bool,
        frames: &mut Buffer<Frame<'a>>,
    ) -> Result<Option<Value>> {
        // A rooted copy must rebind environments and instances even inside
        // containers owned by this call. Immutable subtrees can share storage.
        let can_share =
            || !rooted || (value.summary().immutable() && value.depth() <= self.depth_limit());
        match &value.0 {
            Kind::Array(heap) => {
                if heap.owned_by(self) && can_share() {
                    return Ok(Some(value.clone()));
                }
                let out = Buffer::with_capacity(self, heap.len())?;
                frames.push(self, Frame::Array { source: heap, out })?;
                Ok(None)
            }
            Kind::Hash(hash) => {
                if hash.buffer.owned_by(self) && can_share() {
                    return Ok(Some(value.clone()));
                }
                let out = Buffer::with_capacity(self, hash.buffer.data.len())?;
                frames.push(
                    self,
                    Frame::Hash {
                        source: hash,
                        out,
                        key: None,
                    },
                )?;
                Ok(None)
            }
            _ => self.import_scalar(value).map(Some),
        }
    }

    // Both the frame opener and the record key table import scalars; kept
    // inline in each, since an outlined call made every dictionary entry's
    // import slower.
    #[inline(always)]
    fn import_scalar(&mut self, value: &Value) -> Result<Value> {
        match &value.0 {
            Kind::Host(method) => Ok(Value(Kind::Host(crate::capability::BoundMethod::import(
                self, method,
            )?))),
            Kind::Instance(instance) => crate::objects::import(self, instance)
                .map(|instance| Value(Kind::Instance(instance))),
            Kind::Function(function) => Ok(Value(Kind::Function(
                crate::exports::Function::import(self, function)?,
            ))),
            Kind::Namespace(namespace) => Ok(Value(Kind::Namespace(
                crate::namespace::Namespace::import(self, namespace)?,
            ))),
            Kind::Offset(offset) => Ok(Value(Kind::Offset(crate::regex::matches::Offset::import(
                self, offset,
            )?))),
            Kind::Regex(regex) => Ok(Value(Kind::Regex(crate::regex::value::Regex::import(
                self, regex,
            )?))),
            Kind::Shape(shape) => Ok(Value(Kind::Shape(crate::shapes::Shape::import(
                self, shape,
            )?))),
            Kind::Enum(e) => Ok(Value(Kind::Enum(crate::enums::Enumeration::import(
                self, e,
            )?))),
            Kind::EnumMember(m) => Ok(Value(Kind::EnumMember(crate::enums::Member::import(
                self, m,
            )?))),
            Kind::Zoned(time) => Ok(Value(Kind::Zoned(crate::time::Zoned::import(self, time)?))),
            Kind::Big(n) => Ok(Value(Kind::Big(crate::integer::Big::import(self, n)?))),
            Kind::Range(r) => Ok(Value(Kind::Range(Range::import(self, r)?))),
            Kind::Bytes(h) | Kind::Symbol(h) => {
                let bytes = Bytes::import(self, h)?;
                Ok(Value(if matches!(value.0, Kind::Symbol(_)) {
                    Kind::Symbol(bytes)
                } else {
                    Kind::Bytes(bytes)
                }))
            }
            Kind::Array(_) | Kind::Hash(_) => Err(crate::checked::internal(
                "scalar import received a container",
            )),
            _ => Ok(value.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CallOptions, Capability, Engine, HostMethod};
    use std::sync::Arc;

    fn object_data_keys() -> Value {
        let mut value = Value::object(vec![
            (b"bad??".to_vec(), Value::int(3)),
            (vec![0xff], Value::int(4)),
        ]);
        let Kind::Hash(hash) = &mut value.0 else {
            panic!("unexpected test fixture")
        };
        // Indexing now rejects integer keys before they reach import, but importing
        // an existing object must preserve its data independently of name validation.
        Arc::get_mut(hash)
            .unwrap()
            .buffer
            .data
            .push((Value::int(1), Value::int(2)));
        value
    }

    #[test]
    fn object_data_keys_survive_host_returns_and_reimport() {
        let mut engine = Engine::new();
        engine.declare_global("cap", "hash<string, any>").unwrap();
        engine.register_method(
            "echo",
            HostMethod::new("echo", |_, args, _| Ok(args[0].clone())),
        );
        engine.register_method(
            "make",
            HostMethod::new("make", |_, _, _| Ok(object_data_keys())),
        );
        engine
            .set_module_sources(
                [(
                    "pass.vibe".into(),
                    "def pass(value: any) -> any; value; end".into(),
                )]
                .into(),
            )
            .unwrap();
        let nested = Value::object(vec![(b"object".to_vec(), object_data_keys())]);
        let mut value = Value::nil();
        for source in [
            "require('pass').pass(echo(cap.fetch('object')))",
            "require('pass').pass(make())",
        ] {
            value = engine
                .compile(source)
                .unwrap()
                .run(CallOptions {
                    globals: [("cap".into(), nested.clone())].into(),
                    ..CallOptions::default()
                })
                .unwrap()
                .value;
            assert_object_data_keys(&value);
        }

        let template = Capability::from_value("cap", value.clone());
        let factory_value = value.clone();
        let factory = Capability::new("cap", move |_| Ok(factory_value.clone()));
        for capability in [template, factory] {
            let mut engine = Engine::new();
            engine.declare_capability(&capability).unwrap();
            let result = engine
                .compile("cap")
                .unwrap()
                .run(CallOptions {
                    capabilities: vec![capability],
                    ..CallOptions::default()
                })
                .unwrap();
            assert_object_data_keys(&result.value);
        }
        let mut engine = Engine::new();
        engine.declare_global("cap", "").unwrap();
        let result = engine
            .compile("cap")
            .unwrap()
            .run(CallOptions {
                globals: [("cap".into(), value)].into(),
                ..CallOptions::default()
            })
            .unwrap();
        assert_object_data_keys(&result.value);
    }

    fn assert_object_data_keys(value: &Value) {
        let entries = value.as_hash().unwrap();
        assert_eq!(entries.len(), 3);
        for (key, value) in entries {
            let expected = if key.as_int() == Some(1) {
                2
            } else if key.as_bytes() == Some(b"bad??") {
                3
            } else {
                assert_eq!(key.as_bytes(), Some([0xff].as_slice()));
                4
            };
            assert_eq!(value.as_int(), Some(expected));
        }
    }

    #[test]
    fn capability_publication_preserves_object_data_keys() {
        let publish = HostMethod::new_with_block("host.publish", |call, args, _| {
            call.set_receiver_field(b"bad??", &args[0])?;
            Ok(Value::nil())
        });
        let read = HostMethod::new_with_block("host.read", |call, _, _| {
            Ok(call
                .receiver()?
                .unwrap()
                .as_hash()
                .unwrap()
                .iter()
                .find(|(key, _)| key.as_bytes() == Some(b"bad??"))
                .unwrap()
                .1
                .clone())
        });
        let host = Capability::from_value(
            "host",
            Value::object(vec![
                (b"publish".to_vec(), publish.value()),
                (b"read".to_vec(), read.value()),
            ]),
        );
        let mut engine = Engine::new();
        engine.declare_capability(&host).unwrap();
        engine.declare_global("object", "").unwrap();
        let result = engine
            .compile("host.publish(object); host.read()")
            .unwrap()
            .run(CallOptions {
                capabilities: vec![host],
                globals: [("object".into(), object_data_keys())].into(),
                ..CallOptions::default()
            })
            .unwrap();
        assert_object_data_keys(&result.value);
    }
}
