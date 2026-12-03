//! Checked access to the tables that vibescript indexes by its own invariants.
//!
//! The compiler and VM index frames, locals, constants and members by
//! positions they computed themselves, so an index out of range is a bug in
//! vibescript, not in the script. These accessors report such a bug as an
//! [`ErrorKind::Internal`] error, which reaches the host like any other
//! failure of the call, instead of a panic.
//!
//! An internal error is terminal: it latches the invocation
//! ([`crate::CallContext::latch_internal`]) wherever an error leaves the VM
//! for a script handler or for host code, which is the run loop, the end of
//! a host block call, and a host callback's access to its receiver. Code
//! that a host callback can reach by another way must latch at that boundary
//! too, or the callback could swallow the error and the script run on.
//!
//! The type checker's walk returns types rather than results, so its tables
//! report a violation through its meter instead, which stops the check as a
//! budget does; `typing::check` returns the violation for its caller to raise.
//!
//! A helper on a hot path returns [`Access`] rather than [`crate::Result`]:
//! [`Violation`] is small and `Copy`, so after inlining `?` decides on a
//! register-held value and the [`Error`] is built only on the failing path,
//! out of line, by `From`. The hot path then costs no more than indexing did.

use crate::budget::{BudgetBuffer, Buffer};
use crate::{Error, ErrorKind};
use std::panic::Location;

/// Builds the error for an invariant that did not hold, naming where.
#[cold]
#[inline(never)]
#[track_caller]
pub(crate) fn internal(message: impl std::fmt::Display) -> Error {
    Error::new(
        ErrorKind::Internal,
        format!("internal error at {}: {message}", Location::caller()),
    )
}

/// An invariant that did not hold, and where it was relied on.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Violation {
    what: What,
    at: &'static Location<'static>,
}

#[derive(Clone, Copy, Debug)]
enum What {
    Index {
        index: usize,
        len: usize,
    },
    Span {
        start: usize,
        end: usize,
        len: usize,
    },
    Message(&'static str),
}

/// The violation for a shape the compiler should have ruled out.
#[inline]
#[track_caller]
pub(crate) fn violation(message: &'static str) -> Violation {
    Violation {
        what: What::Message(message),
        at: Location::caller(),
    }
}

impl From<Violation> for Error {
    #[cold]
    #[inline(never)]
    fn from(violation: Violation) -> Self {
        let at = violation.at;
        let message = match violation.what {
            What::Index { index, len } => {
                format!("internal error at {at}: index {index} is out of range for length {len}")
            }
            What::Span { start, end, len } => {
                format!(
                    "internal error at {at}: range {start}..{end} is out of range for length {len}"
                )
            }
            What::Message(message) => format!("internal error at {at}: {message}"),
        };
        Error::new(ErrorKind::Internal, message)
    }
}

/// What a checked access returns: the value, or the violation.
pub(crate) type Access<T> = Result<T, Violation>;

/// Converts an integer whose range is guaranteed by the caller's invariant.
#[inline]
#[track_caller]
pub(crate) fn convert<T: TryFrom<U>, U>(value: U) -> Access<T> {
    match T::try_from(value) {
        Ok(value) => Ok(value),
        Err(_) => Err(violation("integer conversion out of range")),
    }
}

/// Reads a byte range that must be within a string and on UTF-8 boundaries.
#[inline]
#[track_caller]
pub(crate) fn text(
    source: &str,
    range: impl std::slice::SliceIndex<str, Output = str>,
) -> Access<&str> {
    source.get(range).ok_or(violation(
        "text range must be in bounds and on UTF-8 boundaries",
    ))
}

/// Indexing that reports an [`ErrorKind::Internal`] error instead of
/// panicking when the position is out of range.
pub(crate) trait Checked<T> {
    /// The last element of a nonempty stack.
    fn top(&self) -> Access<&T>;
    /// The last element of a nonempty stack, mutably.
    fn top_mut(&mut self) -> Access<&mut T>;
    /// The element at `index`.
    fn at(&self, index: usize) -> Access<&T>;
    /// The element at `index`, mutably.
    fn at_mut(&mut self, index: usize) -> Access<&mut T>;
    /// The elements from `start` to the end.
    fn tail(&self, start: usize) -> Access<&[T]>;
    /// The elements from `start` up to `end`.
    fn span(&self, start: usize, end: usize) -> Access<&[T]>;
    /// The elements from `start` up to `end`, mutably.
    fn span_mut(&mut self, start: usize, end: usize) -> Access<&mut [T]>;
}

impl<T> Checked<T> for [T] {
    #[inline]
    #[track_caller]
    fn top(&self) -> Access<&T> {
        self.last().ok_or(violation("stack must not be empty"))
    }

    #[inline]
    #[track_caller]
    fn top_mut(&mut self) -> Access<&mut T> {
        self.last_mut().ok_or(violation("stack must not be empty"))
    }

