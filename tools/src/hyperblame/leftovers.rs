//! Where a commit's renamed names are left (see `rename_leftovers`), for
//! reviews' summaries of their patches' renames (see try_review.rs's
//! `TokenEvolution`): right after the patch, and after its stack's last patch.
//!
//! A name's journal says how many instances of it there are as of a commit
//! (see `token_history::token_count_at`), but not where.  They're found in the
//! files most likely to have them: those whose definitions are still named by
//! it then (the symdex's files of the commit's renamed symbols' old pretty
//! identifiers, ex: a forward declaration left in a header the commit didn't
//! change), then those whose tokens the commit renamed (the rename's own
//! files, where it missed some), then its other files, then those of the
//! next commits which changed the name (ex: a later patch renaming what the
//! rename missed), as of that revision.
//! Each is counted as its journal counts it (see
//! `token_counts::add_tracked_counts`), with its tokens' classes (code,
//! comments, strings, plain text) and structural contexts (the definitions
//! holding them), and their lines (by tokenizing the file's source then, as
//! `TreeHistory::token_ranges` does).  How many of the instances the files
//! have says whether they're all of them.

use std::collections::BTreeSet;
use std::path::Path;

use git2::Oid;
use serde::{Deserialize, Serialize};

use super::explore::{commit_renames, rev_summary};
use super::token_blame::TreeHistory;
use super::token_counts::file_namespace;
use super::token_history::{token_count_at, token_revs_after};
use crate::file_format::config::timeline_commit_to_meta;
use crate::file_format::history::syntax_files::{TokenClass, split_token_line, token_file_lines};
use crate::file_format::history::syntax_symdex::{SymdexRecord, symdex_file_path};
use crate::file_format::history::timeline_common::ChangeKind;
use crate::file_format::history::timeline_tokens::{KeyRules, tracked_token_keys};

/// A line where a name's instances are left (see `Leftovers`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LeftoverPlace {
    pub path: String,
    /// Its (1-based) line, if the file's source then is had and tokenizes as
    /// the history's tokens have it; else 0.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub line: u32,
    /// How many of the instances it has.
    pub count: u32,
    /// What they are, by their tokens' class: "code", "comment", "string", or
    /// "text" (plain text, ex: a file without a grammar).
    pub kind: String,
    /// The definition holding them (their tokens' structural context), if
    /// any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Its line's text (the first `MAX_LINE_TEXT` characters, without its
    /// trailing space), if it's known and asked for (see `with_line_texts`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Whether its file is one the stack whose leftovers they are touched
    /// (see `LeftoverSearch::stack_files`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub in_stack: bool,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// A name's instances as of a commit, by its journal (`count`), and where
/// those found are (their lines, all of them; a review shows the first
/// `MAX_LEFTOVER_PLACES`), and how many were found (`found`, all of them if
/// it's `count`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Leftovers {
    pub count: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub places: Vec<LeftoverPlace>,
    #[serde(default)]
    pub found: u32,
    /// How many of the files a stack touched there are, and how many of them
    /// were looked in (all of them first; see `LeftoverSearch::stack_files`),
    /// if it was asked for: if all, the places in them are all of the
    /// instances in them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack: Option<StackCoverage>,
}

/// How many of a stack's files a search for leftovers looked in (see
/// `Leftovers::stack`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StackCoverage {
    pub files: u32,
    pub searched: u32,
}

impl Leftovers {
    /// Whether the places in the stack's files (`LeftoverPlace::in_stack`)
    /// are all of the instances in them: all of the stack's files were looked
    /// in, or all of the instances found.
    pub fn stack_complete(&self) -> bool {
        self.stack.as_ref().is_some_and(|stack| {
            stack.searched >= stack.files || i64::from(self.found) >= self.count
        })
    }
}

/// The most of a commit's renamed names `rename_leftovers` looks for (a
/// review's summary lists as many; see try_review.rs's `MAX_EVOLUTION_NAMES`).
pub const MAX_RENAMED_NAMES: usize = 8;

/// The most of a name's leftovers' lines a review shows (the others behind a
/// button), the most files `name_leftovers` looks in, and the most instances
/// it looks for (a name left in more places isn't left over).
pub const MAX_LEFTOVER_PLACES: usize = 12;
const MAX_LEFTOVER_FILES: usize = 200;

