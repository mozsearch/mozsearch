//! Algorithms' variables (`<var>`s, and in Bikeshed, `|x|`s) as symbols of
//! their own, scoped to their algorithms, and algorithms' parameters, from
//! their signatures, with their types and defaults.
//!
//! A signature is what an algorithm's intro (see `algorithm_intro`) says after
//! its definition, up to its ":", in either of the forms specs use:
//! - Infra's (whatwg/infra#728), with the parameter's name first and its type
//!   after it, in parentheses, and its default after that: "To <dfn>insert</dfn>
//!   <var>node</var> (a <a for=/>node</a>) into <var>parent</var> (a
//!   <a for=/>node</a>) ..., given <var>suppressObservers</var> (a boolean)
//!   with default false:";
//! - and the older one, with the type before the name, and the default after
//!   it: "To <dfn>insert</dfn> a <a for=/>node</a> <var>node</var> into a
//!   <a for=/>node</a> <var>parent</var> ..., with an optional boolean
//!   <var>suppressObservers</var> (default false):".
//!
//! Both give the same parameters (see `Param::same_as`), each with the words
//! before it (its `connector`, ex: "into"), which calls of the algorithm have
//! before its argument.  Variables are declared by their algorithm's
//! signature, or by its steps ("Let <var>x</var> be", "For each <var>x</var>
//! of"); one which isn't is declared where it's first used.  A variable in an
//! algorithm nested in another (ex: steps run "in parallel") is the inner
//! one's if it declares it, or else the outer one's which does.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;

use serde::{Deserialize, Serialize};

use super::{InContext, algorithm_intro};

/// A piece of an algorithm's text.
#[derive(Clone, Debug, PartialEq)]
pub enum AtomKind {
    /// A variable, by its name.
    Var(String),
    /// A reference, by its index in the references given.
    Link(usize),
    /// A word of the text, lowercased.
    Word(String),
    /// Punctuation which separates phrases: `(`, `)`, `,`, `:`, `;`, `.`.
    Punct(char),
}

#[derive(Clone, Debug)]
pub struct Atom {
    pub kind: AtomKind,
    /// Its range (for a variable, its name's).
    pub range: Range<usize>,
}

/// Elements whose contents aren't the algorithm's text (ex: code examples).
const SKIPPED_ELEMENTS: &[&str] = &["pre", "xmp", "script", "style"];

/// Whether `rest` starts with a start tag named `name`.
fn starts_with_tag(rest: &str, name: &str) -> bool {
    rest.len() > name.len() + 1
        && rest.as_bytes()[0] == b'<'
        && rest[1..]
            .get(..name.len())
            .is_some_and(|n| n.eq_ignore_ascii_case(name))
        && matches!(
            rest.as_bytes()[name.len() + 1],
            b'>' | b' ' | b'\t' | b'\n' | b'\r' | b'/'
        )
}

/// `text` without its markup, with its whitespace collapsed.
fn plain(text: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in text.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The text a reference shows (ex: "strings" for `[=string|strings=]`,
/// "node" for `<a for=/>node</a>`, "AbortSignal" for `{{AbortSignal}}`).
pub fn link_text(source: &str) -> String {
    let text = plain(source);
    let inner = [
        ("[=", "=]"),
        ("[$", "$]"),
        ("[:", ":]"),
        ("{{", "}}"),
        ("<{", "}>"),
        ("[[", "]]"),
        ("''", "''"),
        ("'", "'"),
        ("<<", ">>"),
    ]
    .iter()
    .find_map(|(open, close)| text.strip_prefix(open)?.strip_suffix(close));
    match inner {
        Some(inner) => {
            let shown = inner.rsplit('|').next().unwrap_or(inner);
            let shown = if inner.contains('|') {
                shown
            } else {
                shown.rsplit('/').next().unwrap_or(shown)
            };
            shown.trim_start_matches('!').trim().to_string()
        }
        None => text,
    }
}

/// The atoms of `src[range]`: its variables, the references in `refs` (by
/// their ranges, sorted by where they start) which are in it, and its words
/// and punctuation, without markup (and without elements' which aren't the
/// algorithm's text, see `SKIPPED_ELEMENTS`).  With `bikeshed`, `|x|` is a
/// variable too.
pub fn atoms(src: &str, range: Range<usize>, bikeshed: bool, refs: &[Range<usize>]) -> Vec<Atom> {
    let bytes = src.as_bytes();
    let end = range.end.min(src.len());
    let mut out = vec![];
    let mut r = refs.partition_point(|rr| rr.start < range.start);
    let mut i = range.start;
    let mut word: Option<usize> = None;
    let flush = |out: &mut Vec<Atom>, word: &mut Option<usize>, at: usize| {
        if let Some(start) = word.take() {
            let text = &src[start..at];
            out.push(Atom {
                kind: AtomKind::Word(text.to_lowercase()),
                range: start..at,
            });
        }
    };
    while i < end {
        while r < refs.len() && refs[r].start < i {
            r += 1;
        }
        if r < refs.len() && refs[r].start == i && refs[r].end > i {
            flush(&mut out, &mut word, i);
            out.push(Atom {
                kind: AtomKind::Link(r),
                range: refs[r].clone(),
            });
            i = refs[r].end;
            r += 1;
            continue;
        }
        let c = bytes[i];
        if c == b'<' {
            flush(&mut out, &mut word, i);
            let rest = &src[i..end];
            if rest.starts_with("<!--") {
                i = rest.find("-->").map_or(end, |e| i + e + 3);
                continue;
            }
            if starts_with_tag(rest, "var")
                && let Some(open_end) = rest.find('>')
                && let Some(close) = rest[open_end..].find("</var>")
            {
                // (Its name's range, without its tags or whitespace.)
                let content = i + open_end + 1..i + open_end + close;
                let text = &src[content.clone()];
                let name_range = content.start + (text.len() - text.trim_start().len())
                    ..content.start + text.trim_end().len();
                let name = plain(text);
                let next = i + open_end + close + "</var>".len();
                if !name.is_empty() {
                    out.push(Atom {
                        kind: AtomKind::Var(name),
                        range: name_range,
                    });
                }
                i = next;
                continue;
            }
            if let Some(name) = SKIPPED_ELEMENTS
                .iter()
                .find(|name| starts_with_tag(rest, name))
            {
                let close = format!("</{}", name);
                i = rest
                    .to_ascii_lowercase()
                    .find(&close)
                    .map_or(end, |e| i + e + close.len());
                continue;
            }
            i = rest.find('>').map_or(i + 1, |e| i + e + 1);
            continue;
        }
        if bikeshed && c == b'|' {
            flush(&mut out, &mut word, i);
            if bytes.get(i + 1) == Some(&b'|') {
                i += 2;
                continue;
            }
            let line_end = src[i + 1..end].find('\n').map_or(end, |e| i + 1 + e);
            let close = src[i + 1..line_end].find('|').map(|e| i + 1 + e);
            match close {
                Some(close)
                    if close > i + 1
                        && !src[i + 1..close].starts_with(' ')
                        && !src[i + 1..close].ends_with(' ') =>
                {
                    out.push(Atom {
                        kind: AtomKind::Var(src[i + 1..close].to_string()),
                        range: i + 1..close,
                    });
                    i = close + 1;
                }
                _ => i += 1,
            }
            continue;
        }
        let ch = src[i..].chars().next().unwrap_or(' ');
        if ch.is_whitespace() {
            flush(&mut out, &mut word, i);
            i += ch.len_utf8();
            continue;
        }
        // (A "." ends a sentence only before whitespace or markup, not in
        // "e.g." or "U+0020".)
        let is_punct = match ch {
            '(' | ')' | ',' | ':' | ';' => true,
            '.' => bytes
                .get(i + 1)
                .is_none_or(|b| b.is_ascii_whitespace() || *b == b'<'),
            _ => false,
        };
        if is_punct {
            flush(&mut out, &mut word, i);
            out.push(Atom {
                kind: AtomKind::Punct(ch),
                range: i..i + 1,
            });
            i += 1;
            continue;
        }
        if word.is_none() {
            word = Some(i);
        }
        i += ch.len_utf8();
    }
    flush(&mut out, &mut word, end);
    out
}

/// A parameter of an algorithm, from its signature.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Param {
    pub name: String,
    /// Its type, as written but for its article (and "optional"), ex: "node",
    /// "null or a node", "list of strings".
    #[serde(rename = "type", default, skip_serializing_if = "String::is_empty")]
    pub type_pretty: String,
    /// The symbol of the first term its type references, if any.
    #[serde(rename = "typesym", default, skip_serializing_if = "Option::is_none")]
    pub type_sym: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
    /// The words before it in the signature (ex: "into", "given"), which
    /// calls of the algorithm have before its argument.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub connector: String,
    /// Its variable's symbol.
    #[serde(default)]
    pub sym: String,
    /// Where it's declared.
    #[serde(skip)]
    pub range: Range<usize>,
}

impl Param {
    /// Whether it's the same parameter as `other`, as the two forms of
    /// signatures give them: the same name, type (but for its articles, and
    /// without "optional" and "either"), and default (whichever words say
    /// it's optional, and connect it).
    pub fn same_as(&self, other: &Param) -> bool {
        // (And "-or-" as " or ", ex: the DOM Standard's older
        // "string-or-null".)
        let words = |text: &str| -> Vec<String> {
            text.to_lowercase()
                .replace("-or-", " or ")
                .split_whitespace()
                .map(|w| w.trim_matches(',').to_string())
                .filter(|w| {
                    !matches!(
                        w.as_str(),
                        "" | "a" | "an" | "the" | "optional" | "optionally" | "either"
                    )
                })
                .collect()
        };
        self.name == other.name
            && words(&self.type_pretty) == words(&other.type_pretty)
            && self.default.as_deref().map(words) == other.default.as_deref().map(words)
    }
}

/// An algorithm's signature: its parameters, in order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Signature {
    pub params: Vec<Param>,
}

