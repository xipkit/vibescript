use crate::{
    Value,
    types::{Field, Scalar, Type, TypeKind},
    value::Kind,
};

/// A successful, allocation-free check and its ordinary normalization charges.
/// Unsupported schemas and mismatches use the full normalizer after parsing,
/// preserving syntax-error precedence, enum conversion and diagnostic paths.
/// Shapes reuse the key orders `proofs` remembers from earlier records.
pub(super) fn check<'a>(
    ty: &'a Type,
    value: &Value,
    depth: usize,
    saved: Option<(&Type, u64)>,
    proofs: &mut Proofs<'a>,
) -> Option<u64> {
    // A speculative proof cannot defer interruption for an unbounded walk.
    visit(ty, value, depth, saved, &mut 4096, proofs)
}

fn visit<'a>(
    ty: &'a Type,
    value: &Value,
    depth: usize,
    saved: Option<(&Type, u64)>,
    fuel: &mut usize,
    proofs: &mut Proofs<'a>,
) -> Option<u64> {
    *fuel = fuel.checked_sub(1)?;
    if depth >= 64 {
        return None;
    }
    if let Some((known, steps)) = saved {
        if std::ptr::eq(known, ty) && depth <= 1 {
            return Some(steps);
        }
    }
    if ty.nullable && matches!(value.0, Kind::Nil) {
        return Some(1);
    }
    let mut steps = 1;
    match &ty.kind {
        TypeKind::Scalar(scalar) => {
            let valid = scalar_matches(scalar, value);
            if !valid {
                return None;
            }
        }
        TypeKind::Array(element) => {
            let items = value.as_array()?;
            if let Some(element) = element {
                for item in items {
                    steps += child(element, item, depth + 1, None, fuel, proofs)?;
                }
            }
        }
        TypeKind::Shape(fields, open) => {
            let Kind::Hash(hash) = &value.0 else {
                return None;
            };
            let entries = &hash.buffer.data;
            let proof = match proofs.recall(ty, fields, entries) {
                Some(proof) => proof,
                None => {
                    let proof = Proof::search(ty, fields, *open, entries, fuel)?;
                    proofs.remember(proof);
                    proof
                }
            };
            for ((_, item), &index) in entries.iter().zip(&proof.order) {
                // An open shape admits any value under a key it doesn't name.
                if index == UNKNOWN {
                    continue;
                }
                let field = fields.get(usize::from(index))?;
                steps += child(&field.ty, item, depth + 1, saved, fuel, proofs)?;
            }
            steps += proof.steps;
        }
        _ => return None,
    }
    Some(steps)
}

/// Checks an array item or a shape's field. Scalars, most of a record's
/// values, get the checks `visit` would make without the call: saved steps
/// only ever belong to a streamed array.
#[inline(always)]
fn child<'a>(
    ty: &'a Type,
    value: &Value,
    depth: usize,
    saved: Option<(&Type, u64)>,
    fuel: &mut usize,
    proofs: &mut Proofs<'a>,
) -> Option<u64> {
    match &ty.kind {
        TypeKind::Scalar(scalar) if depth < 64 => {
            *fuel = fuel.checked_sub(1)?;
            let nil = ty.nullable && matches!(value.0, Kind::Nil);
            (nil || scalar_matches(scalar, value)).then_some(1)
        }
        _ => visit(ty, value, depth, saved, fuel, proofs),
    }
}

fn scalar_matches(scalar: &Scalar, value: &Value) -> bool {
    match scalar {
        Scalar::Any => true,
        Scalar::Int => matches!(value.0, Kind::Int(_) | Kind::Big(_)),
        Scalar::Float => matches!(value.0, Kind::Float(_)),
        Scalar::Number => matches!(value.0, Kind::Int(_) | Kind::Big(_) | Kind::Float(_)),
        Scalar::String => matches!(value.0, Kind::Bytes(_)),
        Scalar::Bool => matches!(value.0, Kind::Bool(_)),
        Scalar::Nil => matches!(value.0, Kind::Nil),
        _ => false,
    }
}

