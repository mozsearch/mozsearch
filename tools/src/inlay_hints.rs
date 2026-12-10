//! Inlay hints: what the code doesn't spell out, shown in source listings by
//! the navigation panel's "Hints" lens (see inlay-hints.js), like editors'
//! inlay hints: the types of declarations whose types are inferred (C++'s
//! `auto` and init-captures, JavaScript's and TypeScript's unannotated
//! declarations, Rust's `let` bindings and closures' parameters), from their
//! analysis records' `type` and `typesym`, and the names of the parameters
//! which calls' arguments are passed as (C++'s member calls, whose records
//! have their arguments' ranges, `argRanges`, with the callees' structured
//! records' `args`).
//!
//! Each hint has a level (1-3) of how much it says that the code doesn't, for
//! how much it distracts: the lens's "some" mode shows level 1's (types of
//! `auto` and `let` declarations, and literal arguments' parameters, ex:
//! `aForce: true`), "more" level 2's too (every argument's parameter, unless
//! the argument already says it, ex: `principal` for `aPrincipal`, and
//! parameters' types in JavaScript), and "all" every hint, with types in full;
//! a hint whose abbreviated text is long, or on a line which is already long,
//! is moved to a higher level, so that the lower levels don't push code far to
//! the right.  Types are abbreviated (`display_type`, `short_type`):
//! namespaces dropped, but `std::`, template arguments collapsed past a depth
//! (smart pointers' not counting), and lambdas' paths, with the full type in
//! the hint's title.
//!
//! output-file writes a file's hints to `inlay-hints/<path>.json`, beside its
//! listing (see `write_inlay_hints`), which the page loads when the lens is
//! on, with the data the context menu needs for the hints' type symbols
//! (`syms`), which a page's SYM_INFO may not have.

use std::collections::{BTreeMap, HashSet};

use serde::Serialize;
use serde_json::{Value, json};

use crate::file_format::analysis::{AnalysisSource, ExpansionInfo, Location, WithLocation};
use crate::file_format::jumpref::JumprefSource;

/// The version of the hints' data, which inlay-hints.js checks.
pub const INLAY_HINTS_VERSION: u32 = 1;

/// The longest abbreviated hint shown at level 1 (else at level 2, if it's
/// at most `LEVEL_2_MAX_LEN`, or else only at level 3).
const LEVEL_1_MAX_LEN: usize = 40;
const LEVEL_2_MAX_LEN: usize = 72;
/// Hints on lines longer than this (in UTF-16 units, before their hints) are
/// at least at level 2.
const LONG_LINE: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HintLang {
    Cpp,
    Js,
    Ts,
    Rust,
}