    #[inline]
    #[track_caller]
    fn at(&self, index: usize) -> Access<&T> {
        match self.get(index) {
            Some(value) => Ok(value),
            None => Err(Violation {
                what: What::Index {
                    index,
                    len: self.len(),
                },
                at: Location::caller(),
            }),
        }
    }

    #[inline]
    #[track_caller]
    fn at_mut(&mut self, index: usize) -> Access<&mut T> {
        let len = self.len();
        match self.get_mut(index) {
            Some(value) => Ok(value),
            None => Err(Violation {
                what: What::Index { index, len },
                at: Location::caller(),
            }),
        }
    }

    #[inline]
    #[track_caller]
    fn tail(&self, start: usize) -> Access<&[T]> {
        match self.get(start..) {
            Some(values) => Ok(values),
            None => Err(Violation {
                what: What::Span {
                    start,
                    end: self.len(),
                    len: self.len(),
                },
                at: Location::caller(),
            }),
        }
    }

    #[inline]
    #[track_caller]
    fn span(&self, start: usize, end: usize) -> Access<&[T]> {
        match self.get(start..end) {
            Some(values) => Ok(values),
            None => Err(Violation {
                what: What::Span {
                    start,
                    end,
                    len: self.len(),
                },
                at: Location::caller(),
            }),
        }
    }

    #[inline]
    #[track_caller]
    fn span_mut(&mut self, start: usize, end: usize) -> Access<&mut [T]> {
        let len = self.len();
        match self.get_mut(start..end) {
            Some(values) => Ok(values),
            None => Err(Violation {
                what: What::Span { start, end, len },
                at: Location::caller(),
            }),
        }
    }
}

impl<T, const CONTAINER: bool> Checked<T> for BudgetBuffer<T, CONTAINER> {
    #[inline]
    #[track_caller]
    fn top(&self) -> Access<&T> {
        self.data.top()
    }

    #[inline]
    #[track_caller]
    fn top_mut(&mut self) -> Access<&mut T> {
        self.data.top_mut()
    }

    #[inline]
    #[track_caller]
    fn at(&self, index: usize) -> Access<&T> {
        self.data.at(index)
    }

    #[inline]
    #[track_caller]
    fn at_mut(&mut self, index: usize) -> Access<&mut T> {
        self.data.at_mut(index)
    }

    #[inline]
    #[track_caller]
    fn tail(&self, start: usize) -> Access<&[T]> {
        self.data.tail(start)
    }

    #[inline]
    #[track_caller]
    fn span(&self, start: usize, end: usize) -> Access<&[T]> {
        self.data.span(start, end)
    }

    #[inline]
    #[track_caller]
    fn span_mut(&mut self, start: usize, end: usize) -> Access<&mut [T]> {
        self.data.span_mut(start, end)
    }
}

impl<T> Buffer<T> {
    /// Removes the last element of a nonempty stack.
    #[inline]
    #[track_caller]
    pub(crate) fn pop(&mut self) -> Access<T> {
        self.data.pop().ok_or(violation("stack must not be empty"))
    }
}

/// A failure a test injects: the site it is for passes a number of times,
/// then fails once.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct Fault(std::sync::atomic::AtomicUsize);

#[cfg(test)]
impl Fault {
    /// The passes left of a fault that is not armed.
    const OFF: usize = usize::MAX;

