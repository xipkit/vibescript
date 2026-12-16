//! Type aliases, resolved once per program so annotations can substitute them.

use crate::checked::Checked;
use crate::{
    Error, Result,
    compilation::{Buffer, Type, Work},
    syntax::TypeAlias,
    types,
};
use std::collections::HashMap;

/// How many type nodes an alias may expand to, so nested aliases cannot
/// multiply a type's size without bound.
const MAX_NODES: usize = 1 << 16;
/// How tall an expanded type may grow, which keeps walks over it shallow.
const MAX_HEIGHT: usize = 64;

/// The aliases a program declares, each resolved to the type it names.
#[derive(Default)]
pub(super) struct Aliases {
    /// Resolved aliases by scope and name. The scope is empty for the top
    /// level and a module or class's qualified name otherwise.
    scopes: HashMap<String, HashMap<String, types::Type>>,
    /// Statically-known namespaces by qualified name: `Some(index)` for a
    /// proven non-coercing class in `Program::namespaces`, `None` for a module
    /// or host-shadowed declaration that stops lookup from leaking outward.
    classes: HashMap<String, Option<u32>>,
    /// Whether the program's own declarations leave the signature table's
    /// aliases, such as `comparable`, visible.
    builtins: bool,
}

struct Declared {
    scope: String,
    alias: TypeAlias,
}

/// Resolution state shared by the recursive walk over alias references.
struct Resolving<'a> {
    declared: &'a [Declared],
    index: HashMap<(&'a str, &'a str), usize>,
    resolved: Vec<Option<types::Type>>,
    /// The aliases being resolved, innermost last.
    path: Vec<usize>,
    classes: &'a HashMap<String, Option<u32>>,
    builtins: bool,
}

impl Aliases {
    /// Resolves the program's aliases, refusing duplicates and cycles. Each
    /// comes with the offset of its declaring module or class, which
    /// `namespace_offsets` maps into `namespaces`, or none at the top level.
    pub fn new(
        declarations: Buffer<(Option<u32>, TypeAlias)>,
        namespace_offsets: &HashMap<u32, usize>,
        namespaces: &[std::sync::Arc<crate::namespace::Definition>],
        classes: HashMap<String, Option<u32>>,
        declared: impl Fn(&str) -> bool,
        work: &dyn Work,
    ) -> Result<Self> {
        let builtins = !declared("comparable");
        if declarations.is_empty() {
            return Ok(Self {
                classes,
                builtins,
                ..Self::default()
            });
        }
        let mut declared = Vec::with_capacity(declarations.len());
        for (owner, alias) in declarations {
            // A class declared inside another body is never bound, and
            // neither are its aliases.
            let scope = match owner {
                None => String::new(),
                Some(offset) => match namespace_offsets
                    .get(&offset)
                    .and_then(|&index| namespaces.get(index))
                {
                    Some(namespace) => namespace.name.clone(),
                    None => continue,
                },
            };
            declared.push(Declared { scope, alias });
        }
        let mut resolving = Resolving {
            declared: &declared,
            index: HashMap::new(),
            resolved: vec![None; declared.len()],
            path: Vec::new(),
            classes: &classes,
            builtins,
        };
        for (position, entry) in declared.iter().enumerate() {
            work.charge(1)?;
            let key = (entry.scope.as_str(), entry.alias.name.as_str());
            if resolving.index.insert(key, position).is_some() {
                return Err(Error::syntax(
                    work,
                    entry.alias.offset as usize,
                    format_args!("duplicate type alias {}", entry.alias.name),
                ));
            }
        }
        for position in 0..declared.len() {
            resolving.resolve(position, work)?;
        }
        let mut scopes: HashMap<String, HashMap<String, types::Type>> = HashMap::new();
        for (entry, resolved) in declared.iter().zip(resolving.resolved) {
            scopes.entry(entry.scope.clone()).or_default().insert(
                entry.alias.name.to_string(),
                resolved.ok_or(crate::checked::violation("type alias must be resolved"))?,
            );
        }
        Ok(Self {
            scopes,
            classes,
            builtins,
        })
    }

    /// The type `name` names as an alias seen from `scope`: the scope's own
    /// aliases, then each enclosing module's, then the top level's, then the
    /// signature table's.
    pub fn get(&self, scope: &str, name: &str) -> Option<&types::Type> {
        // An alias of another module or class is named through its scope,
        // as `Shapes::Point`, relative to this scope or an enclosing one.
        if let Some((qualifier, alias)) = name.rsplit_once("::") {
            return scopes(scope).find_map(|scope| {
                let qualified = if scope.is_empty() {
                    qualifier.to_owned()
                } else {
                    format!("{scope}::{qualifier}")
                };
                self.scopes.get(&qualified)?.get(alias)
            });
        }
        let declared = scopes(scope).find_map(|scope| self.scopes.get(scope)?.get(name));
        declared.or_else(|| crate::signatures::alias_type(name).filter(|_| self.builtins))
    }