/// Words which separate a signature's parameters (and which are a
/// parameter's connector, before it).
const DELIMITER_WORDS: &[&str] = &["given", "with", "and", "takes", "accepts"];

/// Prepositions which start the phrase before a parameter in the older
/// form, before its type (ex: "into a node"), and are its connector.
const PREPOSITIONS: &[&str] = &[
    "to", "into", "from", "for", "in", "on", "at", "before", "after", "against", "using", "within",
    "as", "by", "onto", "upon", "via", "than", "between", "across", "through", "of",
];

/// Words which end a signature: its algorithm's description has begun (ex:
/// "The <dfn>length</dfn> of a <var>node</var> is ...", or an IDL member's
/// "method steps are to return ...").
const END_WORDS: &[&str] = &[
    "steps", "is", "are", "returns", "return", "runs", "run", "if", "then", "whose", "means",
    "must", "should", "which",
];

/// The text of a phrase's atoms, with references as they show (see
/// `link_text`), and the symbol of its first reference.
fn phrase_text(
    src: &str,
    atoms: &[Atom],
    refs: &[(Range<usize>, &str)],
) -> (String, Option<String>) {
    let mut text = String::new();
    let mut sym = None;
    let mut prev_end: Option<usize> = None;
    for atom in atoms {
        let piece = match &atom.kind {
            AtomKind::Link(r) => {
                if sym.is_none() {
                    sym = Some(refs[*r].1.to_string());
                }
                link_text(&src[atom.range.clone()])
            }
            AtomKind::Var(name) => name.clone(),
            AtomKind::Word(_) => src[atom.range.clone()].to_string(),
            AtomKind::Punct(c) => c.to_string(),
        };
        // (A space between pieces only where the source has whitespace
        // between them, but for markup, ex: `"<code>default</code>"`.)
        let spaced = prev_end.is_some_and(|end| {
            let gap = src.get(end..atom.range.start).unwrap_or(" ");
            let mut in_tag = false;
            gap.chars().any(|c| match c {
                '<' => {
                    in_tag = true;
                    false
                }
                '>' if in_tag => {
                    in_tag = false;
                    false
                }
                _ => !in_tag && c.is_whitespace(),
            })
        });
        if spaced {
            text.push(' ');
        }
        text.push_str(&piece);
        prev_end = Some(atom.range.end);
    }
    (text, sym)
}

/// A type's text without its leading article and "optional", and whether it
/// had "optional".
fn type_words(text: &str) -> (String, bool) {
    let mut words: Vec<&str> = text.split_whitespace().collect();
    let is_optional =
        |w: &str| w.eq_ignore_ascii_case("optional") || w.eq_ignore_ascii_case("optionally");
    let optional = words.iter().any(|w| is_optional(w));
    words.retain(|w| !is_optional(w));
    while words
        .first()
        .is_some_and(|w| matches!(w.to_lowercase().as_str(), "a" | "an" | "the" | "either"))
    {
        words.remove(0);
    }
    (words.join(" "), optional)
}

/// The index of the `)` matching the `(` at `open`, if any.
fn matching_paren(atoms: &[Atom], open: usize) -> Option<usize> {
    let mut depth = 0;
    for (j, atom) in atoms.iter().enumerate().skip(open) {
        match atom.kind {
            AtomKind::Punct('(') => depth += 1,
            AtomKind::Punct(')') => {
                depth -= 1;
                if depth == 0 {
                    return Some(j);
                }
            }
            _ => {}
        }
    }
    None
}

/// Whether an atom ends a default's value (in "with default V").
fn ends_value(atom: &Atom) -> bool {
    match &atom.kind {
        AtomKind::Punct(c) => matches!(c, ',' | ':' | ';' | '.' | ')'),
        AtomKind::Word(w) => DELIMITER_WORDS.contains(&w.as_str()),
        _ => false,
    }
}