/// How many of the commits which changed a name after its rename
/// `name_leftovers` looks in the files of.
const LATER_COMMITS: usize = 20;

/// How long `name_leftovers` looks for a name's leftovers, at most: past it,
/// it stops at the next file (or later commit), with what it found (ex:
/// later commits whose rev-summaries are big, or candidates which are), as a
/// review's summary lists up to 8 names a patch.
const LEFTOVERS_TIME_BUDGET: std::time::Duration = std::time::Duration::from_millis(750);
const MAX_LEFTOVER_COUNT: i64 = 200;

/// How far `name_leftovers` looks: for how long, in how many files, for at
/// most how many instances, and the files to look in first (ex: those a
/// grep of the revision found the name in; see `all_name_leftovers`).  And
/// the files a stack touched (`stack_files`, see `stack_files_of`), which it
/// looks in before any others, all of them (beyond `max_files`, and even for
/// more instances than `max_count`, then in only them), saying how many it
/// did (`Leftovers::stack`), and which places are in them
/// (`LeftoverPlace::in_stack`).  And the files known to have none of the
/// names being looked for (`absent`), which it skips.
#[derive(Clone, Debug)]
pub struct LeftoverSearch {
    pub time_budget: std::time::Duration,
    pub max_files: usize,
    pub max_count: i64,
    pub first_files: Vec<String>,
    pub stack_files: Vec<String>,
    pub absent: AbsentBlobs,
}

/// The token files known to have none of the names a commit renamed
/// (`names`), by their blobs, so that the searches for its names' leftovers
/// (see `rename_leftovers`) read each of those once, rather than once per
/// name: most of the files looked in (ex: a stack's) have none of them.
#[derive(Clone, Debug, Default)]
pub struct AbsentBlobs {
    names: Vec<String>,
    blobs: std::rc::Rc<std::cell::RefCell<std::collections::HashSet<Oid>>>,
}

impl AbsentBlobs {
    pub fn of(names: Vec<String>) -> AbsentBlobs {
        AbsentBlobs {
            names,
            ..Default::default()
        }
    }

    fn has(&self, blob: Oid) -> bool {
        self.blobs.borrow().contains(&blob)
    }

    /// Notes the blob `blob` (whose contents are `contents`) if it has none
    /// of the names.
    fn note(&self, blob: Oid, contents: &str) {
        if !self.names.is_empty()
            && !self
                .names
                .iter()
                .any(|name| contents.contains(name.as_str()))
        {
            self.blobs.borrow_mut().insert(blob);
        }
    }
}

impl Default for LeftoverSearch {
    /// A review's search, of each name it renamed: briefly, in the likeliest
    /// files.
    fn default() -> Self {
        LeftoverSearch {
            time_budget: LEFTOVERS_TIME_BUDGET,
            max_files: MAX_LEFTOVER_FILES,
            max_count: MAX_LEFTOVER_COUNT,
            first_files: vec![],
            stack_files: vec![],
            absent: AbsentBlobs::default(),
        }
    }
}

/// How long `rename_leftovers` looks for a commit's names' leftovers in a
/// stack's files and their likeliest others, at most, all of them (see
/// `LeftoverSearch::stack_files`): longer than a commit's alone, as all of
/// the stack's files are looked in, most of which don't have the names
/// (which is quick to tell, once for all of them; see `AbsentBlobs`); but
/// at least `MIN_NAME_TIME_BUDGET` for each name.
const STACK_LEFTOVERS_TIME_BUDGET: std::time::Duration = std::time::Duration::from_secs(3);
const MIN_NAME_TIME_BUDGET: std::time::Duration = std::time::Duration::from_millis(250);

/// How long `all_name_leftovers` looks, at most, how many files, and how
/// many instances it looks for, at most (a common name's are mostly other
/// things'; see try_review.rs's `COMMON_NAME_INSTANCES`).
const ALL_LEFTOVERS_TIME_BUDGET: std::time::Duration = std::time::Duration::from_secs(20);
const MAX_ALL_LEFTOVER_FILES: usize = 5000;
const MAX_ALL_LEFTOVER_COUNT: i64 = 2000;

