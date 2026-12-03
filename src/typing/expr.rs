//! Checks expressions: literals, names, operators, indexing, conditionals,
//! `case` and `begin`/`rescue`.

use super::{
    Checker,
    assigns::TrySpans,
    check::{Purpose, Want, is_constant},
    counted::ScratchVec,
    flow::{Branch, VarState},
    program::{FnId, NsId},
    sigs,
    ty::{Field, Kind, Ty},
};
use crate::{
    checked::Checked as _,
    diagnostic::{Code, Diagnostic, Edit, Fix, Span},
    syntax::{Expr, Node, Stmt, Try, When},
    value::Kind as ValueKind,
};

impl<'a> Checker<'a> {
    /// The type of an expression. `hint` is the type the position expects,
    /// which gives `nil`, empty literals and symbols naming enum members
    /// their type; it is not checked here.
    pub(super) fn expr(&mut self, expr: &'a Expr, hint: Option<Ty>) -> Ty {
        self.expr_want(expr, Want::Infer(hint))
    }

    /// Checks that an expression's value is assignable to `expected`,
    /// reporting at the innermost expression that produces the value.
    pub(super) fn expr_against(&mut self, expr: &'a Expr, expected: Ty, purpose: &Purpose) -> Ty {
        // The names its caller copied into the purpose are held while the
        // value is checked.
        let Some(held) = self.hold(super::meter::Heap::heap(purpose)) else {
            return Ty::ERROR;
        };
        let ty = self.expr_against_held(expr, expected, purpose);
        self.release(held);
        ty
    }

    /// [`Self::expr_against`] for a caller that holds what `purpose`
    /// copies.
    pub(super) fn expr_against_held(
        &mut self,
        expr: &'a Expr,
        expected: Ty,
        purpose: &Purpose,
    ) -> Ty {
        match &expr.node {
            Node::Conditional(..) | Node::Case(..) | Node::Try(_) | Node::Compound(_) => {
                // The purpose, and its room on the stack, are counted as it
                // is kept; a check the budget stops checks no more.
                let owned = purpose.copied_bytes();
                if self.purposes.reserve_with(1, owned).is_err() {
                    return Ty::ERROR;
                }
                self.purposes.push_within(purpose.clone());
                let ty = self.expr_want(expr, Want::Check(expected));
                self.purposes.pop();
                ty
            }
            _ => {
                let ty = self.expr_want(expr, Want::Infer(Some(expected)));
                if !self.types.assignable(ty, expected) {
                    let span = self.spans.expr(expr);
                    self.mismatch_at(expr, span, expected, ty, purpose);
                }
                ty
            }
        }
    }

    /// Reports a mismatch at `expr`, offering `fetch` for an index whose
    /// result must not be nil.
    fn mismatch_at(
        &mut self,
        expr: &'a Expr,
        span: Span,
        expected: Ty,
        found: Ty,
        purpose: &Purpose,
    ) {
        let before = self.diagnostics.len();
        self.mismatch(span, expected, found, purpose);
        if self.diagnostics.len() > before {
            if let Some(fix) = self.fetch_fix(expr, found, expected) {
                // The fix, with one more place in its diagnostic's list,
                // is counted with the checker's growth before it is kept.
                if self.grow(std::mem::size_of::<Fix>() + super::meter::Heap::heap(&fix)) {
                    return;
                }
                let Some(diagnostic) = self.diagnostics.last_mut() else {
                    return;
                };
                let fixes = &mut diagnostic.fixes;
                fixes.reserve_exact(1);
                fixes.push(fix);
            }
        }
    }

    /// For `x[i]` whose type is `T?` where `T` is expected, the rewrite to
    /// `x.fetch(i)`.
    pub(super) fn fetch_fix(&mut self, expr: &'a Expr, found: Ty, expected: Ty) -> Option<Fix> {
        let Node::Index(receiver, selectors) = &expr.node else {
            return None;
        };
        // `fetch` reads a copy, which a write through it would change.
        if self.in_write_chain(expr) {
            return None;
        }
        if selectors.len() != 1 || !self.types.has_nil(found) {
            return None;
        }
        let receiver_ty = self
            .fetch_receivers
            .get(&super::key(expr))
            .copied()
            .flatten()?;
        let fetched = match self.types.kind(receiver_ty) {
            Kind::Array(element) | Kind::Hash(element) => *element,
            Kind::MatchData => Ty::STRING,
            Kind::Shape(fields, _) => {
                let Node::Literal(key) = &selectors.first()?.node else {
                    return None;
                };
                let key = key.as_bytes()?;
                self.types.field(fields, key)?.ty
            }
            _ => return None,
        };
        // Nullable collection elements stay nullable even when fetch finds them.
        if !self.types.assignable(fetched, expected) {
            return None;
        }
        let without = self.types.without_nil(found);
        if without == Ty::NEVER || !self.types.assignable(without, expected) {
            return None;
        }
        let brackets = self.spans.index_brackets(receiver, expr)?;
        let selector = self.spans.expr(selectors.first()?);
        let text = self.source.get(selector.start..selector.end)?;
        // Each text spells the key; the message, once written, is held
        // while the replacement is.
        let message = text!(
            self,
            "read it with `fetch({text})`, which raises when it is missing"
        );
        let held = self.hold(message.capacity())?;
        let replacement = text!(self, ".fetch({text})");
        self.release(held);
        Some(Fix::edits(
            message,
            vec![Edit {
                span: brackets,
                replacement,
            }],
        ))
    }

    pub(super) fn expr_want(&mut self, expr: &'a Expr, want: Want) -> Ty {
        if self.meter.charge(1) || self.over_budget() {
            return Ty::ERROR;
        }
        if super::too_tall(expr.height()) {
            let span = self.spans.expr(expr);
            self.too_deep(span);
            return Ty::ANY;
        }
        let key = std::ptr::from_ref(expr) as usize;
        if let Some(memo) = self.memo.get() {
            if memo.replay {
                if let Some(&ty) = memo.types.get(&key) {
                    return ty;
                }
            }
        }
        let ty = self.expr_uncached(expr, want);
        let tables = self.meter.tables();
        if let Some(memo) = self.memo.get_mut() {
            // A type the budget refuses room for is not recorded: the
            // check has stopped, and replays nothing more.
            if !memo.replay && memo.types.insert(tables, key, ty).is_err() {
                self.stopped = true;
            }
        }
        // A discarded compound form reports no value, although it has one.
        let reported = !matches!(want, Want::Discard)
            || !matches!(
                expr.node,
                Node::Compound(_)
                    | Node::Try(_)
                    | Node::Conditional(..)
                    | Node::Case(..)
                    | Node::Yield(_)
            );
        if reported {
            let plain = self.types.plain(ty);
            let number = match ty {
                Ty::INT => Some(super::Number::Int),
                Ty::FLOAT => Some(super::Number::Float),
                _ => None,
            };
            self.facts
                .record_value(self.meter.tables(), expr, plain, number);
        }
        ty
    }

    fn expr_uncached(&mut self, expr: &'a Expr, want: Want) -> Ty {
        let hint = want.hint();
        match &expr.node {
            Node::Integer(_) | Node::BigInteger(..) => Ty::INT,
            Node::Literal(value) => self.literal(expr, value, hint),
            Node::Template(parts, symbol) => {
                for part in parts.iter() {
                    self.expr(part, None);
                }
                if *symbol { Ty::SYMBOL } else { Ty::STRING }
            }
            Node::Regex(..) => Ty::REGEX,
            Node::Var(name) => self.variable(expr, name),
            Node::Array(items) => self.array_literal(items, hint),
            Node::Hash(entries) => self.hash_literal(expr, entries, hint),
            Node::Shape(ty, fallback, names) => {
                self.shape_literal(expr, ty, fallback.as_deref(), names, hint)
            }
            Node::Unary(op, value) => self.unary(expr, op, value),
            Node::Binary(op, left, right) => self.binary(expr, op, left, right),
            Node::Range(start, end, _) => {
                // A range counts integers; float endpoints convert.
                for bound in [start, end].into_iter().flatten() {
                    let ty = self.expr(bound, None);
                    if self.operand(bound, ty) && !self.types.assignable(ty, Ty::NUMBER) {
                        let span = self.spans.expr(bound);
                        self.mismatch(span, Ty::NUMBER, ty, &Purpose::Operand);
                    }
                }
                Ty::RANGE
            }
            Node::Conditional(branches, alternate) => self.conditional(branches, alternate, want),
            Node::Case(subject, whens, alternate) => {
                self.case(expr, subject.as_deref(), whens, alternate.as_deref(), want)
            }
            Node::Compound(stmt) => self.stmt(stmt, want),
            Node::Try(attempt) => self.attempt(attempt, want),
            Node::Call(name, args, _) => self.call_name(expr, name, args, None),
            Node::ComputedCall(receiver, args) => self.computed_call(expr, receiver, args, None),
            Node::BlockCall(call, block) => self.block_call(expr, call, block),
            Node::Yield(args) => self.yield_expr(expr, args, want),
            Node::Member(receiver, name) => {
                self.method_call(expr, receiver, name, &[], None, false)
            }
            Node::SafeMember(receiver, name) => {
                self.method_call(expr, receiver, name, &[], None, true)
            }
            Node::Method(receiver, name, args, _) => {
                self.method_call(expr, receiver, name, args, None, false)
            }
            Node::SafeMethod(receiver, name, args, _) => {
                self.method_call(expr, receiver, name, args, None, true)
            }
            Node::Scope(receiver, name, args) => {
                self.scope(expr, receiver, name, args.as_deref(), None)
            }
            Node::Index(receiver, selectors) => self.index(expr, receiver, selectors),
        }
    }

    fn literal(&mut self, expr: &'a Expr, value: &crate::Value, hint: Option<Ty>) -> Ty {
        match &value.0 {
            ValueKind::Nil => Ty::NIL,
            ValueKind::Bool(_) => Ty::BOOL,
            ValueKind::Int(_) | ValueKind::Big(_) => Ty::INT,
            ValueKind::Float(_) => Ty::FLOAT,
            ValueKind::Bytes(_) => Ty::STRING,
            ValueKind::Symbol(_) if hint.is_none() => Ty::SYMBOL,
            ValueKind::Symbol(symbol) => {
                // A name that is not UTF-8 is copied with a replacement of
                // up to three bytes for each byte, counted before it is.
                if std::str::from_utf8(symbol.data()).is_err()
                    && self.transient(3 * symbol.data().len())
                {
                    return Ty::ERROR;
                }
                let name = String::from_utf8_lossy(symbol.data());
                self.symbol_literal(expr, &name, hint)
            }
            _ => Ty::ANY,
        }
    }

