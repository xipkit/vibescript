use super::{Kind, Value};

/// Facts true of every child. Adding or replacing a child can only clear
/// proofs. Removal may leave a conservative answer until the next rebuild.
/// The object bit belongs to this hash alone and never propagates to parents.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Summary(u8);

impl Summary {
    const NO_INSTANCES: u8 = 1;
    const NO_CALLABLES: u8 = 2;
    const IMMUTABLE: u8 = 4;
    const OBJECT: u8 = 8;

    pub(crate) const PLAIN: Self = Self(Self::NO_INSTANCES | Self::NO_CALLABLES | Self::IMMUTABLE);

    #[inline]
    pub(crate) fn including(self, value: &Value) -> Self {
        Self(self.0 & (value.summary().0 | Self::OBJECT))
    }

    pub(crate) fn is_object(self) -> bool {
        self.0 & Self::OBJECT != 0
    }

    pub(crate) fn set_object(&mut self, object: bool) {
        self.0 = (self.0 & !Self::OBJECT) | (u8::from(object) * Self::OBJECT);
    }

    pub(crate) fn no_instances(self) -> bool {
        self.0 & Self::NO_INSTANCES != 0
    }

    pub(crate) fn no_callables(self) -> bool {
        self.0 & Self::NO_CALLABLES != 0
    }

    pub(crate) fn immutable(self) -> bool {
        self.0 & Self::IMMUTABLE != 0
    }
}