/// All of `name`'s leftovers as of the commit `at` (see `name_leftovers`),
/// on request, rather than a review's few (ex: its "Find them" button's, for
/// those it didn't find; asuth, 2026-12-15: "Having an upsell query for that
/// could be good but I don't know that we want to pay for that up front"):
/// first in the files `grep` finds the name in as of `at` (the files
/// containing it as a word), then in a review's, for as long as
/// `ALL_LEFTOVERS_TIME_BUDGET`; with which are in the files a stack touched
/// (`stack_files`; see `LeftoverPlace::in_stack`).  None if the history
/// doesn't have the name's count then.
pub fn all_name_leftovers(
    history: &TreeHistory,
    renamed_in: &str,
    at: &str,
    name: &str,
    source: &dyn Fn(&str) -> Option<String>,
    grep: &dyn Fn(&str) -> Vec<String>,
    stack_files: &[String],
) -> Option<Leftovers> {
    let count = token_count_at(history, name, at)?;
    let search = LeftoverSearch {
        time_budget: ALL_LEFTOVERS_TIME_BUDGET,
        max_files: MAX_ALL_LEFTOVER_FILES,
        max_count: MAX_ALL_LEFTOVER_COUNT,
        first_files: grep(name),
        stack_files: stack_files.to_vec(),
        absent: AbsentBlobs::default(),
    };
    Some(
        name_leftovers(history, renamed_in, at, name, count, source, &search).unwrap_or(
            Leftovers {
                count,
                ..Default::default()
            },
        ),
    )
}

/// The most characters of a leftover's line `with_line_texts` keeps.
const MAX_LINE_TEXT: usize = 240;

/// `leftovers` with their places' lines' texts (see `LeftoverPlace::text`),
/// from `source`, their files' sources as of their revision, each read once
/// for its places (which are by file), ex: for the `leftovers:` view's lines
/// (see cmd_leftovers.rs).
pub fn with_line_texts(
    mut leftovers: Leftovers,
    source: &dyn Fn(&str) -> Option<String>,
) -> Leftovers {
    let mut file: Option<(String, Option<String>)> = None;
    for place in &mut leftovers.places {
        if place.line == 0 {
            continue;
        }
        if file.as_ref().is_none_or(|(path, _)| *path != place.path) {
            file = Some((place.path.clone(), source(&place.path)));
        }
        let line = file
            .as_ref()
            .and_then(|(_, text)| text.as_deref())
            .and_then(|text| text.lines().nth(place.line as usize - 1));
        if let Some(line) = line {
            place.text = Some(line.trim_end().chars().take(MAX_LINE_TEXT).collect());
        }
    }
    leftovers
}

/// The leftovers (see `Leftovers`) of the names the commit `renamed_in`
/// renamed (see `explore::commit_renames`), as of the commit `at` (itself, or
/// a later one, ex: its stack's last patch), by name; `source` gives a file's
/// source as of `at`, for its instances' lines.  A name without a count then
/// (see `token_count_at`) has none.  If `stack_files` are given (the files of
/// the stack whose leftovers they are), all of those are looked in first
/// (see `LeftoverSearch::stack_files`).
pub fn rename_leftovers(
    history: &TreeHistory,
    renamed_in: &str,
    at: &str,
    source: &dyn Fn(&str) -> Option<String>,
    stack_files: &[String],
) -> Vec<(String, Leftovers)> {
    let Some(renames) = commit_renames(history, renamed_in) else {
        return vec![];
    };
    let names: Vec<String> = renames
        .names
        .iter()
        .take(MAX_RENAMED_NAMES)
        .map(|(name, _, _)| name.clone())
        .collect();
    let search = LeftoverSearch {
        stack_files: stack_files.to_vec(),
        absent: AbsentBlobs::of(names.clone()),
        ..Default::default()
    };
    // (A stack's search's time is all of the names', each taking what's
    // left of it, if at least a little.)
    let deadline = std::time::Instant::now() + STACK_LEFTOVERS_TIME_BUDGET;
    names
        .iter()
        .filter_map(|name| {
            let count = token_count_at(history, name, at)?;
            let search = match stack_files.is_empty() {
                true => search.clone(),
                false => LeftoverSearch {
                    time_budget: deadline
                        .saturating_duration_since(std::time::Instant::now())
                        .max(MIN_NAME_TIME_BUDGET),
                    ..search.clone()
                },
            };
            Some((
                name.clone(),
                name_leftovers(history, renamed_in, at, name, count, source, &search).unwrap_or(
                    Leftovers {
                        count,
                        ..Default::default()
                    },
                ),
            ))
        })
        .collect()
}

