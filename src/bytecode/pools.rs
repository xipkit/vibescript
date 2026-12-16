use super::narrow;
use crate::{
    checked::{self, Checked},
    types::Type,
};
use std::{
    collections::{HashMap, hash_map::Entry},
    hash::{BuildHasher, Hash},
};

/// Bytecode member names in slot order, with UTF-8 byte offsets.
#[derive(Debug, Default)]
pub(crate) struct MemberNames {
    text: Box<str>,
    ends: Box<[u32]>,
}

impl MemberNames {
    /// Borrows the name at a slot, if it exists.
    #[inline]
    pub fn get(&self, slot: usize) -> Option<&str> {
        member_name(&self.text, &self.ends, slot)
    }

    /// Borrows the name at a bytecode slot, reporting invalid operands.
    #[inline]
    #[track_caller]
    pub fn at(&self, slot: usize) -> checked::Access<&str> {
        self.get(slot)
            .ok_or(checked::violation("member name is out of range"))
    }

    /// Finds the slot index of `name`, if interned.
    pub fn position(&self, name: &str) -> Option<u32> {
        (0..self.ends.len())
            .find(|&slot| self.get(slot) == Some(name))
            .and_then(|slot| narrow(slot).ok())
    }
}

#[inline]
fn member_name<'a>(text: &'a str, ends: &[u32], slot: usize) -> Option<&'a str> {
    let end = *ends.get(slot)? as usize;
    let start = if slot == 0 {
        0
    } else {
        *ends.get(slot - 1)? as usize
    };
    text.get(start..end)
}

#[derive(Default)]
pub(super) struct Members {
    text: String,
    ends: Vec<u32>,
    index: Index,
}

impl Members {
    /// Returns the slot of an exact spelling, appending it on first use.
    pub fn intern(&mut self, name: &str) -> checked::Access<u32> {
        let next = narrow(self.ends.len())?;
        let end = narrow(self.text.len() + name.len())?;
        let slot = self.index.intern(name, next, |slot| {
            member_name(&self.text, &self.ends, slot as usize) == Some(name)
        });
        if slot == next {
            self.text.push_str(name);
            self.ends.push(end);
        }
        Ok(slot)
    }

    /// Drops the compiler index and packs the data retained by the VM.
    pub fn finish(self) -> MemberNames {
        MemberNames {
            text: self.text.into_boxed_str(),
            ends: self.ends.into_boxed_slice(),
        }
    }
}

#[derive(Default)]
pub(super) struct Types {
    values: Vec<Type>,
    index: Index,
}

impl Types {
    /// Retrieves a type already interned by the compiler.
    pub fn get(&self, slot: usize) -> checked::Access<&Type> {
        self.values.at(slot)
    }

    /// Returns the slot for a resolved type, including its diagnostic spelling.
    pub fn intern(&mut self, ty: Type) -> checked::Access<usize> {
        let next = narrow(self.values.len())?;
        let slot = self.index.intern(&ty, next, |slot| {
            self.values.get(slot as usize) == Some(&ty)
        });
        if slot == next {
            self.values.push(ty);
        }
        Ok(slot as usize)
    }

    /// Drops the compiler index and packs the types retained by the VM.
    pub fn finish(self) -> Box<[Type]> {
        self.values.into_boxed_slice()
    }
}

/// A compile-only index into storage owned by the pool. Full hash collisions
/// collect their slots in insertion order so lookup can compare the actual data.
#[derive(Default)]
struct Index(HashMap<u64, Slots>);

enum Slots {
    One(u32),
    Many(Vec<u32>),
}

impl Index {
    fn intern(
        &mut self,
        key: &(impl Hash + ?Sized),
        next: u32,
        matches: impl Fn(u32) -> bool,
    ) -> u32 {
        self.intern_hash(self.0.hasher().hash_one(key), next, matches)
    }

    fn intern_hash(&mut self, hash: u64, next: u32, matches: impl Fn(u32) -> bool) -> u32 {
        match self.0.entry(hash) {
            Entry::Vacant(entry) => {
                entry.insert(Slots::One(next));
            }
            Entry::Occupied(mut entry) => {
                let slots = entry.get_mut();
                match slots {
                    Slots::One(slot) => {
                        if matches(*slot) {
                            return *slot;
                        }
                        *slots = Slots::Many(vec![*slot, next]);
                    }
                    Slots::Many(slots) => {
                        if let Some(slot) = slots.iter().copied().find(|&slot| matches(slot)) {
                            return slot;
                        }
                        slots.push(next);
                    }
                }
            }
        }
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_member_names_preserve_utf8_and_exact_spelling() {
        let mut members = Members::default();
        assert_eq!(members.intern("größer").unwrap(), 0);
        assert_eq!(members.intern("Größer").unwrap(), 1);
        assert_eq!(members.intern("größer").unwrap(), 0);
        let names = members.finish();
        assert_eq!(names.at(0).unwrap(), "größer");
        assert_eq!(names.at(1).unwrap(), "Größer");
        assert!(names.at(2).is_err());
    }

    #[test]
    fn hash_collisions_use_exact_matches() {
        let mut index = Index::default();
        for (next, value, expected) in [(0, 0, 0), (1, 1, 1), (2, 1, 1), (2, 2, 2), (3, 0, 0)] {
            assert_eq!(index.intern_hash(0, next, |slot| slot == value), expected);
        }
    }
}
