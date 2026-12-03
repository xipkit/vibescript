use super::{Kind, Value};
use crate::checked::{Access, Checked, violation};

/// A run of values with Copy payloads whose import is the identity and
/// requires only the per-element step charge.
pub(super) struct Plain<'a>(&'a [Value]);

impl<'a> Plain<'a> {
    /// Scans for consecutive plain values, stopping at `limit`.
    pub(super) fn prefix(values: &'a [Value], limit: usize) -> Access<Self> {
        fn copyable<T: Copy>(_: &T) -> bool {
            true
        }

        let count = values
            .iter()
            .take(limit)
            .take_while(|value| match &value.0 {
                Kind::Nil => true,
                Kind::Bool(value) => copyable(value),
                Kind::Int(value) | Kind::Duration(value) => copyable(value),
                Kind::Float(value) => copyable(value),
                Kind::Money(value) => copyable(value),
                Kind::Time(value) => copyable(value),
                _ => false,
            })
            .count();
        values.span(0, count).map(Self)
    }

    /// Returns the number of values in the run.
    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    /// Copies the run into reserved capacity without rebuilding each tagged value.
    pub(super) fn append(self, out: &mut Vec<Value>) -> Access<()> {
        let count = self.len();
        let len = out.len();
        let spare = out
            .spare_capacity_mut()
            .get_mut(..count)
            .ok_or(violation("array import exceeded reserved capacity"))?;

        // SAFETY: Neither Value nor Kind has a custom Drop implementation, and
        // prefix admits only variants with no payload or a Copy payload. The
        // source slice cannot alias the output Vec's spare capacity. The copy
        // initializes exactly the slots added to the Vec's length.
        unsafe {
            self.0
                .as_ptr()
                .copy_to_nonoverlapping(spare.as_mut_ptr().cast(), count);
            out.set_len(len + count);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_each_plain_kind_and_preserves_float_bits() {
        let values = [
            Value::nil(),
            Value::boolean(true),
            Value::int(i64::MIN),
            Value::float(f64::from_bits(0x7ff8_0000_0000_1234)),
            Value::float(-0.0),
            Value::money(-5, "USD").unwrap(),
            Value::duration(-2),
            Value::time(-1, 123).unwrap(),
        ];
        let run = Plain::prefix(&values, values.len()).unwrap();
        assert_eq!(run.len(), values.len());
        let mut out = Vec::with_capacity(values.len());
        run.append(&mut out).unwrap();

        let mut ctx = crate::integer::unlimited_context();
        for (input, output) in values.iter().zip(&out) {
            assert_eq!(
                std::mem::discriminant(&input.0),
                std::mem::discriminant(&output.0)
            );
            if let Kind::Float(value) = input.0 {
                assert_eq!(output.as_float().unwrap().to_bits(), value.to_bits());
            } else {
                assert!(crate::ops::equal(&mut ctx, input, output, 0).unwrap());
            }
        }
    }

    #[test]
    fn insufficient_capacity_leaves_output_untouched() {
        let values = [Value::int(2)];
        let mut out = vec![Value::int(1)];
        out.resize(out.capacity(), Value::int(1));
        let len = out.len();
        let error = Plain::prefix(&values, 1)
            .unwrap()
            .append(&mut out)
            .unwrap_err();
        assert_eq!(crate::Error::from(error).kind, crate::ErrorKind::Internal);
        assert_eq!(out.len(), len);
        assert!(out.iter().all(|value| value.as_int() == Some(1)));
    }

    #[test]
    fn prefix_stops_at_the_chunk_limit_or_first_owning_value() {
        use crate::budget::CHUNK;

        let mut values = vec![Value::int(1); CHUNK + 1];
        values.push(Value::bytes("heap-backed bytes"));
        values.push(Value::int(2));
        assert_eq!(Plain::prefix(&values, CHUNK).unwrap().len(), CHUNK);
        assert_eq!(
            Plain::prefix(&values, values.len()).unwrap().len(),
            CHUNK + 1
        );
        assert_eq!(Plain::prefix(&values[CHUNK + 1..], CHUNK).unwrap().len(), 0);
    }
}