/// `name`'s leftovers as of the commit `at` (`count` of them; see
/// `rename_leftovers`), in the files most likely to have them (after
/// `search`'s first files): the symdex's files of the symbols `renamed_in`
/// renamed from names with it, then `renamed_in`'s files whose tokens named
/// by it it changed, then its other files, then those of the next commits
/// which changed them (see `token_revs_after`), as far as `search` says;
/// before them all, `search`'s stack files, all of them (and only them, for
/// more instances than `search.max_count`; see `LeftoverSearch`).
/// All of the lines found (rather than a review's first few, which it
/// shows, with the others behind a button: as it found them, it keeps them).
pub fn name_leftovers(
    history: &TreeHistory,
    renamed_in: &str,
    at: &str,
    name: &str,
    count: i64,
    source: &dyn Fn(&str) -> Option<String>,
    search: &LeftoverSearch,
) -> Option<Leftovers> {
    let mut leftovers = Leftovers {
        count,
        ..Default::default()
    };
    let stack_set: BTreeSet<&str> = search.stack_files.iter().map(String::as_str).collect();
    if !stack_set.is_empty() {
        leftovers.stack = Some(StackCoverage {
            files: stack_set.len() as u32,
            searched: 0,
        });
    }
    // (Too many instances for a search, but for one of the stack's files.)
    let only_stack = count > search.max_count;
    if count <= 0 || (only_stack && stack_set.is_empty()) {
        return Some(leftovers);
    }
    let deadline = std::time::Instant::now() + search.time_budget;
    let summary = rev_summary(history, renamed_in)?;
    let timeline_commit = history.timeline_commit(Oid::from_str(at).ok()?)?;
    let meta = timeline_commit_to_meta(&timeline_commit);
    let syntax_tree = history
        .syntax
        .find_commit(meta.syntax_rev)
        .ok()?
        .tree()
        .ok()?;
    let rules = KeyRules::of_tree(&history.timeline, &timeline_commit.tree().ok()?).ok()?;
    let read = |path: &str| -> Option<String> {
        let entry = syntax_tree.get_path(Path::new(path)).ok()?;
        let blob = history.syntax.find_blob(entry.id()).ok()?;
        String::from_utf8(blob.content().to_vec()).ok()
    };

    // (The files to look in, in order, each once: the stack's first.)
    let mut files: Vec<String> = vec![];
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for path in &stack_set {
        if seen.insert(path.to_string()) {
            files.push(path.to_string());
        }
    }
    let stack_count = files.len();
    for path in search.first_files.iter().filter(|_| !only_stack) {
        if seen.insert(path.clone()) {
            files.push(path.clone());
        }
    }
    for (path, file) in summary.file_deltas.iter().filter(|_| !only_stack) {
        for (pretty, symbol) in &file.delta.symbol_group.symbol_deltas {
            let renamed = symbol.change == ChangeKind::Removed && symbol.evolved_into.is_some();
            if !renamed
                || !super::explore::renamed_name_parts(pretty)
                    .iter()
                    .any(|part| part == name)
            {
                continue;
            }
            let lang = file_namespace(&history.syntax, &syntax_tree, path);
            let Some(records) = read(&symdex_file_path(&lang, pretty)) else {
                continue;
            };
            for line in records.lines().skip(1) {
                if let Ok(record) = serde_json::from_str::<SymdexRecord>(line)
                    && seen.insert(record.path.clone())
                {
                    files.push(record.path);
                }
            }
        }
    }
    // (Its files whose instances of the name it changed, then its others,
    // ex: one whose instance the diff kept, moved into a comment.)
    let (changed, others): (Vec<&String>, Vec<&String>) = summary
        .file_deltas
        .iter()
        .map(|(path, _)| path)
        .partition(|path| {
            summary.file_deltas[*path]
                .delta
                .symbol_group
                .symbol_deltas
                .values()
                .any(|symbol| symbol.token_changes.contains_key(name))
        });
    for path in changed.into_iter().chain(others).filter(|_| !only_stack) {
        if seen.insert(path.clone()) {
            files.push(path.clone());
        }
    }
    // (Then the files whose instances of the name the next commits which
    // changed them changed, the next first: the likeliest to have had them
    // left, ex: a later patch renaming those the rename missed.)
    let later_commits = if only_stack { 0 } else { LATER_COMMITS };
    for later in token_revs_after(history, name, renamed_in, &summary.iso_date, later_commits) {
        if std::time::Instant::now() > deadline {
            break;
        }
        let Some(later_summary) = rev_summary(history, &later) else {
            continue;
        };
        for (path, file) in &later_summary.file_deltas {
            let changed = file
                .delta
                .symbol_group
                .symbol_deltas
                .values()
                .any(|symbol| symbol.token_changes.contains_key(name));
            if changed && seen.insert(path.clone()) {
                files.push(path.clone());
            }
        }
    }

    for (i, path) in files
        .iter()
        .enumerate()
        .take(stack_count + search.max_files)
    {
        if i64::from(leftovers.found) >= count || std::time::Instant::now() > deadline {
            break;
        }
        // (How many of the stack's files it looked in.)
        if let Some(stack) = leftovers.stack.as_mut()
            && i < stack_count
        {
            stack.searched = i as u32 + 1;
        }
        // (Skipping files known to have none of the names, and noting those
        // which don't; see `AbsentBlobs`.)
        let Some(blob) = syntax_tree
            .get_path(Path::new(&format!("files/{}", path)))
            .ok()
            .map(|entry| entry.id())
        else {
            continue;
        };
        if search.absent.has(blob) {
            continue;
        }
        let Some(blob_object) = history.syntax.find_blob(blob).ok() else {
            continue;
        };
        let Ok(contents) = std::str::from_utf8(blob_object.content()) else {
            continue;
        };
        if !contents.contains(name) {
            search.absent.note(blob, contents);
            continue;
        }
        let namespace = file_namespace(&history.syntax, &syntax_tree, path);
        // (Its instances: their tokens' indices, classes and contexts.)
        let mut instances: Vec<(usize, TokenClass, String)> = vec![];
        let lines = token_file_lines(&contents);
        let mut prev = None;
        for (index, line) in lines.iter().enumerate() {
            let line = split_token_line(line);
            let mut matched = false;
            tracked_token_keys(rules, &namespace, &line, prev.as_ref(), &mut |key| {
                matched |= key == name;
            });
            if matched {
                instances.push((index, line.effective_class(), line.context.to_string()));
            }
            prev = Some(line);
        }
        if instances.is_empty() {
            continue;
        }
        leftovers.found += instances.len() as u32;
        // (Their lines, by the file's tokens' positions in its source.)
        let text = source(path);
        let ranges = text.as_deref().and_then(|text| {
            history
                .token_ranges(&timeline_commit, path, text)
                .ok()
                .flatten()
        });
        for (index, class, context) in instances {
            let line = match (&text, &ranges) {
                (Some(text), Some(ranges)) => ranges
                    .get(index)
                    .map(|(range, _)| line_of(text, range.start))
                    .unwrap_or(0),
                _ => 0,
            };
            let kind = match class {
                TokenClass::Comment | TokenClass::Boilerplate => "comment",
                TokenClass::String => "string",
                TokenClass::Text => "text",
                _ => "code",
            };
            let symbol = Some(context).filter(|context| !context.is_empty() && context != "%");
            let same = leftovers.places.iter().position(|place| {
                place.path == *path && place.line == line && place.kind == kind && line > 0
            });
            match same {
                Some(at) => leftovers.places[at].count += 1,
                None => leftovers.places.push(LeftoverPlace {
                    path: path.clone(),
                    line,
                    count: 1,
                    kind: kind.to_string(),
                    symbol,
                    text: None,
                    in_stack: stack_set.contains(path.as_str()),
                }),
            }
        }
    }
    Some(leftovers)
}