impl Value {
    /// Includes captured environments, even when a function is attached to an
    /// object. A namespace without an environment still needs materialization.
    #[inline]
    pub(crate) fn summary(&self) -> Summary {
        match &self.0 {
            Kind::Array(array) => array.summary,
            Kind::Hash(hash) => hash.summary(),
            Kind::Host(_) => Summary(Summary::NO_INSTANCES),
            Kind::Function(_) => Summary(0),
            Kind::Namespace(namespace) if namespace.environment.is_none() => {
                Summary(Summary::NO_INSTANCES | Summary::NO_CALLABLES)
            }
            Kind::Instance(_) | Kind::Namespace(_) => Summary(Summary::NO_CALLABLES),
            Kind::Nil
            | Kind::Bool(_)
            | Kind::Int(_)
            | Kind::Float(_)
            | Kind::Big(_)
            | Kind::Money(_)
            | Kind::Duration(_)
            | Kind::Time(_)
            | Kind::Zoned(_)
            | Kind::Bytes(_)
            | Kind::Symbol(_)
            | Kind::Range(_)
            | Kind::Builtin(_)
            | Kind::Offset(_)
            | Kind::Regex(_)
            | Kind::Shape(_)
            | Kind::Enum(_)
            | Kind::EnumMember(_) => Summary::PLAIN,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CallContext, CallOptions, ErrorKind, HostMethod, budget::Buffer, exports, hash::Hash,
        objects,
    };
    use std::sync::Arc;

    // One nested value invalidates all three proofs, including when the
    // replacement has exactly the same depth as the previous child.
    fn marker(ctx: &mut CallContext) -> Value {
        let method = HostMethod::new("cap.run", |_, _, _| panic!("method ran")).value();
        let node = Value(Kind::Instance(objects::environment(ctx).unwrap()));
        ctx.array(&[method, node]).unwrap()
    }

    fn check_marker(ctx: &mut CallContext, value: &Value) {
        let summary = value.summary();
        assert!(!summary.no_instances());
        assert!(!summary.no_callables());
        assert!(!summary.immutable());
        assert!(ctx.has_exports);
        assert_eq!(
            exports::check(ctx, value).unwrap_err().kind,
            ErrorKind::Type
        );
    }

    fn array(ctx: &mut CallContext, capacity: usize) -> Value {
        let mut buffer = Buffer::with_capacity(ctx, capacity).unwrap();
        buffer.data.resize(4, Value::nil());
        Value::from_array(ctx, buffer).unwrap()
    }

    #[test]
    fn array_writes_propagate_proofs_through_growth_spare_capacity_and_copies() {
        let mut ctx = CallContext::new(CallOptions::default());
        let child = marker(&mut ctx);
        for (capacity, shared) in [(4, false), (8, false), (8, true)] {
            for op in 0..6 {
                let mut value = array(&mut ctx, capacity);
                let original = shared.then(|| value.clone());
                let inputs = [Value::nil(), child.clone()];
                match op {
                    0 => value.push_loop(&mut ctx, &inputs, 2).unwrap(),
                    1 => value.insert_array(&mut ctx, 4, &inputs).unwrap(),
                    2 => value.insert_array(&mut ctx, 2, &inputs).unwrap(),
                    3 => value.fill_array(&mut ctx, 1, 3, &child).unwrap(),
                    4 => value.fill_array(&mut ctx, 0, 4, &child).unwrap(),
                    _ => value
                        .set_array_index(&mut ctx, 1, child.clone(), None)
                        .unwrap(),
                }
                check_marker(&mut ctx, &value);
                if let Some(original) = original {
                    assert!(original.summary().immutable());
                    exports::check(&mut ctx, &original).unwrap();
                }
            }
        }

        let mut shifted = array(&mut ctx, 4);
        shifted.keep_array_range(&mut ctx, 1, 4).unwrap();
        shifted
            .insert_array(&mut ctx, 0, std::slice::from_ref(&child))
            .unwrap();
        check_marker(&mut ctx, &shifted);
        shifted.keep_array_range(&mut ctx, 0, 2).unwrap();
        check_marker(&mut ctx, &shifted);
        shifted.fill_array(&mut ctx, 0, 2, &Value::nil()).unwrap();
        assert!(shifted.summary().immutable());
    }

    #[test]
    fn hash_writes_cover_first_entry_overwrite_cow_fields_and_depth_drop() {
        let mut ctx = CallContext::new(CallOptions::default());
        let child = marker(&mut ctx);
        let key = Value::bytes("key");
        for op in 0..5 {
            let mut hash = Hash::empty();
            match op {
                0 => {
                    hash.buffer.ensure(&mut ctx, 1).unwrap();
                    hash.push_first(key.clone(), child.clone());
                }
                1 => hash.insert(&mut ctx, key.clone(), child.clone()).unwrap(),
                2 => hash
                    .insert_field(&mut ctx, key.clone(), child.clone())
                    .unwrap(),
                3 => hash
                    .insert_named_field(&mut ctx, b"key", child.clone())
                    .unwrap(),
                _ => {
                    hash.insert(&mut ctx, key.clone(), Value::nil()).unwrap();
                    hash.insert_replacing(&mut ctx, key.clone(), child.clone())
                        .unwrap();
                }
            }
            let value = Value::from_hash(&mut ctx, hash).unwrap();
            check_marker(&mut ctx, &value);
        }

        for shared in [false, true] {
            let mut value = ctx
                .import(&Value::hash(vec![(b"key".to_vec(), Value::nil())]))
                .unwrap();
            let alias = shared.then(|| value.clone());
            value
                .set_hash_index(&mut ctx, key.clone(), child.clone(), None)
                .unwrap();
            check_marker(&mut ctx, &value);
            if let Some(alias) = alias {
                assert!(alias.summary().immutable());
            }
            let copy = value.clone();
            value
                .set_hash_index(&mut ctx, Value::bytes("other"), Value::nil(), None)
                .unwrap();
            check_marker(&mut ctx, &value);
            value.delete_hash(&mut ctx, &Value::bytes("other")).unwrap();
            check_marker(&mut ctx, &value);
            check_marker(&mut ctx, &copy);
        }

        let deep = Value::array(vec![Value::array(vec![])]);
        let mut hash = ctx
            .import(&Value::hash(vec![(b"key".to_vec(), deep.clone())]))
            .unwrap();
        let mut array = ctx.array(&[deep]).unwrap();
        ctx.preserve_on_depth_drop = true;
        hash.set_hash_index(&mut ctx, key, child.clone(), None)
            .unwrap();
        assert!(ctx.take_depth_drop_backup().unwrap().summary().immutable());
        check_marker(&mut ctx, &hash);
        array.set_array_index(&mut ctx, 0, child, None).unwrap();
        assert!(ctx.take_depth_drop_backup().unwrap().summary().immutable());
        check_marker(&mut ctx, &array);
    }

    #[test]
    fn detached_and_compound_writes_update_both_parents_without_depth_growth() {
        let mut ctx = CallContext::new(CallOptions::default());
        let child = marker(&mut ctx);
        let key = Value::bytes("k");
        for detached in [true, false] {
            let left = ctx.array(&[Value::nil()]).unwrap();
            let mut array = ctx.array(std::slice::from_ref(&left)).unwrap();
            let mut hash = Hash::empty();
            hash.insert(&mut ctx, key.clone(), left.clone()).unwrap();
            if detached {
                let Kind::Array(heap) = &mut array.0 else {
                    panic!("expected an array")
                };
                Arc::get_mut(heap)
                    .unwrap()
                    .write_detached(0, child.clone(), 1, None)
                    .unwrap();
                hash.write_detached(0, child.clone(), 1, None).unwrap();
            } else {
                array
                    .try_add_array_index(&mut ctx, 0, left.clone(), &child)
                    .unwrap()
                    .unwrap();
                hash.try_add_value(&mut ctx, &key, left, &child)
                    .unwrap()
                    .unwrap();
            }
            let hash = Value::from_hash(&mut ctx, hash).unwrap();
            check_marker(&mut ctx, &array);
            check_marker(&mut ctx, &hash);
        }
    }

    #[test]
    fn object_marker_is_local_and_independent_of_nested_proofs() {
        let mut ctx = CallContext::new(CallOptions::default());
        let child = marker(&mut ctx);
        let mut object = Value::object(vec![(b"m".to_vec(), child.clone())]);
        object
            .set_hash_index(&mut ctx, Value::bytes("x"), Value::nil(), None)
            .unwrap();
        let mut plain = Value::hash(vec![(b"o".to_vec(), object)]);
        exports::check(&mut ctx, &plain).unwrap();
        assert_eq!(plain.type_name(), "hash");
        assert!(!plain.summary().no_instances());
        plain
            .set_hash_index(&mut ctx, Value::bytes("m"), child, None)
            .unwrap();
        check_marker(&mut ctx, &plain);
        let imported = ctx.import(&plain).unwrap();
        check_marker(&mut ctx, &imported);
    }
}