/// The parameters of a signature: `atoms` are the intro's after the
/// algorithm's definition, up to its end.  (In the older form, a type's
/// phrase can have commas and "and"s, ex: "a list of nodes and strings
/// <var>nodes</var>", or "<code>"default"</code>, null, or a
/// {{CustomElementRegistry}} object <var>registry</var>", which only separate
/// parameters after one; and its type can follow it, as "<var>x</var>,
/// which must be either a T or a U".)
pub fn parse_signature(src: &str, atoms: &[Atom], refs: &[(Range<usize>, &str)]) -> Vec<Param> {
    let word = |j: usize| match atoms.get(j).map(|a| &a.kind) {
        Some(AtomKind::Word(w)) => Some(w.as_str()),
        _ => None,
    };
    let mut params: Vec<Param> = vec![];
    // The atoms since the last delimiter (or parameter), the delimiter, and
    // whether those said "optional(ly)".
    let mut phrase: Vec<usize> = vec![];
    let mut connector = String::new();
    let mut optional = false;
    let mut j = 0;
    while j < atoms.len() {
        match &atoms[j].kind {
            AtomKind::Punct(':') | AtomKind::Punct('.') => break,
            AtomKind::Word(w) if END_WORDS.contains(&w.as_str()) => break,
            AtomKind::Word(w) if matches!(w.as_str(), "optional" | "optionally") => {
                optional = true;
                j += 1;
            }
            // (A type's commas and "and"s, but between parameters.)
            AtomKind::Punct(',') | AtomKind::Punct(';') | AtomKind::Word(_)
                if !phrase.is_empty()
                    && matches!(
                        &atoms[j].kind,
                        AtomKind::Punct(',' | ';') | AtomKind::Word(_)
                    )
                    && (matches!(&atoms[j].kind, AtomKind::Punct(_)) || word(j) == Some("and")) =>
            {
                phrase.push(j);
                j += 1;
            }
            // (Ex: "a header (<var>name</var>, <var>value</var>)".)
            AtomKind::Punct(',')
            | AtomKind::Punct(';')
            | AtomKind::Punct('(')
            | AtomKind::Punct(')') => {
                phrase.clear();
                j += 1;
            }
            AtomKind::Word(w) if DELIMITER_WORDS.contains(&w.as_str()) => {
                connector = w.clone();
                phrase.clear();
                j += 1;
            }
            AtomKind::Var(name) => {
                let mut param = Param {
                    name: name.clone(),
                    range: atoms[j].range.clone(),
                    connector: std::mem::take(&mut connector),
                    optional: std::mem::take(&mut optional),
                    ..Param::default()
                };
                // (The phrase before it: its connector's prepositions, and in
                // the older form, its type; but its trailing commas and
                // "and"s.)
                while phrase.last().is_some_and(|&k| {
                    matches!(&atoms[k].kind, AtomKind::Punct(_)) || word(k) == Some("and")
                }) {
                    phrase.pop();
                }
                let mut lead = phrase
                    .iter()
                    .take_while(|&&k| word(k).is_some_and(|w| PREPOSITIONS.contains(&w)))
                    .count();
                // (Or the words up to a preposition right before the type's
                // article, ex: "with type from a byte sequence ...".)
                if lead == 0
                    && let Some(article) = phrase
                        .iter()
                        .position(|&k| word(k).is_some_and(|w| matches!(w, "a" | "an" | "the")))
                    && article > 0
                    && word(phrase[article - 1]).is_some_and(|w| PREPOSITIONS.contains(&w))
                {
                    lead = article;
                }
                let words_text = |range: &[usize]| -> String {
                    range
                        .iter()
                        .map(|&k| &src[atoms[k].range.clone()])
                        .collect::<Vec<_>>()
                        .join(" ")
                };
                if lead > 0 {
                    param.connector = words_text(&phrase[..lead]);
                }
                let type_atoms: Vec<Atom> =
                    phrase[lead..].iter().map(|&k| atoms[k].clone()).collect();
                let set_type = |param: &mut Param, type_atoms: &[Atom]| {
                    let (text, sym) = phrase_text(src, type_atoms, refs);
                    let (text, optional) = type_words(&text);
                    param.type_pretty = text;
                    param.type_sym = sym;
                    param.optional |= optional;
                };
                let mut k = j + 1;
                let paren = matches!(atoms.get(k).map(|a| &a.kind), Some(AtomKind::Punct('(')))
                    .then(|| matching_paren(atoms, k))
                    .flatten();
                match paren {
                    Some(close) => {
                        let inner = &atoms[k + 1..close];
                        let first_word = match inner.first().map(|a| &a.kind) {
                            Some(AtomKind::Word(w)) => Some(w.as_str()),
                            _ => None,
                        };
                        if first_word == Some("default") {
                            // (The older form's "(default false)".)
                            let value: Vec<Atom> = inner[1..]
                                .iter()
                                .filter(|a| a.kind != AtomKind::Punct(':'))
                                .cloned()
                                .collect();
                            param.default = Some(phrase_text(src, &value, refs).0);
                            if !type_atoms.is_empty() {
                                set_type(&mut param, &type_atoms);
                            }
                        } else if type_atoms.is_empty()
                            || matches!(inner.first().map(|a| &a.kind), Some(AtomKind::Link(_)))
                            || first_word.is_some_and(|w| {
                                matches!(
                                    w,
                                    "a" | "an"
                                        | "the"
                                        | "null"
                                        | "either"
                                        | "one"
                                        | "optional"
                                        | "any"
                                )
                            })
                        {
                            // (Infra's form: "x (a T)", and "with default V",
                            // with the words before it its connector, ex:
                            // "that implements <var>interface</var> (an
                            // interface)".)
                            set_type(&mut param, inner);
                            // (But articles, ex: "an optional <var>x</var>
                            // (a T)".)
                            let words: Vec<usize> = phrase[lead..]
                                .iter()
                                .copied()
                                .filter(|&k| {
                                    !word(k).is_some_and(|w| matches!(w, "a" | "an" | "the"))
                                })
                                .collect();
                            if !words.is_empty() {
                                let text = words_text(&words);
                                param.connector = match param.connector.is_empty() {
                                    true => text,
                                    false => format!("{} {}", param.connector, text),
                                };
                            }
                        } else {
                            set_type(&mut param, &type_atoms);
                        }
                        k = close + 1;
                        let with_default =
                            word(k) == Some("with") && word(k + 1) == Some("default");
                        if with_default {
                            let start = k + 2;
                            let stop = atoms[start..]
                                .iter()
                                .position(ends_value)
                                .map_or(atoms.len(), |e| start + e);
                            param.default = Some(phrase_text(src, &atoms[start..stop], refs).0);
                            k = stop;
                        }
                    }
                    None => {
                        // (The older form's type after it: ", which must be
                        // either a T or a U".)
                        let after = if atoms.get(k).map(|a| &a.kind) == Some(&AtomKind::Punct(','))
                        {
                            k + 1
                        } else {
                            k
                        };
                        if word(after) == Some("which")
                            && word(after + 1) == Some("must")
                            && word(after + 2) == Some("be")
                        {
                            let start = after + 3;
                            let stop = atoms[start..]
                                .iter()
                                .position(|a| {
                                    matches!(a.kind, AtomKind::Punct(',' | ':' | ';' | '.'))
                                })
                                .map_or(atoms.len(), |e| start + e);
                            set_type(&mut param, &atoms[start..stop]);
                            k = stop;
                        } else if !type_atoms.is_empty() {
                            set_type(&mut param, &type_atoms);
                        }
                    }
                }
                params.push(param);
                phrase.clear();
                j = k;
            }
            _ => {
                phrase.push(j);
                j += 1;
            }
        }
    }
    params
}

/// The arguments' names of an IDL member's name, ex: "node" and "child" for
/// "insertBefore(node, child)" (but not for "insertBefore()").
fn member_args(name: &str) -> Option<Vec<String>> {
    let inner = name.strip_suffix(')')?;
    let (_, args) = inner.split_once('(')?;
    let args: Vec<String> = args
        .split(',')
        .map(|arg| arg.trim().trim_start_matches("...").to_string())
        .filter(|arg| !arg.is_empty() && arg.chars().all(|c| c.is_alphanumeric() || c == '_'))
        .collect();
    (!args.is_empty()).then_some(args)
}

/// The variables a run of step atoms declares: "Let <var>x</var> (and
/// <var>y</var>) be", "For each <var>x</var> (→ <var>y</var>) of".
fn declarations(atoms: &[Atom]) -> Vec<usize> {
    let word = |j: usize| match atoms.get(j).map(|a| &a.kind) {
        Some(AtomKind::Word(w)) => Some(w.as_str()),
        _ => None,
    };
    let mut out = vec![];
    let mut j = 0;
    while j < atoms.len() {
        let start = match word(j) {
            Some("let") => Some(j + 1),
            Some("for") if matches!(word(j + 1), Some("each" | "every")) => Some(j + 2),
            _ => None,
        };
        let Some(mut k) = start else {
            j += 1;
            continue;
        };
        let mut found = false;
        while k < atoms.len() {
            match &atoms[k].kind {
                AtomKind::Var(_) => {
                    out.push(k);
                    found = true;
                }
                AtomKind::Punct(',') => {}
                AtomKind::Word(w) if matches!(w.as_str(), "and" | "→" | "->") => {}
                _ => break,
            }
            k += 1;
        }
        j = if found { k } else { j + 1 };
    }
    out
}

/// The variables a run of step atoms declares with a type: "Let
/// <var>x</var> be a new <a>Foo</a>" (or without the article; one variable):
/// each variable's atom's index, and its type's reference's (the one right
/// after "new"), whose text and symbol are the variable's type, as a
/// parameter's are its signature's (see `AlgorithmVars::types`).
fn typed_declarations(atoms: &[Atom]) -> Vec<(usize, usize)> {
    let word = |j: usize| match atoms.get(j).map(|a| &a.kind) {
        Some(AtomKind::Word(w)) => Some(w.as_str()),
        _ => None,
    };
    let mut out = vec![];
    for j in 0..atoms.len() {
        if word(j) != Some("let")
            || !matches!(atoms.get(j + 1).map(|a| &a.kind), Some(AtomKind::Var(_)))
            || word(j + 2) != Some("be")
        {
            continue;
        }
        let mut k = j + 3;
        if matches!(word(k), Some("a" | "an")) {
            k += 1;
        }
        if word(k) == Some("new")
            && matches!(atoms.get(k + 1).map(|a| &a.kind), Some(AtomKind::Link(_)))
        {
            out.push((j + 1, k + 1));
        }
    }
    out
}

