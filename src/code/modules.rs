//! Host-side validation of independent imports against the same script.

use super::{Code, Unit};
use crate::{Engine, Error, ErrorKind, Result, diagnostic::Diagnostic, syntax, typing};
use std::collections::HashSet;

/// The main script's lookups that an appended import could change, including
/// misses. Only an unmetered host check keeps these, for one batch.
#[derive(Default)]
pub(crate) struct Dependencies {
    pub offset: usize,
    pub functions: HashSet<String>,
    pub enums: HashSet<String>,
    pub paths: HashSet<String>,
    required: HashSet<String>,
    pub appended: Option<(String, u32)>,
    pub reusable: bool,
    pub warnings: Vec<Diagnostic>,
}

impl Dependencies {
    /// Records a call that reached the table of published functions.
    pub(crate) fn record_function(&mut self, name: &str) {
        if !self.functions.contains(name) {
            self.functions.insert(name.to_owned());
        }
    }

    /// Records an enum lookup, including one made while resolving a type.
    pub(crate) fn record_enum(&mut self, name: &str) {
        if !self.enums.contains(name) {
            self.enums.insert(name.to_owned());
        }
    }

    /// A lookup outside the declaration walk, such as a default argument,
    /// can start resolving when the appended import supplies that path.
    pub(crate) fn record_path(&mut self, name: String) {
        if !self.required.contains(&name) {
            self.paths.insert(name);
        }
    }

    /// Separates the extra request from imports made by the script itself.
    pub(crate) fn resolved(&mut self, path: &str, id: u32, offset: usize) {
        if offset == self.offset {
            self.appended = Some((path.to_owned(), id));
        } else {
            self.required.insert(path.to_owned());
        }
    }

    /// Whether the script already loaded this exact path.
    pub(crate) fn already_required(&self, path: &str) -> bool {
        self.required.contains(path)
    }
}

impl Engine {
    /// Checks each module against the same main script without executing it.
    ///
    /// In input order, returns the first error that [compiling](Self::compile)
    /// `source` followed by `\nrequire("name")\n` would return. Each name is
    /// literal, even if it contains `#{...}`. An empty list succeeds without
    /// checking the main script. The iterator may run on a checker thread.
    ///
    /// Independent modules share one check of the main script. If an export
    /// can change a lookup in the script, that pair is checked in full.
    ///
    /// ```
    /// let mut engine = vibescript::Engine::new();
    /// engine.set_module_sources([
    ///     ("a.vibe".into(), "def f -> int; 1; end".into()),
    ///     ("b.vibe".into(), "def f -> string; \"b\"; end".into()),
    /// ].into())?;
    /// engine.check_modules("def run; 42; end", ["a", "b"])?;
    /// # Ok::<(), vibescript::Error>(())
    /// ```
    pub fn check_modules<I>(&self, source: &str, names: I) -> Result<()>
    where
        I: IntoIterator,
        I::Item: AsRef<str>,
        I::IntoIter: Send,
    {
        let mut names = names.into_iter();
        let mut check = || self.check_pairs(source, &mut names);
        crate::threads::on_stack(typing::STACK, &mut check).unwrap_or_else(|_| check())
    }

    fn check_pairs(
        &self,
        source: &str,
        names: impl Iterator<Item = impl AsRef<str>>,
    ) -> Result<()> {
        let mut names = names.peekable();
        if names.peek().is_none() {
            return Ok(());
        }
        if source.len() > syntax::MAX_SOURCE {
            return self.compile(source).map(drop);
        }
        let mut pair = source.to_owned();
        let hosts: Vec<_> = self.hosts.iter().collect();
        let resolve = |path: &str, origin: Option<&crate::loading::Origin>, ctx: &mut _| {
            self.loader.source(path, origin, ctx)
        };
        let empty = syntax::Declarations::default();
        let mut dependencies = Dependencies::default();
        for name in names {
            let path = name.as_ref();
            pair.truncate(source.len());
            append_require(&mut pair, path);
            if dependencies.reusable && pair.len() <= syntax::MAX_SOURCE {
                if dependencies.already_required(path) {
                    continue;
                }
                let input = typing::Input {
                    source: &pair,
                    parsed: &empty,
                    tokens: &[],
                    hosts: &hosts,
                    declared: &self.declared,
                    file: false,
                    origin: None,
                    modules: Some(&resolve),
                    #[cfg(not(test))]
                    budget: Default::default(),
                    #[cfg(test)]
                    budget: crate::compilation::Budget {
                        faults: Some(self.loader.faults.clone()),
                        ..Default::default()
                    },
                    observe: None,
                    annotate: false,
                };
                if let Some(diagnostics) = typing::check_request(&input, path, &mut dependencies)? {
                    if diagnostics.is_empty() {
                        continue;
                    }
                    return Err(Error::from_diagnostics(
                        ErrorKind::Type,
                        diagnostics,
                        &crate::source::Source::compile(&pair, &())?,
                    ));
                }
            }
            let unit = if dependencies.reusable {
                Unit::Script
            } else {
                dependencies = Dependencies {
                    offset: source.len() + 1,
                    ..Dependencies::default()
                };
                Unit::Pair(&mut dependencies)
            };
            Code::compile_typed(
                &pair,
                self.hosts.iter(),
                &self.declared,
                unit,
                &(),
                Some(&self.loader),
            )?;
        }
        Ok(())
    }
}

/// Spell the same double-quoted literal as JSON, also protecting Vibescript
/// interpolation so even a filename containing source text stays a name.
fn append_require(pair: &mut String, path: &str) {
    pair.push_str("\nrequire(\"");
    let mut chars = path.chars().peekable();
    while let Some(ch) = chars.next() {
        // Once oversized, the ordinary source guard needs no more of the name.
        if pair.len() > syntax::MAX_SOURCE {
            return;
        }
        match ch {
            '"' => pair.push_str("\\\""),
            '\\' => pair.push_str("\\\\"),
            '#' if chars.peek() == Some(&'{') => pair.push_str("\\#"),
            '\n' => pair.push_str("\\n"),
            '\r' => pair.push_str("\\r"),
            '\t' => pair.push_str("\\t"),
            '\x08' => pair.push_str("\\b"),
            '\x0c' => pair.push_str("\\f"),
            c if c < ' ' => pair.push_str(&format!("\\u{:04x}", c as u32)),
            c => pair.push(c),
        }
    }
    pair.push_str("\")\n");
}
