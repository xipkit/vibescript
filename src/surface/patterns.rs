//! The rename table as call patterns and replacement templates.

use crate::signatures::builtins::PATTERNS;

/// What a pattern calls a member on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Callee {
    /// A member of the receiver, `$x.name`.
    Member,
    /// A namespace member, such as `Time.gm`.
    Namespace(&'static str),
    /// A global function.
    Global,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArgPattern {
    /// `$name`: one positional argument.
    Capture(&'static str),
    /// `...`: every other argument and the block.
    Rest,
    /// `:name`: a positional symbol literal.
    Symbol(&'static str),
    /// `name: $value` or `name: literal`.
    Keyword(&'static str, KeywordValue),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeywordValue {
    Capture(&'static str),
    Literal(&'static str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TemplatePiece {
    Text(&'static str),
    /// `$x`, the receiver.
    Receiver,
    /// `$name`, a captured argument.
    Capture(&'static str),
    /// `...`, the remaining arguments.
    Rest,
}

/// What a matched call becomes.
#[derive(Clone, Copy, Debug)]
pub enum Change {
    /// A replacement built from the template's pieces.
    Template(&'static [TemplatePiece]),
    /// No mechanical replacement; the hint says what to write instead.
    Manual(&'static str),
}

/// One rename entry, ready to match calls.
#[derive(Clone, Debug)]
pub struct Pattern {
    /// The table's receiver: a type such as `array`, `T` for every type,
    /// `error`, `global` or a namespace.
    pub receiver: &'static str,
    pub name: &'static str,
    pub callee: Callee,
    /// The argument patterns; `None` matches a call without arguments or a block.
    pub args: Option<&'static [ArgPattern]>,
    pub rewrite: Change,
    /// The canonical name of a plain rename, such as `length` for `size`
    /// or `Time.utc` for `Time.gm`.
    pub canonical: Option<&'static str>,
}

impl Pattern {
    /// Whether the replacement is an operator expression, which may need
    /// parentheses where the call stood.
    pub fn operator(&self) -> bool {
        let Change::Template(pieces) = self.rewrite else {
            return false;
        };
        pieces.iter().any(|piece| {
            matches!(piece, TemplatePiece::Text(text)
                if [" == ", " % ", " <=> ", " * ", " + ", "] = "].iter().any(|op| text.contains(op)))
        })
    }

    /// What to write instead, for a diagnostic: the replacement with its
    /// placeholders named, such as "use `x == nil`", or the manual hint.
    pub fn advice(&self) -> String {
        let pieces = match self.rewrite {
            Change::Manual(hint) => return hint.to_owned(),
            Change::Template(pieces) => pieces,
        };
        if let Some(canonical) = self.canonical {
            return format!("use `{canonical}`");
        }
        let text: String = pieces
            .iter()
            .map(|piece| match *piece {
                TemplatePiece::Text(text) => text,
                TemplatePiece::Receiver => "x",
                TemplatePiece::Capture(name) => name,
                TemplatePiece::Rest => "...",
            })
            .collect();
        format!("use `{text}`")
    }

    /// How often the template repeats the receiver.
    pub fn receiver_uses(&self) -> usize {
        match self.rewrite {
            Change::Template(pieces) => pieces
                .iter()
                .filter(|piece| **piece == TemplatePiece::Receiver)
                .count(),
            Change::Manual(_) => 0,
        }
    }
}

/// Every rename entry except the `*` rules for empty parentheses and type
/// names, which have rules of their own.
pub fn patterns() -> &'static [Pattern] {
    PATTERNS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_every_entry() {
        let patterns = patterns();
        let size = patterns
            .iter()
            .find(|p| p.receiver == "array" && p.name == "size")
            .unwrap();
        assert_eq!(size.callee, Callee::Member);
        assert_eq!(size.args, None);
        assert_eq!(size.advice(), "use `length`");
        let sub = patterns
            .iter()
            .find(|p| p.receiver == "string" && p.name == "sub")
            .unwrap();
        assert_eq!(
            sub.args,
            Some(
                &[
                    ArgPattern::Capture("pattern"),
                    ArgPattern::Rest,
                    ArgPattern::Keyword("regex", KeywordValue::Literal("true")),
                ][..]
            )
        );
        let gm = patterns.iter().find(|p| p.name == "gm").unwrap();
        assert_eq!(gm.callee, Callee::Namespace("Time"));
        let store = patterns.iter().find(|p| p.name == "store").unwrap();
        assert!(store.operator());
        let nil = patterns.iter().find(|p| p.name == "nil?").unwrap();
        assert!(nil.operator());
        assert!(matches!(
            patterns.iter().find(|p| p.name == "tap").unwrap().rewrite,
            Change::Manual(_)
        ));
    }
}
