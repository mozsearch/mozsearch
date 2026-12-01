//! The structure of preprocessor conditionals in C-family source (C, C++,
//! Objective-C, and Objective-C++): which branches of which `#if`s each line
//! is in, as normalized conditions (see `ConditionalStacks`), for the
//! history's structure rows and crossref's hits, so that results can say (and
//! be faceted by) what they're conditional on.  From the text alone, so for
//! every branch, whether or not a build compiles it, and for any revision.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use super::cst_tokenizer::{default_profile_for_path, ends_in_block_comment};

/// Whether a path is C-family source (by its extension), whose conditionals
/// we know.
pub fn is_c_family(path: &str) -> bool {
    default_profile_for_path(Path::new(path))
        .is_some_and(|profile| matches!(profile.lang, "cpp" | "objc" | "objcpp"))
}

/// The stacks of preprocessor conditionals' branches that a file's lines are
/// in, outermost first, ex: `["defined(XP_WIN)", "!defined(DEBUG)"]` for a
/// line in an `#else` of an `#ifdef DEBUG` in an `#if defined(XP_WIN)`.  Not
/// a header's include guard (an `#ifndef FOO_H` first, a `#define FOO_H`
/// next, and an `#endif` ending the file).  Directives' lines are in their
/// conditionals' enclosing branches.
///
/// Branches' conditions are normalized (see `normalize_condition`): `#ifdef
/// X` is `defined(X)`, `#ifndef X` is `!defined(X)`, an `#elif`'s is its own,
/// and an `#else`'s is the negation of its conditional's other branches' (ex:
/// `!defined(DEBUG)`).
#[derive(Debug, Default)]
pub struct ConditionalStacks {
    /// Each line's start offset.
    line_starts: Vec<usize>,
    /// Each line's stack's index in `stacks`.
    line_stacks: Vec<u32>,
    /// The distinct stacks, the first of which is the empty one.
    stacks: Vec<Vec<String>>,
}

/// A directive: its lines (with continuation lines), its word (ex: "ifdef"),
/// and the rest of its text, without comments.
struct Directive {
    first_line: usize,
    last_line: usize,
    word: String,
    rest: String,
}

/// An open conditional: whether it's the include guard, its branches'
/// conditions so far, and its current branch's.
struct Frame {
    guard: bool,
    previous: Vec<String>,
    current: String,
}

impl ConditionalStacks {
    /// The stacks of `text`'s lines.
    pub fn new(text: &str) -> Self {
        let mut line_starts = vec![0];
        line_starts.extend(text.match_indices('\n').map(|(i, _)| i + 1));
        let lines: Vec<&str> = text.split('\n').collect();
        let directives = directives(&lines);
        let guards = guards(&directives, &lines);

        let mut stacks: Vec<Vec<String>> = vec![vec![]];
        let mut stack_ids: HashMap<Vec<String>, u32> = HashMap::new();
        stack_ids.insert(vec![], 0);
        let mut intern = |frames: &[Frame]| -> u32 {
            let stack: Vec<String> = frames
                .iter()
                .filter(|frame| !frame.guard)
                .map(|frame| frame.current.clone())
                .collect();
            *stack_ids.entry(stack.clone()).or_insert_with(|| {
                stacks.push(stack);
                (stacks.len() - 1) as u32
            })
        };

        let mut line_stacks = vec![0; lines.len()];
        let mut frames: Vec<Frame> = vec![];
        let mut current = 0;
        let mut next_line = 0;
        for (i, directive) in directives.iter().enumerate() {
            let is_conditional = matches!(
                directive.word.as_str(),
                "if" | "ifdef" | "ifndef" | "elif" | "elifdef" | "elifndef" | "else" | "endif"
            );
            if !is_conditional {
                continue;
            }
            for stack in &mut line_stacks[next_line..directive.first_line] {
                *stack = current;
            }
            next_line = directive.last_line + 1;
            // (A directive's lines are in its conditional's enclosing branch.)
            let enclosing = match directive.word.as_str() {
                "if" | "ifdef" | "ifndef" => current,
                _ => intern(&frames[..frames.len().saturating_sub(1)]),
            };
            for stack in &mut line_stacks[directive.first_line..next_line] {
                *stack = enclosing;
            }
            match directive.word.as_str() {
                "if" | "ifdef" | "ifndef" => frames.push(Frame {
                    guard: guards[i],
                    previous: vec![],
                    current: branch_condition(&directive.word, &directive.rest),
                }),
                "elif" | "elifdef" | "elifndef" => {
                    if let Some(frame) = frames.last_mut() {
                        let previous = std::mem::take(&mut frame.current);
                        frame.previous.push(previous);
                        frame.current = branch_condition(&directive.word, &directive.rest);
                    }
                }
                "else" => {
                    if let Some(frame) = frames.last_mut() {
                        let previous = std::mem::take(&mut frame.current);
                        frame.previous.push(previous);
                        frame.current = frame
                            .previous
                            .iter()
                            .map(|condition| negate(condition))
                            .collect::<Vec<_>>()
                            .join(" && ");
                    }
                }
                _ => {
                    frames.pop();
                }
            }
            current = intern(&frames);
        }
        for stack in &mut line_stacks[next_line.min(lines.len())..] {
            *stack = current;
        }
        ConditionalStacks {
            line_starts,
            line_stacks,
            stacks,
        }
    }