/// A variable's occurrence, as a definition or a use of its symbol.
#[derive(Clone, Debug, PartialEq)]
pub struct VarRecord {
    pub range: Range<usize>,
    pub def: bool,
    pub sym: String,
    pub name: String,
    /// Its algorithm (by its index in the algorithms given).
    pub algorithm: usize,
    /// Its parameter, if it's one of its algorithm's (by its index in the
    /// algorithm's signature).
    pub param: Option<usize>,
    /// Whether its algorithm declares it (or it's declared where it's first
    /// used).
    pub declared: bool,
}

/// An algorithm's variables and parameters (see `algorithm_vars`).
#[derive(Debug, Default)]
pub struct AlgorithmVars {
    pub records: Vec<VarRecord>,
    /// The algorithms' signatures, by their indexes, for those with
    /// parameters.
    pub signatures: HashMap<usize, Signature>,
    /// The variables which their algorithms don't declare.
    pub undeclared: usize,
    /// The references in algorithms' steps which may be calls with
    /// arguments (see `RawCall`).
    pub calls: Vec<RawCall>,
    /// The types of the variables (by their symbols) which their algorithms'
    /// steps declare with one (see `typed_declarations`), but parameters:
    /// their texts (ex: "list") and their references' symbols.
    pub types: HashMap<String, (String, Option<String>)>,
}

/// A piece of a call's text after its callee (see `match_call`).
#[derive(Clone, Debug, PartialEq)]
pub enum CallAtomKind {
    Var(String),
    /// A reference, by its symbol and the text it shows.
    Link(String, String),
    Word(String),
    Punct(char),
}

/// A reference in an algorithm's steps (by its symbol) which may be a call of
/// another algorithm, with what's after it in its sentence (up to its end, or
/// `MAX_CALL_ATOMS`), which `match_call` matches to the callee's parameters,
/// if it has a signature, once every spec's are known.  (Those followed,
/// within a few atoms, by a variable, "given", or "with".)
#[derive(Clone, Debug)]
pub struct RawCall {
    pub callee: String,
    /// Its algorithm (by its index in the algorithms given), and where it
    /// is.
    pub algorithm: usize,
    pub range: Range<usize>,
    pub atoms: Vec<(CallAtomKind, Range<usize>)>,
}

/// How many atoms after a call's callee its arguments can be in.
const MAX_CALL_ATOMS: usize = 60;

/// The references in an algorithm's atoms which may be calls (see
/// `RawCall`).
fn raw_calls(
    src: &str,
    all: &[Atom],
    algorithm: usize,
    refs: &[(Range<usize>, &str)],
) -> Vec<RawCall> {
    let call_atom = |atom: &Atom| -> CallAtomKind {
        match &atom.kind {
            AtomKind::Var(name) => CallAtomKind::Var(name.clone()),
            AtomKind::Link(r) => {
                CallAtomKind::Link(refs[*r].1.to_string(), link_text(&src[atom.range.clone()]))
            }
            AtomKind::Word(w) => CallAtomKind::Word(w.clone()),
            AtomKind::Punct(c) => CallAtomKind::Punct(*c),
        }
    };
    let mut calls = vec![];
    for (j, atom) in all.iter().enumerate() {
        let AtomKind::Link(r) = atom.kind else {
            continue;
        };
        let likely = all[j + 1..].iter().take(3).any(|a| match &a.kind {
            AtomKind::Var(_) => true,
            AtomKind::Word(w) => matches!(w.as_str(), "given" | "with"),
            _ => false,
        });
        if !likely {
            continue;
        }
        let end = all[j + 1..]
            .iter()
            .take(MAX_CALL_ATOMS)
            .position(|a| matches!(a.kind, AtomKind::Punct('.' | ';' | ':')))
            .map_or((j + 1 + MAX_CALL_ATOMS).min(all.len()), |e| j + 1 + e);
        calls.push(RawCall {
            callee: refs[r].1.to_string(),
            algorithm,
            range: atom.range.clone(),
            atoms: all[j + 1..end]
                .iter()
                .map(|a| (call_atom(a), a.range.clone()))
                .collect(),
        });
    }
    calls
}

/// A call's site (see `RawCall`), placed in its spec's files, for matching
/// once every spec's signatures are known (see `call_records`).
#[derive(Clone, Debug)]
pub struct CallSite {
    /// Its file, by its index in its spec's analysis's files.
    pub file: usize,
    pub callee: String,
    /// The context of its records (its algorithm's, and step).
    pub context: InContext,
    /// What's after the callee, and where each is.
    pub atoms: Vec<CallAtomKind>,
    pub locs: Vec<crate::file_format::analysis::Location>,
}

/// An algorithm's signature, for other specs' calls (see `call_records`): its
/// symbol, pretty name (ex: "dom insert"), and parameters.
#[derive(Clone, Debug)]
pub struct ExportedSignature {
    pub sym: String,
    pub pretty: String,
    pub params: Vec<Param>,
}

/// The `algorithms`' signatures, for other specs' calls.
pub fn exported_signatures(
    vars: &AlgorithmVars,
    algorithms: &[(Range<usize>, InContext)],
    shortname: &str,
) -> Vec<ExportedSignature> {
    let mut out: Vec<ExportedSignature> = vars
        .signatures
        .iter()
        .map(|(&index, signature)| ExportedSignature {
            sym: algorithms[index].1.sym.clone(),
            pretty: format!("{} {}", shortname, algorithms[index].1.name),
            params: signature.params.clone(),
        })
        .collect();
    out.sort_by(|a, b| a.sym.cmp(&b.sym));
    out.dedup_by(|a, b| a.sym == b.sym);
    out
}

/// A call's records, if its callee has a signature (in `signatures`, by its
/// symbol): its arguments which are variables or literals (see
/// `match_call`) are uses of the parameters' symbols (as "argument"s), so
/// that a parameter's uses are what its callers give it, too.
pub fn call_records(
    signatures: &HashMap<String, &ExportedSignature>,
    call: &CallSite,
) -> Vec<crate::semantic_analyzer::Record> {
    let mut records = vec![];
    let Some(signature) = signatures.get(&call.callee) else {
        return records;
    };
    for (param, atom) in match_call(&signature.params, &call.atoms) {
        let param = &signature.params[param];
        let mut pretty = format!("{}/{}", signature.pretty, param.name);
        if !param.type_pretty.is_empty() {
            pretty.push_str(&format!(" ({})", param.type_pretty));
        }
        super::spec_records(
            &mut records,
            call.locs[atom],
            false,
            "argument",
            &pretty,
            &param.sym,
            &call.context,
        );
    }
    records
}

/// Words which end a call's arguments (ex: "If [=x=] given |y| returns true,
/// then ...").
const CALL_END_WORDS: &[&str] = &[
    "returns",
    "return",
    "is",
    "are",
    "then",
    "if",
    "otherwise",
    "was",
    "were",
    "has",
    "have",
];

/// Whether a word is a literal argument (ex: "null", "true", "0").
fn is_literal(word: &str) -> bool {
    matches!(word, "null" | "true" | "false" | "undefined" | "failure")
        || word.parse::<f64>().is_ok()
        || (word.len() >= 2 && word.starts_with('"') && word.ends_with('"'))
}