    /// A symbol literal: an enum member or a literal symbol where the hint
    /// expects one, otherwise a symbol.
    fn symbol_literal(&mut self, expr: &Expr, name: &str, hint: Option<Ty>) -> Ty {
        let Some(hint) = hint else {
            return Ty::SYMBOL;
        };
        // The hint's alternatives are a step for each 64 of them, and each
        // enum's members, searched for the symbol, a step more, charged
        // before the search, which may end at any of them.
        let alternatives = self.types.members(hint);
        if self.types.work(alternatives.len()) {
            return Ty::ERROR;
        }
        let mut enum_hint = None;
        let mut enum_count = 0_usize;
        for &alternative in &alternatives {
            match &*self.types.shared(alternative) {
                Kind::SymbolLit(literal) if &**literal == name => return alternative,
                Kind::Symbol | Kind::Any => return Ty::SYMBOL,
                Kind::EnumValue(id) => {
                    if self.meter.charge(1) {
                        return Ty::ERROR;
                    }
                    if self
                        .program
                        .enumeration(*id)
                        .is_some_and(|decl| decl.symbol(name).is_some())
                    {
                        if let Some(why) = self.symbols_stay {
                            self.enum_symbol(expr, *id, name, why);
                        }
                        return alternative;
                    }
                    enum_hint = Some(*id);
                    enum_count += 1;
                }
                _ => (),
            }
        }
        if let (1, Some(id)) = (enum_count, enum_hint) {
            let Some(decl) = self.program.enumeration(id).cloned() else {
                return Ty::ERROR;
            };
            if self.types.work(decl.symbols.len()) || self.over_budget() {
                return Ty::ERROR;
            }
            let (members, _) = super::listed(&self.meter, &decl.symbols, |out, symbol| {
                out.push(':');
                out.push_str(symbol);
            });
            if self.halted() {
                return Ty::ERROR;
            }
            let enum_name = &decl.name;
            let span = self.spans.expr(expr);
            self.report(Diagnostic::error(
                Code::UNKNOWN_ENUM_MEMBER,
                span,
                text!(
                    self,
                    "`:{name}` is not a member of `{enum_name}`, whose members are {members}"
                ),
            ));
            return Ty::ERROR;
        }
        Ty::SYMBOL
    }

    fn variable(&mut self, expr: &'a Expr, name: &str) -> Ty {
        if name == "self" {
            let span = self.spans.expr(expr);
            self.self_escapes(span);
            return self.self_type();
        }
        if name.starts_with("@@") {
            let key = (self.frame.owner, self.copy(name));
            if let Some(&ty) = self.constants.get(&key) {
                return ty;
            }
            let span = self.spans.expr(expr);
            self.report(Diagnostic::error(
                Code::UNDECLARED_IVAR,
                span,
                if self.frame.owner.is_none() {
                    text!(self, "class variable `{name}` is outside a class")
                } else { text!(self,
                    "class variable `{name}` is not declared; declare it in the class body, as in `{name}: T = value`"
                ) },
            ));
            return Ty::ERROR;
        }
        if let Some(ivar) = name.strip_prefix('@') {
            let span = self.spans.expr(expr);
            if !self.frame.instance {
                // Namespace state is not typed; it keeps its runtime checks.
                return Ty::ANY;
            }
            self.read_ivar(ivar, span);
            return self.ivar_type(ivar, span).unwrap_or(Ty::ERROR);
        }
        if let Some(id) = self.local(name) {
            let state = self.frame.flow.get(id);
            self.shared_read(id, name);
            if !state.assigned && self.frame.flow.live {
                let span = self.spans.expr(expr);
                let declared = self.frame.local(id).map_or(0, |local| local.offset);
                self.report(
                    Diagnostic::error(
                        Code::UNASSIGNED_LOCAL,
                        span,
                        text!(
                            self,
                            "`{name}` is not assigned on every path that reaches this read"
                        ),
                    )
                    .with_label(self.spans.token(declared), "first assigned here"),
                );
                // Report once per local.
                self.frame.flow.set(
                    id,
                    super::flow::VarState {
                        assigned: true,
                        ..state
                    },
                );
            }
            return state.ty;
        }
        if name == "block_given?" {
            return Ty::BOOL;
        }
        if is_constant(name) {
            if let Some(ns) = self.frame.owner {
                if let Some(&ty) = self.constants.get(&(Some(ns), self.copy(name))) {
                    return ty;
                }
                let namespace = self.program.namespace(ns);
                if let Some(&child) = namespace.and_then(|ns| ns.children.get(name)) {
                    return self.types.intern(Kind::Namespace(child));
                }
            }
        }
        if let Some(&ty) = self.program.declared.get(name) {
            return ty;
        }
        if let Some(ty) = self.declaration(name) {
            return ty;
        }
        if let Some(&id) = self.modules.aliases.get(name) {
            return self.exports_type(id);
        }
        if is_constant(name) {
            if let Some(ty) = self.constant(name, self.frame.owner) {
                return ty;
            }
        }
        self.call_name(expr, name, &[], None)
    }

    /// A top-level class, module or enum by name, in any case.
    fn declaration(&mut self, name: &str) -> Option<Ty> {
        if let Some(&id) = self.program.enum_names.get(name) {
            return Some(self.types.intern(Kind::EnumType(id)));
        }
        let ns = *self.program.roots.get(name)?;
        Some(self.types.intern(Kind::Namespace(ns)))
    }

    /// The type of `self` in the current function.
    pub(super) fn self_type(&mut self) -> Ty {
        match (self.frame.owner, self.frame.instance) {
            (Some(ns), true) => self.types.intern(Kind::Instance(ns)),
            (Some(ns), false) => self.types.intern(Kind::Namespace(ns)),
            (None, _) => Ty::ANY,
        }
    }

    /// A capitalized name: a constant, class, module, enum or builtin
    /// namespace visible from `scope`.
    pub(super) fn constant(&mut self, name: &str, scope: Option<NsId>) -> Option<Ty> {
        let mut current = scope;
        while let Some(ns) = current {
            if let Some(&ty) = self.constants.get(&(Some(ns), self.copy(name))) {
                return Some(ty);
            }
            let namespace = self.program.namespace(ns)?;
            if let Some(&child) = namespace.children.get(name) {
                return Some(self.types.intern(Kind::Namespace(child)));
            }
            current = namespace.parent;
        }
        if let Some(&ns) = self.program.roots.get(name) {
            return Some(self.types.intern(Kind::Namespace(ns)));
        }
        if let Some(&id) = self.program.enum_names.get(name) {
            return Some(self.types.intern(Kind::EnumType(id)));
        }
        if let Some(index) = crate::signatures::builtins::module_index(name)
            .and_then(|index| u32::try_from(index).ok())
        {
            return Some(self.types.intern(Kind::Builtin(index)));
        }
        self.constants.get(&(None, self.copy(name))).copied()
    }

    // Literals ---------------------------------------------------------

    /// The alternative of a hint that fits a literal of the given form.
    fn literal_hint(&mut self, hint: Option<Ty>, fits: impl Fn(&Kind) -> bool) -> Option<Ty> {
        let hint = hint?;
        self.types
            .members(hint)
            .into_iter()
            .find(|&alternative| fits(self.types.kind(alternative)))
    }

    fn array_literal(&mut self, items: &'a [Expr], hint: Option<Ty>) -> Ty {
        if let Some(hint) = hint {
            // The hint's lists, in a list counted while it lives, since
            // checking the items against them checks what they hold.
            let mut alternatives = ScratchVec::new(&self.meter);
            for ty in self.types.members(hint) {
                if matches!(self.types.kind(ty), Kind::Array(_) | Kind::Tuple(_)) {
                    alternatives.add(ty);
                }
            }
            if alternatives.len() > 1 {
                let Some(held) = self.hold(2 * types_bytes(items.len())) else {
                    return Ty::ERROR;
                };
                let mut values = Vec::with_capacity(items.len());
                for (index, item) in items.iter().enumerate() {
                    // A check an item stops lists no more hints.
                    if self.halted() {
                        self.release(held);
                        return Ty::ERROR;
                    }
                    // The item's hints are dropped before it is checked.
                    let element = {
                        let hints: Vec<Ty> = alternatives
                            .iter()
                            .filter_map(|&ty| match self.types.kind(ty) {
                                Kind::Array(element) => Some(*element),
                                Kind::Tuple(elements) => elements.get(index).copied(),
                                _ => None,
                            })
                            .collect();
                        self.types.union(&hints)
                    };
                    values.push(self.expr(item, Some(element)));
                }
                let tuple = self.types.tuple(values.clone());
                let fitting = alternatives
                    .iter()
                    .copied()
                    .find(|&alternative| self.types.assignable(tuple, alternative));
                let result = match fitting {
                    Some(alternative) => alternative,
                    None => {
                        let element = self.types.union(&values);
                        self.types.array(element)
                    }
                };
                self.release(held);
                return result;
            }
        }
        let hint = self.literal_hint(hint, |kind| {
            matches!(kind, Kind::Array(_) | Kind::Tuple(_) | Kind::Any)
        });
        let shared = hint.map(|hint| (hint, self.types.shared(hint)));
        match shared.as_ref().map(|(hint, kind)| (*hint, &**kind)) {
            Some((hint, Kind::Tuple(elements))) if elements.len() == items.len() => {
                if self.types.has_var(hint) {
                    let Some(held) = self.hold(types_bytes(items.len())) else {
                        return Ty::ERROR;
                    };
                    let actual = items
                        .iter()
                        .zip(elements.iter())
                        .map(|(item, &element)| self.expr(item, Some(element)))
                        .collect();
                    let tuple = self.types.tuple(actual);
                    self.release(held);
                    return tuple;
                }
                for (item, &element) in items.iter().zip(elements.iter()) {
                    self.expr_against(item, element, &Purpose::Element);
                }
                hint
            }
            Some((hint, Kind::Array(element))) => {
                if self.types.has_var(hint) {
                    let Some(held) = self.hold(types_bytes(items.len())) else {
                        return Ty::ERROR;
                    };
                    let actual: Vec<Ty> = items
                        .iter()
                        .map(|item| self.expr(item, Some(*element)))
                        .collect();
                    let element = self.types.union(&actual);
                    self.release(held);
                    return self.types.array(element);
                }
                for item in items {
                    self.expr_against(item, *element, &Purpose::Element);
                }
                hint
            }
            _ => {
                let Some(held) = self.hold(types_bytes(items.len())) else {
                    return Ty::ERROR;
                };
                let types: Vec<Ty> = items.iter().map(|item| self.expr(item, None)).collect();
                let element = self.types.union(&types);
                self.release(held);
                self.types.array(element)
            }
        }
    }