    /// Compiles an annotation written in `scope`, substituting its aliases and
    /// resolving statically-known local classes.
    pub fn compile(&self, scope: &str, ty: &Type, work: &dyn Work) -> Result<types::Type> {
        let mut nodes = 0;
        let compiled = ty.compile_with(work, &mut |work, name| {
            let Some(resolved) = self.get(scope, name) else {
                return Ok(
                    lookup_class(&self.classes, scope, name).map(|index| types::Type {
                        name: name.to_owned(),
                        kind: types::TypeKind::Class(index),
                        nullable: false,
                    }),
                );
            };
            nodes += resolved.nodes();
            work.charge(resolved.nodes())?;
            if nodes > MAX_NODES {
                return Err(too_large(work, name));
            }
            Ok(Some(copy_type(resolved, work)?))
        })?;
        if nodes > 0 && compiled.height() > 2 * MAX_HEIGHT {
            return Err(crate::compilation::error(
                work,
                None,
                format_args!("type annotation nests too deeply after expanding its aliases"),
            ));
        }
        Ok(compiled)
    }
}

impl Resolving<'_> {
    fn resolve(&mut self, position: usize, work: &dyn Work) -> Result<()> {
        if self.resolved.at(position)?.is_some() {
            return Ok(());
        }
        let declared = self.declared;
        let entry = declared.at(position)?;
        if let Some(start) = self.path.iter().position(|&open| open == position) {
            let mut cycle = Vec::new();
            for &open in self.path.tail(start)? {
                cycle.push(declared.at(open)?.alias.name.as_str());
            }
            cycle.push(&entry.alias.name);
            let first = &declared.at(*self.path.at(start)?)?.alias;
            return Err(Error::syntax(
                work,
                first.offset as usize,
                if cycle.len() == 2 {
                    format!("type alias {} refers to itself", first.name)
                } else {
                    format!("type alias cycle: {}", cycle.join(" -> "))
                },
            ));
        }
        if self.path.len() >= MAX_HEIGHT {
            return Err(Error::syntax(
                work,
                entry.alias.offset as usize,
                format_args!("type alias {} nests too deeply", entry.alias.name),
            ));
        }
        self.path.push(position);
        let mut nodes = 0;
        let compiled = entry.alias.ty.compile_with(work, &mut |work, name| {
            let Some(target) = self.lookup(&entry.scope, name) else {
                if let Some(ty) = self.builtin(name) {
                    return copy_type(ty, work).map(Some);
                }
                return Ok(lookup_class(self.classes, &entry.scope, name).map(|index| {
                    types::Type {
                        name: name.to_owned(),
                        kind: types::TypeKind::Class(index),
                        nullable: false,
                    }
                }));
            };
            self.resolve(target, work)?;
            let resolved = self
                .resolved
                .at(target)?
                .as_ref()
                .ok_or(crate::checked::violation(
                    "referenced type alias must be resolved",
                ))?;
            nodes += resolved.nodes();
            work.charge(resolved.nodes())?;
            if nodes > MAX_NODES {
                return Err(too_large(work, &entry.alias.name));
            }
            Ok(Some(copy_type(resolved, work)?))
        })?;
        self.path.pop();
        if compiled.height() > MAX_HEIGHT {
            return Err(Error::syntax(
                work,
                entry.alias.offset as usize,
                format_args!("type alias {} nests too deeply", entry.alias.name),
            ));
        }
        *self.resolved.at_mut(position)? = Some(compiled);
        Ok(())
    }

    fn lookup(&self, scope: &str, name: &str) -> Option<usize> {
        if let Some((qualifier, alias)) = name.rsplit_once("::") {
            return scopes(scope).find_map(|scope| {
                let qualified = if scope.is_empty() {
                    qualifier.to_owned()
                } else {
                    format!("{scope}::{qualifier}")
                };
                self.index.get(&(qualified.as_str(), alias)).copied()
            });
        }
        scopes(scope).find_map(|scope| self.index.get(&(scope, name)).copied())
    }

    fn builtin(&self, name: &str) -> Option<&'static types::Type> {
        crate::signatures::alias_type(name).filter(|_| self.builtins)
    }
}

