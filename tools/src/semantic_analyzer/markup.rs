//! Markup's records (the `markup` grammar's mappings, of HTML, XHTML and
//! XUL; see `Mapping::elements`): records at the values of elements'
//! attributes, by the elements' rules, in the contexts of the elements around
//! them whose rules are scopes (ex: an element's id, `UI_<id>`, for its menu
//! items' ids and its `data-l10n-id`'s Fluent message), lexed as
//! spec_tokenizer lexes markup (tags and attributes, with their positions).

use serde_json::json;

use super::{
    Analysis, CompiledMapping, Record, Role, byte_location, line_starts_of, rule_records,
    template_globals,
};
use crate::file_format::analysis::SourceRange;
use crate::tree_sitter_support::spec_tokenizer::{Item, lex};

/// HTML's void elements, which have no end tags.
const VOID: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source", "track",
    "wbr",
];

/// Whether an attribute's value is a name a rule can use (not preprocessed
/// or templated, ex: `#expand __ID__`, or `${id}`).
fn is_name(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.'))
}

/// The records of a markup document `source` by `mapping`'s element rules.
pub(super) fn markup_records(
    mapping: &CompiledMapping,
    source: &str,
    analysis: &mut Analysis,
) -> Result<(), String> {
    markup_records_in(mapping, source, 0..source.len(), None, analysis)
}

/// The records of the markup in `range` of `source` (ex: a JS template
/// string's, a custom element's markup; see `Mapping::markup_query`) by
/// `mapping`'s element rules, in `outer`'s context (if any) where no element
/// of its own is a scope.
pub(super) fn markup_records_in(
    mapping: &CompiledMapping,
    full_source: &str,
    range: std::ops::Range<usize>,
    outer: Option<(String, String)>,
    analysis: &mut Analysis,
) -> Result<(), String> {
    let line_starts = line_starts_of(full_source);
    let offset = range.start;
    let source = &full_source[range];
    // (The open elements, by their names, and their scopes' contexts.)
    let mut stack: Vec<(String, Option<(String, String)>)> = vec![("".to_string(), outer)];
    for item in lex(source, false) {
        match item {
            Item::Start { range, name, attrs } => {
                let self_closing = source[range.clone()].trim_end().ends_with("/>")
                    || VOID.contains(&name.as_str());
                let attrs: Vec<(String, std::ops::Range<usize>)> = attrs
                    .into_iter()
                    .filter_map(|(name_range, value)| {
                        // (The lexer's attribute names' ranges run to their
                        // values' quotes.)
                        let name = source[name_range]
                            .trim_end_matches(|c: char| c == '=' || c.is_whitespace())
                            .to_ascii_lowercase();
                        Some((name, value?))
                    })
                    .collect();
                let id = attrs
                    .iter()
                    .find(|(attr, _)| attr == "id")
                    .map(|(_, value)| source[value.clone()].to_string())
                    .unwrap_or_default();
                let enclosing = stack.iter().rev().find_map(|(_, scope)| scope.clone());
                let mut own_scope: Option<(String, String)> = None;
                // (Scopes first, so that the element's other attributes'
                // records are in its scope.)
                let mut rules: Vec<_> = mapping.elements.iter().collect();
                rules.sort_by_key(|rule| !rule.scope);
                for rule in rules {
                    if !rule.tags.is_empty() && !rule.tags.contains(&name) {
                        continue;
                    }
                    for (attr, value_range) in &attrs {
                        if *attr != rule.attr {
                            continue;
                        }
                        let value = &source[value_range.clone()];
                        if !is_name(value) {
                            continue;
                        }
                        let captures = vec![
                            ("value".to_string(), value.to_string()),
                            ("tag".to_string(), name.clone()),
                            ("id".to_string(), id.clone()),
                            ("attr".to_string(), attr.clone()),
                        ];
                        let globals = template_globals(&[], &captures);
                        let sym = rule.sym.render(&globals).map_err(|e| e.to_string())?;
                        let pretty = rule.pretty.render(&globals).map_err(|e| e.to_string())?;
                        let syntax_kind = rule
                            .syntax_kind
                            .render(&globals)
                            .map_err(|e| e.to_string())?;
                        let context = match rule.scope {
                            true => enclosing.clone(),
                            false => own_scope.clone().or_else(|| enclosing.clone()),
                        }
                        .unwrap_or_default();
                        let loc = byte_location(
                            full_source,
                            &line_starts,
                            offset + value_range.start..offset + value_range.end,
                        );
                        if let Some((kind, impl_kind)) = &rule.structured
                            && rule.role == Role::Def
                        {
                            analysis.records.push(Record::Structured(
                                loc,
                                json!({
                                    "loc": loc,
                                    "structured": 1,
                                    "pretty": pretty,
                                    "sym": sym,
                                    "kind": kind,
                                    "implKind": impl_kind,
                                    "bindingSlots": [],
                                }),
                            ));
                        }
                        rule_records(
                            &mut analysis.records,
                            rule.role,
                            byte_location(
                                full_source,
                                &line_starts,
                                offset + value_range.start..offset + value_range.end,
                            ),
                            &syntax_kind,
                            None,
                            pretty.clone(),
                            sym.clone(),
                            SourceRange::default(),
                            (context.1, context.0),
                            rule.slot,
                        );
                        if rule.scope && rule.role == Role::Def {
                            own_scope = Some((sym, pretty));
                        }
                    }
                }
                if !self_closing {
                    stack.push((name, own_scope));
                }
            }
            Item::End { name, .. } => {
                if let Some(at) = stack.iter().rposition(|(open, _)| *open == name)
                    && at > 0
                {
                    stack.truncate(at);
                }
            }
            _ => {}
        }
    }
    Ok(())
}