    /// Whether no line is in a conditional (but an include guard).
    pub fn is_empty(&self) -> bool {
        self.stacks.len() == 1
    }

    /// The stack of a (0-based) line.
    pub fn at_line(&self, line: usize) -> &[String] {
        self.line_stacks
            .get(line)
            .map_or(&[], |id| &self.stacks[*id as usize])
    }

    /// The distinct stacks, the first of which is the empty one.
    pub fn stacks(&self) -> &[Vec<String>] {
        &self.stacks
    }

    /// The index in `stacks` of a (0-based) line's stack.
    pub fn stack_index(&self, line: usize) -> usize {
        self.line_stacks.get(line).map_or(0, |id| *id as usize)
    }

    /// The stack of the line of an offset in the text.
    pub fn at_offset(&self, offset: usize) -> &[String] {
        let line = self.line_starts.partition_point(|start| *start <= offset);
        self.at_line(line.saturating_sub(1))
    }
}

/// The directives of a file's lines: lines starting with `#` (and their
/// continuation lines), outside of block comments.
fn directives(lines: &[&str]) -> Vec<Directive> {
    let mut directives = vec![];
    let mut in_block_comment = false;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim_start();
        if in_block_comment || !trimmed.starts_with('#') {
            in_block_comment = ends_in_block_comment(line, in_block_comment);
            i += 1;
            continue;
        }
        let first_line = i;
        let mut text = trimmed[1..].to_string();
        while text.trim_end().ends_with('\\') && i + 1 < lines.len() {
            let trimmed_end = text.trim_end();
            text.truncate(trimmed_end.len() - 1);
            text.push(' ');
            i += 1;
            text.push_str(lines[i]);
        }
        in_block_comment = ends_in_block_comment(&text, false);
        let text = strip_comments(&text);
        let text = text.trim_start();
        let word_end = text
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .unwrap_or(text.len());
        directives.push(Directive {
            first_line,
            last_line: i,
            word: text[..word_end].to_string(),
            rest: text[word_end..].trim().to_string(),
        });
        i += 1;
    }
    directives
}

/// A directive's text without its comments (`//` to the end, and `/* */`,
/// including an unclosed one to the end).
fn strip_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let line_comment = rest.find("//");
        let block_comment = rest.find("/*");
        match (line_comment, block_comment) {
            (Some(line), Some(block)) if line < block => {
                out.push_str(&rest[..line]);
                break;
            }
            (Some(line), None) => {
                out.push_str(&rest[..line]);
                break;
            }
            (_, Some(block)) => {
                out.push_str(&rest[..block]);
                out.push(' ');
                rest = match rest[block + 2..].find("*/") {
                    Some(end) => &rest[block + 2 + end + 2..],
                    None => "",
                };
            }
            (None, None) => {
                out.push_str(rest);
                break;
            }
        }
    }
    out
}

