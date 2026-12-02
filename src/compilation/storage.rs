use super::{Buffer, Work};
use crate::{Result, Value, budget::Charge, value::Kind};
use std::{fmt, ops::Deref, sync::Arc};

#[derive(Clone)]
pub(crate) struct Bytes(crate::value::Bytes);

impl Bytes {
    pub fn new(work: &dyn Work, bytes: Buffer<u8>) -> Result<Self> {
        if let Some(inline) = crate::value::Bytes::inline(&bytes) {
            work.checkpoint()?;
            return Ok(Self(inline));
        }
        let header = work.reserve(crate::value::Bytes::shared_header_bytes())?;
        let (data, storage) = bytes.into_parts();
        Ok(Self(crate::value::Bytes::shared_from_parts(
            data, storage, header,
        )))
    }

    pub fn from_slice(work: &dyn Work, bytes: &[u8]) -> Result<Self> {
        if let Some(inline) = crate::value::Bytes::inline(bytes) {
            work.checkpoint()?;
            work.bytes(bytes.len())?;
            return Ok(Self(inline));
        }
        Self::new(work, Buffer::from_slice(work, bytes)?)
    }

    pub fn compiler_constant(&self) -> Value {
        Value(Kind::Bytes(self.0.clone())).compiler_constant()
    }

    pub fn into_value(self, symbol: bool) -> Value {
        Value(if symbol {
            Kind::Symbol(self.0)
        } else {
            Kind::Bytes(self.0)
        })
    }
}

impl Deref for Bytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.0.data()
    }
}

impl AsRef<[u8]> for Bytes {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

impl PartialEq for Bytes {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl Eq for Bytes {}

impl fmt::Debug for Bytes {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.deref().fmt(formatter)
    }
}

/// Immutable UTF-8 text, charged while compiler data shares it.
#[derive(Clone)]
pub(crate) struct Text(Arc<Allocation<String>>);

impl Text {
    /// Copies text into storage owned by the compiler budget.
    pub fn new(work: &dyn Work, text: &str) -> Result<Self> {
        Self::join(work, &[text])
    }

    /// Assembles text after reserving its complete backing storage.
    pub fn join(work: &dyn Work, pieces: &[&str]) -> Result<Self> {
        work.checkpoint()?;
        let length = pieces.iter().try_fold(0usize, |length, piece| {
            length
                .checked_add(piece.len())
                .ok_or_else(|| work.allocation_error("compiler text size overflow"))
        })?;
        let mut charge = work.reserve(size_of::<Allocation<String>>() + 2 * size_of::<usize>())?;
        let mut bytes = Buffer::with_capacity(work, length)?;
        for piece in pieces {
            bytes.extend_from_slice(work, piece.as_bytes())?;
        }
        work.bytes(length)?;
        let (bytes, storage) = bytes.into_parts();
        Charge::merge(&mut charge, storage);
        let value = String::from_utf8(bytes)
            .map_err(|_| crate::checked::violation("compiler text must be UTF-8"))?;
        Ok(Self(Arc::new(Allocation {
            value,
            _charge: charge,
        })))
    }

    pub fn as_str(&self) -> &str {
        &self.0.value
    }

    /// Transfers text to compiled metadata, which does not own invocation charges.
    pub fn into_string(self) -> String {
        match Arc::try_unwrap(self.0) {
            Ok(text) => text.value,
            Err(text) => text.value.clone(),
        }
    }
}

impl Deref for Text {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for Text {
    fn as_ref(&self) -> &str {
        self
    }
}

impl<T: AsRef<str> + ?Sized> PartialEq<T> for Text {
    fn eq(&self, other: &T) -> bool {
        self.as_str() == other.as_ref()
    }
}

impl Eq for Text {}

impl fmt::Debug for Text {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_str().fmt(formatter)
    }
}

// Keep accounting metadata beside the value, off recursive parser stack frames.
struct Allocation<T> {
    value: T,
    _charge: Option<Charge>,
}

pub(crate) struct Boxed<T>(Box<Allocation<T>>);

impl<T> Boxed<T> {
    pub fn new(work: &dyn Work, value: T) -> Result<Self> {
        let charge = work.reserve(size_of::<Allocation<T>>())?;
        Ok(Self(Box::new(Allocation {
            value,
            _charge: charge,
        })))
    }