/// A call's arguments which are variables or literals (by their atoms'
/// indexes), matched to the callee's `params`: an argument right after the
/// callee is its first parameter's (if its connector is empty, ex: "[=insert=]
/// |node| into |parent| before null"), one after a connector its parameter's
/// (ex: "into"), and after "given" (or "with", "using"), they're the next
/// parameters', in order, separated by commas and "and"s (ex: "[=parse a
/// URL=] given |input| and |base|"); and "[=x=] with [=x/p=] set to |y|" (or
/// "p set to") is the parameter named p's.  An argument which is more than a
/// variable or literal (ex: "|node|'s [=node document=]", "the empty string")
/// is its parameter's too, but isn't returned.
pub fn match_call(params: &[Param], atoms: &[CallAtomKind]) -> Vec<(usize, usize)> {
    let mut out = vec![];
    if params.is_empty() {
        return out;
    }
    let word = |j: usize| match atoms.get(j) {
        Some(CallAtomKind::Word(w)) => Some(w.as_str()),
        _ => None,
    };
    let param_named = |name: &str| {
        params
            .iter()
            .position(|p| p.name.eq_ignore_ascii_case(name))
    };
    // (A parameter's connector's last word, ex: "into".)
    let connector_of = |i: usize| params[i].connector.split_whitespace().last();
    let is_separator = |atom: &CallAtomKind| match atom {
        CallAtomKind::Punct(_) => true,
        CallAtomKind::Word(w) => {
            matches!(w.as_str(), "and" | "given" | "with" | "using")
                || CALL_END_WORDS.contains(&w.as_str())
                || (0..params.len()).any(|i| connector_of(i) == Some(w.as_str()))
        }
        _ => false,
    };
    // (The end of an argument which is more than a variable or literal, ex:
    // "|node|'s [=node document=]": up to the next separator.)
    let skip_argument = |mut j: usize| -> usize {
        while j + 1 < atoms.len() && !is_separator(&atoms[j + 1]) {
            j += 1;
        }
        j
    };
    let mut assigned = vec![false; params.len()];
    // The next parameter for a positional argument: right after the callee,
    // the first.
    let mut next = Some(0);
    let mut j = 0;
    while j < atoms.len() {
        // (A named argument: "[=x/p=] set to V", or "p set to V".)
        if word(j + 1) == Some("set") && word(j + 2) == Some("to") {
            let name = match &atoms[j] {
                CallAtomKind::Link(_, text) => Some(text.as_str()),
                CallAtomKind::Word(w) => Some(w.as_str()),
                _ => None,
            };
            if let Some(index) = name.and_then(param_named)
                && j + 3 < atoms.len()
            {
                let simple = match &atoms[j + 3] {
                    CallAtomKind::Var(_) => !matches!(word(j + 4), Some(w) if w.starts_with('\'')),
                    CallAtomKind::Word(w) => is_literal(w),
                    _ => false,
                };
                if simple {
                    out.push((index, j + 3));
                }
                assigned[index] = true;
                j = skip_argument(j + 3) + 1;
            } else {
                j += 3;
            }
            continue;
        }
        match &atoms[j] {
            CallAtomKind::Punct(',') | CallAtomKind::Punct('(') | CallAtomKind::Punct(')') => {}
            CallAtomKind::Punct(_) => break,
            CallAtomKind::Word(w) if CALL_END_WORDS.contains(&w.as_str()) => break,
            CallAtomKind::Word(w) if w == "and" => {}
            CallAtomKind::Word(w) if matches!(w.as_str(), "given" | "with" | "using") => {
                // (The next parameter not yet given, from the first whose
                // connector this is, or else the first not yet given.)
                next = (0..params.len())
                    .find(|&i| !assigned[i] && connector_of(i) == Some(w.as_str()))
                    .or_else(|| (0..params.len()).find(|&i| !assigned[i]));
            }
            CallAtomKind::Word(w)
                if (0..params.len())
                    .any(|i| !assigned[i] && connector_of(i) == Some(w.as_str())) =>
            {
                // (A connector, ex: "into": its parameter's argument next.)
                next = (0..params.len())
                    .find(|&i| !assigned[i] && connector_of(i) == Some(w.as_str()));
            }
            atom => {
                let Some(i) = next else {
                    j += 1;
                    continue;
                };
                // (A variable or literal by itself, but not "|node|'s ...".)
                let possessive = matches!(word(j + 1), Some(w) if w.starts_with('\''));
                let simple = match atom {
                    CallAtomKind::Var(_) => !possessive,
                    CallAtomKind::Word(w) => is_literal(w),
                    _ => false,
                };
                if simple {
                    out.push((i, j));
                } else {
                    j = skip_argument(j);
                }
                assigned[i] = true;
                next = (i + 1 < params.len() && !assigned[i + 1]).then_some(i + 1);
            }
        }
        j += 1;
    }
    out
}

/// A variable's occurrence, and whether it declares it.
type Occurrence = (Range<usize>, bool);

/// A variable's symbol: its algorithm's, with its name.
pub fn var_symbol(algorithm_sym: &str, name: &str) -> String {
    let rest = algorithm_sym.strip_prefix("SPEC_").unwrap_or(algorithm_sym);
    let mut out = format!("SPECVAR_{}@@", rest);
    for &b in name.as_bytes() {
        if b.is_ascii_alphanumeric() || b == b'_' {
            out.push(b as char);
        } else {
            out.push_str(&format!("@{:02X}", b));
        }
    }
    out
}

/// The variables of the `algorithms` (by their ranges and contexts; those
/// without symbols have none) of `src` (Bikeshed's, with `bikeshed`, whose
/// `|x|`s are variables too), with the references in it (`refs`, by their
/// ranges and symbols), and the algorithms' signatures.
pub fn algorithm_vars(
    src: &str,
    bikeshed: bool,
    algorithms: &[(Range<usize>, InContext)],
    refs: &[(Range<usize>, &str)],
) -> AlgorithmVars {
    let mut refs: Vec<(Range<usize>, &str)> = refs.to_vec();
    refs.sort_by_key(|(range, _)| (range.start, range.end));
    let ref_ranges: Vec<Range<usize>> = refs.iter().map(|(range, _)| range.clone()).collect();

    let mut out = AlgorithmVars::default();
    // Each algorithm's variables' occurrences (by where they start), the
    // names it declares (and where), and its parameters.
    let mut occurrences: BTreeMap<usize, (Range<usize>, String)> = BTreeMap::new();
    let mut declared: Vec<HashMap<String, HashSet<usize>>> = vec![HashMap::new(); algorithms.len()];
    let mut params: Vec<HashMap<String, usize>> = vec![HashMap::new(); algorithms.len()];
    // (And the types its steps declare its variables with.)
    let mut typed: Vec<HashMap<String, (String, Option<String>)>> =
        vec![HashMap::new(); algorithms.len()];
    for (index, (range, context)) in algorithms.iter().enumerate() {
        if context.sym.is_empty() {
            continue;
        }
        let all = atoms(src, range.clone(), bikeshed, &ref_ranges);
        for atom in &all {
            if let AtomKind::Var(name) = &atom.kind {
                occurrences.insert(atom.range.start, (atom.range.clone(), name.clone()));
            }
        }
        out.calls.extend(raw_calls(src, &all, index, &refs));
        // (Its signature: after its definition, in its intro.)
        let intro = algorithm_intro(src, range).filter(|intro| intro.start >= range.start);
        let dfn_end = intro.as_ref().and_then(|intro| {
            src[intro.clone()]
                .find("</dfn>")
                .map(|e| intro.start + e + "</dfn>".len())
        });
        let mut signature = Signature::default();
        if let (Some(intro), Some(dfn_end)) = (&intro, dfn_end) {
            let intro_atoms = atoms(src, dfn_end..intro.end, bikeshed, &ref_ranges);
            signature.params = parse_signature(src, &intro_atoms, &refs);
        }
        // (An IDL member's steps, ex: "The <dfn method>insertBefore(node,
        // child)</dfn> method steps are ...": its arguments, without types,
        // which are the IDL's, declared where they're first used.)
        let member = signature.params.is_empty();
        if member && let Some(args) = member_args(&context.name) {
            signature.params = args
                .into_iter()
                .map(|name| Param {
                    name,
                    ..Param::default()
                })
                .collect();
        }
        for (p, param) in signature.params.iter_mut().enumerate() {
            param.sym = var_symbol(&context.sym, &param.name);
            params[index].entry(param.name.clone()).or_insert(p);
            let starts = declared[index].entry(param.name.clone()).or_default();
            if !member {
                starts.insert(param.range.start);
            }
        }
        // (Its steps' declarations.)
        let steps_from = intro.as_ref().map_or(0, |intro| {
            all.partition_point(|atom| atom.range.start < intro.end)
        });
        for k in declarations(&all[steps_from..]) {
            let atom = &all[steps_from + k];
            if let AtomKind::Var(name) = &atom.kind {
                declared[index]
                    .entry(name.clone())
                    .or_default()
                    .insert(atom.range.start);
            }
        }
        for (v, t) in typed_declarations(&all[steps_from..]) {
            let (var, link) = (&all[steps_from + v], &all[steps_from + t]);
            if let (AtomKind::Var(name), AtomKind::Link(r)) = (&var.kind, &link.kind) {
                typed[index].entry(name.clone()).or_insert((
                    link_text(&src[link.range.clone()]),
                    Some(refs[*r].1.to_string()),
                ));
            }
        }
        if !signature.params.is_empty() {
            out.signatures.insert(index, signature);
        }
    }

    // Each occurrence's algorithm: the innermost which declares it, or else
    // the innermost.
    let mut by_size: Vec<usize> = (0..algorithms.len())
        .filter(|&i| !algorithms[i].1.sym.is_empty())
        .collect();
    by_size.sort_by_key(|&i| algorithms[i].0.len());
    // (Each variable's occurrences, and whether each declares it.)
    let mut groups: BTreeMap<(usize, String), Vec<Occurrence>> = BTreeMap::new();
    for (start, (range, name)) in &occurrences {
        let mut enclosing = by_size
            .iter()
            .copied()
            .filter(|&i| algorithms[i].0.contains(start));
        let Some(innermost) = enclosing.clone().next() else {
            continue;
        };
        let algorithm = enclosing
            .find(|&i| declared[i].contains_key(name))
            .unwrap_or(innermost);
        let is_decl = declared[algorithm]
            .get(name)
            .is_some_and(|starts| starts.contains(start));
        groups
            .entry((algorithm, name.clone()))
            .or_default()
            .push((range.clone(), is_decl));
    }
    for ((algorithm, name), mut uses) in groups {
        let is_declared = declared[algorithm].contains_key(&name);
        if !is_declared {
            out.undeclared += 1;
        }
        // (Declared where it's first used, if not where it's declared, ex: an
        // IDL member's argument.)
        if !uses.iter().any(|(_, def)| *def)
            && let Some(first) = uses.first_mut()
        {
            first.1 = true;
        }
        let sym = var_symbol(&algorithms[algorithm].1.sym, &name);
        let param = params[algorithm].get(&name).copied();
        if param.is_none()
            && let Some(typed) = typed[algorithm].get(&name)
        {
            out.types.insert(sym.clone(), typed.clone());
        }
        for (range, def) in uses {
            out.records.push(VarRecord {
                range,
                def,
                sym: sym.clone(),
                name: name.clone(),
                algorithm,
                param,
                declared: is_declared,
            });
        }
    }
    out.records.sort_by_key(|r| r.range.start);
    // (A call in nested algorithms once.)
    out.calls.sort_by_key(|call| call.range.start);
    out.calls.dedup_by_key(|call| call.range.start);
    out
}

