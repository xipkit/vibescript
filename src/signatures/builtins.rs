//! Static compiler data generated from the public signature and rename files.

use super::{ParamKind, renames::canonical};
use crate::surface::patterns::{ArgPattern, Callee, Change, KeywordValue, Pattern, TemplatePiece};

pub(crate) struct Function {
    pub name: &'static str,
    pub vars: &'static [Var],
    pub params: &'static [Param],
    pub block: Option<Block>,
    pub result: Option<Type>,
}

pub(crate) struct Var {
    pub name: &'static str,
    pub bound: Option<Type>,
}

pub(crate) struct Param {
    pub name: &'static str,
    pub kind: ParamKind,
    pub ty: Type,
    pub optional: bool,
}

pub(crate) struct Block {
    pub params: &'static [Type],
    pub rest: Option<Type>,
    pub result: Option<Type>,
    pub optional: bool,
}

pub(crate) enum Type {
    Name(&'static str, &'static [Type]),
    Var(&'static str),
    Optional(&'static Type),
    Union(&'static [Type]),
    Shape(&'static [Field], bool),
    Symbol(&'static str),
    Tuple(&'static [Type]),
}

pub(crate) struct Field {
    pub name: &'static str,
    pub ty: Type,
    pub optional: bool,
}

pub(crate) struct Module {
    pub name: &'static str,
    pub members: &'static [Member],
}

pub(crate) struct Class {
    pub receiver: Type,
    pub vars: &'static [Var],
    pub members: &'static [Member],
}

pub(crate) enum Member {
    Function(Function),
    Constant(&'static str, Type),
    #[allow(dead_code, reason = "the signature grammar supports nested namespaces")]
    Module(Module),
}

impl Member {
    /// The name shared by overloads.
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Function(f) => f.name,
            Self::Constant(name, _) => name,
            Self::Module(m) => m.name,
        }
    }
}

pub(crate) struct Rename {
    pub receiver: &'static str,
    pub name: &'static str,
    pub pattern: &'static str,
    pub replacement: Replacement,
}

pub(crate) enum Replacement {
    Rewrite(&'static str),
    Manual(&'static str),
}

impl Rename {
    /// The canonical call of a plain rename.
    pub(crate) fn canonical(&self) -> Option<(Option<&'static str>, &'static str)> {
        let Rewrite(template) = self.replacement else {
            return None;
        };
        canonical(self.receiver, self.pattern, template)
    }
}

use Replacement::{Manual, Rewrite};
include!("builtin_data.rs");

/// The builtin's overloads, in declaration order.
pub(crate) fn functions(name: &str) -> Option<&'static [Function]> {
    let index = GLOBALS.binary_search_by(|(key, _)| key.cmp(&name)).ok()?;
    GLOBALS.get(index).map(|&(_, functions)| functions)
}

/// A builtin namespace's position in the prelude.
pub(crate) fn module_index(name: &str) -> Option<usize> {
    MODULES.iter().position(|module| module.name == name)
}

/// The receiver patterns for a base, in declaration order.
pub(crate) fn classes(base: &str) -> &'static [Class] {
    CLASSES
        .binary_search_by(|(key, _)| key.cmp(&base))
        .ok()
        .and_then(|index| CLASSES.get(index))
        .map_or(&[], |&(_, classes)| classes)
}

/// Whether a base or any of its receiver patterns declares the member.
pub(crate) fn declares(base: &str, name: &str) -> bool {
    classes(base)
        .iter()
        .any(|class| class.members.iter().any(|member| member.name() == name))
}

/// Whether any receiver pattern declares the member.
pub(crate) fn declared_anywhere(name: &str) -> bool {
    CLASSES.iter().any(|(_, classes)| {
        classes
            .iter()
            .any(|class| class.members.iter().any(|member| member.name() == name))
    })
}

/// The type an alias names.
pub(crate) fn alias(name: &str) -> Option<&'static Type> {
    let index = ALIASES.binary_search_by(|(key, ..)| key.cmp(&name)).ok()?;
    ALIASES.get(index).map(|(_, ty, _)| ty)
}

/// The alias names and their source spelling for runtime type resolution.
pub(super) fn alias_sources() -> impl Iterator<Item = (&'static str, &'static str)> {
    ALIASES.iter().map(|&(name, _, source)| (name, source))
}

/// Whether the prelude declares this name as a value.
pub(crate) fn declares_value(name: &str) -> bool {
    functions(name).is_some() || module_index(name).is_some() || CONSTANTS.contains(&name)
}

/// The first rename of this spelling for this receiver, in file order.
pub(crate) fn rename(receiver: &str, name: &str) -> Option<&'static Rename> {
    let index = RENAME_INDEX
        .binary_search_by(|r| (r.receiver, r.name).cmp(&(receiver, name)))
        .ok()?;
    RENAME_INDEX.get(index).copied()
}

/// Whether a receiver has any removed spellings.
pub(crate) fn has_renames(receiver: &str) -> bool {
    RENAME_INDEX
        .binary_search_by(|r| r.receiver.cmp(receiver))
        .is_ok()
}