fn hint_lang(path: &str) -> Option<HintLang> {
    let ext = path.rsplit_once('.')?.1;
    Some(match ext {
        "c" | "cc" | "cpp" | "cxx" | "h" | "hh" | "hpp" | "hxx" | "m" | "mm" | "inl" | "ipp"
        | "tcc" => HintLang::Cpp,
        "js" | "jsm" | "mjs" | "cjs" | "jsx" => HintLang::Js,
        "ts" | "tsx" | "mts" | "cts" => HintLang::Ts,
        "rs" => HintLang::Rust,
        _ => return None,
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct InlayHint {
    /// The line (1-based).
    pub l: u32,
    /// The column (in UTF-16 units, 0-based) where the hint goes: after a
    /// declaration's name, before an argument.
    pub c: u32,
    /// "type" or "param".
    pub k: &'static str,
    /// The level (1-3; see the module's documentation).
    pub v: u8,
    /// The text: the abbreviated type, or the parameter's name.
    pub t: String,
    /// The full type, if it isn't `t`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub f: Option<String>,
    /// The type's symbol, if it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub s: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct InlayHints {
    pub version: u32,
    pub hints: Vec<InlayHint>,
    /// The hints' symbols' names and jumps (their jumprefs without their
    /// structured records), for the context menu; see inlay-hints.js.
    pub syms: BTreeMap<String, Value>,
}

/// A file's lines, for columns' conversions.
struct Lines<'a> {
    lines: Vec<&'a str>,
}

impl<'a> Lines<'a> {
    fn new(text: &'a str) -> Self {
        Lines {
            lines: text.split('\n').collect(),
        }
    }

    fn line(&self, lineno: u32) -> Option<&'a str> {
        self.lines
            .get((lineno as usize).checked_sub(1)?)
            .map(|line| line.strip_suffix('\r').unwrap_or(line))
    }

    /// The UTF-16 column of the byte column `col` of the line, if it's in it.
    fn utf16_col(&self, lineno: u32, col: u32) -> Option<u32> {
        let line = self.line(lineno)?;
        let prefix = line.get(..col as usize)?;
        Some(prefix.encode_utf16().count() as u32)
    }

    fn utf16_len(&self, lineno: u32) -> usize {
        self.line(lineno)
            .map_or(0, |line| line.encode_utf16().count())
    }

    /// The text from `start` through the token which starts at `end` (byte
    /// columns, as clang's ranges are: their ends are their last tokens'
    /// starts), joining lines with spaces.
    fn range_text(&self, start: (u32, u32), end: (u32, u32)) -> Option<String> {
        let last = self.line(end.0)?;
        let end_col = token_end(last, end.1 as usize)?;
        if start.0 == end.0 {
            return last.get(start.1 as usize..end_col).map(str::to_string);
        }
        let mut text = self.line(start.0)?.get(start.1 as usize..)?.to_string();
        for lineno in start.0 + 1..end.0 {
            text.push(' ');
            text.push_str(self.line(lineno)?.trim());
        }
        text.push(' ');
        text.push_str(last.get(..end_col)?.trim_start());
        Some(text)
    }
}

/// The end (a byte column) of the token which starts at `start` in `line`:
/// an identifier or number (with a string literal after it, for a prefix, ex:
/// `u"x"_ns`), a string or character literal, or else a character.
fn token_end(line: &str, start: usize) -> Option<usize> {
    let rest = line.get(start..)?;
    let mut end = rest.find(|c: char| !is_ident_char(c)).unwrap_or(rest.len());
    if let Some(quote) = rest[end..]
        .chars()
        .next()
        .filter(|c| *c == '"' || *c == '\'')
    {
        let mut escaped = false;
        let mut closed = None;
        for (i, c) in rest[end + 1..].char_indices() {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                _ if c == quote => {
                    closed = Some(end + 1 + i + 1);
                    break;
                }
                _ => {}
            }
        }
        end = closed.unwrap_or(rest.len());
        // (A user-defined literal's suffix, ex: `_ns`.)
        end += rest[end..]
            .find(|c: char| !is_ident_char(c))
            .unwrap_or(rest.len() - end);
    } else if end == 0 {
        end = rest.chars().next()?.len_utf8();
    }
    Some(start + end)
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// Whether `text` ends with the word `word`.
fn ends_with_word(text: &str, word: &str) -> bool {
    text.strip_suffix(word)
        .is_some_and(|rest| !rest.ends_with(is_ident_char))
}

/// Whether a C++ declaration whose name is preceded by `before` and followed
/// by `after` (on its line) has a type which the code doesn't spell out:
/// `auto` (with its qualifiers, ex: `const auto&`, `auto* const`), or
/// `decltype(auto)`, or a lambda's init-capture (`[self = RefPtr{this}]`).
fn cpp_type_unwritten(before: &str, after: &str) -> bool {
    let mut rest = before.trim_end();
    loop {
        let trimmed = rest.trim_end_matches(['*', '&', ' ', '\t']).trim_end();
        let trimmed = ["const", "volatile"]
            .iter()
            .find_map(|q| {
                ends_with_word(trimmed, q).then(|| trimmed[..trimmed.len() - q.len()].trim_end())
            })
            .unwrap_or(trimmed);
        if trimmed.len() == rest.len() {
            break;
        }
        rest = trimmed;
    }
    if ends_with_word(rest, "auto") {
        return true;
    }
    if let Some(inner) = rest.strip_suffix(')') {
        let inner = inner.trim_end();
        if let Some(inner) = inner.strip_suffix("auto") {
            let inner = inner.trim_end();
            if let Some(inner) = inner.strip_suffix('(') {
                if ends_with_word(inner.trim_end(), "decltype") {
                    return true;
                }
            }
        }
    }
    // An init-capture: the name right after `[` or `,` (or their `&`) of a
    // lambda's captures, which `before` hasn't closed, and before `=` or an
    // initializer.
    let after = after.trim_start();
    if !(after.starts_with('=') && !after.starts_with("==")
        || after.starts_with('{')
        || after.starts_with('('))
    {
        return false;
    }
    let prev = before.trim_end();
    let prev = prev.strip_suffix('&').unwrap_or(prev).trim_end();
    if !(prev.ends_with('[') || prev.ends_with(',')) {
        return false;
    }
    let mut depth = 0i32;
    for c in before.chars().rev() {
        match c {
            ')' | ']' | '}' => depth += 1,
            '(' | '{' if depth == 0 => return false,
            '[' if depth == 0 => return true,
            '(' | '[' | '{' => depth -= 1,
            ';' => return false,
            _ => {}
        }
    }
    false
}

/// A Rust binding's name and type from its rust-analyzer signature, ex:
/// `let mut l: LengthPercentage` (a `let`'s, which is true), or `x: u32`.
fn rust_binding_type<'a>(signature: &'a str, name: &str) -> Option<(&'a str, bool)> {
    let (rest, is_let) = match signature.strip_prefix("let ") {
        Some(rest) => (rest, true),
        None => (signature, false),
    };
    let rest = rest.strip_prefix("mut ").unwrap_or(rest);
    let rest = rest.strip_prefix("ref ").unwrap_or(rest);
    let rest = rest.strip_prefix("mut ").unwrap_or(rest);
    let ty = rest.strip_prefix(name)?.strip_prefix(": ")?;
    if ty.is_empty() || ty.contains('\n') {
        return None;
    }
    Some((ty, is_let))
}

/// A type as hints show it in full: without C++'s `class`/`struct`/`enum`/
/// `union` keywords, its lambdas as `(lambda at File.cpp:12:7)` (without
/// their paths' directories), with `*` and `&` against what they qualify
/// (`Foo*`), and `>>` closing nested templates.
pub fn display_type(full: &str) -> String {
    let mut out = String::with_capacity(full.len());
    let mut rest = full;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("(lambda at ") {
            if let Some(end) = after.find(')') {
                let location = &after[..end];
                let base = location.rsplit('/').next().unwrap_or(location);
                out.push_str("(lambda at ");
                out.push_str(base);
                out.push(')');
                rest = &after[end + 1..];
                continue;
            }
        }
        let starts_word = !out.ends_with(is_ident_char);
        if starts_word {
            if let Some(after) = ["class ", "struct ", "enum ", "union "]
                .iter()
                .find_map(|kw| rest.strip_prefix(kw))
            {
                rest = after;
                continue;
            }
        }
        let c = rest.chars().next().unwrap();
        rest = &rest[c.len_utf8()..];
        match c {
            ' ' if rest.starts_with(['*', '&']) && !out.ends_with(',') => {}
            ' ' if rest.starts_with('>') && out.ends_with('>') => {}
            // (`Foo* const`, but Rust's `&Foo`.)
            '*' | '&'
                if ["const", "volatile"].iter().any(|q| {
                    rest.starts_with(q) && !rest[q.len()..].starts_with(is_ident_char)
                }) =>
            {
                out.push(c);
                out.push(' ');
            }
            _ => out.push(c),
        }
    }
    out
}

/// Namespaces which abbreviated types keep.
const KEPT_NAMESPACES: &[&str] = &["std", "JS", "js"];

