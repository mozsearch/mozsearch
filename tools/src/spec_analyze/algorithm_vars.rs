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
                // (`<var ignore>` is a word, not a variable, ex: a callee's
                // named argument, "with <var ignore>header_type</var> set to
                // ...", which Bikeshed doesn't check as one.)
                let ignore = rest[..open_end]
                    .split(|c: char| c.is_ascii_whitespace() || c == '=')
                    .any(|attr| attr.eq_ignore_ascii_case("ignore"));
                if ignore && !name.is_empty() {
                    out.push(Atom {
                        kind: AtomKind::Word(name.to_lowercase()),
                        range: name_range,
                    });
                } else if !name.is_empty() {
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
                    // (ReSpec's `|x:Type|` is x.)
                    let name_end = src[i + 1..close].find(':').map_or(close, |e| i + 1 + e);
                    if name_end > i + 1 {
                        out.push(Atom {
                            kind: AtomKind::Var(src[i + 1..name_end].to_string()),
                            range: i + 1..name_end,
                        });
                    }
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
    /// Whether its type is only its fields' owners' (see
    /// `KnownTypes::field_owners`), as its signature doesn't say one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inferred: bool,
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
    "must", "should", "which", "let",
];

/// Where the paragraph (or list item, or definition) containing `at` starts,
/// from `from`: after a blank line, or a block's start tag.
fn paragraph_start(src: &str, from: usize, at: usize) -> usize {
    let before = &src[from..at];
    let blank = before.rfind("\n\n").map(|i| from + i + 2);
    let tag = ["<p", "<li", "<dt", "<dd", "<div"]
        .iter()
        .filter_map(|tag| {
            let start = before.rfind(tag)?;
            let end = before[start..].find('>')?;
            Some(from + start + end + 1)
        })
        .max();
    blank.into_iter().chain(tag).max().unwrap_or(from)
}

/// The parameters an algorithm's intro declares before its definition (ex:
/// "To check if the <a>environment settings object</a> <var>environment</var>
/// <dfn>is offline</dfn>", "A <a>header list</a> <var>list</var>
/// <dfn>contains</dfn> a <a>header name</a> <var>name</var> if ...", "To get
/// <var>bytes</var> (a byte sequence) <dfn>as a body</dfn>"): its variables
/// (but possessives'), with the types in parentheses after them, or the
/// references right before them.
fn leading_params(src: &str, atoms: &[Atom], refs: &[(Range<usize>, &str)]) -> Vec<Param> {
    let mut out: Vec<Param> = vec![];
    for (j, atom) in atoms.iter().enumerate() {
        let AtomKind::Var(name) = &atom.kind else {
            continue;
        };
        if word_at(atoms, j + 1).is_some_and(|w| w.starts_with(['\'', '’']))
            || out.iter().any(|p| &p.name == name)
        {
            continue;
        }
        let mut param = Param {
            name: name.clone(),
            range: atom.range.clone(),
            ..Param::default()
        };
        let paren = (atoms.get(j + 1).map(|a| &a.kind) == Some(&AtomKind::Punct('(')))
            .then(|| matching_paren(atoms, j + 1))
            .flatten();
        let ty = match paren {
            Some(close) => {
                let inner = &atoms[j + 2..close];
                let typed = match inner.first().map(|a| &a.kind) {
                    Some(AtomKind::Link(_)) => true,
                    Some(AtomKind::Word(w)) => {
                        matches!(w.as_str(), "a" | "an" | "null" | "either" | "optional")
                    }
                    _ => false,
                };
                typed.then_some(inner)
            }
            None => {
                (j > 0 && matches!(atoms[j - 1].kind, AtomKind::Link(_))).then(|| &atoms[j - 1..j])
            }
        };
        if let Some(ty) = ty {
            let (text, sym) = phrase_text(src, ty, refs);
            let (text, optional) = type_words(&text);
            param.type_pretty = text;
            param.type_sym = sym;
            param.optional = optional;
        }
        out.push(param);
    }
    out
}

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
                // (But another parameter's phrase after it, if an article
                // starts it, ex: IndexedDB's "an |operation| to perform on a
                // database, and an optional |request|".)
                let next = if word(j + 1) == Some("and") {
                    j + 2
                } else {
                    j + 1
                };
                if matches!(
                    word(next),
                    Some("a" | "an" | "the" | "optional" | "optionally")
                ) {
                    if word(j) == Some("and") {
                        connector = "and".to_string();
                    }
                    phrase.clear();
                } else {
                    phrase.push(j);
                }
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
            // (A variable which is used, not declared, ends it: a possessive,
            // or one already declared, ex: an algorithm of one sentence, "To
            // <dfn>terminate</dfn> <var>controller</var> (a fetch
            // controller), set <var>controller</var>'s state to ...".)
            AtomKind::Var(name)
                if word(j + 1).is_some_and(|w| w.starts_with(['\'', '’']))
                    || params.iter().any(|p| &p.name == name) =>
            {
                break;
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

/// A type: its text, as written but for its article (ex: "list", "null or a
/// node"), and the symbol of the first term it references, if any.
pub type VarType = (String, Option<String>);

/// An algorithm's "Input" and "Output" definition lists, the Service Workers
/// spec's form of signatures, between its heading and its steps:
///
/// ```text
/// : Input
/// :: |jobType|, a <a>job type</a>
/// :: |promise|, a <a>promise</a> or null
/// :: |force|, an optional boolean, false by default
/// : Output
/// :: |job|, a <a>job</a>
/// ```
#[derive(Debug, Default)]
struct IoLists {
    inputs: Vec<Param>,
    /// Its output's type, if it says one (not "none"), and its variable, if
    /// it names one (by its name and where it is).
    output: Option<VarType>,
    output_var: Option<(String, usize)>,
}

lazy_static::lazy_static! {
    /// An algorithm's first step.
    static ref FIRST_STEP: regex::Regex =
        regex::Regex::new(r"(?m)^[ \t]*\d+\.[ \t]|<ol\b").unwrap();
}

/// The parts of a definition list's item (see `IoLists`), split by its commas
/// (but those in parentheses): its name (a variable, or a word, ex:
/// "jobQueue, a [=job queue=]"), by its text and range, its type's atoms, and
/// the rest's (ex: "optional", "false by default").
fn io_item(src: &str, atoms: &[Atom]) -> (Option<(String, Range<usize>)>, Vec<Atom>, Vec<Atom>) {
    let mut parts: Vec<Vec<Atom>> = vec![vec![]];
    let mut depth = 0;
    for atom in atoms {
        match atom.kind {
            AtomKind::Punct('(') => depth += 1,
            AtomKind::Punct(')') => depth -= 1,
            AtomKind::Punct(',') if depth == 0 => {
                parts.push(vec![]);
                continue;
            }
            _ => {}
        }
        if let Some(part) = parts.last_mut() {
            part.push(atom.clone());
        }
    }
    let name = match parts[0].as_slice() {
        [
            Atom {
                kind: AtomKind::Var(name),
                range,
            },
        ] if parts.len() > 1 => Some((name.clone(), range.clone())),
        [
            Atom {
                kind: AtomKind::Word(_),
                range,
            },
        ] if parts.len() > 1 => Some((src[range.clone()].to_string(), range.clone())),
        _ => None,
    };
    let starts_with_article = |part: &[Atom]| {
        part.first()
            .is_some_and(|a| matches!(&a.kind, AtomKind::Word(w) if w == "a" || w == "an"))
    };
    let (ty, rest) = if name.is_some() {
        (1, 2)
    } else if parts.len() > 1 && starts_with_article(&parts[1]) {
        // (Ex: "True or false, a boolean".)
        (1, 2)
    } else {
        (0, 1)
    };
    let rest: Vec<Atom> = parts.iter().skip(rest).flatten().cloned().collect();
    (name, parts[ty].clone(), rest)
}

/// An algorithm's "Input" and "Output" definition lists (see `IoLists`), if
/// it has them, in `src[range]`, before its steps.
fn io_lists(
    src: &str,
    range: &Range<usize>,
    bikeshed: bool,
    ref_ranges: &[Range<usize>],
    refs: &[(Range<usize>, &str)],
) -> Option<IoLists> {
    let text = &src[range.clone()];
    let head = &text[..FIRST_STEP.find(text).map_or(text.len(), |m| m.start())];
    let mut out = IoLists::default();
    let mut section: Option<bool> = None;
    let mut found = false;
    let mut offset = range.start;
    for line in head.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let trimmed = line.trim();
        if let Some(item) = trimmed.strip_prefix("::") {
            let Some(input) = section else {
                continue;
            };
            let item_start = start + line.find("::").unwrap_or(0) + 2;
            let item_range = item_start..item_start + item.len();
            let item_atoms = atoms(src, item_range, bikeshed, ref_ranges);
            let (name, mut ty, rest) = io_item(src, &item_atoms);
            while ty
                .last()
                .is_some_and(|a| matches!(a.kind, AtomKind::Punct('.' | ';')))
            {
                ty.pop();
            }
            let (type_text, type_sym) = phrase_text(src, &ty, refs);
            let (type_text, optional) = type_words(&type_text);
            // (Its type's symbol is its first reference's if the type starts
            // with it, not if it's a description's, ex: "steps to run on the
            // [=active worker=]'s event loop".)
            let leads = ty
                .iter()
                .take_while(|a| !matches!(a.kind, AtomKind::Link(_)))
                .all(|a| {
                    matches!(&a.kind, AtomKind::Word(w) if matches!(w.as_str(),
                        "a" | "an" | "the" | "optional" | "null" | "or" | "either"))
                });
            let type_sym = type_sym.filter(|_| leads);
            if input {
                let Some((name, range)) = name else {
                    continue;
                };
                let rest_text = phrase_text(src, &rest, refs).0;
                let rest_words: Vec<&str> = rest_text.split_whitespace().collect();
                // ("false by default", "defaulting to null")
                let default = if let Some(i) = rest_words.iter().position(|w| *w == "by")
                    && rest_words.get(i + 1) == Some(&"default")
                    && i > 0
                {
                    Some(rest_words[..i].join(" "))
                } else {
                    rest_words
                        .windows(2)
                        .position(|w| w == ["defaulting", "to"])
                        .map(|i| rest_words[i + 2..].join(" "))
                        .filter(|d| !d.is_empty())
                };
                out.inputs.push(Param {
                    name,
                    type_pretty: type_text,
                    type_sym,
                    default,
                    optional: optional || rest_words.contains(&"optional"),
                    range,
                    ..Param::default()
                });
            } else if out.output.is_none() && !type_text.eq_ignore_ascii_case("none") {
                if let Some((name, range)) = name
                    && matches!(item_atoms.first().map(|a| &a.kind), Some(AtomKind::Var(_)))
                {
                    out.output_var = Some((name, range.start));
                }
                if !type_text.is_empty() {
                    out.output = Some((type_text, type_sym));
                }
            }
        } else if let Some(term) = trimmed.strip_prefix(':') {
            section = match term.trim().to_lowercase().as_str() {
                "input" | "inputs" => {
                    found = true;
                    Some(true)
                }
                "output" | "outputs" => Some(false),
                _ => None,
            };
        } else if !trimmed.is_empty() {
            section = None;
        }
    }
    found.then_some(out)
}

/// What a spec says of its terms' types outside its algorithms, for its
/// algorithms' variables' and parameters' types (see `algorithm_vars`).
#[derive(Debug, Default)]
pub struct KnownTypes {
    /// Definitions' types, by their symbols (see `field_types`), for "Let
    /// <var>x</var> be <var>y</var>'s <a>f</a>.".
    pub fields: HashMap<String, VarType>,
    /// IDL members' arguments, with their WebIDL types, by the members'
    /// symbols, for their steps' (ex: "The <dfn>match(request,
    /// options)</dfn> method steps are ...").
    pub member_args: HashMap<String, Vec<Param>>,
    /// The terms fields are for (their owners' names, and symbols, if
    /// known), by the fields' symbols, for the types of the variables which
    /// have them, which their algorithms don't say (ex: IndexedDB's "To
    /// compare two keys <var>a</var> and <var>b</var>", whose steps' "Let
    /// <var>ta</var> be the [=key/type=] of <var>a</var>" and "<var>a</var>'s
    /// [=key/value=]" make <var>a</var> a key).
    pub field_owners: HashMap<String, VarType>,
    /// The spec's terms' symbols, by their names (lowercase), from its
    /// definitions and references, for types which only name them (ex:
    /// WebIDL's `[=a new promise=]`).
    pub terms: HashMap<String, String>,
}