/// Which of `directives` open include guards: an `#ifndef X` (or `#if
/// !defined(X)`) with a `#define X` next and no other branches, in no
/// conditionals but other guards, and either with a valueless `#define` and
/// more than it inside (so not a default, ex: `#ifndef FOO` `#define FOO`
/// `#endif`), or ending the file.  (So also guards after `#include`s, and
/// guards of sections of headers, and of amalgamations' headers.)
fn guards(directives: &[Directive], lines: &[&str]) -> Vec<bool> {
    let is_blank = |line: &&str| {
        let line = line.trim();
        line.is_empty() || line.starts_with("//") || line.starts_with("/*") || line.starts_with('*')
    };
    let mut guards = vec![false; directives.len()];
    let mut parents = vec![None; directives.len()];
    // The open conditionals: their openers' indices, and whether they're
    // candidate guards (with the `#define` and no other branches so far).
    let mut open: Vec<(usize, bool)> = vec![];
    for (i, directive) in directives.iter().enumerate() {
        match directive.word.as_str() {
            "if" | "ifdef" | "ifndef" => {
                let condition = branch_condition(&directive.word, &directive.rest);
                let name = condition
                    .strip_prefix("!defined(")
                    .and_then(|rest| rest.strip_suffix(')'));
                let defines = name.is_some()
                    && directives.get(i + 1).is_some_and(|define| {
                        define.word == "define" && define.rest.split_whitespace().next() == name
                    });
                let in_guards = open.iter().all(|(opener, _)| guards[*opener]);
                parents[i] = open.last().map(|(opener, _)| *opener);
                open.push((i, defines && in_guards));
                // (Tentatively, for its nested conditionals; settled at its
                // `#endif`.)
                guards[i] = defines && in_guards;
            }
            "elif" | "elifdef" | "elifndef" | "else" => {
                if let Some((opener, candidate)) = open.last_mut() {
                    *candidate = false;
                    guards[*opener] = false;
                }
            }
            "endif" => {
                let Some((opener, candidate)) = open.pop() else {
                    continue;
                };
                if !candidate {
                    continue;
                }
                let define = &directives[opener + 1];
                let valueless = define.rest.split_whitespace().nth(1).is_none();
                let more = i > opener + 2
                    || !lines[define.last_line + 1..directive.first_line]
                        .iter()
                        .all(is_blank);
                let ends_file = i == directives.len() - 1
                    && lines[directive.last_line + 1..].iter().all(is_blank);
                guards[opener] = (valueless && more) || (open.is_empty() && ends_file);
            }
            _ => {}
        }
    }
    // (Unclosed conditionals aren't guards, nor are guards in conditionals
    // which turned out not to be.)
    for (opener, _) in open {
        guards[opener] = false;
    }
    for i in 0..directives.len() {
        if let Some(parent) = parents[i] {
            guards[i] &= guards[parent];
        }
    }
    guards
}

/// Whether an `#if` or `#elif` directive's condition is literally false (`0`)
/// or true (`1`), if it is (ex: `#if 0 // Disabled.` is false).
pub(crate) fn literal_condition(directive: &str) -> Option<bool> {
    let text = directive.trim_start().strip_prefix('#')?.trim_start();
    let word_end = text
        .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .unwrap_or(text.len());
    if !matches!(&text[..word_end], "if" | "elif") {
        return None;
    }
    let rest = text[word_end..].replace("\\\n", " ");
    match normalize_condition(&strip_comments(&rest)).as_str() {
        "0" | "(0)" => Some(false),
        "1" | "(1)" => Some(true),
        _ => None,
    }
}

/// The normalized condition of an `#if`'s, `#ifdef`'s, `#ifndef`'s, or
/// `#elif`'s (or C23's `#elifdef`'s and `#elifndef`'s) branch.
fn branch_condition(word: &str, rest: &str) -> String {
    let name = || rest.split_whitespace().next().unwrap_or("");
    match word {
        "ifdef" | "elifdef" => format!("defined({})", name()),
        "ifndef" | "elifndef" => format!("!defined({})", name()),
        _ => normalize_condition(rest),
    }
}