    /// The shapes among `hint`'s alternatives a literal with `entries` may
    /// be checked against: those whose fields its keys fit, preferring
    /// those that declare no field the literal leaves out, and of them the
    /// widest, which accepts the values the others do, when there is one.
    /// They are listed in a list counted while it lives, since checking
    /// the literal against them checks what its entries hold.
    fn fitting_shapes(
        &mut self,
        entries: &[(crate::compilation::Bytes, Expr)],
        hint: Option<Ty>,
    ) -> ScratchVec<Ty> {
        let mut exact = ScratchVec::new(&self.meter);
        let mut loose = ScratchVec::new(&self.meter);
        let Some(hint) = hint else {
            return exact;
        };
        for alternative in self.types.members(hint) {
            if self.halted() {
                return ScratchVec::new(&self.meter);
            }
            let shared = self.types.shared(alternative);
            let Kind::Shape(fields, open) = &*shared else {
                continue;
            };
            let Some(given) = self.given_fields(fields, *open, entries) else {
                continue;
            };
            let required = fields
                .iter()
                .zip(given.iter())
                .all(|(field, &given)| field.optional || given);
            if !required {
                continue;
            }
            if given.iter().all(|&given| given) {
                exact.add(alternative);
            } else {
                loose.add(alternative);
            }
        }
        let candidates = if exact.is_empty() { loose } else { exact };
        // Each candidate is compared with each other, a step for each 64
        // comparisons, since a relation decided before is charged nothing.
        if self
            .types
            .work(candidates.len().saturating_mul(candidates.len()))
        {
            return ScratchVec::new(&self.meter);
        }
        let widest = candidates.iter().copied().find(|&wide| {
            candidates
                .iter()
                .all(|&other| self.types.assignable(other, wide))
        });
        match widest {
            Some(widest) => {
                let mut widest_only = ScratchVec::new(&self.meter);
                widest_only.add(widest);
                widest_only
            }
            None => candidates,
        }
    }

    /// Which of a shape's `fields` a literal with `entries` gives, found by
    /// searching the sorted fields for each key, so the keys need no table
    /// of their own; `None` when a key names no field of a closed shape,
    /// or the check stopped at its budget.
    fn given_fields(
        &mut self,
        fields: &[Field],
        open: bool,
        entries: &[(crate::compilation::Bytes, Expr)],
    ) -> Option<ScratchVec<bool>> {
        if self.types.work(fields.len() + entries.len()) {
            return None;
        }
        let mut given = ScratchVec::new(&self.meter);
        given.reserve(fields.len()).ok()?;
        for _ in fields {
            given.push_within(false);
        }
        for (index, (key, _)) in entries.iter().enumerate() {
            if index % 4096 == 4095 && self.over_budget() {
                return None;
            }
            match super::counted::find_bytes(&self.meter, fields, key, |field| {
                field.name.as_bytes()
            })
            .ok()?
            {
                Some(at) => *self.meter.found(given.at_mut(at))? = true,
                None if open => (),
                None => return None,
            }
        }
        (!self.types.stopped()).then_some(given)
    }

    /// Types a record literal that fits several shapes, none of which
    /// accepts all the others' values: each value against the union of the
    /// fields' types, and the literal as the first of the shapes that
    /// accepts its values, or as its own shape when none does.
    fn record_of_shapes(
        &mut self,
        entries: &'a [(crate::compilation::Bytes, Expr)],
        shapes: &[Ty],
    ) -> Ty {
        let mut fields = ScratchVec::new(&self.meter);
        if fields.reserve(entries.len()).is_err() {
            return Ty::ERROR;
        }
        for (key, entry) in entries {
            // A check an entry stops lists no more hints nor names.
            if self.halted() {
                return Ty::ERROR;
            }
            // The entry's hints are dropped before it is checked.
            let hint = {
                let hints: Vec<Ty> = shapes
                    .iter()
                    .filter_map(|&shape| match self.types.kind(shape) {
                        Kind::Shape(fields, _) => {
                            self.types.field(fields, key).map(|field| field.ty)
                        }
                        _ => None,
                    })
                    .collect();
                (!hints.is_empty()).then(|| self.types.union(&hints))
            };
            let ty = self.expr(entry, hint);
            fields.add(Field {
                name: super::counted::lossy(key, &self.meter).into(),
                ty,
                optional: false,
            });
        }
        // The fields move into the type table, which holds them from here.
        let actual = self.types.shape(fields.into_vec(), false);
        shapes
            .iter()
            .copied()
            .find(|&shape| self.types.assignable(actual, shape))
            .unwrap_or(actual)
    }

    fn hash_literal(
        &mut self,
        expr: &'a Expr,
        entries: &'a [(crate::compilation::Bytes, Expr)],
        hint: Option<Ty>,
    ) -> Ty {
        let shapes = self.fitting_shapes(entries, hint);
        if shapes.len() > 1 {
            return self.record_of_shapes(entries, &shapes);
        }
        let hint = shapes.first().copied().or_else(|| {
            self.literal_hint(hint, |kind| {
                matches!(
                    kind,
                    Kind::Hash(_) | Kind::Shape(..) | Kind::Any | Kind::EmptyHash
                )
            })
        });
        let shared = hint.map(|hint| (hint, self.types.shared(hint)));
        match shared.as_ref().map(|(hint, kind)| (*hint, &**kind)) {
            Some((hint, Kind::Hash(value))) => {
                if self.types.has_var(hint) {
                    let Some(held) = self.hold(types_bytes(entries.len())) else {
                        return Ty::ERROR;
                    };
                    let actual: Vec<Ty> = entries
                        .iter()
                        .map(|(_, entry)| self.expr(entry, Some(*value)))
                        .collect();
                    let value = self.types.union(&actual);
                    self.release(held);
                    return self.types.hash(value);
                }
                for (_, entry) in entries {
                    self.expr_against(entry, *value, &Purpose::Element);
                }
                hint
            }
            Some((hint, Kind::Shape(fields, open))) => {
                // Which fields the literal gives, by position, and its
                // values' types, which name its own shape only if it lacks
                // one.
                let Some(held) = self.hold(fields.len() + types_bytes(entries.len())) else {
                    return Ty::ERROR;
                };
                let mut present = vec![false; fields.len()];
                let mut types = Vec::with_capacity(entries.len());
                for (key, entry) in entries {
                    // A check past its budget names no more fields.
                    if self.halted() {
                        self.release(held);
                        return Ty::ERROR;
                    }
                    let key = super::counted::lossy(key, &self.meter);
                    let Some(key_held) = self.hold(key.capacity()) else {
                        self.release(held);
                        return Ty::ERROR;
                    };
                    match super::counted::find_bytes(&self.meter, fields, key.as_bytes(), |field| {
                        field.name.as_bytes()
                    }) {
                        Ok(Some(index)) => {
                            let Some(expected) =
                                self.meter.found(fields.at(index)).map(|field| field.ty)
                            else {
                                break;
                            };
                            types.push(self.expr_against_held(
                                entry,
                                expected,
                                &Purpose::Field(key),
                            ));
                            if let Some(present) = present.get_mut(index) {
                                *present = true;
                            }
                        }
                        Ok(None) => {
                            types.push(self.expr(entry, None));
                            if !open {
                                let span = self.spans.expr(entry);
                                let shape = self.types.display(hint);
                                self.report(Diagnostic::error(
                                    Code::UNKNOWN_FIELD,
                                    span,
                                    text!(self, "{shape} has no field `{key}`"),
                                ));
                            }
                        }
                        Err(_) => {
                            self.release(key_held);
                            self.release(held);
                            return Ty::ERROR;
                        }
                    }
                    self.release(key_held);
                }
                let (missing, count) = super::listed(
                    &self.meter,
                    fields
                        .iter()
                        .zip(&present)
                        .take_while(|_| !self.meter.charge(1))
                        .filter(|(field, present)| !field.optional && !**present),
                    |out, (field, _)| out.write(format_args!("`{}`", field.name)),
                );
                if self.halted() {
                    self.release(held);
                    return Ty::ERROR;
                }
                if count == 0 {
                    self.release(held);
                } else {
                    let span = self.spans.expr(expr);
                    let shape = self.types.display(hint);
                    let mut actual = ScratchVec::new(&self.meter);
                    if actual.reserve(entries.len()).is_err() {
                        self.release(held);
                        return Ty::ERROR;
                    }
                    for ((key, _), ty) in entries.iter().zip(types) {
                        if self.halted() {
                            self.release(held);
                            return Ty::ERROR;
                        }
                        actual.add(Field {
                            name: super::counted::lossy(key, &self.meter).into(),
                            ty,
                            optional: false,
                        });
                    }
                    let found = self.types.shape(actual.into_vec(), false);
                    let found = self.types.display(found);
                    self.report(
                        Diagnostic::error(
                            Code::TYPE_MISMATCH,
                            span,
                            text!(self, "this hash lacks {missing} that {shape} requires"),
                        )
                        .with_types(shape, found),
                    );
                    self.release(held);
                    return Ty::ERROR;
                }
                hint
            }
            Some((hint, Kind::EmptyHash)) if entries.is_empty() => hint,
            _ => {
                if entries.is_empty() {
                    return Ty::EMPTY_HASH;
                }
                self.shape_of(entries)
            }
        }
    }

    /// The exact shape of a hash literal, checking each entry once.
    fn shape_of(&mut self, entries: &'a [(crate::compilation::Bytes, Expr)]) -> Ty {
        let mut fields = ScratchVec::new(&self.meter);
        if fields.reserve(entries.len()).is_err() {
            return Ty::ERROR;
        }
        for (key, entry) in entries {
            if self.halted() {
                return Ty::ERROR;
            }
            let ty = self.expr(entry, None);
            fields.add(Field {
                name: super::counted::lossy(key, &self.meter).into(),
                ty,
                optional: false,
            });
        }
        // The fields move into the type table, which holds them from here.
        self.types.shape(fields.into_vec(), false)
    }