/// The shapes proved so far in one document, each with the key order of its
/// latest record. Records repeat their keys in one order, and the same keys in
/// the same order repeat every field-search and required-field charge, so a
/// repeated shape compares its keys and checks only its values.
#[derive(Default)]
pub(super) struct Proofs<'a>([Option<Proof<'a>>; 8]);

impl<'a> Proofs<'a> {
    /// The proof of `ty` whose keys are exactly those of `entries`, in order.
    fn recall(&self, ty: &Type, fields: &[Field], entries: &[(Value, Value)]) -> Option<Proof<'a>> {
        let proof = self
            .0
            .iter()
            .flatten()
            .find(|proof| std::ptr::eq(proof.ty, ty))?;
        if usize::from(proof.len) != entries.len() {
            return None;
        }
        for ((key, _), &index) in entries.iter().zip(&proof.order) {
            if key.as_bytes()? != fields.get(usize::from(index))?.name {
                return None;
            }
        }
        Some(*proof)
    }

    /// Keeps `proof` in place of its shape's earlier key order. A proof with
    /// a key that names no field is never recalled, since its search charges
    /// depend on that key, so it doesn't displace one that can be. Slots are
    /// never evicted. Once they all hold other shapes, a new shape always
    /// takes the full search, so a schema with many shapes keeps the benefit
    /// for its first eight.
    fn remember(&mut self, proof: Proof<'a>) {
        if proof
            .order
            .iter()
            .take(usize::from(proof.len))
            .any(|&index| index == UNKNOWN)
        {
            return;
        }
        let slot = self
            .0
            .iter_mut()
            .find(|slot| slot.is_none_or(|old| std::ptr::eq(old.ty, proof.ty)));
        if let Some(slot) = slot {
            *slot = Some(proof);
        }
    }
}

/// How one record's keys match its shape's fields, and what matching them
/// costs the normalizer.
#[derive(Clone, Copy)]
struct Proof<'a> {
    ty: &'a Type,
    /// The field index of each key, in source order, or [`UNKNOWN`].
    order: [u8; 15],
    len: u8,
    /// The field-search and required-field charges, which depend only on
    /// the keys and their order.
    steps: u64,
}

/// The index of an open shape's key that names none of its fields.
const UNKNOWN: u8 = u8::MAX;

impl<'a> Proof<'a> {
    /// Finds each key's field as the normalizer does, failing on a closed
    /// shape's unknown key or a missing required field.
    fn search(
        ty: &'a Type,
        fields: &[Field],
        open: bool,
        entries: &[(Value, Value)],
        fuel: &mut usize,
    ) -> Option<Self> {
        // Small records use linear hash lookup. Keep large/indexed hashes
        // on the normalizer, including its collision accounting.
        if entries.len() >= 16
            || fields.len() > 16
            || (!open && entries.len() > fields.len())
            || fields.iter().any(|f| f.name.len() > 64)
            || entries
                .iter()
                .any(|(k, _)| k.as_bytes().is_none_or(|k| k.len() > 64))
        {
            return None;
        }
        let mut steps = 0;
        let mut order = [UNKNOWN; 15];
        for ((key, _), slot) in entries.iter().zip(&mut order) {
            let key = key.as_bytes()?;
            let (mut lower, mut upper) = (0, fields.len());
            while lower < upper {
                *fuel = fuel.checked_sub(1)?;
                steps += 1;
                let middle = lower + (upper - lower) / 2;
                let name = &fields.get(middle)?.name;
                steps += u64::from(!name.is_empty() && !key.is_empty());
                match name.as_slice().cmp(key) {
                    std::cmp::Ordering::Less => lower = middle + 1,
                    std::cmp::Ordering::Greater => upper = middle,
                    std::cmp::Ordering::Equal => {
                        *slot = u8::try_from(middle).ok()?;
                        break;
                    }
                }
            }
            if *slot == UNKNOWN && !open {
                return None;
            }
        }
        for field in fields {
            steps += 1;
            if field.optional {
                continue;
            }
            let mut found = false;
            for (key, _) in entries {
                *fuel = fuel.checked_sub(1)?;
                steps += 1;
                let key = key.as_bytes()?;
                if key.len() == field.name.len() {
                    steps += u64::from(!key.is_empty());
                    if key == field.name {
                        found = true;
                        break;
                    }
                }
            }
            if !found {
                return None;
            }
        }
        Some(Self {
            ty,
            order,
            len: u8::try_from(entries.len()).ok()?,
            steps,
        })
    }
}