/// A condition with consistent spacing, so that the same condition is the same
/// string: whitespace runs are single spaces, there are none inside
/// parentheses or after `!`, and `defined X` is `defined(X)`.
pub fn normalize_condition(condition: &str) -> String {
    let words: Vec<&str> = condition.split_whitespace().collect();
    let mut out = words.join(" ");
    for (from, to) in [
        ("( ", "("),
        (" )", ")"),
        ("! ", "!"),
        ("defined (", "defined("),
    ] {
        while out.contains(from) {
            out = out.replace(from, to);
        }
    }
    // `defined X` -> `defined(X)`.
    let mut result = String::with_capacity(out.len());
    let mut rest = out.as_str();
    while let Some(at) = rest.find("defined ") {
        let preceded_by_word = rest[..at]
            .chars()
            .last()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        result.push_str(&rest[..at]);
        let after = &rest[at + "defined ".len()..];
        let name_end = after
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .unwrap_or(after.len());
        if preceded_by_word || name_end == 0 {
            result.push_str("defined ");
            rest = after;
        } else {
            result.push_str(&format!("defined({})", &after[..name_end]));
            rest = &after[name_end..];
        }
    }
    result.push_str(rest);
    result
}

/// A stack's conditions as one condition, ex: `defined(XP_WIN) && (A || B)`
/// for `["defined(XP_WIN)", "A || B"]`.
pub fn joined_condition(stack: &[String]) -> String {
    if stack.len() == 1 {
        return stack[0].clone();
    }
    stack
        .iter()
        .map(|condition| {
            if has_top_level_or(condition) {
                format!("({})", condition)
            } else {
                condition.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" && ")
}

/// Whether a condition has a `||` (or `?:`) outside of parentheses, so that
/// it needs them to be `&&`ed.
fn has_top_level_or(condition: &str) -> bool {
    let mut depth = 0;
    let bytes = condition.as_bytes();
    for (i, byte) in bytes.iter().enumerate() {
        match byte {
            b'(' => depth += 1,
            b')' => depth -= 1,
            b'?' if depth == 0 => return true,
            b'|' if depth == 0 && bytes.get(i + 1) == Some(&b'|') => return true,
            _ => {}
        }
    }
    false
}

/// The negation of a normalized condition, simplified for `defined(...)`s,
/// names, and `0` and `1`.
fn negate(condition: &str) -> String {
    let is_defined = |text: &str| {
        text.strip_prefix("defined(")
            .and_then(|rest| rest.strip_suffix(')'))
            .is_some_and(is_identifier)
    };
    if let Some(positive) = condition.strip_prefix('!')
        && (is_defined(positive) || is_identifier(positive))
    {
        return positive.to_string();
    }
    match condition {
        "0" => "1".to_string(),
        "1" => "0".to_string(),
        _ if is_defined(condition) || is_identifier(condition) => format!("!{}", condition),
        _ => format!("!({})", condition),
    }
}

fn is_identifier(text: &str) -> bool {
    !text.is_empty()
        && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !text.starts_with(|c: char| c.is_ascii_digit())
}

/// What a query assumes of macros, for its results' lines' preprocessor
/// conditionals (see `ConditionalStacks`; the query language's `ifdef:` and
/// `ifndef:`): which it assumes are defined, and which aren't (ex:
/// `ifndef:DEBUG`, for what a release build compiles).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PpAssumptions {
    pub defined: HashSet<String>,
    pub undefined: HashSet<String>,
}

impl PpAssumptions {
    /// The assumptions of `ifdef` and `ifndef` lists of macros (each
    /// comma-separated, ex: `DEBUG,MOZ_DEBUG`), if they name any.
    pub fn from_lists(ifdef: Option<&str>, ifndef: Option<&str>) -> Option<Self> {
        let names = |list: Option<&str>| -> HashSet<String> {
            list.unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string)
                .collect()
        };
        let assumptions = PpAssumptions {
            defined: names(ifdef),
            undefined: names(ifndef),
        };
        (!assumptions.defined.is_empty() || !assumptions.undefined.is_empty())
            .then_some(assumptions)
    }

    /// Whether a line in the branches of `stack` (its conditions, outermost
    /// first) can't be compiled, as one of its conditions can't hold under
    /// the assumptions (ex: `defined(DEBUG)`, or `DEBUG`, a macro's value,
    /// with `DEBUG` undefined); a condition they don't decide (ex: of other
    /// macros, or a comparison of a macro assumed defined) doesn't.
    pub fn excludes(&self, stack: &[String]) -> bool {
        stack
            .iter()
            .any(|condition| self.holds(condition) == Some(false))
    }

    /// Whether a normalized condition (see `normalize_condition`) holds under
    /// the assumptions: true or false, or None if they don't decide it (or
    /// it isn't one this understands).
    pub fn holds(&self, condition: &str) -> Option<bool> {
        let tokens = pp_tokens(condition)?;
        let mut parser = PpParser {
            tokens: &tokens,
            at: 0,
            assumptions: self,
        };
        let value = parser.or()?;
        // (All of it, or it isn't understood.)
        (parser.at == tokens.len()).then_some(value)?
    }
}