    pub fn into_inner(self) -> T {
        self.0.value
    }
}

impl<T> Deref for Boxed<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0.value
    }
}

impl<T> AsRef<T> for Boxed<T> {
    fn as_ref(&self) -> &T {
        &self.0.value
    }
}

impl<T: PartialEq> PartialEq for Boxed<T> {
    fn eq(&self, other: &Self) -> bool {
        self.0.value == other.0.value
    }
}

impl<T: fmt::Debug> fmt::Debug for Boxed<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.value.fmt(formatter)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CallContext, CallOptions, ErrorKind, compilation::Meter};
    use std::{sync::Arc, time::Instant};

    #[test]
    fn shared_payloads_stay_charged_until_syntax_releases_them() {
        for symbol in [false, true] {
            let mut context = CallContext::new(CallOptions::default());
            let memory = context.identity();
            let work = Meter::new(&mut context);
            let bytes = Bytes::from_slice(&work, b"shared payload on heap").unwrap();
            let retained = work.0.borrow().stats().retained_memory_bytes;
            assert!(retained >= bytes.len() + crate::value::Bytes::shared_header_bytes());
            let alias = bytes.clone();
            let value = bytes.into_value(symbol);
            let compiled = value.compiler_constant();
            assert_eq!(compiled.as_bytes().unwrap().as_ptr(), alias.as_ptr());
            assert_eq!(matches!(compiled.0, Kind::Symbol(_)), symbol);
            assert_eq!(work.0.borrow().stats().retained_memory_bytes, retained);
            drop(value);
            assert_eq!(work.0.borrow().stats().retained_memory_bytes, retained);
            drop(alias);
            assert_eq!(work.0.borrow().stats().retained_memory_bytes, 0);
            drop(context);
            assert_eq!(Arc::strong_count(&memory), 1);
            assert_eq!(compiled.as_bytes().unwrap(), b"shared payload on heap");
        }
    }

    #[test]
    fn header_failures_release_bytes_and_preserve_termination() {
        for kind in [ErrorKind::Memory, ErrorKind::Cancelled, ErrorKind::Deadline] {
            let mut context = CallContext::new(CallOptions::default());
            let work = Meter::new(&mut context);
            let bytes = Buffer::from_slice(&work, b"payload on heap").unwrap();
            match kind {
                ErrorKind::Memory => work.0.borrow_mut().options.limits.memory_bytes = Some(15),
                ErrorKind::Cancelled => work.0.borrow().cancellation().cancel(),
                ErrorKind::Deadline => {
                    work.0.borrow_mut().options.deadline = Some(Instant::now());
                }
                _ => panic!("unexpected test fixture"),
            }
            assert_eq!(Bytes::new(&work, bytes).unwrap_err().kind, kind);
            assert_eq!(work.checkpoint().unwrap_err().kind, kind);
            assert_eq!(work.0.borrow().stats().retained_memory_bytes, 0);
        }
    }

    #[test]
    fn boxed_storage_is_reserved_before_ownership_changes() {
        let mut context = CallContext::new(CallOptions::default());
        let work = Meter::new(&mut context);
        let bytes = Bytes::from_slice(&work, b"payload").unwrap();
        let retained = work.0.borrow().stats().retained_memory_bytes;
        work.0.borrow_mut().options.limits.memory_bytes = Some(retained);
        let result = Boxed::new(&work, bytes.clone());
        assert_eq!(result.unwrap_err().kind, ErrorKind::Memory);
        assert_eq!(&*bytes, b"payload");
        assert_eq!(work.0.borrow().stats().retained_memory_bytes, retained);
        drop(bytes);
        assert_eq!(work.0.borrow().stats().retained_memory_bytes, 0);
    }
}