/// How many instances of a name a file has as of a commit, by their tokens'
/// classes (see `LeftoverPlace::kind`), as its journal counts them (see
/// `renamed_name_counts`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NameCounts {
    pub path: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub code: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub comment: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub string: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub text: u32,
}

/// The most files `renamed_name_counts` counts in.
const MAX_COUNTED_FILES: usize = 400;

/// The instances of `names` (the commit `rev`'s renamed names; see
/// `explore::commit_renames`) left right after it in each of its files whose
/// tokens of them it changed (by its rev-summary), by their tokens' classes,
/// all of them (rather than `Leftovers`' first few places), so that a
/// review can say a file has none left in its code (see try_review.rs's
/// `renames_file_html`); a file it removed has none.  Each of those names
/// a file's changes have a `NameCounts`, if only of zeros.
pub fn renamed_name_counts(history: &TreeHistory, rev: &str, names: &[String]) -> Vec<NameCounts> {
    let Some(summary) = rev_summary(history, rev) else {
        return vec![];
    };
    let Some(timeline_commit) = Oid::from_str(rev)
        .ok()
        .and_then(|oid| history.timeline_commit(oid))
    else {
        return vec![];
    };
    let meta = timeline_commit_to_meta(&timeline_commit);
    let Some(syntax_tree) = history
        .syntax
        .find_commit(meta.syntax_rev)
        .ok()
        .and_then(|commit| commit.tree().ok())
    else {
        return vec![];
    };
    let Some(rules) = timeline_commit
        .tree()
        .ok()
        .and_then(|tree| KeyRules::of_tree(&history.timeline, &tree).ok())
    else {
        return vec![];
    };
    let read = |path: &str| -> Option<String> {
        let entry = syntax_tree.get_path(Path::new(path)).ok()?;
        let blob = history.syntax.find_blob(entry.id()).ok()?;
        String::from_utf8(blob.content().to_vec()).ok()
    };
    let mut out = vec![];
    for (path, file) in summary.file_deltas.iter().take(MAX_COUNTED_FILES) {
        let changed: Vec<&String> = names
            .iter()
            .filter(|name| {
                file.delta
                    .symbol_group
                    .symbol_deltas
                    .values()
                    .any(|symbol| symbol.token_changes.contains_key(name.as_str()))
            })
            .collect();
        if changed.is_empty() {
            continue;
        }
        // (A file it removed has none left.)
        let Some(contents) = read(&format!("files/{}", path)) else {
            continue;
        };
        let mut counts: Vec<NameCounts> = changed
            .iter()
            .map(|name| NameCounts {
                path: path.clone(),
                name: name.to_string(),
                ..Default::default()
            })
            .collect();
        if changed.iter().any(|name| contents.contains(name.as_str())) {
            let namespace = file_namespace(&history.syntax, &syntax_tree, path);
            let mut prev = None;
            for line in token_file_lines(&contents) {
                let line = split_token_line(line);
                // (Each of its token's names once.)
                let mut matched: BTreeSet<usize> = BTreeSet::new();
                tracked_token_keys(rules, &namespace, &line, prev.as_ref(), &mut |key| {
                    if let Some(i) = counts.iter().position(|counts| counts.name == key.as_ref()) {
                        matched.insert(i);
                    }
                });
                for i in matched {
                    let counts = &mut counts[i];
                    match line.effective_class() {
                        TokenClass::Comment | TokenClass::Boilerplate => counts.comment += 1,
                        TokenClass::String => counts.string += 1,
                        TokenClass::Text => counts.text += 1,
                        _ => counts.code += 1,
                    }
                }
                prev = Some(line);
            }
        }
        out.extend(counts);
    }
    out
}