/// The signatures of a source's algorithms (Bikeshed's, with `bikeshed`, or
/// else HTML's), without its references (so without their types' symbols),
/// by their algorithms' names, in the source's order (ex: for comparing a
/// source's revisions).
pub fn source_signatures(src: &str, bikeshed: bool) -> Vec<(String, Vec<Param>)> {
    use crate::tree_sitter_support::spec_tokenizer::{bikeshed_contexts, html_contexts, lex};
    let contexts = match bikeshed {
        true => bikeshed_contexts(src).1,
        false => html_contexts(src, &lex(src, false)),
    };
    let algorithms: Vec<(Range<usize>, InContext)> = contexts
        .iter()
        .filter_map(|c| {
            let end = c.end?;
            Some((
                c.start..end,
                InContext {
                    name: c.name.clone(),
                    sym: format!("SPEC_x_{}", c.name),
                },
            ))
        })
        .collect();
    let vars = algorithm_vars(src, bikeshed, &algorithms, &[]);
    let mut signatures: Vec<(usize, Signature)> = vars.signatures.into_iter().collect();
    signatures.sort_by_key(|(index, _)| *index);
    signatures
        .into_iter()
        .map(|(index, signature)| (algorithms[index].1.name.clone(), signature.params))
        .collect()
}

/// A variable's record to write: a definition or use of its symbol, with
/// what it is ("parameter" or "variable"), its pretty name (its algorithm's
/// and its name, and for a parameter with a type, the type, ex: "dom
/// insert/child (null or a node)"), and for its first definition, its
/// structured record's fields (see `structured_fields`).
pub struct VarPending {
    pub range: Range<usize>,
    pub def: bool,
    pub sym: String,
    pub what: &'static str,
    pub pretty: String,
    pub structured: Option<serde_json::Map<String, serde_json::Value>>,
}

/// The records of the `algorithms`' variables (see `algorithm_vars`) of the
/// spec with `shortname`.
pub fn var_pendings(
    vars: &AlgorithmVars,
    algorithms: &[(Range<usize>, InContext)],
    shortname: &str,
) -> Vec<VarPending> {
    let mut structured_done: HashSet<&str> = HashSet::new();
    vars.records
        .iter()
        .map(|record| {
            let algorithm = &algorithms[record.algorithm].1;
            let param = record
                .param
                .and_then(|p| vars.signatures.get(&record.algorithm)?.params.get(p));
            let mut pretty = format!("{} {}/{}", shortname, algorithm.name, record.name);
            // (A variable's type is its parameter's, or else its declaration's.)
            let var_type = match param {
                Some(_) => None,
                None => vars.types.get(&record.sym),
            };
            if let Some(param) = param.filter(|p| !p.type_pretty.is_empty()) {
                pretty.push_str(&format!(" ({})", param.type_pretty));
            } else if let Some((type_pretty, _)) = var_type {
                pretty.push_str(&format!(" ({})", type_pretty));
            }
            let structured = (record.def && structured_done.insert(record.sym.as_str()))
                .then(|| structured_fields(record, param, var_type, &algorithm.sym));
            VarPending {
                range: record.range.clone(),
                def: record.def,
                sym: record.sym.clone(),
                what: if param.is_some() {
                    "parameter"
                } else {
                    "variable"
                },
                pretty,
                structured,
            }
        })
        .collect()
}

/// A variable's structured record's fields, but for those every spec
/// definition has (see `spec_structured`): its kind (`specParameter` or
/// `specVariable`), its algorithm (`parentsym`), and for a parameter, its type
/// (`type`, `typesym`), `default`, and whether it's `optional`; for a
/// variable its steps declare with a type (`var_type`; see
/// `typed_declarations`), that type; and for one its algorithm doesn't
/// declare, `undeclared`.
fn structured_fields(
    record: &VarRecord,
    param: Option<&Param>,
    var_type: Option<&(String, Option<String>)>,
    algorithm_sym: &str,
) -> serde_json::Map<String, serde_json::Value> {
    let mut fields = serde_json::Map::new();
    let kind = if param.is_some() {
        "specParameter"
    } else {
        "specVariable"
    };
    fields.insert("kind".into(), kind.into());
    fields.insert("parentsym".into(), algorithm_sym.into());
    if let Some(param) = param {
        if !param.type_pretty.is_empty() {
            fields.insert("type".into(), param.type_pretty.clone().into());
        }
        if let Some(type_sym) = &param.type_sym {
            fields.insert("typesym".into(), type_sym.clone().into());
        }
        if let Some(default) = &param.default {
            fields.insert("default".into(), default.clone().into());
        }
        if param.optional {
            fields.insert("optional".into(), true.into());
        }
    }
    if let Some((type_pretty, type_sym)) = var_type {
        fields.insert("type".into(), type_pretty.clone().into());
        if let Some(type_sym) = type_sym {
            fields.insert("typesym".into(), type_sym.clone().into());
        }
    }
    if !record.declared {
        fields.insert("undeclared".into(), true.into());
    }
    fields
}