    /// Arms the fault to fail its site after `passes` more passes of it.
    pub fn arm(&self, passes: usize) {
        self.0.store(passes, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether this pass of the site is the one to fail, which disarms the
    /// fault.
    pub fn strikes(&self) -> bool {
        let order = std::sync::atomic::Ordering::Relaxed;
        let mut left = self.0.load(order);
        while left != Self::OFF {
            let next = left.checked_sub(1).unwrap_or(Self::OFF);
            match self.0.compare_exchange_weak(left, next, order, order) {
                Ok(_) => return left == 0,
                Err(now) => left = now,
            }
        }
        false
    }

    /// The passes left before the site fails, when the fault is armed.
    pub fn left(&self) -> Option<usize> {
        let left = self.0.load(std::sync::atomic::Ordering::Relaxed);
        (left != Self::OFF).then_some(left)
    }

    /// Whether the fault has failed its site since it was armed. Disarms it
    /// if not.
    pub fn fired(&self) -> bool {
        self.0.swap(Self::OFF, std::sync::atomic::Ordering::Relaxed) == Self::OFF
    }
}

#[cfg(test)]
impl Default for Fault {
    fn default() -> Self {
        Self(std::sync::atomic::AtomicUsize::new(Self::OFF))
    }
}

/// The failures a test arms on the loader of the engine it tests. Only work
/// done with that loader meets them, on whichever thread it runs, so tests
/// that run side by side inject nothing into each other.
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct Faults {
    /// Fails a checked access of the type checker.
    pub access: Fault,
    /// Fails the parser's account of a name as long as the module tests'
    /// marker.
    pub parse: Fault,
    /// Fails the resolution of the source tests' marker.
    pub resolution: Fault,
    /// Fails the resolution of the source tests' marker once it has spent
    /// the budget.
    pub exhaustion: Fault,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integer_conversions_reject_lost_bits_and_signs() {
        assert_eq!(convert::<u32, _>(u64::from(u32::MAX)).unwrap(), u32::MAX);
        assert_eq!(convert::<i64, _>(i128::from(i64::MIN)).unwrap(), i64::MIN);
        for failure in [
            convert::<u32, _>(u64::from(u32::MAX) + 1).unwrap_err(),
            convert::<u32, _>(-1i64).unwrap_err(),
            convert::<i64, _>(i128::from(i64::MIN) - 1).unwrap_err(),
            convert::<i64, _>(i128::from(i64::MAX) + 1).unwrap_err(),
        ] {
            let error = Error::from(failure);
            assert_eq!(error.kind, ErrorKind::Internal);
            assert!(error.message.contains("integer conversion out of range"));
        }
    }

    #[test]
    fn text_access_checks_utf8_boundaries_and_ranges() {
        let source = "aé🦀z";
        assert_eq!(text(source, 1..7).unwrap(), "é🦀");
        assert_eq!(text(source, ..1).unwrap(), "a");
        assert_eq!(text(source, 7..).unwrap(), "z");
        assert_eq!(text(source, 8..8).unwrap(), "");
        for (start, end) in [(2, 7), (1, 5), (9, 9), (7, 3)] {
            let error = Error::from(text(source, start..end).unwrap_err());
            assert_eq!(error.kind, ErrorKind::Internal);
            assert!(error.message.contains("UTF-8 boundaries"));
        }
    }

    #[test]
    fn in_range_access_succeeds() {
        let mut values = vec![1, 2, 3];
        assert_eq!(values.at(1).unwrap(), &2);
        *values.at_mut(0).unwrap() = 7;
        assert_eq!(values.tail(1).unwrap(), &[2, 3]);
        assert_eq!(values.tail(3).unwrap(), &[] as &[i32]);
        assert_eq!(values.span(0, 2).unwrap(), &[7, 2]);
        values.span_mut(1, 3).unwrap().fill(0);
        assert_eq!(values, [7, 0, 0]);
        let mut buffer = Buffer::untracked(values);
        *buffer.at_mut(2).unwrap() = 9;
        assert_eq!(buffer.at(2).unwrap(), &9);
        assert_eq!(buffer.tail(2).unwrap(), &[9]);
    }

    #[test]
    fn out_of_range_access_is_an_internal_error() {
        let values = [1, 2, 3];
        let error = Error::from(values.at(3).unwrap_err());
        assert_eq!(error.kind, ErrorKind::Internal);
        assert!(error.class().is_none(), "{error}");
        assert!(
            error
                .message
                .starts_with("internal error at src/checked.rs:")
                && error
                    .message
                    .ends_with("index 3 is out of range for length 3"),
            "{}",
            error.message
        );
        let error = Error::from(values.tail(4).unwrap_err());
        assert!(
            error
                .message
                .ends_with("range 4..3 is out of range for length 3"),
            "{}",
            error.message
        );
        let error = Error::from(values.span(2, 1).unwrap_err());
        assert!(
            error
                .message
                .ends_with("range 2..1 is out of range for length 3"),
            "{}",
            error.message
        );
        let error = Error::from(violation("frame has no function"));
        assert_eq!(error.kind, ErrorKind::Internal);
        assert!(
            error.message.ends_with(": frame has no function"),
            "{}",
            error.message
        );
        let error = internal(format!("slot {} unbound", 4));
        assert_eq!(error.kind, ErrorKind::Internal);
        assert!(
            error.message.ends_with(": slot 4 unbound"),
            "{}",
            error.message
        );
    }

    #[test]
    fn question_mark_converts_to_error() {
        fn read(values: &[u8], index: usize) -> crate::Result<u8> {
            Ok(*values.at(index)?)
        }
        assert_eq!(read(&[4, 5], 1).unwrap(), 5);
        assert_eq!(read(&[4, 5], 2).unwrap_err().kind, ErrorKind::Internal);
    }

    #[test]
    fn stack_access_preserves_elements_and_reports_empty_stacks() {
        let mut stack = Buffer::untracked(vec![1, 2]);
        assert_eq!(*stack.top().unwrap(), 2);
        *stack.top_mut().unwrap() = 3;
        assert_eq!(stack.pop().unwrap(), 3);
        assert_eq!(stack.pop().unwrap(), 1);
        for violation in [
            stack.top().unwrap_err(),
            stack.top_mut().unwrap_err(),
            stack.pop().unwrap_err(),
        ] {
            let error = Error::from(violation);
            assert_eq!(error.kind, ErrorKind::Internal);
            assert!(error.message.ends_with("stack must not be empty"));
            assert!(error.message.contains("src/checked.rs:"));
        }
    }
}
