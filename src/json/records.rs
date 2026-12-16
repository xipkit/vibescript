use crate::checked::{Access, Checked, violation};
use crate::{
    CallContext, Result, Value,
    records::Fields,
    types::{Type, TypeKind},
};

struct Record<'a> {
    ty: &'a Type,
    first: usize,
    fields: Fields,
}

const FIELD_CHUNK: usize = 8;

#[derive(Clone, Copy)]
struct Child<'a> {
    parent: &'a Type,
    name: &'a [u8],
    ty: &'a Type,
    ready: bool,
}

/// Schema cursors follow normalization's depth guard; ambiguous types keep
/// the ordinary parser and its late normalization. Cursors never change the
/// order in which fields are inserted into the resulting ordinary hashes.
pub(super) struct Records<'a> {
    path: [Option<&'a Type>; 64],
    ready: [bool; 64],
    children: [Option<Child<'a>>; 4],
    names: u64,
    records: [Option<Record<'a>>; 16],
    #[cfg(test)]
    pub discard_calls: usize,
    #[cfg(test)]
    pub discard_iterations: usize,
}

impl Default for Records<'_> {
    fn default() -> Self {
        Self {
            path: [None; 64],
            ready: [true; 64],
            children: [None; 4],
            names: 0,
            records: [const { None }; 16],
            #[cfg(test)]
            discard_calls: 0,
            #[cfg(test)]
            discard_iterations: 0,
        }
    }
}

impl<'a> Records<'a> {
    /// Selects the declared type of a container at its source position.
    #[inline]
    pub fn start(
        &mut self,
        root: Option<&'a Type>,
        depth: usize,
        key: Option<&[u8]>,
        index: usize,
    ) {
        if depth >= self.path.len() {
            return;
        }
        if depth == 0 {
            if let Some(path) = self.path.get_mut(depth) {
                *path = root;
            }
            if let Some(ready) = self.ready.get_mut(depth) {
                *ready = true;
            }
            return;
        }
        let mut child = None;
        let ty = self
            .path
            .get(depth - 1)
            .copied()
            .flatten()
            .and_then(|parent| match &parent.kind {
                TypeKind::Array(element) if key.is_none() => element.as_deref(),
                TypeKind::Tuple(elements) if key.is_none() => elements.get(index),
                TypeKind::Hash(Some(pair)) if key.is_some() => Some(&pair.1),
                TypeKind::Shape(fields, _) => {
                    let key = key?;
                    let slot =
                        (usize::from(key.first().copied().unwrap_or_default()) ^ key.len()) & 3;
                    if let Some(cached) =
                        self.children.get(slot).copied().flatten().filter(|cached| {
                            std::ptr::eq(cached.parent, parent) && cached.name == key
                        })
                    {
                        child = Some((slot, cached));
                        return Some(cached.ty);
                    }
                    let index = fields
                        .binary_search_by(|field| field.name.as_slice().cmp(key))
                        .ok()?;
                    let field = fields.get(index)?;
                    child = Some((
                        slot,
                        Child {
                            parent,
                            name: &field.name,
                            ty: &field.ty,
                            ready: false,
                        },
                    ));
                    Some(&field.ty)
                }
                _ => None,
            });
        if match (self.path.get(depth).copied().flatten(), ty) {
            (Some(old), Some(new)) => std::ptr::eq(old, new),
            (None, None) => true,
            _ => false,
        } {
            return;
        }
        if let Some(path) = self.path.get_mut(depth) {
            *path = ty;
        }
        let ready = child.is_some_and(|(_, cached)| cached.ready)
            || ty.is_none_or(|ty| !matches!(ty.kind, TypeKind::Shape(..)) || self.complete(ty));
        if let Some(slot) = self.ready.get_mut(depth) {
            *slot = ready;
        }
        if let Some((slot, mut cached)) = child {
            cached.ready = ready;
            if let Some(child) = self.children.get_mut(slot) {
                *child = Some(cached);
            }
        }
    }

    /// Whether cache hits already refer to imported names of this shape.
    pub fn ready(&self, depth: usize) -> bool {
        self.ready.get(depth).copied().unwrap_or(true)
    }

    fn entries(&self) -> impl Iterator<Item = &Record<'a>> {
        self.records.iter().map_while(Option::as_ref)
    }

    fn complete(&self, ty: &Type) -> bool {
        let TypeKind::Shape(fields, _) = &ty.kind else {
            return true;
        };
        self.entries()
            .filter(|record| std::ptr::eq(record.ty, ty) && record.fields.complete())
            .map(|record| record.fields.len())
            .sum::<usize>()
            == fields.len()
    }

    /// The exact declared count for a required, closed shape.
    pub fn capacity(&self, depth: usize) -> Option<usize> {
        let ty = self.path.get(depth).copied().flatten()?;
        match &ty.kind {
            TypeKind::Shape(fields, false) if !fields.iter().any(|field| field.optional) => {
                Some(fields.len())
            }
            _ => None,
        }
    }

    /// Locates a declared name, creating its shape's lazy table on first use.
    pub fn slot(
        &mut self,
        ctx: &mut CallContext,
        depth: usize,
        name: &[u8],
    ) -> Result<Option<(usize, usize)>> {
        // The root is built only once. Its ordinary keys already provide all
        // required ownership; a sharing table there could never be reused.
        if depth == 0 {
            return Ok(None);
        }
        let Some(ty) = self.path.get(depth).copied().flatten() else {
            return Ok(None);
        };
        let TypeKind::Shape(fields, _) = &ty.kind else {
            return Ok(None);
        };
        let Ok(field) = fields.binary_search_by(|field| field.name.as_slice().cmp(name)) else {
            return Ok(None);
        };
        let first = field / FIELD_CHUNK * FIELD_CHUNK;
        for (index, record) in self.records.iter_mut().enumerate() {
            if let Some(record) = record {
                if std::ptr::eq(record.ty, ty) && record.first == first {
                    return Ok(Some((index, field - first)));
                }
            } else {
                *record = Some(Record {
                    ty,
                    first,
                    fields: Fields::lazy(ctx, (fields.len() - first).min(FIELD_CHUNK))?,
                });
                return Ok(Some((index, field - first)));
            }
        }
        // Sharing is an optimization: never allocate a table just to remember
        // names the output already owns. The ordinary key cache handles overflow.
        Ok(None)
    }

    /// Returns a previously imported name.
    pub fn get(&self, slot: (usize, usize)) -> Option<&Value> {
        let record = self.records.get(slot.0)?.as_ref()?;
        record.fields.get(slot.1)
    }

    /// Finds a name already imported through another shape.
    pub fn shared(&self, name: &[u8], checked: Option<usize>) -> Option<&Value> {
        if self.names & name_bit(name) == 0 {
            return None;
        }
        self.entries().enumerate().find_map(|(slot, record)| {
            if checked == Some(slot) {
                return None;
            }
            let TypeKind::Shape(fields, _) = &record.ty.kind else {
                return None;
            };
            let index = fields
                .binary_search_by(|field| field.name.as_slice().cmp(name))
                .ok()?;
            let local = index.checked_sub(record.first)?;
            (local < record.fields.len())
                .then(|| record.fields.get(local))
                .flatten()
        })
    }

    /// Shares the builder's already charged key at its declared slot.
    pub fn remember(&mut self, depth: usize, slot: (usize, usize), key: &Value) -> Access<()> {
        self.names |= name_bit(
            key.as_bytes()
                .ok_or(violation("record key must be bytes"))?,
        );
        let record = self
            .records
            .at_mut(slot.0)?
            .as_mut()
            .ok_or(violation("record sharing slot must be initialized"))?;
        record.fields.remember(slot.1, key)?;
        let ty = record.ty;
        let complete = self.complete(ty);
        *self.ready.at_mut(depth)? = complete;
        Ok(())
    }

    fn field_at(&self, index: usize) -> Option<&Value> {
        self.records
            .get(index / FIELD_CHUNK)?
            .as_ref()?
            .fields
            .get(index % FIELD_CHUNK)
    }

    /// Releases names from discarded subtrees while preserving surviving sharing.
    #[cold]
    pub fn discard_unused(
        &mut self,
        ctx: &mut CallContext,
        keys: Option<&[[Value; 2]; 32]>,
    ) -> Result<()> {
        use crate::value::Kind;

        #[cfg(test)]
        {
            self.discard_calls += 1;
        }

        if self.names == 0 {
            return Ok(());
        }

        // All values are still private to this parser. Count its bounded cache
        // references before releasing any, so names shared across shapes are
        // removed together only when no output container owns them.
        #[derive(Clone, Copy)]
        struct Slot {
            ptr: usize,
            len: usize,
            index: usize,
            count: usize,
            cached: usize,
        }
        let mut slots = [Slot {
            ptr: 0,
            len: 0,
            index: 0,
            count: 0,
            cached: 0,
        }; 128];
        let mut len = 0usize;
        #[cfg(test)]
        let mut iterations = 0usize;
        for (slot, record) in self.entries().enumerate() {
            for field in 0..record.fields.len() {
                ctx.charge(1)?;
                #[cfg(test)]
                {
                    iterations += 1;
                }
                let Some(Value(Kind::Bytes(name))) = record.fields.get(field) else {
                    continue;
                };
                let Some(count) = name.strong_count() else {
                    continue;
                };
                let bytes = name.data();
                let cached = if bytes.len() <= 64 {
                    keys.and_then(|keys| keys.get(super::parser::cache_slot(bytes)))
                        .into_iter()
                        .flatten()
                        .filter(|value| {
                            matches!(&value.0, Kind::Bytes(other) if name.same_storage(other))
                        })
                        .count()
                } else {
                    0
                };
                if let Some(entry) = slots.get_mut(len) {
                    *entry = Slot {
                        ptr: bytes.as_ptr().addr(),
                        len: bytes.len(),
                        index: slot * FIELD_CHUNK + field,
                        count,
                        cached,
                    };
                    len += 1;
                }
            }
        }
        let populated = slots.span_mut(0, len)?;
        populated.sort_unstable_by_key(|entry| (entry.ptr, entry.len));
        let mut discard = [false; 128];
        let mut i = 0;
        while i < populated.len() {
            let first = *populated.at(i)?;
            let key = (first.ptr, first.len);
            let mut end = i + 1;
            while end < populated.len() && (populated.at(end)?.ptr, populated.at(end)?.len) == key {
                end += 1;
            }
            if end - i == 1 {
                if first.count == 1 + first.cached
                    && let Some(flag) = discard.get_mut(first.index)
                {
                    *flag = true;
                }
            } else {
                let all_same = self.field_at(first.index).is_some_and(|first_value| {
                    let Value(Kind::Bytes(name_a)) = first_value else {
                        return false;
                    };
                    populated
                        .get(i + 1..end)
                        .unwrap_or_default()
                        .iter()
                        .all(|other| {
                            #[cfg(test)]
                            {
                                iterations += 1;
                            }
                            matches!(
                                self.field_at(other.index),
                                Some(Value(Kind::Bytes(name_b))) if name_a.same_storage(name_b)
                            )
                        })
                });
                if all_same {
                    let fields = end - i;
                    for entry in populated.span(i, end)? {
                        if entry.count == fields + entry.cached
                            && let Some(flag) = discard.get_mut(entry.index)
                        {
                            *flag = true;
                        }
                    }
                } else {
                    for a in i..end {
                        let entry = *populated.at(a)?;
                        let Some(Value(Kind::Bytes(name_a))) = self.field_at(entry.index) else {
                            continue;
                        };
                        let mut fields = 0usize;
                        for b in i..end {
                            ctx.charge(1)?;
                            #[cfg(test)]
                            {
                                iterations += 1;
                            }
                            if let Some(Value(Kind::Bytes(name_b))) =
                                self.field_at(populated.at(b)?.index)
                                && name_a.same_storage(name_b)
                            {
                                fields += 1;
                            }
                        }
                        if entry.count == fields + entry.cached
                            && let Some(flag) = discard.get_mut(entry.index)
                        {
                            *flag = true;
                        }
                    }
                }
            }
            i = end;
        }
        let mut names = 0u64;
        for (slot, record) in self
            .records
            .iter_mut()
            .map_while(Option::as_mut)
            .enumerate()
        {
            for field in 0..record.fields.len() {
                if discard
                    .get(slot * FIELD_CHUNK + field)
                    .copied()
                    .unwrap_or(false)
                {
                    record.fields.forget(field);
                } else if let Some(bytes) = record.fields.get(field).and_then(Value::as_bytes) {
                    names |= name_bit(bytes);
                }
            }
        }
        self.names = names;
        self.ready.fill(false);
        self.children.fill(None);
        #[cfg(test)]
        {
            self.discard_iterations += iterations;
        }
        Ok(())
    }

    /// Releases all names before allocating a failed document's diagnostic.
    pub fn clear(&mut self) {
        self.records.fill_with(|| None);
    }
}