    /// A braced group that is a type literal unless one of its names is a
    /// value in scope, in which case it is a hash.
    fn shape_literal(
        &mut self,
        expr: &'a Expr,
        ty: &'a crate::compilation::Type,
        fallback: Option<&'a Expr>,
        names: &[crate::compilation::Name],
        hint: Option<Ty>,
    ) -> Ty {
        if let Some(fallback) = fallback {
            let bound = names.iter().any(|name| self.value_name(name));
            if bound {
                return self.expr(fallback, hint);
            }
        }
        let described = self.annotation(ty, self.frame.owner, expr.offset as usize);
        self.types.type_lit(described)
    }

    /// Whether a name is a local or a function in scope, which makes a
    /// braced group that names it a hash rather than a type.
    fn value_name(&self, name: &str) -> bool {
        if self.local(name).is_some() {
            return true;
        }
        if let Some(ns) = self.frame.owner {
            let namespace = self.program.namespace(ns);
            if namespace.is_some_and(|namespace| {
                namespace.methods.contains_key(name) || namespace.statics.contains_key(name)
            }) {
                return true;
            }
        }
        self.program.functions.contains_key(name) || self.program.hosts.contains_key(name)
    }

    // Operators --------------------------------------------------------

    fn unary(&mut self, expr: &'a Expr, op: &str, value: &'a Expr) -> Ty {
        let ty = self.expr(value, None);
        if op == "!" {
            if ty != Ty::BOOL && ty != Ty::ERROR && ty != Ty::NEVER {
                let span = self.spans.expr(value);
                let found = self.types.display(ty);
                self.report(
                    Diagnostic::error(
                        Code::LOGICAL_NOT_BOOL,
                        span,
                        text!(self, "`!` takes a bool, found {found}"),
                    )
                    .with_types("bool", found),
                );
            }
            return Ty::BOOL;
        }
        if !self.operand(value, ty) {
            return Ty::ERROR;
        }
        if op == "*" {
            return ty;
        }
        let numeric = self.types.assignable(ty, Ty::NUMBER) || ty == Ty::DURATION;
        let string = op == "+" && ty == Ty::STRING;
        if numeric || string {
            return ty;
        }
        let span = self.spans.expr(expr);
        let found = self.types.display(ty);
        self.report(
            Diagnostic::error(
                Code::NO_OPERATOR,
                span,
                text!(self, "unary `{op}` is not defined for {found}"),
            )
            .with_types("number", found),
        );
        Ty::ERROR
    }

    /// Checks that an operand is neither `any` nor possibly `nil`.
    pub(super) fn operand(&mut self, expr: &'a Expr, ty: Ty) -> bool {
        self.usable(expr, ty, "using an operator on it")
    }

    /// Checks that a value is neither `any` nor possibly `nil` before
    /// `doing` something with it, such as "indexing it".
    pub(super) fn usable(&mut self, expr: &'a Expr, ty: Ty, doing: &str) -> bool {
        if ty == Ty::ERROR || ty == Ty::NEVER {
            return false;
        }
        if ty == Ty::ANY {
            let span = self.spans.expr(expr);
            self.report(Diagnostic::error(
                Code::ANY_USE,
                span,
                text!(self,
                    "this value has type any; narrow it with `is_type?`, `.as(T)` or `JSON.parse_as` before {doing}"
                ),
            ));
            return false;
        }
        if self.types.has_nil(ty) {
            let span = self.spans.expr(expr);
            let found = self.types.display(ty);
            let without = self.types.without_nil(ty);
            let mut diagnostic = Diagnostic::error(
                Code::OPTIONAL_USE,
                span,
                text!(
                    self,
                    "this value may be nil ({found}); test it with `!= nil` before {doing}"
                ),
            );
            if let Some(fix) = self.fetch_fix(expr, ty, without) {
                diagnostic = diagnostic.with_fix(fix);
            }
            self.report(diagnostic);
            return false;
        }
        true
    }

    fn binary(&mut self, expr: &'a Expr, op: &'static str, left: &'a Expr, right: &'a Expr) -> Ty {
        match op {
            "&&" | "||" => self.condition_value(expr),
            "==" | "!=" | "===" => {
                let lt = self.member_receiver(left, op);
                let rt = self.expr(right, None);
                if op != "===" {
                    self.equality_visibility(expr, op, lt);
                }
                // The runtime never finds an enum member equal to a symbol.
                for (member, other, value) in [(lt, rt, right), (rt, lt, left)] {
                    if let (Kind::EnumValue(id), true, Node::Literal(v)) = (
                        &*self.types.shared(member),
                        other == Ty::SYMBOL,
                        &value.node,
                    ) {
                        if let Some(symbol) = super::symbol_text(v) {
                            self.enum_symbol(value, *id, &symbol, "they never compare equal");
                        }
                    }
                }
                if op == "===" {
                    return Ty::BOOL;
                }
                // A class's own `==` or `!=` gives what its method returns,
                // `nil` without `-> T`; a `!=` the runtime answers by
                // negating `==` is a `bool`. Each instance the left operand
                // may be runs its class's method with the right operand, a
                // `nil` too, as in a nil test of an optional instance.
                // The alternatives are a step for each 64 of them, and each
                // method they run is checked once, found in a set of those
                // checked, counted while it lives.
                let alternatives = self.types.members(lt);
                if self.types.work(alternatives.len()) {
                    return Ty::ERROR;
                }
                let mut results = ScratchVec::new(&self.meter);
                let mut checked = super::counted::ScratchSet::new(&self.meter);
                for alternative in alternatives {
                    let Kind::Instance(ns) = *self.types.kind(alternative) else {
                        if results.push(Ty::BOOL).is_err() {
                            return Ty::ERROR;
                        }
                        continue;
                    };
                    let Some(namespace) = self.program.namespace(ns) else {
                        return Ty::ERROR;
                    };
                    let methods = &namespace.methods;
                    let (id, result) = match (methods.get(op), methods.get("==")) {
                        (Some(&id), _) => {
                            let function = self.program.function(id);
                            let result = function.and_then(|function| function.sig.result);
                            (id, result.unwrap_or(Ty::NIL))
                        }
                        // The runtime answers `!=` by negating the class's
                        // `==`, which takes the right operand.
                        (None, Some(&id)) if op == "!=" => (id, Ty::BOOL),
                        _ => {
                            if results.push(Ty::BOOL).is_err() {
                                return Ty::ERROR;
                            }
                            continue;
                        }
                    };
                    match checked.insert(id) {
                        Ok(true) => {
                            let span = self.spans.operator(expr.offset as usize);
                            self.operator_operand(id, rt, span);
                        }
                        Ok(false) => (),
                        Err(_) => return Ty::ERROR,
                    }
                    if results.push(result).is_err() {
                        return Ty::ERROR;
                    }
                }
                if checked.is_empty() {
                    return Ty::BOOL;
                }
                self.types.union(&results)
            }
            _ => {
                if op == "<<" {
                    self.mark_write_chain(left);
                }
                let lt = self.member_receiver(left, op);
                let hint = match op {
                    "<<" => self.types.element(lt),
                    _ => None,
                };
                // Appending to an array stores the value as it is.
                let stay = hint.map(|_| super::check::BUILTIN_SYMBOL);
                let rt = self.symbols(stay, |this| this.expr(right, hint));
                let span = self.spans.operator(expr.offset as usize);
                self.binary_types(op, lt, rt, span, Some((Some(left), right)))
            }
        }
    }

    /// Reports `==` or `!=` on an instance whose class hides the method the
    /// runtime calls: its own, or for `!=` without one, `==`.
    fn equality_visibility(&mut self, expr: &'a Expr, op: &str, left: Ty) {
        for alternative in self.types.members(left) {
            let Kind::Instance(ns) = *self.types.kind(alternative) else {
                continue;
            };
            let Some(namespace) = self.program.namespace(ns) else {
                return;
            };
            let methods = &namespace.methods;
            let (name, method) = match methods.get(op) {
                None if op == "!=" => ("==", methods.get("==")),
                method => (op, method),
            };
            if let Some(&id) = method {
                let span = self.spans.containing(expr.offset as usize);
                self.visibility(name, span, id, ns, true);
            }
        }
    }

    /// Checks `&&` and `||` outside a condition.
    fn condition_value(&mut self, expr: &'a Expr) -> Ty {
        let mark = self.frame.flow.mark();
        self.condition(expr);
        let branch = self.frame.flow.rollback(mark);
        let skipped = super::flow::Branch {
            live: true,
            changes: Vec::new(),
        };
        self.join(vec![branch, skipped]);
        Ty::BOOL
    }

    /// The result of a binary operator on operands of types `left` and
    /// `right`, reporting an operator that is not defined for them.
    pub(super) fn binary_types(
        &mut self,
        op: &str,
        left: Ty,
        right: Ty,
        span: Span,
        operands: Option<(Option<&'a Expr>, &'a Expr)>,
    ) -> Ty {
        if left == Ty::ERROR || right == Ty::ERROR {
            return Ty::ERROR;
        }
        if left == Ty::NEVER || right == Ty::NEVER {
            return Ty::NEVER;
        }
        if let Kind::Instance(ns) = *self.types.kind(left) {
            return self.operator_method(ns, op, left, right, span);
        }
        if let Some((left_expr, right_expr)) = operands {
            let left_ok = match left_expr {
                Some(left_expr) => self.operand(left_expr, left),
                None => left != Ty::ANY,
            };
            // `<<` stores its operand, which an `any` or optional element
            // type accepts as it is.
            let stored = op == "<<"
                && matches!(self.types.kind(left), Kind::Array(_))
                && self
                    .types
                    .element(left)
                    .is_some_and(|element| self.types.assignable(right, element));
            let right_ok = if (op == "%" && left == Ty::STRING) || stored {
                true
            } else {
                self.operand(right_expr, right)
            };
            if !left_ok || !right_ok {
                return Ty::ERROR;
            }
        }
        if let Some(result) = self.operator_result(op, left, right, span) {
            return result;
        }
        let left_text = self.types.display(left);
        let right_text = self.types.display(right);
        self.report(Diagnostic::error(
            Code::NO_OPERATOR,
            span,
            text!(
                self,
                "`{op}` is not defined for {left_text} and {right_text}"
            ),
        ));
        Ty::ERROR
    }

