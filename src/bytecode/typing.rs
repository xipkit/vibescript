//! The typed declarations a program makes beside its syntax tree: type
//! aliases, typed block parameters and instance-variable declarations.

use super::aliases::Aliases;
use crate::{
    Result,
    compilation::{Buffer, Work},
    syntax::{BlockParam, Stmt, TypeAlias, typed::Additions, typed::Ivar},
};
use std::collections::HashMap;

pub(super) struct Typing {
    pub aliases: Aliases,
    pending_aliases: Buffer<(Option<u32>, TypeAlias)>,
    /// Namespace index by declaring module/class source offset.
    namespace_offsets: HashMap<u32, usize>,
    /// Instance variables waiting for alias resolution before compiling types.
    pending_ivars: Vec<(usize, Vec<Ivar>)>,
    /// Typed block parameters, by the offset of their function's `def`.
    blocks: Vec<(u32, BlockParam)>,
    /// Instance-variable declarations, by the declaring class's offset.
    ivars: Vec<(u32, Ivar)>,
    /// Their default assignments, by the declaring class's offset.
    defaults: Vec<(u32, Stmt)>,
    /// The default assignments each constructor runs before its parameters
    /// bind, by function index.
    pub prologues: HashMap<usize, Vec<Stmt>>,
}

impl Typing {
    /// Collects a program's typed declarations before its modules are
    /// registered. Call [`Self::resolve_aliases`] once `Program::namespaces`
    /// is populated.
    pub fn new(additions: Additions, work: &dyn Work) -> Result<Self> {
        let Additions {
            blocks,
            aliases,
            ivars,
            defaults,
            // The checker types class variables; their assignments stay in
            // the class body.
            class_vars: _,
        } = additions;
        let mut blocks: Vec<_> = blocks.into_iter().collect();
        work.charge(blocks.len())?;
        blocks.sort_by_key(|(offset, _)| *offset);
        Ok(Self {
            aliases: Aliases::default(),
            pending_aliases: aliases,
            namespace_offsets: HashMap::new(),
            pending_ivars: Vec::new(),
            blocks,
            ivars: ivars.into_iter().collect(),
            defaults: defaults.into_iter().collect(),
            prologues: HashMap::new(),
        })
    }

    /// Records the namespace index assigned to the module/class at `offset`
    /// and defers compiling its instance-variable types until aliases resolve.
    pub fn record_namespace(&mut self, offset: u32, index: usize, ivars: Vec<Ivar>) {
        self.namespace_offsets.insert(offset, index);
        if !ivars.is_empty() {
            self.pending_ivars.push((index, ivars));
        }
    }

    /// Resolves type aliases once all namespaces have been registered,
    /// returning deferred instance-variable declarations to compile.
    pub fn resolve_aliases(
        &mut self,
        namespaces: &[std::sync::Arc<crate::namespace::Definition>],
        classes: HashMap<String, Option<u32>>,
        declared: impl Fn(&str) -> bool,
        work: &dyn Work,
    ) -> Result<Vec<(usize, Vec<Ivar>)>> {
        let aliases = std::mem::take(&mut self.pending_aliases);
        self.aliases = Aliases::new(
            aliases,
            &self.namespace_offsets,
            namespaces,
            classes,
            declared,
            work,
        )?;
        Ok(std::mem::take(&mut self.pending_ivars))
    }

    /// The typed block parameter of the function whose `def` is at `offset`.
    pub fn block(&self, offset: u32) -> Option<&BlockParam> {
        let index = self
            .blocks
            .binary_search_by_key(&offset, |(offset, _)| *offset)
            .ok()?;
        Some(&self.blocks.get(index)?.1)
    }

    /// Takes the instance variables the class at `offset` declares and the
    /// assignments of their defaults.
    pub fn class(&mut self, offset: u32) -> (Vec<Ivar>, Vec<Stmt>) {
        if self.ivars.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let (ivars, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.ivars)
            .into_iter()
            .partition(|(owner, _)| *owner == offset);
        self.ivars = rest;
        let (defaults, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.defaults)
            .into_iter()
            .partition(|(owner, _)| *owner == offset);
        self.defaults = rest;
        (
            ivars.into_iter().map(|(_, ivar)| ivar).collect(),
            defaults.into_iter().map(|(_, stmt)| stmt).collect(),
        )
    }
}