fn name_bit(name: &[u8]) -> u64 {
    let first = usize::from(name.first().copied().unwrap_or_default());
    let last = usize::from(name.last().copied().unwrap_or_default());
    1 << ((first + (name.len() & 63) * 13 + last * 7) & 63)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CallOptions, types::Field, value::Kind};

    #[test]
    fn missing_sharing_slots_are_absent_and_cannot_be_remembered() {
        let mut records = Records::default();
        for slot in [(0, 0), (16, 0), (usize::MAX, usize::MAX)] {
            assert!(records.get(slot).is_none());
            let error = crate::Error::from(
                records
                    .remember(0, slot, &Value::bytes(b"name"))
                    .unwrap_err(),
            );
            assert_eq!(error.kind, crate::ErrorKind::Internal);
        }
    }

    fn padded(input: impl AsRef<[u8]>) -> Vec<u8> {
        let mut input = input.as_ref().to_vec();
        input.resize(
            input.len().max(super::super::parser::RECORD_MIN_BYTES),
            b' ',
        );
        input
    }

    fn shape(names: &[&str], open: bool) -> Type {
        Type {
            name: String::new(),
            nullable: false,
            kind: TypeKind::Shape(
                names
                    .iter()
                    .map(|name| Field {
                        name: name.as_bytes().to_vec(),
                        ty: Type::named("any".into()),
                        optional: false,
                    })
                    .collect(),
                open,
            ),
        }
    }

    #[test]
    fn discarded_records_release_long_names_before_the_next_allocation() {
        for array in [false, true] {
            let names: Vec<_> = (0..9)
                .map(|i| format!("f_{i}_{}", "x".repeat(72)))
                .collect();
            let names: Vec<_> = names.iter().map(String::as_str).collect();
            let mut ty = shape(&["padding", "rows"], false);
            let TypeKind::Shape(fields, _) = &mut ty.kind else {
                panic!("unexpected test fixture")
            };
            let row = shape(&names, false);
            fields[1].ty = if array {
                Type {
                    name: "array".into(),
                    nullable: false,
                    kind: TypeKind::Array(Some(Box::new(row))),
                }
            } else {
                row
            };
            let row = format!(
                "{{{}}}",
                names
                    .iter()
                    .map(|name| format!("\"{name}\":1"))
                    .collect::<Vec<_>>()
                    .join(",")
            );
            let (rows, empty) = if array {
                (format!("[{row}]"), "[]")
            } else {
                (row, "{}")
            };
            let input = format!(
                r#"{{"rows":{rows},"rows":{empty},"padding":"{}"}}"#,
                "x".repeat(8192)
            );
            let mut ordinary = CallContext::new(CallOptions::default());
            let expected = crate::json::parse(&mut ordinary, input.as_bytes()).unwrap();
            let before = ordinary.stats();
            for memory in [None, Some(before.peak_memory_bytes)] {
                let mut ctx = CallContext::new(CallOptions {
                    limits: crate::Limits {
                        memory_bytes: memory,
                        ..crate::Limits::default()
                    },
                    ..CallOptions::default()
                });
                let (value, calls, iterations) = crate::json::parse_typed_counts(
                    &mut ctx,
                    input.as_bytes(),
                    "JSON.parse_as",
                    &ty,
                )
                .unwrap();
                assert_eq!(calls, 1);
                assert_eq!(iterations, names.len());
                // Overwriting a container runs discard_unused, which charges one
                // step per inspected field table slot.
                assert_eq!(ctx.stats().steps, before.steps + names.len() as u64);
                assert!(ctx.stats().peak_memory_bytes <= before.peak_memory_bytes);
                let mut encoder = CallContext::new(CallOptions::default());
                assert_eq!(
                    crate::json::stringify(&mut encoder, &value)
                        .unwrap()
                        .as_bytes(),
                    crate::json::stringify(&mut encoder, &expected)
                        .unwrap()
                        .as_bytes()
                );
                drop(value);
                assert_eq!(ctx.stats().retained_memory_bytes, 0);
            }
        }
    }

    #[test]
    fn duplicate_fields_preserve_names_owned_by_surviving_records() {
        let name = format!("field_{}", "x".repeat(72));
        let ty = Type {
            name: "array".into(),
            nullable: false,
            kind: TypeKind::Array(Some(Box::new(shape(&[&name], false)))),
        };
        let input = padded(format!(r#"[{{"{name}":1,"{name}":2}},{{"{name}":3}}]"#));
        let mut ctx = CallContext::new(CallOptions::default());
        let (value, _) =
            crate::json::parse_typed(&mut ctx, &input, "JSON.parse_as", Some(&ty)).unwrap();
        let rows = value.as_array().unwrap();
        assert!(std::ptr::eq(
            rows[0].as_hash().unwrap()[0].0.as_bytes().unwrap(),
            rows[1].as_hash().unwrap()[0].0.as_bytes().unwrap()
        ));
    }

    #[test]
    fn failed_records_release_names_before_formatting_a_long_diagnostic() {
        let name = format!("field_{}", "x".repeat(72));
        let ty = Type {
            name: "array".into(),
            nullable: false,
            kind: TypeKind::Array(Some(Box::new(shape(&[&name], false)))),
        };
        let input = format!(r#"[{{"{name}":1}},{}e9999]"#, "9".repeat(8192));
        let mut ordinary = CallContext::new(CallOptions::default());
        let expected =
            crate::json::parse_typed(&mut ordinary, input.as_bytes(), "JSON.parse_as", None)
                .unwrap_err();
        let before = ordinary.stats();
        for memory in before.peak_memory_bytes.saturating_sub(2)..=before.peak_memory_bytes + 2 {
            let run = |ty| {
                let mut ctx = CallContext::new(CallOptions {
                    limits: crate::Limits {
                        memory_bytes: Some(memory),
                        ..crate::Limits::default()
                    },
                    ..CallOptions::default()
                });
                let error =
                    crate::json::parse_typed(&mut ctx, input.as_bytes(), "JSON.parse_as", ty)
                        .unwrap_err();
                (error, ctx.stats())
            };
            let (untyped, untyped_stats) = run(None);
            let (typed, typed_stats) = run(Some(&ty));
            assert_eq!(typed.kind, untyped.kind);
            assert_eq!(typed.message, untyped.message);
            assert_eq!(typed_stats.steps, untyped_stats.steps);
            assert!(typed_stats.peak_memory_bytes <= untyped_stats.peak_memory_bytes);
            if memory >= before.peak_memory_bytes {
                assert_eq!(typed.kind, expected.kind);
                assert_eq!(typed.message, expected.message);
            }
        }
    }

    #[test]
    fn field_tables_stop_at_128_names_without_tracked_allocations() {
        let names: Vec<_> = (0..257).map(|i| format!("field_{i:03}")).collect();
        let names: Vec<_> = names.iter().map(String::as_str).collect();
        let ty = Type {
            name: "array".into(),
            nullable: false,
            kind: TypeKind::Array(Some(Box::new(shape(&names, false)))),
        };
        let mut ctx = CallContext::new(CallOptions::default());
        let mut records = Records::default();
        records.start(Some(&ty), 0, None, 0);
        records.start(Some(&ty), 1, None, 0);
        for (index, name) in names.iter().enumerate() {
            let before = ctx.stats();
            let slot = records.slot(&mut ctx, 1, name.as_bytes()).unwrap();
            let after = ctx.stats();
            assert_eq!(before.steps, after.steps);
            assert_eq!(before.peak_memory_bytes, after.peak_memory_bytes);
            assert_eq!(before.retained_memory_bytes, after.retained_memory_bytes);
            assert_eq!(slot.is_some(), index < 128);
            if let Some(slot) = slot {
                let key = ctx.bytes(name.as_bytes()).unwrap();
                records.remember(1, slot, &key).unwrap();
                assert_eq!(records.get(slot).unwrap().as_bytes(), key.as_bytes());
            }
        }
        drop(records);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn child_type_cache_distinguishes_the_same_name_in_different_shapes() {
        let nested = |names: &[&str]| Type {
            name: String::new(),
            nullable: false,
            kind: TypeKind::Shape(
                vec![crate::types::Field {
                    name: b"items".to_vec(),
                    ty: Type {
                        name: "array".into(),
                        nullable: false,
                        kind: TypeKind::Array(Some(Box::new(shape(names, false)))),
                    },
                    optional: false,
                }],
                false,
            ),
        };
        let ty = Type {
            name: String::new(),
            nullable: false,
            kind: TypeKind::Tuple(vec![nested(&["a"]), nested(&["b", "c"])]),
        };
        let input =
            padded(br#"[{"items":[{"a":1},{"a":2}]},{"items":[{"b":3,"c":4},{"c":5,"b":6}]}]"#);
        let mut ctx = CallContext::new(CallOptions::default());
        let (value, _) =
            crate::json::parse_typed(&mut ctx, &input, "JSON.parse_as", Some(&ty)).unwrap();
        for (index, parent) in value.as_array().unwrap().iter().enumerate() {
            for record in parent.as_hash().unwrap()[0].1.as_array().unwrap() {
                let Kind::Hash(hash) = &record.0 else {
                    panic!("ordinary hash")
                };
                assert_eq!(hash.buffer.data.capacity(), index + 1);
            }
        }
        drop(value);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn escaped_names_adopt_keys_cached_through_open_shape_extras() {
        let mut record = shape(&["identifier_field"], true);
        let TypeKind::Shape(fields, _) = &mut record.kind else {
            panic!("unexpected test fixture")
        };
        fields[0].optional = true;
        let ty = Type {
            name: "array".into(),
            nullable: false,
            kind: TypeKind::Array(Some(Box::new(record))),
        };
        let input = format!(
            r#"[{{"x":{{"identifier_field":0}}}},{{"\u0069dentifier_field":1}},{{"identifier_field":2}}]{}"#,
            " ".repeat(super::super::parser::RECORD_MIN_BYTES)
        );
        let mut ctx = CallContext::new(CallOptions::default());
        let (value, _) =
            crate::json::parse_typed(&mut ctx, input.as_bytes(), "JSON.parse_as", Some(&ty))
                .unwrap();
        let rows = value.as_array().unwrap();
        let keys = [
            &rows[0].as_hash().unwrap()[0].1.as_hash().unwrap()[0].0,
            &rows[1].as_hash().unwrap()[0].0,
            &rows[2].as_hash().unwrap()[0].0,
        ];
        for key in keys {
            assert!(std::ptr::eq(
                key.as_bytes().unwrap(),
                keys[0].as_bytes().unwrap()
            ));
        }
    }

    #[test]
    fn more_than_sixteen_shapes_fall_back_to_shared_cached_keys() {
        let types = (0..20)
            .map(|_| Type {
                name: "array".into(),
                nullable: false,
                kind: TypeKind::Array(Some(Box::new(shape(&["identifier_field"], false)))),
            })
            .collect();
        let ty = Type {
            name: String::new(),
            nullable: false,
            kind: TypeKind::Tuple(types),
        };
        let input = padded(format!(
            "[{}]",
            [r#"[{"identifier_field":1},{"identifier_field":2}]"#; 20].join(",")
        ));
        let mut ctx = CallContext::new(CallOptions::default());
        let (value, _) =
            crate::json::parse_typed(&mut ctx, &input, "JSON.parse_as", Some(&ty)).unwrap();
        let mut first = None;
        for array in value.as_array().unwrap() {
            for row in array.as_array().unwrap() {
                let key = row.as_hash().unwrap()[0].0.as_bytes().unwrap();
                assert!(std::ptr::eq(*first.get_or_insert(key), key));
            }
        }
        drop(value);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn wide_shapes_share_names_across_field_tables_and_key_cache_evictions() {
        for count in [8, 9, 16, 17, 65] {
            let names: Vec<_> = (0..count)
                .map(|index| format!("long_field_name_{index:03}"))
                .collect();
            let names: Vec<_> = names.iter().map(String::as_str).collect();
            let ty = Type {
                name: "array".into(),
                nullable: false,
                kind: TypeKind::Array(Some(Box::new(shape(&names, false)))),
            };
            let fields: Vec<_> = names
                .iter()
                .enumerate()
                .map(|(index, name)| format!("\"{name}\":{index}"))
                .collect();
            let input = padded(format!(
                "[{{{}}},{{{}}}]",
                fields.join(","),
                fields.iter().rev().cloned().collect::<Vec<_>>().join(",")
            ));
            let mut ctx = CallContext::new(CallOptions::default());
            let (value, _) =
                crate::json::parse_typed(&mut ctx, &input, "JSON.parse_as", Some(&ty)).unwrap();
            let rows = value.as_array().unwrap();
            for row in rows {
                let Kind::Hash(hash) = &row.0 else {
                    panic!("ordinary hash")
                };
                assert_eq!(hash.buffer.data.capacity(), count);
            }
            for (first, second) in rows[0]
                .as_hash()
                .unwrap()
                .iter()
                .zip(rows[1].as_hash().unwrap().iter().rev())
            {
                let (Kind::Bytes(first), Kind::Bytes(second)) = (&first.0.0, &second.0.0) else {
                    panic!("ordinary keys")
                };
                assert!(first.same_storage(second));
            }
            let mut ordinary = CallContext::new(CallOptions::default());
            let expected = crate::json::parse(&mut ordinary, &input).unwrap();
            assert_eq!(ctx.stats().steps, ordinary.stats().steps);
            assert_eq!(
                crate::json::stringify(&mut ctx, &value).unwrap().as_bytes(),
                crate::json::stringify(&mut ordinary, &expected)
                    .unwrap()
                    .as_bytes()
            );
            drop(value);
            assert_eq!(ctx.stats().retained_memory_bytes, 0);
        }
    }

    #[test]
    fn typed_records_share_names_keep_source_order_and_exact_capacity() {
        let record = shape(
            &[
                "a",
                "b",
                "long_name_over_sixty_four_bytes_abcdefghijklmnopqrstuvwxyz_0123456789",
            ],
            false,
        );
        let ty = Type {
            name: "array".into(),
            nullable: false,
            kind: TypeKind::Array(Some(Box::new(record))),
        };
        let input = padded(br#"[{"b":1,"a":2,"long_name_over_sixty_four_bytes_abcdefghijklmnopqrstuvwxyz_0123456789":3},{"\u0061":4,"b":5,"a":6,"long_name_over_sixty_four_bytes_abcdefghijklmnopqrstuvwxyz_0123456789":7}]"#);
        let mut ctx = CallContext::new(CallOptions::default());
        let (parsed, _) =
            crate::json::parse_typed(&mut ctx, &input, "JSON.parse_as", Some(&ty)).unwrap();
        let rows = parsed.as_array().unwrap();
        for row in rows {
            let Kind::Hash(hash) = &row.0 else {
                panic!("ordinary hash")
            };
            assert_eq!(hash.buffer.data.capacity(), 3);
            for (key, _) in &hash.buffer.data {
                let shared = rows[0]
                    .as_hash()
                    .unwrap()
                    .iter()
                    .find(|(other, _)| key.as_bytes() == other.as_bytes())
                    .unwrap();
                let (Kind::Bytes(key), Kind::Bytes(shared)) = (&key.0, &shared.0.0) else {
                    panic!("ordinary keys")
                };
                assert!(key.same_storage(shared));
            }
        }
        let first = rows[0].as_hash().unwrap();
        let second = rows[1].as_hash().unwrap();
        assert_eq!(first[0].0.as_bytes(), Some(b"b".as_slice()));
        assert_eq!(second[0].0.as_bytes(), Some(b"a".as_slice()));
        assert_eq!(second[0].1.as_int(), Some(6));
        let mut ordinary = CallContext::new(CallOptions::default());
        let expected = crate::json::parse(&mut ordinary, &input).unwrap();
        assert_eq!(ctx.stats().steps, ordinary.stats().steps);
        assert_eq!(
            crate::json::stringify(&mut ctx, &parsed)
                .unwrap()
                .as_bytes(),
            crate::json::stringify(&mut ordinary, &expected)
                .unwrap()
                .as_bytes()
        );
        drop(parsed);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn duplicate_scalar_keys_skip_discard_unused_and_scale_linearly() {
        let names: Vec<_> = (0..128)
            .map(|i| format!("field_long_name_{i:03}"))
            .collect();
        let name_refs: Vec<_> = names.iter().map(String::as_str).collect();
        let ty = Type {
            name: "array".into(),
            nullable: false,
            kind: TypeKind::Array(Some(Box::new(shape(&name_refs, true)))),
        };
        let full_row = format!(
            "{{{}}}",
            names
                .iter()
                .map(|name| format!("\"{name}\":1"))
                .collect::<Vec<_>>()
                .join(",")
        );
        let dup_doc = |count: usize, value: &str| {
            let dups = vec![format!("\"{}\":{value}", names[0]); count].join(",");
            padded(format!("[{full_row},{{{dups}}}]"))
        };

        for value in ["1", "\"scalar\"", "{}", "[]"] {
            let input = dup_doc(200, value);
            let mut ordinary = CallContext::new(CallOptions::default());
            let _ = crate::json::parse(&mut ordinary, &input).unwrap();
            let mut ctx = CallContext::new(CallOptions::default());
            let (parsed, calls, iterations) =
                crate::json::parse_typed_counts(&mut ctx, &input, "JSON.parse_as", &ty).unwrap();
            assert_eq!((calls, iterations), (0, 0), "value={value}");
            assert_eq!(ctx.stats().steps, ordinary.stats().steps, "value={value}");
            drop(parsed);
            assert_eq!(ctx.stats().retained_memory_bytes, 0);
        }

        let input2000 = dup_doc(2000, "1");
        let input4000 = dup_doc(4000, "1");
        let mut ctx2000 = CallContext::new(CallOptions::default());
        let (parsed2000, calls2000, iters2000) =
            crate::json::parse_typed_counts(&mut ctx2000, &input2000, "JSON.parse_as", &ty)
                .unwrap();
        assert_eq!((calls2000, iters2000), (0, 0));
        let steps2000 = ctx2000.stats().steps;
        drop(parsed2000);
        assert_eq!(ctx2000.stats().retained_memory_bytes, 0);

        let mut ctx4000 = CallContext::new(CallOptions::default());
        let (parsed4000, calls4000, iters4000) =
            crate::json::parse_typed_counts(&mut ctx4000, &input4000, "JSON.parse_as", &ty)
                .unwrap();
        assert_eq!((calls4000, iters4000), (0, 0));
        let steps4000 = ctx4000.stats().steps;
        drop(parsed4000);
        assert_eq!(ctx4000.stats().retained_memory_bytes, 0);
        assert!(
            steps4000 <= 2 * steps2000,
            "steps2000={steps2000}, steps4000={steps4000}"
        );

        let mut bounded = CallContext::new(CallOptions {
            limits: crate::Limits {
                steps: Some(steps2000 - 1),
                ..crate::Limits::default()
            },
            ..CallOptions::default()
        });
        assert_eq!(
            crate::json::parse_typed(&mut bounded, &input2000, "JSON.parse_as", Some(&ty))
                .unwrap_err()
                .kind,
            crate::ErrorKind::Steps
        );
        assert_eq!(bounded.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn duplicate_container_keys_bound_and_charge_discard_unused() {
        let names: Vec<_> = (0..128)
            .map(|i| format!("field_long_name_{i:03}"))
            .collect();
        let name_refs: Vec<_> = names.iter().map(String::as_str).collect();
        let ty = Type {
            name: "array".into(),
            nullable: false,
            kind: TypeKind::Array(Some(Box::new(shape(&name_refs, true)))),
        };
        let full_row = format!(
            "{{{}}}",
            names
                .iter()
                .map(|name| format!("\"{name}\":1"))
                .collect::<Vec<_>>()
                .join(",")
        );
        let dups = vec![r#""box":{"x":1}"#; 20].join(",");
        let input = padded(format!("[{full_row},{{{dups}}}]"));

        let mut ordinary = CallContext::new(CallOptions::default());
        let _ = crate::json::parse(&mut ordinary, &input).unwrap();
        let untyped_steps = ordinary.stats().steps;

        let mut ctx = CallContext::new(CallOptions::default());
        let (parsed, calls, iterations) =
            crate::json::parse_typed_counts(&mut ctx, &input, "JSON.parse_as", &ty).unwrap();
        assert_eq!(calls, 19);
        assert_eq!(iterations, 19 * 128);
        assert_eq!(ctx.stats().steps, untyped_steps + iterations as u64);
        drop(parsed);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);

        // The untyped step budget cannot cover the extra discard_unused work,
        // proving duplicate containers cannot bypass step accounting.
        let mut too_tight = CallContext::new(CallOptions {
            limits: crate::Limits {
                steps: Some(untyped_steps),
                ..crate::Limits::default()
            },
            ..CallOptions::default()
        });
        assert_eq!(
            crate::json::parse_typed(&mut too_tight, &input, "JSON.parse_as", Some(&ty))
                .unwrap_err()
                .kind,
            crate::ErrorKind::Steps
        );
        assert_eq!(too_tight.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn discard_unused_releases_shared_names_across_shapes_only_when_unowned() {
        let shared = format!("shared_field_{}", "x".repeat(72));
        let unique_a = format!("unique_a_{}", "y".repeat(72));
        let unique_b = format!("unique_b_{}", "z".repeat(72));
        let shape_a = shape(&[shared.as_str(), unique_a.as_str()], false);
        let shape_b = shape(&[shared.as_str(), unique_b.as_str()], false);
        let mut root = shape(&["a", "b", "padding"], false);
        let TypeKind::Shape(fields, _) = &mut root.kind else {
            panic!("unexpected test fixture")
        };
        fields[0].ty = shape_a;
        fields[1].ty = shape_b;

        // Discarding both "a" and "b" releases the shared key across both shapes
        // before allocating the trailing padding string.
        let both_discarded = format!(
            r#"{{"a":{{"{shared}":1,"{unique_a}":2}},"b":{{"{shared}":3,"{unique_b}":4}},"a":{{}},"b":{{}},"padding":"{}"}}"#,
            "x".repeat(8192)
        );
        let mut ordinary = CallContext::new(CallOptions::default());
        let _ = crate::json::parse(&mut ordinary, both_discarded.as_bytes()).unwrap();
        let before = ordinary.stats();
        let mut ctx = CallContext::new(CallOptions {
            limits: crate::Limits {
                memory_bytes: Some(before.peak_memory_bytes),
                ..crate::Limits::default()
            },
            ..CallOptions::default()
        });
        let (parsed, _) = crate::json::parse_typed(
            &mut ctx,
            both_discarded.as_bytes(),
            "JSON.parse_as",
            Some(&root),
        )
        .unwrap();
        assert!(ctx.stats().peak_memory_bytes <= before.peak_memory_bytes);
        drop(parsed);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);

        // Discarding only "a" preserves the shared key owned by surviving "b",
        // so a later "a" still shares storage with "b".
        let one_surviving = padded(format!(
            r#"{{"a":{{"{shared}":1,"{unique_a}":2}},"b":{{"{shared}":3,"{unique_b}":4}},"a":{{}},"a":{{"{shared}":5,"{unique_a}":6}}}}"#
        ));
        let mut ctx = CallContext::new(CallOptions::default());
        let (parsed, _) =
            crate::json::parse_typed(&mut ctx, &one_surviving, "JSON.parse_as", Some(&root))
                .unwrap();
        let entries = parsed.as_hash().unwrap();
        assert_eq!(entries.len(), 2);
        let a_shared = entries[0].1.as_hash().unwrap()[0].0.as_bytes().unwrap();
        let b_shared = entries[1].1.as_hash().unwrap()[0].0.as_bytes().unwrap();
        assert!(std::ptr::eq(a_shared, b_shared));
        drop(parsed);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }
}