#[derive(Default)]
pub(super) struct Stream<'a> {
    pub ty: Option<&'a Type>,
    array: Option<(&'a Type, &'a Type, usize)>,
    steps: Option<u64>,
    saved: Option<(&'a Type, u64)>,
    proofs: Proofs<'a>,
}

impl<'a> Stream<'a> {
    /// Begins a root or direct shape-field value, invalidating duplicate fields.
    pub fn start(&mut self, depth: usize, key: Option<&[u8]>, array: bool) {
        let Some(mut ty) = self.ty else {
            return;
        };
        if depth == 1 {
            let (Some(key), TypeKind::Shape(fields, _)) = (key, &ty.kind) else {
                return;
            };
            let Ok(index) = fields.binary_search_by(|f| f.name.as_slice().cmp(key)) else {
                return;
            };
            let Some(field) = fields.get(index) else {
                return;
            };
            ty = &field.ty;
        } else if depth != 0 {
            return;
        }
        if self.saved.is_some_and(|(old, _)| std::ptr::eq(old, ty)) {
            self.saved = None;
        }
        if array && let TypeKind::Array(Some(element)) = &ty.kind {
            self.array = Some((ty, element, depth + 1));
            self.steps = Some(1);
        }
    }

    /// Checks each completed array item while its record is still hot.
    pub fn complete(&mut self, depth: usize, value: &Value) {
        let Some((ty, element, array_depth)) = self.array else {
            return;
        };
        if depth == array_depth {
            self.steps = self.steps.and_then(|steps| {
                check(element, value, depth, None, &mut self.proofs).map(|n| steps + n)
            });
        } else if depth + 1 == array_depth {
            self.saved = self.steps.map(|steps| (ty, steps));
            self.array = None;
        }
    }