/// Template names whose arguments don't count as deeper when abbreviated
/// types collapse template arguments, so that `Result<nsCOMPtr<nsIPrincipal>,
/// nsresult>` keeps its `nsIPrincipal`.
const TRANSPARENT_TEMPLATES: &[&str] = &[
    "RefPtr",
    "nsCOMPtr",
    "UniquePtr",
    "unique_ptr",
    "shared_ptr",
    "already_AddRefed",
    "NotNull",
    "Maybe",
    "Option",
    "Box",
    "Arc",
    "Rc",
    "Promise",
];

/// A type without its namespaces (lowercase qualifiers, ex: `mozilla::dom::`,
/// but `std::`), whose classes' qualifiers it keeps (ex:
/// `ServiceWorkerManager::PendingReadyData`).
fn drop_namespaces(ty: &str) -> String {
    let mut out = String::with_capacity(ty.len());
    let mut rest = ty;
    while !rest.is_empty() {
        if !out.ends_with(is_ident_char) && !out.ends_with(':') {
            if let Some(after) = rest.strip_prefix("(anonymous namespace)::") {
                rest = after;
                continue;
            }
            let word_len = rest.find(|c: char| !is_ident_char(c)).unwrap_or(rest.len());
            let word = &rest[..word_len];
            if word_len > 0
                && rest[word_len..].starts_with("::")
                && word
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
                && !KEPT_NAMESPACES.contains(&word)
            {
                rest = &rest[word_len + 2..];
                continue;
            }
        }
        let c = rest.chars().next().unwrap();
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// `ty` with its template arguments deeper than `depth` (not counting
/// `TRANSPARENT_TEMPLATES`' levels) collapsed to `…`: at depth 0, all of
/// them (`Foo<…>`), at depth 1, their arguments' (`Foo<Bar<…>, int>`).
fn collapse_templates(ty: &str, depth: usize) -> String {
    let mut out = String::with_capacity(ty.len());
    // For each open `<`, whether it counts as a level.
    let mut stack: Vec<bool> = vec![];
    let mut levels = 0;
    let mut hidden = 0;
    let mut word_start = 0;
    for (i, c) in ty.char_indices() {
        match c {
            '<' => {
                let name = ty[word_start..i].trim();
                let name = name.rsplit("::").next().unwrap_or(name);
                let counts = !TRANSPARENT_TEMPLATES.contains(&name);
                if hidden > 0 {
                    hidden += 1;
                } else if counts && levels >= depth {
                    out.push_str("<…");
                    hidden = 1;
                } else {
                    out.push('<');
                }
                if counts {
                    levels += 1;
                }
                stack.push(counts);
                continue;
            }
            '>' => {
                if let Some(counts) = stack.pop() {
                    if counts {
                        levels -= 1;
                    }
                }
                if hidden > 0 {
                    hidden -= 1;
                    if hidden == 0 {
                        out.push('>');
                    }
                    continue;
                }
                out.push('>');
                continue;
            }
            _ => {}
        }
        if !is_ident_char(c) && c != ':' {
            word_start = i + c.len_utf8();
        }
        if hidden == 0 {
            out.push(c);
        }
    }
    out
}

/// The arguments of the template whose `<` is at `open` in `ty`, and the
/// index of its `>`.
fn template_args(ty: &str, open: usize) -> Option<(Vec<&str>, usize)> {
    let mut depth = 0;
    let mut args = vec![];
    let mut start = open + 1;
    for (i, c) in ty[open..].char_indices() {
        let i = open + i;
        match c {
            '<' | '(' => depth += 1,
            ')' => depth -= 1,
            '>' => {
                depth -= 1;
                if depth == 0 {
                    args.push(ty[start..i].trim());
                    return Some((args, i));
                }
            }
            ',' if depth == 1 => {
                args.push(ty[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    None
}

/// Type traits' and member typedefs' sugar which clang prints, replaced
/// with the types they are (see types-plan.md for a clang change instead):
/// `remove_reference_t<X>` and the like as `X`, and hashtables' entries'
/// `nsBaseHashtableET<K, D>::DataType` as `D`.
fn unwrap_sugar(ty: &str) -> String {
    const TRAITS: &[&str] = &[
        "__libcpp_remove_reference_t<",
        "remove_reference_t<",
        "remove_cv_t<",
        "remove_cvref_t<",
        "decay_t<",
    ];
    let mut ty = ty.to_string();
    loop {
        let mut changed = false;
        for name in TRAITS {
            if let Some(at) = ty.find(name) {
                let prefix_start = if ty[..at].ends_with("std::") {
                    at - 5
                } else {
                    at
                };
                if let Some((args, close)) = template_args(&ty, at + name.len() - 1) {
                    if args.len() == 1 {
                        // (Without what the trait removes: references, and
                        // for `remove_cvref_t` and `decay_t`, `const`.)
                        let mut inner = args[0].trim_end_matches(['&', ' ']);
                        if !name.contains("reference") || name.contains("cvref") {
                            inner = inner.strip_prefix("const ").unwrap_or(inner);
                        }
                        let inner = inner.to_string();
                        ty.replace_range(prefix_start..close + 1, &inner);
                        changed = true;
                    }
                }
            }
        }
        if let Some(at) = ty.find("nsBaseHashtableET<") {
            let open = at + "nsBaseHashtableET".len();
            if let Some((args, close)) = template_args(&ty, open) {
                if args.len() == 2 && ty[close + 1..].starts_with("::DataType") {
                    let inner = args[1].to_string();
                    ty.replace_range(at..close + 1 + "::DataType".len(), &inner);
                    changed = true;
                }
            }
        }
        if !changed {
            return ty;
        }
    }
}

/// A type as hints show it abbreviated (see `display_type` for its full
/// display): without namespaces, its lambdas as `lambda`, and its template
/// arguments collapsed as deep as it takes to fit `LEVEL_1_MAX_LEN`, if that
/// does.
pub fn short_type(display: &str) -> String {
    let mut ty = unwrap_sugar(&drop_namespaces(display));
    while let Some(start) = ty.find("(lambda at ") {
        let Some(len) = ty[start..].find(')') else {
            break;
        };
        ty.replace_range(start..start + len + 1, "lambda");
    }
    if ty.encode_utf16().count() <= LEVEL_1_MAX_LEN {
        return ty;
    }
    let mut last = ty.clone();
    for depth in [2, 1, 0] {
        last = collapse_templates(&ty, depth);
        if last.encode_utf16().count() <= LEVEL_1_MAX_LEN {
            break;
        }
    }
    last
}

/// Types which say nothing.
fn uninformative_type(ty: &str) -> bool {
    let ty = ty.trim();
    ty.is_empty()
        || ty == "any"
        || ty == "auto"
        || ty.contains("type-parameter-")
        || ty.contains("<dependent type>")
        || ty.starts_with("auto ")
        || ty.starts_with("typeof ")
}

/// A name without Gecko's prefixes (`aFoo`, `mFoo`, `sFoo`, `kFoo`, `gFoo`)
/// and underscores, lowercased, for comparing parameters' names with
/// arguments'.
fn bare_name(name: &str) -> String {
    let mut chars = name.chars();
    let stripped = match (chars.next(), chars.next()) {
        (Some('a' | 'm' | 's' | 'k' | 'g'), Some(second)) if second.is_ascii_uppercase() => {
            &name[1..]
        }
        _ => name,
    };
    stripped
        .chars()
        .filter(|c| *c != '_')
        .flat_map(char::to_lowercase)
        .collect()
}

/// The identifiers of an argument's text (ex: `clientInfo` and `ref` of
/// `clientInfo.ref()`).
fn identifiers(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !is_ident_char(c))
        .filter(|word| word.starts_with(|c: char| c.is_alphabetic() || c == '_'))
}

/// Whether an argument already says what its parameter is: one of its
/// identifiers is the parameter's name (ex: `principal` for `aPrincipal`,
/// `clientInfo.ref()` for `aClientInfo`), or ends or starts with it (ex:
/// `scopeKey` for `aKey`, `WorkerType::Classic` for `aType`, `aDataBytes`
/// for `aData`), ignoring prefixes and case (see `bare_name`).
fn argument_says_parameter(arg: &str, param: &str) -> bool {
    let bare_param = bare_name(param);
    let param_word = last_word(param);
    identifiers(arg).any(|ident| {
        let bare = bare_name(ident);
        bare == bare_param
            || (bare_param.len() >= 3 && (bare.ends_with(&bare_param) || bare.starts_with(&bare_param)))
            // (Ex: `registration` for `aRegistrationInfo`.)
            || (bare.len() >= 4 && bare_param.starts_with(&bare))
            // (Ex: `GetMainThreadSerialEventTarget()` for `aResponseTarget`.)
            || (param_word.len() >= 4 && last_word(ident) == param_word)
    })
}

/// The last word of a camelCase or snake_case name, lowercased (ex:
/// `target` of `aResponseTarget`), if it has several.
fn last_word(name: &str) -> String {
    let start = name
        .char_indices()
        .rev()
        .find(|(i, c)| c.is_ascii_uppercase() && *i > 0 || *c == '_')
        .map_or(0, |(i, c)| if c == '_' { i + 1 } else { i });
    if start == 0 {
        return String::new();
    }
    name[start..].to_lowercase()
}

/// Whether a comment beside an argument names its parameter, ex: `false /*
/// aForce */` or `/* aForce = */ false`.
fn comment_names_parameter(before: &str, after: &str, bare_param: &str) -> bool {
    let after = after.trim_start();
    let after = after.strip_prefix(',').unwrap_or(after).trim_start();
    let comments = [
        after
            .strip_prefix("/*")
            .and_then(|rest| rest.split_once("*/"))
            .map(|(c, _)| c),
        after.strip_prefix("//"),
        before
            .trim_end()
            .strip_suffix("*/")
            .and_then(|rest| rest.rsplit_once("/*"))
            .map(|(_, c)| c),
    ];
    comments.into_iter().flatten().any(|comment| {
        let comment = comment.trim().trim_end_matches(['=', ':']).trim();
        bare_name(comment) == bare_param
    })
}

/// Parameters' names which say little about their arguments.
const GENERIC_PARAMETERS: &[&str] = &[
    "arg",
    "args",
    "item",
    "items",
    "value",
    "val",
    "rhs",
    "lhs",
    "other",
    "elem",
    "element",
    "obj",
    "functions",
    "func",
    "fn",
    "e",
    "params",
    "aggregate",
];

/// Arguments which say what they are.
fn self_explanatory_argument(text: &str) -> bool {
    matches!(
        text.trim(),
        "__func__" | "__FILE__" | "__LINE__" | "__PRETTY_FUNCTION__" | "this"
    )
}

/// Whether an argument is a literal (ex: `true`, `nullptr`, `3`), whose
/// parameter's name says the most: 1 for those, 2 for string literals (ex:
/// `"x"_ns`), which often say something themselves.
fn literal_argument(text: &str) -> Option<u8> {
    let text = text.trim();
    let text = text.strip_prefix('-').unwrap_or(text);
    if matches!(
        text,
        "true" | "false" | "nullptr" | "NULL" | "null" | "undefined"
    ) || text.starts_with(|c: char| c.is_ascii_digit())
        || text.starts_with('\'')
    {
        return Some(1);
    }
    if text.starts_with('"')
        || ["u\"", "u8\"", "U\"", "L\"", "R\""]
            .iter()
            .any(|prefix| text.starts_with(prefix))
    {
        return Some(2);
    }
    None
}

/// The level of a hint whose text is `text`, which is `base` for short
/// texts on short lines (see the module's documentation).
fn level(base: u8, text: &str, line_len: usize) -> u8 {
    let len = text.encode_utf16().count();
    let mut level = base;
    if len > LEVEL_1_MAX_LEN || line_len > LONG_LINE {
        level = level.max(2);
    }
    if len > LEVEL_2_MAX_LEN {
        level = 3;
    }
    level
}

fn in_expansion(record: &AnalysisSource) -> bool {
    matches!(record.expansion_info, Some(ExpansionInfo::InExpansionAt(_)))
}

fn has_syntax(record: &AnalysisSource, syntax: &str) -> bool {
    record.syntax.iter().any(|s| s.as_str() == syntax)
}

/// The names of a function's parameters, from its jumpref's structured
/// record (`args`, from MozsearchIndexer.cpp's `emitStructuredFunctionInfo`).
fn parameter_names(jumprefs: &dyn JumprefSource, sym: &str) -> Option<(String, Vec<String>)> {
    let jumpref = jumprefs.lookup(sym).ok()??;
    let meta = jumpref.meta?;
    let args = meta.extra.get("args")?.as_array()?;
    let names = args
        .iter()
        .map(|arg| arg["name"].as_str().unwrap_or("").to_string())
        .collect();
    Some((jumpref.pretty.to_string(), names))
}

/// The inlay hints of the file at `path`, whose text is `text`, from its
/// analysis's source records, `local_defs` the locations of its target
/// records which are definitions (C++ locals' source records don't say
/// which are), and the tree's jumprefs (callees' parameters, and the type
/// symbols' data); None if it has none.
pub fn inlay_hints(
    path: &str,
    text: &str,
    analysis: &[WithLocation<Vec<AnalysisSource>>],
    local_defs: &HashSet<(u32, u32)>,
    jumprefs: &dyn JumprefSource,
) -> Option<InlayHints> {
    let lang = hint_lang(path)?;
    let lines = Lines::new(text);
    let mut hints: Vec<InlayHint> = vec![];
    let mut seen: HashSet<(u32, u32, &'static str)> = HashSet::new();

    for datum in analysis {
        let loc = &datum.loc;
        if loc.is_file_target() {
            continue;
        }
        for record in &datum.data {
            if in_expansion(record) {
                continue;
            }
            if let Some(hint) = type_hint(lang, &lines, loc, record, local_defs) {
                if seen.insert((hint.l, hint.c, hint.k)) {
                    hints.push(hint);
                }
            }
            if lang == HintLang::Cpp && !record.arg_ranges.is_empty() {
                for hint in parameter_hints(&lines, record, jumprefs) {
                    if seen.insert((hint.l, hint.c, hint.k)) {
                        hints.push(hint);
                    }
                }
            }
        }
    }
    if hints.is_empty() {
        return None;
    }
    hints.sort_by_key(|hint| (hint.l, hint.c));

    let mut syms = BTreeMap::new();
    for sym in hints.iter().filter_map(|hint| hint.s.as_deref()) {
        if syms.contains_key(sym) {
            continue;
        }
        if let Ok(Some(jumpref)) = jumprefs.lookup(sym) {
            syms.insert(
                sym.to_string(),
                json!({
                    "sym": jumpref.sym,
                    "pretty": jumpref.pretty,
                    "jumps": jumpref.jumps,
                }),
            );
        }
    }

    Some(InlayHints {
        version: INLAY_HINTS_VERSION,
        hints,
        syms,
    })
}

/// A declaration's type hint, if its type isn't in the code.
fn type_hint(
    lang: HintLang,
    lines: &Lines,
    loc: &Location,
    record: &AnalysisSource,
    local_defs: &HashSet<(u32, u32)>,
) -> Option<InlayHint> {
    let full = record.type_pretty.as_deref()?;
    let line = lines.line(loc.lineno)?;
    let before = line.get(..loc.col_start as usize)?;
    let after = line.get(loc.col_end as usize..)?;
    let name = line.get(loc.col_start as usize..loc.col_end as usize)?;
    let is_def = has_syntax(record, "def") || local_defs.contains(&(loc.lineno, loc.col_start));
    if !is_def {
        return None;
    }
    let written_after =
        after.trim_start().starts_with(':') && !after.trim_start().starts_with("::");

    let (ty, base) = match lang {
        HintLang::Cpp => {
            // (Locals' and parameters' records have no syntax, `""`.)
            let is_variable = has_syntax(record, "variable")
                || (record.syntax.iter().all(|s| s.is_empty())
                    && record.sym.iter().any(|s| s.starts_with("V_")));
            if !is_variable || !cpp_type_unwritten(before, after) {
                return None;
            }
            (full, 1)
        }
        HintLang::Js | HintLang::Ts => {
            if written_after {
                return None;
            }
            let base = if ["var", "let", "const", "variable"]
                .iter()
                .any(|kind| has_syntax(record, kind))
            {
                1
            } else if ["parameter", "arg"]
                .iter()
                .any(|kind| has_syntax(record, kind))
            {
                2
            } else {
                return None;
            };
            // (Functions' types are long, and their code is right there.)
            let base = if full.contains("=>") { 3 } else { base };
            (full, base)
        }
        HintLang::Rust => {
            if written_after || name == "self" {
                return None;
            }
            let (ty, is_let) = rust_binding_type(full, name)?;
            (ty, if is_let { 1 } else { 2 })
        }
    };
    if uninformative_type(ty) {
        return None;
    }
    let display = display_type(ty);
    let short = short_type(&display);
    let col = lines.utf16_col(loc.lineno, loc.col_end)?;
    Some(InlayHint {
        l: loc.lineno,
        c: col,
        k: "type",
        v: level(base, &short, lines.utf16_len(loc.lineno)),
        f: (display != short).then_some(display),
        t: short,
        s: record
            .type_sym
            .as_deref()
            .filter(|sym| !sym.is_empty())
            .map(str::to_string),
    })
}

/// The parameter-name hints of a call's arguments (`record.arg_ranges`).
fn parameter_hints(
    lines: &Lines,
    record: &AnalysisSource,
    jumprefs: &dyn JumprefSource,
) -> Vec<InlayHint> {
    let Some(callee) = record.sym.first() else {
        return vec![];
    };
    let Some((pretty, names)) = parameter_names(jumprefs, callee) else {
        return vec![];
    };
    let callee_name = pretty.rsplit("::").next().unwrap_or(&pretty);
    // (Operators' arguments include their objects, which their parameters
    // don't.)
    if callee_name.starts_with("operator") {
        return vec![];
    }
    let callee_bare = bare_name(callee_name);
    let single = record.arg_ranges.len() == 1;
    let mut hints = vec![];
    for (range, name) in record.arg_ranges.iter().zip(names.iter()) {
        if name.is_empty() {
            continue;
        }
        let start = (range.start_lineno, range.start_col);
        let end = (range.end_lineno, range.end_col);
        let Some(arg) = lines.range_text(start, end) else {
            continue;
        };
        let bare = bare_name(name);
        let before = lines
            .line(range.start_lineno)
            .and_then(|line| line.get(..range.start_col as usize))
            .unwrap_or("");
        let after = lines
            .line(range.end_lineno)
            .and_then(|line| line.get(token_end(line, range.end_col as usize)?..))
            .unwrap_or("");
        // (The argument already says it, or a comment beside it does, or
        // the callee does, ex: `SetPrincipal(p)`.)
        if argument_says_parameter(&arg, name)
            || comment_names_parameter(before, after, &bare)
            || (single && callee_bare.ends_with(&bare))
            || self_explanatory_argument(&arg)
        {
            continue;
        }
        let Some(col) = lines.utf16_col(range.start_lineno, range.start_col) else {
            continue;
        };
        let literal = literal_argument(&arg);
        let base = if bare.chars().count() <= 1 || GENERIC_PARAMETERS.contains(&bare.as_str()) {
            3
        } else if literal == Some(1) {
            1
        } else if literal == Some(2) && !single {
            2
        } else if single {
            // (A single argument's parameter is usually what the callee's
            // name says it takes.)
            3
        } else {
            2
        };
        hints.push(InlayHint {
            l: range.start_lineno,
            c: col,
            k: "param",
            v: level(base, name, lines.utf16_len(range.start_lineno)),
            t: name.clone(),
            f: None,
            s: None,
        });
    }
    hints
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_format::analysis::{SourceRange, SourceTag};
    use crate::file_format::jumpref::JumprefData;
    use ustr::ustr;

    #[test]
    fn test_cpp_type_unwritten() {
        let cases = [
            ("  auto ", " = Foo();", true),
            ("  const auto& ", " : list) {", true),
            ("  auto* const ", " = Get();", true),
            ("  if (auto ", " = Lookup()) {", true),
            ("  decltype(auto) ", " = Get();", true),
            ("  RefPtr<Foo> ", " = Get();", false),
            ("  int a, ", " = 3;", false),
            ("  Foo& ", " = bar;", false),
            ("  auto f = [", " = RefPtr{this}]() {", true),
            ("  auto f = [&", " = mFoo, self]() {", true),
            ("  auto f = [this, ", " = std::move(aFoo)]() {", true),
            ("  Call(a, ", ");", false),
            ("  autofoo ", " = 1;", false),
            // (Wrongly, but a subscript's names aren't declarations.)
            ("  int x = y[", " = 2];", true),
        ];
        for (before, after, expected) in cases {
            assert_eq!(
                cpp_type_unwritten(before, after),
                expected,
                "{before:?} NAME {after:?}"
            );
        }
    }

    #[test]
    fn test_type_abbreviations() {
        let cases = [
            (
                "class nsCOMPtr<class nsIPrincipal>",
                "nsCOMPtr<nsIPrincipal>",
                "nsCOMPtr<nsIPrincipal>",
            ),
            (
                "mozilla::Result<nsCOMPtr<nsIPrincipal>, nsresult>",
                "mozilla::Result<nsCOMPtr<nsIPrincipal>, nsresult>",
                "Result<nsCOMPtr<nsIPrincipal>, nsresult>",
            ),
            (
                "const mozilla::Maybe<mozilla::ipc::PolicyContainerArgs> &",
                "const mozilla::Maybe<mozilla::ipc::PolicyContainerArgs>&",
                "const Maybe<PolicyContainerArgs>&",
            ),
            (
                "struct mozilla::dom::ServiceWorkerManager::RegistrationDataPerPrincipal *const",
                "mozilla::dom::ServiceWorkerManager::RegistrationDataPerPrincipal* const",
                "ServiceWorkerManager::RegistrationDataPerPrincipal* const",
            ),
            (
                "mozilla::ScopeExit<class (lambda at ./../../../../checkouts/gecko/dom/serviceworkers/ServiceWorkerManager.cpp:973:7)>",
                "mozilla::ScopeExit<(lambda at ServiceWorkerManager.cpp:973:7)>",
                "ScopeExit<lambda>",
            ),
            (
                "const nsBaseHashtableET<class nsCStringHashKey, class RefPtr<class mozilla::dom::ServiceWorkerJobQueue> >::DataType &",
                "const nsBaseHashtableET<nsCStringHashKey, RefPtr<mozilla::dom::ServiceWorkerJobQueue>>::DataType&",
                "const RefPtr<ServiceWorkerJobQueue>&",
            ),
            (
                "class std::unique_ptr<struct mozilla::dom::ServiceWorkerManager::PendingReadyData> &",
                "std::unique_ptr<mozilla::dom::ServiceWorkerManager::PendingReadyData>&",
                "std::unique_ptr<ServiceWorkerManager::PendingReadyData>&",
            ),
            (
                "(anonymous namespace)::Foo",
                "(anonymous namespace)::Foo",
                "Foo",
            ),
            (
                "JS::Rooted<JSObject *>",
                "JS::Rooted<JSObject*>",
                "JS::Rooted<JSObject*>",
            ),
            (
                "std::__libcpp_remove_reference_t<NS_ConvertUTF16toUTF8 &>",
                "std::__libcpp_remove_reference_t<NS_ConvertUTF16toUTF8&>",
                "NS_ConvertUTF16toUTF8",
            ),
            (
                "std::decay_t<const nsTArray<int> &>",
                "std::decay_t<const nsTArray<int>&>",
                "nsTArray<int>",
            ),
        ];
        for (full, display, short) in cases {
            assert_eq!(display_type(full), display, "display of {full}");
            assert_eq!(short_type(&display_type(full)), short, "short of {full}");
        }
    }

    #[test]
    fn test_parameter_name_rules() {
        assert_eq!(bare_name("aPrincipal"), "principal");
        assert_eq!(bare_name("mIsForce"), "isforce");
        assert_eq!(bare_name("aspect"), "aspect");
        assert_eq!(bare_name("is_force"), "isforce");
        assert!(argument_says_parameter(
            "getter_AddRefs(principal)",
            "aPrincipal"
        ));
        assert!(argument_says_parameter("std::move(aFoo)", "aFoo"));
        assert!(argument_says_parameter("clientInfo.ref()", "aClientInfo"));
        assert!(argument_says_parameter("scopeKey", "aKey"));
        assert!(argument_says_parameter("WorkerType::Classic", "aType"));
        assert!(argument_says_parameter("Some(aDataBytes.Clone())", "aData"));
        assert!(argument_says_parameter("mScopeURL", "aScope"));
        assert!(argument_says_parameter("registration", "aRegistrationInfo"));
        assert!(argument_says_parameter(
            "GetMainThreadSerialEventTarget()",
            "aResponseTarget"
        ));
        assert!(!argument_says_parameter("attrs", "aOriginAttributes"));
        assert!(!argument_says_parameter("aCount", "num"));
        assert!(!argument_says_parameter("rv", "aRejectValue"));
        assert_eq!(last_word("aResponseTarget"), "target");
        assert_eq!(last_word("owns_weak"), "weak");
        assert_eq!(last_word("principal"), "");
        assert!(comment_names_parameter(
            "  Foo(",
            " /* allowIfInheritsPrincipal */, 0",
            "allowifinheritsprincipal"
        ));
        assert!(comment_names_parameter(
            "  Foo(/* aForce = */ ",
            ");",
            "force"
        ));
        assert!(!comment_names_parameter("  Foo(", ", 0", "force"));
        assert_eq!(literal_argument("true"), Some(1));
        assert_eq!(literal_argument("-1"), Some(1));
        assert_eq!(literal_argument("u\"x\"_ns"), Some(2));
        assert_eq!(literal_argument("aFoo"), None);
        assert_eq!(literal_argument("trueish"), None);
        assert_eq!(
            rust_binding_type("let mut l: Foo<u8>", "l"),
            Some(("Foo<u8>", true))
        );
        assert_eq!(rust_binding_type("x: &str", "x"), Some(("&str", false)));
        assert_eq!(rust_binding_type("pub fn x() -> u32", "x"), None);
    }

    struct TestJumprefs(BTreeMap<String, JumprefData>);

    impl JumprefSource for TestJumprefs {
        fn lookup(&self, sym: &str) -> crate::abstract_server::Result<Option<JumprefData>> {
            Ok(self.0.get(sym).cloned())
        }
    }

    fn source(
        syntax: &[&str],
        sym: &str,
        ty: Option<&str>,
        typesym: Option<&str>,
    ) -> AnalysisSource {
        AnalysisSource {
            source: SourceTag::Source,
            syntax: syntax.iter().map(|s| ustr(s)).collect(),
            pretty: ustr(""),
            sym: vec![ustr(sym)],
            no_crossref: syntax.is_empty(),
            nesting_range: SourceRange::default(),
            type_pretty: ty.map(ustr),
            type_sym: typesym.map(ustr),
            arg_ranges: vec![],
            expansion_info: None,
            confidence: None,
        }
    }

    fn at(
        lineno: u32,
        col_start: u32,
        col_end: u32,
        data: Vec<AnalysisSource>,
    ) -> WithLocation<Vec<AnalysisSource>> {
        WithLocation {
            loc: Location {
                lineno,
                col_start,
                col_end,
            },
            data,
        }
    }

    #[test]
    fn test_cpp_hints() {
        let text = "void F(nsIPrincipal* aPrincipal) {\n  auto result = Get(aPrincipal);\n  nsresult rv = obj->Init(true, aPrincipal, principal);\n  obj->SetName(name);\n}\n";
        let mut call = source(&["use", "function"], "_ZInit", Some("nsresult"), None);
        // (clang's ranges end at their last tokens' starts.)
        call.arg_ranges = vec![
            SourceRange {
                start_lineno: 3,
                start_col: 26,
                end_lineno: 3,
                end_col: 26,
            },
            SourceRange {
                start_lineno: 3,
                start_col: 32,
                end_lineno: 3,
                end_col: 32,
            },
            SourceRange {
                start_lineno: 3,
                start_col: 44,
                end_lineno: 3,
                end_col: 44,
            },
        ];
        let mut setter = source(&["use", "function"], "_ZSetName", Some("void"), None);
        setter.arg_ranges = vec![SourceRange {
            start_lineno: 4,
            start_col: 15,
            end_lineno: 4,
            end_col: 15,
        }];
        let analysis = vec![
            at(
                1,
                21,
                31,
                vec![source(
                    &[],
                    "V_1",
                    Some("nsIPrincipal *"),
                    Some("T_nsIPrincipal"),
                )],
            ),
            at(
                2,
                7,
                13,
                vec![source(
                    &[],
                    "V_2",
                    Some("mozilla::Result<RefPtr<mozilla::dom::Foo>, nsresult>"),
                    Some("T_mozilla::Result"),
                )],
            ),
            at(3, 11, 13, vec![source(&[], "V_3", Some("nsresult"), None)]),
            at(3, 21, 25, vec![call]),
            at(4, 7, 14, vec![setter]),
        ];
        let local_defs: HashSet<(u32, u32)> = [(1, 21), (2, 7), (3, 11)].into_iter().collect();
        let meta = |pretty: &str, args: Vec<&str>| -> JumprefData {
            serde_json::from_value(json!({
                "sym": "x",
                "pretty": pretty,
                "meta": {
                    "structured": 1,
                    "pretty": pretty,
                    "sym": "x",
                    "kind": "method",
                    "args": args.iter().map(|name| json!({"name": name, "type": "int"})).collect::<Vec<_>>(),
                },
            }))
            .unwrap()
        };
        let jumprefs = TestJumprefs(
            [
                (
                    "_ZInit".to_string(),
                    meta("Obj::Init", vec!["aForce", "aPrincipal", "aMode"]),
                ),
                ("_ZSetName".to_string(), meta("Obj::SetName", vec!["aName"])),
            ]
            .into_iter()
            .collect(),
        );
        let hints = inlay_hints("x.cpp", text, &analysis, &local_defs, &jumprefs).unwrap();
        let summary: Vec<_> = hints
            .hints
            .iter()
            .map(|h| (h.l, h.c, h.k, h.v, h.t.as_str(), h.f.as_deref()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (
                    2,
                    13,
                    "type",
                    1,
                    "Result<RefPtr<Foo>, nsresult>",
                    Some("mozilla::Result<RefPtr<mozilla::dom::Foo>, nsresult>")
                ),
                (3, 26, "param", 1, "aForce", None),
                (3, 44, "param", 2, "aMode", None),
            ]
        );
        assert_eq!(hints.hints[0].s.as_deref(), Some("T_mozilla::Result"));
    }

    #[test]
    fn test_js_and_rust_hints() {
        let text = "function f(origin, value) {\n  let principal = Get(origin);\n  const cb = () => 1;\n}\n";
        let analysis = vec![
            at(
                1,
                11,
                17,
                vec![source(&["def", "arg"], "a", Some("string"), None)],
            ),
            at(
                1,
                19,
                24,
                vec![source(&["def", "arg"], "b", Some("any"), None)],
            ),
            at(
                2,
                6,
                15,
                vec![source(&["def", "var"], "c", Some("nsIPrincipal"), None)],
            ),
            at(
                2,
                22,
                28,
                vec![source(&["use", "arg"], "a", Some("string"), None)],
            ),
            at(
                3,
                8,
                10,
                vec![source(&["def", "var"], "d", Some("() => number"), None)],
            ),
        ];
        let jumprefs = TestJumprefs(BTreeMap::new());
        let hints = inlay_hints("x.mjs", text, &analysis, &HashSet::new(), &jumprefs).unwrap();
        let summary: Vec<_> = hints
            .hints
            .iter()
            .map(|h| (h.l, h.c, h.v, h.t.as_str()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (1, 17, 2, "string"),
                (2, 15, 1, "nsIPrincipal"),
                (3, 10, 3, "() => number")
            ]
        );
        // (TypeScript's annotations are written.)
        let text = "let a: Foo = x;\nlet b = y;\n";
        let analysis = vec![
            at(
                1,
                4,
                5,
                vec![source(&["def", "var"], "a", Some("Foo"), None)],
            ),
            at(
                2,
                4,
                5,
                vec![source(&["def", "var"], "b", Some("Bar"), None)],
            ),
        ];
        let hints = inlay_hints("x.ts", text, &analysis, &HashSet::new(), &jumprefs).unwrap();
        assert_eq!(hints.hints.len(), 1);
        assert_eq!(hints.hints[0].t, "Bar");

        let text = "fn f(x: u32) {\n    let l = g(x);\n    let m: u8 = 1;\n    v.map(|y| y);\n}\n";
        let analysis = vec![
            at(1, 5, 6, vec![source(&["def"], "x", Some("x: u32"), None)]),
            at(
                2,
                8,
                9,
                vec![source(&["def"], "l", Some("let l: Length"), None)],
            ),
            at(
                3,
                8,
                9,
                vec![source(&["def"], "m", Some("let m: u8"), None)],
            ),
            at(
                4,
                11,
                12,
                vec![source(&["def"], "y", Some("y: &Foo"), None)],
            ),
        ];
        let hints = inlay_hints("x.rs", text, &analysis, &HashSet::new(), &jumprefs).unwrap();
        let summary: Vec<_> = hints
            .hints
            .iter()
            .map(|h| (h.l, h.c, h.v, h.t.as_str()))
            .collect();
        assert_eq!(summary, vec![(2, 9, 1, "Length"), (4, 12, 2, "&Foo")]);
    }

    #[test]
    fn test_token_ends() {
        let line = r#"  Foo(aPrincipal, u"x\"y"_ns, 'c', 12, bar());"#;
        let end = |start: usize| &line[start..token_end(line, start).unwrap()];
        assert_eq!(end(6), "aPrincipal");
        assert_eq!(end(18), r#"u"x\"y"_ns"#);
        assert_eq!(end(30), "'c'");
        assert_eq!(end(35), "12");
        assert_eq!(end(42), "(");
        let lines = Lines::new("  Get(a,\n      b->c(d));\n");
        assert_eq!(
            lines.range_text((1, 6), (2, 12)).as_deref(),
            Some("a, b->c(d)")
        );
    }

    #[test]
    fn test_utf16_columns_and_levels() {
        let lines = Lines::new("  // é\n  auto x = 1;\n");
        assert_eq!(lines.utf16_col(1, 5), Some(5));
        assert_eq!(lines.utf16_col(1, 7), Some(6));
        // (Inside the "é".)
        assert_eq!(lines.utf16_col(1, 6), None);
        assert_eq!(level(1, "Foo", 20), 1);
        assert_eq!(level(1, "Foo", 120), 2);
        assert_eq!(level(1, &"x".repeat(50), 20), 2);
        assert_eq!(level(1, &"x".repeat(80), 20), 3);
    }
}