// Expanded aliases can own tens of thousands of nodes. Charge name bytes
// and poll during a copy even when its node count was charged up front.
fn copy_type(ty: &types::Type, work: &dyn Work) -> Result<types::Type> {
    use types::TypeKind;
    work.bytes(ty.name.len())?;
    let kind = match &ty.kind {
        TypeKind::Scalar(scalar) => TypeKind::Scalar(*scalar),
        TypeKind::Array(element) => TypeKind::Array(
            element
                .as_ref()
                .map(|element| -> Result<_> { Ok(Box::new(copy_type(element, work)?)) })
                .transpose()?,
        ),
        TypeKind::Hash(pair) => TypeKind::Hash(
            pair.as_ref()
                .map(|pair| -> Result<_> {
                    Ok(Box::new((
                        copy_type(&pair.0, work)?,
                        copy_type(&pair.1, work)?,
                    )))
                })
                .transpose()?,
        ),
        TypeKind::Shape(fields, open) => {
            let mut copied = Vec::with_capacity(fields.len());
            for field in fields {
                work.bytes(field.name.len())?;
                copied.push(types::Field {
                    name: field.name.clone(),
                    ty: copy_type(&field.ty, work)?,
                    optional: field.optional,
                });
            }
            TypeKind::Shape(copied, *open)
        }
        TypeKind::Union(options) | TypeKind::Tuple(options) => {
            let mut copied = Vec::with_capacity(options.len());
            for option in options {
                copied.push(copy_type(option, work)?);
            }
            if matches!(ty.kind, TypeKind::Union(_)) {
                TypeKind::Union(copied)
            } else {
                TypeKind::Tuple(copied)
            }
        }
        TypeKind::Literal(described) => TypeKind::Literal(
            described
                .as_ref()
                .map(|described| -> Result<_> { Ok(Box::new(copy_type(described, work)?)) })
                .transpose()?,
        ),
        TypeKind::Class(index) => TypeKind::Class(*index),
        TypeKind::Named => TypeKind::Named,
    };
    Ok(types::Type {
        name: ty.name.clone(),
        kind,
        nullable: ty.nullable,
    })
}

/// Resolves `name` written in `scope` to a statically-known local class index.
fn lookup_class(classes: &HashMap<String, Option<u32>>, scope: &str, name: &str) -> Option<u32> {
    if classes.is_empty() || name.contains('.') {
        return None;
    }
    for enclosing in scopes(scope) {
        let found = if enclosing.is_empty() {
            classes.get(name)
        } else {
            let qualified = format!("{enclosing}::{name}");
            classes.get(&qualified)
        };
        if let Some(&class) = found {
            return class;
        }
    }
    None
}

/// A scope and each scope enclosing it, ending with the top level.
fn scopes(scope: &str) -> impl Iterator<Item = &str> {
    let mut next = Some(scope);
    std::iter::from_fn(move || {
        let current = next?;
        next = if current.is_empty() {
            None
        } else {
            Some(current.rsplit_once("::").map_or("", |(parent, _)| parent))
        };
        Some(current)
    })
}

fn too_large(work: &dyn Work, name: &str) -> Error {
    crate::compilation::error(
        work,
        None,
        format_args!("type alias {name} expands to more than {MAX_NODES} types"),
    )
}

/// The qualified name of the namespace a function is compiled in, which is
/// the scope its annotations read aliases from.
pub(super) fn scope(
    namespaces: &[std::sync::Arc<crate::namespace::Definition>],
    namespace: Option<usize>,
) -> &str {
    namespace
        .and_then(|index| namespaces.get(index))
        .map_or("", |namespace| namespace.name.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CallContext, CallOptions, ErrorKind, Limits, compilation::Meter};

    #[test]
    fn alias_copies_charge_field_and_type_name_bytes() {
        let named = types::Type::named("N".repeat(4_096));
        let shape = types::Type {
            name: String::new(),
            kind: types::TypeKind::Shape(
                vec![types::Field {
                    name: vec![b'f'; 4_096],
                    ty: types::Type::named("int".into()),
                    optional: false,
                }],
                false,
            ),
            nullable: false,
        };
        for ty in [named, shape] {
            let mut context = CallContext::new(CallOptions {
                limits: Limits {
                    steps: Some(10),
                    ..Limits::default()
                },
                ..CallOptions::default()
            });
            let error = copy_type(&ty, &Meter::new(&mut context)).unwrap_err();
            assert_eq!(error.kind, ErrorKind::Steps);
        }
    }
}