    /// Returns the proof only after the document has parsed successfully.
    pub fn finish(&mut self, value: &Value) -> Option<u64> {
        check(self.ty?, value, 0, self.saved, &mut self.proofs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CallContext, CallOptions, Limits,
        types::{self, Field},
    };

    fn array(ty: Type) -> Type {
        Type {
            name: "array".into(),
            kind: TypeKind::Array(Some(Box::new(ty))),
            nullable: false,
        }
    }

    fn shape(fields: Vec<Field>, open: bool) -> Type {
        Type {
            name: String::new(),
            kind: TypeKind::Shape(fields, open),
            nullable: false,
        }
    }

    fn field(name: &str, ty: Type, optional: bool) -> Field {
        Field {
            name: name.as_bytes().to_vec(),
            ty,
            optional,
        }
    }

    fn named(name: &str) -> Type {
        Type::named(name.into())
    }

    fn nullable(mut ty: Type) -> Type {
        ty.nullable = true;
        ty
    }

    /// An API record with a nested shape and an array, as in the JSON
    /// benchmarks.
    fn row() -> Type {
        shape(
            vec![
                field("active", named("bool"), false),
                field(
                    "detail",
                    shape(
                        vec![
                            field("city", named("string"), false),
                            field("note", named("string"), false),
                        ],
                        false,
                    ),
                    false,
                ),
                field("id", named("int"), false),
                field("tags", array(named("string")), false),
            ],
            false,
        )
    }

    /// Parses `text` as `ty` with the streaming proof and without it, then
    /// normalizes the unproved value, at every step quota up to the full
    /// run's total. Outputs, errors, steps and peak memory must all match.
    fn assert_proof_matches_normalization(ty: &Type, text: &str) {
        let run = |streaming: bool, limit| {
            let mut ctx = CallContext::new(CallOptions {
                limits: Limits {
                    steps: limit,
                    ..Limits::default()
                },
                ..CallOptions::default()
            });
            let result = (|| {
                let (value, proof) = crate::json::parse_typed(
                    &mut ctx,
                    text.as_bytes(),
                    "JSON.parse_as",
                    streaming.then_some(ty),
                )?;
                let prepared =
                    types::prepare(&mut ctx, ty, |_, _| panic!("unexpected test fixture"))?;
                if let Some(steps) = proof {
                    ctx.charge_each(steps)?;
                    Ok(value)
                } else {
                    prepared.normalize_with(&mut ctx, value, types::Context::Json)
                }
            })();
            let stats = ctx.stats();
            let result = result
                .map(|v| {
                    let mut encoder = CallContext::new(CallOptions::default());
                    crate::json::stringify(&mut encoder, &v)
                        .unwrap()
                        .as_bytes()
                        .unwrap()
                        .to_vec()
                })
                .map_err(|e: crate::Error| (e.kind, e.message));
            assert_eq!(ctx.stats().retained_memory_bytes, 0);
            (result, stats.steps, stats.peak_memory_bytes)
        };
        let baseline = run(false, None);
        assert_eq!(run(true, None), baseline, "{text}");
        for limit in 0..=baseline.1 {
            assert_eq!(
                run(true, Some(limit)),
                run(false, Some(limit)),
                "{text}: {limit}"
            );
        }
    }

    #[test]
    fn streaming_proofs_match_normalization_and_quota_boundaries() {
        let record = shape(
            vec![
                field("", named("string"), true),
                field("id", named("int"), false),
                field("name", named("string"), true),
            ],
            false,
        );
        let packet = shape(vec![field("rows", array(record.clone()), false)], false);
        let cached = array(shape(
            vec![
                field("active", named("bool"), false),
                field("id", named("int"), false),
                field("name", nullable(named("string")), false),
            ],
            false,
        ));
        let cached_packet = shape(vec![field("rows", cached.clone(), false)], false);
        let cached_any = array(shape(
            vec![
                field("data", named("any"), false),
                field("n", named("number"), false),
            ],
            false,
        ));
        let tests = [
            (
                cached_any,
                r#"[{"data":1,"n":2},{"data":{"deep":[true,null]},"n":1.5}]"#,
            ),
            (
                cached_packet,
                r#"{"rows":[{"active":true,"id":1,"name":"a"}],"rows":[{"name":null,"id":2,"active":false},{"name":"b","id":3,"active":true}]}"#,
            ),
            (
                cached.clone(),
                r#"[{"active":true,"id":1,"name":"a"},{"active":false,"id":2,"name":null}]"#,
            ),
            (
                cached.clone(),
                r#"[{"active":true,"id":1,"name":"a"},{"name":"b","id":2,"active":false}]"#,
            ),
            (
                cached.clone(),
                r#"[{"active":true,"id":1,"name":"a"},{"active":true,"id":"bad","name":"b"}]"#,
            ),
            (
                cached.clone(),
                r#"[{"active":true,"id":1,"name":"a"},{"active":true,"id":2}]"#,
            ),
            (
                cached.clone(),
                r#"[{"active":true,"id":1,"name":"a"},{"active":true,"id":2,"name":"b","extra":0}]"#,
            ),
            (
                cached,
                r#"[{"active":true,"id":1,"name":"a"},{"active":false,"id":2,"name":"old","name":null}]"#,
            ),
            (
                array(record.clone()),
                r#"[{"id":1,"name":"ok"},{"id":2},{"id":"bad","id":3}]"#,
            ),
            (array(record.clone()), r#"[{"id":1},{"id":"bad"}]"#),
            (array(record.clone()), r#"[{"id":1},{"id":"bad"}] trailing"#),
            (array(record.clone()), r#"[{"id":1,"extra":2}]"#),
            (array(record.clone()), r#"[{"name":"missing"}]"#),
            (array(record.clone()), r#"[{"": "", "id":1}]"#),
            (array(record.clone()), "[]"),
            (packet.clone(), r#"{"rows":[{"id":1},{"id":2}]}"#),
            (
                packet.clone(),
                r#"{"rows":[{"id":"bad"}],"rows":[{"id":1}]}"#,
            ),
            (
                packet.clone(),
                r#"{"rows":[{"id":1}],"rows":[{"id":"bad"}]}"#,
            ),
            (packet.clone(), r#"{"rows":[{"id":1}],"rows":null}"#),
            (packet, r#"{"rows":[]}"#),
            (record, r#"{"id":1,"name":"ok"}"#),
        ];
        for (ty, text) in tests {
            assert_proof_matches_normalization(&ty, text);
        }
    }

    #[test]
    fn nested_proofs_match_normalization_and_quota_boundaries() {
        let rows = array(row());
        let first = r#"{"active":true,"detail":{"city":"a","note":"b"},"id":1,"tags":["x"]}"#;
        let packet = shape(
            vec![
                field("cursor", named("string"), false),
                field("records", rows.clone(), false),
            ],
            false,
        );
        let wrapped = shape(
            vec![field(
                "data",
                shape(vec![field("rows", rows.clone(), false)], false),
                false,
            )],
            false,
        );
        let order = shape(
            vec![
                field(
                    "customer",
                    shape(
                        vec![
                            field("name", named("string"), false),
                            field("tier", named("string"), false),
                        ],
                        false,
                    ),
                    false,
                ),
                field("id", named("int"), false),
                field(
                    "items",
                    array(shape(
                        vec![
                            field("price", named("int"), false),
                            field("qty", named("int"), false),
                            field("sku", named("string"), false),
                        ],
                        false,
                    )),
                    false,
                ),
            ],
            false,
        );
        let detail = shape(
            vec![
                field("city", named("string"), false),
                field("note", named("string"), false),
            ],
            false,
        );
        let optional = array(shape(
            vec![
                field("detail", nullable(detail), false),
                field("id", named("int"), false),
                field(
                    "meta",
                    shape(vec![field("k", named("int"), false)], true),
                    true,
                ),
            ],
            false,
        ));
        let blank = array(shape(
            vec![field(
                "r",
                shape(
                    vec![
                        field("", named("string"), true),
                        field("id", named("int"), false),
                    ],
                    false,
                ),
                false,
            )],
            false,
        ));
        // Fields of one type, so a value checked against the wrong field
        // still passes, and optional ones, whose absence changes the
        // required-field scan of a reordered record.
        let ints = |open| {
            array(shape(
                vec![
                    field("a", named("int"), true),
                    field("b", named("int"), false),
                    field("c", named("int"), true),
                ],
                open,
            ))
        };
        // Ten nested shapes and their record outnumber the proof slots.
        let names = (0..10).map(|n| format!("s{n}")).collect::<Vec<_>>();
        let many = array(shape(
            names
                .iter()
                .map(|name| {
                    let leaf = shape(vec![field("v", named("int"), false)], false);
                    field(name, leaf, false)
                })
                .collect(),
            false,
        ));
        let many_row = |v: &str| {
            let fields = names
                .iter()
                .map(|name| format!(r#""{name}":{{"v":{v}}}"#))
                .collect::<Vec<_>>();
            format!("{{{}}}", fields.join(","))
        };
        let tests = [
            (
                rows.clone(),
                format!(
                    r#"[{first},{{"active":false,"detail":{{"city":"c","note":"d"}},"id":2,"tags":[]}},{{"active":true,"detail":{{"city":"e","note":"f"}},"id":3,"tags":["y","z"]}}]"#
                ),
            ),
            (
                rows.clone(),
                format!(
                    r#"[{first},{{"active":false,"detail":{{"note":"d","city":"c"}},"id":2,"tags":["y"]}},{{"active":true,"detail":{{"city":"e","note":"f"}},"id":3,"tags":["z"]}}]"#
                ),
            ),
            (
                rows.clone(),
                format!(
                    r#"[{first},{{"tags":["y"],"id":2,"detail":{{"city":"c","note":"d"}},"active":false}},{first}]"#
                ),
            ),
            (
                rows.clone(),
                format!(r#"[{first},{{"active":false,"detail":{{"city":"c"}},"id":2,"tags":[]}}]"#),
            ),
            (
                rows.clone(),
                format!(
                    r#"[{first},{{"active":false,"detail":{{"city":"c","note":"d","x":1}},"id":2,"tags":[]}}]"#
                ),
            ),
            (
                rows.clone(),
                format!(
                    r#"[{first},{{"active":false,"detail":{{"city":1,"note":"d"}},"id":2,"tags":[]}}]"#
                ),
            ),
            (
                rows.clone(),
                format!(
                    r#"[{first},{{"active":false,"detail":{{"city":"c","note":"d"}},"id":2,"tags":["y",5]}}]"#
                ),
            ),
            (
                rows.clone(),
                format!(
                    r#"[{first},{{"active":false,"detail":{{"city":"c","city":"g","note":"d"}},"id":2,"tags":[]}},{{"active":true,"detail":{{"city":"e","note":"f"}},"id":3,"tags":[]}}]"#
                ),
            ),
            (
                rows.clone(),
                format!(r#"[{first},{{"active":false,"detail":null,"id":2,"tags":[]}}]"#),
            ),
            (
                rows.clone(),
                format!(r#"[{first},{{"active":false,"detail":{{"city":"c","note":"d"}},"id":2}}]"#),
            ),
            (
                packet.clone(),
                format!(r#"{{"cursor":"n","records":[{first},{first}]}}"#),
            ),
            (
                packet,
                format!(
                    r#"{{"records":[{first},{first}],"cursor":"n","records":[{first},{{"active":true,"detail":{{"city":"a","note":"b"}},"id":"bad","tags":[]}}]}}"#
                ),
            ),
            (
                wrapped.clone(),
                format!(r#"{{"data":{{"rows":[{first},{first},{first}]}}}}"#),
            ),
            (
                wrapped,
                format!(
                    r#"{{"data":{{"rows":[{first},{{"active":true,"detail":{{"note":"b","city":"a"}},"id":1,"tags":[]}}]}}}}"#
                ),
            ),
            (
                array(order.clone()),
                r#"[{"customer":{"name":"a","tier":"gold"},"id":1,"items":[{"price":1,"qty":2,"sku":"x"},{"price":3,"qty":4,"sku":"y"}]},{"customer":{"name":"b","tier":"silver"},"id":2,"items":[{"price":5,"qty":6,"sku":"z"}]}]"#.into(),
            ),
            (
                array(order.clone()),
                r#"[{"customer":{"name":"a","tier":"gold"},"id":1,"items":[{"price":1,"qty":2,"sku":"x"}]},{"customer":{"tier":"silver","name":"b"},"id":2,"items":[{"sku":"z","price":5,"qty":6},{"price":7,"qty":8,"sku":"w"}]}]"#.into(),
            ),
            (
                array(order),
                r#"[{"customer":{"name":"a","tier":"gold"},"id":1,"items":[{"price":1,"qty":2,"sku":"x"}]},{"customer":{"name":"b","tier":"silver"},"id":2,"items":[{"price":5,"sku":"z"}]}]"#.into(),
            ),
            (
                optional.clone(),
                r#"[{"detail":{"city":"a","note":"b"},"id":1,"meta":{"k":1}},{"detail":null,"id":2},{"id":3,"meta":{"k":2,"x":true},"detail":{"city":"c","note":"d"}},{"detail":{"city":"e","note":"f"},"id":4,"meta":{"k":3}},{"detail":{"city":"g","note":"h"},"id":5,"meta":{"k":4,"x":false}}]"#.into(),
            ),
            (
                optional,
                r#"[{"detail":{"city":"a","note":"b"},"id":1,"meta":{"k":1}},{"detail":{"city":"c","note":"d"},"id":2,"meta":{"x":1}}]"#.into(),
            ),
            (
                blank,
                r#"[{"r":{"":"","id":1}},{"r":{"":"x","id":2}},{"r":{"id":3}},{"r":{"id":4,"":""}}]"#.into(),
            ),
            (
                rows.clone(),
                format!(
                    r#"[{first},{{"active":false,"detail":{{"city":"c","nope":"d"}},"id":2,"tags":[]}}]"#
                ),
            ),
            (
                ints(false),
                r#"[{"a":1,"b":2},{"c":3,"b":4},{"b":5,"a":6},{"a":7,"b":8,"c":9},{"c":1,"b":2,"a":3},{"a":4,"b":5}]"#.into(),
            ),
            (
                ints(true),
                r#"[{"xx":1,"b":2},{"a":3,"b":4},{"b":5,"x":6},{"b":7,"c":8},{"b":9}]"#.into(),
            ),
            (many.clone(), format!("[{},{}]", many_row("1"), many_row("2"))),
            (
                many,
                format!("[{},{},{}]", many_row("1"), many_row("2"), many_row("true")),
            ),
        ];
        for (ty, text) in tests {
            assert_proof_matches_normalization(&ty, &text);
        }
    }

    #[test]
    fn remembered_shapes_keep_the_depth_limit() {
        // An array of records nesting shapes 63 deep, so that the innermost
        // value sits at the normalizer's depth limit.
        let mut deep = named("int");
        for _ in 0..63 {
            deep = shape(vec![field("n", nullable(deep), false)], false);
        }
        let deep = array(deep);
        let shallow = r#"{"n":{"n":null}}"#;
        let full = format!("{}1{}", r#"{"n":"#.repeat(63), "}".repeat(63));
        for text in [
            format!("[{shallow},{shallow}]"),
            format!("[{shallow},{full}]"),
        ] {
            assert_proof_matches_normalization(&deep, &text);
        }
    }

    /// The steps and the fuel, the work bound, that checking `value` spends.
    fn spend<'a>(
        ty: &'a Type,
        value: &Value,
        depth: usize,
        proofs: &mut Proofs<'a>,
    ) -> (u64, usize) {
        let mut fuel = 4096;
        let steps = visit(ty, value, depth, None, &mut fuel, proofs).unwrap();
        (steps, 4096 - fuel)
    }

    #[test]
    fn repeated_nested_records_reuse_their_shape_proofs() {
        let row = row();
        let mut ctx = CallContext::new(CallOptions::default());
        let mut parse = |text: &str| crate::json::parse(&mut ctx, text.as_bytes()).unwrap();
        let first =
            parse(r#"{"id":1,"active":true,"tags":["a"],"detail":{"note":"n","city":"c"}}"#);
        let again =
            parse(r#"{"id":2,"active":false,"tags":["b","c"],"detail":{"note":"m","city":"d"}}"#);
        let swapped = parse(r#"{"id":3,"active":true,"tags":[],"detail":{"city":"e","note":"o"}}"#);
        let unproved = |value| spend(&row, value, 1, &mut Proofs::default());
        let mut proofs = Proofs::default();
        assert_eq!(spend(&row, &first, 1, &mut proofs), unproved(&first));
        // With both shapes' key orders proved, each value costs one unit of
        // fuel: no field searches and no required-field scans.
        assert_eq!(spend(&row, &again, 1, &mut proofs), (unproved(&again).0, 9));
        // A nested shape in a new key order takes the full check again, while
        // its record keeps its proof.
        let (steps, fuel) = spend(&row, &swapped, 1, &mut proofs);
        assert_eq!(steps, unproved(&swapped).0);
        assert!(7 < fuel && fuel < unproved(&swapped).1, "{fuel}");
        // The new order replaces the old one.
        assert_eq!(spend(&row, &swapped, 1, &mut proofs), (steps, 7));
    }

    #[test]
    fn unknown_keys_of_open_shapes_keep_the_shapes_proof() {
        let open = shape(vec![field("id", named("int"), false)], true);
        let mut ctx = CallContext::new(CallOptions::default());
        let mut parse = |text: &str| crate::json::parse(&mut ctx, text.as_bytes()).unwrap();
        let known = parse(r#"{"id":1}"#);
        let extra = parse(r#"{"id":1,"x":2}"#);
        let mut proofs = Proofs::default();
        spend(&open, &known, 0, &mut proofs);
        let unproved = spend(&open, &extra, 0, &mut proofs);
        assert_eq!(spend(&open, &extra, 0, &mut proofs), unproved);
        // The record with the unknown key left the earlier key order in place.
        assert_eq!(spend(&open, &known, 0, &mut proofs).1, 2);
    }

    #[test]
    fn large_nested_documents_prove_through_shared_records() {
        let TypeKind::Shape(mut fields, _) = row().kind else {
            panic!("a record")
        };
        fields.push(field("score", nullable(named("float")), false));
        fields.sort_by(|a, b| a.name.cmp(&b.name));
        let ty = array(shape(fields, false));
        let rows = (0..40)
            .map(|i| {
                let score = if i % 5 == 0 {
                    "null".to_string()
                } else {
                    format!("{}.25", i)
                };
                format!(
                    r#"{{"active":{},"detail":{{"city":"Montréal","note":"line \"{i}\""}},"id":{i},"score":{score},"tags":["api","ready"]}}"#,
                    i % 3 != 0
                )
            })
            .collect::<Vec<_>>();
        let text = format!("[{}]", rows.join(","));
        assert!(text.len() >= super::super::parser::RECORD_MIN_BYTES);
        // Charge the proof, or normalize the same parse instead.
        let run = |prove: bool, limit| {
            let mut ctx = CallContext::new(CallOptions {
                limits: Limits {
                    steps: limit,
                    ..Limits::default()
                },
                ..CallOptions::default()
            });
            let (value, proof) =
                crate::json::parse_typed(&mut ctx, text.as_bytes(), "JSON.parse_as", Some(&ty))
                    .unwrap();
            let parsed = ctx.stats().steps;
            let proof = proof.unwrap();
            let result = (|| {
                let prepared =
                    types::prepare(&mut ctx, &ty, |_, _| panic!("unexpected test fixture"))?;
                if prove {
                    ctx.charge_each(proof)?;
                    Ok(value)
                } else {
                    prepared.normalize_with(&mut ctx, value, types::Context::Json)
                }
            })();
            let stats = ctx.stats();
            let result = result
                .map(|v| {
                    let mut encoder = CallContext::new(CallOptions::default());
                    crate::json::stringify(&mut encoder, &v)
                        .unwrap()
                        .as_bytes()
                        .unwrap()
                        .to_vec()
                })
                .map_err(|e: crate::Error| (e.kind, e.message));
            assert_eq!(ctx.stats().retained_memory_bytes, 0);
            (parsed, (result, stats.steps, stats.peak_memory_bytes))
        };
        let (parsed, baseline) = run(false, None);
        assert!(baseline.0.is_ok());
        assert_eq!(run(true, None).1, baseline);
        for limit in parsed..=baseline.1 {
            assert_eq!(
                run(true, Some(limit)).1,
                run(false, Some(limit)).1,
                "{limit}"
            );
        }
    }
}