    /// An operator a script class defines as a method, such as `def +(other)`.
    fn operator_method(&mut self, ns: NsId, op: &str, left: Ty, right: Ty, span: Span) -> Ty {
        let method = self
            .program
            .namespace(ns)
            .and_then(|namespace| namespace.methods.get(op))
            .copied();
        let Some(id) = method else {
            if matches!(op, "==" | "!=") {
                return Ty::BOOL;
            }
            let left_text = self.types.display(left);
            let right_text = self.types.display(right);
            self.report(Diagnostic::error(
                Code::NO_OPERATOR,
                span,
                text!(self, "`{op}` is not defined for {left_text} and {right_text}; `{left_text}` defines no `{op}` method"),
            ));
            return Ty::ERROR;
        };
        self.visibility(op, self.spans.containing(span.start), id, ns, true);
        self.operator_operand(id, right, span);
        let function = self.program.function(id);
        let result = function.and_then(|function| function.sig.result);
        result.unwrap_or(Ty::NIL)
    }

    /// Checks the right operand of an operator against the first parameter
    /// of the method `id` that implements it.
    fn operator_operand(&mut self, id: FnId, right: Ty, span: Span) {
        let Some(sig) = self.program.signature(id) else {
            return;
        };
        if let Some(param) = sig.params.first() {
            // A rest parameter collects the operand into its array.
            let expected = match param.kind {
                sigs::ParamKind::Rest => self.types.element(param.ty),
                _ => Some(param.ty),
            };
            if let Some(expected) = expected
                && !self.types.assignable(right, expected)
            {
                self.mismatch(span, expected, right, &Purpose::Operand);
            }
        }
    }

    /// The operator table.
    fn operator_result(&mut self, op: &str, left: Ty, right: Ty, span: Span) -> Option<Ty> {
        let number = |types: &mut super::ty::Types, ty: Ty| types.assignable(ty, Ty::NUMBER);
        let ln = number(&mut self.types, left);
        let rn = number(&mut self.types, right);
        let numeric = || {
            if left == Ty::INT && right == Ty::INT {
                Ty::INT
            } else if left == Ty::FLOAT || right == Ty::FLOAT {
                Ty::FLOAT
            } else {
                Ty::NUMBER
            }
        };
        let lk = &*self.types.shared(left);
        let rk = &*self.types.shared(right);
        let is_array = |kind: &Kind| matches!(kind, Kind::Array(_) | Kind::Tuple(_));
        Some(match op {
            "+" => {
                if ln && rn {
                    numeric()
                } else if left == Ty::STRING && right == Ty::STRING {
                    Ty::STRING
                } else if is_array(lk) && is_array(rk) {
                    let a = self.types.element(left)?;
                    let b = self.types.element(right)?;
                    let element = self.types.union(&[a, b]);
                    self.types.array(element)
                } else if left == Ty::TIME && (right == Ty::DURATION || rn)
                    || right == Ty::TIME && (left == Ty::DURATION || ln)
                {
                    Ty::TIME
                } else if (left == Ty::DURATION && (right == Ty::DURATION || rn))
                    || (ln && right == Ty::DURATION)
                {
                    Ty::DURATION
                } else if left == Ty::MONEY && right == Ty::MONEY {
                    Ty::MONEY
                } else {
                    return None;
                }
            }
            "-" => {
                if ln && rn {
                    numeric()
                } else if left == Ty::TIME && right == Ty::TIME {
                    Ty::FLOAT
                } else if left == Ty::TIME && (right == Ty::DURATION || rn) {
                    Ty::TIME
                } else if left == Ty::DURATION && (right == Ty::DURATION || rn) {
                    Ty::DURATION
                } else if left == Ty::MONEY && right == Ty::MONEY {
                    Ty::MONEY
                } else if is_array(lk) && is_array(rk) {
                    let a = self.types.element(left)?;
                    self.types.array(a)
                } else {
                    return None;
                }
            }
            "*" => {
                if ln && rn {
                    numeric()
                } else if left == Ty::STRING && rn {
                    Ty::STRING
                } else if (left == Ty::DURATION && rn) || (ln && right == Ty::DURATION) {
                    Ty::DURATION
                } else if (left == Ty::MONEY && right == Ty::INT)
                    || (left == Ty::INT && right == Ty::MONEY)
                {
                    Ty::MONEY
                } else {
                    return None;
                }
            }
            "/" => {
                // True division: numbers always divide to a float (ADR-008),
                // and so do two durations.
                if (ln && rn) || (left == Ty::DURATION && right == Ty::DURATION) {
                    Ty::FLOAT
                } else if left == Ty::DURATION && rn {
                    Ty::DURATION
                } else if left == Ty::MONEY && right == Ty::INT {
                    Ty::MONEY
                } else {
                    return None;
                }
            }
            "//" => {
                if ln && rn {
                    numeric()
                } else {
                    return None;
                }
            }
            "%" => {
                if left == Ty::STRING {
                    Ty::STRING
                } else if ln && rn {
                    numeric()
                } else if left == Ty::DURATION && right == Ty::DURATION {
                    Ty::DURATION
                } else {
                    return None;
                }
            }
            "**" => {
                if ln && rn {
                    numeric()
                } else {
                    return None;
                }
            }
            "<" | "<=" | ">" | ">=" | "<=>" => {
                let comparable = (ln && rn)
                    || (left == right
                        && matches!(
                            lk,
                            Kind::String | Kind::Symbol | Kind::Time | Kind::Duration | Kind::Money
                        ));
                if !comparable {
                    return None;
                }
                if op == "<=>" { Ty::INT } else { Ty::BOOL }
            }
            "=~" => {
                if (left == Ty::STRING && right == Ty::REGEX)
                    || (left == Ty::REGEX && right == Ty::STRING)
                {
                    self.types.optional(Ty::INT)
                } else {
                    return None;
                }
            }
            "!~" => {
                if (left == Ty::STRING && right == Ty::REGEX)
                    || (left == Ty::REGEX && right == Ty::STRING)
                {
                    Ty::BOOL
                } else {
                    return None;
                }
            }
            "<<" => {
                let Kind::Array(element) = lk else {
                    return None;
                };
                if !self.types.assignable(right, *element) {
                    let expected = self.types.display(*element);
                    let found = self.types.display(right);
                    self.report(
                        Diagnostic::error(
                            Code::TYPE_MISMATCH,
                            span,
                            text!(self, "`<<` appends to array<{expected}>, found {found}"),
                        )
                        .with_types(expected, found),
                    );
                    return Some(left);
                }
                left
            }
            "&" if is_array(lk) && is_array(rk) => {
                let a = self.types.element(left)?;
                self.types.array(a)
            }
            _ => return None,
        })
    }

    // Indexing ---------------------------------------------------------

    fn index(&mut self, expr: &'a Expr, receiver: &'a Expr, selectors: &'a [Expr]) -> Ty {
        let ty = self.member_receiver(receiver, "[]");
        let read = self.index_type(expr, receiver, ty, selectors);
        if self.types.has_nil(read) {
            let tables = self.meter.tables();
            if let Ok(recorded) =
                self.fetch_receivers
                    .get_or_insert_with(tables, super::key(expr), || Some(ty))
            {
                if *recorded != Some(ty) {
                    *recorded = None;
                }
            }
        }
        if !self.in_write_chain(expr) {
            return read;
        }
        // A write through an array element or hash entry reads it as
        // present: the runtime raises when it is missing.
        let element = match self.types.kind(ty) {
            Kind::Array(element) | Kind::Hash(element) => *element,
            _ => return read,
        };
        if read == self.types.optional(element) {
            element
        } else {
            read
        }
    }