/// The types of the fields (by their definitions' ranges, their contents' or
/// their elements', and symbols, and whether they're for something, ex:
/// `<dfn for=database>`) of `src` which say theirs in prose right after
/// their definitions, in a "which is" clause, ex: IndexedDB's "An [=object
/// store=] has a <dfn for=object-store>name</dfn>, which is a [=/name=]", "an
/// <dfn for=database>upgrade transaction</dfn>, which is either null or an
/// [=/upgrade transaction=]", and the HTML Standard's "The <code>Window</code>
/// object has an <dfn>associated <code>Document</code></dfn>, which is a
/// <code>Document</code> object"; with the references in it (`refs`).  Only
/// a field's (one which is for something, or which something "has a" or
/// "has an associated"), and only a type a reference names right after its
/// article (or "null or a", "either"), up to the clause's end (ex: "a
/// [=/set=] of [=/object stores=] that ..."): not "which is a hint to the
/// user agent", nor a concept's kind ("A <dfn>request</dfn>, which is a
/// [=struct=]").
pub fn prose_field_types(
    src: &str,
    bikeshed: bool,
    defs: &[(Range<usize>, &str, bool)],
    refs: &[(Range<usize>, &str)],
) -> HashMap<String, VarType> {
    let mut refs: Vec<(Range<usize>, &str)> = refs.to_vec();
    refs.sort_by_key(|(range, _)| (range.start, range.end));
    let ref_ranges: Vec<Range<usize>> = refs.iter().map(|(range, _)| range.clone()).collect();
    let mut out = HashMap::new();
    for (range, sym, has_for) in defs {
        // (A field: for something, or what something "has a".)
        let has = || {
            let from = src.floor_char_boundary(range.start.saturating_sub(200));
            let before = atoms(src, from..range.start, bikeshed, &ref_ranges);
            let n = before.len();
            let w = |k: usize| n.checked_sub(k).and_then(|i| word_at(&before, i));
            let article = if w(1) == Some("associated") { 2 } else { 1 };
            matches!(w(article), Some("a" | "an")) && w(article + 1) == Some("has")
        };
        if !has_for && !has() {
            continue;
        }
        // (After its end tags.)
        let mut at = range.end;
        while src[at..].starts_with("</") {
            match src[at..].find('>') {
                Some(e) => at += e + 1,
                None => break,
            }
        }
        let end = src.floor_char_boundary((at + 400).min(src.len()));
        let after = atoms(src, at..end, bikeshed, &ref_ranges);
        let mut k = 0;
        if after.first().map(|a| &a.kind) == Some(&AtomKind::Punct(',')) {
            k += 1;
        }
        if word_at(&after, k) != Some("which") || word_at(&after, k + 1) != Some("is") {
            continue;
        }
        let start = k + 2;
        // (Its type's reference right after its article, or "null or a"; or
        // "the" one, but a field's or a possessive's, ex: IndexedDB's "A
        // [=cursor=] has a <dfn>request</dfn>, which is the [=/request=] used
        // to open the cursor", but not "which is the [=f=] of ...".)
        let lead = after[start..]
            .iter()
            .take_while(|a| !matches!(a.kind, AtomKind::Link(_)))
            .count();
        if lead == 0 || start + lead >= after.len() {
            continue;
        }
        let the = lead == 1 && word_at(&after, start) == Some("the");
        let leads_ok = if the {
            !word_at(&after, start + 2).is_some_and(|w| matches!(w, "of" | "'s" | "’s"))
        } else {
            after[start..start + lead].iter().all(|a| {
                matches!(&a.kind, AtomKind::Word(w)
                    if matches!(w.as_str(), "a" | "an" | "null" | "or" | "either"))
            }) && matches!(word_at(&after, start + lead - 1), Some("a" | "an"))
        };
        if !leads_ok {
            continue;
        }
        // (Its references and the words joining them, ex: "null or an
        // [=upgrade transaction=]", "a [=map=] of [=constructors=] to
        // {{CustomElementRegistry}} objects", up to a description's start, ex:
        // "a [=list=] exposed through a NamedNodeMap", "an [=index=] or an
        // [=object store=] from which the cursor is iterating", and without
        // the joining words it ends with.)
        // (And a reference's plural's "s", ex: "a [=set=] of
        // <code>WorkletGlobalScope</code>s", and elements, ex: "a [=list=] of
        // <code>script</code> elements".)
        let mut stop = start;
        while let Some(a) = after.get(stop) {
            let joins = match &a.kind {
                AtomKind::Link(_) => true,
                AtomKind::Word(w) => {
                    PROSE_TYPE_WORDS.contains(&w.as_str())
                        || (the && w == "the")
                        || matches!(w.as_str(), "element" | "elements")
                        || word_at(&after, stop + 1)
                            .is_some_and(|n| matches!(n, "element" | "elements"))
                        || (w == "s"
                            && matches!(after[stop - 1].kind, AtomKind::Link(_))
                            && !src[after[stop - 1].range.end..a.range.start]
                                .contains(char::is_whitespace))
                }
                _ => false,
            };
            if !joins {
                break;
            }
            stop += 1;
        }
        while stop > start + lead
            && word_at(&after, stop - 1).is_some_and(|w| {
                matches!(
                    w,
                    "a" | "an" | "the" | "or" | "either" | "of" | "from" | "to"
                )
            })
        {
            stop -= 1;
        }
        let (text, type_sym) = phrase_text(src, &after[start..stop], &refs);
        let (text, _) = type_words(&text);
        if !text.is_empty() && type_sym.is_some() {
            out.insert(sym.to_string(), (text, type_sym));
        }
    }
    out
}

/// The words which join a field's type's references in prose (see
/// `prose_field_types`), ex: "null or an [=upgrade transaction=]", "a [=set=]
/// of [=object stores=]", "an [=ordered map=] from [=URLs=] to ...", "a
/// <code>Document</code> object".
const PROSE_TYPE_WORDS: &[&str] = &[
    "a", "an", "or", "null", "either", "of", "from", "to", "object", "objects",
];

/// The types of the definitions (by their ranges, their contents', or their
/// elements', and symbols) of `src` which say theirs right after them, in
/// parentheses, as Infra's form of signatures does a parameter's (ex: "A
/// <a>request</a> has an associated <dfn for=request>method</dfn> (a
/// <a>method</a>).", "<dfn>policy container</dfn> (a <span>policy
/// container</span>)"), with the references in it (`refs`).  (Not IDL's, ex:
/// "<dfn>postMessage</dfn>(any message)".)
pub fn field_types(
    src: &str,
    bikeshed: bool,
    defs: &[(Range<usize>, &str)],
    refs: &[(Range<usize>, &str)],
) -> HashMap<String, VarType> {
    let mut refs: Vec<(Range<usize>, &str)> = refs.to_vec();
    refs.sort_by_key(|(range, _)| (range.start, range.end));
    let ref_ranges: Vec<Range<usize>> = refs.iter().map(|(range, _)| range.clone()).collect();
    let mut out = HashMap::new();
    for (range, sym) in defs {
        // (After its end tags, and whitespace.)
        let mut at = range.end;
        while src[at..].starts_with("</") {
            match src[at..].find('>') {
                Some(e) => at += e + 1,
                None => break,
            }
        }
        // (After whitespace: IDL's has none, ex: "<dfn>foo</dfn>(DOMString
        // x)".)
        let rest = &src[at..];
        let space = rest.len() - rest.trim_start().len();
        let at = at + space;
        if space == 0 || !src[at..].starts_with('(') {
            continue;
        }
        let end = src.floor_char_boundary((at + 400).min(src.len()));
        let paren = atoms(src, at..end, bikeshed, &ref_ranges);
        let Some(close) = matching_paren(&paren, 0) else {
            continue;
        };
        let inner = &paren[1..close];
        let typed = match inner.first().map(|a| &a.kind) {
            Some(AtomKind::Link(_)) => true,
            Some(AtomKind::Word(w)) => matches!(w.as_str(), "a" | "an" | "null" | "either"),
            _ => false,
        };
        if !typed {
            continue;
        }
        let (text, type_sym) = phrase_text(src, inner, &refs);
        let (text, _) = type_words(&text);
        if !text.is_empty() {
            out.insert(sym.to_string(), (text, type_sym));
        }
    }
    out
}

/// WebIDL's types which are containers of others, whose arguments' types'
/// symbols are those of what they contain (ex: `sequence<RequestInfo>`'s
/// RequestInfo's).
pub(crate) const IDL_CONTAINERS: &[&str] = &[
    "sequence",
    "FrozenArray",
    "ObservableArray",
    "record",
    "Promise",
];

/// An IDL argument, by where its name is in a block of WebIDL in `src` (which
/// may be HTML-escaped, ex: `sequence&lt;object&gt;`): its type (the text
/// before it, back to its operation's "(" or the previous argument's ",",
/// without its extended attributes and "optional"), whether it's optional,
/// and its default; with the references in the block (`refs`, by their
/// ranges, texts and symbols), its type's symbol (the first reference in it,
/// but for containers', see `IDL_CONTAINERS`).
pub fn idl_argument(
    src: &str,
    name: &str,
    name_range: Range<usize>,
    refs: &[(Range<usize>, String, String)],
) -> Option<Param> {
    // (Back to its separator, at the same depth.)
    let before = &src[..name_range.start];
    let bytes = before.as_bytes();
    let mut depth = 0i32;
    let mut start = None;
    let mut i = bytes.len();
    while i > 0 {
        i -= 1;
        match bytes[i] {
            b')' | b'>' | b']' => depth += 1,
            b'<' | b'[' => depth -= 1,
            b';' if before[..=i].ends_with("&gt;") => depth += 1,
            b';' if before[..=i].ends_with("&lt;") => depth -= 1,
            b';' if before[..=i].ends_with("&amp;") => {}
            b'(' | b',' if depth == 0 => {
                start = Some(i + 1);
                break;
            }
            b'(' => depth -= 1,
            // (Another member's end, or its interface's start: not an
            // argument.)
            b';' | b'{' | b'}' if depth == 0 => return None,
            _ => {}
        }
        if name_range.start - i > 300 {
            return None;
        }
    }
    let start = start?;
    let unescape = |text: &str| {
        text.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&")
    };
    let mut ty = unescape(&src[start..name_range.start]);
    // (Without extended attributes, ex: "[EnforceRange] unsigned long".)
    while let Some(open) = ty.find('[') {
        let Some(close) = ty[open..].find(']') else {
            break;
        };
        ty.replace_range(open..open + close + 1, "");
    }
    let mut ty = ty.split_whitespace().collect::<Vec<_>>().join(" ");
    let optional = ty.starts_with("optional ");
    if optional {
        ty = ty["optional ".len()..].to_string();
    }
    if ty.is_empty() {
        return None;
    }
    let in_type: Vec<&(Range<usize>, String, String)> = refs
        .iter()
        .filter(|(range, _, _)| range.start >= start && range.end <= name_range.start)
        .collect();
    let type_sym = in_type
        .iter()
        .find(|(_, text, _)| !IDL_CONTAINERS.contains(&text.as_str()))
        .or(in_type.first())
        .map(|(_, _, sym)| sym.clone());
    // (Its default: "= {}".)
    let after = &src[name_range.end..];
    let default = after.trim_start().strip_prefix('=').map(|value| {
        let end = value.find([',', ')']).unwrap_or(value.len());
        unescape(value[..end].trim())
    });
    Some(Param {
        name: name.to_string(),
        type_pretty: ty,
        type_sym,
        default: default.filter(|d| !d.is_empty()),
        optional,
        ..Param::default()
    })
}