/// A variable's structured record (see `VarPending::structured`).
pub fn var_structured_record(
    loc: crate::file_format::analysis::Location,
    pretty: &str,
    sym: &str,
    fields: serde_json::Map<String, serde_json::Value>,
) -> crate::semantic_analyzer::Record {
    let mut value = serde_json::json!({
        "loc": loc,
        "structured": 1,
        "pretty": pretty,
        "sym": sym,
        "implKind": "spec",
    });
    if let Some(object) = value.as_object_mut() {
        object.extend(fields);
    }
    crate::semantic_analyzer::Record::Structured(loc, value)
}

/// The `algorithms`' parameters (see `algorithm_vars`), by their algorithms'
/// symbols, for their structured records' `params`.
pub fn signature_params(
    vars: &AlgorithmVars,
    algorithms: &[(Range<usize>, InContext)],
) -> HashMap<String, serde_json::Value> {
    vars.signatures
        .iter()
        .map(|(&index, signature)| {
            (
                algorithms[index].1.sym.clone(),
                serde_json::to_value(&signature.params).unwrap_or_default(),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(sym: &str, name: &str) -> InContext {
        InContext {
            name: name.to_string(),
            sym: sym.to_string(),
        }
    }

    /// The references in `src`: its autolinks and `<a>`s, with made-up
    /// symbols of their texts.
    fn refs(src: &str) -> Vec<(Range<usize>, String)> {
        let re = regex::Regex::new(r"\[=[^=]*=\]|\{\{[^}]*\}\}|<a[^>]*>[^<]*</a>").unwrap();
        re.find_iter(src)
            .map(|m| (m.range(), format!("SPEC_x_{}", link_text(m.as_str()))))
            .collect()
    }

    fn signature(src: &str, bikeshed: bool) -> Vec<Param> {
        let refs = refs(src);
        let refs: Vec<(Range<usize>, &str)> =
            refs.iter().map(|(r, s)| (r.clone(), s.as_str())).collect();
        let vars = algorithm_vars(
            src,
            bikeshed,
            &[(0..src.len(), context("SPEC_x_insert", "insert"))],
            &refs,
        );
        vars.signatures.get(&0).cloned().unwrap_or_default().params
    }

    #[test]
    fn test_signature_forms() {
        // (The DOM Standard's insert, before and after whatwg/dom's
        // conversion to Infra's form.)
        let old = "<div algorithm=insert>\n<p>To <dfn export id=concept-node-insert>insert</dfn> a <a for=/>node</a> <var>node</var> into a\n<a for=/>node</a> <var>parent</var> before null or a <a for=/>node</a> <var>child</var>, with an\noptional boolean <dfn for=\"insert\"><var>suppressObservers</var></dfn> (default false):\n\n<ol>\n <li><p>Let <var>nodes</var> be <var>node</var>'s children.\n</ol>\n</div>\n";
        let new = "<div algorithm=insert>\n<p>To <dfn export id=concept-node-insert>insert</dfn> <var>node</var> (a <a for=/>node</a>) into\n<var>parent</var> (a <a for=/>node</a>) before <var>child</var> (null or a <a for=/>node</a>), given\n<dfn for=\"insert\"><var>suppressObservers</var></dfn> (a boolean) with default false:\n\n<ol>\n <li><p>Let <var>nodes</var> be <var>node</var>'s children.\n</ol>\n</div>\n";
        let (old, new) = (signature(old, false), signature(new, false));
        let summary = |params: &[Param]| -> Vec<(String, String, String, Option<String>)> {
            params
                .iter()
                .map(|p| {
                    (
                        p.name.clone(),
                        p.connector.clone(),
                        p.type_pretty.clone(),
                        p.default.clone(),
                    )
                })
                .collect()
        };
        assert_eq!(
            summary(&new),
            vec![
                ("node".into(), "".into(), "node".into(), None),
                ("parent".into(), "into".into(), "node".into(), None),
                (
                    "child".into(),
                    "before".into(),
                    "null or a node".into(),
                    None
                ),
                (
                    "suppressObservers".into(),
                    "given".into(),
                    "boolean".into(),
                    Some("false".into())
                ),
            ]
        );
        assert_eq!(old.len(), new.len());
        for (o, n) in old.iter().zip(&new) {
            assert!(o.same_as(n), "{:?} vs {:?}", o, n);
        }
        assert!(old[3].optional);
        assert_eq!(old[3].connector, "with");
        assert_eq!(new[0].type_sym.as_deref(), Some("SPEC_x_node"));
    }

    #[test]
    fn test_older_form_types() {
        // (The DOM Standard's create an element, before and after its
        // conversion: the older form's types have commas, "or"s, and
        // "-or-null"s, and "optionally" before them.)
        let old = "<div algorithm>\n<p>To <dfn export id=concept-create-element>create an element</dfn>, given a <a for=/>document</a>\n<var>document</var>, string <var>localName</var>, string-or-null <var>namespace</var>, and\noptionally a string-or-null <var>prefix</var> (default null), string-or-null <var>is</var> (default\nnull), boolean <var>synchronousCustomElements</var> (default false), and \"<code>default</code>\",\nnull, or a {{CustomElementRegistry}} object <var>registry</var> (default \"<code>default</code>\"):\n\n<ol>\n <li><p>Let <var>result</var> be null.\n</ol>\n</div>\n";
        let new = "<div algorithm>\n<p>To <dfn export id=concept-create-element>create an element</dfn>, given <var>document</var> (a\n<a for=/>document</a>), <var>localName</var> (a string), <var>namespace</var> (a string or null),\n<var>prefix</var> (a string or null) with default null, <var>is</var> (a string or null) with\ndefault null, <var>synchronousCustomElements</var> (a boolean) with default false, and\n<var>registry</var> (\"<code>default</code>\", null, or a {{CustomElementRegistry}} object) with\ndefault \"<code>default</code>\":\n\n<ol>\n <li><p>Let <var>result</var> be null.\n</ol>\n</div>\n";
        let (old, new) = (signature(old, false), signature(new, false));
        assert_eq!(new.len(), 7, "{:?}", new);
        assert_eq!(old.len(), new.len(), "{:?}", old);
        for (o, n) in old.iter().zip(&new) {
            assert!(o.same_as(n), "{:?} vs {:?}", o, n);
        }
        assert!(old[3].optional);
        assert_eq!(
            new[6].type_pretty,
            "\"default\", null, or a CustomElementRegistry object"
        );
        assert_eq!(new[6].default.as_deref(), Some("\"default\""));
        // (The older form's type after it.)
        let which = "<p>To <dfn>create an event</dfn> using <var>eventInterface</var>, which must be either {{Event}} or an interface that inherits from it, and optionally given a <a>realm</a> <var>realm</var>, run these steps:\n<ol><li>Let x be 1.</ol>\n";
        let params = signature(which, false);
        assert_eq!(
            params[0].type_pretty,
            "Event or an interface that inherits from it"
        );
        assert_eq!(
            (
                params[1].name.as_str(),
                params[1].type_pretty.as_str(),
                params[1].optional
            ),
            ("realm", "realm", true)
        );
    }

    #[test]
    fn test_bikeshed_signature_and_vars() {
        let src = "To <dfn>convert a modifier to a string</dfn> given |modifier| (a [=part/modifier=]) and |options| (an [=options=]) with default an empty [=map=]:\n\n1. Let |result| be the empty string.\n1. For each |key| → |value| of |options|:\n    1. Append |key| to |result|.\n1. If |modifier| is |other|, then return |result|.\n";
        let refs = refs(src);
        let refs: Vec<(Range<usize>, &str)> =
            refs.iter().map(|(r, s)| (r.clone(), s.as_str())).collect();
        let vars = algorithm_vars(
            src,
            true,
            &[(0..src.len(), context("SPEC_x_conv", "conv"))],
            &refs,
        );
        let params = &vars.signatures[&0].params;
        assert_eq!(params.len(), 2);
        assert_eq!(params[0].type_pretty, "modifier");
        assert_eq!(params[0].type_sym.as_deref(), Some("SPEC_x_modifier"));
        assert_eq!(params[1].connector, "and");
        assert_eq!(params[1].default.as_deref(), Some("an empty map"));
        // (Each variable's occurrences: declared ones' declarations are
        // definitions; "other", which nothing declares, is declared where it's
        // first used.)
        let defs: Vec<(&str, bool)> = vars
            .records
            .iter()
            .map(|r| (r.name.as_str(), r.def))
            .collect();
        assert_eq!(
            defs,
            vec![
                ("modifier", true),
                ("options", true),
                ("result", true),
                ("key", true),
                ("value", true),
                ("options", false),
                ("key", false),
                ("result", false),
                ("modifier", false),
                ("other", true),
                ("result", false),
            ]
        );
        assert_eq!(vars.undeclared, 1);
        assert_eq!(vars.records[0].sym, "SPECVAR_x_conv@@modifier");
        assert_eq!(vars.records[0].param, Some(0));
    }

    /// A variable declared as "a new" something (a reference) has that
    /// type, in its structured record and its pretty name, as a parameter
    /// has its signature's; but not one declared otherwise, nor a parameter.
    #[test]
    fn test_typed_declarations() {
        let src = "To <dfn>gather</dfn> given |input| (a [=string=]):\n1. Let |items| be a new [=list=].\n1. Let |seen| be new [=ordered set=] whose items are strings.\n1. Let |result| be the empty string.\n1. Let |copy| be a new copy of |items|.\n1. Append |input| to |items|.\n";
        let refs = refs(src);
        let refs: Vec<(Range<usize>, &str)> =
            refs.iter().map(|(r, s)| (r.clone(), s.as_str())).collect();
        let algorithms = [(0..src.len(), context("SPEC_x_gather", "gather"))];
        let vars = algorithm_vars(src, true, &algorithms, &refs);
        let mut types: Vec<(&str, &str, Option<&str>)> = vars
            .types
            .iter()
            .map(|(sym, (text, type_sym))| (sym.as_str(), text.as_str(), type_sym.as_deref()))
            .collect();
        types.sort();
        assert_eq!(
            types,
            vec![
                ("SPECVAR_x_gather@@items", "list", Some("SPEC_x_list")),
                (
                    "SPECVAR_x_gather@@seen",
                    "ordered set",
                    Some("SPEC_x_ordered set")
                ),
            ]
        );
        let pendings = var_pendings(&vars, &algorithms, "x");
        let items = pendings
            .iter()
            .find(|p| p.sym == "SPECVAR_x_gather@@items" && p.def)
            .unwrap();
        assert_eq!(items.pretty, "x gather/items (list)");
        let fields = items.structured.as_ref().unwrap();
        assert_eq!(fields["kind"], "specVariable");
        assert_eq!(fields["type"], "list");
        assert_eq!(fields["typesym"], "SPEC_x_list");
        let copy = pendings
            .iter()
            .find(|p| p.sym == "SPECVAR_x_gather@@copy" && p.def)
            .unwrap();
        assert_eq!(copy.pretty, "x gather/copy");
        assert!(!copy.structured.as_ref().unwrap().contains_key("type"));
    }

    #[test]
    fn test_nested_algorithms() {
        // (A variable of the outer algorithm, used in the inner one, is the
        // outer one's.)
        let src = "To <dfn>outer</dfn> given |x| (a string):\n1. Let |y| be 1.\n1. Run these steps <dfn>in parallel</dfn>:\n    1. Let |z| be |x| and |y|.\n";
        let inner_start = src.find("Run these").unwrap();
        let vars = algorithm_vars(
            src,
            true,
            &[
                (0..src.len(), context("SPEC_x_outer", "outer")),
                (
                    inner_start..src.len(),
                    context("SPEC_x_parallel", "in parallel"),
                ),
            ],
            &[],
        );
        let syms: Vec<(&str, &str)> = vars
            .records
            .iter()
            .map(|r| (r.name.as_str(), r.sym.as_str()))
            .collect();
        assert_eq!(
            syms,
            vec![
                ("x", "SPECVAR_x_outer@@x"),
                ("y", "SPECVAR_x_outer@@y"),
                ("z", "SPECVAR_x_parallel@@z"),
                ("x", "SPECVAR_x_outer@@x"),
                ("y", "SPECVAR_x_outer@@y"),
            ]
        );
    }

    #[test]
    fn test_match_call() {
        // (Calls as specs write them: positionally after the callee and
        // connectors, after "given", and named: "with [=x/p=] set to".)
        let src = "To <dfn>insert</dfn> |node| (a node) into |parent| (a node) before |child| (null or a node), given |suppressObservers| (a boolean) with default false:\n\n1. Do it.\n\nTo <dfn>fetch</dfn> given |request| (a request) and |processResponse| (an algorithm):\n\n1. Do it.\n\nTo <dfn>append</dfn> |node| (a node) to |parent| (a node):\n\n1. [=insert=] |node| into |parent| before null.\n1. [=insert=] |node| into |parent|'s [=parent=] before null given true.\n1. [=fetch=] |request| with [=fetch/processResponse=] set to |algorithm|.\n1. [=fetch=] given |request| and |algorithm|.\n";
        let (fetch_at, append_at) = (
            src.find("To <dfn>fetch").unwrap(),
            src.find("To <dfn>append").unwrap(),
        );
        let refs: Vec<(Range<usize>, String)> = regex::Regex::new(r"\[=[^=]*=\]")
            .unwrap()
            .find_iter(src)
            .map(|m| {
                let target = m.as_str().trim_start_matches("[=").trim_end_matches("=]");
                let sym = match target {
                    "insert" => "SPEC_x_insert",
                    "fetch" => "SPEC_x_fetch",
                    _ => "SPEC_x_other",
                };
                (m.range(), sym.to_string())
            })
            .collect();
        let refs: Vec<(Range<usize>, &str)> =
            refs.iter().map(|(r, s)| (r.clone(), s.as_str())).collect();
        let algorithms = vec![
            (0..fetch_at, context("SPEC_x_insert", "insert")),
            (fetch_at..append_at, context("SPEC_x_fetch", "fetch")),
            (append_at..src.len(), context("SPEC_x_append", "append")),
        ];
        let vars = algorithm_vars(src, true, &algorithms, &refs);
        let atoms_of = |call: &RawCall| -> Vec<CallAtomKind> {
            call.atoms.iter().map(|(a, _)| a.clone()).collect()
        };
        let matched: Vec<Vec<(String, String)>> = vars
            .calls
            .iter()
            .filter(|call| call.callee != "SPEC_x_other")
            .map(|call| {
                let callee = if call.callee == "SPEC_x_insert" { 0 } else { 1 };
                let params = &vars.signatures[&callee].params;
                let atoms = atoms_of(call);
                match_call(params, &atoms)
                    .into_iter()
                    .map(|(p, a)| {
                        let arg = match &atoms[a] {
                            CallAtomKind::Var(name) => name.clone(),
                            CallAtomKind::Word(w) => w.clone(),
                            other => format!("{:?}", other),
                        };
                        (params[p].name.clone(), arg)
                    })
                    .collect()
            })
            .collect();
        let pairs = |list: &[(&str, &str)]| -> Vec<(String, String)> {
            list.iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect()
        };
        assert_eq!(
            matched,
            vec![
                pairs(&[("node", "node"), ("parent", "parent"), ("child", "null")]),
                // (Not "|parent|'s [=parent=]", which is more than a variable.)
                pairs(&[
                    ("node", "node"),
                    ("child", "null"),
                    ("suppressObservers", "true")
                ]),
                pairs(&[("request", "request"), ("processResponse", "algorithm")]),
                pairs(&[("request", "request"), ("processResponse", "algorithm")]),
            ]
        );
    }

    #[test]
    fn test_link_text() {
        assert_eq!(link_text("[=string|strings=]"), "strings");
        assert_eq!(link_text("[=list/size=]"), "size");
        assert_eq!(link_text("<a for=/>node</a>"), "node");
        assert_eq!(link_text("{{AbortSignal}}"), "AbortSignal");
    }
}