    /// The result of `receiver[selectors]` for a receiver of type `ty`.
    fn index_type(
        &mut self,
        expr: &'a Expr,
        receiver: &'a Expr,
        ty: Ty,
        selectors: &'a [Expr],
    ) -> Ty {
        if ty == Ty::ERROR || ty == Ty::NEVER {
            for selector in selectors {
                self.expr(selector, None);
            }
            return ty;
        }
        if !self.usable(receiver, ty, "indexing it") {
            for selector in selectors {
                self.expr(selector, None);
            }
            return Ty::ERROR;
        }
        let kind = &*self.types.shared(ty);
        match (&kind, selectors) {
            (Kind::Array(element), [selector]) => {
                let key = self.expr(selector, Some(Ty::INT));
                if key == Ty::RANGE {
                    // A receiver the budget refuses room for offers no fix.
                    let tables = self.meter.tables();
                    if self
                        .fetch_receivers
                        .insert(tables, super::key(expr), None)
                        .is_err()
                    {
                        return Ty::ERROR;
                    }
                    return self.types.optional(ty);
                }
                self.selector(selector, key, Ty::INT);
                self.types.optional(*element)
            }
            (Kind::Array(_), [start, length]) => {
                let a = self.expr(start, Some(Ty::INT));
                self.selector(start, a, Ty::INT);
                let b = self.expr(length, Some(Ty::INT));
                self.selector(length, b, Ty::INT);
                self.types.optional(ty)
            }
            (Kind::Tuple(items), [selector]) => {
                if let Some(index) = int_literal(selector) {
                    let position = if index < 0 {
                        crate::numeric::to_i64(items.len()) + index
                    } else {
                        index
                    };
                    return match usize::try_from(position).ok().and_then(|p| items.get(p)) {
                        Some(&item) => item,
                        None => {
                            let span = self.spans.expr(selector);
                            let tuple = self.types.display(ty);
                            self.report(Diagnostic::error(
                                Code::TUPLE_INDEX,
                                span,
                                text!(
                                    self,
                                    "{tuple} has {} elements; index {index} is outside it",
                                    items.len()
                                ),
                            ));
                            Ty::ERROR
                        }
                    };
                }
                let key = self.expr(selector, Some(Ty::INT));
                if key == Ty::RANGE {
                    let element = self.types.union(items);
                    let array = self.types.array(element);
                    return self.types.optional(array);
                }
                self.selector(selector, key, Ty::INT);
                let element = self.types.union(items);
                self.types.optional(element)
            }
            (Kind::Hash(value), [selector]) => {
                let key = self.expr(selector, Some(Ty::STRING));
                self.selector(selector, key, Ty::STRING);
                self.types.optional(*value)
            }
            (Kind::EmptyHash, [selector]) => {
                self.expr(selector, Some(Ty::STRING));
                Ty::NIL
            }
            (Kind::Shape(fields, open), [selector]) => {
                let key = self.expr(selector, Some(Ty::STRING));
                match string_literal(selector) {
                    Some(name) => match self.types.field(fields, name.as_bytes()) {
                        Some(field) if field.optional => self.types.optional(field.ty),
                        Some(field) => field.ty,
                        None if *open => Ty::ANY,
                        None => {
                            let span = self.spans.expr(selector);
                            let shape = self.types.display(ty);
                            self.report(Diagnostic::error(
                                Code::UNKNOWN_FIELD,
                                span,
                                text!(self, "{shape} has no field \"{name}\""),
                            ));
                            Ty::ERROR
                        }
                    },
                    None => {
                        self.selector(selector, key, Ty::STRING);
                        self.dynamic_key(receiver, selector, ty);
                        Ty::ERROR
                    }
                }
            }
            (Kind::String, [selector]) => {
                let key = self.expr(selector, None);
                if key != Ty::RANGE {
                    self.selector(selector, key, Ty::INT);
                }
                self.types.optional(Ty::STRING)
            }
            (Kind::String, [start, length]) => {
                let a = self.expr(start, Some(Ty::INT));
                self.selector(start, a, Ty::INT);
                let b = self.expr(length, Some(Ty::INT));
                self.selector(length, b, Ty::INT);
                self.types.optional(Ty::STRING)
            }
            (Kind::MatchData, [selector]) => {
                let key = self.expr(selector, None);
                let expected = self.types.union(&[Ty::STRING, Ty::NUMBER]);
                self.selector(selector, key, expected);
                match string_literal(selector).as_deref() {
                    Some("begin" | "end") => {
                        self.report(Diagnostic::error(
                            Code::NOT_CALLABLE,
                            self.spans.expr(expr),
                            "a match offset is a method; call `.begin(index)` or `.end(index)`",
                        ));
                        Ty::ERROR
                    }
                    Some("captures") => {
                        let element = self.types.optional(Ty::STRING);
                        self.types.array(element)
                    }
                    Some("named_captures") => {
                        let value = self.types.optional(Ty::STRING);
                        self.types.hash(value)
                    }
                    Some("to_s" | "pre_match" | "post_match") => Ty::STRING,
                    Some(_) => self.types.optional(Ty::STRING),
                    None if key == Ty::STRING => {
                        self.report(Diagnostic::error(
                            Code::DYNAMIC_KEY,
                            self.spans.expr(selector),
                            "index match data with a literal string or a capture index",
                        ));
                        Ty::ERROR
                    }
                    None => self.types.optional(Ty::STRING),
                }
            }
            (Kind::Instance(_), _) => {
                let name = "[]";
                self.method_on(expr, ty, name, None, selectors, None)
            }
            (Kind::Union(_), _) => {
                let alternatives = self.types.members(ty);
                let Some((&first, others)) = alternatives.split_first() else {
                    return Ty::ERROR;
                };
                let outer = self.set_memo(Some(super::Memo::default()));
                let result = self.index_type(expr, receiver, first, selectors);
                // A check past its budget indexes no other alternative.
                if self.halted() {
                    self.restore_memo(outer);
                    return Ty::ERROR;
                }
                let mut results = vec![result];
                // The other alternatives reuse the selectors' types.
                self.memo.replay(&self.meter);
                for &alternative in others {
                    let mark = self.frame.flow.mark();
                    results.push(self.index_type(expr, receiver, alternative, selectors));
                    self.frame.flow.rollback(mark);
                }
                self.restore_memo(outer);
                self.types.union(&results)
            }
            _ => {
                for selector in selectors {
                    self.expr(selector, None);
                }
                let span = self.spans.expr(expr);
                let found = self.types.display(ty);
                self.report(Diagnostic::error(
                    Code::NOT_INDEXABLE,
                    span,
                    text!(
                        self,
                        "{found} cannot be indexed with {} selector(s)",
                        selectors.len()
                    ),
                ));
                Ty::ERROR
            }
        }
    }

    fn selector(&mut self, selector: &'a Expr, ty: Ty, expected: Ty) {
        if ty == Ty::ERROR || self.types.assignable(ty, expected) {
            return;
        }
        let span = self.spans.expr(selector);
        if ty == Ty::ANY || self.types.has_nil(ty) {
            self.operand(selector, ty);
            return;
        }
        self.mismatch(span, expected, ty, &Purpose::Operand);
    }

    /// Reports a shape indexed with a runtime key, offering to declare the
    /// local as a dictionary when its fields share a type.
    fn dynamic_key(&mut self, receiver: &'a Expr, selector: &'a Expr, shape: Ty) {
        let span = self.spans.expr(selector);
        let shape_text = self.types.display(shape);
        let mut diagnostic = Diagnostic::error(
            Code::DYNAMIC_KEY,
            span,
            text!(
                self,
                "{shape_text} is a record, not a dictionary: read its fields with literal keys, or declare it as `hash<string, V>`"
            ),
        );
        if let Node::Var(name) = &receiver.node {
            if let Some(id) = self.local(name) {
                let Some(local) = self.frame.local(id) else {
                    return;
                };
                if let (Some(value), false) = (local.dictionary, local.annotated) {
                    let value_text = self.types.display(value);
                    let name_span = self.spans.token(local.offset);
                    diagnostic = diagnostic.with_fix(Fix::insert(
                        text!(self, "declare `{name}: hash<string, {value_text}>`"),
                        name_span.end,
                        text!(self, ": hash<string, {value_text}>"),
                    ));
                }
            }
        }
        self.report(diagnostic);
    }

    /// Checks a write of a computed value of type `value_ty` through the
    /// `[]=` of an instance of class `ns`, as a compound assignment makes:
    /// the method must take the selectors, whose types replay from the
    /// read, and the value.
    fn computed_index_write(
        &mut self,
        expr: &'a Expr,
        ns: super::program::NsId,
        selectors: &'a [Expr],
        value_ty: Ty,
        value: &'a Expr,
    ) {
        let span = self.spans.expr(expr);
        let namespace = self.program.namespace(ns);
        let Some(&id) = namespace.and_then(|namespace| namespace.methods.get("[]=")) else {
            let found = namespace.map_or_else(String::new, |namespace| namespace.name.clone());
            self.report(Diagnostic::error(
                Code::UNKNOWN_MEMBER,
                span,
                text!(self, "{found} has no member `[]=`"),
            ));
            return;
        };
        self.visibility("[]=", span, id, ns, true);
        let Some(sig) = self.program.signature(id) else {
            return;
        };
        let Some(held) = self.hold((selectors.len() + 1) * std::mem::size_of::<(Ty, Span)>())
        else {
            return;
        };
        let mut values: Vec<(Ty, Span)> = Vec::with_capacity(selectors.len() + 1);
        for selector in selectors {
            values.push((self.expr(selector, None), self.spans.expr(selector)));
        }
        values.push((value_ty, self.spans.expr(value)));
        self.release(held);
        for (index, (ty, span)) in values.into_iter().enumerate() {
            if let Some(param) = sig.params.get(index) {
                if !self.types.assignable(ty, param.ty) {
                    let purpose = Purpose::Argument {
                        index,
                        name: param.name.clone(),
                        function: "[]=".to_owned(),
                    };
                    self.mismatch(span, param.ty, ty, &purpose);
                }
            }
        }
    }

    /// Checks `receiver[selectors] = value`, or its compound form when
    /// `value_ty` already holds the computed value.
    pub(super) fn index_write(
        &mut self,
        expr: &'a Expr,
        receiver: &'a Expr,
        selectors: &'a [Expr],
        value_ty: Ty,
        value: &'a Expr,
        evaluate: bool,
    ) -> Ty {
        let ty = if evaluate {
            self.member_receiver(receiver, "[]=")
        } else {
            self.mute += 1;
            let ty = self.expr(receiver, None);
            self.mute -= 1;
            ty
        };
        if ty == Ty::ERROR {
            for selector in selectors {
                self.expr(selector, None);
            }
            return if evaluate {
                self.expr(value, None)
            } else {
                value_ty
            };
        }
        if !self.usable(receiver, ty, "indexing it") {
            return if evaluate {
                self.expr(value, None)
            } else {
                value_ty
            };
        }
        let element = match (&*self.types.shared(ty), selectors) {
            (Kind::Array(element), [selector]) => {
                if evaluate {
                    // Only a single index is assignable, not a range.
                    let key = self.expr(selector, Some(Ty::INT));
                    self.selector(selector, key, Ty::INT);
                }
                Some(*element)
            }
            (Kind::Tuple(items), [selector]) => {
                let element = int_literal(selector).and_then(|index| {
                    let index = if index < 0 {
                        crate::numeric::to_i64(items.len()) + index
                    } else {
                        index
                    };
                    usize::try_from(index)
                        .ok()
                        .and_then(|index| items.get(index))
                        .copied()
                });
                if element.is_none() {
                    if evaluate {
                        self.expr(selector, None);
                    }
                    self.report(Diagnostic::error(
                        Code::TUPLE_MUTATION,
                        self.spans.expr(selector),
                        "a tuple write needs a literal index of one of its fixed elements",
                    ));
                }
                element
            }
            (Kind::Hash(value), [selector]) => {
                if evaluate {
                    let key = self.expr(selector, Some(Ty::STRING));
                    self.selector(selector, key, Ty::STRING);
                }
                Some(*value)
            }
            (Kind::Shape(fields, open), [selector]) => match string_literal(selector) {
                Some(name) => match self.types.field(fields, name.as_bytes()) {
                    Some(field) => Some(field.ty),
                    None if *open => Some(Ty::ANY),
                    None => {
                        let span = self.spans.expr(selector);
                        let shape = self.types.display(ty);
                        self.report(Diagnostic::error(
                            Code::UNKNOWN_FIELD,
                            span,
                            text!(self, "{shape} has no field \"{name}\""),
                        ));
                        None
                    }
                },
                None => {
                    if evaluate {
                        self.expr(selector, None);
                    }
                    self.dynamic_key(receiver, selector, ty);
                    None
                }
            },
            (Kind::Instance(ns), _) => {
                if evaluate {
                    let outer = self.set_memo(Some(super::Memo::default()));
                    self.method_on(expr, ty, "[]=", None, selectors, Some(value));
                    self.memo.replay(&self.meter);
                    let assigned = self.expr(value, None);
                    self.restore_memo(outer);
                    return assigned;
                }
                self.computed_index_write(expr, *ns, selectors, value_ty, value);
                None
            }
            _ => {
                if evaluate {
                    for selector in selectors {
                        self.expr(selector, None);
                    }
                }
                let span = self.spans.expr(expr);
                let found = self.types.display(ty);
                self.report(Diagnostic::error(
                    Code::NOT_INDEXABLE,
                    span,
                    text!(self, "{found} cannot be assigned through an index"),
                ));
                None
            }
        };
        match element {
            Some(element) => {
                if evaluate {
                    self.symbols(Some(super::check::INDEX_SYMBOL), |this| {
                        this.expr_against(value, element, &Purpose::Element)
                    })
                } else {
                    if !self.types.assignable(value_ty, element) {
                        let span = self.spans.expr(value);
                        self.mismatch(span, element, value_ty, &Purpose::Element);
                    }
                    value_ty
                }
            }
            None => {
                if evaluate {
                    self.expr(value, None)
                } else {
                    value_ty
                }
            }
        }
    }