/// The word at `atoms[j]`, if it's one.
fn word_at(atoms: &[Atom], j: usize) -> Option<&str> {
    match atoms.get(j).map(|a| &a.kind) {
        Some(AtomKind::Word(w)) => Some(w.as_str()),
        _ => None,
    }
}

/// How many atoms at `atoms[j]` say `phrase` (lowercase words): its words, or
/// a reference which shows it (ex: `[=list/For each=]`, `<a>queue a
/// task</a>`).
fn phrase_at(src: &str, atoms: &[Atom], j: usize, phrase: &str) -> Option<usize> {
    if let Some(Atom {
        kind: AtomKind::Link(_),
        range,
    }) = atoms.get(j)
    {
        return link_text(&src[range.clone()])
            .eq_ignore_ascii_case(phrase)
            .then_some(1);
    }
    let words: Vec<&str> = phrase.split(' ').collect();
    words
        .iter()
        .enumerate()
        .all(|(k, w)| word_at(atoms, j + k) == Some(w))
        .then_some(words.len())
}

/// Whether `atoms[j]` is a variable.
fn is_var(atoms: &[Atom], j: usize) -> bool {
    matches!(atoms.get(j).map(|a| &a.kind), Some(AtomKind::Var(_)))
}

/// The variables a run of step atoms declares: "Let <var>x</var> (and
/// <var>y</var>) be" (or "Let « <var>x</var>, <var>y</var> » be"), "For
/// each <var>x</var> (→ <var>y</var>) of" (or "For each (<var>x</var>,
/// <var>y</var>) of", or with a type, "For each <a>T</a> <var>x</var> of";
/// "For each" may be a reference, ex: `[=list/For each=]`), "[=Queue a
/// task=] <var>task</var>", "[=Upon fulfillment=] of <var>p</var> with
/// <var>v</var>", and "called with argument <var>v</var>".
fn declarations(src: &str, atoms: &[Atom]) -> Vec<usize> {
    let word = |j: usize| word_at(atoms, j);
    let mut out = vec![];
    let mut j = 0;
    while j < atoms.len() {
        let for_each =
            phrase_at(src, atoms, j, "for each").or_else(|| phrase_at(src, atoms, j, "for every"));
        let start = if word(j) == Some("let") {
            Some(j + 1)
        } else if let Some(n) = for_each {
            // (And its type, a reference or a word, ex: "For each
            // [=/service worker client=] |client|", "For each string |s|".)
            let typed = match atoms.get(j + n).map(|a| &a.kind) {
                Some(AtomKind::Link(_)) => true,
                Some(AtomKind::Word(w)) => !matches!(w.as_str(), "of" | "in" | "«"),
                _ => false,
            };
            Some(if typed && is_var(atoms, j + n + 1) {
                j + n + 1
            } else {
                j + n
            })
        } else if let Some(n) = phrase_at(src, atoms, j, "queue a task") {
            Some(j + n).filter(|&k| is_var(atoms, k))
        } else if let Some(n) = phrase_at(src, atoms, j, "upon fulfillment")
            .or_else(|| phrase_at(src, atoms, j, "upon rejection"))
        {
            // (The promise's value, after the promise.)
            let k = j + n;
            (word(k) == Some("of")
                && is_var(atoms, k + 1)
                && matches!(word(k + 2), Some("with" | "given")))
            .then_some(k + 3)
        } else if word(j) == Some("called")
            && word(j + 1) == Some("with")
            && matches!(word(j + 2), Some("argument" | "arguments"))
        {
            Some(j + 3)
        } else {
            None
        };
        let Some(mut k) = start else {
            j += 1;
            continue;
        };
        let mut found = false;
        // (A tuple's words too, ex: "(|key|, <var ignore>scope</var>)".)
        let mut depth = 0;
        while k < atoms.len() {
            match &atoms[k].kind {
                AtomKind::Var(_) => {
                    out.push(k);
                    found = true;
                }
                AtomKind::Punct('(') => depth += 1,
                AtomKind::Punct(')') => depth -= 1,
                AtomKind::Punct(',') => {}
                AtomKind::Word(w) if matches!(w.as_str(), "and" | "→" | "->" | "«" | "»") => {}
                AtomKind::Word(_) if depth > 0 => {}
                _ => break,
            }
            k += 1;
        }
        j = if found { k } else { j + 1 };
    }
    out
}

lazy_static::lazy_static! {
    /// What separates blocks: a block's tag, a blank line, or a Markdown
    /// list's item.
    static ref BLOCK_BREAK: regex::Regex = regex::Regex::new(
        r"(?i)<(?:dd|dt|li|p|ol|ul|dl|div|pre|table)\b|\n[ \t]*\n|\n[ \t]*(?:\d+\.|[*+-]|:{1,2})[ \t]"
    )
    .unwrap();
}

/// Whether text between atoms separates blocks (see `BLOCK_BREAK`).
fn block_break(gap: &str) -> bool {
    BLOCK_BREAK.is_match(gap)
}

/// The parameters of steps a run of step atoms declares with a signature
/// (see `parse_signature`): "Let <var>processBody</var> given
/// <var>bytes</var> (a byte sequence) be these steps", and "the following
/// steps given a <a>response</a> <var>response</var>:" (or "<a>chunk
/// steps</a>, given <var>chunk</var>").
fn local_signatures(src: &str, atoms: &[Atom], refs: &[(Range<usize>, &str)]) -> Vec<Param> {
    let word = |j: usize| word_at(atoms, j);
    let mut out = vec![];
    for j in 0..atoms.len() {
        let given =
            if word(j) == Some("let") && is_var(atoms, j + 1) && word(j + 2) == Some("given") {
                j + 2
            } else if word(j) == Some("steps")
                && j > 0
                && matches!(word(j - 1), Some("following" | "these" | "those"))
                && word(j + 1) == Some("given")
            {
                j + 1
            } else if word(j) == Some("to")
                && &src[atoms[j].range.clone()] == "To"
                && matches!(atoms.get(j + 1).map(|a| &a.kind), Some(AtomKind::Link(_)))
                && word(j + 2) == Some("given")
            {
                // (Steps defining another's, ex: "To [=fetching scripts/perform
                // the fetch hook=] given |request|, run the following steps:".)
                j + 2
            } else if word(j) == Some("which")
                && j > 0
                && word(j - 1) == Some("algorithm")
                && atoms
                    .get(j + 1)
                    .is_some_and(|a| a.kind == AtomKind::Punct(','))
                && word(j + 2) == Some("given")
            {
                // ("an algorithm which, given <var>chunk</var>, ...")
                j + 2
            } else if atoms[j].kind != AtomKind::Punct(',')
                && atoms
                    .get(j + 1)
                    .is_some_and(|a| a.kind == AtomKind::Punct(','))
                && word(j + 2) == Some("given")
                && matches!(atoms[j].kind, AtomKind::Link(_))
                && link_text(&src[atoms[j].range.clone()])
                    .to_lowercase()
                    .ends_with(" steps")
            {
                // (A definition list's term, ex: "<a>chunk steps</a>, given
                // <var>chunk</var>", but not a call's, ex: "run the <a>fetch
                // steps</a> given <var>request</var>".)
                j + 2
            } else {
                continue;
            };
        // (Up to "be" in a "Let", or else the end of its sentence or clause,
        // or of its block, ex: a definition list's term, before its
        // definition's steps.)
        let end = (given..atoms.len().min(given + MAX_CALL_ATOMS))
            .find(|&k| {
                k > given && block_break(&src[atoms[k - 1].range.end..atoms[k].range.start])
                    || match &atoms[k].kind {
                        AtomKind::Word(w) => w == "be",
                        AtomKind::Punct(c) => matches!(c, ':' | ';' | '.'),
                        _ => false,
                    }
            })
            .unwrap_or((given + MAX_CALL_ATOMS).min(atoms.len()));
        out.extend(parse_signature(src, &atoms[given..end], refs));
    }
    out
}

/// Where a variable's type is from (see `typed_declarations`), by its atoms'
/// indexes.
#[derive(Clone, Debug, PartialEq)]
enum TypeFrom {
    /// A reference's text and symbol: "be a new <a>Foo</a>".
    Link(usize),
    /// A word's: "For each string <var>s</var> of".
    Word(usize),
    /// Another variable's: "be <var>y</var>.", "be a copy of <var>y</var>".
    Var(usize),
    /// A field's (by its reference): "be <var>y</var>'s <a>f</a>.".
    Field(usize),
    /// What an algorithm returns (by its reference): "be the result of
    /// running <a>X</a>".
    Result(usize),
    /// The type a reference's text names after "a new", ex: WebIDL's
    /// `[=a new promise=]`'s promise (by the spec's terms, see
    /// `KnownTypes::terms`).
    Named(usize),
}

/// References which, after "Let <var>x</var> be a", aren't its type, but an
/// operation on another value (ex: "a <a for=request>clone</a> of", "a
/// <a>copy of</a> the buffer source"), or describe it (ex: "an
/// <a>implementation-defined</a> integer").
const NOT_TYPES: &[&str] = &[
    "clone",
    "copy",
    "copy of",
    "new",
    "implementation-defined",
    "user-agent-defined",
];