impl PpAssumptions {
    /// Whether a result inside macros' expansions whose conditions are
    /// `expansions` (see `PpExpansions`) can't be compiled: each expansion
    /// (each platform's) has a macro whose definition is in a branch that
    /// can't be (ex: a function MOZ_ASSERT calls in debug builds, whose
    /// MOZ_ASSERT is in an `#ifdef DEBUG`, with `DEBUG` undefined, but not
    /// one MOZ_RELEASE_ASSERT calls).  (Where a definition's other branch
    /// leads, which no indexed build compiled, isn't known.)
    pub fn excludes_expansions(&self, expansions: &[Vec<String>]) -> bool {
        !expansions.is_empty()
            && expansions
                .iter()
                .all(|conditions| self.excludes(conditions))
    }
}

/// The conditions of the macro expansions that C-family results are inside
/// (see `SearchResult::ppx`), by their keys (see `pp_expansions_key`): for
/// each of a result's expansions (each platform's, of the macros expanded),
/// the conditions of the branches its macros' definitions are in (see
/// `ConditionalStacks`), sorted.  Crossref writes a tree's, as
/// `pp-expansions.json`.
pub type PpExpansions = HashMap<String, Vec<Vec<String>>>;

/// The key of a result's expansions' conditions (see `PpExpansions`), which
/// are sorted and distinct: a hash of them (64-bit FNV-1a, in hex), so that
/// equal conditions have equal keys wherever crossref saw them (ex: a try
/// push's results', whose keys the tree's table may not have; see
/// `SearchResult::ppx`).
pub fn pp_expansions_key(expansions: &[Vec<String>]) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for expansion in expansions {
        for condition in expansion {
            for byte in condition.bytes().chain([b'\n']) {
                hash ^= byte as u64;
                hash = hash.wrapping_mul(0x100000001b3);
            }
        }
        // (A separator no condition has.)
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{:016x}", hash)
}

/// A token of a preprocessor condition (see `PpAssumptions::holds`).
#[derive(Clone, Debug, PartialEq)]
enum PpToken {
    Ident(String),
    Number(i64),
    Not,
    And,
    Or,
    Open,
    Close,
    /// Another operator (ex: `==`, `+`), whose expressions aren't decided.
    Op,
}

/// A condition's tokens, if it's made of what they are.
fn pp_tokens(condition: &str) -> Option<Vec<PpToken>> {
    let chars: Vec<char> = condition.chars().collect();
    let mut tokens = vec![];
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c.is_whitespace() {
            i += 1;
        } else if c.is_ascii_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            tokens.push(PpToken::Ident(chars[start..i].iter().collect()));
        } else if c.is_ascii_digit() {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '\'') {
                i += 1;
            }
            let text: String = chars[start..i].iter().filter(|c| **c != '\'').collect();
            let digits = text.trim_end_matches(|c: char| matches!(c, 'u' | 'U' | 'l' | 'L'));
            let value = match digits
                .strip_prefix("0x")
                .or_else(|| digits.strip_prefix("0X"))
            {
                Some(hex) => i64::from_str_radix(hex, 16).ok(),
                None => digits.parse::<i64>().ok(),
            };
            match value {
                Some(value) => tokens.push(PpToken::Number(value)),
                None => tokens.push(PpToken::Op),
            }
        } else if (c == '&' && next == Some('&')) || (c == '|' && next == Some('|')) {
            tokens.push(match c {
                '&' => PpToken::And,
                _ => PpToken::Or,
            });
            i += 2;
        } else if c == '!' && next != Some('=') {
            tokens.push(PpToken::Not);
            i += 1;
        } else if c == '(' {
            tokens.push(PpToken::Open);
            i += 1;
        } else if c == ')' {
            tokens.push(PpToken::Close);
            i += 1;
        } else if "=!<>+-*/%&|^?:~".contains(c) {
            // (Two-character operators are one.)
            i += match (c, next) {
                ('=' | '!' | '<' | '>', Some('=')) | ('<', Some('<')) | ('>', Some('>')) => 2,
                _ => 1,
            };
            tokens.push(PpToken::Op);
        } else {
            return None;
        }
    }
    Some(tokens)
}