    // Conditionals, case and rescue ------------------------------------

    fn conditional(&mut self, branches: &'a [(Expr, Expr)], alternate: &'a Expr, want: Want) -> Ty {
        // The branches' values, in a list counted while it lives.
        let mut results = super::counted::ScratchVec::new(&self.meter);
        let mut explored = ScratchVec::new(&self.meter);
        let entry = self.frame.flow.mark();
        for (condition, value) in branches {
            let narrow = self.condition(condition);
            let mark = self.frame.flow.mark();
            self.apply(&narrow.then);
            let ty = self.branch_value(value, want);
            // A check past its budget unwinds without the work of the
            // branches it nests in.
            if self.halted() {
                self.frame.flow.rollback(entry);
                return Ty::ERROR;
            }
            if self.frame.flow.live {
                results.add(ty);
            }
            let branch = self.frame.flow.rollback(mark);
            self.explore(&mut explored, branch);
            self.apply(&narrow.otherwise);
        }
        let ty = self.branch_value(alternate, want);
        if self.frame.flow.live {
            results.add(ty);
        }
        let branch = self.frame.flow.rollback(entry);
        self.explore(&mut explored, branch);
        self.join_explored(explored);
        self.types.union(&results)
    }

    /// The value of one branch of a conditional, checked when wanted.
    fn branch_value(&mut self, value: &'a Expr, want: Want) -> Ty {
        match want {
            Want::Check(expected) => {
                let Some(purpose) = self.current_purpose() else {
                    return Ty::ERROR;
                };
                self.expr_against_held(value, expected, &purpose)
            }
            Want::Infer(hint) => self.expr(value, hint),
            Want::Discard => self.expr_want(value, Want::Discard),
        }
    }

    fn case(
        &mut self,
        expr: &'a Expr,
        subject: Option<&'a Expr>,
        whens: &'a [When],
        alternate: Option<&'a Expr>,
        want: Want,
    ) -> Ty {
        let subject_ty = subject.map(|subject| self.expr(subject, None));
        // The places of the values the `when`s name, among the enum's
        // members or the bools, kept while the rest are checked, in a list
        // counted while it lives.
        let mut covered = ScratchVec::new(&self.meter);
        // The branches' values, in a list counted while it lives.
        let mut results = super::counted::ScratchVec::new(&self.meter);
        let mut explored = ScratchVec::new(&self.meter);
        let entry = self.frame.flow.mark();
        for when in whens {
            for (value, _splat) in when.values.iter() {
                match subject_ty {
                    Some(subject) => {
                        // `case` compares values as `===` does, without turning a
                        // symbol into an enum member.
                        let hint = (!matches!(self.types.kind(subject), Kind::EnumValue(_)))
                            .then_some(subject);
                        let ty = self.expr(value, hint);
                        if let Some(place) = self.covered_value(value, ty, subject) {
                            covered.add(place);
                        }
                    }
                    None => {
                        self.condition(value);
                    }
                }
            }
            let mark = self.frame.flow.mark();
            let ty = self.branch_value(&when.result, want);
            if self.halted() {
                self.frame.flow.rollback(entry);
                self.join_explored(explored);
                return Ty::ERROR;
            }
            if self.frame.flow.live {
                results.add(ty);
            }
            let branch = self.frame.flow.rollback(mark);
            self.explore(&mut explored, branch);
        }
        let exhaustive = match subject_ty {
            Some(subject) => self.exhaustive(expr, subject, &covered, alternate.is_some()),
            None => false,
        };
        drop(covered);
        match alternate {
            Some(alternate) => {
                let ty = self.branch_value(alternate, want);
                if self.frame.flow.live {
                    results.add(ty);
                }
            }
            None if !exhaustive => {
                if let Want::Check(expected) = want {
                    if !self.types.assignable(Ty::NIL, expected) {
                        let span = self.spans.token(expr.offset as usize);
                        let expected_text = self.types.display(expected);
                        self.report(
                            Diagnostic::error(
                                Code::TYPE_MISMATCH,
                                span,
                                text!(self, "this `case` gives nil when no `when` matches, but {expected_text} is expected; add an `else`"),
                            )
                            .with_types(expected_text, "nil"),
                        );
                    }
                }
                results.add(Ty::NIL);
            }
            None => (),
        }
        let branch = self.frame.flow.rollback(entry);
        self.explore(&mut explored, branch);
        self.join_explored(explored);
        self.types.union(&results)
    }

    /// The place of the enum member or bool a `when` value names, for
    /// exhaustiveness: the member's among its enum's, or 1 for `true` and
    /// 0 for `false`. Finding it is part of checking the value.
    fn covered_value(&mut self, value: &Expr, ty: Ty, subject: Ty) -> Option<u32> {
        match *self.types.kind(subject) {
            Kind::EnumValue(id) => {
                if let (Node::Literal(v), true) = (&value.node, ty == Ty::SYMBOL) {
                    let symbol = super::symbol_text(v)?;
                    self.enum_symbol(
                        value,
                        id,
                        &symbol,
                        "a `when` over it never matches a symbol",
                    );
                    // The fix makes it the member, so it counts as covered.
                    return self
                        .program
                        .enumeration(id)?
                        .symbol(&symbol)
                        .and_then(|place| self.meter.index(place));
                }
                if self.types.kind(ty) != &Kind::EnumValue(id) {
                    if ty != Ty::ERROR && !self.types.assignable(ty, subject) {
                        let span = self.spans.expr(value);
                        self.mismatch(span, subject, ty, &Purpose::Operand);
                    }
                    return None;
                }
                let decl = self.program.enumeration(id)?;
                let place = match &value.node {
                    Node::Literal(v) => decl.symbol(&super::symbol_text(v)?)?,
                    Node::Scope(_, name, None) => decl.member(name)?,
                    _ => return None,
                };
                self.meter.index(place)
            }
            Kind::Bool => match &value.node {
                Node::Literal(v) if v.type_name() == "bool" => Some(u32::from(v.truthy())),
                _ => None,
            },
            _ => None,
        }
    }

    /// Reports a symbol compared with a member of enum `id`, which the
    /// runtime never finds equal, offering the member it names.
    fn enum_symbol(&mut self, value: &Expr, id: u32, symbol: &str, why: &str) {
        let Some(decl) = self.program.enumeration(id).cloned() else {
            return;
        };
        let enum_name = &decl.name;
        let member = decl
            .symbol(symbol)
            .and_then(|index| decl.members.get(index));
        let span = self.spans.expr(value);
        let mut diagnostic = Diagnostic::error(
            Code::TYPE_MISMATCH,
            span,
            text!(
                self,
                "`:{symbol}` is a symbol, not a member of `{enum_name}`, and {why}"
            ),
        );
        // Each part already written stays beside the writer of the next,
        // until the completed diagnostic moves into the findings.
        let Some(mut held) = self.hold(super::Heap::heap(&diagnostic)) else {
            return;
        };
        diagnostic = diagnostic.with_types(self.copy(enum_name), "symbol");
        let Some(types_held) = self
            .hold(super::Heap::heap(&diagnostic.expected) + super::Heap::heap(&diagnostic.found))
        else {
            self.release(held);
            return;
        };
        held += types_held;
        match member {
            Some(member) => {
                let replacement = text!(self, "{enum_name}::{member}");
                let Some(replacement_held) = self.hold(replacement.capacity()) else {
                    self.release(held);
                    return;
                };
                held += replacement_held;
                diagnostic = diagnostic.with_fix(Fix::replace(
                    text!(self, "name the member: `{replacement}`"),
                    span,
                    replacement,
                ));
            }
            None => diagnostic.code = Code::UNKNOWN_ENUM_MEMBER,
        }
        self.release(held);
        self.report(diagnostic);
    }