/// The variables a run of step atoms declares with a type (one variable
/// each), by their atoms' indexes, and where their types are from (see
/// `TypeFrom`): "Let <var>x</var> be a new <a>Foo</a>" (or "a <a>new</a>
/// <a>Foo</a>", "an empty <a>list</a>", "the empty <a>list</a>", or "a
/// <a>list</a>", but for operations, see `NOT_TYPES`), "be <var>y</var>."
/// and "be a copy of <var>y</var>" (or "a <a>clone</a> of"), "be
/// <var>y</var>'s <a>f</a>." (the field's type; and "'s <a>g</a>" after
/// it, the last's), "be the result of (running) <a>X</a>" (what X returns),
/// and "For each <a>T</a> <var>x</var>" (or a word, ex: "For each string
/// <var>s</var>").  A reference's text and symbol are the variable's type, as
/// a parameter's are its signature's (see `AlgorithmVars::types`).
fn typed_declarations(src: &str, atoms: &[Atom]) -> Vec<(usize, TypeFrom)> {
    let word = |j: usize| word_at(atoms, j);
    let link = |j: usize| matches!(atoms.get(j).map(|a| &a.kind), Some(AtomKind::Link(_)));
    let link_is = |j: usize, texts: &[&str]| {
        link(j) && {
            let text = link_text(&src[atoms[j].range.clone()]).to_lowercase();
            texts.contains(&text.as_str())
        }
    };
    let ends = |j: usize| {
        atoms
            .get(j)
            .is_none_or(|a| matches!(a.kind, AtomKind::Punct('.' | ';')))
    };
    let mut out = vec![];
    for j in 0..atoms.len() {
        // (For each, with a type.)
        let for_each =
            phrase_at(src, atoms, j, "for each").or_else(|| phrase_at(src, atoms, j, "for every"));
        if let Some(n) = for_each {
            let t = j + n;
            if is_var(atoms, t + 1) {
                if link(t) {
                    out.push((t + 1, TypeFrom::Link(t)));
                } else if word(t).is_some_and(|w| !matches!(w, "of" | "in" | "«")) {
                    out.push((t + 1, TypeFrom::Word(t)));
                }
            }
            continue;
        }
        if word(j) != Some("let") || !is_var(atoms, j + 1) || word(j + 2) != Some("be") {
            continue;
        }
        let var = j + 1;
        let mut k = j + 3;
        // ("be y.", "be y's f.")
        if is_var(atoms, k) {
            if ends(k + 1) {
                out.push((var, TypeFrom::Var(k)));
                continue;
            }
            let mut field = None;
            let mut m = k + 1;
            while word(m).is_some_and(|w| matches!(w, "'s" | "’s")) && link(m + 1) {
                field = Some(m + 1);
                m += 2;
            }
            if let Some(field) = field
                && ends(m)
            {
                out.push((var, TypeFrom::Field(field)));
            }
            continue;
        }
        // ("be the result of running X")
        if word(k) == Some("the") && word(k + 1) == Some("result") && word(k + 2) == Some("of") {
            let mut m = k + 3;
            if matches!(
                word(m),
                Some("running" | "invoking" | "calling" | "performing")
            ) {
                m += 1;
            }
            if word(m) == Some("the") {
                m += 1;
            }
            if link(m) {
                out.push((var, TypeFrom::Result(m)));
            }
            continue;
        }
        let article = word(k);
        if matches!(article, Some("a" | "an" | "the")) {
            k += 1;
        }
        // ("be a copy of y", "be a clone of y")
        let mut c = k;
        if word(c) == Some("new") {
            c += 1;
        }
        // (Of the variable itself, not "a copy of |y|'s [=f=]".)
        if (word(c) == Some("copy") || link_is(c, &["clone", "copy"]))
            && word(c + 1) == Some("of")
            && is_var(atoms, c + 2)
            && ends(c + 3)
        {
            out.push((var, TypeFrom::Var(c + 2)));
            continue;
        }
        // ("be [=a new promise=]": WebIDL's, its type named by its text, see
        // `TypeFrom::Named`)
        if article.is_none()
            && link(k)
            && link_text(&src[atoms[k].range.clone()])
                .to_lowercase()
                .starts_with("a new ")
        {
            out.push((var, TypeFrom::Named(k)));
            continue;
        }
        // ("be a new T", "be an empty T", "be a T")
        let new = word(k) == Some("new") || link_is(k, &["new"]);
        let empty = word(k) == Some("empty");
        if new || empty {
            k += 1;
        } else if article == Some("the") || article.is_none() {
            continue;
        }
        if link(k) && (new || empty || !link_is(k, NOT_TYPES)) {
            out.push((var, TypeFrom::Link(k)));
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
    /// steps declare with one (see `typed_declarations` and
    /// `local_signatures`), or whose algorithms' outputs name them (see
    /// `IoLists`), but parameters: their texts (ex: "list") and their
    /// references' symbols.
    pub types: HashMap<String, VarType>,
    /// The types of what algorithms return (by their indexes), as their
    /// outputs say (see `IoLists`), or else as their steps return (see
    /// `return_steps`; those are `inferred_returns`).
    pub returns: HashMap<usize, VarType>,
    pub inferred_returns: HashSet<usize>,
    /// The variables and parameters (by their symbols) whose types are only
    /// their fields' owners' (see `KnownTypes::field_owners`).
    pub inferred: HashSet<String>,
    /// The variables (by their symbols) declared as the results of other
    /// specs' algorithms (by their symbols), whose types are what those
    /// return, once every spec's are known (see `result_types`).
    pub result_calls: Vec<(String, String)>,
}

/// What an algorithm's step returns (see `return_steps`), by where its type
/// is from.
#[derive(Clone, Debug)]
enum Returned {
    Type(VarType),
    /// A variable's, by where it is.
    Var(usize),
    /// What an algorithm returns, by its symbol.
    Result(String),
}

/// What a run of step atoms returns, where it says something with a type:
/// "Return a new <a>Foo</a>" (or "a <a>new</a> <a>Foo</a>"), "Return
/// <var>x</var>.", "Return <var>x</var>'s <a>f</a>." (the field's type), and
/// "Return the result of (running) <a>X</a>" (what X returns); as
/// `TypeFrom`s (but `Word`).
fn return_steps(src: &str, atoms: &[Atom]) -> Vec<TypeFrom> {
    let word = |j: usize| word_at(atoms, j);
    let link = |j: usize| matches!(atoms.get(j).map(|a| &a.kind), Some(AtomKind::Link(_)));
    let ends = |j: usize| {
        atoms
            .get(j)
            .is_none_or(|a| matches!(a.kind, AtomKind::Punct('.' | ';')))
    };
    let mut out = vec![];
    for j in 0..atoms.len() {
        if word(j) != Some("return") {
            continue;
        }
        let mut k = j + 1;
        if is_var(atoms, k) {
            if ends(k + 1) {
                out.push(TypeFrom::Var(k));
                continue;
            }
            let mut field = None;
            let mut m = k + 1;
            while word(m).is_some_and(|w| matches!(w, "'s" | "’s")) && link(m + 1) {
                field = Some(m + 1);
                m += 2;
            }
            if let Some(field) = field
                && ends(m)
            {
                out.push(TypeFrom::Field(field));
            }
            continue;
        }
        if word(k) == Some("the") && word(k + 1) == Some("result") && word(k + 2) == Some("of") {
            let mut m = k + 3;
            if matches!(
                word(m),
                Some("running" | "invoking" | "calling" | "performing")
            ) {
                m += 1;
            }
            if word(m) == Some("the") {
                m += 1;
            }
            if link(m) {
                out.push(TypeFrom::Result(m));
            }
            continue;
        }
        if matches!(word(k), Some("a" | "an")) {
            k += 1;
        }
        let new = word(k) == Some("new")
            || link(k) && link_text(&src[atoms[k].range.clone()]).eq_ignore_ascii_case("new");
        if new && link(k + 1) {
            out.push(TypeFrom::Link(k + 1));
        }
    }
    out
}

/// What definitions are for which isn't a type of what has them (see
/// `KnownTypes::field_owners`): the DOM Standard's "tree", whose
/// `[=tree/parent=]`, `[=tree/root=]`, etc. are its participants', ex: its
/// nodes'; and the HTML Standard's "html-global", its global attributes'.
const NAMESPACE_FORS: &[&str] = &["tree", "html-global"];

/// The type ReSpec's `|x:Type|` gives a variable (by its name's range), if
/// it's written so.
fn respec_var_type(src: &str, range: &Range<usize>) -> Option<String> {
    if range.is_empty() {
        return None;
    }
    let rest = src.get(range.end..)?.strip_prefix(':')?;
    let end = rest.find(['|', '\n'])?;
    rest[..end]
        .starts_with(|c: char| !c.is_whitespace())
        .then(|| rest[..end].trim().to_string())
        .filter(|t| !t.is_empty())
}

/// The type's identity: its symbol, or else its text.
fn type_key(var_type: &VarType) -> &str {
    var_type.1.as_deref().unwrap_or(&var_type.0)
}

/// The types (see `AlgorithmVars::types`) of the variables declared as
/// others (`aliases`, by where they are: "be <var>y</var>.", "be a copy of
/// <var>y</var>") and as calls' results (`results`, by their callees), once
/// theirs are known, and what algorithms return as their steps return
/// (`returned`, see `return_steps`), until none change; and then, for those
/// still without types (and parameters without them), their fields' owners'
/// (`accesses`: "<var>x</var>'s <a>f</a>", "the <a>f</a> of <var>x</var>";
/// see `KnownTypes::field_owners`), if they agree, and again until none
/// change.  The
/// variables declared as other specs' algorithms' results are left for
/// `result_types` (as `result_calls`).
#[allow(clippy::too_many_arguments)]
fn resolve_types(
    out: &mut AlgorithmVars,
    algorithms: &[(Range<usize>, InContext)],
    sym_at: &HashMap<usize, String>,
    aliases: &[(usize, usize)],
    results: &[(usize, String)],
    returned: &[(usize, Returned)],
    accesses: &[(usize, String, bool)],
    known: &KnownTypes,
) {
    let all_params = |out: &AlgorithmVars| -> Vec<Param> {
        out.signatures
            .values()
            .flat_map(|s| s.params.iter().cloned())
            .collect()
    };
    let mut param_types: HashMap<String, VarType> = all_params(out)
        .into_iter()
        .filter(|p| !p.type_pretty.is_empty())
        .map(|p| (p.sym.clone(), (p.type_pretty.clone(), p.type_sym.clone())))
        .collect();
    let param_syms: HashSet<String> = all_params(out).into_iter().map(|p| p.sym).collect();
    for phase in 0..2 {
        for _ in 0..8 {
            let mut changed = false;
            let type_of = |out: &AlgorithmVars, sym: &str| {
                out.types.get(sym).or_else(|| param_types.get(sym)).cloned()
            };
            for (target, source) in aliases {
                let (Some(t), Some(s)) = (sym_at.get(target), sym_at.get(source)) else {
                    continue;
                };
                if t == s || out.types.contains_key(t) || param_syms.contains(t) {
                    continue;
                }
                if let Some(var_type) = type_of(out, s) {
                    out.types.insert(t.clone(), var_type);
                    changed = true;
                }
            }
            let returns_by_sym: HashMap<&str, VarType> = out
                .returns
                .iter()
                .map(|(&index, returns)| (algorithms[index].1.sym.as_str(), returns.clone()))
                .collect();
            for (start, callee) in results {
                let Some(t) = sym_at.get(start) else {
                    continue;
                };
                if out.types.contains_key(t) || param_syms.contains(t) {
                    continue;
                }
                if let Some(returns) = returns_by_sym.get(callee.as_str()) {
                    out.types.insert(t.clone(), returns.clone());
                    changed = true;
                }
            }
            // (An algorithm returns a type if all its steps returning
            // something with a type agree.)
            let mut by_algorithm: BTreeMap<usize, Vec<VarType>> = BTreeMap::new();
            for (index, what) in returned {
                if out.returns.contains_key(index) {
                    continue;
                }
                let var_type = match what {
                    Returned::Type(var_type) => Some(var_type.clone()),
                    Returned::Var(start) => sym_at.get(start).and_then(|sym| type_of(out, sym)),
                    Returned::Result(callee) => returns_by_sym.get(callee.as_str()).cloned(),
                };
                if let Some(var_type) = var_type {
                    by_algorithm.entry(*index).or_default().push(var_type);
                }
            }
            for (index, types) in by_algorithm {
                if types.iter().all(|t| type_key(t) == type_key(&types[0])) {
                    out.returns.insert(index, types[0].clone());
                    out.inferred_returns.insert(index);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        if phase == 1 {
            break;
        }
        // (Their fields' owners', for those still without types; "the
        // [=f=] of |x|" only if f is a field elsewhere, "|y|'s [=f=]", not an
        // operation, ex: Infra's "the [=string/concatenate|concatenation=] of
        // |set|".)
        let possessive: HashSet<&str> = accesses
            .iter()
            .filter(|(_, _, possessive)| *possessive)
            .map(|(_, field, _)| field.as_str())
            .collect();
        let mut owners: BTreeMap<&str, Vec<&VarType>> = BTreeMap::new();
        for (start, field, _) in accesses
            .iter()
            .filter(|(_, field, p)| *p || possessive.contains(field.as_str()))
        {
            if let (Some(sym), Some(owner)) = (sym_at.get(start), known.field_owners.get(field))
                && !NAMESPACE_FORS.contains(&owner.0.as_str())
            {
                owners.entry(sym.as_str()).or_default().push(owner);
            }
        }
        for (sym, list) in owners {
            if out.types.contains_key(sym) || param_types.contains_key(sym) {
                continue;
            }
            // (Only if they agree: a variable with several kinds' fields,
            // ex: the DOM Standard's clone's copy, a document's or an
            // element's, is neither.)
            let best = list[0];
            if list.iter().any(|owner| type_key(owner) != type_key(best)) {
                continue;
            }
            if param_syms.contains(sym) {
                for signature in out.signatures.values_mut() {
                    for param in signature.params.iter_mut().filter(|p| p.sym == sym) {
                        param.type_pretty = best.0.clone();
                        param.type_sym = best.1.clone();
                        param.inferred = true;
                    }
                }
                param_types.insert(sym.to_string(), best.clone());
            } else {
                out.types.insert(sym.to_string(), best.clone());
            }
            out.inferred.insert(sym.to_string());
        }
    }
    // (Those declared as other specs' algorithms' results, without types,
    // or with only their fields' owners'.)
    let local: HashSet<&str> = algorithms.iter().map(|(_, c)| c.sym.as_str()).collect();
    for (start, callee) in results {
        if let Some(t) = sym_at.get(start)
            && !param_syms.contains(t)
            && (!out.types.contains_key(t) || out.inferred.contains(t))
            && !local.contains(callee.as_str())
        {
            out.result_calls.push((t.clone(), callee.clone()));
        }
    }
    out.result_calls.sort();
    out.result_calls.dedup();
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
            AtomKind::Word(w) => matches!(w.as_str(), "given" | "with" | "passing"),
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
    /// What it returns, if known (see `AlgorithmVars::returns`), for other
    /// specs' variables declared as its results (see `result_types`).
    pub returns: Option<VarType>,
}

/// The `algorithms`' signatures, for other specs' calls.
pub fn exported_signatures(
    vars: &AlgorithmVars,
    algorithms: &[(Range<usize>, InContext)],
    shortname: &str,
) -> Vec<ExportedSignature> {
    // (Those with parameters, or which return something.)
    let indexes: std::collections::BTreeSet<usize> = vars
        .signatures
        .keys()
        .chain(vars.returns.keys())
        .copied()
        .collect();
    let mut out: Vec<ExportedSignature> = indexes
        .into_iter()
        .map(|index| ExportedSignature {
            sym: algorithms[index].1.sym.clone(),
            pretty: format!("{} {}", shortname, algorithms[index].1.name),
            params: vars
                .signatures
                .get(&index)
                .map_or_else(Vec::new, |s| s.params.clone()),
            returns: vars.returns.get(&index).cloned(),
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
            matches!(w.as_str(), "and" | "given" | "with" | "using" | "passing")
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
            // (What the callee is, before its arguments, ex: "running [=Get
            // Newest Worker=] algorithm passing |registration| as its
            // argument".)
            CallAtomKind::Word(w) if j == 0 && matches!(w.as_str(), "algorithm" | "steps") => {}
            // (After its arguments: "as its argument", "as the arguments".)
            CallAtomKind::Word(w)
                if w == "as"
                    && matches!(word(j + 1), Some("its" | "the"))
                    && word(j + 2).is_some_and(|w| w.starts_with("argument")) =>
            {
                break;
            }
            CallAtomKind::Word(w)
                if matches!(w.as_str(), "given" | "with" | "using" | "passing") =>
            {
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
/// ranges and symbols), and the algorithms' signatures; with what the spec
/// says of its terms' types elsewhere (`known`).
pub fn algorithm_vars(
    src: &str,
    bikeshed: bool,
    algorithms: &[(Range<usize>, InContext)],
    refs: &[(Range<usize>, &str)],
    known: &KnownTypes,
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
    // (And the types its steps declare its variables with; and those
    // declared as others, by where they are, and as calls' results, by their
    // callees, whose types are known later.)
    // (A variable declared with different types, ex: in an "if"'s branches,
    // has none: `None`.)
    let mut typed: Vec<HashMap<String, Option<VarType>>> = vec![HashMap::new(); algorithms.len()];
    let declare_type = |typed: &mut HashMap<String, Option<VarType>>,
                        name: &str,
                        var_type: VarType| match typed.get_mut(name) {
        None => {
            typed.insert(name.to_string(), Some(var_type));
        }
        Some(known) => {
            if known
                .as_ref()
                .is_some_and(|k| type_key(k) != type_key(&var_type))
            {
                *known = None;
            }
        }
    };
    let mut aliases: Vec<(usize, usize)> = vec![];
    let mut results: Vec<(usize, String)> = vec![];
    // (And what its steps return, see `return_steps`, and the fields its
    // variables have, by where they are, for their types: their fields'
    // owners', see `KnownTypes::field_owners`.)
    let mut returned: Vec<(usize, Returned)> = vec![];
    let mut accesses: Vec<(usize, String, bool)> = vec![];
    for (index, (range, context)) in algorithms.iter().enumerate() {
        if context.sym.is_empty() {
            continue;
        }
        let all = atoms(src, range.clone(), bikeshed, &ref_ranges);
        for (j, atom) in all.iter().enumerate() {
            if let AtomKind::Var(name) = &atom.kind {
                occurrences.insert(atom.range.start, (atom.range.clone(), name.clone()));
                // (ReSpec's `|x:Type|`.)
                if let Some(type_name) = respec_var_type(src, &atom.range) {
                    let type_sym = known.terms.get(&type_name.to_lowercase()).cloned();
                    declare_type(&mut typed[index], name, (type_name, type_sym));
                }
                // ("|x|'s [=f=]")
                if word_at(&all, j + 1).is_some_and(|w| matches!(w, "'s" | "’s"))
                    && let Some(Atom {
                        kind: AtomKind::Link(r),
                        ..
                    }) = all.get(j + 2)
                {
                    accesses.push((atom.range.start, refs[*r].1.to_string(), true));
                }
            }
            // ("the [=f=] of |x|", but not "the [=f=] of |x|'s [=g=]", whose f
            // is x's g's, ex: the HTML Standard's "the origin of window's
            // associated Document")
            if let AtomKind::Link(r) = atom.kind
                && j > 0
                && word_at(&all, j - 1) == Some("the")
                && word_at(&all, j + 1) == Some("of")
                && let Some(Atom {
                    kind: AtomKind::Var(_),
                    range: var_range,
                }) = all.get(j + 2)
                && !word_at(&all, j + 3).is_some_and(|w| matches!(w, "'s" | "’s"))
            {
                accesses.push((var_range.start, refs[r].1.to_string(), false));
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
            // (And those before its definition in its paragraph, see
            // `leading_params`, but not a note's before it, ex: the Service
            // Workers spec's "Note: Developers can set the argument |r| ...",
            // before "<dfn>respondWith(|r|)</dfn> method steps are:".)
            if let Some(dfn_start) = src[intro.clone()].find("<dfn") {
                let dfn_start = intro.start + dfn_start;
                let before = atoms(
                    src,
                    paragraph_start(src, intro.start, dfn_start)..dfn_start,
                    bikeshed,
                    &ref_ranges,
                );
                let mut params = leading_params(src, &before, &refs);
                params.retain(|p| !signature.params.iter().any(|q| q.name == p.name));
                params.append(&mut signature.params);
                signature.params = params;
            }
        }
        // (Or its "Input" and "Output" definition lists, see `IoLists`.)
        let io = bikeshed
            .then(|| io_lists(src, range, bikeshed, &ref_ranges, &refs))
            .flatten();
        if let Some(io) = &io {
            if signature.params.is_empty() {
                signature.params = io.inputs.clone();
            }
            if let Some(output) = &io.output {
                out.returns.insert(index, output.clone());
            }
        }
        // (An IDL member's steps, ex: "The <dfn method>insertBefore(node,
        // child)</dfn> method steps are ...": its arguments, with the IDL's
        // types, if known (see `KnownTypes::member_args`), declared where
        // they're first used; or the IDL's, if its name doesn't have them,
        // ex: the Service Workers spec's `<section algorithm="cache-match">`.)
        let member = signature.params.is_empty();
        let idl_args = known.member_args.get(&context.sym);
        let names = member_args(&context.name)
            .or_else(|| idl_args.map(|args| args.iter().map(|arg| arg.name.clone()).collect()));
        if member && let Some(args) = names {
            signature.params = args
                .into_iter()
                .map(|name| {
                    idl_args
                        .and_then(|idl_args| idl_args.iter().find(|arg| arg.name == name))
                        .map(|arg| Param {
                            range: 0..0,
                            ..arg.clone()
                        })
                        .unwrap_or(Param {
                            name,
                            ..Param::default()
                        })
                })
                .collect();
        }
        for (p, param) in signature.params.iter_mut().enumerate() {
            param.sym = var_symbol(&context.sym, &param.name);
            // (ReSpec's `|x:Type|`, ex: the Push API's "The <dfn>getKey</dfn>
            // <code>(|name:PushEncryptionKeyName|)</code> method steps".)
            if param.type_pretty.is_empty()
                && let Some(type_name) = respec_var_type(src, &param.range)
            {
                param.type_sym = known.terms.get(&type_name.to_lowercase()).cloned();
                param.type_pretty = type_name;
            }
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
        let steps = &all[steps_from..];
        // (Its intro's too, ex: "To <dfn>record connection timing info</dfn>
        // given ..., let <var>timingInfo</var> be ... and observe these
        // requirements:".)
        for k in declarations(src, &all) {
            let atom = &all[k];
            if let AtomKind::Var(name) = &atom.kind {
                declared[index]
                    .entry(name.clone())
                    .or_default()
                    .insert(atom.range.start);
            }
        }
        for param in local_signatures(src, steps, &refs) {
            declared[index]
                .entry(param.name.clone())
                .or_default()
                .insert(param.range.start);
            if !param.type_pretty.is_empty() {
                declare_type(
                    &mut typed[index],
                    &param.name,
                    (param.type_pretty, param.type_sym),
                );
            }
        }
        let link_sym = |atom: &Atom| match atom.kind {
            AtomKind::Link(r) => Some(refs[r].1),
            _ => None,
        };
        for (v, from) in typed_declarations(src, steps) {
            let var = &steps[v];
            let AtomKind::Var(name) = &var.kind else {
                continue;
            };
            let var_type = match from {
                TypeFrom::Link(t) => link_sym(&steps[t]).map(|sym| {
                    (
                        link_text(&src[steps[t].range.clone()]),
                        Some(sym.to_string()),
                    )
                }),
                TypeFrom::Word(t) => Some((src[steps[t].range.clone()].to_string(), None)),
                TypeFrom::Named(t) => {
                    let text = link_text(&src[steps[t].range.clone()]);
                    let named = text["a new ".len().min(text.len())..].trim().to_string();
                    let type_sym = known.terms.get(&named.to_lowercase()).cloned();
                    Some((named, type_sym))
                }
                TypeFrom::Field(t) => link_sym(&steps[t])
                    .and_then(|sym| known.fields.get(sym))
                    .cloned(),
                TypeFrom::Var(t) => {
                    aliases.push((var.range.start, steps[t].range.start));
                    None
                }
                TypeFrom::Result(t) => {
                    if let Some(sym) = link_sym(&steps[t]) {
                        results.push((var.range.start, sym.to_string()));
                    }
                    None
                }
            };
            if let Some(var_type) = var_type {
                declare_type(&mut typed[index], name, var_type);
            }
        }
        // (What it returns, if its output doesn't say.)
        if !out.returns.contains_key(&index) {
            for from in return_steps(src, steps) {
                let what = match from {
                    TypeFrom::Link(t) => link_sym(&steps[t]).map(|sym| {
                        Returned::Type((
                            link_text(&src[steps[t].range.clone()]),
                            Some(sym.to_string()),
                        ))
                    }),
                    TypeFrom::Field(t) => link_sym(&steps[t])
                        .and_then(|sym| known.fields.get(sym))
                        .map(|t| Returned::Type(t.clone())),
                    TypeFrom::Var(t) => Some(Returned::Var(steps[t].range.start)),
                    TypeFrom::Result(t) => {
                        link_sym(&steps[t]).map(|sym| Returned::Result(sym.to_string()))
                    }
                    TypeFrom::Word(_) | TypeFrom::Named(_) => None,
                };
                if let Some(what) = what {
                    returned.push((index, what));
                }
            }
        }
        // (Its output's variable, ex: "|job|, a <a>job</a>": declared there,
        // if its steps don't, with its type.)
        if let Some(io) = &io
            && let Some((name, start)) = &io.output_var
        {
            if let Some(output) = &io.output {
                declare_type(&mut typed[index], name, output.clone());
            }
            declared[index]
                .entry(name.clone())
                .or_insert_with(|| HashSet::from([*start]));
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
    // (Each occurrence's symbol, by where it starts.)
    let mut sym_at: HashMap<usize, String> = HashMap::new();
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
            && let Some(Some(typed)) = typed[algorithm].get(&name)
        {
            out.types.insert(sym.clone(), typed.clone());
        }
        for (range, def) in uses {
            sym_at.insert(range.start, sym.clone());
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
    resolve_types(
        &mut out, algorithms, &sym_at, &aliases, &results, &returned, &accesses, known,
    );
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
    let vars = algorithm_vars(src, bikeshed, &algorithms, &[], &KnownTypes::default());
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
            let structured =
                (record.def && structured_done.insert(record.sym.as_str())).then(|| {
                    let mut fields = structured_fields(record, param, var_type, &algorithm.sym);
                    // (A type only its fields' owners' says so.)
                    if vars.inferred.contains(&record.sym) {
                        fields.insert("typeinferred".into(), true.into());
                    }
                    fields
                });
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

/// The types of the variables declared as other specs' algorithms' results
/// (see `AlgorithmVars::result_calls`), in an analysis file's lines
/// (`existing`): each of the variables' (`types`, by their symbols)
/// structured record gets its type (`type`, `typesym`, without
/// `typeinferred`), as its algorithm's own steps would have given it.  The
/// lines, and how many records changed.
pub fn result_types(existing: &str, types: &HashMap<String, VarType>) -> (String, usize) {
    let mut changed = 0;
    let mut out = String::with_capacity(existing.len() + types.len() * 64);
    for line in existing.lines() {
        let amended = (line.contains("\"structured\"") && line.contains("SPECVAR_"))
            .then(|| serde_json::from_str::<serde_json::Value>(line).ok())
            .flatten()
            .and_then(|mut value| {
                let (type_pretty, type_sym) = types.get(value["sym"].as_str()?)?;
                let object = value.as_object_mut()?;
                object.insert("type".into(), type_pretty.clone().into());
                match type_sym {
                    Some(type_sym) => object.insert("typesym".into(), type_sym.clone().into()),
                    None => object.remove("typesym"),
                };
                object.remove("typeinferred");
                serde_json::to_string(&value).ok()
            });
        match amended {
            Some(json) => {
                changed += 1;
                out.push_str(&json);
            }
            None => out.push_str(line),
        }
        out.push('\n');
    }
    (out, changed)
}

/// What the `algorithms` return (see `AlgorithmVars::returns`), by their
/// symbols, for their structured records' `returns`: its type (`type`) and
/// its type's symbol (`typesym`), as a parameter's, for `return-type-sym:`;
/// and whether it's only as its steps return (`inferred`).
pub fn signature_returns(
    vars: &AlgorithmVars,
    algorithms: &[(Range<usize>, InContext)],
) -> HashMap<String, serde_json::Value> {
    vars.returns
        .iter()
        .map(|(&index, (type_pretty, type_sym))| {
            let mut value = serde_json::json!({ "type": type_pretty });
            if let Some(type_sym) = type_sym {
                value["typesym"] = type_sym.clone().into();
            }
            // (As its steps return, its output not saying.)
            if vars.inferred_returns.contains(&index) {
                value["inferred"] = true.into();
            }
            (algorithms[index].1.sym.clone(), value)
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
            &KnownTypes::default(),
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
            &KnownTypes::default(),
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

    /// The references in `src` (see `refs`), as `algorithm_vars` takes them.
    fn ref_slices(refs: &[(Range<usize>, String)]) -> Vec<(Range<usize>, &str)> {
        refs.iter().map(|(r, s)| (r.clone(), s.as_str())).collect()
    }

    /// The variables' types (see `AlgorithmVars::types`), by their names, in
    /// order.
    fn types_of(vars: &AlgorithmVars) -> Vec<(String, String, Option<String>)> {
        let mut types: Vec<(String, String, Option<String>)> = vars
            .types
            .iter()
            .map(|(sym, (text, type_sym))| {
                let name = sym.rsplit("@@").next().unwrap_or(sym);
                (name.to_string(), text.clone(), type_sym.clone())
            })
            .collect();
        types.sort();
        types
    }

    fn typed(name: &str, text: &str, type_sym: Option<&str>) -> (String, String, Option<String>) {
        (
            name.to_string(),
            text.to_string(),
            type_sym.map(str::to_string),
        )
    }

    /// A variable declared as "a new" something (a reference) has that
    /// type, in its structured record and its pretty name, as a parameter
    /// has its signature's; and as "an empty" or "a" something (but an
    /// operation, ex: "a [=request/clone=] of"), as another variable or a
    /// copy of one (its type), or as a field of one (the field's, see
    /// `field_types`); but not one declared otherwise, nor a parameter.
    #[test]
    fn test_typed_declarations() {
        let src = "To <dfn>gather</dfn> given |input| (a [=string=]):\n1. Let |items| be a new [=list=].\n1. Let |seen| be new [=ordered set=] whose items are strings.\n1. Let |result| be the empty string.\n1. Let |copy| be a new copy of |items|.\n1. Let |queue| be an empty [=queue=].\n1. Let |op| be a [=cache batch operation=].\n1. Let |response| be a [=new=] {{Response}} object.\n1. Let |clone| be a [=request/clone=] of |input|.\n1. Let |same| be |copy|.\n1. Let |method| be |request|'s [=request/method=].\n1. Let |current| be the [=current global object=].\n1. Let |input| be a new [=list=].\n1. Let |url| be a copy of |input|'s [=list/first item=].\n1. Append |input| to |items|.\n";
        let refs = refs(src);
        let refs = ref_slices(&refs);
        let algorithms = [(0..src.len(), context("SPEC_x_gather", "gather"))];
        let known = KnownTypes {
            fields: HashMap::from([(
                "SPEC_x_method".to_string(),
                ("byte sequence".to_string(), Some("SPEC_x_byte".to_string())),
            )]),
            ..KnownTypes::default()
        };
        let vars = algorithm_vars(src, true, &algorithms, &refs, &known);
        assert_eq!(
            types_of(&vars),
            vec![
                typed("clone", "string", Some("SPEC_x_string")),
                typed("copy", "list", Some("SPEC_x_list")),
                typed("items", "list", Some("SPEC_x_list")),
                typed("method", "byte sequence", Some("SPEC_x_byte")),
                typed(
                    "op",
                    "cache batch operation",
                    Some("SPEC_x_cache batch operation")
                ),
                typed("queue", "queue", Some("SPEC_x_queue")),
                typed("response", "Response", Some("SPEC_x_Response")),
                typed("same", "list", Some("SPEC_x_list")),
                typed("seen", "ordered set", Some("SPEC_x_ordered set")),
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
        let result = pendings
            .iter()
            .find(|p| p.sym == "SPECVAR_x_gather@@result" && p.def)
            .unwrap();
        assert_eq!(result.pretty, "x gather/result");
        assert!(!result.structured.as_ref().unwrap().contains_key("type"));
    }

    /// The Service Workers spec's signatures: an algorithm's "Input" and
    /// "Output" definition lists, its parameters and what it returns, which
    /// types what its callers declare as its result.
    #[test]
    fn test_io_lists() {
        let src = "<section algorithm>\n<h3><dfn>Create Job</dfn></h3>\n\n  : Input\n  :: |jobType|, a <a>job type</a>\n  :: |promise|, a <a>promise</a> or null\n  :: jobQueue, a [=job queue=]\n  :: |force|, an optional boolean, false by default\n  :: |options|, a {{CacheQueryOptions}} object, optional\n  : Output\n  :: |job|, a <a>job</a>\n\n  1. Let |job| be a new <a>job</a>.\n  1. Return |job|.\n</section>\n<section algorithm>\n<h3><dfn>Schedule Job</dfn></h3>\n\n  : Input\n  :: |url|, a [=/URL=]\n  : Output\n  :: none\n\n  1. Let |job| be the result of running [=Create Job=] with *register*, null, |queue|, false.\n  1. Let |other| be |job|.\n</section>\n";
        let second = src.find("<section algorithm>\n<h3><dfn>Schedule").unwrap();
        let refs = refs(src);
        let refs = ref_slices(&refs);
        let algorithms = [
            (0..second, context("SPEC_x_Create Job", "Create Job")),
            (
                second..src.len(),
                context("SPEC_x_Schedule Job", "Schedule Job"),
            ),
        ];
        let vars = algorithm_vars(src, true, &algorithms, &refs, &KnownTypes::default());
        let params: Vec<(&str, &str, Option<&str>, bool, Option<&str>)> = vars.signatures[&0]
            .params
            .iter()
            .map(|p| {
                (
                    p.name.as_str(),
                    p.type_pretty.as_str(),
                    p.type_sym.as_deref(),
                    p.optional,
                    p.default.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            params,
            vec![
                ("jobType", "job type", Some("SPEC_x_job type"), false, None),
                (
                    "promise",
                    "promise or null",
                    Some("SPEC_x_promise"),
                    false,
                    None
                ),
                (
                    "jobQueue",
                    "job queue",
                    Some("SPEC_x_job queue"),
                    false,
                    None
                ),
                ("force", "boolean", None, true, Some("false")),
                (
                    "options",
                    "CacheQueryOptions object",
                    Some("SPEC_x_CacheQueryOptions"),
                    true,
                    None
                ),
            ]
        );
        assert_eq!(vars.signatures[&1].params.len(), 1);
        assert_eq!(
            vars.returns.get(&0),
            Some(&("job".to_string(), Some("SPEC_x_job".to_string())))
        );
        assert_eq!(vars.returns.get(&1), None);
        let returns = signature_returns(&vars, &algorithms);
        assert_eq!(returns["SPEC_x_Create Job"]["typesym"], "SPEC_x_job");
        // (Create Job's job, its steps declare; Schedule Job's, the result of
        // running Create Job, and other, as job.)
        assert_eq!(
            types_of(&vars),
            vec![
                typed("job", "job", Some("SPEC_x_job")),
                typed("job", "job", Some("SPEC_x_job")),
                typed("other", "job", Some("SPEC_x_job")),
            ]
        );
        let job_defs: Vec<(usize, bool)> = vars
            .records
            .iter()
            .filter(|r| r.name == "job")
            .map(|r| (r.algorithm, r.def))
            .collect();
        assert_eq!(
            job_defs,
            vec![(0, false), (0, true), (0, false), (1, true), (1, false)]
        );
        // (Its callers' arguments, after "with".)
        let call = vars
            .calls
            .iter()
            .find(|c| c.callee == "SPEC_x_Create Job")
            .unwrap();
        let atoms: Vec<CallAtomKind> = call.atoms.iter().map(|(a, _)| a.clone()).collect();
        let matched: Vec<usize> = match_call(&vars.signatures[&0].params, &atoms)
            .into_iter()
            .map(|(p, _)| p)
            .collect();
        assert_eq!(matched, vec![1, 2, 3]);
    }

    /// Signatures in intros which aren't right before their steps: a note
    /// between them, or an algorithm of one sentence.
    #[test]
    fn test_intro_forms() {
        let summary = |params: Vec<Param>| -> Vec<(String, String)> {
            params
                .into_iter()
                .map(|p| (p.name, p.type_pretty))
                .collect()
        };
        let pairs = |list: &[(&str, &str)]| -> Vec<(String, String)> {
            list.iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect()
        };
        let noted = "<div algorithm>\n<p>To <dfn>reserve quota</dfn> for <var>container</var> (a <a>navigable container</a>) given <var>origin</var> (an <a for=/>origin</a>):\n\n<p class=note>This is called on navigation, when the source document of the navigation is the parent document.\n\n<ol>\n <li><p>Let <var>x</var> be <var>origin</var>.\n</ol>\n</div>\n";
        assert_eq!(
            summary(signature(noted, false)),
            pairs(&[("container", "navigable container"), ("origin", "origin")])
        );
        let sentence = "<div algorithm>\n<p>To <dfn export for=\"fetch controller\">terminate</dfn> <var>controller</var> (a\n<a for=/>fetch controller</a>), set <var>controller</var>'s <a for=\"fetch controller\">state</a> to\n\"<code>terminated</code>\".\n</div>\n";
        assert_eq!(
            summary(signature(sentence, false)),
            pairs(&[("controller", "fetch controller")])
        );
        let older = "<div algorithm>\n<p>To <dfn>normalize</dfn> a <a>byte sequence</a> <var>potentialValue</var>, remove any leading and trailing <a>HTTP whitespace bytes</a> from <var>potentialValue</var>.\n</div>\n";
        assert_eq!(
            summary(signature(older, false)),
            pairs(&[("potentialValue", "byte sequence")])
        );
        // (But not a sentence which isn't an algorithm's.)
        let prose =
            "<div algorithm>\n<p>A <dfn>fetch controller</dfn> has a <var>state</var>.\n</div>\n";
        assert!(signature(prose, false).is_empty());
        // (Parameters before the definition: a predicate's, and an
        // algorithm's.)
        let predicate = "<div algorithm>\n<p>A <a for=/>header list</a> <var>list</var>\n<dfn export for=\"header list\">contains</dfn> a\n<a for=/>header name</a> <var>name</var> if <var>list</var> <a for=list>contains</a> a\n<a for=/>header</a> whose <a for=header>name</a> is <var>name</var>.\n</div>\n";
        assert_eq!(
            summary(signature(predicate, false)),
            pairs(&[("list", "header list"), ("name", "header name")])
        );
        let offline = "<div algorithm>\n<p>To check if the <a>environment settings object</a> <var>environment</var>\n<dfn export>is offline</dfn>:\n\n<ul>\n <li><p>Return <var>environment</var>.\n</ul>\n</div>\n";
        assert_eq!(
            summary(signature(offline, false)),
            pairs(&[("environment", "environment settings object")])
        );
        let blocked = "<div algorithm>\n<p>To determine whether fetching <var>request</var> (a <a for=/>request</a>)\n<dfn export>should be blocked due to a bad port</dfn>:\n\n<ol>\n <li><p>Let <var>url</var> be <var>request</var>'s URL.\n</ol>\n</div>\n";
        assert_eq!(
            summary(signature(blocked, false)),
            pairs(&[("request", "request")])
        );
        // ("let" ends a signature, its algorithm's description begun.)
        let requirements = "<div algorithm>\n<p>To <dfn>record connection timing info</dfn> given <var>connection</var> (a\n<a for=/>connection</a>), let <var>timingInfo</var> be <var>connection</var>'s\n<a for=connection>timing info</a> and observe these requirements:\n\n<ul>\n <li><p>Do it.\n</ul>\n</div>\n";
        assert_eq!(
            summary(signature(requirements, false)),
            pairs(&[("connection", "connection")])
        );
    }

    /// Variables steps declare besides "Let": "For each" (a reference,
    /// typed, of tuples), local steps' parameters, tasks, and promises'
    /// values; and `<var ignore>`, which isn't a variable.
    #[test]
    fn test_step_declarations() {
        let src = "To <dfn>run</dfn> given |map| (an [=ordered map=]):\n1. [=list/For each=] |item| of |map|:\n    1. Append |item|.\n1. For each [=/service worker client=] |client| of |map|:\n    1. Do it.\n1. [=map/For each=] (|key|, <var ignore>scope</var>) → |value| of |map|, do it.\n1. Let « |a|, |b| » be the result of [=teeing=] |map|.\n1. Let |processBody| given |bytes| (a [=byte sequence=]) be these steps:\n    1. Do it with |bytes|.\n1. [=fetch=] |map| with processResponse set to the following steps given a [=/response=] |response|:\n    1. Do it with |response|.\n1. [=Queue a task=] |task| to run these steps.\n1. [=Upon fulfillment=] of |p| with |v|, do it.\n1. React to |p| with a fulfillment handler that, when called with argument |r|, does it.\n1. For each string |s| of |map|, do it.\n1. Let |identity| be an algorithm which, given |chunk|, enqueues |chunk|.\n1. To [=perform the fetch hook=] given |request|, run the following steps:\n    1. Fetch |request|.\n1. Let |readRequest| be the following [=read request=]:\n    : [=read request/chunk steps=], given |piece|\n    :: 1. Let |continueAlgorithm| be null.\n";
        let refs = refs(src);
        let refs = ref_slices(&refs);
        let algorithms = [(0..src.len(), context("SPEC_x_run", "run"))];
        let vars = algorithm_vars(src, true, &algorithms, &refs, &KnownTypes::default());
        let undeclared: HashSet<&str> = vars
            .records
            .iter()
            .filter(|r| !r.declared)
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(undeclared, HashSet::from(["p"]));
        assert!(!vars.records.iter().any(|r| r.name == "scope"));
        let defs: Vec<&str> = vars
            .records
            .iter()
            .filter(|r| r.def)
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(
            defs,
            vec![
                "map",
                "item",
                "client",
                "key",
                "value",
                "a",
                "b",
                "processBody",
                "bytes",
                "response",
                "task",
                "p",
                "v",
                "r",
                "s",
                "identity",
                "chunk",
                "request",
                "readRequest",
                "piece",
                "continueAlgorithm"
            ]
        );
        // (A definition list's term's parameters end with it.)
        assert!(
            !vars
                .records
                .iter()
                .any(|r| r.name == "continueAlgorithm" && r.param.is_some())
        );
        assert_eq!(
            types_of(&vars),
            vec![
                typed("bytes", "byte sequence", Some("SPEC_x_byte sequence")),
                typed(
                    "client",
                    "service worker client",
                    Some("SPEC_x_service worker client")
                ),
                typed("response", "response", Some("SPEC_x_response")),
                typed("s", "string", None),
            ]
        );
    }

    /// Definitions' types, in parentheses right after them.
    #[test]
    fn test_field_types() {
        let src = "<p>A [=request=] has an associated <dfn for=request>method</dfn> (a [=byte sequence=]). And a <dfn>mode</dfn> (see below), and <dfn>flag</dfn>\n(a boolean).\n<pre class=idl>undefined <dfn>poke</dfn>([=Gadget=] g);</pre>\n";
        let def = |text: &str| -> Range<usize> {
            let start = src.find(&format!(">{}</dfn>", text)).unwrap() + 1;
            start..start + text.len()
        };
        let syms = ["method", "mode", "flag", "poke"].map(|t| format!("SPEC_x_{}", t));
        let defs: Vec<(Range<usize>, &str)> = ["method", "mode", "flag", "poke"]
            .iter()
            .zip(&syms)
            .map(|(text, sym)| (def(text), sym.as_str()))
            .collect();
        let refs = refs(src);
        let types = field_types(src, true, &defs, &ref_slices(&refs));
        let mut types: Vec<(&str, &str, Option<&str>)> = types
            .iter()
            .map(|(sym, (text, type_sym))| (sym.as_str(), text.as_str(), type_sym.as_deref()))
            .collect();
        types.sort();
        assert_eq!(
            types,
            vec![
                ("SPEC_x_flag", "boolean", None),
                (
                    "SPEC_x_method",
                    "byte sequence",
                    Some("SPEC_x_byte sequence")
                ),
            ]
        );
    }

    /// Fields' types in prose, in a "which is" clause (IndexedDB's, the HTML
    /// Standard's), up to their descriptions; but not a concept's kind, a
    /// description, or a field's value.
    #[test]
    fn test_prose_field_types() {
        let src = "<p>An [=object store=] has a <dfn for=object-store>name</dfn>, which is a [=/name=].\n<p>A [=database=] has an <dfn for=database>upgrade transaction</dfn>, which is either null or an [=/upgrade transaction=].\n<p>A [=cursor=] has a <dfn for=cursor>source</dfn>, which is an [=/index=] or an [=/object store=] from the cursor's [=cursor/source handle=].\n<p>A [=cursor=] has a <dfn for=cursor>request</dfn>, which is the [=/request=] used to open the cursor.\n<p>A [=transaction=] has a <dfn for=transaction>scope</dfn> which is a [=/set=] of [=/object stores=] that the transaction may interact with.\n<p>A [=registry=] has a <dfn for=registry>map</dfn>, which is a [=map=] of [=constructors=] to {{Registry}} objects.\n<p>The {{Window}} object has an <dfn>associated Document</dfn>, which is a {{Document}} object.\n<p>A [=parser=] has a <dfn for=parser>set</dfn>, which is a [=list=] of <code>script</code> elements.\n<p>A [=list=] has a <dfn for=list>count</dfn>, which is the [=list/size=] of its [=list/items=].\n<p>A <dfn>job</dfn>, which is a [=struct=].\n<p>A [=thing=] has a <dfn for=thing>hint</dfn>, which is a hint to the user agent.\n";
        let names = [
            "name",
            "upgrade transaction",
            "source",
            "request",
            "scope",
            "map",
            "associated Document",
            "set",
            "count",
            "job",
            "hint",
        ];
        let syms = names.map(|t| format!("SPEC_x_{}", t));
        let defs: Vec<(Range<usize>, &str, bool)> = names
            .iter()
            .zip(&syms)
            .map(|(text, sym)| {
                let start = src.find(&format!(">{}</dfn>", text)).unwrap() + 1;
                let has_for = src[src[..start].rfind("<dfn").unwrap()..start].contains("for=");
                (start..start + text.len(), sym.as_str(), has_for)
            })
            .collect();
        let refs = refs(src);
        let types = prose_field_types(src, true, &defs, &ref_slices(&refs));
        let mut types: Vec<(&str, &str, Option<&str>)> = types
            .iter()
            .map(|(sym, (text, type_sym))| (sym.as_str(), text.as_str(), type_sym.as_deref()))
            .collect();
        types.sort();
        assert_eq!(
            types,
            vec![
                (
                    "SPEC_x_associated Document",
                    "Document object",
                    Some("SPEC_x_Document")
                ),
                (
                    "SPEC_x_map",
                    "map of constructors to Registry objects",
                    Some("SPEC_x_map")
                ),
                ("SPEC_x_name", "name", Some("SPEC_x_name")),
                ("SPEC_x_request", "request", Some("SPEC_x_request")),
                ("SPEC_x_scope", "set of object stores", Some("SPEC_x_set")),
                ("SPEC_x_set", "list of script elements", Some("SPEC_x_list")),
                (
                    "SPEC_x_source",
                    "index or an object store",
                    Some("SPEC_x_index")
                ),
                (
                    "SPEC_x_upgrade transaction",
                    "null or an upgrade transaction",
                    Some("SPEC_x_upgrade transaction")
                ),
            ]
        );
    }

    /// IDL arguments' types, from their blocks, and an IDL member's steps'
    /// arguments with them.
    #[test]
    fn test_idl_arguments() {
        let src = "<pre class=idl>\ninterface Clients {\n  [NewObject] Promise&lt;FrozenArray&lt;Client&gt;&gt; matchAll(optional ClientQueryOptions options = {});\n  undefined postMessage(any message, sequence&lt;object&gt; transfer);\n  undefined f([EnforceRange] unsigned long long n);\n};\n</pre>\n";
        let at = |text: &str| -> Range<usize> {
            let start = src.find(text).unwrap();
            start..start + text.len()
        };
        let idl_refs: Vec<(Range<usize>, String, String)> =
            ["ClientQueryOptions", "any", "sequence", "object"]
                .iter()
                .map(|text| (at(text), text.to_string(), format!("SPEC_webidl_{}", text)))
                .collect();
        let arg = |name: &str| {
            let range = at(&format!(" {}", name));
            idl_argument(src, name, range.start + 1..range.end, &idl_refs).unwrap()
        };
        let options = arg("options");
        assert_eq!(
            (
                options.type_pretty.as_str(),
                options.type_sym.as_deref(),
                options.optional,
                options.default.as_deref()
            ),
            (
                "ClientQueryOptions",
                Some("SPEC_webidl_ClientQueryOptions"),
                true,
                Some("{}")
            )
        );
        let transfer = arg("transfer");
        assert_eq!(
            (transfer.type_pretty.as_str(), transfer.type_sym.as_deref()),
            ("sequence<object>", Some("SPEC_webidl_object"))
        );
        assert_eq!(arg("message").type_pretty, "any");
        assert_eq!(arg("n").type_pretty, "unsigned long long");

        let steps = "<p>The <dfn method for=Clients>matchAll(<var>options</var>)</dfn> method steps are:\n<ol><li><p>Let <var>x</var> be <var>options</var>.</ol>\n";
        let known = KnownTypes {
            member_args: HashMap::from([("SPEC_x_matchall".to_string(), vec![options])]),
            ..KnownTypes::default()
        };
        let algorithms = [(
            0..steps.len(),
            context("SPEC_x_matchall", "matchAll(options)"),
        )];
        let vars = algorithm_vars(steps, false, &algorithms, &[], &known);
        let param = &vars.signatures[&0].params[0];
        assert_eq!(
            (param.name.as_str(), param.type_pretty.as_str()),
            ("options", "ClientQueryOptions")
        );
        assert_eq!(
            types_of(&vars),
            vec![typed(
                "x",
                "ClientQueryOptions",
                Some("SPEC_webidl_ClientQueryOptions")
            )]
        );
        // (An IDL member's steps named otherwise, ex: the Service Workers
        // spec's `<section algorithm="cache-match">`, with a note mentioning
        // its argument before them: the IDL's arguments.)
        let section = "<section algorithm=\"cache-match\">\n<h4 id=\"cache-matchall\">{{Clients/matchAll(options)}}</h4>\n\nNote: Developers can set the argument |options| to filter.\n\nThe <dfn method for=Clients><code>matchAll(|options|)</code></dfn> method steps are:\n\n  1. Let |x| be |options|.\n</section>\n";
        let algorithms = [(0..section.len(), context("SPEC_x_matchall", "cache-match"))];
        let vars = algorithm_vars(section, true, &algorithms, &[], &known);
        let param = &vars.signatures[&0].params[0];
        assert_eq!(
            (param.name.as_str(), param.type_pretty.as_str()),
            ("options", "ClientQueryOptions")
        );
        assert_eq!(vars.undeclared, 0);
    }

    /// Variables' and parameters' types by their fields' owners, if they
    /// agree, but not by namespaces' (the DOM's "tree"), nor by operations'
    /// ("the [=string/concatenate|concatenation=] of |set|").
    #[test]
    fn test_field_owner_types() {
        let src = "To <dfn>compare</dfn> |a| and |b|:\n1. Let |ta| be the [=key/type=] of |a|.\n1. If |a|'s [=key/value=] is |b|'s [=key/value=], return.\n1. Let |copy| be null.\n1. Set |copy|'s [=Document/URL=] to |a|.\n1. Set |copy|'s [=Element/id=] to |b|.\n1. If |node|'s [=tree/parent=] is null, return.\n1. Let |s| be the [=string/concatenate|concatenation=] of |set|.\n1. Set |copy|'s [=Document/origin=] to |b|.\n1. Let |window| be null.\n1. Let |o| be the [=Document/origin=] of |window|'s [=Window/associated Document=].\n";
        let refs = refs(src);
        let refs = ref_slices(&refs);
        let owner = |text: &str| (text.to_string(), Some(format!("SPEC_x_{}", text)));
        let known = KnownTypes {
            field_owners: HashMap::from([
                ("SPEC_x_origin".to_string(), owner("Document")),
                ("SPEC_x_type".to_string(), owner("key")),
                ("SPEC_x_value".to_string(), owner("key")),
                ("SPEC_x_URL".to_string(), owner("Document")),
                ("SPEC_x_id".to_string(), owner("Element")),
                ("SPEC_x_parent".to_string(), owner("tree")),
                ("SPEC_x_concatenation".to_string(), owner("string")),
            ]),
            ..KnownTypes::default()
        };
        let algorithms = [(0..src.len(), context("SPEC_x_compare", "compare"))];
        let vars = algorithm_vars(src, true, &algorithms, &refs, &known);
        let params: Vec<(&str, &str, bool)> = vars.signatures[&0]
            .params
            .iter()
            .map(|p| (p.name.as_str(), p.type_pretty.as_str(), p.inferred))
            .collect();
        assert_eq!(params, vec![("a", "key", true), ("b", "key", true)]);
        // (copy's fields are a document's and an element's; node's, a
        // tree's; set's "the concatenation of", an operation; and window's
        // "the origin of", its associated Document's.)
        assert_eq!(types_of(&vars), vec![]);
        assert!(vars.inferred.contains("SPECVAR_x_compare@@a"));
    }

    /// What algorithms return, as their steps do, if those agree (and their
    /// callers' results), and conflicting declarations' types; and the
    /// results of other specs' algorithms, for `result_types`.
    #[test]
    fn test_inferred_returns() {
        let src = "To <dfn>make</dfn> given |x| (a [=string=]):\n1. Let |r| be a new [=record=].\n1. If |x| is empty, return failure.\n1. Return |r|.\n\nTo <dfn>use</dfn>:\n1. Let |made| be the result of running [=make=] given \"a\".\n1. Return |made|.\n\nTo <dfn>other</dfn>:\n1. Let |y| be the result of running [=elsewhere=].\n1. If |y| is null, let |z| be a new [=list=].\n1. Otherwise, let |z| be a new [=map=].\n1. If |y| is null, return a new [=list=].\n1. Return a new [=map=].\n";
        let (use_at, other_at) = (
            src.find("To <dfn>use").unwrap(),
            src.find("To <dfn>other").unwrap(),
        );
        let refs = refs(src);
        let refs = ref_slices(&refs);
        let algorithms = [
            (0..use_at, context("SPEC_x_make", "make")),
            (use_at..other_at, context("SPEC_x_use", "use")),
            (other_at..src.len(), context("SPEC_x_other", "other")),
        ];
        let vars = algorithm_vars(src, true, &algorithms, &refs, &KnownTypes::default());
        let record = ("record".to_string(), Some("SPEC_x_record".to_string()));
        assert_eq!(vars.returns.get(&0), Some(&record));
        assert_eq!(vars.returns.get(&1), Some(&record));
        assert_eq!(vars.returns.get(&2), None);
        assert!(vars.inferred_returns.contains(&0));
        assert_eq!(
            types_of(&vars),
            vec![
                typed("made", "record", Some("SPEC_x_record")),
                typed("r", "record", Some("SPEC_x_record")),
            ]
        );
        assert_eq!(
            vars.result_calls,
            vec![(
                "SPECVAR_x_other@@y".to_string(),
                "SPEC_x_elsewhere".to_string()
            )]
        );
        let exported = exported_signatures(&vars, &algorithms, "x");
        let use_sig = exported.iter().find(|s| s.sym == "SPEC_x_use").unwrap();
        assert_eq!(use_sig.returns, Some(record.clone()));
        assert!(use_sig.params.is_empty());
        let returns = signature_returns(&vars, &algorithms);
        assert_eq!(returns["SPEC_x_make"]["inferred"], true);

        // (Their records, once the other spec's algorithm's are known.)
        let lines = "{\"loc\":\"00010:5-6\",\"structured\":1,\"pretty\":\"x other/y\",\"sym\":\"SPECVAR_x_other@@y\",\"kind\":\"specVariable\",\"typeinferred\":true}\n{\"loc\":\"00010:5-6\",\"source\":1,\"syntax\":\"def\",\"pretty\":\"variable x other/y\",\"sym\":\"SPECVAR_x_other@@y\"}\n";
        let types = HashMap::from([(
            "SPECVAR_x_other@@y".to_string(),
            (
                "response".to_string(),
                Some("SPEC_fetch_response".to_string()),
            ),
        )]);
        let (amended, changed) = result_types(lines, &types);
        assert_eq!(changed, 1);
        let first: serde_json::Value =
            serde_json::from_str(amended.lines().next().unwrap()).unwrap();
        assert_eq!(first["type"], "response");
        assert_eq!(first["typesym"], "SPEC_fetch_response");
        assert!(first.get("typeinferred").is_none());
        assert_eq!(amended.lines().nth(1), lines.lines().nth(1));
    }

    /// Smaller forms: a parameter after another's description ("an
    /// |operation| to perform on a database, and an optional |request|"),
    /// ReSpec's `|x:Type|`, WebIDL's `[=a new promise=]`, and IDL operations'
    /// arguments.
    #[test]
    fn test_more_forms() {
        let src = "To <dfn>run</dfn> with the |source| object, an |operation| to perform on a database, and an optional |request:IDBRequest|:\n1. Let |p| be [=a new promise=].\n1. Let |r:Response| be |p|.\n";
        let refs = refs(src);
        let refs = ref_slices(&refs);
        let known = KnownTypes {
            terms: HashMap::from([("promise".to_string(), "SPEC_webidl_promise".to_string())]),
            ..KnownTypes::default()
        };
        let algorithms = [(0..src.len(), context("SPEC_x_run", "run"))];
        let vars = algorithm_vars(src, true, &algorithms, &refs, &known);
        let params: Vec<(&str, &str, bool)> = vars.signatures[&0]
            .params
            .iter()
            .map(|p| (p.name.as_str(), p.type_pretty.as_str(), p.optional))
            .collect();
        assert_eq!(
            params,
            vec![
                ("source", "", false),
                ("operation", "", false),
                ("request", "IDBRequest", true)
            ]
        );
        // (r's own type, `|r:Response|`, rather than p's.)
        assert_eq!(
            types_of(&vars),
            vec![
                typed("p", "promise", Some("SPEC_webidl_promise")),
                typed("r", "Response", None),
            ]
        );

        let idl = "interface PushManager {\n  Promise<PushSubscription> subscribe(optional PushSubscriptionOptionsInit options = {});\n  constructor(DOMString name);\n};\n";
        let ops = super::super::webidl_defs::idl_arguments(idl);
        let summary: Vec<(Option<&str>, &str, Vec<(&str, &str, bool)>)> = ops
            .iter()
            .map(|op| {
                (
                    op.parent.as_deref(),
                    op.name.as_str(),
                    op.args
                        .iter()
                        .map(|a| (a.name.as_str(), &idl[a.type_range.clone()], a.optional))
                        .collect(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                (
                    Some("PushManager"),
                    "subscribe",
                    vec![("options", "PushSubscriptionOptionsInit", true)]
                ),
                (
                    Some("PushManager"),
                    "constructor",
                    vec![("name", "DOMString", false)]
                ),
            ]
        );
    }

    /// Calls as the Service Workers spec writes them: "running [=X=]
    /// algorithm passing |x| as its argument", "with |a| and |b| as the
    /// arguments".
    #[test]
    fn test_match_call_sw_forms() {
        let params = |names: &[&str]| -> Vec<Param> {
            names
                .iter()
                .map(|name| Param {
                    name: name.to_string(),
                    ..Param::default()
                })
                .collect()
        };
        let w = |w: &str| CallAtomKind::Word(w.to_string());
        let v = |v: &str| CallAtomKind::Var(v.to_string());
        assert_eq!(
            match_call(
                &params(&["registration"]),
                &[
                    w("algorithm"),
                    w("passing"),
                    v("registration"),
                    w("as"),
                    w("its"),
                    w("argument")
                ]
            ),
            vec![(0, 2)]
        );
        assert_eq!(
            match_call(
                &params(&["message", "options"]),
                &[
                    w("with"),
                    v("message"),
                    w("and"),
                    v("options"),
                    w("as"),
                    w("the"),
                    w("arguments")
                ]
            ),
            vec![(0, 1), (1, 3)]
        );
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
            &KnownTypes::default(),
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
        let vars = algorithm_vars(src, true, &algorithms, &refs, &KnownTypes::default());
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