/// The (1-based) line of the byte `offset` of `text`.
fn line_of(text: &str, offset: usize) -> u32 {
    let offset = offset.min(text.len());
    1 + text.as_bytes()[..offset]
        .iter()
        .filter(|&&b| b == b'\n')
        .count() as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_format::history::rev_summaries::rev_summary_path;
    use crate::hyperblame::token_history::tests::{
        commit_files, commit_files_with, detail, journal, token_path,
    };
    use crate::tree_sitter_support::cst_tokenizer::{hypertokenize_with_profile, profile_for_lang};
    use git2::Repository;

    /// A rename's leftovers right after it: in a comment in a function it
    /// changed, and in a forward declaration in a header it didn't change,
    /// which the symdex has; with their lines.
    #[test]
    fn test_rename_leftovers() {
        let dir = std::env::temp_dir().join(format!("leftovers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let syntax = Repository::init(dir.join("syntax")).unwrap();
        let timeline = Repository::init(dir.join("timeline")).unwrap();
        let at = "5".repeat(40);
        let shell = "#include \"x.h\"\nvoid XPCShellEnvironment::Init() {\n  // Was a BackstagePass.\n  SystemGlobal* global = nullptr;\n}\n";
        let header = "namespace xpc {\nclass BackstagePass;\n}\n";
        // (And a file the rename didn't change, whose leftover a later commit
        // renamed.)
        let other = "// Globals for BackstagePass.\nint gCount = 0;\n";
        let later = "7".repeat(40);
        let tokens = |source: &str| {
            hypertokenize_with_profile(profile_for_lang("cpp").unwrap(), source)
                .unwrap()
                .tokenized
                .join("\n")
        };
        let shell_path = "ipc/testshell/XPCShellEnvironment.cpp";
        let header_path = "js/xpconnect/src/xpcpublic.h";
        let other_path = "dom/base/Globals.cpp";
        let files = vec![
            (format!("files/{}", shell_path), tokens(shell)),
            (
                format!("files-struct/{}", shell_path),
                r#"{"lang":"cpp"}"#.to_string(),
            ),
            (format!("files/{}", header_path), tokens(header)),
            (format!("files/{}", other_path), tokens(other)),
            (
                format!("files-struct/{}", other_path),
                r#"{"lang":"cpp"}"#.to_string(),
            ),
            (
                format!("files-struct/{}", header_path),
                r#"{"lang":"cpp"}"#.to_string(),
            ),
            (
                symdex_file_path("cpp", "BackstagePass"),
                format!(
                    "{{}}\n{{\"pretty\":\"BackstagePass\",\"isDef\":false,\"kind\":\"class\",\"path\":\"{}\"}}",
                    header_path
                ),
            ),
        ];
        let syntax_rev = commit_files(&syntax, None, &files);
        let rename = detail(&at, "2024-12-10", r#","evolved_into":40"#);
        let timeline_rev = commit_files_with(
            &timeline,
            None,
            &[(
                token_path("BackstagePass"),
                journal(r#"{"count":3}"#, std::slice::from_ref(&rename)),
            )],
            &format!("git {} syntax {}", at, syntax_rev),
        );
        let later_rev = commit_files_with(
            &timeline,
            Some(timeline_rev),
            &[(
                token_path("BackstagePass"),
                journal(
                    r#"{"count":2}"#,
                    &[
                        detail(&later, "2025-01-15", r#","evolved_into":1"#),
                        rename.clone(),
                    ],
                ),
            )],
            &format!("git {} syntax {}", later, syntax_rev),
        );
        crate::git_notes::test_support::write_notes(
            &timeline,
            &crate::source_mapping::default_notes_ref(&timeline, "HEAD"),
            &[
                (Oid::from_str(&at).unwrap(), timeline_rev),
                (Oid::from_str(&later).unwrap(), later_rev),
            ],
        );
        let summary = format!(
            r#"{{"source_rev":"{at}","syntax_rev":"x","timeline_rev":"y","message":"Rename","iso_date":"2024-12-10T16:08:58Z","unmapped_author":"a",
            "file_deltas":{{
              "{shell_path}":{{"change":"changed","symbol_deltas":{{
                "XPCShellEnvironment::Init":{{"change":"changed","token_changes":{{"BackstagePass":{{"evolved_into":1}},"SystemGlobal":{{"evolved_from":1}}}}}}}}}},
              "js/xpconnect/src/SystemGlobal.h":{{"change":"evolved","moved_from":"js/xpconnect/src/BackstagePass.h","symbol_deltas":{{
                "BackstagePass":{{"change":"removed","evolved_into":"SystemGlobal","token_changes":{{"BackstagePass":{{"evolved_into":2}}}}}}}}}}
            }}}}"#,
        );
        let path = dir.join("rev-summaries").join(rev_summary_path(&at));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, summary).unwrap();
        let later_summary = format!(
            r#"{{"source_rev":"{later}","syntax_rev":"x","timeline_rev":"y","message":"Rename the rest","iso_date":"2025-01-15T10:00:00Z","unmapped_author":"a",
            "file_deltas":{{
              "{other_path}":{{"change":"changed","symbol_deltas":{{
                "%":{{"change":"changed","token_changes":{{"BackstagePass":{{"evolved_into":1}},"SystemGlobal":{{"evolved_from":1}}}}}}}}}}
            }}}}"#,
        );
        let path = dir.join("rev-summaries").join(rev_summary_path(&later));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, later_summary).unwrap();
        let history = TreeHistory::open(dir.to_str().unwrap(), None).unwrap();

        let source = |path: &str| match path {
            p if p == shell_path => Some(shell.to_string()),
            p if p == header_path => Some(header.to_string()),
            p if p == other_path => Some(other.to_string()),
            _ => None,
        };
        let leftovers = rename_leftovers(&history, &at, &at, &source, &[]);
        assert_eq!(
            leftovers,
            vec![(
                "BackstagePass".to_string(),
                Leftovers {
                    count: 3,
                    places: vec![
                        LeftoverPlace {
                            path: header_path.to_string(),
                            line: 2,
                            count: 1,
                            kind: "code".to_string(),
                            // (A forward declaration's token's context is
                            // its namespace.)
                            symbol: Some("xpc".to_string()),
                            text: None,
                            in_stack: false,
                        },
                        LeftoverPlace {
                            path: shell_path.to_string(),
                            line: 3,
                            count: 1,
                            kind: "comment".to_string(),
                            symbol: Some("XPCShellEnvironment::Init".to_string()),
                            text: None,
                            in_stack: false,
                        },
                        // (In a file the rename didn't change, which the next
                        // commit renaming the name changed.)
                        LeftoverPlace {
                            path: other_path.to_string(),
                            line: 1,
                            count: 1,
                            kind: "comment".to_string(),
                            symbol: None,
                            text: None,
                            in_stack: false,
                        },
                    ],
                    found: 3,
                    stack: None,
                }
            )]
        );
        // (Without the sources, no lines.)
        let leftovers = rename_leftovers(&history, &at, &at, &|_| None, &[]);
        assert!(leftovers[0].1.places.iter().all(|place| place.line == 0));
        // (Nor as of a commit the history doesn't have.)
        assert!(rename_leftovers(&history, &at, &"6".repeat(40), &source, &[]).is_empty());

        // (Looking first in all of a stack's files, ex: one it removed: which
        // places are in them, and how many of them it looked in.)
        let stack_files = vec!["gone.cpp".to_string(), shell_path.to_string()];
        let stacked = rename_leftovers(&history, &at, &at, &source, &stack_files);
        let leftovers = &stacked[0].1;
        assert_eq!(
            leftovers.stack,
            Some(StackCoverage {
                files: 2,
                searched: 2
            })
        );
        assert!(leftovers.stack_complete());
        assert_eq!(leftovers.found, 3);
        let in_stack: Vec<&str> = leftovers
            .places
            .iter()
            .filter(|place| place.in_stack)
            .map(|place| place.path.as_str())
            .collect();
        assert_eq!(in_stack, vec![shell_path]);
        // (Too many instances to look for, but in the stack's files: only
        // those, all of them.)
        let only = name_leftovers(
            &history,
            &at,
            &at,
            "BackstagePass",
            3,
            &source,
            &LeftoverSearch {
                max_count: 1,
                stack_files: stack_files.clone(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!((only.found, only.places.len()), (1, 1));
        assert!(only.places[0].in_stack && only.stack_complete());
        // (Without them, none.)
        let none = name_leftovers(
            &history,
            &at,
            &at,
            "BackstagePass",
            3,
            &source,
            &LeftoverSearch {
                max_count: 1,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(none.places.is_empty() && none.stack.is_none() && !none.stack_complete());

        // (On request, all of them, first in the files a grep found the name
        // in: the file the rename didn't change first.)
        let all = all_name_leftovers(
            &history,
            &at,
            &at,
            "BackstagePass",
            &source,
            &|name| {
                assert_eq!(name, "BackstagePass");
                vec![other_path.to_string()]
            },
            &[],
        )
        .unwrap();
        assert_eq!((all.count, all.found), (3, 3));
        assert_eq!(all.places[0].path, other_path);
        assert_eq!(all.places.len(), 3);

        // (All of a renamed name's instances in each file whose tokens of it
        // the rename changed, by class: the shell's comment; and none in a
        // file it removed, which isn't counted, nor of a name it didn't
        // change.)
        let names = vec!["BackstagePass".to_string(), "Unchanged".to_string()];
        assert_eq!(
            renamed_name_counts(&history, &at, &names),
            vec![NameCounts {
                path: shell_path.to_string(),
                name: "BackstagePass".to_string(),
                comment: 1,
                ..Default::default()
            }]
        );
        assert!(renamed_name_counts(&history, &"6".repeat(40), &names).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}