    /// Reports a `case` over an enum or bool that misses a value; returns
    /// whether it covers every value. `covered` holds the places of the
    /// values its `when`s name, as [`Self::covered_value`] finds them.
    fn exhaustive(&mut self, expr: &Expr, subject: Ty, covered: &[u32], alternate: bool) -> bool {
        let decl = match *self.types.kind(subject) {
            Kind::EnumValue(id) => {
                let Some(decl) = self.program.enumeration(id).cloned() else {
                    return false;
                };
                Some(decl)
            }
            Kind::Bool => None,
            _ => return false,
        };
        let count = decl.as_ref().map_or(2, |decl| decl.members.len());
        // A bit for each value, set for each place covered, in a list
        // counted while it lives, and a step for each 64 values, as a pass
        // over them takes; a check past its budget reports nothing more.
        let words = count.div_ceil(64);
        let mut seen = ScratchVec::new(&self.meter);
        if self.types.work(count) || seen.reserve(words).is_err() {
            return true;
        }
        for _ in 0..words {
            seen.add(0_u64);
        }
        for &place in covered {
            let Some(word) = self.meter.found(seen.at_mut(place as usize / 64)) else {
                return false;
            };
            *word |= 1 << (place % 64);
        }
        let known: usize = seen.iter().map(|word| word.count_ones() as usize).sum();
        if known == count {
            return true;
        }
        if alternate {
            return false;
        }
        let missed = |place: usize| {
            seen.get(place / 64)
                .is_some_and(|word| word & (1 << (place % 64)) == 0)
        };
        // The values the `case` misses, as their `when`s name them.
        let (missing, name): (super::counted::HeldText, &str) = match &decl {
            Some(decl) => {
                if self.types.work(count) || self.over_budget() {
                    return false;
                }
                let (missing, _) = super::listed(
                    &self.meter,
                    decl.members
                        .iter()
                        .enumerate()
                        .take_while(|_| !self.meter.charge(1))
                        .filter(|&(place, _)| missed(place)),
                    |out, (_, member)| {
                        out.write(format_args!("`{}::{member}`", decl.name));
                    },
                );
                (missing, &decl.name)
            }
            None => (
                super::listed(
                    &self.meter,
                    [("true", 1), ("false", 0)]
                        .into_iter()
                        .filter(|&(_, place)| missed(place)),
                    |out, (value, _)| out.write(format_args!("`{value}`")),
                )
                .0,
                "bool",
            ),
        };
        drop(seen);
        if self.halted() {
            return false;
        }
        let span = self.spans.token(expr.offset as usize);
        self.non_exhaustive(span, name, &missing);
        false
    }

    /// Reports a `case` over `name` that does not handle the `missing`
    /// values.
    fn non_exhaustive(&mut self, span: crate::diagnostic::Span, name: &str, missing: &str) {
        self.report(Diagnostic::error(
            Code::NON_EXHAUSTIVE_CASE,
            span,
            text!(self, "this `case` over {name} does not handle {missing}; add a `when` for each, or an `else`"),
        ));
    }

    fn attempt(&mut self, attempt: &'a Try, want: Want) -> Ty {
        // A rescue or the ensure may run after any part of the body, so
        // what the body assigns may have its value or its earlier one; the
        // ensure, or a `retry` running the body again, may also follow any
        // part of a rescue, and the ensure any part of the `else`.
        let spans = self.assigns.attempt(&self.meter, attempt);
        if spans.retry {
            self.widen(spans.retried());
        }
        let entry = self.frame.flow.mark();
        let body_want = if attempt.alternate.is_empty() {
            want
        } else {
            Want::Discard
        };
        // The branches' values, in a list counted while it lives.
        let mut results = super::counted::ScratchVec::new(&self.meter);
        let body = self.stmts(&attempt.body, body_want);
        // A check past its budget skips the rescues and the ensure, and
        // the work of joining them.
        if self.halted() {
            self.frame.flow.rollback(entry);
            return Ty::ERROR;
        }
        if !attempt.alternate.is_empty() {
            let alternate = self.stmts(&attempt.alternate, want);
            if self.frame.flow.live {
                results.add(alternate);
            }
        } else if self.frame.flow.live {
            results.add(body);
        }
        let mut explored = ScratchVec::new(&self.meter);
        let branch = self.frame.flow.rollback(entry);
        self.explore(&mut explored, branch);
        if !attempt.rescues.is_empty() {
            self.widen(spans.body);
        }
        for rescue in attempt.rescues.iter() {
            if !self.open_scope() {
                break;
            }
            if let Some(binding) = &rescue.binding {
                if let Some(id) =
                    self.declare(binding, Ty::ERROR_VALUE, rescue.offset as usize, true)
                {
                    self.assign_local(id, Ty::ERROR_VALUE);
                }
            }
            let mark = self.frame.flow.mark();
            let ty = self.stmts(&rescue.body, want);
            if self.frame.flow.live {
                results.add(ty);
            }
            let branch = self.frame.flow.rollback(mark);
            self.explore(&mut explored, branch);
            self.close_scope();
        }
        if attempt.ensure.is_empty() {
            self.join_explored(explored);
        } else {
            self.ensure(&attempt.ensure, explored, spans);
        }
        self.types.union(&results)
    }

    /// Checks an ensure from what holds wherever it may start: before the
    /// body, less the narrowing of what the body, the `else` and the rescues
    /// assign. Then joins the `explored` ends of the body and the rescues,
    /// and applies what the ensure proves on the way out. A definite write
    /// replaces the body's state; a conditional write keeps its possible
    /// values beside what unwritten paths retain from the body.
    fn ensure(&mut self, ensure: &'a [Stmt], explored: ScratchVec<Branch>, spans: TrySpans) {
        let mark = self.frame.flow.mark();
        let names = self.assigns.distinct(&self.meter, spans.ensure);
        if self
            .frame
            .ensure_writes
            .push(self.meter.tables(), super::counted::CountedMap::new())
            .is_err()
        {
            drop(names);
            self.join_explored(explored);
            return;
        }
        for name in names.iter().copied() {
            if self.meter.charge(1) {
                break;
            }
            let Some(id) = self.local(name) else { continue };
            let Some(flag) = self.pseudo_local() else {
                break;
            };
            // Never contributes no incoming value: this fact contains
            // only values written while the ensure runs.
            let Some(local) = self.frame.local_mut(flag) else {
                break;
            };
            local.declared = Ty::NEVER;
            self.frame.flow.set(
                flag,
                VarState {
                    ty: Ty::NEVER,
                    assigned: false,
                },
            );
            let Some(writes) = self.meter.found(
                self.frame
                    .ensure_writes
                    .last_mut()
                    .ok_or(crate::checked::violation("ensure must have a write table")),
            ) else {
                break;
            };
            if writes.insert(self.meter.tables(), id, flag).is_err() {
                break;
            }
        }
        drop(names);
        self.widen(spans.ensured());
        self.stmts(ensure, Want::Discard);
        let ensured = self.frame.flow.live;
        let mut finals = super::counted::ScratchMap::new(&self.meter);
        let Some(writes) = self.meter.found(
            self.frame
                .ensure_writes
                .last()
                .ok_or(crate::checked::violation("ensure must have a write table")),
        ) else {
            self.frame.flow.rollback(mark);
            self.join_explored(explored);
            return;
        };
        for (&id, &flag) in writes.iter() {
            if self.meter.charge(1)
                || finals
                    .insert(id, (self.frame.flow.get(id), self.frame.flow.get(flag)))
                    .is_err()
            {
                break;
            }
        }
        self.frame.ensure_writes.pop();
        let branch = self.frame.flow.rollback(mark);
        // Taken from the flow, the ensure's changes are held until they
        // apply.
        let Some(held) = self.hold(super::meter::Heap::heap(&branch)) else {
            self.join_explored(explored);
            return;
        };
        self.join_explored(explored);
        if self.halted() {
            self.release(held);
            return;
        }
        for (id, state) in branch.changes {
            let Some(local) = self.frame.local(id) else {
                break;
            };
            if !finals.contains_key(&id) && !(local.name.is_empty() && local.declared == Ty::NEVER)
            {
                // What the ensure does not assign by name keeps what the
                // body or rescues leave, narrowed by the ensure's guards,
                // and is assigned if either assigns it: a fact that is not
                // a named local, such as whether `initialize` has assigned
                // an instance variable, is assigned once the ensure, which
                // every path through the `begin` runs, assigns it.
                let joined = self.frame.flow.get(id);
                let ty = self.both(joined.ty, state.ty);
                let assigned = joined.assigned || state.assigned;
                self.frame.flow.set(id, VarState { ty, assigned });
            }
        }
        for (&id, &(state, written_state)) in finals.iter() {
            if self.meter.charge(1) {
                break;
            }
            let final_state = if written_state.assigned {
                state
            } else {
                let joined = self.frame.flow.get(id);
                let unwritten = self.both(joined.ty, state.ty);
                let written = self.both(written_state.ty, state.ty);
                let ty = self.types.union(&[unwritten, written]);
                VarState {
                    ty,
                    assigned: joined.assigned || state.assigned,
                }
            };
            self.frame.flow.set(id, final_state);
            // An enclosing ensure sees the inner ensure's transfer,
            // rather than values the inner ensure overwrote.
            if let Some(writes) = self.frame.ensure_writes.last() {
                if self.meter.charge(1) {
                    break;
                }
                let Some(flag) = writes.get(&id).copied() else {
                    continue;
                };
                let tracked = if written_state.assigned {
                    VarState {
                        ty: final_state.ty,
                        assigned: true,
                    }
                } else {
                    let before = self.frame.flow.get(flag);
                    let retained = self.both(before.ty, final_state.ty);
                    let written = self.both(written_state.ty, final_state.ty);
                    VarState {
                        ty: self.types.union(&[retained, written]),
                        assigned: before.assigned,
                    }
                };
                self.frame.flow.set(flag, tracked);
            }
        }
        self.release(held);
        self.frame.flow.live = self.frame.flow.live && ensured;
    }

    /// The type of a value known to have both types `a` and `b`: the
    /// narrower when one accepts the other, else the alternatives of `a`
    /// that `b` accepts, and `never` when none does, since no value has
    /// both.
    fn both(&mut self, a: Ty, b: Ty) -> Ty {
        if a == b || b == Ty::ANY {
            return a;
        }
        if a == Ty::ANY || self.types.assignable(b, a) {
            return b;
        }
        if self.types.assignable(a, b) {
            return a;
        }
        let mut members = ScratchVec::new(&self.meter);
        for member in self.types.members(a) {
            if self.types.assignable(member, b) && members.push(member).is_err() {
                return Ty::ERROR;
            }
        }
        if members.is_empty() {
            Ty::NEVER
        } else {
            self.types.union(&members)
        }
    }
}

/// The bytes of a list of one type for each of `count` elements.
fn types_bytes(count: usize) -> usize {
    count * std::mem::size_of::<Ty>()
}

/// The integer a literal selector spells, including a negated one.
pub(super) fn int_literal(expr: &Expr) -> Option<i64> {
    match &expr.node {
        Node::Integer(n) => i64::try_from(*n).ok(),
        Node::Literal(value) => value.as_int(),
        Node::Unary("-", inner) => int_literal(inner).map(|n| -n),
        _ => None,
    }
}

/// The string a literal key spells.
pub(super) fn string_literal(expr: &Expr) -> Option<String> {
    match &expr.node {
        Node::Literal(value) => value
            .as_bytes()
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned()),
        _ => None,
    }
}