/// A recursive-descent parser of a condition's tokens, whose values are
/// three-valued (`Some(true)`, `Some(false)`, or `None`, undecided), wrapped
/// once more for whether it parsed (`None`, it didn't).
struct PpParser<'a> {
    tokens: &'a [PpToken],
    at: usize,
    assumptions: &'a PpAssumptions,
}

impl PpParser<'_> {
    fn peek(&self) -> Option<&PpToken> {
        self.tokens.get(self.at)
    }

    fn or(&mut self) -> Option<Option<bool>> {
        let mut value = self.and()?;
        while self.peek() == Some(&PpToken::Or) {
            self.at += 1;
            let other = self.and()?;
            value = match (value, other) {
                (Some(true), _) | (_, Some(true)) => Some(true),
                (Some(false), Some(false)) => Some(false),
                _ => None,
            };
        }
        Some(value)
    }

    fn and(&mut self) -> Option<Option<bool>> {
        let mut value = self.unary()?;
        while self.peek() == Some(&PpToken::And) {
            self.at += 1;
            let other = self.unary()?;
            value = match (value, other) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            };
        }
        Some(value)
    }

    fn unary(&mut self) -> Option<Option<bool>> {
        if self.peek() == Some(&PpToken::Not) {
            self.at += 1;
            return self.unary().map(|value| value.map(|value| !value));
        }
        let value = self.primary()?;
        // (An operand of another operator, ex: `X >= 3`: undecided, through
        // the end of its operands, up to the next `&&` or `||`, or the `)`
        // closing a group it's in.)
        if self.peek() == Some(&PpToken::Op) {
            let mut depth = 0;
            while let Some(token) = self.peek() {
                match token {
                    PpToken::And | PpToken::Or if depth == 0 => break,
                    PpToken::Close if depth == 0 => break,
                    PpToken::Open => depth += 1,
                    PpToken::Close => depth -= 1,
                    _ => {}
                }
                self.at += 1;
            }
            return Some(None);
        }
        Some(value)
    }

    fn primary(&mut self) -> Option<Option<bool>> {
        match self.peek()?.clone() {
            PpToken::Open => {
                self.at += 1;
                let value = self.or()?;
                if self.peek() != Some(&PpToken::Close) {
                    return None;
                }
                self.at += 1;
                Some(value)
            }
            PpToken::Number(n) => {
                self.at += 1;
                Some(Some(n != 0))
            }
            PpToken::Ident(name) if name == "defined" => {
                self.at += 1;
                let parenthesized = self.peek() == Some(&PpToken::Open);
                if parenthesized {
                    self.at += 1;
                }
                let Some(PpToken::Ident(macro_name)) = self.peek().cloned() else {
                    return None;
                };
                self.at += 1;
                if parenthesized {
                    if self.peek() != Some(&PpToken::Close) {
                        return None;
                    }
                    self.at += 1;
                }
                Some(self.defined(&macro_name))
            }
            PpToken::Ident(name) => {
                self.at += 1;
                // (A function-like macro's call, ex: `__has_feature(x)`:
                // undecided.)
                if self.peek() == Some(&PpToken::Open) {
                    let mut depth = 0;
                    while let Some(token) = self.peek().cloned() {
                        self.at += 1;
                        match token {
                            PpToken::Open => depth += 1,
                            PpToken::Close => {
                                depth -= 1;
                                if depth == 0 {
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                    return Some(None);
                }
                // (A macro's value: an undefined one's is 0; a defined one's
                // isn't known, ex: `#define FOO 0`.)
                Some(match name.as_str() {
                    "true" => Some(true),
                    "false" => Some(false),
                    _ => match self.defined(&name) {
                        Some(false) => Some(false),
                        _ => None,
                    },
                })
            }
            _ => None,
        }
    }

    fn defined(&self, name: &str) -> Option<bool> {
        if self.assumptions.defined.contains(name) {
            Some(true)
        } else if self.assumptions.undefined.contains(name) {
            Some(false)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stacks(text: &str) -> Vec<String> {
        let stacks = ConditionalStacks::new(text);
        (0..text.split('\n').count())
            .map(|line| stacks.at_line(line).join(" | "))
            .collect()
    }

    #[test]
    fn test_conditional_stacks() {
        let text = "#ifndef FOO_H\n\
                    #define FOO_H\n\
                    a;\n\
                    #ifdef DEBUG\n\
                    b;\n\
                    #  if defined XP_WIN && !defined( FOO ) // comment\n\
                    c;\n\
                    #  elif MOZ_WIDGET_GTK\n\
                    d;\n\
                    #  else\n\
                    e;\n\
                    #  endif\n\
                    #else\n\
                    f;\n\
                    #endif\n\
                    #if 0\n\
                    g;\n\
                    #endif\n\
                    #endif  // FOO_H\n";
        assert_eq!(
            stacks(text),
            vec![
                "",
                "",
                "",
                "",
                "defined(DEBUG)",
                "defined(DEBUG)",
                "defined(DEBUG) | defined(XP_WIN) && !defined(FOO)",
                "defined(DEBUG)",
                "defined(DEBUG) | MOZ_WIDGET_GTK",
                "defined(DEBUG)",
                "defined(DEBUG) | !(defined(XP_WIN) && !defined(FOO)) && !MOZ_WIDGET_GTK",
                "defined(DEBUG)",
                "",
                "!defined(DEBUG)",
                "",
                "",
                "0",
                "",
                "",
                "",
            ]
        );
    }

    #[test]
    fn test_not_include_guards() {
        // (A default.)
        assert_eq!(
            stacks("#ifndef FOO\n#define FOO 1\n#endif\nb;\n"),
            vec!["", "!defined(FOO)", "", "", ""]
        );
        assert_eq!(
            stacks("#ifndef FOO\n#define FOO\n#endif\nb;\n"),
            vec!["", "!defined(FOO)", "", "", ""]
        );
        // (No `#define` of its macro next.)
        assert_eq!(
            stacks("#ifndef FOO\n#define BAR\n#endif\n"),
            vec!["", "!defined(FOO)", "", ""]
        );
        // (Another branch.)
        assert_eq!(
            stacks("#ifndef FOO_H\n#define FOO_H\na;\n#else\nb;\n#endif\n"),
            vec![
                "",
                "!defined(FOO_H)",
                "!defined(FOO_H)",
                "",
                "defined(FOO_H)",
                "",
                ""
            ]
        );
        // Guards after `#include`s, of sections, and in guards are guards.
        let text = "#include \"a.h\"\n#ifndef FOO_H\n#define FOO_H\n#ifndef BAR_H\n#define BAR_H\n\
                    a;\n#endif\n#endif\n#ifndef BAZ_H\n#define BAZ_H\nb;\n#endif\nc;\n";
        assert!(ConditionalStacks::new(text).is_empty());
        // `#if !defined(...)` guards are guards.
        assert!(
            ConditionalStacks::new("#if !defined(FOO_H)\n#define FOO_H\na;\n#endif\n").is_empty()
        );
    }

    #[test]
    fn test_directives_in_comments_and_continuations() {
        let text = "/*\n#ifdef NOT\n*/\n#if defined(A) && \\\n    defined(B)\nx;\n#endif\n";
        assert_eq!(
            stacks(text),
            vec!["", "", "", "", "", "defined(A) && defined(B)", "", ""]
        );
        let stacks = ConditionalStacks::new(text);
        assert_eq!(
            stacks.at_offset(text.find("x;").unwrap()),
            ["defined(A) && defined(B)"]
        );
    }

    #[test]
    fn test_literal_condition() {
        assert_eq!(literal_condition("#if 0"), Some(false));
        assert_eq!(literal_condition("#  if (0) // Disabled."), Some(false));
        assert_eq!(literal_condition("#elif 1"), Some(true));
        assert_eq!(literal_condition("#if 0 && \\\n  defined(A)"), None);
        assert_eq!(literal_condition("#ifdef DEBUG"), None);
        assert_eq!(literal_condition("#if 01"), None);
    }

    #[test]
    fn test_negate() {
        assert_eq!(negate("defined(DEBUG)"), "!defined(DEBUG)");
        assert_eq!(negate("!defined(DEBUG)"), "defined(DEBUG)");
        assert_eq!(negate("FOO"), "!FOO");
        assert_eq!(negate("!FOO"), "FOO");
        assert_eq!(negate("0"), "1");
        assert_eq!(negate("A || B"), "!(A || B)");
        assert_eq!(
            joined_condition(&["defined(A)".to_string(), "B || C".to_string()]),
            "defined(A) && (B || C)"
        );
        assert_eq!(
            joined_condition(&["!(B || C)".to_string(), "D".to_string()]),
            "!(B || C) && D"
        );
        assert_eq!(
            normalize_condition("defined  FOO&&BAR >  1"),
            "defined(FOO)&&BAR > 1"
        );
    }

    /// Results inside macro expansions are left out if each expansion has
    /// a macro defined in a branch that can't be compiled; their conditions'
    /// keys are stable and distinguish the expansions.
    #[test]
    fn test_pp_expansions() {
        let release = PpAssumptions::from_lists(None, Some("DEBUG")).unwrap();
        let debug_only = vec![vec![
            "defined(DEBUG)".to_string(),
            "!defined(XP_WIN)".to_string(),
        ]];
        assert!(release.excludes_expansions(&debug_only));
        let one_unconditional = vec![
            vec!["defined(DEBUG)".to_string()],
            vec!["defined(XP_WIN)".to_string()],
        ];
        assert!(!release.excludes_expansions(&one_unconditional));
        assert!(!release.excludes_expansions(&[]));
        let undecided = vec![vec!["defined(DEBUG) || defined(FUZZING)".to_string()]];
        assert!(!release.excludes_expansions(&undecided));

        assert_eq!(pp_expansions_key(&debug_only), "465ff25309da4c89");
        assert_eq!(
            pp_expansions_key(&[]),
            format!("{:016x}", 0xcbf29ce484222325u64)
        );
        // (Not the same conditions in other expansions.)
        assert_ne!(
            pp_expansions_key(&[vec!["a".to_string()], vec!["b".to_string()]]),
            pp_expansions_key(&[vec!["a".to_string(), "b".to_string()]])
        );
    }

    /// What a query's `ifdef:` and `ifndef:` leave out: lines a condition
    /// of whose stack can't hold under their assumptions.
    #[test]
    fn test_pp_assumptions() {
        let release = PpAssumptions::from_lists(None, Some("DEBUG")).unwrap();
        let holds = |condition: &str| release.holds(condition);
        assert_eq!(holds("defined(DEBUG)"), Some(false));
        assert_eq!(holds("!defined(DEBUG)"), Some(true));
        assert_eq!(
            holds("DEBUG"),
            Some(false),
            "an undefined macro's value is 0"
        );
        assert_eq!(holds("defined(DEBUG) && defined(XP_WIN)"), Some(false));
        assert_eq!(holds("defined(DEBUG) || defined(XP_WIN)"), None);
        assert_eq!(holds("!(defined(DEBUG) || defined(XP_WIN))"), None);
        assert_eq!(
            holds("defined(XP_WIN)"),
            None,
            "another macro's isn't decided"
        );
        assert_eq!(holds("MOZ_X >= 3 && defined(DEBUG)"), Some(false));
        assert_eq!(holds("MOZ_X >= 3 || defined(DEBUG)"), None);
        assert_eq!(holds("(defined(DEBUG) && FOO == 1) || 0"), Some(false));
        assert_eq!(
            holds("__has_feature(address_sanitizer) && !defined(DEBUG)"),
            None
        );
        assert_eq!(holds("1"), Some(true));
        assert_eq!(holds("0"), Some(false));
        assert_eq!(holds("defined DEBUG"), Some(false));
        assert_eq!(holds("defined(DEBUG"), None, "(not understood)");
        assert!(release.excludes(&["defined(XP_WIN)".to_string(), "defined(DEBUG)".to_string()]));
        assert!(!release.excludes(&["defined(XP_WIN)".to_string(), "!defined(DEBUG)".to_string()]));
        assert!(!release.excludes(&[]));
        // (And macros assumed defined, whose values aren't known.)
        let windows = PpAssumptions::from_lists(Some("XP_WIN, MOZ_X"), None).unwrap();
        assert_eq!(windows.holds("!defined(XP_WIN)"), Some(false));
        assert_eq!(windows.holds("XP_WIN"), None);
        assert_eq!(
            windows.holds("defined(MOZ_X) && defined(XP_WIN)"),
            Some(true)
        );
        assert_eq!(PpAssumptions::from_lists(Some(" , "), None), None);
    }
}
