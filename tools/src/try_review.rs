//! A try push's review view, the `try-review:` query term's (see
//! asuth-gecko-notes' try-review-ui-plan.md): its patches, oldest first, and
//! each one's changes as a reviewer reads them, interfaces (IDL, IPDL) first,
//! then definitions (headers, and the definitions it adds or whose
//! declarations it changes), then their uses (the other changes in function
//! bodies), and tests last; each file's hunks under the classes and functions
//! they're in (by the commit's outline diff), with their code before and
//! after (Then, Now, or both).  Every patch, file, class, function and hunk
//! is a part the reviewer can mark (see static/js/review-state.js and
//! try-review.js), by an id that doesn't change when the push is imported
//! again: the push's own commit's hash, the file's path, the definition's
//! pretty name, and a hash of the hunk's changed lines.
//!
//! The view is everything the page shows, in it: no requests after it loads
//! (which the CDN's browser check could answer; see waf-notes.md), but for
//! the review's marks, which are the browser's (IndexedDB).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::abstract_server::{AbstractServer, ErrorDetails, ErrorLayer, Result, ServerError};
use crate::hyperblame::leftovers::{Leftovers, NameCounts};
use crate::hyperblame::outline_diff::{OutlineDiff, OutlineEntry, OutlineStatus};
use crate::rendered_docs::escape;

pub const TRY_REVIEW_MIME: &str = "application/vnd.searchfox.try-review+html";

/// The lines of context around a hunk's changes.
pub const CONTEXT_LINES: usize = 6;

/// The most files a view has of a patch (the rest are left out, with a note
/// saying so), and the most lines of a file's hunks it shows.
const MAX_FILES: usize = 200;
const MAX_FILE_LINES: usize = 4000;

/// A removed file of more lines than this is summed up rather than shown
/// (see `RemovedSummary`): its lines, all removed, say less than where they
/// went (ex: bug 1416384's nsGlobalWindow.cpp, 15,169 lines, which its first
/// patch copied to nsGlobalWindowInner.cpp and nsGlobalWindowOuter.cpp).
const REMOVED_FILE_SUMMARY_LINES: u32 = 30;

/// The most places in each file a removed file's lines moved to that its
/// summary links (see `removed_summary_html`).
const SUMMARY_PLACES: usize = 4;

/// The most ranges of a removed file's lines which didn't go elsewhere past
/// the first `SUMMARY_PLACES` whose link has them all (see
/// `RemovedSummary::rest_beyond`).
const MAX_REST_LINKED: usize = 200;

/// A removed file's copy with all but at most this many of its lines (and
/// at most 1% of them) has "all but N" of them (see `removed_summary_html`).
const ALL_BUT_LINES: u32 = 10;

// ## A commit's diff

/// A commit, and its changes from its first parent (see `commit_diff_data`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CommitDiff {
    pub rev: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    pub author: String,
    /// When it was committed (RFC 3339).
    pub date: String,
    pub message: String,
    pub files: Vec<FileDiff>,
    /// Its renames, by the history (see `commit_evolutions`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evolutions: Vec<TokenEvolution>,
    /// All of its renamed names (see `NameRename`), and how many of those
    /// it changed each of its files has left (see
    /// `leftovers::renamed_name_counts`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub renames: Vec<NameRename>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub name_counts: Vec<NameCounts>,
}

/// A name a commit's symbols' names changed (see `explore::commit_renames`),
/// and whether it's a scope's (`scope`: a class's or namespace's, a part of
/// a renamed symbol's pretty identifier before its last), for telling which
/// of its hunks only rename (see `hunk_renames`).
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct NameRename {
    pub from: String,
    pub to: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub scope: bool,
}

/// The most of a commit's renamed names `CommitDiff::renames` has.
const MAX_NAME_RENAMES: usize = 1000;

/// A rename a patch made, for its summary (see `evolutions_html`): a name its
/// symbols' names changed (`from` to `to`, in `symbols` of them; see
/// `explore::commit_renames`), with the instances of `from` the patch
/// changed (removed, or evolved into others), those left right after it, and
/// those the tree has now (its history's head), by `from`'s journal (see
/// `token_history::token_commit_counts`), if it says, and where those left
/// are (see `leftovers::Leftovers`); or a file it renamed (`file`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TokenEvolution {
    pub from: String,
    pub to: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub file: bool,
    #[serde(default)]
    pub symbols: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub now: Option<i64>,
    /// The instances of `from` right after the patch, and where.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<Leftovers>,
    /// And after its stack's last patch, for a patch before it (see
    /// `add_stack_leftovers`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_stack: Option<Leftovers>,
    /// Whether it's a scope's name (see `NameRename::scope`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub scope: bool,
}

/// The most renamed names, and files, a patch's summary lists.
const MAX_EVOLUTION_NAMES: usize = 8;

/// The most of a name's leftovers not found which a review's button finds and
/// lists in the review (see `leftovers_html`), besides its link to the
/// `leftovers:` query listing them all.
const MAX_INLINE_LEFTOVERS: i64 = 24;

/// A renamed name with more instances than this in the tree (right after its
/// patch, after its stack, or now) is a common one (ex: a member `bytes`
/// renamed `vector`), whose instances are mostly other things', so that a
/// patch's summary says so rather than what was left of it (see
/// `evolutions_html`).
const COMMON_NAME_INSTANCES: i64 = 2000;
const MAX_EVOLUTION_FILES: usize = 8;

/// The renames of the commit `rev` (see `TokenEvolution`), by the history;
/// `source` gives a file's source as of `rev`, for where its old names are
/// left (see `leftovers::name_leftovers`).  And all of its renamed names
/// (see `NameRename`), and how many of them its files have left (see
/// `leftovers::renamed_name_counts`).
fn commit_evolutions(
    history: &crate::hyperblame::token_blame::TreeHistory,
    rev: &str,
    source: &dyn Fn(&str) -> Option<String>,
) -> (Vec<TokenEvolution>, Vec<NameRename>, Vec<NameCounts>) {
    let Some(renames) = crate::hyperblame::explore::commit_renames(history, rev) else {
        return (vec![], vec![], vec![]);
    };
    let scope = |from: &String, to: &String| renames.scopes.contains(&(from.clone(), to.clone()));
    let names: Vec<NameRename> = renames
        .names
        .iter()
        .take(MAX_NAME_RENAMES)
        .map(|(from, to, _)| NameRename {
            from: from.clone(),
            to: to.clone(),
            scope: scope(from, to),
        })
        .collect();
    let froms: Vec<String> = names
        .iter()
        .map(|rename| rename.from.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let counts = crate::hyperblame::leftovers::renamed_name_counts(history, rev, &froms);
    let mut evolutions: Vec<TokenEvolution> = renames
        .names
        .iter()
        .take(MAX_EVOLUTION_NAMES)
        .map(|(from, to, symbols)| {
            let counts = crate::hyperblame::token_history::token_commit_counts(
                history,
                from,
                rev,
                &renames.iso_date,
            )
            .unwrap_or_default();
            let after = counts.after.map(|count| {
                crate::hyperblame::leftovers::name_leftovers(
                    history,
                    rev,
                    rev,
                    from,
                    count,
                    source,
                    &Default::default(),
                )
                .unwrap_or(Leftovers {
                    count,
                    ..Default::default()
                })
            });
            TokenEvolution {
                from: from.clone(),
                to: to.clone(),
                file: false,
                symbols: *symbols,
                changed: counts.changed.map(|(removed, _)| removed),
                now: counts.now,
                after,
                after_stack: None,
                scope: scope(from, to),
            }
        })
        .collect();
    evolutions.extend(
        renames
            .files
            .iter()
            .take(MAX_EVOLUTION_FILES)
            .map(|(from, to)| TokenEvolution {
                from: from.clone(),
                to: to.clone(),
                file: true,
                ..Default::default()
            }),
    );
    (evolutions, names, counts)
}

/// A file's changes in a commit.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FileDiff {
    pub path: String,
    /// Its path before, if it's renamed (or copied).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    /// "added", "removed", "renamed", "copied", "changed", or "binary".
    pub status: String,
    pub hunks: Vec<Hunk>,
}

/// A hunk of a file's changes, with `CONTEXT_LINES` of context.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Hunk {
    pub lines: Vec<HunkLine>,
    /// For a part of a hunk (see `split_hunk`), the new-side line after its
    /// lines in the hunk, where its last lines are if they're removed ones
    /// (see `Hunk::new_range`): ex: a part of only removed lines, between two
    /// others' changes, which has no new-side line of its own (rather than
    /// the file's first line, before its hunk's own).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_new: Option<u32>,
}

/// A line of a hunk: kept (" "), removed ("-"), or added ("+"), with its
/// numbers before and after, and as syntax-highlighted HTML on each side, if
/// it's had (see `add_line_html`; not kept in the view's cache).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HunkLine {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new: Option<u32>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub then_html: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub now_html: Option<String>,
    /// Its blame strips' cells on each side, if its revision's blame is had
    /// (see `add_line_html`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub then_blame: Option<BlameCell>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub now_blame: Option<BlameCell>,
    /// If a later patch of the push changes it (as it is with its patch), that
    /// change, its index in the view's `later` (see `add_later_changes`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub later: Option<usize>,
    /// If its patch moved it here (it's added, and most of its tokens were
    /// lines the patch removes elsewhere; see `add_moved_lines`), where from:
    /// its index in the view's `moved`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved: Option<usize>,
    /// If its patch moved it elsewhere (it's removed, and its tokens are
    /// mostly a moved line's; see `add_moved_lines`), where to: its index in
    /// the view's `moved_to`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved_to: Option<usize>,
    /// If a later patch only removes it, rather than changing it (see
    /// `LaterChange::removed`; not kept).
    #[serde(skip)]
    pub later_removed: bool,
    /// If a later patch changes it, its key there (`line_key`'s, of the line
    /// in that patch's parent), which its rows in its "Changed in" group and
    /// in that patch's hunk have, so that they're shown with it (see
    /// try-review.js's `addLineHover`; not kept).
    #[serde(skip)]
    pub later_line: Option<String>,
    /// In a later patch's removal of a hunk's lines (see `LaterGroup`), it's
    /// a line among them which isn't as that hunk has it, changed by a patch
    /// in between (see `removal_window`; not kept).
    #[serde(skip)]
    pub changed_since: bool,
    /// Whether all of its words (but whitespace) are marked as changed (see
    /// `mark_word_changes`), whose marks' underlines are then fainter, as
    /// the line's tint says as much (see mozsearch.css's `tr-all-marked`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all_marked: bool,
    /// A changed line's lines on the other side of its change which have
    /// words of its, by `mark_word_changes`'s diff of the change's words (for
    /// a removed line, the added lines its words went to, by their new
    /// numbers; for an added line, the removed lines its words came from, by
    /// their old numbers), which are shown with it when it's hovered over (see
    /// `side_html`; not kept).
    #[serde(skip)]
    pub pair_lines: Vec<u32>,
    /// In a "Moved from" group's lines as they were, how many removed lines
    /// before it, among those between the move's sources, aren't shown, as
    /// they weren't moved there (see `moved_source_clusters`), which a row
    /// says (see `side_html`; not kept).
    #[serde(skip)]
    pub gap_before: u32,
    /// Its tokens on each side, by who they are in the history (see
    /// `TokenRun`), and its HTML on each side before `mark_word_changes`'s
    /// marks, for `add_moved_lines` (see `add_line_html`; not kept).
    #[serde(skip)]
    pub then_tokens: Vec<TokenRun>,
    #[serde(skip)]
    pub now_tokens: Vec<TokenRun>,
    #[serde(skip)]
    pub then_plain: Option<String>,
    #[serde(skip)]
    pub now_plain: Option<String>,
}

/// A run of a line's tokens, by who they are in the history: the commit that
/// introduced them, the path they had then, and their indices in the file
/// then (see `hyperblame::page_blame::StripEntry`), which they keep wherever
/// they go, ex: moved to another file (as the token-centric history follows
/// them).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TokenRun {
    pub commit: String,
    pub path: String,
    pub first: u32,
    pub last: u32,
}

/// Where a patch moved lines from (see `add_moved_lines`): its removed lines
/// (the first and last, in `path` as it was), in the hunk whose element is
/// `element` (in the definition `def`, if any), and their code (the first
/// `MOVED_LINES`), for the moved lines' notes in their blame popups (see
/// try-review.js's `addLineNotes`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MovedFrom {
    pub path: String,
    pub first: u32,
    pub last: u32,
    pub element: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub def: Option<String>,
    pub lines: Vec<String>,
    /// If its lines' hunk isn't shown, the commit whose parent has the lines,
    /// for a link to them there: its file is summed up rather than shown
    /// (see `RemovedSummary`), whose element (`element`) is then its
    /// summary's, or its lines all moved within their definition (see
    /// `fold_moved_removals`), whose element is then the definition's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub was: Option<String>,
}

/// Where a patch moved lines to (see `add_moved_lines`), as `MovedFrom` is
/// where from: its added lines (the first and last, in `path` as it is),
/// in the hunk whose element is `element` (in the definition `def`, if any),
/// and their code (the first `MOVED_LINES`), for the removed lines' notes in
/// their blame popups and their hunk's summary of where they went.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MovedTo {
    pub path: String,
    pub first: u32,
    pub last: u32,
    pub element: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub def: Option<String>,
    pub lines: Vec<String>,
}

/// A hunk's lines its patch moved from one place (see `add_moved_lines`): as
/// they were there (removed lines) and as they are here (added lines), with
/// their words' changes marked (see `mark_word_changes`), for the hunk's code
/// against where it moved from.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MovedGroup {
    pub from: MovedFrom,
    pub from_index: usize,
    /// The path of the file it moved from, as it was, for its lines' keys.
    pub then_path: String,
    pub lines: Vec<HunkLine>,
}

/// A later patch's change of a line a patch adds or keeps (see
/// `add_later_changes`): the patch (its index), the id of the element of its
/// hunk changing it, and that hunk's lines it adds (their HTML, the first
/// few), for the line's note in its blame popup (see try-review.js's
/// `addLineNotes`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LaterChange {
    pub patch: usize,
    pub element: String,
    pub lines: Vec<String>,
    /// Whether that patch only removes it (its change's block of changed
    /// lines adds none), rather than changing it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub removed: bool,
}

/// A later patch's change of a hunk's lines (see `add_later_changes`), shown
/// below the hunk (see `later_html`): the patch (its index, and its
/// summary), its hunk changing them (its element), the file as it was and as
/// that patch has it (for its rows' keys), the hunk's lines it changes (the
/// first and last, as the hunk has them), and that hunk's lines changing
/// them, with their change blocks' other lines and a little context (see
/// `later_window`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LaterGroup {
    pub patch: usize,
    pub summary: String,
    /// The patch's label (see `patch_labels`), which its heading shows.
    pub label: String,
    /// Whether that patch is a backout, which its heading says (asuth,
    /// 2026-12-13: a later backout's removal looked like the patch's own).
    pub backout: bool,
    pub element: String,
    pub then_path: String,
    pub path: String,
    pub first: u32,
    pub last: u32,
    pub lines: Vec<HunkLine>,
    /// Whether the later hunk only removes the lines (see
    /// `LaterChange::removed`), rather than changing them.
    pub removed: bool,
    /// Whether the hunk's lines (all of them, its context too) are as its
    /// patch has them until that later patch: none of them changed by a
    /// patch before it (or lost track of), so that a removal of them is of
    /// what the hunk shows (see `later_html`).
    pub intact: bool,
    /// The later changes of the hunk's lines it shows (indices into
    /// `ReviewView::later`, as their lines' `HunkLine::later`).
    pub indices: Vec<usize>,
}

/// A line's blame strip (see `hyperblame::page_blame::StripLine`): its
/// blame's index in the view's `BLAME_INFOS` and its line there (see
/// hyperblame.js's `HyperblameContexts`), its commit (for its color), and
/// its classes and data attributes (`StripLine::strip_attrs`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BlameCell {
    pub ctx: usize,
    pub line: u32,
    pub commit: Option<String>,
    pub classes: String,
    pub data: String,
}

impl Hunk {
    /// Its changed lines' new-side positions (a removed line's is where it
    /// was), first and last.
    fn new_range(&self) -> Option<(u32, u32)> {
        let mut next = None;
        let mut range: Option<(u32, u32)> = None;
        // (Walking back, a removed line's position is the next kept or
        // added line's, or the one after its lines (`next_new`, for a part
        // of a hunk), else the last one's plus one.)
        // (Blank lines, preprocessor conditionals and comments aside, unless
        // they're all it changes, as they're beside its code: ex: the
        // `#ifdef` and `#endif` around a function it adds; see `glue_line`.)
        let mut positions = vec![];
        let mut blank_positions = vec![];
        for line in self.lines.iter().rev() {
            let into = match is_aside(&line.text) {
                true => &mut blank_positions,
                false => &mut positions,
            };
            match line.new {
                Some(new) => {
                    next = Some(new);
                    if line.kind == "+" {
                        into.push(new);
                    }
                }
                None => into.push(
                    next.or(self.next_new)
                        .unwrap_or_else(|| self.last_new() + 1),
                ),
            }
        }
        if positions.is_empty() {
            positions = blank_positions;
        }
        for position in positions {
            range = Some(match range {
                Some((first, last)) => (first.min(position), last.max(position)),
                None => (position, position),
            });
        }
        range
    }

    fn last_new(&self) -> u32 {
        self.lines
            .iter()
            .filter_map(|line| line.new)
            .max()
            .unwrap_or(0)
    }

    /// Its removed lines' old-side numbers, first and last (lines aside as
    /// for `new_range`, unless they're all it changes: ex: not a blank line
    /// it removes from a definition beside lines it adds to another, which
    /// would have the removed definition hold them; see `hunk_entries`).
    fn old_range(&self) -> Option<(u32, u32)> {
        let removed = |blank: bool| -> Vec<u32> {
            self.lines
                .iter()
                .filter(|line| line.kind == "-" && (blank || !is_aside(&line.text)))
                .filter_map(|line| line.old)
                .collect()
        };
        let mut lines = removed(false);
        let changes_code = self
            .lines
            .iter()
            .any(|line| line.kind != " " && !is_aside(&line.text));
        if lines.is_empty() && !changes_code {
            lines = removed(true);
        }
        Some((*lines.iter().min()?, *lines.iter().max()?))
    }

    fn count(&self, kind: &str) -> u32 {
        self.lines.iter().filter(|line| line.kind == kind).count() as u32
    }
}

/// A path in `git diff`'s headers (without its prefix, `--no-prefix`), which
/// git quotes, C style, when it has special characters.
fn diff_path(path: &str) -> String {
    let path = path.trim_end_matches('\t');
    let Some(quoted) = path.strip_prefix('"').and_then(|p| p.strip_suffix('"')) else {
        return path.to_string();
    };
    let mut bytes = vec![];
    let mut chars = quoted.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            let mut buf = [0; 4];
            bytes.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            continue;
        }
        match chars.next() {
            Some('n') => bytes.push(b'\n'),
            Some('t') => bytes.push(b'\t'),
            Some(d @ '0'..='7') => {
                let mut value = d.to_digit(8).unwrap();
                for _ in 0..2 {
                    if let Some(d) = chars.peek().and_then(|c| c.to_digit(8)) {
                        value = value * 8 + d;
                        chars.next();
                    }
                }
                bytes.push(value as u8);
            }
            Some(other) => {
                let mut buf = [0; 4];
                bytes.extend_from_slice(other.encode_utf8(&mut buf).as_bytes());
            }
            None => {}
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The files of `git diff-tree -p --no-prefix` output.
pub fn parse_diff(text: &str) -> Vec<FileDiff> {
    let mut files: Vec<FileDiff> = vec![];
    let mut old = 0u32;
    let mut new = 0u32;
    let mut in_hunk = false;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            // (Its path, if its two halves are the same one, which a file
            // without "---" and "+++" lines, ex: a binary one, needs.)
            let half = rest.len() / 2;
            let path = (rest.len() % 2 == 1
                && rest.is_char_boundary(half)
                && rest.as_bytes()[half] == b' '
                && rest[..half] == rest[half + 1..])
                .then(|| diff_path(&rest[..half]))
                .unwrap_or_default();
            files.push(FileDiff {
                path,
                status: "changed".to_string(),
                ..Default::default()
            });
            in_hunk = false;
            continue;
        }
        let Some(file) = files.last_mut() else {
            continue;
        };
        if in_hunk {
            match line.as_bytes().first() {
                Some(b' ') | Some(b'-') | Some(b'+') => {
                    let kind = &line[..1];
                    let text = line[1..].to_string();
                    let hunk = file.hunks.last_mut().unwrap();
                    let (o, n) = match kind {
                        " " => (Some(old), Some(new)),
                        "-" => (Some(old), None),
                        _ => (None, Some(new)),
                    };
                    if o.is_some() {
                        old += 1;
                    }
                    if n.is_some() {
                        new += 1;
                    }
                    hunk.lines.push(HunkLine {
                        kind: kind.to_string(),
                        old: o,
                        new: n,
                        text,
                        ..Default::default()
                    });
                    continue;
                }
                // ("\ No newline at end of file".)
                Some(b'\\') => continue,
                _ => in_hunk = false,
            }
        }
        if let Some(rest) = line.strip_prefix("@@ -") {
            // ("@@ -a,b +c,d @@ context", the counts optional.)
            let mut parts = rest.split(' ');
            let start = |part: Option<&str>| {
                part.and_then(|p| {
                    p.trim_start_matches('+')
                        .split(',')
                        .next()?
                        .parse::<u32>()
                        .ok()
                })
                .unwrap_or(0)
            };
            old = start(parts.next()).max(1);
            new = start(parts.next()).max(1);
            file.hunks.push(Hunk::default());
            in_hunk = true;
        } else if let Some(path) = line.strip_prefix("rename from ") {
            file.old_path = Some(diff_path(path));
            file.status = "renamed".to_string();
        } else if let Some(path) = line.strip_prefix("copy from ") {
            file.old_path = Some(diff_path(path));
            file.status = "copied".to_string();
        } else if let Some(path) = line
            .strip_prefix("rename to ")
            .or_else(|| line.strip_prefix("copy to "))
        {
            file.path = diff_path(path);
        } else if line.starts_with("new file mode") {
            file.status = "added".to_string();
        } else if line.starts_with("deleted file mode") {
            file.status = "removed".to_string();
        } else if line.starts_with("Binary files ") {
            file.status = "binary".to_string();
        } else if let Some(path) = line.strip_prefix("--- ") {
            if path != "/dev/null" {
                file.path = diff_path(path);
            }
        } else if let Some(path) = line.strip_prefix("+++ ") {
            if path != "/dev/null" {
                file.path = diff_path(path);
            }
        }
    }
    // (Else, a renamed file's is its old one's.)
    for file in &mut files {
        if file.path.is_empty() {
            file.path = file.old_path.clone().unwrap_or_default();
        }
    }
    files.retain(|file| !file.path.is_empty());
    files
}

/// A commit's metadata and its changes from its first parent (with
/// `CONTEXT_LINES` of context), from the tree's git repository.
pub fn commit_diff_data(
    cfg: &crate::file_format::config::Config,
    tree_name: &str,
    rev: &str,
) -> std::result::Result<CommitDiff, &'static str> {
    let tree_config = cfg.trees.get(tree_name).ok_or("Invalid tree")?;
    let git = tree_config.get_git()?;
    let commit = git
        .repo
        .revparse_single(rev)
        .and_then(|object| object.peel_to_commit())
        .map_err(|_| "Bad revision")?;
    let rev = commit.id().to_string();
    let parent = commit.parent_id(0).ok().map(|id| id.to_string());
    // (The system git, as `rev_diff_data` uses.)
    let mut command = std::process::Command::new("git");
    command
        .env("GIT_LITERAL_PATHSPECS", "1")
        .arg("diff-tree")
        .arg("-p")
        .arg("-M")
        .arg("--patience")
        .arg("--no-prefix")
        .arg("--no-commit-id")
        .arg(format!("-U{}", CONTEXT_LINES));
    if parent.is_none() {
        command.arg("--root");
    }
    let output = command
        .arg(&rev)
        .current_dir(tree_config.get_git_path()?)
        .output()
        .map_err(|_| "Diff failed")?;
    if !output.status.success() {
        return Err("Diff failed");
    }
    let author = commit.author();
    let time = commit.time();
    let date = chrono::DateTime::from_timestamp(time.seconds(), 0)
        .map(|date| date.to_rfc3339())
        .unwrap_or_default();
    let mut files = parse_diff(&crate::git_ops::decode_bytes(output.stdout));
    if let (Some(history), Some(parent)) = (&git.history, &parent) {
        files = history_paired(
            files,
            &|path| history.continued_from(commit.id(), path),
            &|old_path, path| {
                pair_diff(
                    tree_config.get_git_path().ok()?,
                    parent,
                    old_path,
                    &rev,
                    path,
                )
            },
        );
    }
    let (evolutions, renames, name_counts) = match &git.history {
        Some(history) => commit_evolutions(history, &rev, &|path| source_at(&git.repo, &rev, path)),
        None => (vec![], vec![], vec![]),
    };
    Ok(CommitDiff {
        rev,
        parent,
        // (As the tree's mailmap names them, as commits' pages and blame
        // popups do.)
        author: git
            .mailmap
            .lookup(author.name().unwrap_or(""), author.email().unwrap_or(""))
            .0
            .to_string(),
        date,
        message: String::from_utf8_lossy(commit.message_bytes()).into_owned(),
        files,
        evolutions,
        renames,
        name_counts,
    })
}

/// The text of `path` in the commit `rev` of `repo`, if it has it and it's
/// UTF-8.
fn source_at(repo: &git2::Repository, rev: &str, path: &str) -> Option<String> {
    let commit = repo.find_commit(git2::Oid::from_str(rev).ok()?).ok()?;
    let entry = commit
        .tree()
        .ok()?
        .get_path(std::path::Path::new(path))
        .ok()?;
    let blob = repo.find_blob(entry.id()).ok()?;
    String::from_utf8(blob.content().to_vec()).ok()
}

/// The most commits a stack whose files leftovers are looked in first may
/// have (see `stack_files_of`).
const MAX_STACK_COMMITS: usize = 100;

/// The files the commits `revs` (a stack's, comma-separated) touched: their
/// changes' paths, from their first parents (old and new paths, of renames),
/// sorted, for looking in them first for a rename's leftovers (see
/// `leftovers::LeftoverSearch::stack_files`).
fn stack_files_of(
    repo: &git2::Repository,
    revs: &str,
) -> std::result::Result<Vec<String>, &'static str> {
    let mut paths = BTreeSet::new();
    for rev in revs
        .split(',')
        .filter(|rev| !rev.is_empty())
        .take(MAX_STACK_COMMITS)
    {
        let commit = repo
            .revparse_single(rev)
            .and_then(|object| object.peel_to_commit())
            .map_err(|_| "Bad revision")?;
        let tree = commit.tree().map_err(|_| "Bad revision")?;
        let parent = commit.parent(0).ok().and_then(|parent| parent.tree().ok());
        let diff = repo
            .diff_tree_to_tree(parent.as_ref(), Some(&tree), None)
            .map_err(|_| "Bad revision")?;
        for delta in diff.deltas() {
            for file in [delta.old_file(), delta.new_file()] {
                if let Some(path) = file.path().and_then(|path| path.to_str()) {
                    paths.insert(path.to_string());
                }
            }
        }
    }
    Ok(paths.into_iter().collect())
}

/// Where the names the commit `renamed_in` renamed are left as of the commit
/// `at` (see `leftovers::rename_leftovers`), by the tree's history, for a
/// review's stack's patches' renames after its last patch (see
/// `add_stack_leftovers`), looking first in all of the files of the stack's
/// commits (`stack`, comma-separated), if it's given; or only `all_of`'s,
/// all of them, looking first in the files a grep of the revision finds it
/// in (see `leftovers::all_name_leftovers`), with which are in the stack's
/// files, for a `leftovers:` query (see cmd_leftovers.rs) and a review's
/// button finding those it didn't (see `leftovers_html`).
pub fn rename_leftovers_data(
    cfg: &crate::file_format::config::Config,
    tree_name: &str,
    renamed_in: &str,
    at: &str,
    all_of: Option<&str>,
    stack: Option<&str>,
) -> std::result::Result<Vec<(String, Leftovers)>, &'static str> {
    let tree_config = cfg.trees.get(tree_name).ok_or("Invalid tree")?;
    let git = tree_config.get_git()?;
    let Some(history) = &git.history else {
        return Ok(vec![]);
    };
    let resolve = |rev: &str| -> std::result::Result<String, &'static str> {
        git.repo
            .revparse_single(rev)
            .and_then(|object| object.peel_to_commit())
            .map(|commit| commit.id().to_string())
            .map_err(|_| "Bad revision")
    };
    let (renamed_in, at) = (resolve(renamed_in)?, resolve(at)?);
    // (A stack whose commits aren't all the tree's is no stack: the
    // leftovers are looked for as if it weren't given.)
    let stack_files = match stack {
        Some(revs) => stack_files_of(&git.repo, revs).unwrap_or_default(),
        None => vec![],
    };
    if let Some(name) = all_of {
        let git_path = tree_config.get_git_path()?.to_string();
        let grep = |name: &str| grep_files(&git_path, &at, name);
        let source = |path: &str| source_at(&git.repo, &at, path);
        // (With their lines' texts, for the `leftovers:` view.)
        return Ok(crate::hyperblame::leftovers::all_name_leftovers(
            history,
            &renamed_in,
            &at,
            name,
            &source,
            &grep,
            &stack_files,
        )
        .map(|leftovers| {
            vec![(
                name.to_string(),
                crate::hyperblame::leftovers::with_line_texts(leftovers, &source),
            )]
        })
        .unwrap_or_default());
    }
    Ok(crate::hyperblame::leftovers::rename_leftovers(
        history,
        &renamed_in,
        &at,
        &|path| source_at(&git.repo, &at, path),
        &stack_files,
    ))
}

/// How long a grep of a revision for a name (see `grep_files`) may take, at
/// most.
const GREP_SECONDS: &str = "30";

/// The files of the revision `rev` of the git repository at `git_path`
/// containing `name` as a word (`git grep -l -w -F`), or none if the grep
/// fails or takes longer than `GREP_SECONDS`.
fn grep_files(git_path: &str, rev: &str, name: &str) -> Vec<String> {
    let Ok(output) = std::process::Command::new("timeout")
        .args([
            GREP_SECONDS,
            "git",
            "grep",
            "-l",
            "-z",
            "-w",
            "-F",
            "-e",
            name,
            rev,
            "--",
        ])
        .current_dir(git_path)
        .output()
    else {
        return vec![];
    };
    let prefix = format!("{}:", rev);
    String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(|path| path.strip_prefix(&prefix).unwrap_or(path).to_string())
        .collect()
}

/// The most of a commit's files whose changes are those from the files the
/// history continued them from (see `history_paired`).
const MAX_HISTORY_PAIRS: usize = 200;

/// A commit's files' changes (git's, `git diff-tree -M`'s) as its history
/// pairs its files: a file the history continued from another file in the
/// commit (see `TreeHistory::continued_from`) which git shows as added (ex: a
/// copy of a file the commit doesn't change, which git only finds with
/// `--find-copies-harder`) or as changed (ex: one of two files whose contents
/// the commit swaps, which git only pairs with `-B`, which shows other files'
/// big changes as whole rewrites) has its changes from that file
/// (`pair_diff`'s): it's renamed if git shows that file as removed (which is
/// then the rename's), or the history continued that file from another too
/// (ex: swapped files), else copied.  `continued_from` gives the path a file
/// was continued from, and `pair_diff` the changes of a pair of files.
pub fn history_paired(
    files: Vec<FileDiff>,
    continued_from: &dyn Fn(&str) -> Option<String>,
    pair_diff: &dyn Fn(&str, &str) -> Option<FileDiff>,
) -> Vec<FileDiff> {
    let mut pairs: HashMap<String, String> = HashMap::new();
    for file in &files {
        if pairs.len() >= MAX_HISTORY_PAIRS {
            break;
        }
        if matches!(file.status.as_str(), "added" | "changed")
            && let Some(old_path) = continued_from(&file.path)
        {
            pairs.insert(file.path.clone(), old_path);
        }
    }
    if pairs.is_empty() {
        return files;
    }
    let removed: HashSet<String> = files
        .iter()
        .filter(|file| file.status == "removed")
        .map(|file| file.path.clone())
        .collect();
    let renamed_from: HashSet<&String> = pairs
        .values()
        .filter(|old_path| removed.contains(*old_path) || pairs.contains_key(*old_path))
        .collect();
    let mut paired = vec![];
    for file in files {
        if file.status == "removed" && renamed_from.contains(&file.path) {
            continue;
        }
        let Some(old_path) = pairs.get(&file.path) else {
            paired.push(file);
            continue;
        };
        // (An identical copy's diff is empty.)
        let mut pair = pair_diff(old_path, &file.path).unwrap_or_default();
        pair.path = file.path;
        pair.old_path = Some(old_path.clone());
        pair.status = if renamed_from.contains(old_path) {
            "renamed"
        } else {
            "copied"
        }
        .to_string();
        paired.push(pair);
    }
    paired
}

/// The changes from `old_path` in `parent` to `path` in `rev`, as
/// `commit_diff_data` gets a commit's (with the system git, and its options),
/// for `history_paired`.
fn pair_diff(
    git_path: &str,
    parent: &str,
    old_path: &str,
    rev: &str,
    path: &str,
) -> Option<FileDiff> {
    let output = std::process::Command::new("git")
        .arg("diff")
        .arg("--patience")
        .arg("--no-prefix")
        .arg(format!("-U{}", CONTEXT_LINES))
        .arg(format!("{}:{}", parent, old_path))
        .arg(format!("{}:{}", rev, path))
        .current_dir(git_path)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(
        parse_diff(&crate::git_ops::decode_bytes(output.stdout))
            .into_iter()
            .next()
            .unwrap_or_default(),
    )
}

/// A hunk of a diff with all of its file as context (ex: the data API's
/// `rev-diff`'s, `git diff-tree -U100000`'s), as the hunks of its changes
/// with `context` lines of context around them.
fn with_context(hunk: &Hunk, context: usize) -> Vec<Hunk> {
    let changed: Vec<usize> = (0..hunk.lines.len())
        .filter(|i| hunk.lines[*i].kind != " ")
        .collect();
    let mut ranges: Vec<(usize, usize)> = vec![];
    for i in changed {
        let (start, end) = (
            i.saturating_sub(context),
            (i + context).min(hunk.lines.len() - 1),
        );
        match ranges.last_mut() {
            Some((_, last)) if start <= *last + 1 => *last = (*last).max(end),
            _ => ranges.push((start, end)),
        }
    }
    ranges
        .into_iter()
        .map(|(start, end)| Hunk {
            lines: hunk.lines[start..=end].to_vec(),
            ..Default::default()
        })
        .collect()
}

/// How many of a review's server calls (its commits' diffs, its files' outline
/// diffs and blames, its renames' leftovers) run at once (as the explore
/// page's outline diffs do; see `format::EXPLORE_OUTLINE_CONCURRENCY`).
const REVIEW_CONCURRENCY: usize = 8;

/// `call` of the server over `items`, each on a task of its own (a local
/// server's calls do their work synchronously, so that, on one task, they run
/// one after the other: bug 1416384's review took 29 s of one core, on
/// config8's 2026-12-12 server, while its other cores were idle), at most
/// `REVIEW_CONCURRENCY` at once, and their results, in `items`' order (`None`
/// for a call which panicked).
async fn concurrently<T, R, F, Fut>(
    server: &(dyn AbstractServer + Send + Sync),
    items: Vec<T>,
    call: F,
) -> Vec<Option<R>>
where
    T: Send + 'static,
    R: Send + 'static,
    F: Fn(Box<dyn AbstractServer + Send + Sync>, T) -> Fut,
    Fut: std::future::Future<Output = R> + Send + 'static,
{
    use futures_util::stream::{self, StreamExt};
    let calls = items.into_iter().map(|item| {
        let task = tokio::spawn(call(server.clonify(), item));
        async move { task.await.ok() }
    });
    stream::iter(calls)
        .buffered(REVIEW_CONCURRENCY)
        .collect()
        .await
}

/// Where a stack's patches' renamed names are left after its last patch
/// (`TokenEvolution::after_stack`), by the server (see
/// `AbstractServer::rename_leftovers`): for each of those patches renaming
/// names (`renamed`: their indices, and their commits, their rebased ones',
/// if they have them, as their diffs are), as of the last patch's commit
/// (`at`), looking first in all of the files of the stack's commits
/// (`stack`, comma-separated; see `leftovers::LeftoverSearch::stack_files`),
/// concurrently, by their indices.  (A review computes them alongside its
/// outline diffs, as they only need its commits' diffs: they were a tenth of
/// bug 1416384's review's time, after them.)
async fn stack_leftovers(
    server: &(dyn AbstractServer + Send + Sync),
    at: Option<String>,
    stack: String,
    renamed: Vec<(usize, String)>,
) -> Vec<(usize, Vec<(String, Leftovers)>)> {
    let Some(at) = at else {
        return vec![];
    };
    let indices: Vec<usize> = renamed.iter().map(|(i, _)| *i).collect();
    let found = concurrently(server, renamed, |server, (_, renamed_in)| {
        let (at, stack) = (at.clone(), stack.clone());
        async move {
            server
                .rename_leftovers(&renamed_in, &at, None, Some(&stack))
                .await
                .ok()
        }
    })
    .await;
    indices
        .into_iter()
        .zip(found)
        .filter_map(|(i, leftovers)| Some((i, leftovers.flatten()?)))
        .collect()
}

/// The stack's patches' leftovers after its last patch (see
/// `stack_leftovers`), on their renames.
fn add_stack_leftovers(patches: &mut [ReviewPatch], found: Vec<(usize, Vec<(String, Leftovers)>)>) {
    for (i, leftovers) in found {
        let Some(patch) = patches.get_mut(i) else {
            continue;
        };
        for evolution in patch.evolutions.iter_mut().filter(|e| !e.file) {
            evolution.after_stack = leftovers
                .iter()
                .find(|(name, _)| *name == evolution.from)
                .map(|(_, leftovers)| leftovers.clone());
        }
    }
}

/// A renamed name's derived names (ex: an include guard's
/// `nsGlobalWindow_h___`, for `nsGlobalWindow`) count as renamed with it, if
/// it has at least this many characters.
const MIN_DERIVED_RENAME_CHARS: usize = 4;

/// The words and punctuation of some lines' text, without their whitespace
/// (so that a rename's realigned lines, or its rewrapped ones, are as
/// they were): each run of identifier characters, and each other character.
fn rename_tokens(lines: &[&str]) -> Vec<String> {
    let word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    let mut tokens = vec![];
    for line in lines {
        let mut current = String::new();
        for c in line.chars() {
            if word(c) {
                current.push(c);
                continue;
            }
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            if !c.is_whitespace() {
                tokens.push(c.to_string());
            }
        }
        if !current.is_empty() {
            tokens.push(current);
        }
    }
    tokens
}

/// The renames which are all of a hunk's changes, if they are (else none):
/// each run of its changed lines has the same words and punctuation on both
/// sides, whitespace aside, but for names of `renames` renamed as they
/// were, or names derived from them (containing them; see
/// `MIN_DERIVED_RENAME_CHARS`) renamed with them, and at least one of its
/// runs has.  (asuth, 2026-12-15, of bug 1416384's patch 3: "It would be
/// critical that any hunks that still included other changes would still be
/// shown in the list".)  Ex: bug 1416384's patch 4's hunks renaming
/// `nsGlobalWindow::` to `nsGlobalWindowInner::` (432 of its 451), but not
/// those declaring `nsGlobalWindowInner` and `nsGlobalWindowOuter` where
/// `nsGlobalWindow` was.
fn hunk_renames(renames: &[NameRename], hunk: &ReviewHunk) -> Vec<NameRename> {
    if renames.is_empty() {
        return vec![];
    }
    let exact: HashMap<(&str, &str), &NameRename> = renames
        .iter()
        .map(|rename| ((rename.from.as_str(), rename.to.as_str()), rename))
        .collect();
    let rename_of = |was: &str, is: &str| -> Option<&NameRename> {
        exact.get(&(was, is)).copied().or_else(|| {
            renames.iter().find(|rename| {
                rename.from.chars().count() >= MIN_DERIVED_RENAME_CHARS
                    && was.contains(rename.from.as_str())
                    && was.replace(rename.from.as_str(), &rename.to) == is
            })
        })
    };
    let mut found: BTreeSet<&NameRename> = BTreeSet::new();
    let mut i = 0;
    let lines = &hunk.lines;
    while i < lines.len() {
        if lines[i].kind == " " {
            i += 1;
            continue;
        }
        let start = i;
        while i < lines.len() && lines[i].kind != " " {
            i += 1;
        }
        let side = |kind: &str| -> Vec<&str> {
            lines[start..i]
                .iter()
                .filter(|line| line.kind == kind)
                .map(|line| line.text.as_str())
                .collect()
        };
        let (was, is) = (rename_tokens(&side("-")), rename_tokens(&side("+")));
        if was.len() != is.len() {
            return vec![];
        }
        for (a, b) in was.iter().zip(&is) {
            if a == b {
                continue;
            }
            match rename_of(a, b) {
                Some(rename) => {
                    found.insert(rename);
                }
                None => return vec![],
            }
        }
    }
    found.into_iter().cloned().collect()
}

/// Its hunks' renames, if they're all of their changes (see
/// `hunk_renames`), by the renames of all of the stack's patches (ex: bug
/// 1416384's patch 4's `nsGlobalWindow::` to `nsGlobalWindowOuter::`, which
/// patches 3 and 5 renamed), each a scope's if it is in any of them.
fn add_rename_only(patches: &mut [ReviewPatch]) {
    let mut renames: BTreeMap<(String, String), bool> = BTreeMap::new();
    for rename in patches.iter().flat_map(|patch| &patch.renames) {
        *renames
            .entry((rename.from.clone(), rename.to.clone()))
            .or_default() |= rename.scope;
    }
    let renames: Vec<NameRename> = renames
        .into_iter()
        .map(|((from, to), scope)| NameRename { from, to, scope })
        .collect();
    for hunk in patches
        .iter_mut()
        .flat_map(|patch| patch.files.iter_mut())
        .flat_map(|file| file.hunks.iter_mut())
    {
        hunk.renames_only = hunk_renames(&renames, hunk);
    }
}

/// A commit's diff from a server without `AbstractServer::commit_diff` of
/// its own (ex: a remote server whose data API is older than its
/// `commit-diff` route): its metadata from `commit_info_json` (its header,
/// parent, date and Phabricator revision), its files from its explore data,
/// and their diffs from `rev_diff`.
pub async fn commit_diff_from_parts(
    server: &(dyn AbstractServer + Send + Sync),
    rev: &str,
) -> Result<CommitDiff> {
    lazy_static! {
        static ref TAG: regex::Regex = regex::Regex::new(r"<[^>]*>").unwrap();
    }
    let text =
        |html: &str| crate::html_escape::unescape_xml(&TAG.replace_all(html, "")).into_owned();
    let info: Value = serde_json::from_str(&server.commit_info_json(rev).await?)?;
    let info = info.get(0).cloned().unwrap_or_default();
    let header = info["header"].as_str().unwrap_or("");
    // (Its summary, then "<br><i>Author <email>, date</i>".)
    let (summary, byline) = header.split_once("<br>").unwrap_or((header, ""));
    let byline = text(byline);
    let author = byline
        .split_once(" <")
        .or_else(|| byline.split_once(", "))
        .map_or(byline.as_str(), |(name, _)| name)
        .trim()
        .to_string();
    let mut message = text(summary).trim().to_string();
    if let Some(phab) = info["phab"].as_str() {
        message.push_str(&format!("\n\nDifferential Revision: {}\n", phab));
    }
    let date = info["date"]
        .as_str()
        .and_then(|date| chrono::DateTime::parse_from_rfc2822(date).ok())
        .map(|date| date.to_rfc3339())
        .unwrap_or_default();
    let explore = server.explore(&[rev.to_string()], None).await?;
    let paths: Vec<String> = explore["file_groups"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|group| group["files"].as_array().into_iter().flatten())
        .filter_map(|file| file["path"].as_str().map(str::to_string))
        .collect();
    let mut files = vec![];
    for path in paths {
        let Some(diff) = server.rev_diff(rev, &path).await? else {
            continue;
        };
        for mut file in parse_diff(&diff.diff) {
            file.hunks = file
                .hunks
                .iter()
                .flat_map(|hunk| with_context(hunk, CONTEXT_LINES))
                .collect();
            files.push(file);
        }
    }
    Ok(CommitDiff {
        rev: rev.to_string(),
        parent: info["parent"].as_str().map(str::to_string),
        author,
        date,
        message,
        files,
        evolutions: vec![],
        renames: vec![],
        name_counts: vec![],
    })
}

// ## The view

/// Where a hunk is presented: interfaces, then definitions, then uses, then
/// tests (see the module's documentation).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Section {
    Idl,
    Definitions,
    Uses,
    Tests,
}

impl Section {
    pub const ALL: [Section; 4] = [
        Section::Idl,
        Section::Definitions,
        Section::Uses,
        Section::Tests,
    ];

    pub fn slug(self) -> &'static str {
        match self {
            Section::Idl => "idl",
            Section::Definitions => "definitions",
            Section::Uses => "uses",
            Section::Tests => "tests",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Section::Idl => "Interfaces",
            Section::Definitions => "Definitions",
            Section::Uses => "Uses",
            Section::Tests => "Tests",
        }
    }

    /// What it has, for its sticky heading.
    pub fn about(self) -> &'static str {
        match self {
            Section::Idl => "its IDL, WebIDL and IPDL, which the code implements",
            Section::Definitions => {
                "its headers, and the definitions it adds or whose declarations it changes, before their uses"
            }
            Section::Uses => "its other changes, in what the definitions' users do",
            Section::Tests => "its tests, last",
        }
    }
}

/// What a landed stack's review is of (see `landed_review_name`): the bugs or
/// Phabricator revisions (`kind`, "bug" or "phab", and their `keys`, ex:
/// "1975601" or "D123456") whose commits it has, as their explore page has
/// them (see `format::explore_page_data`), and what else that page says: the
/// keys no commit mentions, and their commits on other branches (ex: uplifts
/// to beta), each with its tree's link.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LandedOf {
    pub kind: String,
    pub keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub other_branches: Vec<OtherBranch>,
    /// If it bounced (its commits were backed out and landed again), how,
    /// as its review shows only its final landing (see `Bounces`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounces: Option<Bounces>,
    /// The pushes its (final landing's) commits landed in, if the tree knows
    /// (see `LandedPush`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pushes: Vec<LandedPush>,
}

/// A push which a landed stack's commits landed in (see
/// `format::explore_pushes`), for its review's note saying so, with what else
/// landed in it (asuth, 2026-12-16: "The one level of hierarchy that is
/// potentially interesting is when we have multiple bugs referenced for a
/// single landing that contained them all"), and links to its own review
/// (`/{tree}/explore/push/{key}`), Treeherder's push (by its last commit's hg
/// revision) and its pushlog: its key, repo (hg.mozilla.org's path, ex:
/// "integration/autoland"), ID, date, pusher (if known; since the git
/// migration, the lander), last commit (git's and hg's), the stack's
/// commits in it, its other commits (up to `format::MAX_PUSH_COMMITS`, and
/// how many more), and its Lando landing job, if found (see
/// `crate::lando`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LandedPush {
    pub key: String,
    pub repo: String,
    pub id: u64,
    pub pushed: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub user: String,
    pub tip: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub hg_tip: String,
    pub revs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub others: Vec<PushCommit>,
    #[serde(default)]
    pub more: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lando: Option<crate::lando::LandoLanding>,
    /// A Phabricator revision of its commits (the stack's first, if any), for
    /// finding its Lando job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phab: Option<u64>,
}

/// One of a push's other commits (see `LandedPush`): its revision, summary,
/// bugs, Phabricator revision and whether it's a backout.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PushCommit {
    pub rev: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bugs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phab: Option<u64>,
    #[serde(default)]
    pub backout: bool,
}

/// The pushes of an explore page's data (see `format::explore_pushes`) which
/// `stack`'s commits are in, with those commits and the others.
fn landed_pushes(data: &Value, stack: &[String]) -> Vec<LandedPush> {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    data["pushes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|push| {
            let commits: Vec<PushCommit> = push["commits"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|commit| PushCommit {
                    rev: text(&commit["rev"]),
                    summary: text(&commit["summary"]),
                    bugs: commit["bugs"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(text)
                        .collect(),
                    phab: commit["phab"].as_u64(),
                    backout: commit["backout"].as_bool().unwrap_or(false),
                })
                .collect();
            let (revs, others): (Vec<PushCommit>, Vec<PushCommit>) = commits
                .into_iter()
                .partition(|commit| stack.contains(&commit.rev));
            let phab = revs
                .iter()
                .chain(others.iter())
                .find_map(|commit| commit.phab);
            // (A push of the stack's bounced landings', but not its final
            // one's.)
            if revs.is_empty() {
                return None;
            }
            Some(LandedPush {
                key: text(&push["key"]),
                repo: text(&push["repo"]),
                id: push["id"].as_u64().unwrap_or(0),
                pushed: text(&push["pushed"]),
                user: text(&push["user"]),
                tip: text(&push["tip"]),
                hg_tip: text(&push["hg_tip"]),
                revs: revs.into_iter().map(|commit| commit.rev).collect(),
                others,
                more: push["more"].as_u64().unwrap_or(0) as usize,
                lando: None,
                phab,
            })
        })
        .collect()
}

/// A bounced landed stack's landings (see `landed_stack`), as its review's
/// notes say them (asuth, 2026-12-13, of bug 1417837's: "the ideal thing for
/// us to do is only to show the final landed stack and to have some prose at
/// the top of the page like "This stack bounced N times; this page shows the
/// final landing.  The following patches evolved or were added during the
/// re-landings:""): how many backouts there were, how many landings, and its
/// final landing's patches which were added after the first landing or
/// changed since (see `PatchLandings`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Bounces {
    pub backouts: usize,
    pub landings: usize,
    pub patches: Vec<PatchLandings>,
}

/// A final landing's patch's landings (see `Bounces`): its index in the
/// review's patches, the landing it was added in, the one in which it was
/// first as it finally is (both 1-based), and the version of it before that
/// one, if any (its revision and its landing), with how many of its diff's
/// changed lines (added or removed) that one's doesn't have, and how many of
/// that one's it doesn't (for the inter-diff's link).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PatchLandings {
    pub patch: usize,
    pub added: usize,
    pub stable: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<(String, usize)>,
    #[serde(default)]
    pub lines: (u32, u32),
}

/// A landed stack's commits' landings (see `landed_stack`), before their
/// diffs are compared (see `bounces`): how many backouts and landings, and
/// for each of its final landing's commits, its landing and its earlier
/// versions' (backed out commits of the same summary): their revisions and
/// landings, oldest first.
struct Landings {
    backouts: usize,
    landings: usize,
    versions: Vec<(usize, Vec<(String, usize)>)>,
}

/// A diff's changed lines, by file, for comparing a patch's versions (see
/// `bounces`): each file's path and its lines' kinds and texts, in order.
fn changed_lines(diff: &CommitDiff) -> Vec<(String, String, String)> {
    diff.files
        .iter()
        .flat_map(|file| {
            file.hunks.iter().flat_map(move |hunk| {
                hunk.lines
                    .iter()
                    .filter(|line| line.kind == "+" || line.kind == "-")
                    .map(move |line| (file.path.clone(), line.kind.clone(), line.text.clone()))
            })
        })
        .collect()
}

/// A bounced stack's `Bounces`, by its final landing's patches' diffs
/// (`diffs`, the review's) and their earlier versions' (`landings`): each
/// patch's first landing as it finally is (the first version whose changed
/// lines are its), and the version before it, with how many lines it adds and
/// removes past it; but not the patches as they first landed.
async fn bounces(
    server: &(dyn AbstractServer + Send + Sync),
    diffs: &[CommitDiff],
    landings: Landings,
) -> Bounces {
    let earlier: Vec<String> = landings
        .versions
        .iter()
        .flat_map(|(_, versions)| versions.iter().map(|(rev, _)| rev.clone()))
        .collect();
    let fetched = concurrently(server, earlier.clone(), |server, rev| async move {
        server
            .commit_diff(&rev)
            .await
            .ok()
            .map(|diff| changed_lines(&diff))
    })
    .await;
    let earlier: HashMap<String, Vec<(String, String, String)>> = earlier
        .into_iter()
        .zip(fetched)
        .filter_map(|(rev, lines)| Some((rev, lines.flatten()?)))
        .collect();
    let mut patches = vec![];
    for (patch, ((landing, versions), diff)) in landings.versions.iter().zip(diffs).enumerate() {
        let added = versions.first().map_or(*landing, |(_, landing)| *landing);
        if added == 1 && versions.is_empty() {
            continue;
        }
        let finally = changed_lines(diff);
        // (Its first version as it finally is, and the one before it.)
        let first_final = versions
            .iter()
            .position(|(rev, _)| earlier.get(rev) == Some(&finally));
        let (stable, previous) = match first_final {
            Some(0) => (versions[0].1, None),
            Some(i) => (versions[i].1, Some(versions[i - 1].clone())),
            None => (*landing, versions.last().cloned()),
        };
        if added == 1 && stable == 1 {
            continue;
        }
        let lines = previous
            .as_ref()
            .and_then(|(rev, _)| earlier.get(rev))
            .map_or((0, 0), |before| {
                fn count(
                    lines: &[(String, String, String)],
                ) -> HashMap<&(String, String, String), i64> {
                    let mut counts: HashMap<&(String, String, String), i64> = HashMap::new();
                    for line in lines {
                        *counts.entry(line).or_default() += 1;
                    }
                    counts
                }
                let (before, after) = (count(before), count(&finally));
                let more =
                    |a: &HashMap<&(String, String, String), i64>,
                     b: &HashMap<&(String, String, String), i64>| {
                        a.iter()
                            .map(|(line, n)| (n - b.get(line).copied().unwrap_or(0)).max(0))
                            .sum::<i64>() as u32
                    };
                (more(&after, &before), more(&before, &after))
            });
        patches.push(PatchLandings {
            patch,
            added,
            stable,
            previous,
            lines,
        });
    }
    Bounces {
        backouts: landings.backouts,
        landings: landings.landings,
        patches,
    }
}

/// A commit's summary as its relandings have it too: without its bug number
/// and its reviewers, approvals and other trailing annotations (ex: "Bug 1
/// part 2: Fix it. r=me" and "Bug 1 - Part 2 - Fix it r=me,you a=you" are
/// "part 2: fix it").
fn reland_key(summary: &str) -> String {
    lazy_static! {
        static ref BUG: regex::Regex = regex::Regex::new(r"(?i)^\s*bug\s*\d+\s*[-:,]?\s*").unwrap();
        static ref TAIL: regex::Regex =
            regex::Regex::new(r"(?i)[\s;,.]*(\b[ra][=?]\S*[\s,]*|\bDONTBUILD\b|\(.*?\))*$")
                .unwrap();
    }
    let summary = BUG.replace(summary, "");
    let summary = TAIL.replace(&summary, "");
    summary
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The most characters of a patch's label (see `patch_labels`), past which
/// it's cut short (at a clause's end, or else a word's).
const PATCH_LABEL_CHARS: usize = 72;

/// Short labels of a stack's patches, from their commits' summaries (in
/// order), for the review's notes of a patch ("Changed in patch 4 “...”") and
/// its Patch facet, rather than their bare numbers, with the summaries in
/// full on hover (asuth, 2026-12-15: "distill a useful 'concise' label for the
/// patches that can provide more context than the patch number").  Without
/// what's boilerplate: a leading bug number ("Bug 1416384 - "), part numbers
/// ("Part 2a: ", "(part 1/3)"), trailing reviewers, approvals and flags
/// (", r=smaug", " a=me", " DONTBUILD"), and bug numbers in parentheses (a
/// backout's "(bug 1416384)"); and, if there's more than one patch, the words
/// all of them begin with, up to a clause's end (ex: the bug's summary, which
/// Mozilla's patches often repeat, "Implement the Foo API, part 1: add the
/// IDL"), or end with, from a parenthesis or dash on.  Cut short at
/// `PATCH_LABEL_CHARS`.  A summary which is all boilerplate keeps its own
/// words, without its bug number (or nothing, if it has none, for "Patch N").
pub fn patch_labels(summaries: &[&str]) -> Vec<String> {
    lazy_static! {
        static ref BUG: regex::Regex = regex::Regex::new(
            r"(?i)^\s*\[?bugs?\s*#?\d+(?:\s*(?:,|and|&|/)\s*(?:bug\s*)?#?\d+)*\]?\s*[-–—:,.;]*\s*"
        )
        .unwrap();
        static ref PART: regex::Regex = regex::Regex::new(
            r"(?i)^part\s+\d+[a-z]?(?:\s*(?:/|of)\s*\d+)?\s*[:.)\-–—,]*\s*"
        )
        .unwrap();
        static ref PART_ANYWHERE: regex::Regex = regex::Regex::new(
            r"(?i)\s*[(\[]part\s+\d+[a-z]?(?:\s*(?:/|of)\s*\d+)?[)\]]"
        )
        .unwrap();
        static ref BUG_REFS: regex::Regex = regex::Regex::new(
            r"(?i)\s*\(bugs?\s*\d+(?:\s*(?:,|and|&)\s*(?:bug\s*)?\d+)*\)"
        )
        .unwrap();
        static ref FLAG: regex::Regex = regex::Regex::new(
            r"^,?(?:(?i:r|sr|a|ra|f|dsr|ui-r|ux-r|data-r)[=?][A-Za-z#][^\s]*|DONTBUILD|CLOSED|TREE)[,;.]*$"
        )
        .unwrap();
    }
    let trim_delimiters = |text: &str| -> String {
        text.trim_start_matches(|c: char| c.is_whitespace() || ",;:-–—".contains(c))
            .trim_end_matches(|c: char| c.is_whitespace() || ",;:-–—.".contains(c))
            .to_string()
    };
    // (Each summary's own boilerplate.)
    let stripped: Vec<String> = summaries
        .iter()
        .map(|summary| {
            let mut text = summary.trim().to_string();
            loop {
                let next = BUG.replace(&text, "").to_string();
                if next == text {
                    break;
                }
                text = next;
            }
            let mut words: Vec<&str> = text.split_whitespace().collect();
            while words.len() > 1 && words.last().is_some_and(|word| FLAG.is_match(word)) {
                words.pop();
            }
            let text = words.join(" ");
            let text = PART.replace(&text, "");
            let text = PART_ANYWHERE.replace_all(&text, "");
            let text = BUG_REFS.replace_all(&text, "");
            trim_delimiters(&text)
        })
        .collect();
    // (The words they all begin or end with, as a clause.)
    let ends_clause = |word: &str| word.ends_with([':', '.', ',', ';', '-', '–', '—']);
    let words: Vec<Vec<&str>> = stripped
        .iter()
        .map(|s| s.split_whitespace().collect())
        .collect();
    let (mut prefix, mut suffix) = (0, 0);
    if words.len() > 1 {
        let shortest = words.iter().map(Vec::len).min().unwrap_or(0);
        let common = (0..shortest)
            .take_while(|&k| words.iter().all(|w| w[k] == words[0][k]))
            .count()
            .min(shortest.saturating_sub(1));
        prefix = (1..=common)
            .rev()
            .find(|&k| ends_clause(words[0][k - 1]))
            .unwrap_or(0);
        let common_end = (0..shortest - prefix)
            .take_while(|&k| {
                words
                    .iter()
                    .all(|w| w[w.len() - 1 - k] == words[0][words[0].len() - 1 - k])
            })
            .count()
            .min((shortest - prefix).saturating_sub(1));
        suffix = (1..=common_end)
            .rev()
            .find(|&k| {
                let first = words[0][words[0].len() - k];
                first.starts_with(['(', '[']) || matches!(first, "-" | "–" | "—")
            })
            .unwrap_or(0);
    }
    stripped
        .iter()
        .zip(&words)
        .zip(summaries)
        .map(|((stripped, words), summary)| {
            let text = match prefix > 0 || suffix > 0 {
                true => {
                    let text = trim_delimiters(&words[prefix..words.len() - suffix].join(" "));
                    trim_delimiters(&PART.replace(&text, ""))
                }
                false => stripped.clone(),
            };
            let text = match text.is_empty() {
                true => trim_delimiters(&BUG.replace(summary.trim(), "")),
                false => text,
            };
            shorten_label(&text, PATCH_LABEL_CHARS)
        })
        .collect()
}

/// `text`, cut short to at most `limit` characters (and an ellipsis), if it's
/// longer: at the last clause's end past a third of them (before ", ", "; ",
/// ": ", " (" or " - "), or else the last word's.
fn shorten_label(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let end = text
        .char_indices()
        .nth(limit)
        .map_or(text.len(), |(i, _)| i);
    let head = &text[..end];
    let clause = [", ", "; ", ": ", " (", " - ", " – ", " — "]
        .iter()
        .filter_map(|delimiter| head.rfind(delimiter))
        .filter(|&at| text[..at].chars().count() >= limit / 3)
        .max();
    let cut = clause
        .or_else(|| head.rfind(' ').filter(|&at| at > 0))
        .unwrap_or(end);
    format!(
        "{}…",
        text[..cut].trim_end_matches(|c: char| c.is_whitespace() || ",;:-–—(".contains(c))
    )
}

/// A landed stack's commit, for its landings (see `landings`): its revision,
/// summary, whether it's a backout, which earlier ones it backs out, and its
/// Phabricator revision, if its message links one.
type StackCommit = (String, String, bool, Vec<String>, Option<u64>);

/// Whether two commits of a landed stack are versions of the same patch (one
/// relanding the other): their Phabricator revisions are, if both link one
/// (as commits landed through Lando do, whatever their summaries became,
/// ex: a part renumbered or reworded), else their summaries are (see
/// `reland_key`).  (asuth, 2026-12-15: "don't all commit messages that
/// landed via phabricator/lando explicitly have that information in the
/// commit message?")
fn same_patch(a: &StackCommit, b: &StackCommit) -> bool {
    match (a.4, b.4) {
        (Some(a), Some(b)) => a == b,
        _ => reland_key(&a.1) == reland_key(&b.1),
    }
}

/// A landed stack's commits' landings (`commits`, oldest first; see
/// `StackCommit`): a backout ends a landing, and the next commit which isn't
/// one starts the next; a backed out commit is dead (until a backout of its
/// backout); the final landing is the commits alive at the end, and each's
/// earlier versions are the dead commits of the same patch (see
/// `same_patch`).  None if no backout backed out any of them, or if none is
/// alive at the end.
fn landings(commits: &[StackCommit]) -> Option<(Vec<usize>, Landings)> {
    let mut alive = vec![false; commits.len()];
    let mut landing_of = vec![0usize; commits.len()];
    let mut landing = 1;
    let mut after_backout = false;
    let mut backouts = 0;
    let index: HashMap<&str, usize> = commits
        .iter()
        .enumerate()
        .map(|(i, (rev, _, _, _, _))| (rev.as_str(), i))
        .collect();
    for (i, (_, _, backout, backs_out, _)) in commits.iter().enumerate() {
        if !*backout {
            if after_backout {
                landing += 1;
                after_backout = false;
            }
            alive[i] = true;
            landing_of[i] = landing;
            continue;
        }
        if backs_out.is_empty() {
            continue;
        }
        backouts += 1;
        after_backout = true;
        for rev in backs_out {
            let Some(&j) = index.get(rev.as_str()) else {
                continue;
            };
            match commits[j].2 {
                // (A backout of a backout lands its commits again.)
                true => {
                    for rev in &commits[j].3 {
                        if let Some(&k) = index.get(rev.as_str()) {
                            alive[k] = true;
                        }
                    }
                }
                false => alive[j] = false,
            }
        }
    }
    if backouts == 0 {
        return None;
    }
    let finals: Vec<usize> = (0..commits.len())
        .filter(|&i| alive[i] && !commits[i].2)
        .collect();
    // (A stack backed out and not landed again has no final landing: its
    // review shows all of its commits, as before.)
    if finals.is_empty() {
        return None;
    }
    let versions = finals
        .iter()
        .map(|&i| {
            let earlier: Vec<(String, usize)> = (0..i)
                .filter(|&j| !alive[j] && !commits[j].2 && same_patch(&commits[i], &commits[j]))
                .map(|j| (commits[j].0.clone(), landing_of[j]))
                .collect();
            (landing_of[i], earlier)
        })
        .collect();
    Some((
        finals,
        Landings {
            backouts,
            landings: landing,
            versions,
        },
    ))
}

/// the tree whose pages have it, and its commits (their revisions and
/// summaries).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct OtherBranch {
    pub branch: String,
    pub tree: String,
    pub commits: Vec<(String, String)>,
}

/// The most bugs or Phabricator revisions a landed stack's review is of, as
/// their explore page has (see `format::explore_page_data`).
const MAX_LANDED_KEYS: usize = 10;

/// A landed stack's review's name, if `name` is one's: `bug/` and bugs'
/// numbers, or `phab/` and Phabricator revisions' (`D` and their numbers),
/// comma-separated (ex: `bug/1975601`, `phab/D123,D124`), at most
/// `MAX_LANDED_KEYS` of them, whose commits it has (as their explore page,
/// `/{tree}/explore/{kind}/{keys}`, has them), or `push/` and a push's key
/// (ex: `push/autoland-172898`; see `commit_index::push_key`), whose commits
/// it has.  Its keys' case is theirs (`D`), whatever the name's is (ex: a
/// query's, lowercased).
pub fn landed_review_name(name: &str) -> Option<String> {
    let (kind, keys) = name.trim().split_once('/')?;
    if kind.eq_ignore_ascii_case("push") {
        let key = keys.to_ascii_lowercase();
        crate::commit_index::parse_push_key(&key)?;
        return Some(format!("push/{}", key));
    }
    let number = |key: &str| {
        (1..=9).contains(&key.len())
            && key.bytes().all(|b| b.is_ascii_digit())
            && !key.starts_with('0')
    };
    let keys: Vec<String> = match kind.to_ascii_lowercase().as_str() {
        "bug" => keys
            .split(',')
            .map(|key| number(key).then(|| key.to_string()))
            .collect::<Option<_>>()?,
        "phab" => keys
            .split(',')
            .map(|key| {
                let number_part = key.strip_prefix('D').or_else(|| key.strip_prefix('d'))?;
                number(number_part).then(|| format!("D{}", number_part))
            })
            .collect::<Option<_>>()?,
        _ => return None,
    };
    if keys.is_empty() || keys.len() > MAX_LANDED_KEYS {
        return None;
    }
    Some(format!("{}/{}", kind.to_ascii_lowercase(), keys.join(",")))
}

/// The path of a review's page in its tree, which is also its stack context
/// (ex: for its hunks' links; see `try_import::stack_push`): a try push's
/// (`try/hg/{push}`; see `try_import::push_url_path`), or a landed stack's,
/// its explore page's (`explore/{kind}/{keys}`).
pub fn review_stack_path(name: &str) -> String {
    match landed_review_name(name) {
        Some(landed) => format!("explore/{}", landed),
        None => crate::try_import::push_url_path(name),
    }
}

/// How a review's page names what it's of, as `try_import::push_label` does
/// a try push: ex: ("try push", "abcdef012345"), ("bug", "1975601"), or
/// ("revisions", "D123, D124").
pub fn review_label(name: &str) -> (String, String) {
    match landed_review_name(name)
        .as_deref()
        .and_then(|name| name.split_once('/'))
    {
        Some(("push", key)) => match crate::commit_index::parse_push_key(key) {
            Some((repo, id)) => (format!("{} push", repo), id.to_string()),
            None => ("push".to_string(), key.to_string()),
        },
        Some((kind, keys)) => {
            let many = keys.contains(',');
            let what = match (kind, many) {
                ("bug", false) => "bug",
                ("bug", true) => "bugs",
                (_, false) => "revision",
                (_, true) => "revisions",
            };
            (what.to_string(), keys.replace(',', ", "))
        }
        None => {
            let (what, short) = crate::try_import::push_label(name);
            (what.to_string(), short)
        }
    }
}

/// A try push's review view, or a landed stack's (see `landed_review_name`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReviewView {
    /// What it's of: the try push (its name; see `try_import::normalize_push`)
    /// or the landed stack (`bug/123`, `phab/D123`; see
    /// `landed_review_name`).
    pub push: String,
    /// The review's key (see review-state.js): `{tree}/try/{push}`, or a
    /// landed stack's `{tree}/explore/{kind}/{keys}`.
    pub key: String,
    /// What the review is of, for finding it later: `["rev", hash]`,
    /// `["bug", n]`, `["phab", n]`.
    pub indices: Vec<Value>,
    pub patches: Vec<ReviewPatch>,
    /// The patches' groups (see `group_patches`).
    #[serde(default)]
    pub groups: Vec<PatchGroup>,
    /// The push's commits which only select try's tasks, left out.
    pub task_selections: usize,
    /// Whether the push's stack has more commits than the view.
    pub truncated: bool,
    /// What its page said of its semantic analysis (see `try_import::TryPush`):
    /// the head of its stack rebased onto the indexed revision, whose pages
    /// have it, or why its import's analysis failed; the trunk's revisions it
    /// has besides the stack; and the commits that have landed, which it
    /// leaves out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_failure: Option<crate::try_import::SemanticFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_trunk: Option<crate::try_import::SemanticTrunk>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub landed: Vec<crate::try_import::LandedCommit>,
    /// If it's a landed stack's: of which bugs or Phabricator revisions, and
    /// what of them its explore page says (see `LandedOf`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landed_of: Option<LandedOf>,
    /// If the push's semantic analysis is still waiting or running (see
    /// `try_import::Phase`), what its page says of it (see
    /// `semantic_pending_note`; such a view isn't cached).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_pending: Option<String>,
    /// Its groups' parts of the push's slicing, for their diagrams (see
    /// `add_slicing`; not kept in the view's cache).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slicing: Option<ReviewSlicing>,
    /// Its code's symbols' SYM_INFO, now (the indexed revision's) and patched
    /// (the push's rebased head's), as `{"now": ..., "patched": ...}`, and
    /// its blames' infos, for the page's `SYM_INFOS` and `BLAME_INFOS` (see
    /// `add_line_html`; not kept in the view's cache).
    #[serde(skip)]
    pub sym_infos: Option<Value>,
    #[serde(skip)]
    pub blame_infos: Vec<Value>,
    /// The later patches' changes of the lines patches add or keep (see
    /// `add_later_changes`; not kept in the view's cache).
    #[serde(skip)]
    pub later: Vec<LaterChange>,
    /// Where the patches moved lines from (see `add_moved_lines`; not kept
    /// in the view's cache).
    #[serde(skip)]
    pub moved: Vec<MovedFrom>,
    /// Where the patches moved lines to (see `add_moved_lines`; not kept in
    /// the view's cache).
    #[serde(skip)]
    pub moved_to: Vec<MovedTo>,
    /// The SYM_INFO of its block diagrams' nodes (see `GroupSlicing::block`),
    /// as the page's script's JSON (not kept in the view's cache).
    #[serde(skip)]
    pub block_sym_info: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ReviewPatch {
    /// Its part's id: `p:<rev>`.
    pub id: String,
    pub rev: String,
    /// The commit whose code the review shows: its commit in the push's
    /// stack rebased onto the indexed revision, if it has one (see
    /// `rebased_commits`), else itself.  And that one's parent, its files'
    /// "then" (see `add_line_html`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shown: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    pub summary: String,
    /// Its commit message's lines after its summary's (see `message_body`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    pub author: String,
    pub date: String,
    pub backout: bool,
    pub bugs: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phab: Option<u64>,
    pub files: Vec<ReviewFile>,
    /// How many of its files it leaves out (over `MAX_FILES`).
    #[serde(default)]
    pub files_left_out: usize,
    /// Its renames (see `TokenEvolution`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evolutions: Vec<TokenEvolution>,
    /// All of its renamed names, and how many of them its files have left
    /// (see `CommitDiff::renames`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub renames: Vec<NameRename>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub name_counts: Vec<NameCounts>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReviewFile {
    /// Its part's id: `f:<rev>:<path>`.
    pub id: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    pub status: String,
    pub path_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subsystem: Option<String>,
    /// The classes and functions its hunks are in, and the classes those
    /// functions are in, in the file's order.
    pub defs: Vec<ReviewDef>,
    pub hunks: Vec<ReviewHunk>,
    /// Whether its hunks were cut (over `MAX_FILE_LINES` lines).
    #[serde(default)]
    pub truncated: bool,
    /// If it's removed and has more than `REMOVED_FILE_SUMMARY_LINES`
    /// lines, its summary, which takes its hunks' place (see
    /// `RemovedSummary`; made by `add_line_html`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed: Option<RemovedSummary>,
    /// If it's renamed, and its patch removes other files of its name, how
    /// alike they are (see `add_rename_rivals`; not kept).
    #[serde(skip)]
    pub rivals: Option<RenameRivals>,
    /// Its definitions in the file as it was (its outline diff's, with their
    /// lines there; not declarations), as (first line, last line, pretty
    /// name), for naming where lines moved from in it, if their hunk isn't in
    /// one (ex: a removed file's one hunk; see `add_moved_lines`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub old_defs: Vec<(u32, u32, String)>,
    /// If its patch moved some of its definitions out of their order (see
    /// `def_reorders`), its definitions on both sides, for its outline's
    /// reorder summary (see `reorder_html`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reorders: Vec<DefPlace>,
    /// If it's removed, and its patch renames another file to a file of its
    /// name instead: that file's path, and how alike it is (see
    /// `add_rename_rivals`; not kept).
    #[serde(skip)]
    pub rival_of: Option<(String, Rival)>,
}

/// A file of a rename (see `RenameRivals`): its path, its lines, and how alike
/// the renamed file is (the share of their lines a line diff matches, of
/// both's; see `similar::TextDiff::ratio`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rival {
    pub path: String,
    pub lines: usize,
    pub alike: f32,
}

/// A rename whose patch removes other files of its name (ex: mozsearch's pull
/// request 1161's Cargo.lock, renamed from
/// scripts/web-analyze/wasm-css-analyzer/Cargo.lock, while it removes
/// tools/Cargo.lock), whose choice of which file it renamed the diff made by
/// their likeness (git's rename detection), for its heading to say how alike
/// they are (asuth, 2026-12-12: "how similar those files were before the
/// patch and also whether it's actually the case that the files were
/// identical and so the choice of which is a rename and which is a deletion
/// is arbitrary"): its lines, and the file it's renamed from's and the
/// others' (at most `MAX_RENAME_RIVALS`, of at most `MAX_RIVAL_BYTES`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RenameRivals {
    pub lines: usize,
    pub from: Rival,
    pub removed: Vec<Rival>,
}

const MAX_RENAME_RIVALS: usize = 4;
const MAX_RIVAL_BYTES: usize = 4_000_000;

impl ReviewFile {
    /// Whether it's summed up rather than shown (see `RemovedSummary`): it's
    /// removed, and has more than `REMOVED_FILE_SUMMARY_LINES` lines.
    fn summarized(&self) -> bool {
        self.removed.is_some()
            || (self.status == "removed"
                && self.hunks.iter().map(|hunk| hunk.removed).sum::<u32>()
                    > REMOVED_FILE_SUMMARY_LINES)
    }

    /// The sections it's in: its hunks', or its summary's.
    fn sections(&self) -> BTreeSet<Section> {
        self.hunks
            .iter()
            .map(|hunk| hunk.section)
            .chain(self.removed.as_ref().map(|summary| summary.section))
            .collect()
    }
}

/// A removed file's summary, which takes its hunks' place (see
/// `ReviewFile::summarized`): how many lines it had (a link to it as it was
/// has them), and where they went, by who their tokens are in the history
/// (see `TokenRun`), which follows them where they go: to the files earlier
/// patches copied it to (as they are with its patch, ex: bug 1416384's patch
/// 1's copies, which have all of patch 2a's removed nsGlobalWindow.cpp), and
/// to the hunks its patch moved them to (see `add_moved_lines`), as a
/// file's split up, or merged into another, which git doesn't call a rename
/// (ex: bug 1410346's U2FManager.cpp, merged into U2F.cpp).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RemovedSummary {
    /// The section its hunks were in (its first's).
    pub section: Section,
    pub lines: u32,
    /// How many of its lines have tokens the history has (not blank lines,
    /// and none without the history's blame, ex: a remote server's view),
    /// whose whereabouts the summary knows.
    pub known: u32,
    /// Its known lines in any of its copies or moved: elsewhere.
    pub elsewhere: u32,
    pub copies: Vec<RemovedCopy>,
    pub moves: Vec<RemovedMove>,
    /// Its known lines which didn't go elsewhere, as ranges of its lines (the
    /// first `SUMMARY_PLACES`; blank lines between them don't split them),
    /// and how many more ranges there are: the code to look at in it, which
    /// the patch only removes (or which the history doesn't follow, ex: a
    /// copy's license header, which the history doesn't follow from file to
    /// file).
    pub rest: Vec<(u32, u32)>,
    pub rest_more: usize,
    /// Those more ranges (at most `MAX_REST_LINKED`), for one link to all of
    /// them, and one to all of its known lines which didn't go elsewhere,
    /// with the others (the file's page marks them all; asuth, 2026-12-12:
    /// "it could be nice for "other 62 lines" to be a single link that marks
    /// all of the regions at once").
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rest_beyond: Vec<(u32, u32)>,
    /// Its lines without tokens the history follows, so whose whereabouts
    /// it doesn't know, which the summary counts too, so that it accounts
    /// for all of its lines (asuth, 2026-12-13, of bug 1417837's
    /// aboutReader.css, whose 62 such lines it didn't mention): its blank
    /// lines, and its others (ex: a lone "}", whose punctuation the history
    /// doesn't follow), with the first of those.
    #[serde(default)]
    pub blank_lines: u32,
    #[serde(default)]
    pub untracked_lines: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub untracked_example: Option<String>,
    /// Its known lines which are boilerplate (license headers and modelines,
    /// by the history's tokens' classes; see `boilerplate_lines`) and didn't
    /// go elsewhere, which the history only follows from file to file into
    /// verbatim copies (see `hyperblame::inference`'s
    /// `detach_foreign_boilerplate`), so that they
    /// aren't the rest's, nor counted in the copies' shares: as ranges (the
    /// first `SUMMARY_PLACES`), and how many lines.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub boilerplate: Vec<(u32, u32)>,
    #[serde(default)]
    pub boilerplate_lines: u32,
}

/// The lines of a file (1-based) most of whose tokens (`MOVED_SHARE`) are
/// boilerplate (license headers and modelines; see
/// `tree_sitter_support::boilerplate`), by the history's tokenizer (see
/// `hypertokenize_source_file`), whose tokens' classes the history's
/// inference goes by; none if it can't tokenize the file.
fn boilerplate_lines(path: &str, text: &str) -> BTreeSet<u32> {
    use crate::file_format::history::syntax_files::{TokenClass, split_token_line};
    let Ok(tokenized) =
        crate::tree_sitter_support::cst_tokenizer::hypertokenize_source_file(path, text)
    else {
        return BTreeSet::new();
    };
    let starts: Vec<usize> = std::iter::once(0)
        .chain(text.match_indices('\n').map(|(i, _)| i + 1))
        .collect();
    let mut counts: BTreeMap<u32, (u32, u32)> = BTreeMap::new();
    for (line, offset) in tokenized.tokenized.iter().zip(&tokenized.offsets) {
        let Some(offset) = offset else {
            continue;
        };
        let lineno = starts.partition_point(|&start| start <= *offset as usize) as u32;
        let count = counts.entry(lineno).or_default();
        count.0 += 1;
        if split_token_line(line).effective_class() == TokenClass::Boilerplate {
            count.1 += 1;
        }
    }
    counts
        .into_iter()
        .filter(|(_, (total, boilerplate))| {
            *boilerplate > 0 && f64::from(*boilerplate) >= MOVED_SHARE * f64::from(*total)
        })
        .map(|(lineno, _)| lineno)
        .collect()
}

/// A copy of a removed file by an earlier patch (its index), and how many of
/// the removed file's known lines it has, as it is with the removing patch
/// (see `RemovedSummary`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RemovedCopy {
    pub patch: usize,
    pub path: String,
    pub lines: u32,
}

/// Where a removed file's lines moved to in a file (see `RemovedSummary`):
/// how many, and its first places there (`SUMMARY_PLACES`), and how many
/// more there are.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RemovedMove {
    pub path: String,
    pub lines: u32,
    pub places: Vec<MovedTo>,
    pub more: usize,
}

/// A file's tokens, by who they are in the history (see `TokenRun`): each
/// commit and path's runs of their indices, sorted and merged, for how many
/// of another file's tokens it has (`covered`).
#[derive(Default)]
struct TokenIndex {
    runs: HashMap<(String, String), Vec<(u32, u32)>>,
}

impl TokenIndex {
    fn of_blame(page: &crate::hyperblame::page_blame::PageBlame) -> TokenIndex {
        let mut index = TokenIndex::default();
        for line in &page.lines {
            for entry in &line.entries {
                let (Some(commit), Some(path)) = (
                    page.info.commits.get(entry.commit),
                    page.info.paths.get(entry.path),
                ) else {
                    continue;
                };
                let runs = index
                    .runs
                    .entry((commit.0.clone(), path.clone()))
                    .or_default();
                runs.extend(entry.tokens.iter().map(|r| (*r.start(), *r.end())));
            }
        }
        for runs in index.runs.values_mut() {
            runs.sort_unstable();
            let mut merged: Vec<(u32, u32)> = Vec::with_capacity(runs.len());
            for &(first, last) in runs.iter() {
                match merged.last_mut() {
                    Some(prev) if first <= prev.1.saturating_add(1) => prev.1 = prev.1.max(last),
                    _ => merged.push((first, last)),
                }
            }
            *runs = merged;
        }
        index
    }

    /// How many of `run`'s tokens it has.
    fn covered(&self, run: &TokenRun) -> u32 {
        let Some(runs) = self.runs.get(&(run.commit.clone(), run.path.clone())) else {
            return 0;
        };
        // (The runs that could overlap it: from the last one starting at or
        // before it.)
        let start = runs.partition_point(|&(first, _)| first <= run.first);
        let mut covered = 0;
        for &(first, last) in &runs[start.saturating_sub(1)..] {
            if first > run.last {
                break;
            }
            let (lo, hi) = (first.max(run.first), last.min(run.last));
            if lo <= hi {
                covered += hi - lo + 1;
            }
        }
        covered
    }
}

/// A removed file's summary (see `RemovedSummary`), from its lines: their
/// tokens, where `add_moved_lines` found they moved to (`HunkLine::moved_to`,
/// indices into `moved_to`), and how many of their tokens its copies by
/// earlier patches have (each its patch, path, and tokens, if the history
/// has them): a line most of whose tokens (`MOVED_SHARE`) a copy has is in
/// it.  Its `boilerplate` lines (see `boilerplate_lines`) which didn't go
/// elsewhere are its boilerplate's rather than its known lines.
fn removed_summary(
    file: &ReviewFile,
    moved_to: &[MovedTo],
    copies: &[(usize, String, Option<TokenIndex>)],
    boilerplate: &BTreeSet<u32>,
) -> RemovedSummary {
    let mut summary = RemovedSummary {
        section: file
            .hunks
            .first()
            .map_or(Section::Uses, |hunk| hunk.section),
        lines: 0,
        known: 0,
        elsewhere: 0,
        copies: copies
            .iter()
            .map(|(patch, path, _)| RemovedCopy {
                patch: *patch,
                path: path.clone(),
                lines: 0,
            })
            .collect(),
        moves: vec![],
        rest: vec![],
        rest_more: 0,
        rest_beyond: vec![],
        blank_lines: 0,
        untracked_lines: 0,
        untracked_example: None,
        boilerplate: vec![],
        boilerplate_lines: 0,
    };
    // (Its boilerplate's ranges, as the rest's are.)
    let mut boilerplate_ranges: Vec<(u32, u32)> = vec![];
    // (Each file's lines moved there, and its places, in the lines' order.)
    let mut moves: Vec<(String, u32, Vec<usize>)> = vec![];
    // (The ranges of its lines which didn't go elsewhere, and whether a line
    // which did came since the last one.)
    let mut rest: Vec<(u32, u32)> = vec![];
    let mut broken = true;
    for line in file.hunks.iter().flat_map(|hunk| &hunk.lines) {
        if line.kind != "-" {
            continue;
        }
        summary.lines += 1;
        if line.then_tokens.is_empty() {
            match line.text.trim() {
                "" => summary.blank_lines += 1,
                text => {
                    summary.untracked_lines += 1;
                    summary
                        .untracked_example
                        .get_or_insert_with(|| text.chars().take(40).collect());
                }
            }
            continue;
        }
        let mut elsewhere = false;
        if let Some(to) = line
            .moved_to
            .and_then(|index| Some((index, moved_to.get(index)?)))
        {
            elsewhere = true;
            let (index, to) = to;
            match moves.iter_mut().find(|(path, _, _)| *path == to.path) {
                Some((_, lines, places)) => {
                    *lines += 1;
                    if !places.contains(&index) {
                        places.push(index);
                    }
                }
                None => moves.push((to.path.clone(), 1, vec![index])),
            }
        }
        let total: u32 = line.then_tokens.iter().map(|r| r.last - r.first + 1).sum();
        for (copy, (_, _, tokens)) in summary.copies.iter_mut().zip(copies) {
            let Some(tokens) = tokens else {
                continue;
            };
            let covered: u32 = line.then_tokens.iter().map(|run| tokens.covered(run)).sum();
            if covered > 0 && f64::from(covered) >= MOVED_SHARE * f64::from(total) {
                copy.lines += 1;
                elsewhere = true;
            }
        }
        if !elsewhere && let Some(n) = line.old.filter(|n| boilerplate.contains(n)) {
            match boilerplate_ranges.last_mut() {
                Some(range) if range.1 + 1 == n => range.1 = n,
                _ => boilerplate_ranges.push((n, n)),
            }
            summary.boilerplate_lines += 1;
            continue;
        }
        summary.known += 1;
        if elsewhere {
            summary.elsewhere += 1;
            broken = true;
        } else if let Some(n) = line.old {
            match rest.last_mut() {
                Some(range) if !broken => range.1 = n,
                _ => rest.push((n, n)),
            }
            broken = false;
        }
    }
    boilerplate_ranges.truncate(SUMMARY_PLACES);
    summary.boilerplate = boilerplate_ranges;
    summary.rest_more = rest.len().saturating_sub(SUMMARY_PLACES);
    summary.rest_beyond = rest
        .iter()
        .skip(SUMMARY_PLACES)
        .take(MAX_REST_LINKED)
        .copied()
        .collect();
    rest.truncate(SUMMARY_PLACES);
    summary.rest = rest;
    moves.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    summary.moves = moves
        .into_iter()
        .map(|(path, lines, places)| RemovedMove {
            path,
            lines,
            more: places.len().saturating_sub(SUMMARY_PLACES),
            places: places
                .iter()
                .take(SUMMARY_PLACES)
                .filter_map(|index| moved_to.get(*index).cloned())
                .collect(),
        })
        .collect();
    summary
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReviewDef {
    /// Its part's id: `d:<rev>:<path>:<pretty>`.
    pub id: String,
    pub pretty: String,
    pub name: String,
    pub kind: String,
    /// "class" or "function".
    pub level: String,
    /// The id of the definition it's in, if it's in one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// What the commit did to it (see `OutlineStatus`).
    pub status: String,
    /// It's only declared here (ex: a method in its class in a header).
    #[serde(default)]
    pub decl: bool,
    /// The removed definitions it took the place of, which its heading names
    /// (see `merge_replacements`), as (name, pretty name).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replaces: Vec<(String, String)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReviewHunk {
    /// Its part's id: `h:<rev>:<path>:<hash of its changed lines>`.
    pub id: String,
    /// The id of the innermost definition it's in, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub def: Option<String>,
    pub section: Section,
    pub lines: Vec<HunkLine>,
    pub added: u32,
    pub removed: u32,
    /// Its lines its patch moved, by where from (see `add_moved_lines`; not
    /// kept in the view's cache).
    #[serde(skip)]
    pub moved: Vec<MovedGroup>,
    /// Where its patch moved its removed lines to (see `add_moved_lines`;
    /// not kept in the view's cache), each place once, in the order of its
    /// lines, for its summary below it (see `moved_to_html`).
    #[serde(skip)]
    pub moved_to: Vec<MovedTo>,
    /// The index of its file's diff hunk it's (part of; see `split_hunk`).
    #[serde(default)]
    pub diff_hunk: usize,
    /// The file's lines just before and after it which it doesn't show, the
    /// same on both sides, which its page shows when asked to (see
    /// `hunk_code_html`), and how many more there are on each side, to the
    /// file's next hunk or its start or end (see `expansions`; not kept in
    /// the view's cache).
    #[serde(skip)]
    pub expand_before: Vec<HunkLine>,
    #[serde(skip)]
    pub expand_after: Vec<HunkLine>,
    #[serde(skip)]
    pub beyond_before: u32,
    #[serde(skip)]
    pub beyond_after: u32,
    /// The file's hunk (an index into its hunks) whose lines are just after
    /// (or before) its own and the lines its page can show after (or
    /// before) them, if any (see `expansions`), which its page links (see
    /// `continues_html`; not kept in the view's cache).
    #[serde(skip)]
    pub continues_before: Option<usize>,
    #[serde(skip)]
    pub continues_after: Option<usize>,
    /// The later patches' changes of its lines, each by its hunk changing
    /// them (see `add_later_changes`; not kept in the view's cache).
    #[serde(skip)]
    pub changed_later: Vec<LaterGroup>,
    /// Whether its lines are only removed lines which its patch moved to
    /// another hunk of the same definition (and section), whose group of
    /// them shows them as they were (see `fold_moved_removals`): it isn't
    /// shown, as it would show them again (not kept in the view's cache).
    #[serde(skip)]
    pub folded_into_move: bool,
    /// If its changes are only renames, but whitespace (see `hunk_renames`),
    /// those renames, each once.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub renames_only: Vec<NameRename>,
}

impl ReviewHunk {
    /// Where it is in its file, to order it among its definition's hunks and
    /// definitions (see `children_html`): its first new-side line (its
    /// removed lines before it are there), or for a hunk only removing lines,
    /// its first old-side line; ex: a hunk whose definition's head it
    /// replaces (see `merge_replacements`), whose removed lines are first,
    /// at their old lines (bug 1416384's patch 3's nsGlobalWindowInner.h's
    /// 263, beside 218), which would have put it after its definition's
    /// definitions.
    fn position(&self) -> Option<u32> {
        self.lines
            .iter()
            .find_map(|line| line.new)
            .or_else(|| self.lines.iter().find_map(|line| line.old))
    }
}

/// A stable hash (FNV-1a, 64 bits) of a hunk's changed lines, for its id.
fn hunk_hash(path: &str, hunk: &Hunk) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    let mut add = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= *byte as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
    };
    add(path.as_bytes());
    for line in &hunk.lines {
        if line.kind != " " {
            add(line.kind.as_bytes());
            add(line.text.as_bytes());
            add(b"\n");
        }
    }
    format!("{:016x}", hash)
}

/// The level of an outline entry's kind, if it's a part of the review (the
/// others, ex: namespaces and fields, are their containers').
fn def_level(kind: &str) -> Option<&'static str> {
    match kind {
        "class" | "struct" | "union" | "enum" | "interface" | "protocol" | "trait" | "impl"
        | "message" | "dictionary" | "module" => Some("class"),
        "function" | "method" | "constructor" | "destructor" | "lambda" | "macro" => {
            Some("function")
        }
        _ => None,
    }
}

fn status_name(status: OutlineStatus) -> &'static str {
    match status {
        OutlineStatus::Unchanged => "unchanged",
        OutlineStatus::Changed => "changed",
        OutlineStatus::Added => "added",
        OutlineStatus::Removed => "removed",
        OutlineStatus::Renamed => "renamed",
        OutlineStatus::Moved => "moved",
    }
}

fn extension(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.').map_or("", |(_, ext)| ext)
}

fn is_idl(path: &str) -> bool {
    matches!(extension(path), "idl" | "webidl" | "ipdl" | "ipdlh")
}

fn is_header(path: &str) -> bool {
    matches!(extension(path), "h" | "hh" | "hpp" | "hxx" | "inc") || path.ends_with(".d.ts")
}

/// Whether a path looks like a test's, for files the index doesn't have (ex:
/// those the push adds), whose path kind it can't say.
fn looks_like_test(path: &str) -> bool {
    path.split('/').any(|part| {
        matches!(
            part,
            "test" | "tests" | "gtest" | "gtests" | "mochitest" | "crashtests" | "reftests"
        )
    }) || path.starts_with("testing/web-platform/tests/")
}

/// The innermost outline entry (an index into `entries`) whose lines (or,
/// for a removed one, whose old lines) hold a hunk's changes, and its
/// ancestors (by their pretty names' "::"), innermost first.  (A hunk only
/// removing lines is held by the entries whose old lines hold them, if any:
/// its new-side position is only between lines, ex: a function's body which
/// `split_hunk` parted from a declaration added before the function.)
fn hunk_entries(entries: &[OutlineEntry], hunk: &Hunk) -> Vec<usize> {
    let new_range = hunk.new_range();
    let old_range = hunk.old_range();
    let old_holds = |entry: &OutlineEntry| match (entry.from_lines, old_range) {
        (Some((first, last)), Some((a, b))) => first <= a && b <= last,
        _ => false,
    };
    let removed_only = hunk.count("+") == 0
        && entries
            .iter()
            .any(|entry| def_level(&entry.kind).is_some() && old_holds(entry));
    let holds = |entry: &OutlineEntry| -> bool {
        if removed_only {
            return old_holds(entry);
        }
        let new_holds = match (entry.lines, new_range) {
            (Some((first, last)), Some((a, b))) => first <= a && b <= last,
            _ => false,
        };
        // (A removed definition has only its old lines.)
        new_holds || (entry.status == OutlineStatus::Removed && old_holds(entry))
    };
    // (The innermost: the deepest holding it, then the shortest.)
    let mut holding: Vec<usize> = (0..entries.len())
        .filter(|i| def_level(&entries[*i].kind).is_some() && holds(&entries[*i]))
        .collect();
    holding.sort_by_key(|i| {
        let entry = &entries[*i];
        let span = entry
            .lines
            .or(entry.from_lines)
            .map_or(u32::MAX, |(a, b)| b - a);
        (std::cmp::Reverse(entry.depth), span)
    });
    // (Once each: entries of a pretty name are one definition's; see
    // `merge_replacements`.)
    let mut seen = HashSet::new();
    holding.retain(|i| seen.insert(entries[*i].pretty.as_str()));
    holding
}

/// What a changed line outside definitions is to the runs of changed lines
/// beside it (see `split_hunk`), if it's not its own: blank, closing a
/// preprocessor conditional (the previous run's), or opening one, or a
/// comment (the next run's).
#[derive(Clone, Copy, Debug, PartialEq)]
enum Glue {
    Blank,
    Closer,
    Opener,
}

/// Whether a changed line is beside a hunk's code rather than its own, for
/// its range (see `Hunk::new_range`): blank, a preprocessor conditional or a
/// comment.
fn is_aside(text: &str) -> bool {
    text.trim().is_empty() || glue_line(text).is_some()
}

fn glue_line(text: &str) -> Option<Glue> {
    let text = text.trim();
    if let Some(directive) = text.strip_prefix('#') {
        let word: String = directive
            .trim_start()
            .chars()
            .take_while(|c| c.is_ascii_alphabetic())
            .collect();
        return match word.as_str() {
            "if" | "ifdef" | "ifndef" => Some(Glue::Opener),
            "endif" | "else" | "elif" | "elifdef" | "elifndef" => Some(Glue::Closer),
            _ => None,
        };
    }
    (text.starts_with("//") || text.starts_with("/*") || text.starts_with('*'))
        .then_some(Glue::Opener)
}

/// The fewest parts of a hunk's split (see `split_hunk`) which `fragmented`
/// considers, and the fewest substantive changed lines (see
/// `substantive_lines`) which make a part complex enough to have its own
/// excerpt.
const FRAGMENTED_PARTS: usize = 3;
const COMPLEX_PART_LINES: usize = 4;

/// A part's changed lines with words in them, not only punctuation (ex: not a
/// closing brace).
fn substantive_lines(part: &Hunk) -> usize {
    part.lines
        .iter()
        .filter(|line| line.kind != " ")
        .filter(|line| {
            line.text
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .any(|word| word.chars().count() >= 2)
        })
        .count()
}

/// Whether a hunk's split (see `split_hunk`) is too fragmented to read, by
/// how much its parts' changes justify their own excerpts (their
/// complexity) against the noise splitting them adds (their messiness),
/// as asuth put it: at least `FRAGMENTED_PARTS` parts, more of them messy
/// than complex and at most one complex, and a definition holding all of
/// the hunk, in which it's then kept whole, where its lines are together
/// at one level (see `review_file`).  A part is complex with at least
/// `COMPLEX_PART_LINES` substantive changed lines (see `substantive_lines`);
/// messy with at most one, or when it only removes (or adds) lines beside
/// a part only adding (or removing) them, a change cut in halves.  Ex: bug
/// 1767888's XPCShellImpl.cpp's AutoAudioSession, a class of trivial
/// methods reformatted badly, whose 11 changed lines were 8 parts of the
/// class, its constructor and its destructor, their removed and added lines
/// apart, and its closing brace alone; but not a class whose members'
/// changes are substantial, nor a hunk changing a function's signature and
/// adding a function after it.
fn fragmented(entries: &[OutlineEntry], hunk: &Hunk, parts: &[Hunk]) -> bool {
    if parts.len() < FRAGMENTED_PARTS || hunk_entries(entries, hunk).is_empty() {
        return false;
    }
    // (Which side a part only changes, if one.)
    fn side(part: &Hunk) -> Option<&str> {
        let mut kinds = part
            .lines
            .iter()
            .map(|line| line.kind.as_str())
            .filter(|kind| *kind != " ");
        let first = kinds.next()?;
        kinds.all(|kind| kind == first).then_some(first)
    }
    let sides: Vec<Option<&str>> = parts.iter().map(side).collect();
    let mut complex = 0;
    let mut messy = 0;
    for (i, part) in parts.iter().enumerate() {
        let substantive = substantive_lines(part);
        let halved = sides[i].is_some_and(|mine| {
            [i.checked_sub(1), Some(i + 1)]
                .into_iter()
                .flatten()
                .filter_map(|j| sides.get(j).copied().flatten())
                .any(|theirs| theirs != mine)
        });
        if substantive >= COMPLEX_PART_LINES {
            complex += 1;
        } else if substantive <= 1 || halved {
            messy += 1;
        }
    }
    messy > complex && complex <= 1
}

/// A hunk split where its changed lines' innermost definitions change (ex: a
/// hunk changing a function's signature and adding the function after it),
/// each part with its context (up to `CONTEXT_LINES` lines, but not into
/// another part's changes), so that each part is in one definition.
fn split_hunk(entries: &[OutlineEntry], hunk: &Hunk) -> Vec<Hunk> {
    let last_new = hunk.last_new();
    // (A removed line's new-side position: the next kept or added line's.)
    let mut next_new = vec![last_new + 1; hunk.lines.len()];
    let mut next = last_new + 1;
    for (i, line) in hunk.lines.iter().enumerate().rev() {
        if let Some(new) = line.new {
            next = new;
        }
        next_new[i] = next;
    }
    let within = |range: Option<(u32, u32)>, n: u32| {
        range.is_some_and(|(first, last)| first <= n && n <= last)
    };
    // (The innermost of the definitions which `range` says hold a line.)
    let pick = |range: &dyn Fn(&OutlineEntry) -> Option<(u32, u32)>, n: u32| {
        (0..entries.len())
            .filter(|e| def_level(&entries[*e].kind).is_some() && within(range(&entries[*e]), n))
            .max_by_key(|e| {
                let entry = &entries[*e];
                let span = range(entry).map_or(0, |(a, b)| b - a);
                (entry.depth, std::cmp::Reverse(span))
            })
    };
    // (A removed line's is the one it was in, as the file was, if the outline
    // has its lines then (ex: a function's body, replaced beside a
    // declaration the hunk adds before the function), or else the one at its
    // new-side position; another line's, the one it's in.)
    let innermost = |i: usize| -> Option<usize> {
        let line = &hunk.lines[i];
        let was = match (line.kind.as_str(), line.old) {
            ("-", Some(old)) => pick(&|entry| entry.from_lines, old),
            _ => None,
        };
        was.or_else(|| {
            pick(
                &|entry| match entry.status {
                    OutlineStatus::Removed => None,
                    _ => entry.lines,
                },
                line.new.unwrap_or(next_new[i]),
            )
        })
    };
    // (The runs of changed lines with the same innermost definition, as
    // [definition, first changed line, last changed line], a definition being
    // its entries' pretty name: a removed one's which another took the place
    // of is that one's; see `merge_replacements`.)
    // (A blank changed line is in the run beside it, rather than a run of
    // its own: the previous one's, or the next one's if it's before any.
    // Outside definitions, a line closing a preprocessor conditional
    // (`#endif`, `#else`, `#elif`) is too, and one opening it (`#if`,
    // `#ifdef`, `#ifndef`) or a comment is the next one's, or the previous
    // one's if it's after all: ex: an `#ifdef` and an `#endif` around a
    // function the hunk adds, and the function's comment, are its, rather
    // than parts of their own around it.)
    let mut groups: Vec<(Option<&str>, usize, usize)> = vec![];
    // (The first and last of the lines for the next run, if any.)
    let mut pending: Option<(usize, usize)> = None;
    for (i, line) in hunk.lines.iter().enumerate() {
        if line.kind == " " {
            continue;
        }
        let def = innermost(i).map(|e| entries[e].pretty.as_str());
        let glue = match (line.text.trim().is_empty(), def) {
            (true, _) => Some(Glue::Blank),
            (false, Some(_)) => None,
            (false, None) => glue_line(&line.text),
        };
        let previous = match (glue, &pending) {
            (Some(Glue::Opener), _) | (Some(_), Some(_)) => false,
            (Some(_), None) => true,
            (None, _) => {
                match groups.last_mut() {
                    Some((group_def, _, last)) if *group_def == def => *last = i,
                    _ => groups.push((def, pending.map_or(i, |(first, _)| first), i)),
                }
                pending = None;
                continue;
            }
        };
        match (previous, groups.last_mut()) {
            (true, Some((_, _, last))) => *last = i,
            _ => pending = Some((pending.map_or(i, |(first, _)| first), i)),
        }
    }
    // (Openers after all runs are the last one's.)
    if let (Some((_, end)), Some((_, _, last))) = (pending, groups.last_mut()) {
        *last = end;
    }
    if groups.len() < 2 {
        return vec![hunk.clone()];
    }
    let mut parts = vec![];
    for (g, (_, first, last)) in groups.iter().enumerate() {
        let start = first.saturating_sub(CONTEXT_LINES).max(match g {
            0 => 0,
            _ => groups[g - 1].2 + 1,
        });
        let end = (last + CONTEXT_LINES)
            .min(hunk.lines.len() - 1)
            .min(groups.get(g + 1).map_or(usize::MAX, |next| next.1 - 1));
        parts.push(Hunk {
            lines: hunk.lines[start..=end].to_vec(),
            next_new: Some(next_new.get(end + 1).copied().unwrap_or(last_new + 1)),
        });
    }
    parts
}

/// The removed definitions which another definition took the place of
/// (indices into `entries`: each removed one's, and the other one's): those
/// of whose lines the diff keeps one with a word (not only braces or blank)
/// in the other one's lines, of the definitions of their level (classes, or
/// functions; see `def_level`) the patch doesn't remove with the most of
/// them; ex: firefox-try's 17be6fbb3b22's SubscriptionPrincipalMatchesScope
/// (in dom/cookiestore/CookieStoreParent.cpp), which the added
/// ValidateSubscriptionPrincipalInfo replaced where it was, keeping its
/// `nsCOMPtr<nsIURI> scopeURI;`, though the history saw no rename (most of
/// the new one's lines are new, or moved from elsewhere); or a definition
/// the file had elsewhere taking another's place: ex: bug 1416384's
/// nsGlobalWindowInner.h's nsGlobalWindow, its class's lines kept with
/// nsGlobalWindowInner's name in its head, whose own small class (a
/// subclass of nsGlobalWindow's further down) the patch removed.
fn replacements(entries: &[OutlineEntry], hunks: &[Hunk]) -> BTreeMap<usize, usize> {
    let within = |range: Option<(u32, u32)>, n: u32| {
        range.is_some_and(|(first, last)| first <= n && n <= last)
    };
    // (The innermost definition of those `wanted` holding a line: the
    // deepest, then the shortest.)
    let innermost = |wanted: &dyn Fn(&OutlineEntry) -> bool,
                     range: &dyn Fn(&OutlineEntry) -> Option<(u32, u32)>,
                     n: u32| {
        (0..entries.len())
            .filter(|e| {
                let entry = &entries[*e];
                def_level(&entry.kind).is_some() && wanted(entry) && within(range(entry), n)
            })
            .max_by_key(|e| {
                let entry = &entries[*e];
                let span = range(entry).map_or(0, |(a, b)| b - a);
                (entry.depth, std::cmp::Reverse(span))
            })
    };
    let mut counts: BTreeMap<(usize, usize), usize> = BTreeMap::new();
    for line in hunks.iter().flat_map(|hunk| &hunk.lines) {
        let (" ", Some(old), Some(new)) = (line.kind.as_str(), line.old, line.new) else {
            continue;
        };
        if !line.text.chars().any(char::is_alphanumeric) {
            continue;
        }
        let Some(removed) = innermost(
            &|entry| entry.status == OutlineStatus::Removed,
            &|entry| entry.from_lines,
            old,
        ) else {
            continue;
        };
        let level = def_level(&entries[removed].kind);
        if let Some(other) = innermost(
            &|entry| entry.status != OutlineStatus::Removed && def_level(&entry.kind) == level,
            &|entry| entry.lines,
            new,
        ) {
            *counts.entry((removed, other)).or_default() += 1;
        }
    }
    let mut best: BTreeMap<usize, (usize, usize)> = BTreeMap::new();
    for ((removed, added), count) in counts {
        let slot = best.entry(removed).or_insert((0, added));
        if count > slot.0 {
            *slot = (count, added);
        }
    }
    best.into_iter()
        .map(|(removed, (_, added))| (removed, added))
        .collect()
}

/// A file's outline's `entries` with the removed definitions which others
/// took the place of (see `replacements`) merged into those: each one's entry
/// theirs but for its old lines, which stay its own (rather than spanning
/// both's, and what's between, when the other one's were elsewhere), so that
/// their removed lines are its (see `split_hunk` and `hunk_entries`, which
/// take entries of a pretty name for one definition) and the diff's hunks
/// aren't split between them, reading as the diff has them, under its
/// heading, which names them (`ReviewDef::replaces`; its names, by its pretty
/// name).  Their definitions' names, which were past theirs, are past their
/// own names' ancestors' now, as they have no headings of their own: ex:
/// "nsGlobalWindow::FromSupports" (see `replacements`).
fn merge_replacements(
    entries: &[OutlineEntry],
    hunks: &[Hunk],
) -> (Vec<OutlineEntry>, BTreeMap<String, Vec<(String, String)>>) {
    let replaced = replacements(entries, hunks);
    let mut merged: Vec<OutlineEntry> = entries.to_vec();
    let mut replaced_by: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for (&removed, &other) in &replaced {
        let was = &entries[removed];
        merged[removed] = OutlineEntry {
            from_lines: was.from_lines,
            ..entries[other].clone()
        };
        replaced_by
            .entry(entries[other].pretty.clone())
            .or_default()
            .push((was.name.clone(), was.pretty.clone()));
    }
    // (The innermost first, for those in others: ex: "A::B::f", past "B" and
    // then "A", if both were.)
    let mut by_depth: Vec<&usize> = replaced.keys().collect();
    by_depth.sort_by_key(|removed| std::cmp::Reverse(entries[**removed].depth));
    for removed in by_depth {
        let was = &entries[*removed];
        for (index, entry) in merged.iter_mut().enumerate() {
            if !replaced.contains_key(&index)
                && entry.pretty == format!("{}::{}", was.pretty, entry.name)
            {
                entry.name = format!("{}::{}", was.name, entry.name);
            }
        }
    }
    (merged, replaced_by)
}

/// A file of a patch, its hunks under their definitions, from its diff and
/// the commit's outline diff of it.
fn review_file(
    rev: &str,
    file: FileDiff,
    outline: Option<&OutlineDiff>,
    path_kind: String,
    subsystem: Option<String>,
) -> ReviewFile {
    let file_id = format!("f:{}:{}", rev, file.path);
    let is_test = path_kind == "test";
    // (The outline's entries, with the removed definitions which others
    // took the place of merged into them; see `merge_replacements`.)
    let merged = outline.map(|outline| merge_replacements(&outline.entries, &file.hunks));
    let entries: Option<&[OutlineEntry]> = merged.as_ref().map(|(entries, _)| entries.as_slice());
    let empty = BTreeMap::new();
    let replaced_by = merged
        .as_ref()
        .map_or(&empty, |(_, replaced_by)| replaced_by);
    let mut defs: BTreeMap<String, (usize, ReviewDef)> = BTreeMap::new();
    let mut hunks = vec![];
    let mut lines = 0;
    let mut truncated = false;
    let split: Vec<(usize, Hunk)> = file
        .hunks
        .iter()
        .enumerate()
        .flat_map(|(index, hunk)| {
            // (Unless its split is too fragmented to read, which keeps it
            // whole, in the definition holding all of it; see
            // `fragmented`.)
            match entries {
                Some(entries) => {
                    let parts = split_hunk(entries, hunk);
                    match fragmented(entries, hunk, &parts) {
                        true => vec![hunk.clone()],
                        false => parts,
                    }
                }
                None => vec![hunk.clone()],
            }
            .into_iter()
            .map(move |part| (index, part))
        })
        .collect();
    for (diff_hunk, hunk) in &split {
        if lines + hunk.lines.len() > MAX_FILE_LINES && !hunks.is_empty() {
            truncated = true;
            break;
        }
        lines += hunk.lines.len();
        // (The definitions holding it: the innermost first, whose own
        // definition it is; the outer ones are its ancestors.)
        let held = entries.map_or(vec![], |entries| hunk_entries(entries, hunk));
        let mut chain: Vec<&OutlineEntry> = vec![];
        if let (Some(entries), Some(first)) = (entries, held.first()) {
            let inner = &entries[*first];
            chain.push(inner);
            // (Its containers: the entries holding it whose pretty names it
            // starts with, outer ones last.)
            for i in &held[1..] {
                let entry = &entries[*i];
                if inner.pretty.starts_with(&format!("{}::", entry.pretty)) {
                    chain.push(entry);
                }
            }
        }
        let mut parent: Option<String> = None;
        for (order, entry) in chain.iter().rev().enumerate() {
            let id = format!("d:{}:{}:{}", rev, file.path, entry.pretty);
            let first_line = entry.lines.or(entry.from_lines).map_or(0, |(a, _)| a) as usize;
            defs.entry(id.clone()).or_insert_with(|| {
                (
                    first_line * 16 + order,
                    ReviewDef {
                        id: id.clone(),
                        pretty: entry.pretty.clone(),
                        name: entry.name.clone(),
                        kind: entry.kind.clone(),
                        level: def_level(&entry.kind).unwrap_or("function").to_string(),
                        parent: parent.clone(),
                        status: status_name(entry.status).to_string(),
                        decl: entry.decl,
                        replaces: replaced_by.get(&entry.pretty).cloned().unwrap_or_default(),
                    },
                )
            });
            parent = Some(id);
        }
        let inner = chain.first();
        let section = if is_test {
            Section::Tests
        } else if is_idl(&file.path) {
            Section::Idl
        } else if is_header(&file.path)
            || file.status == "added"
            || inner.is_some_and(|entry| {
                entry.decl
                    || entry.status == OutlineStatus::Added
                    // (As its removal is, ex: a function's whose callers
                    // the patch changes.)
                    || entry.status == OutlineStatus::Removed
                    || def_level(&entry.kind) == Some("class")
                    // (Its signature: its first lines, ex: a function's
                    // parameters' changes, before its callers' uses.)
                    || match (entry.lines, hunk.new_range()) {
                        (Some((first, _)), Some((a, _))) => a <= first + 1,
                        _ => false,
                    }
            })
        {
            Section::Definitions
        } else {
            Section::Uses
        };
        // (Its context within its definition: not the end of the one before
        // it, nor the start of the one after it.)
        let lines = match inner.and_then(|entry| entry.lines.or(entry.from_lines)) {
            Some((first, last)) => {
                let within = |line: &HunkLine| {
                    let number = match inner.is_some_and(|e| e.status == OutlineStatus::Removed) {
                        true => line.old,
                        false => line.new,
                    };
                    line.kind != " " || number.is_some_and(|n| first <= n && n <= last)
                };
                let start = hunk.lines.iter().position(within).unwrap_or(0);
                let end = hunk
                    .lines
                    .iter()
                    .rposition(within)
                    .unwrap_or(hunk.lines.len() - 1);
                hunk.lines[start..=end].to_vec()
            }
            None => hunk.lines.clone(),
        };
        hunks.push(ReviewHunk {
            id: format!("h:{}:{}:{}", rev, file.path, hunk_hash(&file.path, hunk)),
            def: parent,
            section,
            added: hunk.count("+"),
            removed: hunk.count("-"),
            lines,
            moved: vec![],
            moved_to: vec![],
            diff_hunk: *diff_hunk,
            expand_before: vec![],
            expand_after: vec![],
            beyond_before: 0,
            beyond_after: 0,
            continues_before: None,
            continues_after: None,
            changed_later: vec![],
            folded_into_move: false,
            renames_only: vec![],
        });
    }
    let mut defs: Vec<(usize, ReviewDef)> = defs.into_values().collect();
    defs.sort_by_key(|(order, _)| *order);
    ReviewFile {
        id: file_id,
        path: file.path,
        old_path: file.old_path,
        status: file.status,
        path_kind,
        subsystem,
        defs: defs.into_iter().map(|(_, def)| def).collect(),
        hunks,
        truncated,
        removed: None,
        rivals: None,
        rival_of: None,
        old_defs: outline.map(old_defs).unwrap_or_default(),
        reorders: outline.map(def_reorders).unwrap_or_default(),
    }
}

/// An outline diff's definitions in its "from" file (not declarations), with
/// their lines there, as `ReviewFile::old_defs` has them (of an outline diff
/// of a file from a revision to itself, its lines).
fn old_defs(outline: &OutlineDiff) -> Vec<(u32, u32, String)> {
    outline
        .entries
        .iter()
        .filter(|entry| !entry.decl)
        .filter_map(|entry| {
            let (first, last) = entry.from_lines.or(entry.lines)?;
            Some((first, last, entry.pretty.clone()))
        })
        .collect()
}

/// A definition on both sides of a patch (see `ReviewFile::reorders`): its
/// pretty and short names, its first and last lines as it was and as it is,
/// and whether the patch moved it out of its order among its siblings (see
/// `def_reorders`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DefPlace {
    pub pretty: String,
    pub name: String,
    pub from: (u32, u32),
    pub to: (u32, u32),
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub moved: bool,
}

/// An outline diff's definitions on both sides (not declarations, nor those
/// added, removed, or moved from other files), in their order as they are,
/// each moved if it's out of its old order among its siblings (those of its
/// class or namespace, or the file's): not in the longest run of them in
/// their order as they are which keeps their order as they were (as a
/// definition added or removed between others doesn't move them); or none
/// if none moved.  (asuth, 2026-12-15, of the outline reorder view: "I'd
/// like you to prototype it.  I do think it wants to go in a details element
/// or similar affordance".)
fn def_reorders(outline: &OutlineDiff) -> Vec<DefPlace> {
    let mut places: Vec<DefPlace> = outline
        .entries
        .iter()
        .filter(|entry| {
            !entry.decl
                && matches!(
                    entry.status,
                    OutlineStatus::Unchanged | OutlineStatus::Changed | OutlineStatus::Renamed
                )
        })
        .filter_map(|entry| {
            Some(DefPlace {
                pretty: entry.pretty.clone(),
                name: entry.name.clone(),
                from: entry.from_lines?,
                to: entry.lines?,
                moved: false,
            })
        })
        .collect();
    places.sort_by_key(|place| place.to);
    // (Each name once: the history's lines of definitions of one name, ex:
    // overloads, or moz.build's `SOURCES += [...]`s, are one span.)
    let mut seen: BTreeSet<String> = BTreeSet::new();
    places.retain(|place| seen.insert(place.pretty.clone()));
    // (By parent: the longest other's pretty name a place's starts with.)
    let parent_of = |pretty: &str| -> Option<String> {
        places
            .iter()
            .map(|place| place.pretty.as_str())
            .filter(|other| pretty.starts_with(&format!("{}::", other)))
            .max_by_key(|other| other.len())
            .map(str::to_string)
    };
    let mut siblings: BTreeMap<Option<String>, Vec<usize>> = BTreeMap::new();
    for (i, place) in places.iter().enumerate() {
        siblings
            .entry(parent_of(&place.pretty))
            .or_default()
            .push(i);
    }
    let mut any = false;
    for indices in siblings.values() {
        let olds: Vec<u32> = indices.iter().map(|&i| places[i].from.0).collect();
        let kept = increasing_run(&olds);
        for (k, &i) in indices.iter().enumerate() {
            if !kept.contains(&k) {
                places[i].moved = true;
                any = true;
            }
        }
    }
    match any {
        true => places,
        false => vec![],
    }
}

/// The indices of a longest non-decreasing subsequence of `values` (ties
/// keep their order).
fn increasing_run(values: &[u32]) -> BTreeSet<usize> {
    // (Patience sorting: each pile's top's index, and each index's
    // predecessor in its run.)
    let mut tops: Vec<usize> = vec![];
    let mut previous: Vec<Option<usize>> = vec![None; values.len()];
    for (i, value) in values.iter().enumerate() {
        let pile = tops.partition_point(|&top| values[top] <= *value);
        previous[i] = pile.checked_sub(1).map(|p| tops[p]);
        match tops.get_mut(pile) {
            Some(top) => *top = i,
            None => tops.push(i),
        }
    }
    let mut run = BTreeSet::new();
    let mut at = tops.last().copied();
    while let Some(i) = at {
        run.insert(i);
        at = previous[i];
    }
    run
}

/// Whether a hunk's changes only move lines within its file, unchanged but
/// for whitespace (see `add_moved_lines`): each of its changed lines (but
/// blank ones) moved from, or to, another place in the file, without
/// changes, as its outline's reorder summary hides them (see
/// `reorder_html`).
fn hunk_only_reorders(file: &ReviewFile, hunk: &ReviewHunk) -> bool {
    let same_file = |path: &str| path == file.path || Some(path) == file.old_path.as_deref();
    let changed: Vec<&HunkLine> = hunk
        .lines
        .iter()
        .filter(|line| line.kind != " " && !line.text.trim().is_empty())
        .collect();
    let texts = |group: &MovedGroup, kind: &str| -> Vec<String> {
        rename_tokens(
            &group
                .lines
                .iter()
                .filter(|line| line.kind == kind)
                .map(|line| line.text.as_str())
                .collect::<Vec<_>>(),
        )
    };
    !changed.is_empty()
        && changed.iter().all(|line| match line.kind.as_str() {
            "+" => line.moved.is_some(),
            _ => line.moved_to.is_some(),
        })
        && hunk
            .moved
            .iter()
            .all(|group| same_file(&group.from.path) && texts(group, "-") == texts(group, "+"))
        && hunk.moved_to.iter().all(|to| same_file(&to.path))
}

/// The most of a reorder summary's definitions (see `reorder_html`) it shows
/// all of; past it, only the moved ones and their neighbors.
const MAX_REORDER_PLACES: usize = 30;

/// A file's outline's reorder summary (see `def_reorders`), under its
/// heading, collapsed: how many of its definitions its patch moved out of
/// their order, and its definitions as it was and as it is, side by side,
/// whose places try-review.js links (with the moved ones' links marked);
/// past `MAX_REORDER_PLACES`, only the moved ones and their neighbors on
/// each side.  And, if some of its hunks only move lines within it,
/// unchanged (see `hunk_only_reorders`), a checkbox hiding them.
fn reorder_html(file: &ReviewFile) -> String {
    let places = &file.reorders;
    let moved = places.iter().filter(|place| place.moved).count();
    if moved == 0 {
        return String::new();
    }
    let reordering = file
        .hunks
        .iter()
        .filter(|hunk| !hunk.folded_into_move && hunk_only_reorders(file, hunk))
        .count();
    let lines = |(first, last): (u32, u32)| match first == last {
        true => format!("line {}", first),
        false => format!("lines {}&ndash;{}", first, last),
    };
    // (A column: its places in their order on its side, each by its index
    // in `places`, those shown and the elided runs between them.)
    let column = |order: &[usize], side: &str, old: bool| -> String {
        let shown: BTreeSet<usize> = match places.len() > MAX_REORDER_PLACES {
            false => (0..order.len()).collect(),
            true => (0..order.len())
                .filter(|&k| {
                    (k.saturating_sub(1)..=(k + 1).min(order.len() - 1))
                        .any(|n| places[order[n]].moved)
                })
                .collect(),
        };
        let mut html = format!(
            r#"<ol class="tr-reorder-col"><li class="tr-reorder-head">{}</li>"#,
            side
        );
        let mut elided = 0;
        for (k, &i) in order.iter().enumerate() {
            if !shown.contains(&k) {
                elided += 1;
                continue;
            }
            if elided > 0 {
                html.push_str(&format!(
                    r#"<li class="tr-reorder-gap">&#x22EF; {} more</li>"#,
                    elided
                ));
                elided = 0;
            }
            let place = &places[i];
            html.push_str(&format!(
                r#"<li class="tr-reorder-place{moved}" data-place="{i}"><code title="{pretty}">{name}</code> <span class="tr-reorder-lines">{lines}</span></li>"#,
                moved = if place.moved { " tr-reorder-moved" } else { "" },
                i = i,
                pretty = escape(&place.pretty),
                name = escape(&place.name),
                lines = lines(if old { place.from } else { place.to }),
            ));
        }
        if elided > 0 {
            html.push_str(&format!(
                r#"<li class="tr-reorder-gap">&#x22EF; {} more</li>"#,
                elided
            ));
        }
        html.push_str("</ol>");
        html
    };
    let mut was: Vec<usize> = (0..places.len()).collect();
    was.sort_by_key(|&i| places[i].from);
    let is: Vec<usize> = (0..places.len()).collect();
    let hide = match reordering {
        0 => String::new(),
        n => format!(
            r#"<label class="tr-reorder-hide-label"><input type="checkbox" class="tr-reorder-hide" data-file="{}"> Hide the {} only moving lines within the file, unchanged</label>"#,
            escape(&file.id),
            match n {
                1 => "hunk".to_string(),
                n => format!("{} hunks", thousands(n as u32)),
            }
        ),
    };
    format!(
        r#"<details class="tr-reorder"><summary>Moves {moved} of its {all} definitions out of their order{also}</summary><div class="tr-reorder-grid">{was}<svg class="tr-reorder-links" aria-hidden="true"></svg>{is}</div>{hide}</details>"#,
        moved = thousands(moved as u32),
        all = thousands(places.len() as u32),
        also = match reordering {
            0 => String::new(),
            1 => " (1 hunk only moves lines)".to_string(),
            n => format!(" ({} hunks only move lines)", thousands(n as u32)),
        },
        was = column(&was, "As it was", true),
        is = column(&is, "As it is", false),
        hide = hide,
    )
}

/// The bugs and Phabricator revision a commit's message names.
/// A commit message's lines after its summary's (its first line), for its
/// patch's review, without its trailing "Differential Revision:" line, whose
/// revision the patch's heading links (see `message_refs`).  A message of
/// Phabricator's commit message template (see `PHAB_TEMPLATE_FIELDS`), as
/// try pushes of a revision's diffs (ex: its bots') have them, is its
/// fields' worth showing which have values: its summary's text, its test
/// plan and its reviewers; not its empty fields, nor its subscribers, bug,
/// or diff's PHID (ex: "Summary:\n\n\nTest Plan:\n\n\nReviewers: \n\n
/// Subscribers:\n\nBug #: 2095187\nDifferential Diff: PHID-DIFF-…", none).
fn message_body(message: &str) -> String {
    let body = message.split_once('\n').map_or("", |(_, body)| body);
    let field = |line: &str| -> Option<(&'static (&'static str, Option<&'static str>), String)> {
        if line.starts_with("Depends on D") {
            return Some((&("Depends on", None), String::new()));
        }
        let (label, value) = line.split_once(':')?;
        let field = PHAB_TEMPLATE_FIELDS
            .iter()
            .find(|(name, _)| *name == label)?;
        Some((field, value.trim().to_string()))
    };
    let is_template = body.lines().any(|line| {
        matches!(field(line), Some(((name, _), _)) if *name == "Summary" || *name == "Differential Diff")
    });
    if !is_template {
        return body
            .lines()
            .filter(|line| !line.starts_with("Differential Revision: "))
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string();
    }
    // (Its fields' labels and values, after any lines before them.)
    let mut fields: Vec<(Option<&str>, Vec<String>)> = vec![(Some(""), vec![])];
    for line in body.lines() {
        match field(line) {
            Some(((_, shown), value)) => fields.push((*shown, vec![value])),
            None => fields.last_mut().unwrap().1.push(line.to_string()),
        }
    }
    fields
        .into_iter()
        .filter_map(|(shown, lines)| {
            let label = shown?;
            let value = lines.join("\n").trim().to_string();
            match (value.is_empty(), label, value.contains('\n')) {
                (true, _, _) => None,
                (false, "", _) => Some(value),
                (false, label, false) => Some(format!("{}: {}", label, value)),
                (false, label, true) => Some(format!("{}:\n{}", label, value)),
            }
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// The fields of Phabricator's commit message template (its `arc` template's,
/// which a try push of a revision's diffs has, ex: Mozilla's code review
/// bot's), by their labels, and how a review shows them, if it does: the
/// summary without its label, others with theirs.
const PHAB_TEMPLATE_FIELDS: &[(&str, Option<&str>)] = &[
    ("Summary", Some("")),
    ("Test Plan", Some("Test Plan")),
    ("Reviewers", Some("Reviewers")),
    ("Reviewed By", Some("Reviewed By")),
    ("Subscribers", None),
    ("Bug #", None),
    ("Tags", None),
    ("JIRA Issues", None),
    ("Differential Revision", None),
    ("Differential Diff", None),
];

fn message_refs(summary: &str, message: &str) -> (Vec<u64>, Option<u64>) {
    lazy_static! {
        static ref BUG: regex::Regex = regex::Regex::new(r"(?i)\bbug\s*(\d{3,9})\b").unwrap();
        static ref PHAB: regex::Regex = regex::Regex::new(
            r"(?m)^Differential Revision:\s*https?://phabricator\.services\.mozilla\.com/D(\d+)"
        )
        .unwrap();
    }
    let mut bugs: Vec<u64> = BUG
        .captures_iter(summary)
        .filter_map(|c| c[1].parse().ok())
        .collect();
    // (Else its Phabricator template's bug field's, which its message, as
    // the review shows it, doesn't have; see `message_body`.)
    if bugs.is_empty() {
        lazy_static! {
            static ref BUG_FIELD: regex::Regex =
                regex::Regex::new(r"(?m)^Bug #:\s*(\d{3,9})\s*$").unwrap();
        }
        bugs = BUG_FIELD
            .captures_iter(message)
            .filter_map(|c| c[1].parse().ok())
            .collect();
    }
    bugs.dedup();
    let phab = PHAB.captures(message).and_then(|c| c[1].parse().ok());
    (bugs, phab)
}

/// The review view of the try push `push`, from its stack's commits' diffs
/// and outline diffs.
/// The commits of the try push `push`'s stack (`revs`) rebased onto the
/// indexed revision (see rebase-try-push.sh), by their own, as its explore
/// data names them (see `explore::ExploreCommit::rebased`), if it has them.
async fn rebased_commits(
    server: &(dyn AbstractServer + Send + Sync),
    push: &str,
    revs: &[String],
) -> BTreeMap<String, String> {
    let stack_url = crate::try_import::push_url_path(push);
    let Ok(explore) = server.explore(revs, Some(&stack_url)).await else {
        return BTreeMap::new();
    };
    explore["commits"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|commit| {
            Some((
                commit["rev"].as_str()?.to_string(),
                commit["rebased"].as_str()?.to_string(),
            ))
        })
        .collect()
}

/// The commit whose code a try push's review shows for its stack's commit
/// `commit` (see `ReviewPatch::shown`): its rebased commit, if it has one,
/// else itself; if it's one of the push's stack's.
pub async fn shown_commit(
    server: &(dyn AbstractServer + Send + Sync),
    push: &str,
    commit: &str,
) -> Option<String> {
    let try_push = server.try_push(push).await.ok()??;
    let commit = try_push
        .stack
        .iter()
        .find(|own| own.rev == commit)?
        .rev
        .clone();
    let rebased = rebased_commits(server, push, std::slice::from_ref(&commit)).await;
    Some(rebased.get(&commit).cloned().unwrap_or(commit))
}

pub async fn review_view(
    server: &(dyn AbstractServer + Send + Sync),
    push: &str,
) -> Result<ReviewView> {
    let tree = server.tree_info()?.name;
    // (A landed stack's commits are its explore page's; see `landed_stack`.)
    let (try_push, mut landed_of, landings) = match landed_review_name(push) {
        Some(name) => {
            let (stack, landed_of, landings) = landed_stack(server, &name).await?;
            (stack, Some(landed_of), landings)
        }
        None => match server.try_push(push).await? {
            Some(try_push) => (try_push, None, None),
            None => {
                return Err(ServerError::StickyProblem(ErrorDetails {
                    layer: ErrorLayer::DataLayer,
                    message: format!(
                        "The try push {} isn't imported (its page, /{}/{}, can import it).",
                        push,
                        tree,
                        crate::try_import::push_url_path(push)
                    ),
                }));
            }
        },
    };
    // (Its pushes' Lando landing jobs, if the config says where Lando is.)
    if let Some(of) = landed_of.as_mut() {
        let lookups: Vec<(u64, Vec<String>)> = of
            .pushes
            .iter()
            .map(|push| {
                let mut revs = push.revs.clone();
                revs.extend(push.others.iter().map(|commit| commit.rev.clone()));
                revs.push(push.tip.clone());
                (push.phab.unwrap_or(0), revs)
            })
            .collect();
        let found = concurrently(server, lookups, |server, (phab, revs)| async move {
            match phab {
                0 => None,
                phab => server.lando_landing(phab, &revs).await,
            }
        })
        .await;
        for (push, lando) in of.pushes.iter_mut().zip(found) {
            push.lando = lando.flatten();
        }
    }
    let mut indices: Vec<Value> = match &landed_of {
        Some(of) if of.kind == "push" => of.keys.iter().map(|key| json!(["push", key])).collect(),
        Some(of) => of
            .keys
            .iter()
            .filter_map(|key| {
                let number: u64 = key.trim_start_matches('D').parse().ok()?;
                Some(json!([of.kind, number]))
            })
            .collect(),
        None => vec![json!(["rev", push])],
    };
    let mut patches = vec![];
    let revs: Vec<String> = try_push.stack.iter().map(|c| c.rev.clone()).collect();
    // (Landed commits aren't rebased.)
    let rebased = match landed_of {
        Some(_) => BTreeMap::new(),
        None => rebased_commits(server, push, &revs).await,
    };
    // (Its commits' diffs, and their files' outline diffs, concurrently; see
    // `concurrently`.  A commit's code is its rebased commit's, if it has one,
    // whose parent's analysis, for its stack's first commit changing a file,
    // is the indexed revision's; its parts are its own's, which stay the same
    // when it's rebased again.)
    let shown_revs: Vec<String> = try_push
        .stack
        .iter()
        .map(|commit| rebased.get(&commit.rev).unwrap_or(&commit.rev).clone())
        .collect();
    let mut diffs = vec![];
    for diff in concurrently(server, shown_revs.clone(), |server, rev| async move {
        server.commit_diff(&rev).await
    })
    .await
    {
        diffs.push(diff.unwrap_or_else(|| {
            Err(ServerError::StickyProblem(ErrorDetails {
                layer: ErrorLayer::ServerLayer,
                message: "A commit's diff failed (panicked).".to_string(),
            }))
        })?);
    }
    let outline_requests: Vec<(String, String, String)> = diffs
        .iter()
        .flat_map(|diff| {
            diff.files.iter().take(MAX_FILES).filter_map(|file| {
                match (&diff.parent, file.status.as_str()) {
                    (_, "binary") | (None, _) => None,
                    (Some(parent), _) => {
                        Some((parent.clone(), diff.rev.clone(), file.path.clone()))
                    }
                }
            })
        })
        .collect();
    // (A bounced stack's final landing's patches' landings, by their earlier
    // versions' diffs; see `bounces`.)
    if let (Some(landed_of), Some(landings)) = (landed_of.as_mut(), landings) {
        landed_of.bounces = Some(bounces(server, &diffs, landings).await);
    }
    let mut outlines: HashMap<(String, String), Option<OutlineDiff>> = HashMap::new();
    let keys: Vec<(String, String)> = outline_requests
        .iter()
        .map(|(_, rev, path)| (rev.clone(), path.clone()))
        .collect();
    // (And, alongside them, where the stack's patches' renamed names are
    // left after its last patch, first in all of the stack's files, which
    // only needs the commits' diffs; see `stack_leftovers`.)
    let renamed: Vec<(usize, String)> = diffs
        .iter()
        .zip(&shown_revs)
        .enumerate()
        .filter(|(_, (diff, _))| diff.evolutions.iter().any(|evolution| !evolution.file))
        .map(|(i, (_, shown))| (i, shown.clone()))
        .collect();
    let stack = shown_revs.join(",");
    let (fetched, leftovers) = futures_util::future::join(
        concurrently(
            server,
            outline_requests,
            |server, (parent, rev, path)| async move {
                server
                    .outline_diff(&parent, &rev, &path, true)
                    .await
                    .ok()
                    .and_then(|value| serde_json::from_value::<OutlineDiff>(value).ok())
            },
        ),
        stack_leftovers(server, shown_revs.last().cloned(), stack.clone(), renamed),
    )
    .await;
    for (key, outline) in keys.into_iter().zip(fetched) {
        outlines.insert(key, outline.flatten());
    }
    // (And the removed files' definitions as they were, whose outline diffs
    // the history can't make, as it doesn't have them at the commit, from
    // their outlines at its parent, for naming where lines moved from in
    // them; see `ReviewFile::old_defs`.)
    let removed_requests: Vec<(String, String, String)> = diffs
        .iter()
        .flat_map(|diff| {
            diff.files
                .iter()
                .take(MAX_FILES)
                .filter(|file| file.status == "removed")
                .filter_map(|file| {
                    Some((diff.rev.clone(), diff.parent.clone()?, file.path.clone()))
                })
        })
        .collect();
    let removed_keys: Vec<(String, String)> = removed_requests
        .iter()
        .map(|(rev, _, path)| (rev.clone(), path.clone()))
        .collect();
    let fetched = concurrently(
        server,
        removed_requests,
        |server, (_, parent, path)| async move {
            server
                .outline_diff(&parent, &parent, &path, true)
                .await
                .ok()
                .and_then(|value| serde_json::from_value::<OutlineDiff>(value).ok())
                .map(|outline| old_defs(&outline))
        },
    )
    .await;
    let mut removed_defs: HashMap<(String, String), Vec<(u32, u32, String)>> = removed_keys
        .into_iter()
        .zip(fetched)
        .filter_map(|(key, defs)| Some((key, defs.flatten()?)))
        .collect();
    for (commit, diff) in try_push.stack.iter().zip(diffs) {
        let shown = rebased.get(&commit.rev).cloned();
        let summary = diff.message.lines().next().unwrap_or("").to_string();
        let (bugs, phab) = message_refs(&summary, &diff.message);
        indices.push(json!(["rev", commit.rev]));
        for bug in &bugs {
            indices.push(json!(["bug", bug]));
        }
        if let Some(phab) = phab {
            indices.push(json!(["phab", phab]));
        }
        let files_left_out = diff.files.len().saturating_sub(MAX_FILES);
        let mut files = vec![];
        for file in diff.files.into_iter().take(MAX_FILES) {
            let outline = outlines
                .remove(&(diff.rev.clone(), file.path.clone()))
                .flatten();
            // (By the tree's path kinds' rules, for the files the indexed
            // revision doesn't have, ex: those the push adds.)
            let (path_kind, subsystem) = match server.path_facet_info(&file.path) {
                (kind, _, subsystem) if !kind.is_empty() => {
                    (kind.to_string(), subsystem.map(|s| s.to_string()))
                }
                _ if looks_like_test(&file.path) => ("test".to_string(), None),
                _ => ("normal".to_string(), None),
            };
            let removed = removed_defs.remove(&(diff.rev.clone(), file.path.clone()));
            let mut file = review_file(&commit.rev, file, outline.as_ref(), path_kind, subsystem);
            if let (true, Some(defs)) = (file.old_defs.is_empty(), removed) {
                file.old_defs = defs;
            }
            files.push(file);
        }
        patches.push(ReviewPatch {
            id: format!("p:{}", commit.rev),
            parent: diff.parent.clone(),
            rev: commit.rev.clone(),
            shown,
            summary,
            message: message_body(&diff.message),
            author: diff.author,
            date: diff.date,
            backout: commit.backout,
            bugs,
            phab,
            files,
            files_left_out,
            evolutions: diff.evolutions,
            renames: diff.renames,
            name_counts: diff.name_counts,
        });
    }
    add_stack_leftovers(&mut patches, leftovers);
    add_rename_only(&mut patches);
    let mut seen = BTreeSet::new();
    indices.retain(|index| seen.insert(index.to_string()));
    let groups = group_patches(&patches);
    Ok(ReviewView {
        push: push.to_string(),
        key: match landed_of {
            Some(_) => format!("{}/{}", tree, review_stack_path(push)),
            None => format!("{}/try/{}", tree, push),
        },
        indices,
        patches,
        groups,
        task_selections: try_push.task_selections,
        truncated: try_push.truncated,
        semantic_head: try_push.semantic_head,
        semantic_failure: try_push.semantic_failure,
        semantic_trunk: try_push.semantic_trunk,
        landed: try_push.landed,
        slicing: None,
        sym_infos: None,
        blame_infos: vec![],
        later: vec![],
        moved: vec![],
        moved_to: vec![],
        block_sym_info: None,
        landed_of,
        semantic_pending: None,
    })
}

/// A landed stack's commits (see `landed_review_name`), as a try push's stack
/// (see `try_import::TryPush`, without its parts only try pushes have), and
/// what else its explore page says of them (see `LandedOf`), by the tree's
/// explore data (`AbstractServer::explore_keys`, the commits which mention
/// its bugs or revisions, oldest first, backouts marked).
async fn landed_stack(
    server: &(dyn AbstractServer + Send + Sync),
    name: &str,
) -> Result<(crate::try_import::TryPush, LandedOf, Option<Landings>)> {
    let (kind, keys) = name.split_once('/').unwrap_or((name, ""));
    let data = server.explore_keys(kind, keys).await?;
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    let explore_commits: Vec<&Value> = data["explore"]["commits"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|commit| commit["rev"].is_string())
        .collect();
    let mut stack: Vec<crate::commit_index::CommitRef> = explore_commits
        .iter()
        .map(|commit| crate::commit_index::CommitRef {
            rev: text(&commit["rev"]),
            iso_date: text(&commit["isoDate"]),
            backout: commit["backout"].as_bool().unwrap_or(false),
            phabricator_revision: None,
        })
        .collect();
    // (A bounced stack's final landing only; see `landings`.)
    let commits: Vec<StackCommit> = explore_commits
        .iter()
        .map(|commit| {
            (
                text(&commit["rev"]),
                text(&commit["summary"]),
                commit["backout"].as_bool().unwrap_or(false),
                commit["backsOut"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(text)
                    .collect(),
                // (Servers of older versions don't say.)
                commit["phab"].as_u64(),
            )
        })
        .collect();
    // (A push's commits are as they landed in it, backouts and all.)
    let landings = match kind {
        "push" => None,
        _ => landings(&commits).map(|(finals, landings)| {
            stack = finals.iter().map(|&i| stack[i].clone()).collect();
            landings
        }),
    };
    let pushes = landed_pushes(
        &data,
        &stack.iter().map(|c| c.rev.clone()).collect::<Vec<_>>(),
    );
    let missing: Vec<String> = data["missing"]
        .as_array()
        .into_iter()
        .flatten()
        .map(text)
        .collect();
    let other_branches: Vec<OtherBranch> = data["other_branches"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|branch| OtherBranch {
            branch: text(&branch["branch"]),
            tree: text(&branch["link_tree"]),
            commits: branch["commits"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|commit| (text(&commit["rev"]), text(&commit["summary"])))
                .collect(),
        })
        .collect();
    // (None on the tree's branch: maybe on others', which its outline view
    // lists.)
    if stack.is_empty() {
        let message = match other_branches.as_slice() {
            [] if kind == "push" => format!(
                "This tree doesn't know the commits of {}.",
                crate::format::push_title(keys)
            ),
            [] => format!("No commit of this tree's mentions {}.", missing.join(", ")),
            branches => format!(
                "No commit on this tree's branch mentions {}, but some on {} do: see its explore page's outline view (?view=outline).",
                keys.replace(',', ", "),
                branches
                    .iter()
                    .map(|branch| branch.branch.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };
        return Err(ServerError::StickyProblem(ErrorDetails {
            layer: ErrorLayer::BadInput,
            message,
        }));
    }
    Ok((
        crate::try_import::TryPush {
            stack,
            truncated: data["truncated"].as_bool().unwrap_or(false),
            task_selections: 0,
            semantic_head: None,
            semantic_failure: None,
            landed: vec![],
            semantic_trunk: None,
        },
        LandedOf {
            kind: kind.to_string(),
            keys: keys.split(',').map(str::to_string).collect(),
            missing,
            other_branches,
            bounces: None,
            pushes,
        },
        landings,
    ))
}

// ## Syntax highlighting

/// The most bytes of a file whose lines are highlighted (bigger ones' are
/// plain text).
const MAX_HIGHLIGHTED_FILE: usize = 2 * 1024 * 1024;

/// A source listing's row's code (see `chunked_gzip::ROW_START`): its
/// `source-line` cell's HTML, with its symbols.
fn row_code(row: &str) -> Option<String> {
    const CODE: &str = r#"<code role="cell" class="source-line">"#;
    let start = row.find(CODE)? + CODE.len();
    let end = row.rfind("</code>")?;
    (start <= end).then(|| row[start..end].trim_end_matches('\n').to_string())
}

/// The view's hunks' lines' HTML (see `HunkLine`), as the source listings
/// have it, and their blame:
/// - Each line's code, highlighted, from the listing of the push's rebased
///   head (patched, for the lines a patch adds or keeps which are the head's
///   too) or of the indexed revision (now, for the lines before a patch which
///   are the indexed revision's, as all of those of the stack's first patch
///   changing a file are, the stack being rebased onto it), with their
///   symbols, whose SYM_INFO the view has (`sym_infos`, for the page's
///   `SYM_INFOS` by side; see context-menu.js); the other lines formatted as
///   their listings would be (`format::format_code`, without links).
/// - Each line's blame strip, by its revision's token-centric blame (the
///   patch's commit's, and its parent's), whose infos the view has
///   (`blame_infos`, for the page's `BLAME_INFOS`; see hyperblame.js).
/// Remote servers have no files' texts or blame, so their lines are plain.
/// Each renamed file's `RenameRivals`, if its patch removes other files of its
/// name, and theirs `ReviewFile::rival_of`, by their texts (`texts`, by
/// revision and path, as `add_line_html` has them).
fn add_rename_rivals(
    patches: &mut [ReviewPatch],
    texts: &BTreeMap<(String, String), Option<String>>,
) {
    let name = |path: &str| path.rsplit('/').next().unwrap_or(path).to_string();
    for patch in patches.iter_mut() {
        let (Some(parent), shown) = (
            patch.parent.clone(),
            patch.shown.clone().unwrap_or_else(|| patch.rev.clone()),
        ) else {
            continue;
        };
        let text = |rev: &str, path: &str| -> Option<&str> {
            texts
                .get(&(rev.to_string(), path.to_string()))?
                .as_deref()
                .filter(|text| text.len() <= MAX_RIVAL_BYTES)
        };
        let alike = |old: &str, new: &str| -> f32 {
            similar::TextDiff::configure()
                .timeout(std::time::Duration::from_millis(500))
                .diff_lines(old, new)
                .ratio()
        };
        let mut found: Vec<(usize, RenameRivals)> = vec![];
        for (f, file) in patch.files.iter().enumerate() {
            let Some(old_path) = file.old_path.as_deref() else {
                continue;
            };
            if file.status != "renamed" {
                continue;
            }
            let removed: Vec<&ReviewFile> = patch
                .files
                .iter()
                .filter(|other| {
                    other.status == "removed"
                        && other.path != old_path
                        && name(&other.path) == name(&file.path)
                })
                .take(MAX_RENAME_RIVALS)
                .collect();
            if removed.is_empty() {
                continue;
            }
            let (Some(new), Some(from)) = (text(&shown, &file.path), text(&parent, old_path))
            else {
                continue;
            };
            let rival = |path: &str, old: &str| Rival {
                path: path.to_string(),
                lines: old.lines().count(),
                alike: alike(old, new),
            };
            found.push((
                f,
                RenameRivals {
                    lines: new.lines().count(),
                    from: rival(old_path, from),
                    removed: removed
                        .iter()
                        .filter_map(|other| Some(rival(&other.path, text(&parent, &other.path)?)))
                        .collect(),
                },
            ));
        }
        for (f, rivals) in found {
            let renamed = patch.files[f].path.clone();
            for rival in &rivals.removed {
                if let Some(other) = patch
                    .files
                    .iter_mut()
                    .find(|other| other.status == "removed" && other.path == rival.path)
                {
                    other.rival_of = Some((renamed.clone(), rival.clone()));
                }
            }
            patch.files[f].rivals = Some(rivals);
        }
    }
}

pub async fn add_line_html(server: &(dyn AbstractServer + Send + Sync), view: &mut ReviewView) {
    async fn text(
        server: &(dyn AbstractServer + Send + Sync),
        texts: &mut BTreeMap<(String, String), Option<String>>,
        rev: &str,
        path: &str,
    ) -> Option<String> {
        let key = (rev.to_string(), path.to_string());
        if !texts.contains_key(&key) {
            let text = server.rev_text(rev, path).await.ok().flatten();
            texts.insert(key.clone(), text);
        }
        texts.get(&key).cloned().flatten()
    }
    fn formatted(path: &str, text: &str) -> Option<Vec<String>> {
        if text.len() > MAX_HIGHLIGHTED_FILE {
            return None;
        }
        match crate::languages::select_formatting(path) {
            crate::languages::FormatAs::Binary => None,
            format => Some(
                crate::format::format_code(
                    None,
                    &crate::file_format::jumpref::TreeJumprefs::default(),
                    format,
                    path,
                    text,
                    &[],
                )
                .0
                .into_iter()
                .map(|line| line.line)
                .collect(),
            ),
        }
    }
    // (The listing's rows of `listing`'s file at `path` for the lines of
    // `text` that `listing_text` has too, by their lines in `text`.)
    async fn listing_code(
        listing: &(dyn AbstractServer + Send + Sync),
        path: &str,
        text: &str,
        listing_text: &str,
        lines: &BTreeSet<u32>,
    ) -> BTreeMap<u32, String> {
        let map = crate::rev_lines::line_map(text.as_bytes(), listing_text.as_bytes());
        let at: BTreeMap<u32, u32> = lines
            .iter()
            .filter_map(|line| Some((*line, (*map.get((*line as usize).checked_sub(1)?)?)?)))
            .collect();
        let wanted: BTreeSet<u32> = at.values().copied().collect();
        if wanted.is_empty() {
            return BTreeMap::new();
        }
        let Ok(mut rows) = listing
            .fetch_html_lines(vec![(ustr::ustr(path), wanted)])
            .await
        else {
            return BTreeMap::new();
        };
        let Some(rows) = rows.remove(&ustr::ustr(path)) else {
            return BTreeMap::new();
        };
        at.into_iter()
            .filter_map(|(line, listing_line)| {
                Some((line, row_code(&rows.get(&listing_line)?.html)?))
            })
            .collect()
    }
    let meta = server.try_delta_meta();
    let base_server = meta.as_ref().and_then(|meta| server.old_side(&meta.base));
    let mut texts: BTreeMap<(String, String), Option<String>> = BTreeMap::new();
    let mut syms: [Vec<ustr::Ustr>; 2] = [vec![], vec![]];
    let mut blame_infos: Vec<Value> = vec![];
    // (A revision's file's blame, as a cell maker, once each.)
    let mut blames: BTreeMap<
        (String, String),
        Option<(usize, crate::hyperblame::page_blame::PageBlame)>,
    > = BTreeMap::new();
    // (The files earlier patches copied, by the path they copied, for the
    // summaries of the files later ones remove; see `RemovedSummary`.)
    let mut copied: HashMap<String, Vec<(usize, String)>> = HashMap::new();
    // (Its files' texts and blames, concurrently (see `concurrently`), in the
    // order the loop below asks for them, which is their blames' contexts'.)
    let mut wanted: Vec<(String, String)> = vec![];
    for patch in &view.patches {
        let shown = patch.shown.clone().unwrap_or_else(|| patch.rev.clone());
        for file in patch.files.iter().filter(|file| file.status != "binary") {
            if file.status != "removed" {
                wanted.push((shown.clone(), file.path.clone()));
            }
            if let (true, Some(parent)) = (file.status != "added", &patch.parent) {
                let old_path = file.old_path.clone().unwrap_or_else(|| file.path.clone());
                wanted.push((parent.clone(), old_path));
            }
        }
    }
    let mut seen = HashSet::new();
    wanted.retain(|key| seen.insert(key.clone()));
    let fetched = concurrently(server, wanted.clone(), |server, (rev, path)| async move {
        server.rev_text(&rev, &path).await.ok().flatten()
    })
    .await;
    for (key, text) in wanted.iter().cloned().zip(fetched) {
        texts.insert(key, text.flatten());
    }
    // (And their lines, highlighted (see `formatted`), on blocking threads of
    // their own, at most `REVIEW_CONCURRENCY` at once.)
    let formats: HashMap<(String, String), Option<Vec<String>>> = {
        use futures_util::stream::{self, StreamExt};
        let jobs: Vec<((String, String), String)> = wanted
            .iter()
            .filter_map(|key| Some((key.clone(), texts.get(key)?.clone()?)))
            .collect();
        stream::iter(jobs.into_iter().map(|(key, text)| async move {
            let path = key.1.clone();
            let lines = tokio::task::spawn_blocking(move || formatted(&path, &text))
                .await
                .ok()
                .flatten();
            (key, lines)
        }))
        .buffer_unordered(REVIEW_CONCURRENCY)
        .collect()
        .await
    };
    add_rename_rivals(&mut view.patches, &texts);
    let format_of = |rev: &str, path: &str, text: &Option<String>| -> Option<Vec<String>> {
        match formats.get(&(rev.to_string(), path.to_string())) {
            Some(lines) => lines.clone(),
            None => text.as_deref().and_then(|text| formatted(path, text)),
        }
    };
    let pages = concurrently(server, wanted.clone(), |server, (rev, path)| async move {
        server.token_blame(&rev, &path).await.ok().flatten()
    })
    .await;
    for (key, page) in wanted.into_iter().zip(pages) {
        let page = page.flatten().map(|page| {
            blame_infos.push(serde_json::to_value(&page.info).unwrap_or(Value::Null));
            (blame_infos.len() - 1, page)
        });
        blames.insert(key, page);
    }
    for (index, patch) in view.patches.iter_mut().enumerate() {
        let shown = patch.shown.clone().unwrap_or_else(|| patch.rev.clone());
        let parent = patch.parent.clone();
        for file in &mut patch.files {
            if file.status == "binary" {
                continue;
            }
            let old_path = file.old_path.clone().unwrap_or_else(|| file.path.clone());
            let now_text = match file.status.as_str() {
                "removed" => None,
                _ => text(server, &mut texts, &shown, &file.path).await,
            };
            let then_text = match (file.status.as_str(), &parent) {
                ("added", _) | (_, None) => None,
                (_, Some(parent)) => text(server, &mut texts, parent, &old_path).await,
            };
            let mut now_lines: BTreeSet<u32> = file
                .hunks
                .iter()
                .flat_map(|h| h.lines.iter().filter_map(|l| l.new))
                .collect();
            let mut then_lines: BTreeSet<u32> = file
                .hunks
                .iter()
                .flat_map(|h| h.lines.iter().filter_map(|l| l.old))
                .collect();
            // (And the lines around its hunks which their page can show,
            // unchanged on both sides; see `expansions`.)
            let expansions = match (&now_text, &then_text) {
                (Some(now_text), Some(then_text)) => {
                    let count = now_text.lines().count() as u32;
                    let mut old_of: Vec<Option<u32>> = vec![None; count as usize];
                    let map = crate::rev_lines::line_map(then_text.as_bytes(), now_text.as_bytes());
                    for (old, new) in map.iter().enumerate() {
                        if let Some(slot) = new
                            .and_then(|new| (new as usize).checked_sub(1))
                            .and_then(|index| old_of.get_mut(index))
                        {
                            *slot = Some(old as u32 + 1);
                        }
                    }
                    let spans: Vec<Option<(u32, u32)>> = file
                        .hunks
                        .iter()
                        .map(|hunk| {
                            let mut news = hunk.lines.iter().filter_map(|line| line.new);
                            let first = news.next()?;
                            Some(news.fold((first, first), |(a, b), n| (a.min(n), b.max(n))))
                        })
                        .collect();
                    expansions(&spans, &old_of, count)
                }
                // (A new file's, none of whose lines are the same as they
                // were, only for the hunks just around its hunks; see
                // `continues_html`.)
                (Some(now_text), None) if file.status == "added" => {
                    let count = now_text.lines().count() as u32;
                    let spans: Vec<Option<(u32, u32)>> = file
                        .hunks
                        .iter()
                        .map(|hunk| {
                            let mut news = hunk.lines.iter().filter_map(|line| line.new);
                            let first = news.next()?;
                            Some(news.fold((first, first), |(a, b), n| (a.min(n), b.max(n))))
                        })
                        .collect();
                    expansions(&spans, &vec![None; count as usize], count)
                }
                _ => vec![Expansion::default(); file.hunks.len()],
            };
            for expansion in &expansions {
                for (new, old) in expansion.before.iter().chain(&expansion.after) {
                    now_lines.insert(*new);
                    then_lines.insert(*old);
                }
            }
            // (Its lines from the listings: patched, the head's; now, the
            // indexed revision's.)
            let mut now_code = BTreeMap::new();
            let mut then_code = BTreeMap::new();
            if let Some(meta) = &meta {
                if let (Some(now_text), Some(head_text)) = (
                    &now_text,
                    text(server, &mut texts, &meta.head, &file.path).await,
                ) {
                    now_code =
                        listing_code(server, &file.path, now_text, &head_text, &now_lines).await;
                }
                if let (Some(then_text), Some(base), Some(base_text)) = (
                    &then_text,
                    base_server.as_deref(),
                    text(server, &mut texts, &meta.base, &old_path).await,
                ) {
                    then_code =
                        listing_code(base, &old_path, then_text, &base_text, &then_lines).await;
                }
            }
            syms[0].extend(
                then_code
                    .values()
                    .flat_map(|html| crate::abstract_server::sym_info::html_symbols(html)),
            );
            syms[1].extend(
                now_code
                    .values()
                    .flat_map(|html| crate::abstract_server::sym_info::html_symbols(html)),
            );
            let now_fmt = format_of(&shown, &file.path, &now_text);
            let then_fmt = match &parent {
                Some(parent) => format_of(parent, &old_path, &then_text),
                None => then_text.as_deref().and_then(|t| formatted(&old_path, t)),
            };
            // (Their blames.)
            let mut blame_of = async |rev: Option<&str>, path: &str| -> Option<usize> {
                let rev = rev?;
                let key = (rev.to_string(), path.to_string());
                if !blames.contains_key(&key) {
                    let page = server
                        .token_blame(rev, path)
                        .await
                        .ok()
                        .flatten()
                        .map(|page| {
                            blame_infos
                                .push(serde_json::to_value(&page.info).unwrap_or(Value::Null));
                            (blame_infos.len() - 1, page)
                        });
                    blames.insert(key.clone(), page);
                }
                blames.get(&key)?.as_ref().map(|(ctx, _)| *ctx)
            };
            let now_ctx = match file.status.as_str() {
                "removed" => None,
                _ => blame_of(Some(&shown), &file.path).await,
            };
            let then_ctx = match file.status.as_str() {
                "added" => None,
                _ => blame_of(parent.as_deref(), &old_path).await,
            };
            let cell = |ctx: Option<usize>, line: Option<u32>| -> Option<BlameCell> {
                let ctx = ctx?;
                let line = line?;
                let (_, page) = blames.values().flatten().find(|(index, _)| *index == ctx)?;
                let strip = page.lines.get((line as usize).checked_sub(1)?)?;
                let (classes, data) = strip.strip_attrs();
                Some(BlameCell {
                    ctx,
                    line,
                    commit: strip
                        .commit
                        .and_then(|commit| page.info.commits.get(commit))
                        .map(|commit| commit.0.clone()),
                    classes,
                    data,
                })
            };
            // (A line's tokens, by who they are in the history, for
            // `add_moved_lines`.)
            let tokens = |ctx: Option<usize>, line: Option<u32>| -> Vec<TokenRun> {
                let found = (|| {
                    let ctx = ctx?;
                    let (_, page) = blames.values().flatten().find(|(index, _)| *index == ctx)?;
                    let strip = page.lines.get((line? as usize).checked_sub(1)?)?;
                    Some((page, strip))
                })();
                let Some((page, strip)) = found else {
                    return vec![];
                };
                strip
                    .entries
                    .iter()
                    .flat_map(|entry| {
                        let commit = page.info.commits.get(entry.commit).map(|c| c.0.clone());
                        let path = page.info.paths.get(entry.path).cloned();
                        entry.tokens.iter().filter_map(move |range| {
                            Some(TokenRun {
                                commit: commit.clone()?,
                                path: path.clone()?,
                                first: *range.start(),
                                last: *range.end(),
                            })
                        })
                    })
                    .collect()
            };
            let at = |lines: &Option<Vec<String>>, n: Option<u32>| -> Option<String> {
                lines.as_ref()?.get((n? as usize).checked_sub(1)?).cloned()
            };
            for hunk in &mut file.hunks {
                for line in &mut hunk.lines {
                    if line.kind != "+" {
                        line.then_html = line
                            .old
                            .and_then(|n| then_code.get(&n).cloned())
                            .or_else(|| at(&then_fmt, line.old));
                        line.then_blame = cell(then_ctx, line.old);
                        if line.kind == "-" {
                            line.then_tokens = tokens(then_ctx, line.old);
                            line.then_plain = line.then_html.clone();
                        }
                    }
                    if line.kind != "-" {
                        line.now_html = line
                            .new
                            .and_then(|n| now_code.get(&n).cloned())
                            .or_else(|| at(&now_fmt, line.new));
                        line.now_blame = cell(now_ctx, line.new);
                        if line.kind == "+" {
                            line.now_tokens = tokens(now_ctx, line.new);
                            line.now_plain = line.now_html.clone();
                        }
                    }
                }
                // (And the words its changes change.)
                mark_word_changes(&mut hunk.lines);
            }
            // (And the lines around them; see `expansions`.)
            let now_rows: Vec<&str> = now_text
                .as_deref()
                .map(|text| text.lines().collect())
                .unwrap_or_default();
            for (hunk, expansion) in file.hunks.iter_mut().zip(&expansions) {
                let line = |&(new, old): &(u32, u32)| HunkLine {
                    kind: " ".to_string(),
                    old: Some(old),
                    new: Some(new),
                    text: now_rows
                        .get((new as usize).saturating_sub(1))
                        .map_or_else(String::new, |text| text.to_string()),
                    then_html: then_code
                        .get(&old)
                        .cloned()
                        .or_else(|| at(&then_fmt, Some(old))),
                    now_html: now_code
                        .get(&new)
                        .cloned()
                        .or_else(|| at(&now_fmt, Some(new))),
                    then_blame: cell(then_ctx, Some(old)),
                    now_blame: cell(now_ctx, Some(new)),
                    ..Default::default()
                };
                hunk.expand_before = expansion.before.iter().map(line).collect();
                hunk.expand_after = expansion.after.iter().map(line).collect();
                hunk.beyond_before = expansion.beyond_before;
                hunk.beyond_after = expansion.beyond_after;
                hunk.continues_before = expansion.before_hunk;
                hunk.continues_after = expansion.after_hunk;
            }
        }
        // (And the lines it moved, now that its files' lines have their
        // tokens.)
        add_moved_lines(&mut view.moved, &mut view.moved_to, patch);
        fold_moved_removals(&mut view.moved, &view.moved_to, patch);
        // (And its files summed up rather than shown, now that their lines
        // say where they moved: their summaries, by their copies' tokens as
        // they are with it, instead of their hunks.)
        for file in patch.files.iter_mut().filter(|file| file.summarized()) {
            let mut copies = vec![];
            for (from, path) in copied.get(&file.path).into_iter().flatten() {
                let key = (shown.clone(), path.clone());
                let tokens = match blames.get(&key) {
                    Some(page) => page.as_ref().map(|(_, page)| TokenIndex::of_blame(page)),
                    None => server
                        .token_blame(&shown, path)
                        .await
                        .ok()
                        .flatten()
                        .map(|page| TokenIndex::of_blame(&page)),
                };
                copies.push((*from, path.clone(), tokens));
            }
            // (Its boilerplate, by its text as it was.)
            let boilerplate = match &parent {
                Some(parent) => {
                    let old_path = file.old_path.clone().unwrap_or_else(|| file.path.clone());
                    text(server, &mut texts, parent, &old_path)
                        .await
                        .map(|text| boilerplate_lines(&old_path, &text))
                        .unwrap_or_default()
                }
                None => BTreeSet::new(),
            };
            file.removed = Some(removed_summary(file, &view.moved_to, &copies, &boilerplate));
            file.hunks.clear();
        }
        for file in &patch.files {
            if file.status == "copied"
                && let Some(old_path) = &file.old_path
                && *old_path != file.path
            {
                copied
                    .entry(old_path.clone())
                    .or_default()
                    .push((index, file.path.clone()));
            }
        }
    }
    // (The symbols' SYM_INFO, now by the indexed revision's server, and
    // patched by the push's.)
    let mut infos = vec![];
    for (side, side_server) in [(0, base_server.as_deref().unwrap_or(server)), (1, server)] {
        let mut info = BTreeMap::new();
        let mut traversed = ustr::UstrMap::default();
        crate::abstract_server::sym_info::add_syms_info(
            side_server,
            std::mem::take(&mut syms[side]),
            &mut info,
            &mut traversed,
        )
        .await;
        infos.push(crate::abstract_server::sym_info::script_json(&info));
    }
    view.sym_infos = Some(json!({
        "now": serde_json::from_str::<Value>(&infos[0]).unwrap_or(json!({})),
        "patched": serde_json::from_str::<Value>(&infos[1]).unwrap_or(json!({})),
    }));
    view.blame_infos = blame_infos;
    add_later_changes(view, &texts);
}

/// How much of an added line's tokens must have been lines its patch removes
/// elsewhere for it to have moved (see `add_moved_lines`).
const MOVED_SHARE: f64 = 0.5;

/// How many of their tokens a hunk's lines moved from one place must have
/// been lines removed there, for them to be a move rather than a few lines
/// of punctuation the history got from there (ex: a `}`, within a file, which
/// the history takes from another hunk's removal as readily as not).
const MOVED_MIN_TOKENS: u32 = 4;

/// The most of a move's removed lines its popup shows.
const MOVED_LINES: usize = 6;

/// How many removed lines which aren't a move's sources (but blank ones) can
/// be between two that are for them to be shown together, in one of its
/// sources' clusters (see `moved_source_clusters`).
const MOVED_SOURCE_GAP: usize = 8;

/// The least share of a move's tokens that a cluster of its sources must have
/// to be shown (see `moved_source_clusters`), but its biggest.
const MOVED_SOURCE_SHARE: f64 = 0.1;

/// The lines a move's lines got their tokens from (`tokens`, the counts by
/// line, indices into a hunk's `lines`) which its "Moved from" group shows as
/// they were: its sources, in clusters of lines with at most
/// `MOVED_SOURCE_GAP` other removed lines (but blank ones) between them, of
/// those with at least `MOVED_SOURCE_SHARE` of its tokens (and the biggest),
/// each cluster's first and last.  So that a few tokens from far away (ex: a
/// name from a line another move took, mozsearch's pull request 1161's
/// scip-indexer.rs's `searchfox_path`) don't make it show all the removed
/// lines between there and its other sources (114 there, before them).
fn moved_source_clusters(lines: &[HunkLine], tokens: &BTreeMap<usize, u32>) -> Vec<(usize, usize)> {
    let mut clusters: Vec<(usize, usize, u32)> = vec![];
    for (&l, &n) in tokens {
        if lines[l].kind != "-" {
            continue;
        }
        match clusters.last_mut() {
            Some((_, last, total))
                if (*last + 1..l)
                    .filter(|&i| lines[i].kind == "-" && !lines[i].text.trim().is_empty())
                    .count()
                    <= MOVED_SOURCE_GAP =>
            {
                *last = l;
                *total += n;
            }
            _ => clusters.push((l, l, n)),
        }
    }
    let all: u32 = clusters.iter().map(|(_, _, n)| n).sum();
    let biggest = clusters.iter().map(|(_, _, n)| *n).max().unwrap_or(0);
    clusters
        .into_iter()
        .filter(|&(_, _, n)| n == biggest || f64::from(n) >= MOVED_SOURCE_SHARE * f64::from(all))
        .map(|(first, last, _)| (first, last))
        .collect()
}

/// Marks the lines `patch` moved (see `HunkLine::moved`), into `moved`: its
/// added lines most of whose tokens (`MOVED_SHARE`) were lines it removes in
/// another hunk or file, by who the tokens are in the history (their commit,
/// path then and indices; see `TokenRun`), as the token-centric history
/// follows them where they go (rather than by their text, which the move may
/// change); a removed line of the same diff hunk (see `ReviewHunk::diff_hunk`,
/// which `split_hunk` may have split) is an edit, not a move, but for one in
/// another of its parts of the same definition, which other changes are
/// between (see `same_edit`).  Each
/// hunk's moved lines are grouped by the hunk they came from (consecutive
/// lines, but for blank ones between them), each group with its lines as
/// they were there (the removed lines it got its tokens from, and those
/// between them) and as they are here, their words' changes marked (see
/// `mark_word_changes`), for the hunk's code against where it moved from
/// (see `moved_html`).  And the removed lines they got their tokens from,
/// where they moved to (`HunkLine::moved_to`, into `moved_to`), whose hunk
/// sums up where its lines went (`ReviewHunk::moved_to`; see
/// `moved_to_html`).
fn add_moved_lines(
    moved: &mut Vec<MovedFrom>,
    moved_to: &mut Vec<MovedTo>,
    patch: &mut ReviewPatch,
) {
    type At = (usize, usize, usize);
    // The removed lines' tokens, by their commit and path: each run's first
    // and last token, and its line.
    let mut removed: HashMap<(&str, &str), Vec<(u32, u32, At)>> = HashMap::new();
    for (f, file) in patch.files.iter().enumerate() {
        for (h, hunk) in file.hunks.iter().enumerate() {
            for (l, line) in hunk.lines.iter().enumerate() {
                if line.kind != "-" {
                    continue;
                }
                for run in &line.then_tokens {
                    removed
                        .entry((run.commit.as_str(), run.path.as_str()))
                        .or_default()
                        .push((run.first, run.last, (f, h, l)));
                }
            }
        }
    }
    if removed.is_empty() {
        return;
    }
    // Each moved line's lines it got its tokens from, and how many from each.
    let mut sources: BTreeMap<At, BTreeMap<At, u32>> = BTreeMap::new();
    for (f, file) in patch.files.iter().enumerate() {
        for (h, hunk) in file.hunks.iter().enumerate() {
            for (l, line) in hunk.lines.iter().enumerate() {
                if line.kind != "+" || line.now_tokens.is_empty() {
                    continue;
                }
                let total: u32 = line.now_tokens.iter().map(|r| r.last - r.first + 1).sum();
                // (A removed line is the same edit's as this one if it's in
                // the same diff hunk: in the same part of it (see
                // `split_hunk`), or in a part of another definition's (ex: a
                // removed definition's lines, which another's replaced
                // beside them), or in a part of the same definition's with
                // no kept line between them (ex: a function's body replaced
                // by a shorter one, past a declaration added before it).
                // But one in a part of the same definition's past a kept
                // line moved: ex: bug 1416384's patch 3's (part 2b's)
                // nsGlobalWindowInner.h's ToSupports, which the diff removed after
                // nsGlobalWindow's class, and added (taking
                // nsGlobalWindowInner) after the old nsGlobalWindowInner's
                // lines, which it removed too, past the kept end of theirs.)
                let in_diff_hunk =
                    |at: &At| at.0 == f && file.hunks[at.1].diff_hunk == hunk.diff_hunk;
                let past_kept = |at: &At| {
                    let (Some(old), Some(new)) = (file.hunks[at.1].lines[at.2].old, line.new)
                    else {
                        return false;
                    };
                    file.hunks
                        .iter()
                        .filter(|other| other.diff_hunk == hunk.diff_hunk)
                        .flat_map(|other| &other.lines)
                        .filter(|kept| kept.kind == " ")
                        .any(|kept| match (kept.old, kept.new) {
                            (Some(k_old), Some(k_new)) => {
                                (k_old > old && k_new < new) || (k_old < old && k_new > new)
                            }
                            _ => false,
                        })
                };
                let same_edit = |at: &At| {
                    in_diff_hunk(at)
                        && (at.1 == h || file.hunks[at.1].def != hunk.def || !past_kept(at))
                };
                let mut found: BTreeMap<At, u32> = BTreeMap::new();
                for run in &line.now_tokens {
                    let Some(runs) = removed.get(&(run.commit.as_str(), run.path.as_str())) else {
                        continue;
                    };
                    // (Its tokens which its own diff hunk removes are its
                    // edit's, or its move's within it, not a move's from
                    // elsewhere, even where another file removes them too: a
                    // copy's lineage has the same tokens, ex: bug 1416384's
                    // nsGlobalWindowInner.cpp and nsGlobalWindowOuter.cpp,
                    // copies of nsGlobalWindow.cpp, whose
                    // EnsureScriptEnvironment patch 13 edited in one and
                    // removed from the other at once; and the two .h files'
                    // ToSupports, which patch 3 moved within each.)
                    let own: Vec<(u32, u32)> = runs
                        .iter()
                        .filter(|(_, _, at)| in_diff_hunk(at))
                        .filter_map(|&(first, last, _)| {
                            let (lo, hi) = (run.first.max(first), run.last.min(last));
                            (lo <= hi).then_some((lo, hi))
                        })
                        .collect();
                    for &(first, last, at) in runs {
                        if same_edit(&at) {
                            continue;
                        }
                        let (lo, hi) = (run.first.max(first), run.last.min(last));
                        if lo <= hi {
                            let edited: u32 = match in_diff_hunk(&at) {
                                true => 0,
                                false => (lo..=hi)
                                    .filter(|i| own.iter().any(|&(a, b)| a <= *i && *i <= b))
                                    .count() as u32,
                            };
                            let tokens = hi - lo + 1 - edited;
                            if tokens > 0 {
                                *found.entry(at).or_default() += tokens;
                            }
                        }
                    }
                }
                let matched: u32 = found.values().sum();
                if matched > 0 && f64::from(matched) >= MOVED_SHARE * f64::from(total) {
                    sources.insert((f, h, l), found);
                }
            }
        }
    }
    if sources.is_empty() {
        return;
    }
    // The groups: each hunk's runs of moved lines from the same hunk.
    struct Group {
        at: (usize, usize),
        from: (usize, usize),
        first: usize,
        last: usize,
        /// Its source lines, and how many of its tokens each gave.
        sources: BTreeMap<usize, u32>,
        tokens: u32,
    }
    impl Group {
        fn add(&mut self, l: usize, lines: &BTreeMap<At, u32>) {
            self.last = l;
            for (at, tokens) in lines {
                if (at.0, at.1) == self.from {
                    *self.sources.entry(at.2).or_default() += tokens;
                    self.tokens += tokens;
                }
            }
        }
    }
    let mut groups: Vec<Group> = vec![];
    for (f, file) in patch.files.iter().enumerate() {
        for (h, hunk) in file.hunks.iter().enumerate() {
            let mut current: Option<Group> = None;
            for (l, line) in hunk.lines.iter().enumerate() {
                let from = sources.get(&(f, h, l)).map(|lines| {
                    // (The hunk it got most of its tokens from, for one from
                    // several: of those with as many, one of its own file's,
                    // then the first.  A copy's lineage has the same tokens,
                    // so where a patch removes them from both copies, its
                    // own file's removal is the move's, rather than the
                    // copy's which sorts first: ex: bug 1416384's patch 3's
                    // nsGlobalWindowOuter.h's Cast, moved up from its old
                    // nsGlobalWindowOuter subclass, which nsGlobalWindowInner.h
                    // removed too.)
                    let (most, _) = lines
                        .iter()
                        .fold(
                            BTreeMap::<(usize, usize), u32>::new(),
                            |mut hunks, (at, n)| {
                                *hunks.entry((at.0, at.1)).or_default() += n;
                                hunks
                            },
                        )
                        .into_iter()
                        .max_by_key(|&((from_file, from_hunk), n)| {
                            (n, from_file == f, std::cmp::Reverse((from_file, from_hunk)))
                        })
                        .expect("a source");
                    (most, lines)
                });
                match (from, current.as_mut()) {
                    (Some((hunk_at, lines)), Some(group)) if group.from == hunk_at => {
                        group.add(l, lines);
                    }
                    (Some((hunk_at, lines)), _) => {
                        groups.extend(current.take());
                        let mut group = Group {
                            at: (f, h),
                            from: hunk_at,
                            first: l,
                            last: l,
                            sources: BTreeMap::new(),
                            tokens: 0,
                        };
                        group.add(l, lines);
                        current = Some(group);
                    }
                    // (Blank added lines between a group's lines are its.)
                    (None, Some(_)) if line.kind == "+" && line.text.trim().is_empty() => {}
                    (None, _) => groups.extend(current.take()),
                }
            }
            groups.extend(current.take());
        }
    }
    groups.retain(|group| group.tokens >= MOVED_MIN_TOKENS);
    // Their lines, as they were and are, and where they moved from.
    let mut added: Vec<((usize, usize), MovedGroup, Vec<usize>)> = vec![];
    // (And the lines they moved from: their hunk, their lines, and where to.)
    let mut sources_moved: Vec<((usize, usize), Vec<usize>, usize)> = vec![];
    for group in groups {
        let from_file = &patch.files[group.from.0];
        let from_hunk = &from_file.hunks[group.from.1];
        // (Its sources' clusters, and the removed lines between them which
        // aren't shown, which a row says; see `moved_source_clusters`.)
        let clusters = moved_source_clusters(&from_hunk.lines, &group.sources);
        if clusters.is_empty() {
            continue;
        }
        let mut was: Vec<HunkLine> = vec![];
        for (c, &(first, last)) in clusters.iter().enumerate() {
            let gap = match c {
                0 => 0,
                _ => from_hunk.lines[clusters[c - 1].1 + 1..first]
                    .iter()
                    .filter(|line| line.kind == "-")
                    .count() as u32,
            };
            let mut cluster: Vec<HunkLine> = from_hunk.lines[first..=last]
                .iter()
                .filter(|line| line.kind == "-")
                .map(|line| HunkLine {
                    kind: "-".to_string(),
                    old: line.old,
                    text: line.text.clone(),
                    then_html: line.then_plain.clone(),
                    then_blame: line.then_blame.clone(),
                    ..Default::default()
                })
                .collect();
            if let Some(line) = cluster.first_mut() {
                line.gap_before = gap;
            }
            was.extend(cluster);
        }
        let shown_sources: BTreeSet<usize> = group
            .sources
            .keys()
            .copied()
            .filter(|&l| {
                clusters
                    .iter()
                    .any(|&(first, last)| first <= l && l <= last)
            })
            .collect();
        // (Its moved lines say so here too, and the blank lines between
        // them, which have no tokens to have moved, as a blame strip's blank
        // lines take their neighbors' commit, but not those between two
        // moves, which stay apart; see `blank_lines_between`.)
        let index = moved.len();
        let hunk = &patch.files[group.at.0].hunks[group.at.1];
        let moved_here: BTreeSet<usize> = (group.first..=group.last)
            .filter(|l| sources.contains_key(&(group.at.0, group.at.1, *l)))
            .collect();
        let blank_here = blank_lines_between(&hunk.lines, &moved_here, "+");
        let is_moved = |l: usize| moved_here.contains(&l) || blank_here.contains(&l);
        let is: Vec<HunkLine> = (group.first..=group.last)
            .map(|l| {
                let line = &hunk.lines[l];
                HunkLine {
                    kind: "+".to_string(),
                    new: line.new,
                    text: line.text.clone(),
                    now_html: line.now_plain.clone(),
                    now_blame: line.now_blame.clone(),
                    moved: is_moved(l).then_some(index),
                    ..Default::default()
                }
            })
            .collect();
        let then_path = from_file
            .old_path
            .clone()
            .unwrap_or_else(|| from_file.path.clone());
        // (Its hunk's definition, else the innermost of the file's as it was
        // which has its lines, ex: a removed file's, whose one hunk is in
        // none; asuth, 2026-12-13: "providing the name of the enclosing
        // function/method that it was moved from ... could be quite useful",
        // as to whether it's really a move.)
        let (was_first, was_last) = (
            was.iter().filter_map(|line| line.old).min().unwrap_or(0),
            was.iter().filter_map(|line| line.old).max().unwrap_or(0),
        );
        let def = from_hunk
            .def
            .as_deref()
            .and_then(|id| {
                from_file
                    .defs
                    .iter()
                    .find(|def| def.id == id)
                    .map(|def| def.pretty.clone())
            })
            .or_else(|| {
                from_file
                    .old_defs
                    .iter()
                    .filter(|(first, last, _)| *first <= was_first && was_last <= *last)
                    .min_by_key(|(first, last, _)| last - first)
                    .map(|(_, _, pretty)| pretty.clone())
            });
        // (A file summed up rather than shown has its summary's element, in
        // its first hunk's section; see `RemovedSummary`.)
        let summarized = from_file.summarized();
        let from = MovedFrom {
            path: then_path.clone(),
            first: was.iter().filter_map(|line| line.old).min().unwrap_or(0),
            last: was.iter().filter_map(|line| line.old).max().unwrap_or(0),
            element: match (summarized, from_file.hunks.first()) {
                (true, Some(first)) => element_id(&from_file.id, first.section),
                _ => element_id(&from_hunk.id, from_hunk.section),
            },
            def,
            lines: was
                .iter()
                .take(MOVED_LINES)
                .map(|line| note_line_html(line.then_html.as_ref(), line))
                .collect(),
            was: summarized.then(|| patch.rev.clone()),
        };
        // (Where to: its moved lines here, for the lines it moved from.)
        let to_file = &patch.files[group.at.0];
        let here: Vec<&HunkLine> = is.iter().filter(|line| line.moved.is_some()).collect();
        let to = MovedTo {
            path: to_file.path.clone(),
            first: here.iter().filter_map(|line| line.new).min().unwrap_or(0),
            last: here.iter().filter_map(|line| line.new).max().unwrap_or(0),
            element: element_id(&hunk.id, hunk.section),
            def: hunk.def.as_deref().and_then(|id| {
                to_file
                    .defs
                    .iter()
                    .find(|def| def.id == id)
                    .map(|def| def.pretty.clone())
            }),
            // (Without the blank lines between its lines.)
            lines: here
                .iter()
                .filter(|line| !line.text.trim().is_empty())
                .take(MOVED_LINES)
                .map(|line| note_line_html(line.now_html.as_ref(), line))
                .collect(),
        };
        let mut lines = was;
        lines.extend(is);
        mark_word_changes(&mut lines);
        let moved_lines: Vec<usize> = (group.first..=group.last)
            .filter(|l| is_moved(*l))
            .collect();
        let from_lines: BTreeSet<usize> = shown_sources
            .iter()
            .copied()
            .filter(|&l| from_hunk.lines[l].kind == "-")
            .collect();
        let from_blank = blank_lines_between(&from_hunk.lines, &from_lines, "-");
        let from_lines: Vec<usize> = from_lines.union(&from_blank).copied().collect();
        sources_moved.push((group.from, from_lines, moved_to.len()));
        moved_to.push(to);
        moved.push(from.clone());
        let group_lines = MovedGroup {
            from,
            from_index: index,
            then_path,
            lines,
        };
        added.push((group.at, group_lines, moved_lines));
    }
    for ((f, h), group, moved_lines) in added {
        let hunk = &mut patch.files[f].hunks[h];
        for l in moved_lines {
            hunk.lines[l].moved = Some(group.from_index);
        }
        hunk.moved.push(group);
    }
    // (A line moved to several places says the first; its hunk, all of
    // them, in its lines' order.)
    sources_moved.sort_by_key(|(at, lines, _)| (*at, lines.first().copied()));
    for ((f, h), lines, index) in sources_moved {
        let hunk = &mut patch.files[f].hunks[h];
        for l in lines {
            hunk.lines[l].moved_to.get_or_insert(index);
        }
        if !hunk.moved_to.contains(&moved_to[index]) {
            hunk.moved_to.push(moved_to[index].clone());
        }
    }
}

/// The lines of `lines` between two of the `marked` ones (indices, ex: a
/// move's lines in a hunk) which are all blank lines of the kind `kind` ("+"
/// or "-"), and so are marked with them (ex: a moved function's blank lines,
/// which have no tokens and so no history of their own); but not lines
/// before the first or after the last, nor any between two marked lines if
/// a line between them isn't blank (or isn't of the kind), which keeps two
/// moves apart (each is marked by itself).
fn blank_lines_between(
    lines: &[HunkLine],
    marked: &BTreeSet<usize>,
    kind: &str,
) -> BTreeSet<usize> {
    let mut blank = BTreeSet::new();
    let marked: Vec<usize> = marked.iter().copied().collect();
    for pair in marked.windows(2) {
        let between = pair[0] + 1..pair[1];
        if !between.is_empty()
            && between.clone().all(|l| {
                lines
                    .get(l)
                    .is_some_and(|line| line.kind == kind && line.text.trim().is_empty())
            })
        {
            blank.extend(between);
        }
    }
    blank
}

/// Folds the hunks of `patch` which only remove lines it moved to other hunks
/// of the same definition and section (see `ReviewHunk::folded_into_move`;
/// ex: bug 1416384's patch 3's GetInnerWindowWithId, which moved up its
/// file, whose removal hunk's "was lines" showed the lines its move's group
/// shows as they were, under the same heading): each of their non-blank
/// lines moved (`HunkLine::moved_to`) to such a hunk.  Their moves' groups
/// (and `moved`, for the lines' popups) then name the definition's element,
/// and the lines as they were (`MovedFrom::was`).
fn fold_moved_removals(moved: &mut [MovedFrom], moved_to: &[MovedTo], patch: &mut ReviewPatch) {
    let rev = patch.rev.clone();
    for file in &mut patch.files {
        let elements: Vec<String> = file
            .hunks
            .iter()
            .map(|hunk| element_id(&hunk.id, hunk.section))
            .collect();
        let mut folded: Vec<(usize, String)> = vec![];
        for (h, hunk) in file.hunks.iter().enumerate() {
            let Some(def) = &hunk.def else {
                continue;
            };
            if hunk.lines.iter().any(|line| line.kind == "+") {
                continue;
            }
            let mut removed = hunk
                .lines
                .iter()
                .filter(|line| line.kind == "-" && !line.text.trim().is_empty())
                .peekable();
            if removed.peek().is_none() {
                continue;
            }
            let all_here = removed.all(|line| {
                line.moved_to
                    .and_then(|index| moved_to.get(index))
                    .is_some_and(|to| {
                        to.path == file.path
                            && elements
                                .iter()
                                .position(|e| *e == to.element)
                                .is_some_and(|d| {
                                    d != h
                                        && file.hunks[d].def.as_ref() == Some(def)
                                        && file.hunks[d].section == hunk.section
                                })
                    })
            });
            if all_here {
                folded.push((h, element_id(def, hunk.section)));
            }
        }
        for (h, def_element) in folded {
            file.hunks[h].folded_into_move = true;
            let source = &elements[h];
            for from in moved.iter_mut().filter(|from| from.element == *source) {
                from.element = def_element.clone();
                from.was = Some(rev.clone());
            }
            for group in file
                .hunks
                .iter_mut()
                .flat_map(|hunk| hunk.moved.iter_mut())
                .filter(|group| group.from.element == *source)
            {
                group.from.element = def_element.clone();
                group.from.was = Some(rev.clone());
            }
        }
    }
}

/// How many of a file's lines before and after a hunk its page can show,
/// when asked to (see `ReviewHunk::expand_before`): a few more than its
/// context (`CONTEXT_LINES`, which ends at its definition), or all of them to
/// the next hunk if there are at most twice as many, so that a hunk read
/// beside another (ex: an `#ifdef`'s and its `#endif`'s) can be seen with
/// what's between them.
pub const EXPAND_LINES: u32 = 10;

/// The lines a hunk's page can show around it (see `expansions`): before
/// and after it, each as (its new-side line, its old-side line), and how many
/// more lines there are past them; and the hunks (indices into the file's)
/// whose lines are just past them, if there are no more lines between (see
/// `ReviewHunk::continues_after`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Expansion {
    pub before: Vec<(u32, u32)>,
    pub beyond_before: u32,
    pub after: Vec<(u32, u32)>,
    pub beyond_after: u32,
    pub before_hunk: Option<usize>,
    pub after_hunk: Option<usize>,
}

/// The lines around each of a file's hunks (by their new-side lines,
/// `spans`) which its page can show (see `ReviewHunk::expand_before`), in a
/// file of `count` lines as patched: up to `EXPAND_LINES` before and after
/// it (or all of the lines to the next hunk, if they're at most twice as
/// many), but not into another hunk, and only those the same in the file as
/// it was (`old_of`, each line's line there, if it's unchanged; see
/// `rev_lines::line_map`), nearest the hunk first.
pub fn expansions(
    spans: &[Option<(u32, u32)>],
    old_of: &[Option<u32>],
    count: u32,
) -> Vec<Expansion> {
    let old = |new: u32| {
        old_of
            .get((new as usize).checked_sub(1)?)
            .copied()
            .flatten()
    };
    spans
        .iter()
        .map(|span| {
            let Some((first, last)) = *span else {
                return Expansion::default();
            };
            // (The hunks before and after it: of those ending (or starting)
            // nearest it, the longest, then the first.)
            let indexed = || {
                spans
                    .iter()
                    .enumerate()
                    .filter_map(|(i, span)| span.map(|span| (i, span)))
            };
            let prev = indexed()
                .filter(|(_, (_, end))| *end < first)
                .max_by_key(|(i, (start, end))| (*end, end - start, std::cmp::Reverse(*i)));
            let next = indexed()
                .filter(|(_, (start, _))| *start > last)
                .min_by_key(|(i, (start, end))| (*start, std::cmp::Reverse(end - start), *i));
            let prev_end = prev.map_or(0, |(_, (_, end))| end);
            let next_start = next.map_or(count + 1, |(_, (start, _))| start);
            let cap = |gap: u32| match gap <= 2 * EXPAND_LINES {
                true => gap as usize,
                false => EXPAND_LINES as usize,
            };
            let mut before = vec![];
            let before_cap = cap(first.saturating_sub(prev_end + 1));
            let mut line = first;
            while line > prev_end + 1 && before.len() < before_cap {
                line -= 1;
                match old(line) {
                    Some(old) => before.push((line, old)),
                    None => break,
                }
            }
            before.reverse();
            let mut after = vec![];
            let after_cap = cap((next_start - 1).saturating_sub(last));
            let mut line = last;
            while line + 1 < next_start && after.len() < after_cap {
                line += 1;
                match old(line) {
                    Some(old) => after.push((line, old)),
                    None => break,
                }
            }
            let beyond_before = before
                .first()
                .map_or(first, |(line, _)| *line)
                .saturating_sub(prev_end + 1);
            let beyond_after =
                (next_start - 1).saturating_sub(after.last().map_or(last, |(line, _)| *line));
            Expansion {
                before_hunk: prev.filter(|_| beyond_before == 0).map(|(i, _)| i),
                after_hunk: next.filter(|_| beyond_after == 0).map(|(i, _)| i),
                beyond_before,
                beyond_after,
                before,
                after,
            }
        })
        .collect()
}

/// The most of a later change's added lines its popup shows.
const LATER_LINES: usize = 6;

/// A line's HTML (`html`, a side's, else its text) for a note about another
/// line (see try-review.js's `addLineNotes`): in a `tr-all-marked` span if all
/// of its words are marked, whose marks' underlines are then fainter, as its
/// row's are (see `side_html`).
fn note_line_html(html: Option<&String>, line: &HunkLine) -> String {
    let html = html
        .cloned()
        .unwrap_or_else(|| escape(&line.text).to_string());
    match line.all_marked {
        true => format!(r#"<span class="tr-all-marked">{}</span>"#, html),
        false => html,
    }
}

/// How many of a later hunk's kept lines its window of a change shows around
/// its change blocks (see `later_window`), and the most lines it shows.
const LATER_CONTEXT: usize = 2;
const LATER_WINDOW_LINES: usize = 60;

/// The lines of a later patch's hunk (`lines`) changing lines at `positions`
/// (in its patch's parent's file) to show below the hunk they're of: from
/// the first such line's change block to the last's (each a run of removed
/// and added lines), with `LATER_CONTEXT` kept lines around them, and at most
/// `LATER_WINDOW_LINES` of them.
/// Whether a later hunk's `lines` only remove the line at `position` (in
/// its parent): its block of changed lines around it (consecutive removed
/// and added lines) adds none, rather than changing it.
fn removes_only(lines: &[HunkLine], position: u32) -> bool {
    let Some(at) = lines
        .iter()
        .position(|line| line.kind == "-" && line.old == Some(position))
    else {
        return false;
    };
    let changed = |line: &HunkLine| line.kind != " ";
    let start = lines[..at]
        .iter()
        .rposition(|line| !changed(line))
        .map_or(0, |i| i + 1);
    let end = lines[at..]
        .iter()
        .position(|line| !changed(line))
        .map_or(lines.len(), |i| at + i);
    !lines[start..end].iter().any(|line| line.kind == "+")
}

/// The lines of a later hunk's removal of a hunk's lines (at `positions`,
/// in the later patch's parent) to show with them: those lines, with
/// `LATER_CONTEXT` lines around them (not the rest of their block, which may
/// be other hunks' lines, ex: bug 1416384's patch 8's removal of three
/// methods at once, each another hunk's), at most `LATER_WINDOW_LINES`.
/// Its lines between the hunk's which aren't among those it has there
/// (`reached`: its lines' positions there, as it has them) changed since its
/// patch (`HunkLine::changed_since`).
fn removal_window(
    lines: &[HunkLine],
    positions: &BTreeSet<u32>,
    reached: &BTreeSet<u32>,
) -> Vec<HunkLine> {
    let matched: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| {
            line.kind == "-" && line.old.is_some_and(|old| positions.contains(&old))
        })
        .map(|(i, _)| i)
        .collect();
    let (Some(&first), Some(&last)) = (matched.first(), matched.last()) else {
        return vec![];
    };
    let (Some(&low), Some(&high)) = (reached.first(), reached.last()) else {
        return vec![];
    };
    let start = first.saturating_sub(LATER_CONTEXT);
    let end = (last + 1 + LATER_CONTEXT).min(lines.len());
    lines[start..end.min(start + LATER_WINDOW_LINES)]
        .iter()
        .map(|line| {
            let mut line = line.clone();
            line.changed_since = line.kind != "+"
                && line
                    .old
                    .is_some_and(|old| low <= old && old <= high && !reached.contains(&old));
            line
        })
        .collect()
}

fn later_window(lines: &[HunkLine], positions: &BTreeSet<u32>) -> Vec<HunkLine> {
    let changed = |line: &HunkLine| line.kind != " ";
    let matched: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| {
            line.kind == "-" && line.old.is_some_and(|old| positions.contains(&old))
        })
        .map(|(i, _)| i)
        .collect();
    let (Some(&first), Some(&last)) = (matched.first(), matched.last()) else {
        return vec![];
    };
    let mut start = first;
    while start > 0 && changed(&lines[start - 1]) {
        start -= 1;
    }
    let mut end = last + 1;
    while end < lines.len() && changed(&lines[end]) {
        end += 1;
    }
    let start = start.saturating_sub(LATER_CONTEXT);
    let end = (end + LATER_CONTEXT).min(lines.len());
    lines[start..end.min(start + LATER_WINDOW_LINES)].to_vec()
}

/// Marks the lines patches add or keep which later patches change (see
/// `HunkLine::later`): each such line (as it is with its patch) is followed
/// through the next patches changing its file, by their line diffs (with
/// `texts`, the files' texts by revision and path, as `add_line_html` had
/// them), to the first one removing it, whose hunk doing so is its change.
/// (The patches in between leave the file as it was.)  Each hunk's lines
/// changed by the same later hunk are a group of it, below it (see
/// `ReviewHunk::changed_later`).
fn add_later_changes(view: &mut ReviewView, texts: &BTreeMap<(String, String), Option<String>>) {
    let labels = patch_labels(
        &view
            .patches
            .iter()
            .map(|patch| patch.summary.as_str())
            .collect::<Vec<_>>(),
    );
    let text = |rev: &Option<String>, path: &str| -> Option<&String> {
        texts.get(&(rev.clone()?, path.to_string()))?.as_ref()
    };
    // (Each patch's files, by their paths then and now.)
    struct Change {
        patch: usize,
        file: usize,
    }
    let shown =
        |patch: &ReviewPatch| Some(patch.shown.clone().unwrap_or_else(|| patch.rev.clone()));
    let mut later: Vec<LaterChange> = vec![];
    let mut marks: Vec<(usize, usize, usize, usize, usize, String)> = vec![];
    // (Each hunk's lines changed by each later hunk: the hunk, the later
    // hunk (its patch, file and index), and the lines, by their numbers in
    // the hunk and in the later patch's parent, their later changes, and
    // their indices in the hunk.)
    let mut groups: BTreeMap<
        (usize, usize, usize, usize, usize, usize),
        Vec<(u32, u32, usize, usize)>,
    > = BTreeMap::new();
    // (Each hunk's lines' first later change (a patch), and the later patch
    // at which a line was lost track of (see below), by the line's index in
    // the hunk, and its lines' positions in each later change's parent which
    // they reach as they are: whether its lines are intact until a later
    // patch, and which, there, for a removal's window; see
    // `LaterGroup::intact`, `removal_window`.)
    let mut fates: BTreeMap<(usize, usize, usize), BTreeMap<usize, LineFate>> = BTreeMap::new();
    let mut reached: BTreeMap<(usize, usize, usize, usize), BTreeSet<u32>> = BTreeMap::new();
    for (k, patch) in view.patches.iter().enumerate() {
        for (f, file) in patch.files.iter().enumerate() {
            if file.status == "removed" || file.status == "binary" {
                continue;
            }
            // (The later patches changing the file, in order, following
            // renames.)
            let mut path = file.path.clone();
            let mut changes: Vec<Change> = vec![];
            for (j, other) in view.patches.iter().enumerate().skip(k + 1) {
                if let Some(g) = other
                    .files
                    .iter()
                    .position(|o| o.old_path.as_deref().unwrap_or(&o.path) == path)
                {
                    path = other.files[g].path.clone();
                    changes.push(Change { patch: j, file: g });
                }
            }
            if changes.is_empty() {
                continue;
            }
            // (Each later change's line map, from its parent's file to its
            // own.)
            let maps: Vec<Option<Vec<Option<u32>>>> = changes
                .iter()
                .map(|change| {
                    let other = &view.patches[change.patch];
                    let other_file = &other.files[change.file];
                    let before = text(
                        &other.parent,
                        other_file.old_path.as_deref().unwrap_or(&other_file.path),
                    )?;
                    let after = text(&shown(other), &other_file.path)?;
                    Some(crate::rev_lines::line_map(
                        before.as_bytes(),
                        after.as_bytes(),
                    ))
                })
                .collect();
            for (h, hunk) in file.hunks.iter().enumerate() {
                for (l, line) in hunk.lines.iter().enumerate() {
                    if line.kind == "-" {
                        continue;
                    }
                    let Some(mut position) = line.new else {
                        continue;
                    };
                    for (change, map) in changes.iter().zip(&maps) {
                        reached
                            .entry((k, f, h, change.patch))
                            .or_default()
                            .insert(position);
                        let other_file = &view.patches[change.patch].files[change.file];
                        // (Its hunk removing the line, if any.)
                        if let Some((other_index, other_hunk)) =
                            other_file.hunks.iter().enumerate().find(|(_, other_hunk)| {
                                other_hunk
                                    .lines
                                    .iter()
                                    .any(|o| o.kind == "-" && o.old == Some(position))
                            })
                        {
                            let lines = other_hunk
                                .lines
                                .iter()
                                .filter(|o| o.kind == "+")
                                .take(LATER_LINES)
                                .map(|o| note_line_html(o.now_html.as_ref(), o))
                                .collect();
                            later.push(LaterChange {
                                patch: change.patch,
                                element: element_id(&other_hunk.id, other_hunk.section),
                                lines,
                                removed: removes_only(&other_hunk.lines, position),
                            });
                            fates
                                .entry((k, f, h))
                                .or_default()
                                .entry(l)
                                .or_default()
                                .changed = Some(change.patch);
                            let then_key = side_key(
                                change.patch,
                                true,
                                other_file.old_path.as_deref().unwrap_or(&other_file.path),
                            );
                            marks.push((
                                k,
                                f,
                                h,
                                l,
                                later.len() - 1,
                                line_key(&then_key, position),
                            ));
                            groups
                                .entry((k, f, h, change.patch, change.file, other_index))
                                .or_default()
                                .push((line.new.unwrap_or(position), position, later.len() - 1, l));
                            break;
                        }
                        match map
                            .as_ref()
                            .and_then(|map| *map.get((position as usize).checked_sub(1)?)?)
                        {
                            Some(next) => position = next,
                            // (Removed where its hunks don't say, ex: a
                            // diff's other alignment; or its map's unknown.)
                            None => {
                                fates
                                    .entry((k, f, h))
                                    .or_default()
                                    .entry(l)
                                    .or_default()
                                    .lost = Some(change.patch);
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
    for (k, f, h, l, index, key) in marks {
        let line = &mut view.patches[k].files[f].hunks[h].lines[l];
        line.later = Some(index);
        line.later_removed = later[index].removed;
        line.later_line = Some(key);
    }
    for ((k, f, h, j, g, o), lines) in groups {
        let other_file = &view.patches[j].files[g];
        let other_hunk = &other_file.hunks[o];
        let positions: BTreeSet<u32> = lines.iter().map(|&(_, position, _, _)| position).collect();
        let removed = positions
            .iter()
            .all(|&position| removes_only(&other_hunk.lines, position));
        let file = &view.patches[k].files[f];
        let hunk = &file.hunks[h];
        let empty = BTreeMap::new();
        let intact = lines_intact(
            file,
            hunk,
            fates.get(&(k, f, h)).unwrap_or(&empty),
            &lines.iter().map(|&(_, _, _, l)| l).collect(),
            j,
        );
        let window = match removed {
            true => removal_window(
                &other_hunk.lines,
                &positions,
                reached.get(&(k, f, h, j)).unwrap_or(&positions),
            ),
            false => later_window(&other_hunk.lines, &positions),
        };
        let group = LaterGroup {
            patch: j,
            summary: view.patches[j].summary.clone(),
            label: labels[j].clone(),
            backout: view.patches[j].backout,
            element: element_id(&other_hunk.id, other_hunk.section),
            then_path: other_file
                .old_path
                .clone()
                .unwrap_or_else(|| other_file.path.clone()),
            path: other_file.path.clone(),
            first: lines.iter().map(|&(n, _, _, _)| n).min().unwrap_or(0),
            last: lines.iter().map(|&(n, _, _, _)| n).max().unwrap_or(0),
            lines: window,
            removed,
            intact,
            indices: lines.iter().map(|&(_, _, index, _)| index).collect(),
        };
        view.patches[k].files[f].hunks[h].changed_later.push(group);
    }
    view.later = later;
}

/// What became of a hunk's line in its push's later patches (see
/// `add_later_changes`): the first one changing it, and the one at which it
/// was lost track of (its line map didn't say where it went), if any.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct LineFate {
    changed: Option<usize>,
    lost: Option<usize>,
}

/// A class body's lines' members, as their statements' blocks, for which of a
/// hunk's lines are a removal's own (see `lines_intact`): each block is a run
/// of lines up to one ending a statement or a member (in `;`, `,`, `{`, `}`
/// or `:`, as access specifiers do, but for a comment after it) outside of
/// parentheses and brackets (ex: a method's declaration's parameters on
/// several lines), with the comments before a member its own; a blank line
/// is a block of its own.  Its lines' blocks, by their indices in the hunk
/// (its removed lines', as they were, ignored: the later changes are of the
/// hunk's new side).
fn statement_blocks(lines: &[HunkLine]) -> Vec<Option<usize>> {
    let mut blocks = vec![];
    let mut block = 0;
    let mut depth: i32 = 0;
    for line in lines {
        if line.kind == "-" {
            blocks.push(None);
            continue;
        }
        let code = line.text.split("//").next().unwrap_or("").trim_end();
        let trimmed = code.trim_start();
        if trimmed.is_empty() && line.text.trim().is_empty() {
            block += 1;
            blocks.push(Some(block));
            block += 1;
            depth = 0;
            continue;
        }
        blocks.push(Some(block));
        let comment = trimmed.is_empty()
            || trimmed.starts_with("/*")
            || trimmed.starts_with('*')
            || trimmed.starts_with('#') && !trimmed.starts_with("#[");
        if comment {
            continue;
        }
        for c in code.chars() {
            match c {
                '(' | '[' => depth += 1,
                ')' | ']' => depth -= 1,
                _ => {}
            }
        }
        if depth <= 0 && code.ends_with([';', ',', '{', '}', ':']) {
            block += 1;
            depth = 0;
        }
    }
    blocks
}

/// Whether a hunk's lines which a later patch `patch` changes (or removes;
/// `own`, by their indices) are as the hunk has them until then, so that a
/// removal of them is of what the hunk shows (see `LaterGroup::intact`): in
/// a function, or outside any definition, none of the hunk's lines, its
/// context too, were changed by an earlier patch, nor lost track of; in a
/// class's (or namespace's) body, where its other members are orthogonal
/// siblings, none of the lines of their own members (their statements'
/// blocks; see `statement_blocks`) were.  (asuth, 2026-12-15: "if adjacent
/// source lines within the same function are changing, that matters, but in
/// the situation where we're in the class definition and the other fields
/// are effectively orthogonal siblings, that indeed is not really a
/// concern.")
fn lines_intact(
    file: &ReviewFile,
    hunk: &ReviewHunk,
    fates: &BTreeMap<usize, LineFate>,
    own: &BTreeSet<usize>,
    patch: usize,
) -> bool {
    let in_class = hunk
        .def
        .as_deref()
        .and_then(|id| file.defs.iter().find(|def| def.id == id))
        .is_some_and(|def| def.level == "class");
    if !in_class {
        return fates.values().all(|fate| fate.lost.is_none())
            && fates.values().filter_map(|fate| fate.changed).min() == Some(patch);
    }
    let blocks = statement_blocks(&hunk.lines);
    let theirs: BTreeSet<usize> = own
        .iter()
        .filter_map(|&l| blocks.get(l).copied().flatten())
        .collect();
    (0..hunk.lines.len())
        .filter(|&l| blocks[l].is_some_and(|block| theirs.contains(&block)))
        .all(|l| {
            let fate = fates.get(&l).copied().unwrap_or_default();
            fate.changed.is_none_or(|changed| changed >= patch)
                && fate.lost.is_none_or(|lost| lost > patch)
        })
}

// ## Patch groups

/// The most changed lines (added and removed) a group of patches has, unless
/// it's one patch: a group past it is more than takes in at once (see
/// try-review-ui-plan.md's "Open" on tuning it).
pub const GROUP_LINES: u32 = 400;

/// A group of related patches (see `group_patches`), for reading them
/// together: its patches (indices into `ReviewView::patches`), consecutive,
/// its honorary members (related patches of other groups), and what relates
/// them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PatchGroup {
    pub patches: Vec<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub honorary: Vec<usize>,
    /// What the patches share (ex: "widget.h", "class Widget", "bug 2345"),
    /// the first few.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared: Vec<String>,
}

fn patch_lines(patch: &ReviewPatch) -> u32 {
    patch
        .files
        .iter()
        .flat_map(|file| file.hunks.iter())
        .map(|hunk| hunk.added + hunk.removed)
        .sum()
}

/// What a patch changes that relates it to others: its files, the classes
/// it changes, and its files' directories ("dir " and its path).
fn patch_keys(patch: &ReviewPatch) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    for file in &patch.files {
        keys.insert(file.path.clone());
        if let Some((dir, _)) = file.path.rsplit_once('/') {
            keys.insert(format!("dir {}", dir));
        }
        for def in &file.defs {
            if def.level == "class" {
                keys.insert(format!("class {}", def.pretty));
            }
        }
    }
    keys
}

/// How much sharing a key relates patches: a file or a class, 3, a
/// directory, 1, divided by how many of the push's patches have it (sharing
/// what most of a stack's patches change, ex: ipc/glue, says little).
fn key_weight(key: &str, patches_with: usize) -> f64 {
    let weight = if key.starts_with("dir ") { 1.0 } else { 3.0 };
    weight / patches_with.max(1) as f64
}

/// The relation strong enough to group patches, or to make one an honorary
/// member of another's group (a file or a class only a few patches share),
/// and the weak one that groups consecutive patches of the same bug (a
/// directory few patches share).
const STRONG_RELATION: f64 = 1.0;
const WEAK_RELATION: f64 = 0.3;

/// The patches' groups: a patch joins the group of the patches before it if
/// it's related to one of them strongly, or weakly (and they're of the same
/// bugs) and not more to the patch after it, as long as the group's changes
/// stay under `GROUP_LINES` (a patch past it alone is a group of its own);
/// and as honorary members of a group, the other groups' patches strongly
/// related to its own.  (The patch is the unit of review, and a stack's
/// patches are usually in the order to read them, so the groups are of
/// consecutive patches; and better too small than too much to take in.  A
/// stack's patches are usually all of one bug, which says nothing of how
/// they're related.)
pub fn group_patches(patches: &[ReviewPatch]) -> Vec<PatchGroup> {
    let keys: Vec<BTreeSet<String>> = patches.iter().map(patch_keys).collect();
    let lines: Vec<u32> = patches.iter().map(patch_lines).collect();
    let mut patches_with: BTreeMap<&String, usize> = BTreeMap::new();
    for patch_keys in &keys {
        for key in patch_keys {
            *patches_with.entry(key).or_default() += 1;
        }
    }
    let relation = |a: usize, b: usize| -> f64 {
        keys[a]
            .intersection(&keys[b])
            .map(|key| key_weight(key, patches_with[key]))
            .sum()
    };
    let same_bugs = |a: usize, b: usize| {
        let (a, b) = (&patches[a].bugs, &patches[b].bugs);
        a.is_empty() && b.is_empty() || a.iter().any(|bug| b.contains(bug))
    };
    let mut groups: Vec<PatchGroup> = vec![];
    let mut group_lines = 0;
    for i in 0..patches.len() {
        let joins = groups.last().is_some_and(|group| {
            let (best, related) = group.patches.iter().map(|j| (*j, relation(*j, i))).fold(
                (None, 0.0),
                |(best, max), (j, r)| match r > max {
                    true => (Some(j), r),
                    false => (best, max),
                },
            );
            let next = match i + 1 < patches.len() {
                true => relation(i, i + 1),
                false => 0.0,
            };
            group_lines + lines[i] <= GROUP_LINES
                && (related >= STRONG_RELATION
                    || (related >= WEAK_RELATION
                        && best.is_some_and(|j| same_bugs(j, i))
                        && related >= next))
        });
        if joins {
            groups.last_mut().unwrap().patches.push(i);
            group_lines += lines[i];
        } else {
            groups.push(PatchGroup {
                patches: vec![i],
                honorary: vec![],
                shared: vec![],
            });
            group_lines = lines[i];
        }
    }
    for group in &mut groups {
        // (What its patches share, most telling first.)
        if group.patches.len() > 1 {
            let mut shared: BTreeMap<&String, usize> = BTreeMap::new();
            for i in &group.patches {
                for key in &keys[*i] {
                    *shared.entry(key).or_default() += 1;
                }
            }
            let mut shared: Vec<(&String, f64)> = shared
                .into_iter()
                .filter(|(_, n)| *n > 1)
                .map(|(key, n)| (key, n as f64 * key_weight(key, patches_with[key])))
                .collect();
            shared.sort_by(|(a, x), (b, y)| y.total_cmp(x).then_with(|| a.cmp(b)));
            group.shared = shared
                .into_iter()
                .take(4)
                .map(|(key, _)| {
                    key.strip_prefix("dir ")
                        .map_or(key.clone(), |dir| format!("{}/", dir))
                })
                .collect();
        }
        // (Honorary members: the other groups' patches strongly related to
        // one of its own, the nearest first, a few.)
        let mut honorary: Vec<usize> = (0..patches.len())
            .filter(|i| !group.patches.contains(i))
            .filter(|i| {
                group
                    .patches
                    .iter()
                    .any(|j| relation(*i, *j) >= STRONG_RELATION)
            })
            .collect();
        let first = group.patches[0];
        honorary.sort_by_key(|i| (*i as isize - first as isize).abs());
        honorary.truncate(4);
        honorary.sort();
        group.honorary = honorary;
    }
    groups
}

// ## Facets

/// The order of path kinds (see per-file-info.toml's `sort_order`), for the
/// files' order in a section.
fn path_kind_rank(kind: &str) -> u32 {
    match kind {
        "normal" => 0,
        "third_party" => 1,
        "test" => 2,
        "generated" => 3,
        _ => 4,
    }
}

/// The values of a file's facets (in a patch's section; see `view_facets`):
/// its patch, section, path kind, subsystem, directory and type, ancestors
/// included.
fn file_facet_values(
    patch_index: usize,
    file: &ReviewFile,
    section: Section,
) -> Vec<(&'static str, Vec<(String, String)>)> {
    let mut out = vec![
        (
            "patch",
            vec![(
                format!("p{}", patch_index + 1),
                format!("Patch {}", patch_index + 1),
            )],
        ),
        (
            "section",
            vec![(section.slug().to_string(), section.label().to_string())],
        ),
    ];
    if let Some(subsystem) = &file.subsystem {
        let mut values = vec![];
        let mut so_far = String::new();
        for part in subsystem.split('/') {
            if !so_far.is_empty() {
                so_far.push('/');
            }
            so_far.push_str(part);
            values.push((so_far.clone(), part.to_string()));
        }
        out.push(("subsystem", values));
    }
    let dirs: Vec<&str> = file.path.split('/').collect();
    if dirs.len() > 1 {
        let mut values = vec![];
        let mut so_far = String::new();
        for part in &dirs[..dirs.len() - 1] {
            if !so_far.is_empty() {
                so_far.push('/');
            }
            so_far.push_str(part);
            values.push((so_far.clone(), part.to_string()));
        }
        out.push(("directory", values));
    }
    out.push((
        "type",
        crate::cmd_pipeline::facets::type_value_path(&file.path),
    ));
    out
}

/// A hunk's values of the Rename-only hunks facet (see `view_facets`), if its
/// changes are only renames (see `hunk_renames`), as paths from the facet's
/// top, (value, name): each of its renames' kind, a scope's (a class's or
/// namespace's) or another name's, then the rename.
fn rename_facet_paths(hunk: &ReviewHunk) -> Vec<Vec<(String, String)>> {
    hunk.renames_only
        .iter()
        .map(|rename| {
            let (kind, name) = match rename.scope {
                true => ("scope", "Classes and namespaces"),
                false => ("name", "Other names"),
            };
            vec![
                (kind.to_string(), name.to_string()),
                (
                    format!("{}/{}>{}", kind, rename.from, rename.to),
                    format!("{} \u{2192} {}", rename.from, rename.to),
                ),
            ]
        })
        .collect()
}

/// The navigation panel's facets of the view (see `TextFile::facets`), whose
/// items are its patches' sections' files, and their hunks, of which those
/// whose changes are only renames (see `hunk_renames`) have the Rename-only
/// hunks facet's values (see `rename_facet_paths`): its checkboxes hide
/// them, by the kind of their renames (ex: all of those of classes), or by
/// rename, a hunk once all of its renames' are hidden, and a file or
/// definition once all of its hunks are (see facets.js's `data-parts`, and
/// try-review.js's `hideEmpty`).  (asuth, 2026-12-15, of bug 1416384's
/// patch 3: "I think it could be interesting to have an option to "Hide
/// hunks that only contain this rename" or something similar, and that could
/// also be tied to a facet in the filter UI that would show that it was being
/// used as an exclusionary filter.  ...  Like being able to state with
/// confidence / group all the class renames as one".)
pub fn view_facets(view: &ReviewView) -> Value {
    use crate::cmd_pipeline::facets::{FacetValueView, FacetView};
    #[derive(Default)]
    struct Level {
        name: String,
        count: u32,
        nested: BTreeMap<String, Level>,
    }
    let mut roots: BTreeMap<&'static str, Level> = BTreeMap::new();
    let labels = patch_labels(
        &view
            .patches
            .iter()
            .map(|patch| patch.summary.as_str())
            .collect::<Vec<_>>(),
    );
    for (i, patch) in view.patches.iter().enumerate() {
        for file in &patch.files {
            for section in file.sections() {
                for (key, path) in file_facet_values(i, file, section) {
                    let mut level = roots.entry(key).or_default();
                    for (value, name) in path {
                        level = level.nested.entry(value).or_default();
                        level.name = name;
                        level.count += 1;
                    }
                }
            }
        }
    }
    fn views(level: Level, by_count: bool) -> Vec<FacetValueView> {
        let mut values: Vec<(String, Level)> = level.nested.into_iter().collect();
        if by_count {
            values.sort_by(|(a_value, a), (b_value, b)| {
                b.count.cmp(&a.count).then_with(|| a_value.cmp(b_value))
            });
        }
        values
            .into_iter()
            .map(|(value, level)| FacetValueView {
                value,
                title: level.name.clone(),
                name: level.name.clone(),
                count: level.count,
                values: views(level, by_count),
                ..Default::default()
            })
            .collect()
    }
    let mut facets = vec![];
    for (key, label) in [
        ("patch", "Patch"),
        ("section", "Section"),
        ("subsystem", "Subsystem"),
        ("directory", "Directory"),
        ("type", "Type"),
    ] {
        let Some(mut level) = roots.remove(key) else {
            continue;
        };
        if level.nested.len() < 2 && key != "subsystem" && key != "directory" {
            continue;
        }
        // (Patches and sections in their own order; the rest by count.)
        let by_count = !matches!(key, "patch" | "section");
        if key == "section" {
            let order: Vec<&str> = Section::ALL.iter().map(|s| s.slug()).collect();
            let mut nested: Vec<(String, Level)> =
                std::mem::take(&mut level.nested).into_iter().collect();
            nested.sort_by_key(|(value, _)| order.iter().position(|o| o == value));
            let values: Vec<FacetValueView> = nested
                .into_iter()
                .map(|(value, level)| FacetValueView {
                    value,
                    title: level.name.clone(),
                    name: level.name.clone(),
                    count: level.count,
                    ..Default::default()
                })
                .collect();
            facets.push(FacetView::new(key, label.to_string(), values));
            continue;
        }
        // (The patches by their labels, with their summaries on hover, in
        // their order, all of them, collapsed at first; asuth, 2026-12-15.)
        if key == "patch" {
            let mut nested: Vec<(String, Level)> =
                std::mem::take(&mut level.nested).into_iter().collect();
            nested.sort_by_key(|(value, _)| value[1..].parse::<usize>().unwrap_or(0));
            let values: Vec<FacetValueView> = nested
                .into_iter()
                .map(|(value, level)| {
                    let index = value[1..].parse::<usize>().unwrap_or(0).wrapping_sub(1);
                    let (name, title) = match (labels.get(index), view.patches.get(index)) {
                        (Some(label), Some(patch)) if !label.is_empty() => {
                            (format!("{}. {}", index + 1, label), patch.summary.clone())
                        }
                        _ => (level.name.clone(), level.name.clone()),
                    };
                    FacetValueView {
                        value,
                        title,
                        name,
                        count: level.count,
                        ..Default::default()
                    }
                })
                .collect();
            facets.push(FacetView::collapsed(key, label.to_string(), values));
            continue;
        }
        facets.push(FacetView::new(
            key,
            label.to_string(),
            views(level, by_count),
        ));
    }
    // (The rename-only hunks, counted as hunks, rather than files: scopes'
    // renames first.)
    let mut renames = Level::default();
    for patch in &view.patches {
        for file in &patch.files {
            if file.summarized() {
                continue;
            }
            for hunk in file.hunks.iter().filter(|hunk| !hunk.folded_into_move) {
                let mut counted: BTreeSet<String> = BTreeSet::new();
                for path in rename_facet_paths(hunk) {
                    let mut level = &mut renames;
                    for (value, name) in path {
                        level = level.nested.entry(value.clone()).or_default();
                        level.name = name;
                        if counted.insert(value) {
                            level.count += 1;
                        }
                    }
                }
            }
        }
    }
    if !renames.nested.is_empty() {
        let mut values = views(renames, true);
        values.sort_by_key(|value| value.value != "scope");
        let mut view = FacetView::new("rename", "Rename-only hunks".to_string(), values);
        // (As the other facets are: a click shows only those hunks, a
        // shift-click leaves them out; not checkboxes, whose shown values
        // look selected; asuth, 2026-12-16: "why do the rename-only hunks
        // start out with a yellow highlight while no others do?")
        view.parts = true;
        facets.push(view);
    }
    json!({ "facets": facets, "noun": "file", "nouns": "files" })
}

// ## Dataflow slicing

/// The most units of a group's slicing its diagram has (the rest are left
/// out, and it says so).
const MAX_GROUP_UNITS: usize = 60;

/// The most classes a group's block diagram has (see `GroupSlicing::classes`).
const MAX_BLOCK_CLASSES: usize = 12;

/// The push's slicing (`slice-rev:`'s; see `dataflow::slice`) by the view's
/// patch groups (see `group_slicings`), or why it isn't there.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ReviewSlicing {
    /// Its query (ex: `slice-rev:<base>..<head>`) and revision (the head),
    /// for the link to its page.
    pub query: String,
    pub rev: String,
    /// By group (the view's `groups`, or each patch's own).
    pub groups: Vec<GroupSlicing>,
    /// Why there are no diagrams, if there aren't.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// A patch group's part of the push's slicing, for its diagram
/// (try-review.js's): the units of its patches' commits (their changes'
/// functions, or their other lines), their neighbors in other groups, and
/// the links between them.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct GroupSlicing {
    pub nodes: Vec<SliceNode>,
    pub edges: Vec<SliceEdge>,
    /// The classes its patches' units are in (their symbols), most units
    /// first, at most `MAX_BLOCK_CLASSES`, for its block diagram (see
    /// `block`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub classes: Vec<String>,
    /// Its block diagram, as SVG (see cmd_try_review.rs's `block_diagrams`;
    /// not in the page's data).
    #[serde(skip)]
    pub block: Option<String>,
    /// How many of its units its diagram leaves out (past
    /// `MAX_GROUP_UNITS`).
    #[serde(default)]
    pub left_out: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SliceNode {
    /// Its function's name (its pretty name), else its class's (its
    /// declarations'), else its file's path.
    pub label: String,
    /// Its class's, for the diagram's records (see graph-records.js).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    pub path: String,
    /// What its patch does to them: "added", "removed" or "changed" (both),
    /// and its lines, the ones it adds (in the push's head's coordinates),
    /// or else the ones it removes (in its base's).
    pub change: String,
    pub lines: Vec<u32>,
    /// Its patch (the view's index), and the part of it its lines are in (a
    /// definition's, else its file's), if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<String>,
    /// If it's another group's (a neighbor), that group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other: Option<usize>,
    /// The text of the lines it adds, and of those it removes.
    #[serde(default)]
    pub text: Vec<String>,
    #[serde(default)]
    pub old_text: Vec<String>,
    /// Its card's lines, in the push's head: the ones it adds, and the
    /// others on their dataflow (see `card_lines`), if they're known.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub card: Vec<CardLine>,
    /// Its units (their ids in the slicing).
    #[serde(skip)]
    pub units: Vec<usize>,
}

/// A line of a node's card (see `SliceNode::card`): its number and text, and
/// whether its patch adds it, or else how much it's on its changes'
/// dataflow, and why (see `dataflow::impact::LineImpact`).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CardLine {
    pub line: u32,
    pub text: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub added: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub d: Option<f32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub why: Vec<String>,
}

/// The most lines of its own a card shows, and of its dataflow's (the
/// likeliest).
const CARD_ADDED_LINES: usize = 12;
const CARD_FLOW_LINES: usize = 8;

/// The nodes' cards' lines (see `SliceNode::card`), by the slicing's
/// `slice-format:lines` (`lines`; see `dataflow::impact::slicing_lines`):
/// each node's added lines, and the lines on their dataflow in its units'
/// functions, the likeliest first, by `text` (a path's text in the push's
/// head, if it's had).
pub fn card_lines(
    groups: &mut [GroupSlicing],
    lines: &Value,
    text: &BTreeMap<String, Vec<String>>,
) {
    for node in groups.iter_mut().flat_map(|group| group.nodes.iter_mut()) {
        if node.change == "removed" {
            continue;
        }
        let Some(file_text) = text.get(&node.path) else {
            continue;
        };
        let impacts = &lines["files"][&node.path];
        let mut flow: Vec<(u32, f32, Vec<String>)> = node
            .units
            .iter()
            .flat_map(|id| {
                lines["units"][id.to_string()]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            })
            .filter_map(|line| {
                let line = line.as_u64()? as u32;
                let impact = &impacts[line.to_string()];
                let why = impact["why"]
                    .as_array()
                    .map(|why| {
                        why.iter()
                            .filter_map(|w| w.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                Some((line, impact["d"].as_f64().unwrap_or(0.0) as f32, why))
            })
            .filter(|(line, _, _)| !node.lines.contains(line))
            .collect();
        flow.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        flow.dedup_by_key(|(line, _, _)| *line);
        flow.truncate(CARD_FLOW_LINES);
        let text_at = |line: u32| -> Option<String> {
            file_text.get((line as usize).checked_sub(1)?).cloned()
        };
        let mut card: Vec<CardLine> = node
            .lines
            .iter()
            .take(CARD_ADDED_LINES)
            .filter_map(|line| {
                Some(CardLine {
                    line: *line,
                    text: text_at(*line)?,
                    added: true,
                    ..Default::default()
                })
            })
            .chain(flow.into_iter().filter_map(|(line, d, why)| {
                Some(CardLine {
                    line,
                    text: text_at(line)?,
                    added: false,
                    d: Some(d),
                    why,
                })
            }))
            .collect();
        card.sort_by_key(|line| line.line);
        node.card = card;
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SliceEdge {
    /// Its nodes (their indices), the earlier one in the order to read them
    /// first (see `read_rank`).
    pub from: usize,
    pub to: usize,
    /// What they share (see `link_reason`), the first few.
    pub why: Vec<String>,
}

/// A path's place in the order to read a patch's changes (see `Section`):
/// interfaces, headers, the rest, tests.
fn read_rank(path: &str) -> u8 {
    if is_idl(path) {
        0
    } else if is_header(path) {
        1
    } else if looks_like_test(path) {
        3
    } else {
        2
    }
}

/// A symbol's readable name, by the slicing's units' functions (ex: a
/// function's), or else by its kind's form (an IPDL message's,
/// `IPC_mozilla_dom_PFoo_Bar` as `PFoo::Bar`).
fn symbol_name(slicing: &crate::dataflow::slice::Slicing, sym: &str) -> String {
    if let Some(func) = slicing
        .units
        .iter()
        .find(|unit| unit.func_sym.is_some_and(|s| s.as_str() == sym))
        .and_then(|unit| unit.func.as_deref())
    {
        return short_name(func);
    }
    match sym.strip_prefix("IPC_") {
        Some(message) => {
            let parts: Vec<&str> = message.split('_').collect();
            parts[parts.len().saturating_sub(2)..].join("::")
        }
        None => sym.to_string(),
    }
}

/// A pretty name's last two parts (ex: `Class::Method`).
fn short_name(pretty: &str) -> String {
    let parts: Vec<&str> = pretty.split("::").collect();
    parts[parts.len().saturating_sub(2)..].join("::")
}

/// What a slicing's link's units share, readably (its `why`; see
/// `dataflow::slice::Link`).
fn link_reason(slicing: &crate::dataflow::slice::Slicing, why: &str) -> String {
    match why.split_once(' ') {
        Some(("function", sym)) => format!("calls or changes {}", symbol_name(slicing, sym)),
        Some(("mention", sym)) => format!("mentions {}", symbol_name(slicing, sym)),
        Some(("binding", sym)) => format!("the IPC message {}", symbol_name(slicing, sym)),
        Some(("local", _)) => "a local value".to_string(),
        Some(("field", name)) => format!("the field {}", name),
        _ => why.to_string(),
    }
}

/// A slicing's unit's class's pretty name, if it's in one.
fn unit_class(unit: &crate::dataflow::slice::Unit) -> Option<&str> {
    Some(unit.class.as_deref()?.trim_start_matches("T_"))
}

/// A slicing's unit's node's label (see `SliceNode`): its function's name,
/// else its class's (its declarations'), else its file's path.
fn unit_label(unit: &crate::dataflow::slice::Unit) -> String {
    unit.func
        .clone()
        .or_else(|| unit_class(unit).map(str::to_string))
        .unwrap_or_else(|| unit.path.clone())
}

/// The view's groups, or, a view's from before groups, each patch's own.
fn view_groups(view: &ReviewView) -> Vec<PatchGroup> {
    match view.groups.is_empty() {
        false => view.groups.clone(),
        true => (0..view.patches.len())
            .map(|i| PatchGroup {
                patches: vec![i],
                honorary: vec![],
                shared: vec![],
            })
            .collect(),
    }
}

/// The push's slicing by the view's groups (see `GroupSlicing`): each unit is
/// its commits' patches' (`rebased` maps the commits of the push's stack
/// rebased onto the indexed revision, which its slicing's units name, to the
/// push's own; see `explore::ExploreCommit::rebased`), its last one's for
/// what it adds, its first's for what it removes, or, if its commits aren't
/// known, the first patch changing its file's; a group's diagram has its
/// units and their neighbors in other groups, in the order to read them.
pub fn group_slicings(
    view: &ReviewView,
    slicing: &crate::dataflow::slice::Slicing,
    rebased: &BTreeMap<String, String>,
) -> Vec<GroupSlicing> {
    let groups = view_groups(view);
    let mut group_of: BTreeMap<usize, usize> = BTreeMap::new();
    for (g, group) in groups.iter().enumerate() {
        for &i in &group.patches {
            group_of.insert(i, g);
        }
    }
    let patch_of: BTreeMap<&str, usize> = view
        .patches
        .iter()
        .enumerate()
        .map(|(i, patch)| (patch.rev.as_str(), i))
        .collect();
    fn changes_file<'a>(patch: &'a ReviewPatch, path: &str) -> Option<&'a ReviewFile> {
        patch
            .files
            .iter()
            .find(|file| file.path == path || file.old_path.as_deref() == Some(path))
    }
    // (Each unit's patch, and part.)
    let placed: Vec<(Option<usize>, Option<String>)> = slicing
        .units
        .iter()
        .map(|unit| {
            let patches: Vec<usize> = unit
                .commits
                .iter()
                .filter_map(|commit| {
                    let commit = rebased.get(commit).unwrap_or(commit);
                    patch_of.get(commit.as_str()).copied()
                })
                .collect();
            let patch = match unit.removed {
                false => patches.last().copied(),
                true => patches.first().copied(),
            }
            .or_else(|| {
                view.patches
                    .iter()
                    .position(|patch| changes_file(patch, &unit.path).is_some())
            });
            // (Its function's definition, else its class's, else its file.)
            let part = patch.and_then(|i| {
                let file = changes_file(&view.patches[i], &unit.path)?;
                let def = unit
                    .func
                    .as_deref()
                    .and_then(|func| file.defs.iter().find(|def| def.pretty == func))
                    .or_else(|| {
                        let class = unit_class(unit)?;
                        file.defs
                            .iter()
                            .find(|def| def.level == "class" && def.pretty == class)
                    });
                Some(def.map_or(file.id.clone(), |def| def.id.clone()))
            });
            (patch, part)
        })
        .collect();
    let mut neighbors: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
    for link in &slicing.links {
        neighbors.entry(link.from).or_default().insert(link.to);
        neighbors.entry(link.to).or_default().insert(link.from);
    }
    let order = |id: &usize| {
        let unit = &slicing.units[*id];
        (read_rank(&unit.path), placed[*id].0, unit.path.clone(), *id)
    };
    groups
        .iter()
        .enumerate()
        .map(|(g, _)| {
            let group = |id: &usize| placed[*id].0.and_then(|i| group_of.get(&i).copied());
            let mut members: Vec<usize> = (0..slicing.units.len())
                .filter(|id| group(id) == Some(g))
                .collect();
            members.sort_by_key(order);
            let left_out = members.len().saturating_sub(MAX_GROUP_UNITS);
            members.truncate(MAX_GROUP_UNITS);
            let mut others: Vec<usize> = members
                .iter()
                .flat_map(|id| neighbors.get(id).into_iter().flatten())
                .filter(|id| group(id) != Some(g))
                .copied()
                .collect::<BTreeSet<usize>>()
                .into_iter()
                .collect();
            others.sort_by_key(order);
            // (A patch's units of a function, what it removes and what it
            // adds, are one node, as are those of a class's declarations, or
            // a file's other lines; those of unknown patches are their own.)
            let mut keys: Vec<(Option<usize>, String)> = vec![];
            let mut node_units: Vec<Vec<usize>> = vec![];
            let mut index: BTreeMap<usize, usize> = BTreeMap::new();
            for id in members.iter().chain(&others) {
                let unit = &slicing.units[*id];
                let key = match (placed[*id].0, &placed[*id].1) {
                    (Some(patch), Some(part)) => {
                        (Some(patch), format!("{}\n{}", part, unit_label(unit)))
                    }
                    _ => (None, id.to_string()),
                };
                let n = match keys.iter().position(|k| *k == key) {
                    Some(n) => n,
                    None => {
                        keys.push(key);
                        node_units.push(vec![]);
                        keys.len() - 1
                    }
                };
                node_units[n].push(*id);
                index.insert(*id, n);
            }
            let own = members
                .iter()
                .map(|id| index[id])
                .collect::<BTreeSet<usize>>()
                .len();
            let nodes = node_units
                .iter()
                .map(|ids| {
                    let unit = &slicing.units[ids[0]];
                    let (removed, added): (Vec<&crate::dataflow::slice::Unit>, Vec<_>) = ids
                        .iter()
                        .map(|id| &slicing.units[*id])
                        .partition(|unit| unit.removed);
                    let lines_of = |units: &[&crate::dataflow::slice::Unit]| -> Vec<u32> {
                        units
                            .iter()
                            .flat_map(|unit| unit.lines.iter().copied())
                            .collect::<BTreeSet<u32>>()
                            .into_iter()
                            .collect()
                    };
                    let text_of = |units: &[&crate::dataflow::slice::Unit]| -> Vec<String> {
                        units.iter().flat_map(|unit| unit.text.clone()).collect()
                    };
                    SliceNode {
                        label: unit_label(unit),
                        scope: unit_class(unit).map(str::to_string),
                        path: added.first().unwrap_or(&unit).path.clone(),
                        change: match (removed.is_empty(), added.is_empty()) {
                            (true, _) => "added",
                            (false, true) => "removed",
                            (false, false) => "changed",
                        }
                        .to_string(),
                        lines: match added.is_empty() {
                            true => lines_of(&removed),
                            false => lines_of(&added),
                        },
                        patch: placed[ids[0]].0,
                        part: placed[ids[0]].1.clone(),
                        other: group(&ids[0]).filter(|other| *other != g),
                        text: text_of(&added),
                        old_text: text_of(&removed),
                        card: vec![],
                        units: ids.clone(),
                    }
                })
                .collect();
            // (A pair's links are one edge, but between two neighbors.)
            let mut edges: BTreeMap<(usize, usize), Vec<String>> = BTreeMap::new();
            for link in &slicing.links {
                let (Some(&a), Some(&b)) = (index.get(&link.from), index.get(&link.to)) else {
                    continue;
                };
                if a == b || (a >= own && b >= own) {
                    continue;
                }
                let why = edges.entry((a.min(b), a.max(b))).or_default();
                let reason = link_reason(slicing, &link.why);
                if why.len() < 4 && !why.contains(&reason) {
                    why.push(reason);
                }
            }
            // (Its units' classes, most units first.)
            let mut class_counts: BTreeMap<String, usize> = BTreeMap::new();
            for id in &members {
                if let Some(class) = &slicing.units[*id].class {
                    *class_counts.entry(class.to_string()).or_default() += 1;
                }
            }
            let mut classes: Vec<(String, usize)> = class_counts.into_iter().collect();
            classes.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            GroupSlicing {
                nodes,
                edges: edges
                    .into_iter()
                    .map(|((from, to), why)| SliceEdge { from, to, why })
                    .collect(),
                classes: classes
                    .into_iter()
                    .take(MAX_BLOCK_CLASSES)
                    .map(|(class, _)| class)
                    .collect(),
                block: None,
                left_out,
            }
        })
        .collect()
}

// ## Rendering

/// The view's parts, for review-state.js: `[id, parent id, level, label]`.
fn parts(view: &ReviewView) -> Vec<Value> {
    let mut out = vec![];
    for (i, patch) in view.patches.iter().enumerate() {
        out.push(json!([
            patch.id,
            Value::Null,
            "patch",
            format!("Patch {}: {}", i + 1, patch.summary)
        ]));
        for file in &patch.files {
            out.push(json!([file.id, patch.id, "file", file.path]));
            for def in &file.defs {
                out.push(json!([
                    def.id,
                    def.parent.clone().unwrap_or_else(|| file.id.clone()),
                    def.level,
                    def.pretty
                ]));
            }
            for hunk in file.hunks.iter().filter(|hunk| !hunk.folded_into_move) {
                let first = hunk
                    .lines
                    .iter()
                    .find_map(|line| line.new.or(line.old))
                    .unwrap_or(0);
                out.push(json!([
                    hunk.id,
                    hunk.def.clone().unwrap_or_else(|| file.id.clone()),
                    "hunk",
                    format!("{} at line {}", file.path, first)
                ]));
            }
        }
    }
    out
}

/// A part's slot for its strip of marks (see review-state.js's `strip`), on
/// source cards (files, definitions, hunks), after their headings.
fn strip_slot(part: &str) -> String {
    format!(
        r#"<span class="tr-strip" data-part="{}"></span>"#,
        escape(part)
    )
}

/// A part's slot for a button of its mark, which opens its strip (see
/// review-state.js's `stateButton`), where its state matters more than
/// changing it (ex: a patch's heading).
fn state_slot(part: &str) -> String {
    format!(
        r#"<span class="tr-state" data-part="{}"></span>"#,
        escape(part)
    )
}

/// The id of a part's element in a section (a file's and a definition's
/// elements are in each section with their hunks), for the URL's `#` (see
/// try-review.js's `remember`): a hash of them, which stays the same when the
/// push is imported again.
fn element_id(part: &str, section: Section) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in part.bytes().chain([b'\n']).chain(section.slug().bytes()) {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("tr-{:012x}", hash & 0xffff_ffff_ffff)
}

/// A heading's link to its part's element (`#` its id; see `element_id`),
/// first in the heading, which the page shows to the left of its text, on
/// hovering over the heading or focusing the link (see mozsearch.css's
/// `.tr-hash`; not `.tr-anchor`, the sections' jumps' targets): to copy (ex:
/// a hunk's, to share it),
/// or to go to it, a history entry, after which the page's URL is the
/// link's (for Back and Forward, or to copy it from the URL bar).
/// `anchor_html`'s link, for a heading without room on its left (a patch's
/// or a group's, which start at the page's margin): right after its label
/// ("Patch 2 of 5 #", "Group 1 of 3 #"), in its line (see mozsearch.css's
/// `.tr-hash-label`), rather than at its line's right end, where, on a wide
/// window, it was far from the rest (asuth, 2026-12-16: "Having them on the
/// far right of the screen doesn't really work.").
fn label_anchor_html(element: &str, what: &str) -> String {
    format!(
        r##"<a class="tr-hash tr-hash-label" href="#{element}" title="A link to this {what}" aria-label="Link to this {what}">#</a>"##,
        element = escape(element),
        what = what,
    )
}

fn anchor_html(element: &str, what: &str) -> String {
    format!(
        r##"<a class="tr-hash" href="#{element}" title="A link to this {what}" aria-label="Link to this {what}">#</a>"##,
        element = escape(element),
        what = what,
    )
}

/// The classes of the marks of a change's words which the other side doesn't
/// have (see `mark_word_changes`): its removed lines', and its added lines'.
pub const WORD_REMOVED_CLASS: &str = "tr-word-removed";
pub const WORD_ADDED_CLASS: &str = "tr-word-added";

/// The classes of the marks of a changed line's indentation which the line it
/// replaces doesn't have (see `mark_change`): a removed line's, and an added
/// line's.
pub const INDENT_REMOVED_CLASS: &str = "tr-indent-removed";
pub const INDENT_ADDED_CLASS: &str = "tr-indent-added";

/// The class of a blank line's mark of indentation (with one of those), which
/// it doesn't have, among lines whose indentation is marked: as wide as the
/// narrower of theirs before and after it, so that their marks don't have a
/// gap (a distracting artifact; asuth, 2026-12-12), which hovering over it
/// (or them) hides, and whose title says so (see mozsearch.css).
pub const INDENT_PHANTOM_CLASS: &str = "tr-indent-phantom";

/// The least share of a change's words (but whitespace) which both of its
/// sides have, of those of the side with fewer, for its words to be marked
/// (see `mark_word_changes`): a change whose sides share less rewrote its
/// lines, rather than editing them, and all of their words would be marked.
const WORD_DIFF_MIN_SHARED: f64 = 1.0 / 3.0;

/// Mark the words of each change of a hunk's `lines` (a run of removed lines
/// and the run of added lines after it) which the other side doesn't have, in
/// their HTML (see `highlight::mark_html`), as interdiffs and commit messages'
/// word diffs do, so that what a change keeps of the lines it replaces shows:
/// the removed lines' as `WORD_REMOVED_CLASS`, and the added lines' as
/// `WORD_ADDED_CLASS`.  But not those of a change whose sides share less than
/// `WORD_DIFF_MIN_SHARED` of their words, nor of one with a long line (whose
/// row has a note instead of its code; see `chunked_gzip::LONG_LINE_CHARS`).
/// What the diff matched between the changes of rewritten text, but no more
/// of it than of them, is marked too (see `absorbed_changes`), and a line all
/// of whose words are marked says so (`HunkLine::all_marked`).  A line's
/// indentation isn't among its words' marks, but if it's more or less than
/// that of the line it replaces (the line on the other side whose first word
/// the diff matched with its first word), the difference is marked, at the
/// start of the longer one's (`INDENT_ADDED_CLASS`, `INDENT_REMOVED_CLASS`):
/// ex: a line moved into an `if`'s block, its words all the same.
pub fn mark_word_changes(lines: &mut [HunkLine]) {
    let mut i = 0;
    while i < lines.len() {
        if lines[i].kind != "-" {
            i += 1;
            continue;
        }
        let start = i;
        while i < lines.len() && lines[i].kind == "-" {
            i += 1;
        }
        let removed = i - start;
        while i < lines.len() && lines[i].kind == "+" {
            i += 1;
        }
        if i - start > removed {
            mark_change(&mut lines[start..i], removed);
        }
    }
}

/// `mark_word_changes`'s marks of a change: `lines`, whose first `removed`
/// lines are its removed ones, and the others its added ones.
fn mark_change(lines: &mut [HunkLine], removed: usize) {
    use crate::cmd_pipeline::highlight::{html_text, mark_html};
    use crate::file_format::chunked_gzip::LONG_LINE_NOTE;

    for line in lines.iter_mut() {
        line.pair_lines.clear();
    }

    // Each side's lines' HTML (or their text, escaped) and text, and their
    // words, each with its line and its byte range in it (each line's end
    // being a word of its own, so that the words of different lines don't
    // match).
    type Side = (Vec<(String, String)>, Vec<(usize, std::ops::Range<usize>)>);
    let side = |lines: &[HunkLine], then: bool| -> Option<Side> {
        let mut texts = vec![];
        for line in lines {
            let html = match then {
                true => line.then_html.clone(),
                false => line.now_html.clone(),
            }
            .unwrap_or_else(|| escape(&line.text).to_string());
            if html.contains(LONG_LINE_NOTE) {
                return None;
            }
            let mut text = html_text(&html);
            if text.ends_with('\n') {
                text.pop();
            }
            texts.push((html, text));
        }
        let mut words = vec![];
        for (index, (_, text)) in texts.iter().enumerate() {
            for word in crate::format::message_words(text) {
                let start = word.as_ptr() as usize - text.as_ptr() as usize;
                words.push((index, start..start + word.len()));
            }
            words.push((index, text.len()..text.len()));
        }
        Some((texts, words))
    };
    let (Some((old_texts, old_words)), Some((new_texts, new_words))) = (
        side(&lines[..removed], true),
        side(&lines[removed..], false),
    ) else {
        return;
    };
    fn word_of<'a>(
        texts: &'a [(String, String)],
        (index, range): &(usize, std::ops::Range<usize>),
    ) -> &'a str {
        match range.is_empty() {
            true => "\n",
            false => &texts[*index].1[range.clone()],
        }
    }
    let old: Vec<&str> = old_words
        .iter()
        .map(|word| word_of(&old_texts, word))
        .collect();
    let new: Vec<&str> = new_words
        .iter()
        .map(|word| word_of(&new_texts, word))
        .collect();
    let ops = similar::capture_diff_slices(similar::Algorithm::Patience, &old, &new);
    let is_changed = absorbed_changes(&ops, &old, &new);

    // (Each line's lines on the other side which have its words, by the words
    // the diff matched, but whitespace and lines' ends, whether or not they
    // share enough to be marked; see `HunkLine::pair_lines`.)
    let mut pairs: BTreeSet<(usize, usize)> = BTreeSet::new();
    for op in ops.iter().filter(|op| op.tag() == similar::DiffTag::Equal) {
        for (o, n) in op.old_range().zip(op.new_range()) {
            if !old[o].trim().is_empty() && old[o] != "\n" {
                pairs.insert((old_words[o].0, new_words[n].0));
            }
        }
    }
    for (o, n) in pairs {
        if let Some(number) = lines[removed + n].new {
            lines[o].pair_lines.push(number);
        }
        if let Some(number) = lines[o].old {
            lines[removed + n].pair_lines.push(number);
        }
    }
    for line in lines.iter_mut() {
        line.pair_lines.sort_unstable();
        line.pair_lines.dedup();
    }

    // (Whether they share enough to be marked.)
    let count_words = |words: &[&str]| words.iter().filter(|word| !word.trim().is_empty()).count();
    let shared: usize = ops
        .iter()
        .filter(|op| op.tag() == similar::DiffTag::Equal)
        .map(|op| count_words(&old[op.old_range()]))
        .sum();
    let fewer = count_words(&old).min(count_words(&new));
    if fewer == 0 || (shared as f64) < WORD_DIFF_MIN_SHARED * fewer as f64 {
        return;
    }

    // Each line's marks: the ranges of its side's words in the ops the other
    // side doesn't have, merged.
    let marks = |words: &[(usize, std::ops::Range<usize>)],
                 ranges: Vec<std::ops::Range<usize>>,
                 count: usize| {
        let mut marks: Vec<Vec<std::ops::Range<usize>>> = vec![vec![]; count];
        for range in ranges {
            for (index, word) in &words[range] {
                if word.is_empty() {
                    continue;
                }
                let line = &mut marks[*index];
                match line.last_mut() {
                    Some(last) if last.end == word.start => last.end = word.end,
                    _ => line.push(word.clone()),
                }
            }
        }
        marks
    };
    let changed =
        |side: fn(&similar::DiffOp) -> std::ops::Range<usize>| -> Vec<std::ops::Range<usize>> {
            ops.iter()
                .zip(&is_changed)
                .filter(|(_, changed)| **changed)
                .map(|(op, _)| side(op))
                .collect()
        };
    let old_marks = marks(
        &old_words,
        changed(similar::DiffOp::old_range),
        old_texts.len(),
    );
    let new_marks = marks(
        &new_words,
        changed(similar::DiffOp::new_range),
        new_texts.len(),
    );

    // Each line's indentation's mark, if the line it replaces (the one whose
    // first word, but whitespace, the diff matched with its first word) has
    // less (or more) of it, or other characters: the difference, at its start
    // (or all of it, on both sides, for other characters).
    let indent = |text: &str| text.len() - text.trim_start().len();
    let mut old_indents: Vec<Option<std::ops::Range<usize>>> = vec![None; old_texts.len()];
    let mut new_indents: Vec<Option<std::ops::Range<usize>>> = vec![None; new_texts.len()];
    let is_first = |texts: &[(String, String)],
                    (index, range): &(usize, std::ops::Range<usize>)| {
        let text = &texts[*index].1;
        !text[range.clone()].trim().is_empty() && text[..range.start].trim().is_empty()
    };
    for op in ops.iter().filter(|op| op.tag() == similar::DiffTag::Equal) {
        for (o, n) in op.old_range().zip(op.new_range()) {
            let (old_word, new_word) = (&old_words[o], &new_words[n]);
            if !is_first(&old_texts, old_word) || !is_first(&new_texts, new_word) {
                continue;
            }
            let (old_text, new_text) = (&old_texts[old_word.0].1, &new_texts[new_word.0].1);
            let (old_indent, new_indent) = (indent(old_text), indent(new_text));
            match old_indent.cmp(&new_indent) {
                std::cmp::Ordering::Less => {
                    new_indents[new_word.0] = Some(0..new_indent - old_indent)
                }
                std::cmp::Ordering::Greater => {
                    old_indents[old_word.0] = Some(0..old_indent - new_indent)
                }
                std::cmp::Ordering::Equal if old_text[..old_indent] != new_text[..new_indent] => {
                    old_indents[old_word.0] = Some(0..old_indent);
                    new_indents[new_word.0] = Some(0..new_indent);
                }
                std::cmp::Ordering::Equal => {}
            }
        }
    }
    // (And a line whose first word the diff matched with a word past the first
    // of a line on the other side, where the change re-wrapped its lines (ex:
    // a word moved to the end of the line before, which an unindented block's
    // lines have room for; asuth, 2026-12-14, of PR 1161): the difference, if
    // it has more indentation than that line.  Its first word is matched once,
    // so it has no mark from the loop before.)
    for op in ops.iter().filter(|op| op.tag() == similar::DiffTag::Equal) {
        for (o, n) in op.old_range().zip(op.new_range()) {
            let (old_word, new_word) = (&old_words[o], &new_words[n]);
            let (old_first, new_first) = (
                is_first(&old_texts, old_word),
                is_first(&new_texts, new_word),
            );
            if old_first == new_first || old[o].trim().is_empty() {
                continue;
            }
            let old_indent = indent(&old_texts[old_word.0].1);
            let new_indent = indent(&new_texts[new_word.0].1);
            if old_first && old_indent > new_indent {
                old_indents[old_word.0] = Some(0..old_indent - new_indent);
            } else if new_first && new_indent > old_indent {
                new_indents[new_word.0] = Some(0..new_indent - old_indent);
            }
        }
    }
    // (A blank line's phantom mark, between lines with marks of their
    // indentation from its start; see `INDENT_PHANTOM_CLASS`.)
    let phantoms = |texts: &[(String, String)], indents: &[Option<std::ops::Range<usize>>]| {
        let width = |j: usize| {
            indents[j]
                .as_ref()
                .filter(|range| range.start == 0)
                .map(|range| texts[j].1[range.clone()].chars().count())
        };
        (0..texts.len())
            .map(|i| {
                if !texts[i].1.is_empty() || indents[i].is_some() {
                    return 0;
                }
                let before = (0..i).rev().find(|&j| !texts[j].1.trim().is_empty());
                let after = (i + 1..texts.len()).find(|&j| !texts[j].1.trim().is_empty());
                match (before.and_then(width), after.and_then(width)) {
                    (Some(a), Some(b)) => a.min(b),
                    _ => 0,
                }
            })
            .collect::<Vec<usize>>()
    };
    let old_phantoms = phantoms(&old_texts, &old_indents);
    let new_phantoms = phantoms(&new_texts, &new_indents);
    for (index, line) in lines.iter_mut().enumerate() {
        let phantom = match index < removed {
            true => old_phantoms[index],
            false => new_phantoms[index - removed],
        };
        if phantom > 0 {
            let (class, what, html) = match index < removed {
                true => (INDENT_REMOVED_CLASS, "removal", &mut line.then_html),
                false => (INDENT_ADDED_CLASS, "addition", &mut line.now_html),
            };
            *html = Some(format!(
                r#"<mark class="{} {}" title="This is a blank line and has no whitespace, so this {} marker is conceptual and displayed to avoid creating a distracting visual artifact.">{}</mark>{}"#,
                class,
                INDENT_PHANTOM_CLASS,
                what,
                " ".repeat(phantom),
                html.as_deref().unwrap_or("")
            ));
            continue;
        }
        let (texts, marks, indent_mark, class, indent_class, html) = match index < removed {
            true => (
                &old_texts,
                &old_marks[index],
                &old_indents[index],
                WORD_REMOVED_CLASS,
                INDENT_REMOVED_CLASS,
                &mut line.then_html,
            ),
            false => (
                &new_texts,
                &new_marks[index - removed],
                &new_indents[index - removed],
                WORD_ADDED_CLASS,
                INDENT_ADDED_CLASS,
                &mut line.now_html,
            ),
        };
        let index = if index < removed {
            index
        } else {
            index - removed
        };
        // (Not of its indentation, which a mark would only underline; its
        // change from the line it replaces has its own mark.)
        let text = &texts[index].1;
        let indent = indent(text);
        let marks: Vec<std::ops::Range<usize>> = marks
            .iter()
            .map(|range| range.start.max(indent.min(range.end))..range.end)
            .filter(|range| !range.is_empty())
            .collect();
        if marks.is_empty() && indent_mark.is_none() {
            continue;
        }
        // (Whether its marks have all of its words but whitespace.)
        let mut unmarked = 0;
        for range in &marks {
            if !text[unmarked..range.start].trim().is_empty() {
                break;
            }
            unmarked = range.end;
        }
        let all_marked = !marks.is_empty() && text[unmarked..].trim().is_empty();
        let marks: Vec<(std::ops::Range<usize>, &str)> = indent_mark
            .iter()
            .map(|range| (range.clone(), indent_class))
            .chain(marks.into_iter().map(|range| (range, class)))
            .collect();
        *html = Some(mark_html(&texts[index].0, &marks));
        line.all_marked = all_marked;
    }
}

/// Which of a word diff's `ops` (of the words `old` and `new`) are changes
/// to mark: those which aren't equal, and those which are, between two
/// changes on their line (on either side), but no longer than either
/// change's part on their line, in their words' characters but whitespace
/// (or only whitespace, between any changes), much as diff-match-patch's
/// semantic cleanup has it (`diff_cleanupSemantic`): ex: a space, or a word,
/// which the diff matched in rewritten text, which would be a gap in its
/// marks, or an island of the old text amid the new; but not what a line
/// keeps of the line it replaces before or after its changes (ex: its
/// declaration's type and name, or a call's first arguments), whichever
/// lines change around it.  (Until no more are.)
fn absorbed_changes(ops: &[similar::DiffOp], old: &[&str], new: &[&str]) -> Vec<bool> {
    let weight = |words: &[&str]| -> usize {
        words
            .iter()
            .map(|word| word.chars().filter(|c| !c.is_whitespace()).count())
            .sum()
    };
    // (A run's words on each side.)
    let words = |&(start, end, _): &(usize, usize, bool)| -> [Vec<&str>; 2] {
        [
            ops[start..end]
                .iter()
                .flat_map(|op| old[op.old_range()].iter().copied())
                .collect(),
            ops[start..end]
                .iter()
                .flat_map(|op| new[op.new_range()].iter().copied())
                .collect(),
        ]
    };
    let mut changed: Vec<bool> = ops
        .iter()
        .map(|op| op.tag() != similar::DiffTag::Equal)
        .collect();
    loop {
        // (Its runs of ops alike: their first, their end, and whether
        // they're changes.)
        let mut runs: Vec<(usize, usize, bool)> = vec![];
        for (i, &is) in changed.iter().enumerate() {
            match runs.last_mut() {
                Some(run) if run.2 == is => run.1 = i + 1,
                _ => runs.push((i, i + 1, is)),
            }
        }
        let mut absorbed = false;
        for k in 1..runs.len().saturating_sub(1) {
            let run = runs[k];
            if run.2 {
                continue;
            }
            let [equal, _] = words(&run);
            let size = weight(&equal);
            // (The changes' parts on its line: the one before's after its
            // last line's end, and the one after's before its first.)
            let before = words(&runs[k - 1]).map(|side| {
                let from = side
                    .iter()
                    .rposition(|word| *word == "\n")
                    .map_or(0, |i| i + 1);
                weight(&side[from..])
            });
            let after = words(&runs[k + 1]).map(|side| {
                let to = side
                    .iter()
                    .position(|word| *word == "\n")
                    .unwrap_or(side.len());
                weight(&side[..to])
            });
            let within = !equal.contains(&"\n")
                && size <= before[0].max(before[1])
                && size <= after[0].max(after[1]);
            if size == 0 || within {
                changed[run.0..run.1].fill(true);
                absorbed = true;
            }
        }
        if !absorbed {
            return changed;
        }
    }
}

/// A side of a hunk: its lines before (`then`, kept and removed) or after
/// (kept and added), as a source listing's rows (so that their blame strips'
/// popups and their symbols' menus work as a listing's do; see blame.js,
/// hyperblame.js and context-menu.js).
/// A side's rows of a hunk's `lines` (`then`, as they were, else as the patch
/// has them), each with its key (`data-line`, `line_key`'s: `key`, the
/// patch's side's file, and its line there), by which the page's other rows
/// of the same line (ex: a moved line's, in its hunk and where it moved from)
/// are shown with it when it's hovered over (see try-review.js's
/// `addLineHover`).  And each row's counterpart on the other side (`other`,
/// the other side's key): a kept line's (`data-pair`, its key), or for a
/// changed line (and the marker of the other side's changed lines), its
/// block of changed lines (`data-pair-block`, the same on both sides), and
/// the lines there which have its words (`data-pair-lines`, their keys; see
/// `HunkLine::pair_lines`), which the page shows with it, joined across the
/// sides when they're beside each other (or, without those, to the block).
fn side_html(lines: &[HunkLine], then: bool, key: &str, other_key: &str) -> String {
    let mut html = String::new();
    // (Where the other side has lines this one doesn't, a marker saying how
    // many, which shows when only one side does.)
    let mut other = 0;
    let marker = |n: usize, block: usize| {
        format!(
            r#"<div role="row" class="source-line-with-number tr-line tr-other-side" data-pair-block="{}"><div role="cell" class="tr-blame"></div><span class="tr-lno"></span><code role="cell" class="tr-text">{} {} line{} {}</code></div>"#,
            block,
            if then { "+" } else { "\u{2212}" },
            n,
            if n == 1 { "" } else { "s" },
            if then { "added" } else { "removed" }
        )
    };
    // (The changed lines' blocks, counted alike on both sides.)
    let mut block = 0;
    let mut in_change = false;
    let mut other_block = 0;
    // (A strip's color alternates when its commit changes, as a listing's
    // does.)
    let mut last_commit: Option<String> = None;
    let mut color = false;
    for line in lines {
        let changed = line.kind == "+" || line.kind == "-";
        if changed && !in_change {
            block += 1;
        }
        in_change = changed;
        if (then && line.kind == "+") || (!then && line.kind == "-") {
            other += 1;
            other_block = block;
            continue;
        }
        if other > 0 {
            html.push_str(&marker(other, other_block));
            other = 0;
        }
        // (In a "Moved from" group, the removed lines between its sources'
        // clusters which it doesn't show; see `moved_source_clusters`.)
        if then && line.gap_before > 0 {
            html.push_str(&format!(
                r#"<div role="row" class="source-line-with-number tr-line tr-moved-gap" data-pair-block="{}"><div role="cell" class="tr-blame"></div><span class="tr-lno"></span><code role="cell" class="tr-text">&#x22EF; {} removed line{} not moved here &#x22EF;</code></div>"#,
                block,
                line.gap_before,
                if line.gap_before == 1 { "" } else { "s" }
            ));
        }
        let (number, class) = match (then, line.kind.as_str(), line.all_marked) {
            (true, "-", false) => (line.old, " tr-removed"),
            (true, "-", true) => (line.old, " tr-removed tr-all-marked"),
            (false, "+", false) => (line.new, " tr-added"),
            (false, "+", true) => (line.new, " tr-added tr-all-marked"),
            (true, _, _) => (line.old, ""),
            (false, _, _) => (line.new, ""),
        };
        let code = match then {
            true => line.then_html.as_deref(),
            false => line.now_html.as_deref(),
        };
        let blame = match then {
            true => line.then_blame.as_ref(),
            false => line.now_blame.as_ref(),
        };
        let strip = match blame {
            Some(cell) => {
                let color_class = match &cell.commit {
                    Some(commit) => {
                        if last_commit.as_ref() != Some(commit) {
                            color = !color;
                        }
                        last_commit = Some(commit.clone());
                        if color { " c1" } else { " c2" }
                    }
                    None => "",
                };
                format!(
                    r#"<div class="blame-strip{}{}" data-hb-ctx="{}" data-hb-line="{}"{} role="button" aria-label="blame" aria-expanded="false"></div>"#,
                    color_class, cell.classes, cell.ctx, cell.line, cell.data
                )
            }
            None => String::new(),
        };
        // (A line a later patch changes (or removes) says so; see
        // try-review.js's `addLineNotes`.  And a line its patch moved here,
        // where from, or one it moved elsewhere, where to, as it was; see
        // `add_moved_lines`.  And a line of a later removal's window which
        // changed since; see `removal_window`.)
        let mut classes = class.to_string();
        let mut data = String::new();
        if let (false, Some(index)) = (then, line.later) {
            classes.push_str(" tr-later");
            if line.later_removed {
                classes.push_str(" tr-later-removed");
            }
            data.push_str(&format!(r#" data-later="{}""#, index));
            if let Some(key) = &line.later_line {
                data.push_str(&format!(r#" data-later-line="{}""#, escape(key)));
            }
        }
        match (then, line.moved, line.moved_to) {
            (false, Some(index), _) => {
                classes.push_str(" tr-moved");
                data.push_str(&format!(r#" data-moved="{}""#, index));
            }
            (true, _, Some(index)) => {
                classes.push_str(" tr-moved");
                data.push_str(&format!(r#" data-moved-to="{}""#, index));
            }
            _ => {}
        }
        if line.changed_since {
            classes.push_str(" tr-changed-since");
        }
        let mut data_line = match number {
            Some(n) => format!(r#" data-line="{}""#, escape(&line_key(key, n))),
            None => String::new(),
        };
        let other_number = match then {
            true => line.new,
            false => line.old,
        };
        match (changed, other_number) {
            (true, _) => {
                data_line.push_str(&format!(r#" data-pair-block="{}""#, block));
                if !line.pair_lines.is_empty() {
                    let keys: Vec<String> = line
                        .pair_lines
                        .iter()
                        .map(|n| escape(&line_key(other_key, *n)).to_string())
                        .collect();
                    data_line.push_str(&format!(r#" data-pair-lines="{}""#, keys.join(" ")));
                }
            }
            (false, Some(n)) => data_line.push_str(&format!(
                r#" data-pair="{}""#,
                escape(&line_key(other_key, n))
            )),
            (false, None) => {}
        }
        html.push_str(&format!(
            r#"<div role="row" class="source-line-with-number tr-line{}"{}{}><div role="cell" class="tr-blame">{}</div><span class="tr-lno">{}</span><code role="cell" class="source-line tr-text">{}</code></div>"#,
            classes,
            data,
            data_line,
            strip,
            number.map_or(String::new(), |n| n.to_string()),
            code.map_or_else(|| escape(&line.text).to_string(), str::to_string)
        ));
    }
    if other > 0 {
        html.push_str(&marker(other, other_block));
    }
    html
}

/// The key of the line `n` of a patch's side's file (`side_key`'s), for
/// `side_html`'s rows.
fn line_key(side: &str, n: u32) -> String {
    format!("{}:{}", side, n)
}

/// The key of patch `patch`'s file `path`, as it was (`then`) or as the patch
/// has it, for its lines' keys (see `side_html`).
fn side_key(patch: usize, then: bool, path: &str) -> String {
    format!("{}:{}:{}", patch, if then { "o" } else { "n" }, path)
}

/// A hunk's heading's lines, linked to the commit's file (with the push's
/// stack; see stack-strip.js), by the push's own commit (`rev`), whose code
/// the web-server's `/try/.../source/` route goes to (its rebased commit's, if
/// it has one; see `shown_commit`), so that the link stays the commit's as new
/// indexes rebase the push again, and its added and removed lines' counts.  (A
/// part of a hunk with no lines left in the file, which only removes lines
/// (see `split_hunk`), has the lines they were, as the file was, linked to
/// them in the file before the patch: its parent's, by the web-server's
/// `.../source-parent/{rev}/{path}` route.)  The link's `#` has its lines, which
/// the file's page highlights.
fn hunk_lines_html(
    tree: &str,
    rev: &str,
    stack: &str,
    file: &ReviewFile,
    hunk: &ReviewHunk,
) -> String {
    let range = |side: fn(&HunkLine) -> Option<u32>| {
        let first = hunk.lines.iter().find_map(side)?;
        Some((
            first,
            hunk.lines.iter().filter_map(side).max().unwrap_or(first),
        ))
    };
    let (first, last, was) = match (range(|line| line.new), range(|line| line.old)) {
        (Some((first, last)), _) => (first, last, false),
        (None, Some((first, last))) => (first, last, true),
        (None, None) => (0, 0, false),
    };
    let (route, path) = match was {
        true => (
            "source-parent",
            file.old_path.as_deref().unwrap_or(&file.path),
        ),
        false => ("source", file.path.as_str()),
    };
    let link = format!(
        "/{}/{}/{}/{}/{}#{}",
        escape(tree),
        escape(stack),
        route,
        escape(rev),
        crate::url_encode_path::url_encode_path(path),
        match first == last {
            true => first.to_string(),
            false => format!("{}-{}", first, last),
        }
    );
    let delta = [
        (hunk.added > 0).then(|| format!("+{}", hunk.added)),
        (hunk.removed > 0).then(|| format!("\u{2212}{}", hunk.removed)),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" ");
    let lines = match first == last {
        true => format!("line {}", first),
        false => format!("lines {}&ndash;{}", first, last),
    };
    let lines = match was {
        true => format!("was {}", lines),
        false => lines,
    };
    format!(
        r#"<a class="tr-hunk-lines" href="{}">{}</a> <span class="tr-delta">{}</span>"#,
        link,
        lines,
        escape(&delta)
    )
}

/// A hunk's code, then and now (a new file has none then, and a removed one
/// none now).
/// (Each side's code's symbols are in its SYM_INFO, the page's `SYM_INFOS`
/// "now" or "patched"; see `add_line_html`.)
/// (And the code before a patch is searched in the indexed revision, rather
/// than the push, whose context the page is in; see context-menu.js's
/// `searchContext`.)
fn hunk_code_html(
    tree: &str,
    rev: &str,
    stack: &str,
    patch: usize,
    file: &ReviewFile,
    hunk: &ReviewHunk,
) -> String {
    let then_key = side_key(patch, true, file.old_path.as_deref().unwrap_or(&file.path));
    let now_key = side_key(patch, false, &file.path);
    let then_attrs = format!(
        r#"class="file then-code" role="table" data-sym-info="now" data-tree="{}" data-search="{}""#,
        escape(tree),
        escape(&crate::file_format::config::search_url(tree))
    );
    const NOW: &str = r#"class="file now-code" role="table" data-sym-info="patched""#;
    let then = then_attrs.as_str();
    match file.status.as_str() {
        "added" => format!(
            r#"<div {}>{}{}{}</div>"#,
            NOW.replace("now-code", "now-code now-only"),
            continues_html(file, hunk, true),
            side_html(&hunk.lines, false, &now_key, &then_key),
            continues_html(file, hunk, false)
        ),
        "removed" => format!(
            r#"<div {}>{}</div>"#,
            then.replace("then-code", "then-code then-only"),
            side_html(&hunk.lines, true, &then_key, &now_key)
        ),
        _ => {
            // (Each side's lines, between the lines around them which the
            // page shows when asked to, both sides' at once; see
            // `ReviewHunk::expand_before` and try-review.js's
            // `addExpanders`.)
            let side = |then: bool| {
                let (key, other_key) = match then {
                    true => (&then_key, &now_key),
                    false => (&now_key, &then_key),
                };
                // (And the hunks whose lines are just around them, if the
                // page has none of the file's lines between; see
                // `continues_html`.)
                let continues = |before: bool, lines: &Vec<HunkLine>| match lines.is_empty() {
                    true => continues_html(file, hunk, before),
                    false => String::new(),
                };
                format!(
                    "{}{}{}{}{}",
                    continues(true, &hunk.expand_before),
                    expander_html(tree, rev, stack, file, hunk, then, key, other_key, true),
                    side_html(&hunk.lines, then, key, other_key),
                    expander_html(tree, rev, stack, file, hunk, then, key, other_key, false),
                    continues(false, &hunk.expand_after),
                )
            };
            format!(
                r#"<div class="then-now"><div {}>{}</div><div {}>{}</div></div>"#,
                then,
                side(true),
                NOW,
                side(false)
            )
        }
    }
}

/// A row linking the hunk whose lines are just after (or before) a hunk's and
/// the lines its page can show around it (see `ReviewHunk::continues_after`),
/// ex: a function's hunk and the next function's, whose lines the patch added
/// after its own, with the lines it moved there between them on the page, so
/// that where its code goes on is plain (try-review.js's `addContinues`
/// lights both ends' rows while either is hovered over or focused); unless
/// the page has them one after the other anyway, but for the second's
/// headings: in the same section, with nothing of the first's after its
/// lines (its moved lines, those moved from it, or later changes of them).
fn continues_html(file: &ReviewFile, hunk: &ReviewHunk, before: bool) -> String {
    let index = match before {
        true => hunk.continues_before,
        false => hunk.continues_after,
    };
    let Some(other) = index
        .and_then(|index| file.hunks.get(index))
        .filter(|other| !other.folded_into_move)
    else {
        return String::new();
    };
    let (first, second) = match before {
        true => (other, hunk),
        false => (hunk, other),
    };
    if first.section == second.section
        && first.moved.is_empty()
        && first.moved_to.is_empty()
        && first.changed_later.is_empty()
    {
        return String::new();
    }
    let mut news = other.lines.iter().filter_map(|line| line.new);
    let Some(start) = news.next() else {
        return String::new();
    };
    let end = news.fold(start, u32::max);
    let lines = match start == end {
        true => format!("Line {} is", start),
        false => format!("Lines {}&ndash;{} are", start, end),
    };
    let place = match (other.section == hunk.section, before) {
        (true, true) => "above".to_string(),
        (true, false) => "below".to_string(),
        (false, _) => format!("under {}", other.section.label()),
    };
    let def = match other.def == hunk.def {
        true => None,
        false => other
            .def
            .as_deref()
            .and_then(|id| file.defs.iter().find(|def| def.id == id)),
    };
    format!(
        r##"<div role="row" class="source-line-with-number tr-line tr-continues" data-continues="{first}-{second}"><div role="cell" class="tr-blame"></div><span class="tr-lno"></span><span role="cell" class="tr-text"><a class="tr-continues-link" href="#{target}">{arrow} {lines} {place}{def}</a></span></div>"##,
        first = element_id(&first.id, first.section),
        second = element_id(&second.id, second.section),
        target = element_id(&other.id, other.section),
        arrow = if before { "\u{2191}" } else { "\u{2193}" },
        lines = lines,
        place = place,
        def = def.map_or(String::new(), |def| format!(
            ", in <code>{}</code>",
            escape(&def.name)
        )),
    )
}

/// A row asking for the lines before (or after) a hunk which its page has
/// (see `ReviewHunk::expand_before`), on one of its sides, and those lines'
/// rows, as a template (try-review.js's `addExpanders` replaces the row with
/// it, on both sides at once), with, if the file has more lines there than
/// the page does, a row of how many more, linked to the file's listing
/// there, as patched, or else, if another hunk's lines are just past them,
/// its link (see `continues_html`).
#[allow(clippy::too_many_arguments)]
fn expander_html(
    tree: &str,
    rev: &str,
    stack: &str,
    file: &ReviewFile,
    hunk: &ReviewHunk,
    then: bool,
    key: &str,
    other_key: &str,
    before: bool,
) -> String {
    let (lines, beyond) = match before {
        true => (&hunk.expand_before, hunk.beyond_before),
        false => (&hunk.expand_after, hunk.beyond_after),
    };
    if lines.is_empty() {
        return String::new();
    }
    let row = |class: &str, content: String| {
        format!(
            r#"<div role="row" class="source-line-with-number tr-line {}"{}><div role="cell" class="tr-blame"></div><span class="tr-lno"></span><span role="cell" class="tr-text">{}</span></div>"#,
            class,
            match before {
                true => r#" data-expand="before""#,
                false => r#" data-expand="after""#,
            },
            content
        )
    };
    let count = lines.len();
    let button = row(
        "tr-expand",
        format!(
            r#"<button type="button" class="tr-expand-button" title="Show the file's {count} line{s} {where_} this hunk here">{arrow} {count} more line{s}</button>"#,
            count = count,
            s = if count == 1 { "" } else { "s" },
            where_ = if before { "before" } else { "after" },
            arrow = if before { "\u{2191}" } else { "\u{2193}" },
        ),
    );
    let rest = (beyond > 0).then(|| {
        let at = match before {
            true => lines.first().and_then(|line| line.new).unwrap_or(1).saturating_sub(1),
            false => lines.last().and_then(|line| line.new).unwrap_or(0) + 1,
        };
        row(
            "tr-expand-rest",
            format!(
                r#"<a href="/{tree}/{stack}/source/{rev}/{path}#{at}">{beyond} more line{s} {where_}, in the file</a>"#,
                tree = escape(tree),
                rev = escape(rev),
                path = crate::url_encode_path::url_encode_path(&file.path),
                stack = escape(stack),
                at = at.max(1),
                beyond = beyond,
                s = if beyond == 1 { "" } else { "s" },
                where_ = if before { "before them" } else { "after them" },
            ),
        )
    });
    // (Past all of the lines to another hunk, its link; see
    // `continues_html`.)
    let rest = rest.unwrap_or_else(|| continues_html(file, hunk, before));
    let rows = side_html(lines, then, key, other_key);
    let content = match before {
        true => format!("{}{}", rest, rows),
        false => format!("{}{}", rows, rest),
    };
    format!(
        r#"{}<template class="tr-more">{}</template>"#,
        button, content
    )
}

/// A hunk's lines its patch moved (see `add_moved_lines`), again: each
/// group's, as they were where they moved from (linked) and as they are
/// here, their words' changes marked, beside each other (only shown with
/// both sides; see mozsearch.css), their rows' keys their rows' elsewhere
/// (see `side_html`), so that a line's are highlighted together.
fn moved_html(
    tree: &str,
    stack: &str,
    patch: usize,
    file: &ReviewFile,
    hunk: &ReviewHunk,
) -> String {
    if hunk.moved.is_empty() {
        return String::new();
    }
    let then_attrs = format!(
        r#"class="file then-code" role="table" data-sym-info="now" data-tree="{}" data-search="{}""#,
        escape(tree),
        escape(&crate::file_format::config::search_url(tree))
    );
    let now_key = side_key(patch, false, &file.path);
    let mut html = String::from(r#"<div class="tr-moved-groups">"#);
    for group in &hunk.moved {
        let then_key = side_key(patch, true, &group.then_path);
        let from = &group.from;
        let lines = match from.first == from.last {
            true => format!("line {}", from.first),
            false => format!("lines {}&ndash;{}", from.first, from.last),
        };
        let def = from
            .def
            .as_deref()
            .map(|def| format!(" (in <code>{}</code>)", escape(def)))
            .unwrap_or_default();
        // (From a file summed up rather than shown: its summary, and its lines
        // as it was; see `RemovedSummary`.)
        let place = match &from.was {
            Some(rev) => format!(
                r##"<a href="#{element}">{path}</a> <a href="/{tree}/{stack}/source-parent/{rev}/{link}#{first}-{last}">{lines}</a>"##,
                element = escape(&from.element),
                path = escape(&from.path),
                tree = escape(tree),
                stack = escape(stack),
                rev = escape(rev),
                link = crate::url_encode_path::url_encode_path(&from.path),
                first = from.first,
                last = from.last,
                lines = lines,
            ),
            None => format!(
                r##"<a href="#{}">{} {}</a>"##,
                escape(&from.element),
                escape(&from.path),
                lines
            ),
        };
        // (What changed on the way: nothing, whose lines it needn't show again
        // as they were; only whitespace (within lines, or blank lines); or
        // more, as the lines' word marks say.)
        let texts = |kind: &str| -> Vec<&str> {
            group
                .lines
                .iter()
                .filter(|line| line.kind == kind)
                .map(|line| line.text.as_str())
                .collect()
        };
        let (was, is) = (texts("-"), texts("+"));
        if was == is {
            html.push_str(&format!(
                r#"<div class="tr-moved-group tr-moved-unchanged" data-moved-group="{index}"><div class="tr-moved-head">Moved from {place}{def}, unchanged.</div></div>"#,
                index = group.from_index,
                place = place,
                def = def,
            ));
            continue;
        }
        let pair_html = |lines: &[HunkLine]| {
            format!(
                r#"<div class="then-now"><div {then_attrs}>{then}</div><div class="file now-code" role="table" data-sym-info="patched">{now}</div></div>"#,
                then_attrs = then_attrs,
                then = side_html(lines, true, &then_key, &now_key),
                now = side_html(lines, false, &now_key, &then_key),
            )
        };
        // (Only whitespace changes: summed up, with the lines whose change
        // isn't the one most of them have, if any, and those re-wrapped, and
        // their context; see `whitespace_move`.)
        if let Some(summary) = whitespace_move(&group.lines) {
            let head = |how: &str| {
                format!(
                    r#"<div class="tr-moved-head">Moved from {place}{def}, {how}</div>"#,
                    place = place,
                    def = def,
                    how = how
                )
            };
            match (summary.change, summary.excerpts.is_empty()) {
                (Some(change), true) => html.push_str(&format!(
                    r#"<div class="tr-moved-group tr-moved-unchanged" data-moved-group="{index}">{head}</div>"#,
                    index = group.from_index,
                    head = head(&format!(
                        "with only a uniform whitespace change, {}{}.",
                        change,
                        summary.blank
                    )),
                )),
                // (No change of their indentation, nor elsewhere in them:
                // only blank lines', or whitespace's at their ends.)
                (None, true) => html.push_str(&format!(
                    r#"<div class="tr-moved-group tr-moved-unchanged" data-moved-group="{index}">{head}</div>"#,
                    index = group.from_index,
                    head = head(&match summary.blank.strip_prefix(", and ") {
                        Some(blank) => format!("with only {}.", blank),
                        None => "with only whitespace changes at its lines' ends.".to_string(),
                    }),
                )),
                (change, _) => {
                    let mut excerpts = String::new();
                    for (e, (lines, skipped)) in summary.excerpts.iter().enumerate() {
                        if *skipped > 0 {
                            excerpts.push_str(&format!(
                                r#"<div class="tr-moved-elided">&#x22EF; {} line{} {} &#x22EF;</div>"#,
                                skipped,
                                if *skipped == 1 { "" } else { "s" },
                                match (&change, e) {
                                    (Some(_), _) => "changed as most of them are",
                                    (None, _) => "unchanged",
                                }
                            ));
                        }
                        excerpts.push_str(&pair_html(lines));
                    }
                    if summary.after > 0 {
                        excerpts.push_str(&format!(
                            r#"<div class="tr-moved-elided">&#x22EF; {} more line{} &#x22EF;</div>"#,
                            summary.after,
                            if summary.after == 1 { "" } else { "s" }
                        ));
                    }
                    // (Re-wrapped lines are said, as where its change is
                    // otherwise uniform; asuth, 2026-12-14.)
                    let rewrapped = format!(
                        "{} re-wrapped line{}",
                        summary.rewrapped,
                        if summary.rewrapped == 1 { "" } else { "s" }
                    );
                    let how = match (&change, summary.rewrapped, summary.others) {
                        (Some(change), 1.., 0) => format!(
                            "with {} as part of what is otherwise a uniform whitespace change, {}{}, as it was there and as it is here:",
                            rewrapped, change, summary.blank
                        ),
                        (Some(change), 1.., _) => format!(
                            "with only whitespace changes, most of them {}{}, but these excerpts diverge from that ({} among them), as it was there and as it is here:",
                            change, summary.blank, rewrapped
                        ),
                        (Some(change), 0, _) => format!(
                            "with only whitespace changes, most of them {}{}, but these excerpts diverge from that, as it was there and as it is here:",
                            change, summary.blank
                        ),
                        (None, 1.., _) => format!(
                            "with only whitespace changes{} ({} among them), as it was there and as it is here (where they're in its lines):",
                            summary.blank, rewrapped
                        ),
                        // (Most of its lines unchanged: how many of them
                        // aren't, and how, if they're changed alike.)
                        (None, 0, others) if others < summary.lines => format!(
                            "with whitespace changes to only {} of its {} non-blank lines{}{}, as it was there and as it is here:",
                            others,
                            summary.lines,
                            summary
                                .others_change
                                .as_ref()
                                .map(|change| format!(" ({})", change))
                                .unwrap_or_default(),
                            summary.blank
                        ),
                        (None, 0, _) => format!(
                            "with only whitespace changes{}, as it was there and as it is here (where they're in its lines):",
                            summary.blank
                        ),
                    };
                    html.push_str(&format!(
                        r#"<div class="tr-moved-group" data-moved-group="{index}">{head}{excerpts}</div>"#,
                        index = group.from_index,
                        head = head(&how),
                        excerpts = excerpts,
                    ));
                }
            }
            continue;
        }
        html.push_str(&format!(
            r##"<div class="tr-moved-group" data-moved-group="{index}"><div class="tr-moved-head">Moved from {place}{def}, as it was there and as it is here:</div>{pair}</div>"##,
            index = group.from_index,
            place = place,
            def = def,
            pair = pair_html(&group.lines),
        ));
    }
    html.push_str("</div>");
    html
}

/// How a moved line's indentation changed on the way (see `whitespace_move`):
/// not at all, by whitespace added (at its end) or removed, its tabs replaced
/// by so many spaces each (or so many spaces by a tab), or otherwise (or
/// whitespace changed past its indentation).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum IndentChange {
    Same,
    Added(String),
    Removed(String),
    TabsToSpaces(usize),
    SpacesToTabs(usize),
    Other,
}

impl IndentChange {
    fn of(old: &str, new: &str) -> IndentChange {
        let (old_rest, new_rest) = (old.trim_start(), new.trim_start());
        if old_rest.trim_end() != new_rest.trim_end() {
            return IndentChange::Other;
        }
        let old_indent = &old[..old.len() - old_rest.len()];
        let new_indent = &new[..new.len() - new_rest.len()];
        let all = |text: &str, c: char| !text.is_empty() && text.chars().all(|each| each == c);
        if old_indent == new_indent {
            IndentChange::Same
        } else if let Some(added) = new_indent.strip_prefix(old_indent) {
            IndentChange::Added(added.to_string())
        } else if let Some(removed) = old_indent.strip_prefix(new_indent) {
            IndentChange::Removed(removed.to_string())
        } else if all(old_indent, '\t')
            && all(new_indent, ' ')
            && new_indent.len() % old_indent.len() == 0
        {
            IndentChange::TabsToSpaces(new_indent.len() / old_indent.len())
        } else if all(old_indent, ' ')
            && all(new_indent, '\t')
            && old_indent.len() % new_indent.len() == 0
        {
            IndentChange::SpacesToTabs(old_indent.len() / new_indent.len())
        } else {
            IndentChange::Other
        }
    }

    /// Whether a line's change is this one, as a line without indentation
    /// keeps none when its tabs become spaces.
    fn fits(&self, line: &IndentChange, old: &str) -> bool {
        self == line
            || (matches!(
                self,
                IndentChange::TabsToSpaces(_) | IndentChange::SpacesToTabs(_)
            ) && *line == IndentChange::Same
                && !old.starts_with(char::is_whitespace))
    }

    /// Its description, ex: "indenting its non-blank lines by 4 more spaces".
    fn describe(&self) -> Option<String> {
        self.describe_lines("its non-blank lines", "its")
    }

    /// Its description, of some lines (ex: "them", "their"): ex, "indenting
    /// them by 4 more spaces".
    fn describe_lines(&self, lines: &str, their: &str) -> Option<String> {
        let whitespace = |text: &str, more: &str| {
            let n = text.chars().count();
            let what = match (
                text.chars().all(|c| c == ' '),
                text.chars().all(|c| c == '\t'),
            ) {
                (true, _) => "space",
                (_, true) => "tab",
                _ => "whitespace character",
            };
            format!("{} {}{}{}", n, more, what, if n == 1 { "" } else { "s" })
        };
        match self {
            IndentChange::Added(added) => Some(format!(
                "indenting {} by {}",
                lines,
                whitespace(added, "more ")
            )),
            IndentChange::Removed(removed) => Some(format!(
                "unindenting {} by {}",
                lines,
                whitespace(removed, "")
            )),
            IndentChange::TabsToSpaces(n) => Some(format!(
                "replacing {} indentation's tabs by {} space{} each",
                their,
                n,
                if *n == 1 { "" } else { "s" }
            )),
            IndentChange::SpacesToTabs(n) => Some(format!(
                "replacing each {} space{} of {} indentation by a tab",
                n,
                if *n == 1 { "" } else { "s" },
                their
            )),
            IndentChange::Same | IndentChange::Other => None,
        }
    }
}

/// The lines of context around a whitespace-only move's lines whose change
/// isn't the one most of them have (see `whitespace_move`).
const WHITESPACE_EXCERPT_CONTEXT: usize = 8;

/// A "Moved from" group's sum of its whitespace-only changes (see
/// `whitespace_move`).
struct WhitespaceMove {
    /// The change most of its non-blank lines have, described, if it's a
    /// change of their indentation (and not as many of them are unchanged).
    change: Option<String>,
    /// Its non-blank lines (as they are), and, if most of them are
    /// unchanged, the change all of the others have, described, if they
    /// have one, ex: "indenting it by 1 more space".
    lines: usize,
    others_change: Option<String>,
    /// How many blank lines it adds or removes, described (ex: ", and 2
    /// blank lines removed"), if any.
    blank: String,
    /// How many places re-wrapped its lines (see `WhitespaceUnit::Rewrapped`),
    /// and how many of its other lines' changes aren't `change`.
    rewrapped: usize,
    others: usize,
    /// Its excerpts: the lines (as the group's are, removed then added)
    /// around those whose change isn't that one (and those re-wrapped), with
    /// `WHITESPACE_EXCERPT_CONTEXT` lines of context, and how many of its
    /// non-blank lines are between it and the excerpt before.
    excerpts: Vec<(Vec<HunkLine>, usize)>,
    /// How many of its non-blank lines are after the last excerpt.
    after: usize,
}

/// A whitespace-only move's non-blank lines, aligned (see
/// `align_whitespace_lines`): a removed line and the added line with its
/// words (by their indexes among each side's non-blank lines), or removed
/// lines and added lines which have the same text but whitespace, though
/// their lines end elsewhere: re-wrapped (ex: a word moved to the end of the
/// line before, which an unindented block's lines have room for).
#[derive(Clone, Debug, PartialEq, Eq)]
enum WhitespaceUnit {
    Pair(usize, usize),
    Rewrapped(std::ops::Range<usize>, std::ops::Range<usize>),
}

impl WhitespaceUnit {
    /// Its first lines (on each side), and its last.
    fn first(&self) -> (usize, usize) {
        match self {
            WhitespaceUnit::Pair(o, n) => (*o, *n),
            WhitespaceUnit::Rewrapped(o, n) => (o.start, n.start),
        }
    }

    fn last(&self) -> (usize, usize) {
        match self {
            WhitespaceUnit::Pair(o, n) => (*o, *n),
            WhitespaceUnit::Rewrapped(o, n) => (o.end - 1, n.end - 1),
        }
    }
}

/// A move's non-blank lines, removed (`was`) and added (`is`), aligned, if
/// only whitespace changed between them (see `WhitespaceUnit`): each line
/// paired with the line with its words (whitespace between them squeezed),
/// or, where they differ, the fewest lines on each side whose texts without
/// whitespace are the same, if there's more than one of them (one on each
/// side would be a change within a line, of its words' spacing, which isn't
/// only whitespace's).
fn align_whitespace_lines(was: &[&str], is: &[&str]) -> Option<Vec<WhitespaceUnit>> {
    let compact = |text: &str| -> String { text.chars().filter(|c| !c.is_whitespace()).collect() };
    let mut units = vec![];
    let (mut i, mut j) = (0, 0);
    while i < was.len() && j < is.len() {
        if was[i].split_whitespace().eq(is[j].split_whitespace()) {
            units.push(WhitespaceUnit::Pair(i, j));
            i += 1;
            j += 1;
            continue;
        }
        let (mut old, mut new) = (compact(was[i]), compact(is[j]));
        let (mut i_end, mut j_end) = (i + 1, j + 1);
        while old != new {
            if old.len() < new.len() {
                if !new.starts_with(&old) || i_end == was.len() {
                    return None;
                }
                old.push_str(&compact(was[i_end]));
                i_end += 1;
            } else {
                if !old.starts_with(&new) || j_end == is.len() {
                    return None;
                }
                new.push_str(&compact(is[j_end]));
                j_end += 1;
            }
        }
        if i_end - i == 1 && j_end - j == 1 {
            return None;
        }
        units.push(WhitespaceUnit::Rewrapped(i..i_end, j..j_end));
        (i, j) = (i_end, j_end);
    }
    (i == was.len() && j == is.len()).then_some(units)
}

/// A whitespace-only move's `lines` (a "Moved from" group's: its removed
/// lines then its added ones) summed up, if only whitespace changed between
/// them (asuth, 2026-12-12, of bug 1982404's 1,300 lines of mochitest.yml
/// moved and re-indented, shown again in full): the change most of their
/// indentations have, and excerpts of the lines whose changes aren't it, and
/// of those re-wrapped (asuth, 2026-12-14, of PR 1161's unindented Rust whose
/// rustfmt moved a word to the line before), with their context (all of
/// them, if there's no such change).
fn whitespace_move(lines: &[HunkLine]) -> Option<WhitespaceMove> {
    let non_blank = |kind: &str| -> Vec<usize> {
        (0..lines.len())
            .filter(|&i| lines[i].kind == kind && !lines[i].text.trim().is_empty())
            .collect()
    };
    let (was, is) = (non_blank("-"), non_blank("+"));
    let texts = |indexes: &[usize]| -> Vec<&str> {
        indexes.iter().map(|&i| lines[i].text.as_str()).collect()
    };
    let units = align_whitespace_lines(&texts(&was), &texts(&is))?;
    let count = |kind: &str| lines.iter().filter(|line| line.kind == kind).count();
    let blank = |kind: &str, n: usize| count(kind) - n;
    let blank = match (blank("-", was.len()), blank("+", is.len())) {
        (old, new) if new > old => format!(
            ", and {} blank line{} added",
            new - old,
            if new - old == 1 { "" } else { "s" }
        ),
        (old, new) if old > new => format!(
            ", and {} blank line{} removed",
            old - new,
            if old - new == 1 { "" } else { "s" }
        ),
        _ => String::new(),
    };
    // (Each pair's change; none for lines re-wrapped.)
    let changes: Vec<Option<IndentChange>> = units
        .iter()
        .map(|unit| match unit {
            WhitespaceUnit::Pair(o, n) => {
                Some(IndentChange::of(&lines[was[*o]].text, &lines[is[*n]].text))
            }
            WhitespaceUnit::Rewrapped(..) => None,
        })
        .collect();
    let mut counts: HashMap<&IndentChange, usize> = HashMap::new();
    for change in changes.iter().flatten() {
        *counts.entry(change).or_default() += 1;
    }
    // (The change of their indentation which most of them have, as lines
    // fit it, unless as many of them are unchanged: ex, not a line's 1 more
    // space among 12 unchanged lines, bug 1416384's
    // GetInnerWindowWithId's moved `MOZ_ASSERT` (#tr-ef9d3789fb92); asuth,
    // 2026-12-16: "I think there is literally only one change with an
    // indent of 1, and there are something like 13 lines that don't get
    // indented, so that seems wrong.")
    let fitting = |most: &IndentChange| {
        (0..units.len())
            .filter(|&k| match &changes[k] {
                Some(change) => most.fits(change, &lines[was[units[k].first().0]].text),
                None => false,
            })
            .count()
    };
    let same = counts.get(&IndentChange::Same).copied().unwrap_or(0);
    let most = counts
        .keys()
        .filter(|change| change.describe().is_some())
        .map(|&change| (fitting(change), format!("{:?}", change), change.clone()))
        .max_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)))
        .filter(|&(n, ..)| n > same)
        .map(|(.., change)| change);
    let diverging: Vec<usize> = (0..units.len())
        .filter(|&k| match (&changes[k], &most) {
            (None, _) => true,
            (Some(change), Some(most)) => !most.fits(change, &lines[was[units[k].first().0]].text),
            (Some(change), None) => *change != IndentChange::Same,
        })
        .collect();
    let rewrapped = changes.iter().filter(|change| change.is_none()).count();
    let others = diverging.len() - rewrapped;
    // (The others' one change, if most of them are unchanged.)
    let others_change = match &most {
        Some(_) => None,
        None => {
            let theirs: HashSet<&IndentChange> = changes
                .iter()
                .flatten()
                .filter(|&change| *change != IndentChange::Same)
                .collect();
            match (theirs.len(), others) {
                (1, 1) => theirs
                    .into_iter()
                    .next()
                    .unwrap()
                    .describe_lines("it", "its"),
                (1, _) => theirs
                    .into_iter()
                    .next()
                    .unwrap()
                    .describe_lines("them", "their"),
                _ => None,
            }
        }
    };
    // (Their windows of context, merged where they touch.)
    let mut windows: Vec<(usize, usize)> = vec![];
    for k in diverging {
        let (first, last) = (
            k.saturating_sub(WHITESPACE_EXCERPT_CONTEXT),
            (k + WHITESPACE_EXCERPT_CONTEXT).min(units.len() - 1),
        );
        match windows.last_mut() {
            Some((_, end)) if first <= *end + 1 => *end = last,
            _ => windows.push((first, last)),
        }
    }
    let mut excerpts = vec![];
    let mut next = 0;
    for &(first, last) in &windows {
        let ((old_first, new_first), (old_last, new_last)) =
            (units[first].first(), units[last].last());
        let mut excerpt: Vec<HunkLine> = lines[was[old_first]..=was[old_last]].to_vec();
        excerpt.extend_from_slice(&lines[is[new_first]..=is[new_last]]);
        excerpts.push((excerpt, first - next));
        next = last + 1;
    }
    Some(WhitespaceMove {
        change: most.as_ref().and_then(IndentChange::describe),
        lines: is.len(),
        others_change,
        blank,
        rewrapped,
        others,
        after: match windows.is_empty() {
            true => 0,
            false => units.len() - next,
        },
        excerpts,
    })
}

/// Where a hunk's removed lines moved to (see `add_moved_lines`), below it:
/// a line linking to each place's hunk (its lines there, and its
/// definition), beside the moved lines' bar's color, in each of the view's
/// modes (whose Now, without its removed lines, has only this of them).
fn moved_to_html(hunk: &ReviewHunk) -> String {
    if hunk.moved_to.is_empty() {
        return String::new();
    }
    let places: Vec<String> = hunk
        .moved_to
        .iter()
        .map(|to| {
            let lines = match to.first == to.last {
                true => format!("line {}", to.first),
                false => format!("lines {}&ndash;{}", to.first, to.last),
            };
            let def = to
                .def
                .as_deref()
                .map(|def| format!(" (in <code>{}</code>)", escape(def)))
                .unwrap_or_default();
            format!(
                r##"<a href="#{element}">{path} {lines}</a>{def}"##,
                element = escape(&to.element),
                path = escape(&to.path),
                lines = lines,
                def = def,
            )
        })
        .collect();
    format!(
        r#"<div class="tr-moved-to">Moved to {}.</div>"#,
        match places.len() {
            1 => places[0].clone(),
            n => format!("{} and {}", places[..n - 1].join(", "), places[n - 1]),
        }
    )
}

/// A count with its thousands separated (ex: "15,169").
fn thousands(n: u32) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// Items as a phrase: "a", "a and b", "a, b and c".
fn and_list(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [only] => only.clone(),
        [rest @ .., last] => format!("{} and {}", rest.join(", "), last),
    }
}

/// A removed file's summary, in its hunks' place (see `RemovedSummary`):
/// how many lines it had, linking it as it was (its patch's parent's, as its
/// hunks' "was lines" link it; see `hunk_lines_html`); the earlier patches
/// copying it, and how many of its lines their copies have; how many of its
/// lines its patch moved, to each file and to which places there; and its
/// other lines, which didn't go elsewhere, and where they were (see
/// `RemovedSummary::rest`), if the history says where its lines went.
fn removed_summary_html(
    tree: &str,
    stack: &str,
    patch: &ReviewPatch,
    file: &ReviewFile,
    summary: &RemovedSummary,
) -> String {
    let mut html = String::from(r#"<div class="tr-removed-summary">"#);
    let was = format!(
        "/{}/{}/source-parent/{}/{}",
        escape(tree),
        escape(stack),
        escape(&patch.rev),
        crate::url_encode_path::url_encode_path(&file.path)
    );
    html.push_str(&format!(
        r#"<p>It had {lines} lines, left out here: <a href="{was}">the file as it was</a> has them.</p>"#,
        lines = thousands(summary.lines),
        was = was,
    ));
    // (Each copy's share of its known lines, if the history says.)
    let share = |lines: u32| -> Option<String> {
        match (summary.known, lines) {
            (0, _) => None,
            (known, lines) if lines == known => Some("all of its lines".to_string()),
            (_, 0) => Some("none of its lines".to_string()),
            // (A few short, ex: a license header, which the history doesn't
            // follow from file to file.)
            (known, lines) if known - lines <= ALL_BUT_LINES && (known - lines) * 100 <= known => {
                Some(format!("all but {} of its lines", known - lines))
            }
            (known, lines) => Some(format!(
                "{} of its lines ({}%)",
                thousands(lines),
                u64::from(lines) * 100 / u64::from(known)
            )),
        }
    };
    let mut by_patch: BTreeMap<usize, Vec<&RemovedCopy>> = BTreeMap::new();
    for copy in &summary.copies {
        by_patch.entry(copy.patch).or_default().push(copy);
    }
    for (copier, copies) in by_patch {
        let link = |copy: &RemovedCopy| {
            format!(
                r#"<a href="/{tree}/rev/{rev}/{path}?stack={stack}">{text}</a>"#,
                tree = escape(tree),
                rev = escape(&patch.rev),
                path = crate::url_encode_path::url_encode_path(&copy.path),
                stack = escape(stack),
                text = escape(&copy.path),
            )
        };
        let shares: Vec<Option<String>> = copies.iter().map(|copy| share(copy.lines)).collect();
        let what = match shares.first() {
            Some(Some(first)) if shares.iter().all(|other| other.as_ref() == Some(first)) => {
                format!(
                    "{}, which {} {}",
                    and_list(&copies.iter().map(|copy| link(copy)).collect::<Vec<_>>()),
                    if copies.len() == 1 { "has" } else { "have" },
                    first
                )
            }
            _ => and_list(
                &copies
                    .iter()
                    .zip(&shares)
                    .map(|(copy, share)| match share {
                        Some(share) => format!("{} ({})", link(copy), share),
                        None => link(copy),
                    })
                    .collect::<Vec<_>>(),
            ),
        };
        html.push_str(&format!(
            r##"<p><a href="#tr-patch-{n}">Patch {n}</a> copied it to {what}.</p>"##,
            n = copier + 1,
            what = what,
        ));
    }
    if !summary.moves.is_empty() {
        let moved: u32 = summary.moves.iter().map(|to| to.lines).sum();
        let places: Vec<String> = summary
            .moves
            .iter()
            .map(|to| {
                let mut links: Vec<String> = to
                    .places
                    .iter()
                    .map(|place| {
                        format!(
                            r##"<a href="#{element}"{title}>{lines}</a>"##,
                            element = escape(&place.element),
                            title = place
                                .def
                                .as_deref()
                                .map(|def| format!(r#" title="In {}""#, escape(def)))
                                .unwrap_or_default(),
                            lines = match place.first == place.last {
                                true => format!("line {}", place.first),
                                false => format!("lines {}&ndash;{}", place.first, place.last),
                            },
                        )
                    })
                    .collect();
                if to.more > 0 {
                    links.push(format!(
                        "{} more {}",
                        to.more,
                        if to.more == 1 { "place" } else { "places" }
                    ));
                }
                format!(
                    "{} to {} ({})",
                    thousands(to.lines),
                    escape(&to.path),
                    and_list(&links)
                )
            })
            .collect();
        html.push_str(&format!(
            "<p>{} of its lines moved: {}.</p>",
            thousands(moved),
            and_list(&places)
        ));
    }
    // (Line ranges, as a link's fragment, which the file's page marks.)
    let fragment = |ranges: &[(u32, u32)]| -> String {
        ranges
            .iter()
            .map(|&(first, last)| match first == last {
                true => first.to_string(),
                false => format!("{}-{}", first, last),
            })
            .collect::<Vec<_>>()
            .join(",")
    };
    // (Line ranges, each a link to them in the file as it was, and those
    // past them, `beyond`, all in one.)
    let range_links = |ranges: &[(u32, u32)], more: usize, beyond: &[(u32, u32)]| -> String {
        let mut links: Vec<String> = ranges
            .iter()
            .map(|&(first, last)| {
                format!(
                    r#"<a href="{was}#{range}">{lines}</a>"#,
                    was = was,
                    range = match first == last {
                        true => first.to_string(),
                        false => format!("{}-{}", first, last),
                    },
                    lines = match first == last {
                        true => format!("line {}", first),
                        false => format!("lines {}&ndash;{}", first, last),
                    },
                )
            })
            .collect();
        if more > 0 {
            let text = format!(
                "{} more {}",
                more,
                if more == 1 { "place" } else { "places" }
            );
            links.push(match beyond.is_empty() {
                true => text,
                false => format!(r#"<a href="{}#{}">{}</a>"#, was, fragment(beyond), text),
            });
        }
        and_list(&links)
    };
    // (Its boilerplate which isn't elsewhere (which it is only in verbatim
    // copies; see `hyperblame::inference`'s `detach_foreign_boilerplate`),
    // said so where some of its lines are.)
    if summary.boilerplate_lines > 0 && summary.elsewhere > 0 {
        html.push_str(&format!(
            "<p>Its license header ({}) stays its own: the history only follows license headers and modelines from file to file into verbatim copies, as so many unrelated files share them.</p>",
            range_links(&summary.boilerplate, 0, &[])
        ));
    }
    if summary.known > 0 {
        let rest = summary.known - summary.elsewhere;
        if summary.elsewhere == 0 {
            html.push_str(match summary.copies.is_empty() {
                true => "<p>None of its lines moved to the patch's other files.</p>",
                false => "<p>Neither its copies nor the patch's other files have its lines.</p>",
            });
        } else if rest > 0 {
            // ("Its other N lines" links to them all, if there's more than
            // one range of them.)
            let all: Vec<(u32, u32)> = summary
                .rest
                .iter()
                .chain(&summary.rest_beyond)
                .copied()
                .collect();
            let other = format!(
                "other {} {}",
                thousands(rest),
                if rest == 1 { "line" } else { "lines" }
            );
            html.push_str(&format!(
                "<p>Its {} didn't go elsewhere: {}.</p>",
                match all.len() > 1 {
                    true => format!(r#"<a href="{}#{}">{}</a>"#, was, fragment(&all), other),
                    false => other,
                },
                range_links(&summary.rest, summary.rest_more, &summary.rest_beyond)
            ));
        }
        // (And its lines whose whereabouts the history doesn't know, so that
        // all of its lines are accounted for.)
        let (blank, untracked) = (summary.blank_lines, summary.untracked_lines);
        let example = summary
            .untracked_example
            .as_deref()
            .map(|text| format!(", ex: <code>{}</code>", escape(text)))
            .unwrap_or_default();
        let n = blank + untracked;
        let other = format!(
            "Its remaining {} {}",
            thousands(n),
            if n == 1 { "line" } else { "lines" }
        );
        let are = if n == 1 { "is" } else { "are" };
        let have = if n == 1 { "has" } else { "have" };
        match (blank, untracked) {
            (0, 0) => {}
            (_, 0) => html.push_str(&format!("<p>{} {} blank.</p>", other, are)),
            (0, _) => html.push_str(&format!(
                "<p>{} {} no tokens the history follows{}, so where they went isn't known.</p>",
                other,
                have,
                summary
                    .untracked_example
                    .as_deref()
                    .map(|text| format!(" (ex: <code>{}</code>)", escape(text)))
                    .unwrap_or_default()
            )),
            (blank, untracked) => html.push_str(&format!(
                "<p>{} are blank ({}) or have no tokens the history follows ({}{}), so where they went isn't known.</p>",
                other,
                thousands(blank),
                thousands(untracked),
                example
            )),
        }
    }
    html.push_str("</div>");
    html
}

/// A hunk's lines which later patches change (see `add_later_changes`),
/// again, as each later hunk changes them: its lines changing them, as the
/// file was before it and as it has it, each group headed by a link to the
/// later hunk, beside the later lines' bar's color, as `moved_html`'s are
/// beside the moved lines'; their rows' keys the later patch's (see
/// `side_html`), so that a line's are highlighted with its rows there.
/// Shown in each of the view's modes (whose Now has the later patch's
/// lines).
fn later_html(tree: &str, hunk: &ReviewHunk) -> String {
    if hunk.changed_later.is_empty() {
        return String::new();
    }
    let then_attrs = format!(
        r#"class="file then-code" role="table" data-sym-info="now" data-tree="{}" data-search="{}""#,
        escape(tree),
        escape(&crate::file_format::config::search_url(tree))
    );
    // (A later patch's link, with its label, its summary in full on hover;
    // see `patch_labels`.  A backout's says so, but if its label does.)
    let link_of = |group: &LaterGroup| {
        format!(
            r##"<a href="#{element}" title="{summary}">patch {n}</a>{label}{backout}"##,
            element = escape(&group.element),
            summary = escape(&group.summary),
            n = group.patch + 1,
            label = match group.label.is_empty() {
                true => String::new(),
                false => format!(
                    r#" <q class="tr-patch-label" title="{}">{}</q>"#,
                    escape(&group.summary),
                    escape(&group.label)
                ),
            },
            backout = if group.backout && !group.label.to_lowercase().starts_with("back") {
                " (a backout)"
            } else {
                ""
            },
        )
    };
    let lines_of = |group: &LaterGroup| match group.first == group.last {
        true => format!("line {}", group.first),
        false => format!("lines {}&ndash;{}", group.first, group.last),
    };
    let mut html = String::from(r#"<div class="tr-later-groups">"#);
    for group in &hunk.changed_later {
        let then_key = side_key(group.patch, true, &group.then_path);
        let now_key = side_key(group.patch, false, &group.path);
        // (The later changes of the hunk's lines it shows, which their rows
        // name, so that a row's group is shown with it; see try-review.js's
        // `addLineHover`.)
        let indices = group
            .indices
            .iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join(" ");
        let lines = lines_of(group);
        let patch_link = link_of(group);
        // (Its patch, for its rows' notes, ex: where that patch moves them;
        // see try-review.js's `addLineNotes`.)
        let patch_attrs = format!(
            r#" data-patch="{}"{}"#,
            group.patch + 1,
            if group.backout { " data-backout" } else { "" }
        );
        // (A removal of the lines as the hunk shows them, all of them as its
        // patch has them until then, says so, rather than showing them
        // again; see `LaterGroup::intact`.)
        if group.removed && group.intact {
            html.push_str(&format!(
                r#"<div class="tr-later-group tr-later-removed" data-later="{indices}"{patch_attrs}><div class="tr-later-head">Removed in {patch_link} as shown above ({lines} here).</div></div>"#,
                patch_attrs = patch_attrs,
                indices = indices,
                patch_link = patch_link,
                lines = lines,
            ));
            continue;
        }
        // (A removal shown again, rather than "as shown above", says why:
        // the earlier patches which changed the hunk's other lines first,
        // linked to their hunks, so that what it removes isn't the lines as
        // the hunk shows them (asuth, 2026-12-15: "it would be good to say why
        // we are showing a hunk ... "shown because context was modified in
        // patch N""); or that where some of them went before it isn't known.
        // See `LaterGroup::intact`.)
        let why = match group.removed {
            true => {
                let earlier: Vec<&LaterGroup> = hunk
                    .changed_later
                    .iter()
                    .filter(|other| other.patch < group.patch)
                    .collect();
                if earlier.is_empty() {
                    ", shown because where some of this hunk's lines went before it isn't known"
                        .to_string()
                } else {
                    let mut patches: Vec<String> = vec![];
                    for other in &earlier {
                        let link = link_of(other);
                        if !patches.contains(&link) {
                            patches.push(link);
                        }
                    }
                    let ranges: Vec<String> = earlier.iter().map(|other| lines_of(other)).collect();
                    format!(
                        ", shown because {} {} this hunk's other lines first ({} here)",
                        and_list(&patches),
                        if earlier.iter().all(|other| other.removed) {
                            "removed"
                        } else {
                            "changed"
                        },
                        and_list(&ranges)
                    )
                }
            }
            false => String::new(),
        };
        let head = match group.removed {
            true => format!(
                "Removed in {}, {} here{}{}:",
                patch_link,
                lines,
                why,
                match group.lines.iter().any(|line| line.changed_since) {
                    true => ", among lines changed since this patch (tinted)",
                    false => "",
                }
            ),
            false => format!("Changed in {}, {} here:", patch_link, lines),
        };
        html.push_str(&format!(
            r##"<div class="tr-later-group{class}" data-later="{indices}"{patch_attrs}><div class="tr-later-head">{head}</div><div class="then-now"><div {then_attrs}>{then}</div><div class="file now-code" role="table" data-sym-info="patched">{now}</div></div></div>"##,
            class = if group.removed { " tr-later-removed" } else { "" },
            indices = indices,
            patch_attrs = patch_attrs,
            head = head,
            then_attrs = then_attrs,
            then = side_html(&group.lines, true, &then_key, &now_key),
            now = side_html(&group.lines, false, &now_key, &then_key),
        ));
    }
    html.push_str("</div>");
    html
}

/// A heading's lead-in for a hunk only removing lines (whose lines are then
/// "was lines a–b", which read as the end of the heading before it, ex: bug
/// 1416384's patch 3's nsGlobalWindowInner.h's DialogValueHolder, whose
/// removed constructor's heading, "method DialogValueHolder removed was lines
/// 218–220", came just before its class's other removed lines'): "Removed
/// from" its definition (by its name, its pretty name its title), or
/// "Removed".  (A hunk folded onto its definition's heading has that heading,
/// with its status, before its lines.)
fn removed_lead(file: &ReviewFile, hunk: &ReviewHunk) -> String {
    if hunk.lines.is_empty() || hunk.lines.iter().any(|line| line.new.is_some()) {
        return String::new();
    }
    match hunk
        .def
        .as_deref()
        .and_then(|id| file.defs.iter().find(|def| def.id == id))
    {
        Some(def) => format!(
            r#"<span class="tr-hunk-lead">Removed from <code title="{}">{}</code>:</span> "#,
            escape(&def.pretty),
            escape(&def.name)
        ),
        None => r#"<span class="tr-hunk-lead">Removed:</span> "#.to_string(),
    }
}

/// A hunk's card: its heading (its lines, then its strip), and its code; or,
/// `folded` onto its definition's heading (its only hunk there), its code.
fn hunk_html(
    tree: &str,
    rev: &str,
    stack: &str,
    patch: usize,
    file: &ReviewFile,
    hunk: &ReviewHunk,
    folded: bool,
) -> String {
    hunk_html_in(tree, rev, stack, patch, file, hunk, folded, None)
}

/// `hunk_html`'s, of a hunk directly in the definition `still_in` (a class)
/// after some of its members' hunks, whose heading says it's still in it
/// (ex: bug 1410346's U2FTransaction's closing brace's, after NextId's).
#[allow(clippy::too_many_arguments)]
fn hunk_html_in(
    tree: &str,
    rev: &str,
    stack: &str,
    patch: usize,
    file: &ReviewFile,
    hunk: &ReviewHunk,
    folded: bool,
    still_in: Option<&ReviewDef>,
) -> String {
    let element = element_id(&hunk.id, hunk.section);
    let still = still_in.map_or(String::new(), |def| {
        format!(
            r#" <span class="tr-hunk-still">still in <span class="tr-def-kind">{}</span> <code title="{}">{}</code></span>"#,
            escape(&def.kind),
            escape(&def.pretty),
            escape(&def.name)
        )
    });
    let head = match folded {
        true => String::new(),
        false => format!(
            r#"<div class="tr-hunk-head">{}{}{}{} {}</div>"#,
            anchor_html(&element, "hunk"),
            removed_lead(file, hunk),
            hunk_lines_html(tree, rev, stack, file, hunk),
            still,
            strip_slot(&hunk.id)
        ),
    };
    // (Its facets' values, for facets.js: its Rename-only hunks facet's, if
    // any, else none, as it's an item in its file's either way, which is
    // hidden if all of its hunks are; see `view_facets`.)
    let mut renames: Vec<String> = vec![];
    for path in rename_facet_paths(hunk) {
        for (value, _) in path {
            if !renames.contains(&value) {
                renames.push(value);
            }
        }
    }
    let facets = match renames.is_empty() {
        true => json!({}),
        false => json!({ "rename": renames }),
    };
    format!(
        r#"<div class="tr-hunk{folded}" data-part="{id}" id="{element}" data-facets="{facets}"{reordered}>{head}{code}{moved}{later}</div>"#,
        folded = if folded { " tr-hunk-folded" } else { "" },
        reordered = match hunk_only_reorders(file, hunk) {
            true => " data-reordered",
            false => "",
        },
        id = escape(&hunk.id),
        element = element,
        facets = escape(&facets.to_string()),
        head = head,
        code = hunk_code_html(tree, rev, stack, patch, file, hunk),
        moved = moved_html(tree, stack, patch, file, hunk) + &moved_to_html(hunk),
        later = later_html(tree, hunk),
    )
}

/// A file's hunks of a section, under their definitions, in the file's
/// order.
/// A file's status in its heading: new, removed, renamed (or swapped, with a
/// file renamed from it in the patch), copied, or binary.
fn file_status_html(patch: &ReviewPatch, file: &ReviewFile) -> String {
    let old_path = file.old_path.as_deref().unwrap_or("");
    let swapped = file.status == "renamed"
        && patch.files.iter().any(|other| {
            other.path == old_path
                && other.status == "renamed"
                && other.old_path.as_deref() == Some(file.path.as_str())
        });
    // (How alike a rename's file is to another, ex: the file it's renamed
    // from, or one of its name the patch removes; see `RenameRivals`.)
    let lines = |n: usize| {
        format!(
            "{} line{}",
            thousands(n as u32),
            if n == 1 { "" } else { "s" }
        )
    };
    let likeness = |rival: &Rival| match rival.alike >= 1.0 {
        true => "identical".to_string(),
        false => format!("{}% alike", (rival.alike * 100.0).floor() as u32),
    };
    let rivals = match (&file.rivals, &file.rival_of) {
        (Some(rivals), _) => format!(
            r#" <span class="tr-file-rivals">({}, {}; the patch also removes {})</span>"#,
            lines(rivals.lines),
            match rivals.from.alike >= 1.0 {
                true => "identical to it".to_string(),
                false => format!(
                    "{} its {}",
                    likeness(&rivals.from),
                    lines(rivals.from.lines)
                ),
            },
            and_list(
                &rivals
                    .removed
                    .iter()
                    .map(|rival| format!(
                        "<code>{}</code>: {}, {}",
                        escape(&rival.path),
                        lines(rival.lines),
                        likeness(rival)
                    ))
                    .collect::<Vec<_>>()
            )
        ),
        (None, Some((renamed, rival))) => format!(
            r#" <span class="tr-file-rivals">({}; the patch renames another file to <code>{}</code> instead, {} this one)</span>"#,
            lines(rival.lines),
            escape(renamed),
            match rival.alike >= 1.0 {
                true => "identical to".to_string(),
                false => format!("{} to", likeness(rival)),
            }
        ),
        _ => String::new(),
    };
    match file.status.as_str() {
        "added" => r#" <span class="tr-file-status tr-file-added">new file</span>"#.to_string(),
        "removed" => format!(
            r#" <span class="tr-file-status tr-file-removed">removed</span>{}"#,
            rivals
        ),
        "renamed" if !rivals.is_empty() => format!(
            r#" <span class="tr-file-status">renamed from {}</span>{}"#,
            escape(old_path),
            rivals
        ),
        "renamed" if swapped => format!(
            r#" <span class="tr-file-status">swapped with {}</span>"#,
            escape(old_path)
        ),
        "renamed" => format!(
            r#" <span class="tr-file-status">renamed from {}</span>"#,
            escape(old_path)
        ),
        "copied" => format!(
            r#" <span class="tr-file-status">copied from {}</span>"#,
            escape(old_path)
        ),
        "binary" => r#" <span class="tr-file-status">binary</span>"#.to_string(),
        _ => String::new(),
    }
}

fn file_html(
    tree: &str,
    view: &ReviewView,
    patch_index: usize,
    patch: &ReviewPatch,
    file: &ReviewFile,
    section: Section,
) -> String {
    let stack = review_stack_path(&view.push);
    let hunks: Vec<&ReviewHunk> = file
        .hunks
        .iter()
        .filter(|h| h.section == section && !h.folded_into_move)
        .collect();
    // (The definitions of the section's hunks, and their ancestors.)
    let by_id: BTreeMap<&str, &ReviewDef> = file.defs.iter().map(|d| (d.id.as_str(), d)).collect();
    let mut wanted: BTreeSet<&str> = BTreeSet::new();
    for hunk in &hunks {
        let mut id = hunk.def.as_deref();
        while let Some(def) = id.and_then(|id| by_id.get(id)) {
            wanted.insert(def.id.as_str());
            id = def.parent.as_deref();
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn children_html(
        tree: &str,
        rev: &str,
        stack: &str,
        patch_index: usize,
        file: &ReviewFile,
        parent: Option<&str>,
        hunks: &[&ReviewHunk],
        wanted: &BTreeSet<&str>,
    ) -> String {
        let mut html = String::new();
        // (The hunks directly in it, then its definitions, each in the file's
        // order; hunks and definitions interleave by their first lines.  A
        // hunk after a definition in it says it's still in it.)
        enum Item<'a> {
            Hunk(&'a ReviewHunk),
            Def(String),
        }
        let mut items: Vec<(u32, Item)> = vec![];
        for hunk in hunks.iter().filter(|h| h.def.as_deref() == parent) {
            let first = hunk.position().unwrap_or(0);
            items.push((first, Item::Hunk(hunk)));
        }
        for (order, def) in file
            .defs
            .iter()
            .enumerate()
            .filter(|(_, d)| d.parent.as_deref() == parent && wanted.contains(d.id.as_str()))
        {
            let first = hunks
                .iter()
                .filter(|h| {
                    let mut id = h.def.as_deref();
                    while let Some(current) = id {
                        if current == def.id {
                            return true;
                        }
                        id = file
                            .defs
                            .iter()
                            .find(|d| d.id == current)
                            .and_then(|d| d.parent.as_deref());
                    }
                    false
                })
                .filter_map(|h| h.position())
                .min()
                .unwrap_or(order as u32);
            let status = match def.status.as_str() {
                "added" => r#" <span class="tr-def-status tr-def-added">added</span>"#,
                "removed" => r#" <span class="tr-def-status tr-def-removed">removed</span>"#,
                "renamed" => r#" <span class="tr-def-status">renamed</span>"#,
                "moved" => r#" <span class="tr-def-status">moved</span>"#,
                _ => "",
            };
            // (And the removed definitions it took the place of; see
            // `merge_replacements`.)
            let replaces = match def.replaces.is_empty() {
                true => String::new(),
                false => format!(
                    r#" <span class="tr-def-replaces">replacing {}</span>"#,
                    def.replaces
                        .iter()
                        .map(|(name, pretty)| format!(
                            r#"<code title="{}">{}</code>"#,
                            escape(pretty),
                            escape(name)
                        ))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            };
            let status = format!("{}{}", status, replaces);
            // (Its only hunk, if it has no definitions of its own here, is
            // folded onto its heading: its lines there, then the code.)
            let own: Vec<&&ReviewHunk> = hunks
                .iter()
                .filter(|h| h.def.as_deref() == Some(def.id.as_str()))
                .collect();
            let nested = file.defs.iter().any(|d| {
                d.parent.as_deref() == Some(def.id.as_str()) && wanted.contains(d.id.as_str())
            });
            let (lines, children) = match (own.as_slice(), nested) {
                ([only], false) => (
                    format!(" {}", hunk_lines_html(tree, rev, stack, file, only)),
                    hunk_html(tree, rev, stack, patch_index, file, only, true),
                ),
                _ => (
                    String::new(),
                    children_html(
                        tree,
                        rev,
                        stack,
                        patch_index,
                        file,
                        Some(&def.id),
                        hunks,
                        wanted,
                    ),
                ),
            };
            let section = hunks.first().map_or(Section::Uses, |h| h.section);
            items.push((
                first,
                Item::Def(format!(
                    r#"<div class="tr-def tr-def-{level}" data-part="{id}" id="{element}"><div class="tr-def-head">{anchor}<span class="tr-def-kind">{kind}</span> <code class="tr-def-name" title="{pretty}">{name}</code>{decl}{status}{lines} {strip}</div>{children}</div>"#,
                    level = escape(&def.level),
                    id = escape(&def.id),
                    element = element_id(&def.id, section),
                    // (A folded hunk's too, whose heading this is.)
                    anchor = anchor_html(&element_id(&def.id, section), "definition"),
                    strip = strip_slot(&def.id),
                    kind = escape(&def.kind),
                    pretty = escape(&def.pretty),
                    name = escape(&def.name),
                    decl = if def.decl {
                        r#" <span class="tr-def-decl">declaration</span>"#
                    } else {
                        ""
                    },
                    status = status,
                    lines = lines,
                    children = children,
                )),
            ));
        }
        items.sort_by_key(|(first, _)| *first);
        let parent_def = parent.and_then(|id| file.defs.iter().find(|def| def.id == id));
        let mut after_member = false;
        for (_, item) in items {
            match item {
                Item::Def(def) => {
                    after_member = true;
                    html.push_str(&def);
                }
                Item::Hunk(hunk) => html.push_str(&hunk_html_in(
                    tree,
                    rev,
                    stack,
                    patch_index,
                    file,
                    hunk,
                    false,
                    parent_def.filter(|_| after_member),
                )),
            }
        }
        html
    }
    let facets: BTreeMap<&str, Vec<String>> = file_facet_values(patch_index, file, section)
        .into_iter()
        .map(|(key, path)| {
            (
                key,
                path.into_iter().map(|(value, _)| value).collect::<Vec<_>>(),
            )
        })
        .collect();
    let status = file_status_html(patch, file);
    format!(
        r#"<section class="tr-file" data-part="{id}" id="{element}" data-path="{path}" data-facets="{facets}" data-hide-empty><h5 class="tr-file-head">{anchor}<a href="/{tree}/rev/{rev}/{link}?stack={stack}">{path}</a>{status} {strip}</h5>{renames}{children}{truncated}</section>"#,
        id = escape(&file.id),
        element = element_id(&file.id, section),
        anchor = anchor_html(&element_id(&file.id, section), "file's changes"),
        path = escape(&file.path),
        facets = escape(&serde_json::to_string(&facets).unwrap_or_default()),
        strip = strip_slot(&file.id),
        tree = escape(tree),
        // (The file in the push's stack rebased onto the indexed revision, if
        // it has its semantic analysis, but a removed one; else in the
        // commit.)
        rev = escape(match (&view.semantic_head, file.status.as_str()) {
            (Some(head), status) if status != "removed" => head,
            _ => &patch.rev,
        }),
        link = crate::url_encode_path::url_encode_path(&file.path),
        stack = escape(&stack),
        status = status,
        renames = match &file.removed {
            Some(_) => String::new(),
            None => {
                // (Its outline's reorder summary once, in its first section.)
                let reorders = match file.sections().into_iter().next() == Some(section) {
                    true => reorder_html(file),
                    false => String::new(),
                };
                reorders + &renames_file_html(patch, file, &hunks)
            }
        },
        // (Its hunks' lines link to the commit whose code they are, by the
        // push's own commit, which stays the same as new indexes rebase it
        // again; see the web-server's `/try/.../source/` route.)
        children = match &file.removed {
            Some(summary) => removed_summary_html(tree, &stack, patch, file, summary),
            None => children_html(
                tree,
                &patch.rev,
                &stack,
                patch_index,
                file,
                None,
                &hunks,
                &wanted,
            ),
        },
        truncated = if file.truncated {
            r#"<p class="tr-note">Its other changes are left out here (it has too many lines of them).</p>"#
        } else {
            ""
        },
    )
}

/// A patch's section: its heading, then its sections' files.
/// A patch's renames (see `TokenEvolution`), below its message: each name it
/// renamed (in how many symbols), with the instances of the old name it
/// changed, those its stack's other patches changed (linked to them), and
/// those the tree has now, linked to the old name's token history (see
/// `token_history`); and the files it renamed.
fn evolutions_html(tree: &str, view: &ReviewView, i: usize) -> String {
    let patch = &view.patches[i];
    let renames_only = renames_only_html(view, i);
    if patch.evolutions.is_empty() {
        return match renames_only.is_empty() {
            true => String::new(),
            false => format!(
                r#"<div class="tr-patch-evolutions"><span class="tr-evolutions-head">Renames</span>{}</div>"#,
                renames_only
            ),
        };
    }
    // (The stack's commits, whose files its renames' leftovers are looked
    // for in first; see `leftovers_html`.)
    let stack_revs: String = view
        .patches
        .iter()
        .map(|patch| patch.shown.as_deref().unwrap_or(&patch.rev))
        .collect::<Vec<_>>()
        .join(",");
    let plural = |n: u32| if n == 1 { "" } else { "s" };
    let mut items = vec![];
    let mut listed: BTreeSet<&str> = BTreeSet::new();
    for evolution in &patch.evolutions {
        let (from, to) = (escape(&evolution.from), escape(&evolution.to));
        if evolution.file {
            items.push(format!(
                r#"<li>Renamed <code>{}</code> to <code>{}</code></li>"#,
                from, to
            ));
            continue;
        }
        // (A name renamed to several, ex: a class split in two, once, with
        // its new names: its counts are its own.)
        if !listed.insert(evolution.from.as_str()) {
            continue;
        }
        let targets: Vec<String> = patch
            .evolutions
            .iter()
            .filter(|other| !other.file && other.from == evolution.from)
            .map(|other| match other.symbols {
                n if n > 1 => format!(
                    "<code>{}</code> in {} symbols",
                    escape(&other.to),
                    thousands(n)
                ),
                _ => format!("<code>{}</code>", escape(&other.to)),
            })
            .collect();
        let targets = match targets.split_last() {
            Some((last, [])) => last.clone(),
            Some((last, rest)) => format!("{} and {}", rest.join(", "), last),
            None => String::new(),
        };
        let mut item = format!("Renamed <code>{}</code> to {}", from, targets);
        let mut facts = vec![];
        if let Some(changed) = evolution.changed {
            facts.push(format!(
                "{} instance{} of <code>{}</code> here",
                thousands(changed),
                plural(changed),
                from
            ));
        }
        // (The stack's other patches' changes of the same name.)
        let others: Vec<(usize, u32)> = view
            .patches
            .iter()
            .enumerate()
            .filter(|(j, _)| *j != i)
            .filter_map(|(j, other)| {
                other
                    .evolutions
                    .iter()
                    .find(|e| !e.file && e.from == evolution.from)
                    .and_then(|e| e.changed)
                    .map(|changed| (j, changed))
            })
            .collect();
        if !others.is_empty() {
            let total: u32 = others.iter().map(|(_, changed)| changed).sum();
            let links: Vec<String> = others
                .iter()
                .map(|(j, _)| format!(r##"<a href="#tr-patch-{n}">patch {n}</a>"##, n = j + 1))
                .collect();
            facts.push(format!("{} more in {}", thousands(total), links.join(", ")));
        }
        // (What was left: right after the patch, after its stack's last
        // patch, and now, linked to the name's token history; the same count
        // once.)
        let count = |n: i64| match n {
            n if n <= 0 => "none".to_string(),
            n => thousands(n.min(u32::MAX as i64) as u32),
        };
        let last = view.patches.len() - 1;
        let after = evolution.after.as_ref();
        let after_stack = evolution.after_stack.as_ref().filter(|_| i < last);
        let mut left = vec![];
        if let Some(after) = after {
            left.push(format!("{} left after this patch", count(after.count)));
        }
        if let Some(after_stack) = after_stack
            && Some(after_stack.count) != after.map(|after| after.count)
        {
            left.push(format!("{} after its stack", count(after_stack.count)));
        }
        let latest = after_stack.or(after).map(|leftovers| leftovers.count);
        let history_link = |text: String| {
            format!(
                r#"<a href="/{}/query/default?q={}">{}</a>"#,
                escape(tree),
                urlencoding::encode(&format!("token-history:{}", evolution.from)),
                text
            )
        };
        // (A common name's instances are mostly other things', so what's
        // left of it isn't this rename's.)
        let most = [
            after.map(|l| l.count),
            after_stack.map(|l| l.count),
            evolution.now,
        ]
        .into_iter()
        .flatten()
        .max();
        if let Some(most) = most.filter(|&most| most > COMMON_NAME_INSTANCES) {
            facts.push(history_link(format!(
                "a common name, with {} instances in the tree",
                count(most)
            )));
            item.push_str(&format!(" ({})", facts.join("; ")));
            items.push(format!("<li>{}</li>", item));
            continue;
        }
        match evolution.now {
            Some(now) if left.is_empty() => {
                facts.push(history_link(format!("{} left in the tree now", count(now))))
            }
            Some(now) if latest == Some(now) => facts.push(format!(
                "{} ({})",
                left.join(", "),
                history_link("as now".to_string())
            )),
            Some(now) => facts.push(format!(
                "{}, {}",
                left.join(", "),
                history_link(format!("{} in the tree now", count(now)))
            )),
            None if !left.is_empty() => facts.push(left.join(", ")),
            None => {}
        }
        if !facts.is_empty() {
            item.push_str(&format!(" ({})", facts.join("; ")));
        }
        // (Where they're left: after the stack, first in all of its files
        // (the last patch's, after itself), if any are, else after the patch,
        // ex: where it left some which a later patch renamed.)
        let shown = |patch: &ReviewPatch| patch.shown.clone().unwrap_or_else(|| patch.rev.clone());
        let places = match evolution.after_stack.as_ref() {
            Some(leftovers) if leftovers.count > 0 => Some((
                leftovers,
                if i < last {
                    "after its stack"
                } else {
                    "after this patch"
                },
                &view.patches[last].rev,
                shown(&view.patches[last]),
            )),
            _ => after.map(|leftovers| (leftovers, "after this patch", &patch.rev, shown(patch))),
        };
        if let Some((leftovers, when, rev, at)) = places {
            let renamed_in = shown(patch);
            item.push_str(&leftovers_html(
                tree,
                &view.push,
                rev,
                when,
                match view.patches.len() {
                    1 => "the patch",
                    _ => "the stack",
                },
                leftovers,
                Some(&LeftoversFind {
                    name: &evolution.from,
                    renamed_in: &renamed_in,
                    at: &at,
                    stack: &stack_revs,
                }),
            ));
        }
        items.push(format!("<li>{}</li>", item));
    }
    format!(
        r#"<div class="tr-patch-evolutions"><span class="tr-evolutions-head">Renames</span><ul>{}</ul>{}</div>"#,
        items.join(""),
        renames_only
    )
}

/// A patch's rename-only hunks (see `hunk_renames`; its shown files'), by
/// rename, most first: how many, and their files' paths; and how many hunks
/// its shown files have.
fn patch_rename_hunks(patch: &ReviewPatch) -> (Vec<(&NameRename, usize, BTreeSet<&str>)>, usize) {
    let mut by: BTreeMap<&NameRename, (usize, BTreeSet<&str>)> = BTreeMap::new();
    let mut hunks = 0;
    for file in patch.files.iter().filter(|file| !file.summarized()) {
        for hunk in &file.hunks {
            hunks += 1;
            for rename in &hunk.renames_only {
                let entry = by.entry(rename).or_default();
                entry.0 += 1;
                entry.1.insert(file.path.as_str());
            }
        }
    }
    let mut by: Vec<(&NameRename, usize, BTreeSet<&str>)> = by
        .into_iter()
        .map(|(rename, (n, files))| (rename, n, files))
        .collect();
    by.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    (by, hunks)
}

/// How many of some hunks only rename (`only` of `all`, `place`, ex: "
/// here"): "Its hunk here only renames", "All 3 of its hunks here only
/// rename", or "2 of its 3 hunks here only rename".
fn how_many_hunks_rename(only: usize, all: usize, place: &str) -> String {
    match (only, all) {
        (1, 1) => format!("Its hunk{} only renames", place),
        (only, all) if only == all => {
            format!(
                "All {} of its hunks{} only rename",
                thousands(all as u32),
                place
            )
        }
        (1, all) => format!(
            "1 of its {} hunks{} only renames",
            thousands(all as u32),
            place
        ),
        (only, all) => format!(
            "{} of its {} hunks{} only rename",
            thousands(only as u32),
            thousands(all as u32),
            place
        ),
    }
}

/// The Rename-only hunks facet's value of a rename (see `rename_facet_paths`).
fn rename_facet_value(rename: &NameRename) -> String {
    format!(
        "{}/{}>{}",
        if rename.scope { "scope" } else { "name" },
        rename.from,
        rename.to
    )
}

/// What a name's counts in some files (see `NameCounts`) other than its
/// code's are: ex: "2 in comments and 1 in a string".
fn other_counts_text(comment: u32, string: u32, text: u32) -> String {
    let mut parts = vec![];
    if comment > 0 {
        parts.push(format!(
            "{} in {}",
            thousands(comment),
            if comment == 1 {
                "a comment"
            } else {
                "comments"
            }
        ));
    }
    if string > 0 {
        parts.push(format!(
            "{} in {}",
            thousands(string),
            if string == 1 { "a string" } else { "strings" }
        ));
    }
    if text > 0 {
        parts.push(format!("{} in plain text", thousands(text)));
    }
    and_list(&parts)
}

/// A patch's rename-only hunks (see `hunk_renames`), below its renames: how
/// many of its hunks only rename, in how many files, by rename (and whether
/// it's a class's or namespace's), with a button hiding them (their Rename-
/// only hunks facet's values; see try-review.js), and, for each renamed
/// name, whether those files have any of it left in their code right after
/// the patch, by their exact counts (see `NameCounts`).  (asuth, 2026-12-15:
/// "if we can make it clear in the prose in the main body area that there
/// were none left used as class tokens in the file, I think that would
/// really help".)  The facet's values are the stack's, so that the button
/// hides other patches' hunks only making those renames too, which it says
/// (ex: trydelta's 0ddba11c0ffe's second patch, renaming its first patch's
/// rename's leftover in a comment).
fn renames_only_html(view: &ReviewView, i: usize) -> String {
    let patch = &view.patches[i];
    let (by, hunks) = patch_rename_hunks(patch);
    if by.is_empty() {
        return String::new();
    }
    let only: usize = patch
        .files
        .iter()
        .filter(|file| !file.summarized())
        .flat_map(|file| &file.hunks)
        .filter(|hunk| !hunk.renames_only.is_empty())
        .count();
    let files: BTreeSet<&str> = by
        .iter()
        .flat_map(|(_, _, files)| files.iter().copied())
        .collect();
    // (Each rename, and in how many of the hunks, with their units; asuth,
    // 2026-12-16: "there should be units making it clear what's going on".)
    let renames: Vec<String> = by
        .iter()
        .map(|(rename, n, _)| {
            format!(
                "<code>{}</code> to <code>{}</code>{}{}",
                escape(&rename.from),
                escape(&rename.to),
                if rename.scope {
                    " (a class or namespace)"
                } else {
                    ""
                },
                // (One rename is all of them's.)
                match (*n, by.len()) {
                    (_, 1) => String::new(),
                    (1, _) => " in 1 of them".to_string(),
                    (n, _) => format!(" in {} of them", thousands(n as u32)),
                }
            )
        })
        .collect();
    let plural = |n: usize, one: &str, many: &str| match n {
        1 => format!("1 {}", one),
        n => format!("{} {}", thousands(n as u32), many),
    };
    let mut html = format!(
        "{} (whitespace aside), in {}: {}.",
        how_many_hunks_rename(only, hunks, ""),
        plural(files.len(), "file", "files"),
        and_list(&renames)
    );
    // (What their files have left of each old name.)
    let froms: BTreeSet<&str> = by
        .iter()
        .map(|(rename, _, _)| rename.from.as_str())
        .collect();
    for from in froms {
        let in_files: BTreeSet<&str> = by
            .iter()
            .filter(|(rename, _, _)| rename.from == from)
            .flat_map(|(_, _, files)| files.iter().copied())
            .collect();
        let counts: Vec<&NameCounts> = patch
            .name_counts
            .iter()
            .filter(|counts| counts.name == from && in_files.contains(counts.path.as_str()))
            .collect();
        if counts.is_empty() {
            continue;
        }
        let them = match in_files.len() {
            1 => "its file",
            _ => "their files",
        };
        let uncounted = in_files.len() - counts.len();
        let uncounted = match uncounted {
            0 => String::new(),
            n => format!(" ({} not counted)", plural(n, "file", "files")),
        };
        let code: Vec<&&NameCounts> = counts.iter().filter(|counts| counts.code > 0).collect();
        let others = other_counts_text(
            counts.iter().map(|c| c.comment).sum(),
            counts.iter().map(|c| c.string).sum(),
            counts.iter().map(|c| c.text).sum(),
        );
        match code.is_empty() {
            true => html.push_str(&format!(
                " None of <code>{}</code> is left in the code of {} right after this patch{}{}.",
                escape(from),
                them,
                match others.is_empty() {
                    true => String::new(),
                    false => format!(" ({})", others),
                },
                uncounted
            )),
            false => html.push_str(&format!(
                " <code>{}</code> is left in the code of {}{}.",
                escape(from),
                and_list(
                    &code
                        .iter()
                        .map(|counts| format!(
                            "<code>{}</code> ({})",
                            escape(counts.path.rsplit('/').next().unwrap_or(&counts.path)),
                            thousands(counts.code)
                        ))
                        .collect::<Vec<_>>()
                ),
                uncounted
            )),
        }
    }
    let values: Vec<String> = by
        .iter()
        .map(|(rename, _, _)| rename_facet_value(rename))
        .collect();
    // (The other patches' hunks only making these renames, which it hides
    // too: those all of whose renames are these.)
    let these: BTreeSet<&NameRename> = by.iter().map(|(rename, _, _)| *rename).collect();
    let others: Vec<(usize, usize)> = view
        .patches
        .iter()
        .enumerate()
        .filter(|(j, _)| *j != i)
        .map(|(j, other)| {
            let n = other
                .files
                .iter()
                .filter(|file| !file.summarized())
                .flat_map(|file| &file.hunks)
                .filter(|hunk| {
                    !hunk.renames_only.is_empty()
                        && hunk
                            .renames_only
                            .iter()
                            .all(|rename| these.contains(rename))
                })
                .count();
            (j, n)
        })
        .filter(|(_, n)| *n > 0)
        .collect();
    // (What it hides, with units: these hunks, and the others' like them.)
    let hunks_text = |n: usize| match n {
        1 => "1 more hunk".to_string(),
        n => format!("{} more hunks", thousands(n as u32)),
    };
    let also = match others.as_slice() {
        [] => String::new(),
        [(j, n)] => format!(" (and {} in patch {})", hunks_text(*n), j + 1),
        _ => format!(
            " (and {}: {})",
            hunks_text(others.iter().map(|(_, n)| *n).sum()),
            and_list(
                &others
                    .iter()
                    .map(|(j, n)| format!("{} in patch {}", thousands(*n as u32), j + 1))
                    .collect::<Vec<_>>()
            )
        ),
    };
    let these = match only {
        1 => "this hunk".to_string(),
        n => format!("these {} hunks", thousands(n as u32)),
    };
    format!(
        r#"<p class="tr-renames-only">{html} <button type="button" class="tr-renames-toggle" data-renames="{values}" data-hide="Hide {these}{also}" data-show="Show {these}{also}" hidden>Hide {these}{also}</button></p>"#,
        html = html,
        values = escape(&serde_json::to_string(&values).unwrap_or_default()),
        these = these,
        also = escape(&also)
    )
}

/// A file's rename-only hunks (see `hunk_renames`) of a section, under its
/// heading: how many of its hunks there only rename, and whether it has any
/// of each old name left in its code right after the patch, by its exact
/// counts (see `NameCounts`).
fn renames_file_html(patch: &ReviewPatch, file: &ReviewFile, hunks: &[&ReviewHunk]) -> String {
    let only: Vec<&&ReviewHunk> = hunks
        .iter()
        .filter(|hunk| !hunk.renames_only.is_empty())
        .collect();
    if only.is_empty() {
        return String::new();
    }
    let renames: BTreeSet<&NameRename> = only.iter().flat_map(|hunk| &hunk.renames_only).collect();
    let mut html = format!(
        "{} (whitespace aside): {}.",
        how_many_hunks_rename(only.len(), hunks.len(), " here"),
        and_list(
            &renames
                .iter()
                .map(|rename| format!(
                    "<code>{}</code> to <code>{}</code>",
                    escape(&rename.from),
                    escape(&rename.to)
                ))
                .collect::<Vec<_>>()
        )
    );
    let froms: BTreeSet<&str> = renames.iter().map(|rename| rename.from.as_str()).collect();
    for from in froms {
        let Some(counts) = patch
            .name_counts
            .iter()
            .find(|counts| counts.name == from && counts.path == file.path)
        else {
            continue;
        };
        let others = other_counts_text(counts.comment, counts.string, counts.text);
        html.push_str(&match counts.code {
            0 => format!(
                " None of <code>{}</code> is left in its code right after this patch{}.",
                escape(from),
                match others.is_empty() {
                    true => String::new(),
                    false => format!(" ({})", others),
                }
            ),
            n => format!(
                " <code>{}</code> is left in its code {} right after this patch{}.",
                escape(from),
                match n {
                    1 => "once".to_string(),
                    n => format!("{} times", thousands(n)),
                },
                match others.is_empty() {
                    true => String::new(),
                    false => format!(", and {}", others),
                }
            ),
        });
    }
    format!(r#"<p class="tr-renames-file">{}</p>"#, html)
}

/// What a review's leftovers' query and button ask for (see `leftovers_html`):
/// the name, the commits of the rename and of the leftovers as the server has
/// them, and the stack's commits, comma-separated (abbreviated, in the query).
struct LeftoversFind<'a> {
    name: &'a str,
    renamed_in: &'a str,
    at: &'a str,
    stack: &'a str,
}

/// How long a stack's commits' hashes are in a `leftovers:` query's `stack:`
/// (see `leftovers_html`): long enough to be unique, short enough for the
/// query box.
const STACK_HASH_LENGTH: usize = 12;

/// Where a renamed name is left (`leftovers`, `when`: "after this patch" or
/// "after its stack"), in the review's source listings of `rev` (which its
/// `/try/.../source/` route goes to, as `hunk_lines_html`'s links): first how
/// many instances, a link to the `leftovers:` query listing them all, as the
/// query page lists results (`find`, with the stack's commits, for its Stack
/// facet; see cmd_leftovers.rs), if the name isn't a common one; then, if the
/// search looked in all of the files the stack (`whose`: "the stack", or "the
/// patch", if it's the only one) touched (see `Leftovers::stack`), those in
/// them, and how many are in files it didn't touch, including those found
/// there (ex: a forward declaration in a header the stack didn't change,
/// which the symdex found); else those found in the
/// files looked at, and how many weren't.  Each place is its file's name and
/// line, linked, with what its instances are, code or comments or strings,
/// and the definition holding them: the first `MAX_LEFTOVER_PLACES` of a
/// list, and its others collapsed after them.  And a button listing the
/// others here, if they're few (see try-review.js's `addLeftoversFinding`).
/// Nothing if none are left.  (asuth, 2026-12-17: ""Left after its stack:""
/// could be more explicit ... might be more accurate as "Left after its stack
/// in files touched by the stack:" and then the "and 154 not found in the
/// files looked at" could be "and 154 in files not touched by the stack." ...
/// it could also be good to provide the "Find them" query instead at the
/// start of the prose.  Like "[NNN instances left after its stack](the query
/// link).  In files touched by the stack: <the inline links...>.  And YYY in
/// files not touched by the stack."".)
fn leftovers_html(
    tree: &str,
    push: &str,
    rev: &str,
    when: &str,
    whose: &str,
    leftovers: &Leftovers,
    find: Option<&LeftoversFind>,
) -> String {
    use crate::hyperblame::leftovers::{LeftoverPlace, MAX_LEFTOVER_PLACES};
    if leftovers.count <= 0 {
        return String::new();
    }
    let unfound = (leftovers.count - leftovers.found as i64).max(0);
    let stack = review_stack_path(push);
    let source = format!(
        "/{}/{}/source/{}/",
        escape(tree),
        escape(&stack),
        escape(rev)
    );
    let place_html = |place: &LeftoverPlace| {
        let name = place.path.rsplit('/').next().unwrap_or(&place.path);
        let link = format!(
            "{}{}{}",
            source,
            crate::url_encode_path::url_encode_path(&place.path),
            match place.line {
                0 => String::new(),
                line => format!("#{}", line),
            }
        );
        let text = match place.line {
            0 => escape(name).to_string(),
            line => format!("{}:{}", escape(name), line),
        };
        let mut about = place.kind.clone();
        if let Some(symbol) = &place.symbol {
            about.push_str(&format!(" in <code>{}</code>", escape(symbol)));
        }
        if place.count > 1 {
            about.push_str(&format!(", {} instances", place.count));
        }
        format!(
            r#"<a href="{}" title="{}">{}</a> ({})"#,
            link,
            escape(&place.path),
            text,
            about
        )
    };
    // (A list of places, ending its sentence: the first few, and the others
    // collapsed, whose summary ends it.)
    let list = |places: &[&LeftoverPlace]| {
        let shown = places.len().min(MAX_LEFTOVER_PLACES);
        let (first, rest) = places.split_at(shown);
        let mut html = first
            .iter()
            .map(|place| place_html(place))
            .collect::<Vec<_>>()
            .join("; ");
        match rest.is_empty() {
            true => html.push('.'),
            false => {
                let instances: u32 = rest.iter().map(|place| place.count).sum();
                html.push_str(&format!(
                    r#"; <details class="tr-leftovers-more"><summary>and {} more in {} more place{}</summary>{}</details>"#,
                    thousands(instances),
                    thousands(rest.len() as u32),
                    if rest.len() == 1 { "" } else { "s" },
                    rest.iter()
                        .map(|place| place_html(place))
                        .collect::<Vec<_>>()
                        .join("; ")
                ));
            }
        }
        html
    };
    let mut html = String::from(r#"<div class="tr-leftovers">"#);
    // (How many, linked to the query listing them all; but a common name's,
    // which aren't looked for; see `leftovers::all_name_leftovers`.)
    let count = format!(
        "{} instance{} left {}",
        thousands(leftovers.count.min(u32::MAX as i64) as u32),
        if leftovers.count == 1 { "" } else { "s" },
        when
    );
    let findable = find.filter(|_| leftovers.count <= COMMON_NAME_INSTANCES);
    match findable {
        Some(find) => {
            let mut query = format!(
                "leftovers:{} renamed-in:{} left-at:{}",
                find.name, find.renamed_in, find.at
            );
            if !find.stack.is_empty() {
                let revs: Vec<&str> = find
                    .stack
                    .split(',')
                    .map(|rev| rev.get(..STACK_HASH_LENGTH).unwrap_or(rev))
                    .collect();
                query.push_str(&format!(" stack:{}", revs.join(",")));
            }
            html.push_str(&format!(
                r#"<a class="tr-leftovers-query" href="/{}/query/default?q={}">{}</a>."#,
                escape(tree),
                escape(&urlencoding::encode(&query)),
                count
            ));
        }
        None => html.push_str(&format!("{}.", count)),
    }
    let places: Vec<&LeftoverPlace> = leftovers.places.iter().collect();
    // (If the search looked in any of the stack's files, in time.)
    let stack_coverage = leftovers
        .stack
        .as_ref()
        .filter(|coverage| coverage.searched > 0 || leftovers.stack_complete());
    match stack_coverage {
        Some(coverage) => {
            let (in_stack, elsewhere): (Vec<&LeftoverPlace>, Vec<&LeftoverPlace>) =
                places.iter().partition(|place| place.in_stack);
            let in_stack_count: i64 = in_stack.iter().map(|place| i64::from(place.count)).sum();
            let complete = leftovers.stack_complete();
            let touched = match complete {
                true => format!("files touched by {}", whose),
                false => format!(
                    "the first {} of the {} files touched by {}",
                    thousands(coverage.searched),
                    thousands(coverage.files),
                    whose
                ),
            };
            match in_stack.is_empty() {
                true => html.push_str(&format!(" None in {}.", touched)),
                false => html.push_str(&format!(" In {}: {}", touched, list(&in_stack))),
            }
            let others = leftovers.count - in_stack_count;
            if others > 0 {
                html.push_str(&format!(
                    " And {} in {}",
                    thousands(others.min(u32::MAX as i64) as u32),
                    match complete {
                        true => format!("files not touched by {}", whose),
                        false => format!("its other files and files not touched by {}", whose),
                    }
                ));
                match elsewhere.is_empty() {
                    true => html.push('.'),
                    false => html.push_str(&format!(", including {}", list(&elsewhere))),
                }
            }
        }
        // (Without the stack's files: those found in the files looked at.)
        None => {
            match places.is_empty() {
                true if unfound > 0 => html.push_str(" None found in the files looked at."),
                true => {}
                false => html.push_str(&format!(" Found: {}", list(&places))),
            }
            if unfound > 0 && !places.is_empty() {
                html.push_str(&format!(
                    " And {} not found in the files looked at.",
                    thousands(unfound.min(u32::MAX as i64) as u32)
                ));
            }
        }
    }
    // (A few not found, listed here on request.)
    if let Some(find) = findable.filter(|_| unfound > 0 && unfound <= MAX_INLINE_LEFTOVERS) {
        let known: Vec<String> = leftovers
            .places
            .iter()
            .map(|place| format!("{}:{}", place.path, place.line))
            .collect();
        html.push_str(&format!(
            r#" <button type="button" class="tr-leftovers-find" data-url="/{tree}/api/v1/rename-leftovers?commit={renamed_in}&amp;at={at}&amp;name={name}" data-name="{raw_name}" data-source="{source}" data-known="{known}">List them here</button>"#,
            tree = escape(tree),
            renamed_in = escape(find.renamed_in),
            at = escape(find.at),
            name = escape(&urlencoding::encode(find.name)),
            raw_name = escape(find.name),
            source = source,
            known = escape(&serde_json::to_string(&known).unwrap_or_default()),
        ));
    }
    html.push_str("</div>");
    html
}

fn patch_html(tree: &str, view: &ReviewView, i: usize) -> String {
    let short = |rev: &str| rev.chars().take(12).collect::<String>();
    let patch = &view.patches[i];
    let mut html = String::new();
    let bugs = patch
        .bugs
        .iter()
        .map(|bug| {
            format!(r#"<a href="https://bugzilla.mozilla.org/show_bug.cgi?id={bug}">bug {bug}</a>"#)
        })
        .collect::<Vec<_>>();
    let refs = bugs
        .into_iter()
        .chain(patch.phab.map(|d| {
            // (And its review's URL, which is its latest diff's, whichever
            // push that is; see the web-server's `review` route.)
            format!(
                r#"<a href="https://phabricator.services.mozilla.com/D{d}">D{d}</a> (<a class="tr-review-link" href="/{tree}/review/phab/D{d}" title="The review of D{d}'s latest diff, at a URL which stays its, whichever try push that is">its review</a>)"#,
                tree = escape(tree)
            )
        }))
        .collect::<Vec<_>>()
        .join(", ");
    html.push_str(&format!(
        r#"<section class="tr-patch{backout}" id="tr-patch-{n}" data-part="{id}"{phab}><h3 class="tr-patch-head">{strip} <span class="tr-patch-n">Patch {n} of {count}</span> {anchor} <a class="tr-patch-rev" href="/{tree}/commit/{rev}">{short}</a> <span class="tr-patch-summary">{summary}</span><span class="tr-patch-meta">{author}{refs}</span></h3>"#,
        anchor = label_anchor_html(&format!("tr-patch-{}", i + 1), "patch"),
        backout = if patch.backout { " tr-backout" } else { "" },
        phab = patch
            .phab
            .map_or(String::new(), |d| format!(r#" data-phab="{}""#, d)),
        n = i + 1,
        count = view.patches.len(),
        id = escape(&patch.id),
        strip = state_slot(&patch.id),
        tree = escape(tree),
        rev = escape(&patch.rev),
        short = escape(&short(&patch.rev)),
        summary = escape(&patch.summary),
        author = escape(&patch.author),
        refs = if refs.is_empty() { String::new() } else { format!("; {}", refs) },
    ));
    let present: Vec<Section> = Section::ALL
        .into_iter()
        .filter(|section| patch.files.iter().any(|f| f.sections().contains(section)))
        .collect();
    // (Its commit message, labeled as its renames are, as it's the
    // commit's, quoted, where they're the review's own.)
    if !patch.message.is_empty() {
        html.push_str(&format!(
            r#"<div class="tr-patch-message-box"><span class="tr-evolutions-head">Commit message</span><div class="tr-patch-message">{}</div></div>"#,
            escape(&patch.message)
        ));
    }
    html.push_str(&evolutions_html(tree, view, i));
    // (Its files renamed or copied without changes, which have no hunks for
    // its sections, ex: a header whose content a patch swaps with another's.)
    let unchanged: Vec<&ReviewFile> = patch
        .files
        .iter()
        .filter(|f| f.hunks.is_empty() && matches!(f.status.as_str(), "renamed" | "copied"))
        .collect();
    if present.is_empty() && unchanged.is_empty() {
        html.push_str(r#"<p class="tr-note">It changes no text.</p>"#);
    }
    if !unchanged.is_empty() {
        let stack = review_stack_path(&view.push);
        html.push_str(r#"<div class="tr-unchanged-files"><h4 class="tr-section-head"><span class="tr-section-label">Renamed or copied without changes</span></h4><ul>"#);
        for file in unchanged {
            html.push_str(&format!(
                r#"<li><a href="/{tree}/rev/{rev}/{link}?stack={stack}">{path}</a>{status}</li>"#,
                tree = escape(tree),
                rev = escape(view.semantic_head.as_deref().unwrap_or(&patch.rev)),
                link = crate::url_encode_path::url_encode_path(&file.path),
                stack = escape(&stack),
                path = escape(&file.path),
                status = file_status_html(patch, file),
            ));
        }
        html.push_str("</ul></div>");
    }
    for section in &present {
        html.push_str(&format!(
            r#"<div class="tr-section tr-section-{slug}" data-section="{slug}"><h4 class="tr-section-head"><span class="tr-section-label">{label}</span> <span class="tr-section-about">{about}</span><span class="tr-section-jumps">{jumps}<button type="button" class="tr-jump-picker" data-patch="{patch}" title="Go to one of the patch's files, classes or functions" aria-expanded="false" aria-haspopup="true" aria-controls="tr-jump-menu">Jump to</button></span></h4>"#,
            slug = section.slug(),
            label = section.label(),
            about = section.about(),
            patch = i,
            jumps = present
                .iter()
                .filter(|other| *other != section)
                .map(|other| format!(
                    r##"<a class="tr-section-jump" href="#tr-patch-{}-{}">{}</a>"##,
                    i + 1,
                    other.slug(),
                    other.label()
                ))
                .collect::<Vec<_>>()
                .join(""),
        ));
        // (Its anchor, for the other sections' jumps.)
        html.push_str(&format!(
            r#"<span class="tr-anchor" id="tr-patch-{}-{}"></span>"#,
            i + 1,
            section.slug()
        ));
        let mut files: Vec<&ReviewFile> = patch
            .files
            .iter()
            .filter(|f| f.sections().contains(section))
            .collect();
        files.sort_by(|a, b| {
            path_kind_rank(&a.path_kind)
                .cmp(&path_kind_rank(&b.path_kind))
                .then_with(|| is_idl(&b.path).cmp(&is_idl(&a.path)))
                .then_with(|| is_header(&b.path).cmp(&is_header(&a.path)))
                .then_with(|| a.path.cmp(&b.path))
        });
        for file in files {
            html.push_str(&file_html(tree, view, i, patch, file, *section));
        }
        html.push_str("</div>");
    }
    if patch.files_left_out > 0 {
        html.push_str(&format!(
            r#"<p class="tr-note">{} more of its files are left out.</p>"#,
            patch.files_left_out
        ));
    }
    html.push_str("</section>");
    html
}

/// The URL of the page of the push's slicing, in its context by its name
/// (`push=`, whose rebased head the pipeline-server finds), which stays the
/// push's as new indexes rebase it again.
fn slicing_url(tree: &str, push: &str, slicing: &ReviewSlicing) -> String {
    format!(
        "/{}/query/default?q={}&push={}",
        tree,
        urlencoding::encode(&slicing.query),
        urlencoding::encode(push)
    )
}

/// A group's block diagram's figure (see `GroupSlicing::block`), if it has
/// one: the classes its patches change, how they call each other and their
/// strongest neighbors (by the roll-ups of the push's context), with a link
/// to the diagram's page (`block-classes:`), whose panel can change it.
fn block_html(tree: &str, view: &ReviewView, g: usize) -> String {
    let Some(slicing) = &view.slicing else {
        return String::new();
    };
    let Some((group, svg)) = slicing
        .groups
        .get(g)
        .and_then(|group| Some((group, group.block.as_ref()?)))
    else {
        return String::new();
    };
    let query = format!("block-classes:{}", group.classes.join(","));
    format!(
        r#"<figure class="tr-block"><figcaption><span class="tr-slicing-title">Its classes</span> <span class="tr-slicing-about">{about} (<a href="{url}">the block diagram's page</a>)</span></figcaption><div class="tr-block-diagram">{svg}</div></figure>"#,
        about = escape(&format!(
            "the {} its patches change, how they call each other, and their strongest neighbors",
            if group.classes.len() == 1 {
                "class"
            } else {
                "classes"
            }
        )),
        url = escape(&format!(
            "/{}/query/default?q={}&push={}",
            tree,
            urlencoding::encode(&query),
            urlencoding::encode(&view.push)
        )),
        svg = svg,
    )
}

/// A group's dataflow diagram's figure, which try-review.js draws (see
/// `GroupSlicing`), if its patches' changes have units.
fn slicing_html(tree: &str, view: &ReviewView, g: usize) -> String {
    let Some(slicing) = &view.slicing else {
        return String::new();
    };
    let Some(group) = slicing
        .groups
        .get(g)
        .filter(|group| !group.nodes.is_empty())
    else {
        return String::new();
    };
    let plural =
        |n: usize, one: &str, many: &str| format!("{} {}", n, if n == 1 { one } else { many });
    let own = group
        .nodes
        .iter()
        .filter(|node| node.other.is_none())
        .count();
    let others = group.nodes.len() - own;
    let about = [
        Some(format!(
            "{}, by what they share",
            plural(own, "change", "changes")
        )),
        (others > 0).then(|| {
            format!(
                "with {} of other groups' patches",
                plural(others, "change", "changes")
            )
        }),
        (group.left_out > 0).then(|| format!("{} left out", group.left_out)),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("; ");
    // (Without a diagram if they share nothing, which would only be a row of
    // its nodes, wider than the window (asuth, 2026-12-12: mozsearch's pull
    // request 1161's first group): a line saying so.)
    if group.edges.is_empty() {
        return format!(
            r#"<p class="tr-slicing-none"><span class="tr-slicing-title">Their dataflow</span> <span class="tr-slicing-about">{about}: they share none (<a href="{url}">the push's slicing</a>)</span></p>"#,
            about = escape(&plural(group.nodes.len(), "change", "changes")),
            url = escape(&slicing_url(tree, &view.push, slicing)),
        );
    }
    format!(
        r#"<figure class="tr-slicing" data-group="{g}"><figcaption><span class="tr-slicing-title">Their dataflow</span> <span class="tr-slicing-about">{about} (<a href="{url}">the push's slicing</a>)</span> <button type="button" class="tr-slicing-code" aria-pressed="false">Show their code</button></figcaption><div class="tr-slicing-canvas crash-graph-canvas"></div></figure>"#,
        g = g,
        about = escape(&about),
        url = escape(&slicing_url(tree, &view.push, slicing)),
    )
}

/// A group of patches' heading (see `group_patches`): its patches, what they
/// share, and its honorary members (links to them).
fn group_head_html(view: &ReviewView, g: usize) -> String {
    let group = &view.groups[g];
    let numbers = |patches: &[usize]| -> String {
        match (patches.first(), patches.last()) {
            (Some(first), Some(last)) if first == last => format!("patch {}", first + 1),
            (Some(first), Some(last)) => format!("patches {}\u{2013}{}", first + 1, last + 1),
            _ => String::new(),
        }
    };
    let shared = match group.shared.as_slice() {
        [] => String::new(),
        shared => format!(
            ", which share {}",
            shared
                .iter()
                .map(|s| format!("<code>{}</code>", escape(s)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    let honorary = match group.honorary.as_slice() {
        [] => String::new(),
        honorary => format!(
            r#"<span class="tr-group-honorary">; related: {}</span>"#,
            honorary
                .iter()
                .map(|i| format!(
                    r##"<a href="#tr-patch-{n}" title="{summary}">patch {n}</a>"##,
                    n = i + 1,
                    summary = escape(&view.patches[*i].summary)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    format!(
        r#"<div class="tr-group-head"><span class="tr-group-n">Group {n} of {count}</span> {anchor} {patches}{shared}{honorary}</div>"#,
        anchor = label_anchor_html(&format!("tr-group-{}", g + 1), "group"),
        n = g + 1,
        count = view.groups.len(),
        patches = numbers(&group.patches),
        shared = shared,
        honorary = honorary,
    )
}

/// A landed stack's review's notes (see `LandedOf`): what it's of, with their
/// pages on Bugzilla or Phabricator (where they were reviewed), and their
/// overview (the explore page's outline view: each file's commits and its
/// definitions' changes); the keys no commit mentions; and their commits on
/// other branches (ex: uplifts).
fn landed_notes_html(tree: &str, view: &ReviewView) -> String {
    let Some(of) = &view.landed_of else {
        return String::new();
    };
    // (A push's review: what it is, and what its commits mention.)
    if of.kind == "push" {
        return push_review_note_html(tree, view, of);
    }
    let links: Vec<String> = of
        .keys
        .iter()
        .filter(|key| !of.missing.contains(key))
        .map(|key| match of.kind.as_str() {
            "bug" => format!(
                r#"<a class="tr-landed-key" href="https://bugzilla.mozilla.org/show_bug.cgi?id={key}">bug {key}</a>"#,
                key = escape(key)
            ),
            _ => format!(
                r#"<a class="tr-landed-key" href="https://phabricator.services.mozilla.com/{key}">{key}</a>"#,
                key = escape(key)
            ),
        })
        .collect();
    let mut html = format!(
        r#"<p class="tr-note tr-landed-of">The commits which mention {links}, oldest first, each as it changed the files when it landed{compare}.  See also <a class="tr-outline-view" href="/{tree}/explore/{kind}/{keys}?view=outline">their overview</a>: each file's commits, and the definitions they changed.</p>"#,
        links = links.join(", "),
        compare = match (of.kind.as_str(), links.len()) {
            ("phab", 1) => " (to compare with how Phabricator shows it)",
            ("phab", _) => " (to compare with how Phabricator shows them)",
            _ => "",
        },
        tree = escape(tree),
        kind = escape(&of.kind),
        keys = escape(&of.keys.join(",")),
    );
    if !of.missing.is_empty() {
        html.push_str(&format!(
            r#"<p class="tr-note tr-landed-missing">No commit mentions {}.</p>"#,
            escape(&of.missing.join(", "))
        ));
    }
    if let Some(bounces) = &of.bounces {
        html.push_str(&bounces_html(tree, view, bounces));
    }
    html.push_str(&pushes_html(tree, view, &of.pushes));
    for branch in &of.other_branches {
        html.push_str(&format!(
            r#"<div class="tr-note tr-landed-branch">On {branch}, too:<ul>"#,
            branch = escape(&branch.branch)
        ));
        for (rev, summary) in &branch.commits {
            html.push_str(&format!(
                r#"<li><a href="/{tree}/commit/{rev}">{summary}</a></li>"#,
                tree = escape(&branch.tree),
                rev = escape(rev),
                summary = escape(summary),
            ));
        }
        html.push_str("</ul></div>");
    }
    html
}

/// The most of a push's other commits its note lists (the rest are counted).
const MAX_PUSH_OTHERS: usize = 12;

/// A push's date and pusher, as its notes say them: ex: "on 2026-12-12 at
/// 12:43 UTC, by a@example.com".
fn push_when(push: &LandedPush) -> String {
    let when = match (push.pushed.get(..10), push.pushed.get(11..16)) {
        (Some(day), Some(time)) => format!("on {} at {} UTC", day, time),
        _ => format!("on {}", push.pushed),
    };
    match push.user.is_empty() {
        true => when,
        false => format!("{}, by {}", when, push.user),
    }
}

/// A push's links elsewhere, as its notes have them: Treeherder's push (by
/// its last commit's hg revision, as Treeherder's pushes are hg's), its
/// pushlog on hg.mozilla.org, and its Lando landing job, if found (with who
/// asked for it, and its revision's other jobs, ex: a landing which was
/// backed out).
fn push_links_html(push: &LandedPush) -> String {
    let repo_name = push.repo.rsplit('/').next().unwrap_or(&push.repo);
    let mut links = vec![];
    if !push.hg_tip.is_empty() {
        links.push(format!(
            r#"<a class="tr-push-treeherder" href="https://treeherder.mozilla.org/jobs?repo={repo}&amp;revision={hg}">Treeherder's push</a>"#,
            repo = escape(repo_name),
            hg = escape(&push.hg_tip),
        ));
    }
    links.push(format!(
        r#"<a class="tr-push-pushlog" href="https://hg.mozilla.org/{repo}/pushloghtml?startID={start}&amp;endID={id}">its pushlog</a>"#,
        repo = escape(&push.repo),
        start = push.id.saturating_sub(1),
        id = push.id,
    ));
    if let Some(lando) = &push.lando {
        let base = lando
            .url
            .rsplit_once("/landings/")
            .map_or(lando.url.as_str(), |(base, _)| base);
        let others: Vec<String> = lando
            .others
            .iter()
            .map(|(job, status)| {
                format!(
                    r#"<a href="{base}/landings/{job}">{job}</a> ({status})"#,
                    base = escape(base),
                    job = job,
                    status = escape(&status.to_lowercase()),
                )
            })
            .collect();
        links.push(format!(
            r#"<a class="tr-push-lando" href="{url}">Lando's landing job {job}</a>{requester}{others}"#,
            url = escape(&lando.url),
            job = lando.job,
            requester = match lando.requester.is_empty() {
                true => String::new(),
                false => format!(" (asked for by {})", escape(&lando.requester)),
            },
            others = match others.as_slice() {
                [] => String::new(),
                [one] => format!(", besides its revision's other job, {}", one),
                _ => format!(", besides its revision's other jobs, {}", and_list(&others)),
            },
        ));
    }
    and_list(&links)
}

/// Which of a review's patches `revs` are, as its notes say them, linked:
/// ex: "patch 2", "patches 1–3", "patches 1, 3 and 4".
fn patch_list_html(view: &ReviewView, revs: &[String]) -> String {
    let mut numbers: Vec<usize> = revs
        .iter()
        .filter_map(|rev| view.patches.iter().position(|patch| &patch.rev == rev))
        .map(|i| i + 1)
        .collect();
    numbers.sort_unstable();
    let link = |n: usize| format!(r##"<a href="#tr-patch-{n}">{n}</a>"##, n = n);
    match numbers.as_slice() {
        [] => String::new(),
        [one] => format!("patch {}", link(*one)),
        [first, .., last] if last - first + 1 == numbers.len() => {
            format!("patches {}\u{2013}{}", link(*first), link(*last))
        }
        _ => format!(
            "patches {}",
            and_list(&numbers.iter().map(|n| link(*n)).collect::<Vec<_>>())
        ),
    }
}

/// A landed stack's review's note of the pushes its commits landed in (see
/// `LandedPush`): each push, linked to its own review, when, by whom, and
/// its other commits (ex: other bugs' patches, which landed with these), and
/// its links elsewhere (see `push_links_html`).
fn pushes_html(tree: &str, view: &ReviewView, pushes: &[LandedPush]) -> String {
    let push_html = |push: &LandedPush| -> String {
        let others: Vec<String> = push
            .others
            .iter()
            .take(MAX_PUSH_OTHERS)
            .map(|commit| {
                format!(
                    r#"<li><a href="/{tree}/commit/{rev}">{summary}</a></li>"#,
                    tree = escape(tree),
                    rev = escape(&commit.rev),
                    summary = escape(&commit.summary),
                )
            })
            .collect();
        let more = push.others.len().saturating_sub(MAX_PUSH_OTHERS) + push.more;
        let count = push.others.len() + push.more;
        format!(
            r#"<a class="tr-push-review" href="/{tree}/explore/push/{key}">{title}</a> {when}{others_intro}.  See also {links}.{others}"#,
            tree = escape(tree),
            key = escape(&push.key),
            title = escape(&crate::format::push_title(&push.key)),
            when = push_when(push),
            others_intro = match count {
                0 => ", on their own".to_string(),
                1 => ", with 1 other commit (its review has them all)".to_string(),
                n => format!(
                    ", with {} other commits (its review has them all)",
                    thousands(n as u32)
                ),
            },
            links = push_links_html(push),
            others = match others.is_empty() {
                true => String::new(),
                false => format!(
                    r#"<ul class="tr-push-others">{}{}</ul>"#,
                    others.join(""),
                    match more {
                        0 => String::new(),
                        n => format!("<li>and {} more</li>", thousands(n as u32)),
                    }
                ),
            },
        )
    };
    let its = match view.patches.len() {
        1 => "Its patch",
        _ => "Its patches",
    };
    match pushes {
        [] => String::new(),
        [push] => format!(
            r#"<div class="tr-note tr-landed-pushes">{its} landed in {push}</div>"#,
            its = its,
            push = push_html(push),
        ),
        _ => format!(
            r#"<div class="tr-note tr-landed-pushes">{its} landed in {n} pushes:<ul>{items}</ul></div>"#,
            its = its,
            n = pushes.len(),
            items = pushes
                .iter()
                .map(|push| format!(
                    "<li>{} in {}</li>",
                    patch_list_html(view, &push.revs),
                    push_html(push)
                ))
                .collect::<Vec<_>>()
                .join(""),
        ),
    }
}

/// A push's review's note (see `landed_review_name`): what it is, when it
/// was pushed and by whom, the bugs its commits mention (by their patches),
/// and its links elsewhere (see `push_links_html`) and to its overview.
fn push_review_note_html(tree: &str, view: &ReviewView, of: &LandedOf) -> String {
    let key = of.keys.first().map(String::as_str).unwrap_or_default();
    let title = crate::format::push_title(key);
    if !of.missing.is_empty() {
        return format!(
            r#"<p class="tr-note tr-landed-missing">This tree doesn't know {}'s commits.</p>"#,
            escape(&title)
        );
    }
    // (Each bug, in the order of its first patch, with its patches.)
    let mut bugs: Vec<(String, Vec<String>)> = vec![];
    for patch in &view.patches {
        let bug = crate::commit_index::message_bugs(&patch.summary)
            .into_iter()
            .next()
            .unwrap_or_default();
        match bugs.iter_mut().find(|(b, _)| *b == bug) {
            Some((_, revs)) => revs.push(patch.rev.clone()),
            None => bugs.push((bug, vec![patch.rev.clone()])),
        }
    }
    let mentions: Vec<String> = bugs
        .iter()
        .map(|(bug, revs)| match bug.is_empty() {
            true => format!("no bug ({})", patch_list_html(view, revs)),
            false => format!(
                r#"<a class="tr-landed-key" href="https://bugzilla.mozilla.org/show_bug.cgi?id={bug}">bug {bug}</a> ({patches})"#,
                bug = escape(bug),
                patches = patch_list_html(view, revs),
            ),
        })
        .collect();
    let push = of.pushes.first();
    format!(
        r#"<p class="tr-note tr-landed-of">The commits of {title}{when}, in their order, each as it changed the files when it landed.  They mention {mentions}.  See also {links}<a class="tr-outline-view" href="/{tree}/explore/push/{key}?view=outline">their overview</a>: each file's commits, and the definitions they changed.</p>"#,
        title = escape(&title),
        when = push
            .map(|push| format!(" (pushed {})", push_when(push)))
            .unwrap_or_default(),
        mentions = and_list(&mentions),
        links = push
            .map(|push| format!("{}, and ", push_links_html(push)))
            .unwrap_or_default(),
        tree = escape(tree),
        key = escape(key),
    )
}

/// An ordinal number's English (ex: "1st", "2nd", "3rd", "11th", "22nd").
fn ordinal(n: usize) -> String {
    let suffix = match (n % 10, n % 100) {
        (_, 11..=13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{}{}", n, suffix)
}

/// A bounced stack's review's note of its landings (see `Bounces`): how many
/// times it bounced, that the review is its final landing's, and its patches
/// which were added in a later landing or took their final form in one, each
/// linked, with an inter-diff from its version before (`/{tree}/interdiff/`),
/// its counts of lines.
fn bounces_html(tree: &str, view: &ReviewView, bounces: &Bounces) -> String {
    let times = match bounces.backouts {
        1 => "once".to_string(),
        2 => "twice".to_string(),
        n => format!("{} times", n),
    };
    let mut html = format!(
        r#"<div class="tr-note tr-bounces"><p>This stack bounced {times}: it was backed out and landed again, {landings} landings in all.  This page shows its final landing ({patches}).{evolved}</p>"#,
        times = times,
        landings = bounces.landings,
        patches = match view.patches.len() {
            1 => "1 patch".to_string(),
            n => format!("{} patches", n),
        },
        evolved = match bounces.patches.is_empty() {
            true => "  Its patches are all as they first landed.",
            false => "  These patches were added or changed as it landed again:",
        },
    );
    if !bounces.patches.is_empty() {
        html.push_str("<ul>");
        for patch in &bounces.patches {
            let Some(reviewed) = view.patches.get(patch.patch) else {
                continue;
            };
            let landing = |n: usize| format!("landing {} of {}", n, bounces.landings);
            let what = match (patch.added, patch.stable) {
                (1, stable) => format!("stabilized in {}", landing(stable)),
                (added, stable) if added == stable => {
                    format!("added and stable in {}", landing(added))
                }
                (added, stable) => format!(
                    "added in {} and stabilized in {}",
                    landing(added),
                    landing(stable)
                ),
            };
            let interdiff = patch
                .previous
                .as_ref()
                .map(|(rev, landed)| {
                    format!(
                        r#" (<a href="/{tree}/interdiff/{old}/{new}">inter-diff to the {nth} landing</a>: {added} changed line{added_s} new, {removed} gone)"#,
                        tree = escape(tree),
                        old = escape(rev),
                        new = escape(&reviewed.rev),
                        nth = ordinal(*landed),
                        added = patch.lines.0,
                        added_s = if patch.lines.0 == 1 { "" } else { "s" },
                        removed = patch.lines.1,
                    )
                })
                .unwrap_or_default();
            html.push_str(&format!(
                r##"<li><a href="#tr-patch-{n}" title="{summary}">Patch {n}</a>: {what}{interdiff}</li>"##,
                n = patch.patch + 1,
                summary = escape(&reviewed.summary),
                what = what,
                interdiff = interdiff,
            ));
        }
        html.push_str("</ul>");
    }
    html.push_str("</div>");
    html
}

/// What a review says of its push's semantic analysis while it's waiting or
/// running (`try_import::ImportStatus::Analyzing`), if it is: how many
/// translation units it compiles, how many analyses are ahead of it or how
/// long it's run, and that its jumps, references and diagrams come with it.
pub fn semantic_pending_note(status: &crate::try_import::ImportStatus) -> Option<String> {
    let crate::try_import::ImportStatus::Analyzing {
        tus,
        ahead,
        seconds,
        step,
        ..
    } = status
    else {
        return None;
    };
    // (Nothing for an analysis compiling no C or C++, ex: a push changing only
    // Rust, whose cost isn't counted.)
    let cost = match tus {
        Some(0) | None => String::new(),
        Some(1) => " of 1 translation unit".to_string(),
        Some(tus) => format!(" of {} translation units", tus),
    };
    let state = match (seconds, ahead) {
        (Some(seconds), _) => format!(
            "is running ({} so far{})",
            match seconds / 60 {
                0 => format!("{} s", seconds),
                minutes => format!("{} min", minutes),
            },
            // (Its step, and its progress; see `try_import::StepFollower`.)
            match step.as_deref().filter(|step| !step.is_empty()) {
                Some(step) => format!(", at {}", step),
                None => String::new(),
            }
        ),
        (None, Some(0)) => "is next".to_string(),
        (None, Some(1)) => "is waiting, after 1 other".to_string(),
        (None, Some(ahead)) => format!("is waiting, after {} others", ahead),
        (None, None) => "is waiting".to_string(),
    };
    Some(format!(
        "Its semantic analysis{} {}: its jumps, references and diagrams are here once it's done (reload the page then).",
        cost, state
    ))
}

/// Puts what the view's page says of its push's semantic analysis while it's
/// waiting or running (`semantic_pending_note`) in the view, which then says
/// nothing of a failure: its import's log's last semantic step is the running
/// analysis's, which hasn't failed (ex: a pull request's PHP step, while its
/// analysis was at it), or a previous import's, which this one replaces.
pub fn set_semantic_pending(view: &mut ReviewView, pending: Option<String>) {
    if pending.is_some() {
        view.semantic_failure = None;
    }
    view.semantic_pending = pending;
}

/// What the push's page said of its semantic analysis (see
/// `ReviewView::semantic_head`), as the view's notes.
fn semantic_notes_html(tree: &str, view: &ReviewView) -> String {
    let short = |rev: &str| rev.chars().take(12).collect::<String>();
    let mut html = String::new();
    // (Which the page keeps up to date, by the web server's import status,
    // which only it knows, where this note is the state file's, which the
    // pipeline-server, rendering it, reads; see try-review.js's
    // `watchSemanticPhase`.)
    if let Some(note) = &view.semantic_pending {
        html.push_str(&format!(
            r#"<p class="tr-note tr-semantic-pending" data-status-url="/{tree}/api/v1/try-status?push={push}">{note}</p>"#,
            tree = escape(tree),
            push = escape(&urlencoding::encode(&view.push)),
            note = escape(note)
        ));
    }
    if let Some(head) = &view.semantic_head {
        html.push_str(&format!(
            r#"<p class="tr-note tr-semantic-head">Its stack rebased onto the indexed revision has semantic analysis: <a class="tr-browse" href="/{tree}/rev/{head}/">browse it</a>, with jumps and references, or see <a class="tr-canvas" href="/{tree}/rev-canvas/{head}">the functions it adds or changes and their calls on a canvas</a>.</p>"#,
            tree = escape(tree),
            head = escape(head),
        ));
        if let Some(trunk) = &view.semantic_trunk {
            html.push_str(&format!(
                r#"<p class="tr-note tr-semantic-trunk">Its stack is on a newer trunk revision than the indexed one (<a href="/{tree}/commit/{base}">{short}</a>), and needs its changes, so its semantic analysis is of it with the {revisions} since the indexed one.</p>"#,
                tree = escape(tree),
                base = escape(&trunk.stack_base),
                short = escape(&short(&trunk.stack_base)),
                revisions = match trunk.revisions {
                    1 => "revision".to_string(),
                    n => format!("{} revisions", n),
                },
            ));
        }
    }
    if !view.landed.is_empty() {
        html.push_str(&format!(
            r#"<div class="tr-note tr-landed">{} landed since it diverged from the trunk, so its semantic analysis leaves {} out:<ul>"#,
            match view.landed.len() {
                1 => "One of its commits has".to_string(),
                n => format!("{} of its commits have", n),
            },
            if view.landed.len() == 1 { "it" } else { "them" }
        ));
        for commit in &view.landed {
            html.push_str(&format!(
                r#"<li><a href="/{tree}/commit/{rev}">{summary}</a>, as <a class="tr-landed-as" href="/{tree}/commit/{landed}">{short}</a>{same}</li>"#,
                tree = escape(tree),
                rev = escape(&commit.rev),
                summary = escape(&commit.rev_summary),
                landed = escape(&commit.landed),
                short = escape(&short(&commit.landed)),
                same = if commit.same_changes {
                    String::new()
                } else {
                    format!(
                        " (the same Phabricator revision, which may have changed before it landed: {})",
                        escape(&commit.summary)
                    )
                },
            ));
        }
        html.push_str("</ul></div>");
    }
    if let Some(failure) = &view.semantic_failure {
        if failure.all_landed {
            html.push_str(r#"<p class="tr-note tr-semantic-failure">All of its commits (but those selecting try's tasks) have landed, so there's nothing for its semantic analysis to analyze: the indexed revision has its changes.</p>"#);
        } else {
            html.push_str(&format!(
                r#"<p class="tr-note tr-semantic-failure">Its semantic analysis, for jumps and references in what it changes, failed in its <code>{step}</code> step{error}{commit}{conflicts}</p>"#,
                step = escape(&failure.step),
                error = match &failure.error {
                    Some(error) => format!(": {}", escape(error)),
                    None => ".".to_string(),
                },
                commit = match &failure.conflicting_commit {
                    Some(commit) => format!(" The commit whose changes conflict: {}.", escape(commit)),
                    None => String::new(),
                },
                conflicts = match failure.conflicts.as_slice() {
                    [] => String::new(),
                    files => format!(
                        " The files whose changes conflict: {}.",
                        escape(&files.join(", "))
                    ),
                },
            ));
        }
    }
    html
}

/// The view's HTML, for the query page.
pub fn render_review(tree: &str, view: &ReviewView) -> String {
    let mut html = String::new();
    let files: BTreeSet<&str> = view
        .patches
        .iter()
        .flat_map(|p| p.files.iter().map(|f| f.path.as_str()))
        .collect();
    html.push_str(&format!(
        r#"<div class="try-review then-now-view facet-items" id="try-review" data-then-now="both" data-then-now-narrow="now" data-then-now-columns="80" data-key="{key}">"#,
        key = escape(&view.key)
    ));
    html.push_str(&crate::html_escape::json_data_block(
        "TRY_REVIEW",
        &json!({
            "key": view.key,
            "indices": view.indices,
            "parts": parts(view),
            // (For the patch picker: each patch's part and summary, and the
            // first bug its summary names, if any, by which it groups them if
            // they're of more than one; see try-review.js's
            // `fillPatchMenu`.)
            "patches": view
                .patches
                .iter()
                .zip(patch_labels(
                    &view.patches.iter().map(|p| p.summary.as_str()).collect::<Vec<_>>(),
                ))
                .map(|(patch, label)| json!({
                    "part": patch.id,
                    "summary": patch.summary,
                    "label": label,
                    "bug": crate::commit_index::message_bugs(&patch.summary).into_iter().next(),
                }))
                .collect::<Vec<_>>(),
            "tree": tree,
            // (The groups' diagrams' data; see `group_slicings`.)
            "slicing": view.slicing,
            // (The later patches' changes of lines; see `add_later_changes`.)
            "later": view.later,
            // (Where the patches moved lines from, and to; see
            // `add_moved_lines`.)
            "moved": view.moved,
            "moved_to": view.moved_to,
        }),
    ));
    // (Its code's symbols' SYM_INFO by side, and its blames; see
    // `add_line_html`.)
    if let Some(sym_infos) = &view.sym_infos {
        html.push_str(&crate::html_escape::json_data_block("SYM_INFOS", sym_infos));
    }
    if !view.blame_infos.is_empty() {
        html.push_str(&crate::html_escape::json_data_block(
            "BLAME_INFOS",
            &json!(view.blame_infos),
        ));
    }
    // (And its block diagrams' nodes', for their context menus.)
    if let Some(sym_info) = &view.block_sym_info {
        html.push_str(&crate::html_escape::json_merge_block_from_json(
            "SYM_INFO", sym_info,
        ));
    }
    // (The push's page, and how it's named, ex: "try push abcdef012345",
    // "pull request #7", or a landed stack's "bug 1975601"; see
    // `review_label`.)
    let path = review_stack_path(&view.push);
    let (what, label) = review_label(&view.push);
    let the = match view.landed_of {
        Some(_) => "",
        None => "the ",
    };
    // (The breadcrumbs' trail, which try-review.js puts in the page's.)
    html.push_str(&format!(
        r##"<span class="tr-crumbs" hidden><span class="path-separator">/</span><a href="/{tree}/{path}">{what} {short}</a><span class="path-separator">/</span><span class="tr-crumb-review">review</span><span class="path-separator">/</span><span class="tr-crumb-patch"><a class="tr-crumb-patch-link" href="#tr-patch-1">Patch 1</a><button type="button" class="crash-crumb-button" id="tr-patch-picker" title="Pick a patch" aria-expanded="false" aria-haspopup="true" aria-controls="tr-patch-menu"></button><div id="tr-patch-menu" title="The patches" role="menu" class="context-menu initially-hidden"></div></span><span class="tr-crumb-then-now" hidden></span></span><div id="tr-jump-menu" title="The patch's files, classes and functions" role="menu" class="context-menu initially-hidden"></div>"##,
        tree = escape(tree),
        path = escape(&path),
        what = what,
        short = escape(&label),
    ));
    html.push_str(&format!(
        r#"<div class="tr-head"><h2>Review of {the}{what} <a href="/{tree}/{path}">{short}</a></h2><p class="tr-summary">{patches} {patch_word}, changing {files} {file_word}. Each patch's changes are in the order to read them: {order}. Your marks and notes on its parts are kept in this browser, and shown in its other tabs of it.</p>{modes}</div>"#,
        tree = escape(tree),
        path = escape(&path),
        the = the,
        what = what,
        short = escape(&label),
        patches = view.patches.len(),
        patch_word = if view.patches.len() == 1 { "patch" } else { "patches" },
        files = files.len(),
        file_word = if files.len() == 1 { "file" } else { "files" },
        order = "interfaces, then definitions, then their uses, then tests",
        // (Its code is its stack rebased onto the indexed revision's, if it
        // has one; see `review_view`.)
        modes = match (
            view.landed_of.is_some(),
            view.patches.iter().any(|patch| patch.shown.is_some()),
        ) {
            // (A landed stack's commits, as they landed.)
            (true, _) => crate::crash_stack::then_now_modes_labeled_html(
                ["Before", "After", "Before &amp; After"],
                "The code before each commit.",
                "The code after each commit."
            ),
            (false, true) => crate::crash_stack::then_now_modes_labeled_html(
                ["Now", "Patched", "Now &amp; Patched"],
                "The code before each patch, with the push's stack rebased onto the indexed revision: that revision's, before the stack's first patch changing a file.",
                "The code with each patch, with the push's stack rebased onto the indexed revision."
            ),
            (false, false) => crate::crash_stack::then_now_modes_labeled_html(
                ["Now", "Patched", "Now &amp; Patched"],
                "The code before each patch.",
                "The code with each patch."
            ),
        },
    ));
    html.push_str(&semantic_notes_html(tree, view));
    html.push_str(&landed_notes_html(tree, view));
    if view.task_selections > 0 || view.truncated {
        html.push_str(&format!(
            r#"<p class="tr-note">{}</p>"#,
            [
                (view.task_selections > 0).then(|| format!(
                    "Its {} commit{} selecting try's tasks {} left out.",
                    view.task_selections,
                    if view.task_selections == 1 { "" } else { "s" },
                    if view.task_selections == 1 {
                        "is"
                    } else {
                        "are"
                    }
                )),
                view.truncated.then(|| match view.landed_of {
                    Some(_) => "They have more commits than the review shows.".to_string(),
                    None => "Its stack has more commits than the review shows.".to_string(),
                }),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ")
        ));
    }
    // (The patches by their groups, each with a heading if there are
    // several; a view from before groups has each patch in a group of its
    // own.)
    let mut view = view.clone();
    view.groups = view_groups(&view);
    if let Some(note) = view.slicing.as_ref().and_then(|s| s.note.as_ref()) {
        html.push_str(&format!(
            r#"<p class="tr-note">Its changes' dataflow couldn't be sliced, for its diagrams ({}); <a href="{}">its slicing's page</a> says more.</p>"#,
            escape(note),
            escape(&slicing_url(tree, &view.push, view.slicing.as_ref().unwrap())),
        ));
    }
    for (g, group) in view.groups.iter().enumerate() {
        html.push_str(&format!(
            r#"<section class="tr-group" id="tr-group-{}">"#,
            g + 1
        ));
        if view.groups.len() > 1 {
            html.push_str(&group_head_html(&view, g));
        }
        html.push_str(&block_html(tree, &view, g));
        html.push_str(&slicing_html(tree, &view, g));
        for i in &group.patches {
            html.push_str(&patch_html(tree, &view, *i));
        }
        html.push_str("</section>");
    }
    html.push_str("</div>");
    // (crash-view.js for its breadcrumbs' menus, `CrashMenu`.)
    for script in [
        "review-state.js",
        "then-now.js",
        "crash-view.js",
        "graph.js",
        "graph-records.js",
        "try-review.js",
    ] {
        html.push_str(&format!(
            r#"<script defer src="/{}/static/js/{}"></script>"#,
            escape(tree),
            script
        ));
    }
    html
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hunk_line(kind: &str, text: &str, html: Option<&str>) -> HunkLine {
        HunkLine {
            kind: kind.to_string(),
            text: text.to_string(),
            then_html: html.filter(|_| kind != "+").map(str::to_string),
            now_html: html.filter(|_| kind != "-").map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn test_blank_lines_between() {
        let line = |kind: &str, text: &str| HunkLine {
            kind: kind.to_string(),
            text: text.to_string(),
            ..Default::default()
        };
        let lines = vec![
            line("+", "a();"),
            line("+", ""),
            line("+", "b();"),
            line("+", "  "),
            line("+", "c();"),
            line("+", ""),
            line("+", "d();"),
            line(" ", ""),
            line("+", "e();"),
        ];
        // (Not past the last marked line.)
        let marked: BTreeSet<usize> = [0, 2, 4].into_iter().collect();
        assert_eq!(
            blank_lines_between(&lines, &marked, "+"),
            [1, 3].into_iter().collect()
        );
        // (Two moves' lines, each marked by itself: no blank line between
        // them is either's.)
        let first: BTreeSet<usize> = [0, 2].into_iter().collect();
        let second: BTreeSet<usize> = [4, 6].into_iter().collect();
        assert_eq!(
            blank_lines_between(&lines, &first, "+"),
            [1].into_iter().collect()
        );
        assert_eq!(
            blank_lines_between(&lines, &second, "+"),
            [5].into_iter().collect()
        );
        // (A kept blank line keeps them apart, and a non-blank line.)
        let marked: BTreeSet<usize> = [6, 8].into_iter().collect();
        assert!(blank_lines_between(&lines, &marked, "+").is_empty());
        let marked: BTreeSet<usize> = [0, 4].into_iter().collect();
        assert!(blank_lines_between(&lines, &marked, "+").is_empty());
    }

    /// A change's words which the other side doesn't have are marked in its
    /// lines' HTML (around their tags, whose attributes can have `>`), each
    /// line's words with its own line's; but not a rewrite's, nor a long
    /// line's.
    #[test]
    fn test_mark_word_changes() {
        let mut lines = vec![
            hunk_line(" ", "int f() {", None),
            hunk_line(
                "-",
                "  return foo(a, b);",
                Some(
                    r#"  <span class="syn_reserved">return</span> <span data-symbols="F_foo">foo</span>(a, b);"#,
                ),
            ),
            hunk_line(
                "+",
                "  return bar(a, b, c);",
                Some(
                    r#"  <span class="syn_reserved">return</span> <span data-symbols="F_<T_X>_bar">bar</span>(a, b, c);"#,
                ),
            ),
            hunk_line(" ", "}", None),
        ];
        mark_word_changes(&mut lines);
        assert_eq!(
            lines[1].then_html.as_deref(),
            Some(
                r#"  <span class="syn_reserved">return</span> <span data-symbols="F_foo"><mark class="tr-word-removed">foo</mark></span>(a, b);"#
            )
        );
        assert_eq!(
            lines[2].now_html.as_deref(),
            Some(
                r#"  <span class="syn_reserved">return</span> <span data-symbols="F_<T_X>_bar"><mark class="tr-word-added">bar</mark></span>(a, b<mark class="tr-word-added">, c</mark>);"#
            )
        );
        assert_eq!(lines[0].then_html, None, "(kept lines aren't marked)");

        // A change of two lines, and an entity.
        let mut two = vec![
            hunk_line("-", "a = f(1);", None),
            hunk_line("-", "if (a < b)", None),
            hunk_line("+", "a = f(1, x);", None),
            hunk_line("+", "if (a <= b)", None),
        ];
        mark_word_changes(&mut two);
        assert_eq!(two[0].then_html, None, "(nothing of it is removed)");
        assert_eq!(two[1].then_html, None);
        assert_eq!(
            two[2].now_html.as_deref(),
            Some(r#"a = f(1<mark class="tr-word-added">, x</mark>);"#)
        );
        assert_eq!(
            two[3].now_html.as_deref(),
            Some(r#"if (a &lt;<mark class="tr-word-added">=</mark> b)"#)
        );

        // A re-indented line's change of indentation is marked (at its start,
        // on the longer side), as D347317's line moved into an `if` was, its
        // words all the same; and with its words' marks.
        let mut indented = vec![
            hunk_line("-", "    fprintf(stderr, x);", None),
            hunk_line("-", "      return false;", None),
            hunk_line("-", "  a = f(1);", None),
            hunk_line("+", "      fprintf(stderr, x);", None),
            hunk_line("+", "  return false;", None),
            hunk_line("+", "    a = f(1, x);", None),
        ];
        mark_word_changes(&mut indented);
        assert_eq!(indented[0].then_html, None, "(nothing of it is removed)");
        assert_eq!(
            indented[3].now_html.as_deref(),
            Some(r#"<mark class="tr-indent-added">  </mark>    fprintf(stderr, x);"#)
        );
        assert_eq!(
            indented[1].then_html.as_deref(),
            Some(r#"<mark class="tr-indent-removed">    </mark>  return false;"#)
        );
        assert_eq!(indented[4].now_html, None);
        assert_eq!(
            indented[5].now_html.as_deref(),
            Some(
                r#"<mark class="tr-indent-added">  </mark>  a = f(1<mark class="tr-word-added">, x</mark>);"#
            )
        );
        assert!(
            !indented[3].all_marked,
            "(a line only re-indented isn't all marked)"
        );
        // (A re-wrapped line, whose first word the diff matched past the
        // first of a line on the other side: its indentation against that
        // line's, as PR 1161's unindented match arm, whose `| C` moved to
        // the end of the line before.)
        let mut rewrapped = vec![
            hunk_line("-", "        A | B", None),
            hunk_line("-", "        | C | D => None,", None),
            hunk_line("+", "    A | B | C", None),
            hunk_line("+", "    | D => None,", None),
        ];
        mark_word_changes(&mut rewrapped);
        assert!(
            rewrapped[0]
                .then_html
                .as_deref()
                .is_some_and(|html| html
                    .starts_with(r#"<mark class="tr-indent-removed">    </mark>    A | B"#)),
            "{:?}",
            rewrapped[0].then_html
        );
        assert!(
            rewrapped[1]
                .then_html
                .as_deref()
                .is_some_and(|html| html
                    .starts_with(r#"<mark class="tr-indent-removed">    </mark>    | C"#)),
            "{:?}",
            rewrapped[1].then_html
        );
        assert!(
            !rewrapped[3]
                .now_html
                .as_deref()
                .unwrap_or_default()
                .contains("tr-indent"),
            "(less indented than the line its first word was in: unmarked) {:?}",
            rewrapped[3].now_html
        );
        // (Tabs for spaces: both sides' indentation.)
        let mut tabs = vec![
            hunk_line("-", "  f();", None),
            hunk_line("+", "\t\tf();", None),
        ];
        mark_word_changes(&mut tabs);
        assert_eq!(
            tabs[0].then_html.as_deref(),
            Some(r#"<mark class="tr-indent-removed">  </mark>f();"#)
        );
        assert_eq!(
            tabs[1].now_html.as_deref(),
            Some("<mark class=\"tr-indent-added\">\t\t</mark>f();")
        );

        // A rewrite isn't marked.
        let mut rewrite = vec![
            hunk_line("-", "int x = 1;", None),
            hunk_line("+", "return compute(y);", None),
        ];
        mark_word_changes(&mut rewrite);
        assert_eq!(
            (rewrite[0].then_html.clone(), rewrite[1].now_html.clone()),
            (None, None)
        );

        // Nor a change with a long line's note.
        let note = format!(
            "{}A line of 2,001 characters, too long to show here</span>",
            crate::file_format::chunked_gzip::LONG_LINE_NOTE
        );
        let mut long = vec![
            hunk_line("-", "x = 1;", Some(&note)),
            hunk_line("+", "x = 2;", None),
        ];
        mark_word_changes(&mut long);
        assert_eq!(long[1].now_html, None);

        // Rewritten text's matches between its changes, but no more than the
        // changes on either side (a space, a word), are marked with them,
        // rather than being gaps in its marks (as in 3a8929b00d5e's
        // Client::Navigate), and a line all of whose words are marked says
        // so; but an edit's own words, amid more that it keeps, are islands.
        let mut rewritten = vec![
            hunk_line("-", "  nsCString baseURL;", None),
            hunk_line("-", "  nsresult rv = GetSpec(baseURL);", None),
            hunk_line(
                "+",
                "  // There is an edge case for view-source urls here,",
                None,
            ),
            hunk_line(
                "+",
                "  // since the baseURL is involved while creating them.",
                None,
            ),
            hunk_line("+", "  nsresult rv = GetSpec(spec);", None),
        ];
        mark_word_changes(&mut rewritten);
        assert_eq!(
            rewritten[3].now_html.as_deref(),
            Some(
                r#"  <mark class="tr-word-added">// since the baseURL is involved while creating them.</mark>"#
            ),
            "the word it shares with the removed lines too (but not its indentation)"
        );
        assert_eq!(
            rewritten[2].now_html.as_deref(),
            Some(
                r#"  <mark class="tr-word-added">// There is an edge case for view-source urls here,</mark>"#
            ),
            "and the spaces between its marks"
        );
        assert!(rewritten[2].all_marked && rewritten[3].all_marked && rewritten[0].all_marked);
        assert_eq!(
            rewritten[4].now_html.as_deref(),
            Some(r#"  nsresult rv = GetSpec(<mark class="tr-word-added">spec</mark>);"#),
            "An edit's word is an island"
        );
        assert_eq!(
            rewritten[1].then_html.as_deref(),
            Some(r#"  nsresult rv = GetSpec(<mark class="tr-word-removed">baseURL</mark>);"#)
        );
        assert!(!rewritten[4].all_marked && !rewritten[1].all_marked);
        assert!(
            side_html(&rewritten, false, "0:n:a.cpp", "0:o:a.cpp")
                .contains("tr-added tr-all-marked"),
            "(as its row says)"
        );

        // But what a line keeps before its changes isn't marked, though more
        // changes after it than it keeps, and the lines before it change.
        let mut kept = vec![
            hunk_line("-", "  nsCString baseURL;", None),
            hunk_line("-", "  nsresult rv = GetSpec(baseURL);", None),
            hunk_line(
                "+",
                "  // There is an edge case for view-source urls here,",
                None,
            ),
            hunk_line(
                "+",
                "  // since the baseURL is involved while creating them.",
                None,
            ),
            hunk_line(
                "+",
                "  nsresult rv = NS_NewURI(getter_AddRefs(uri), spec);",
                None,
            ),
        ];
        mark_word_changes(&mut kept);
        let html = kept[4].now_html.clone().unwrap_or_default();
        assert!(
            html.starts_with("  nsresult rv = <mark") && !kept[4].all_marked,
            "{}",
            html
        );
        assert!(kept[3].all_marked, "{:?}", kept[3].now_html);
    }

    #[test]
    fn test_pair_lines_and_phantom_indents() {
        let numbered = |kind: &str, text: &str, n: u32| HunkLine {
            old: (kind == "-").then_some(n),
            new: (kind == "+").then_some(n),
            ..hunk_line(kind, text, None)
        };
        // (Each changed line's lines on the other side with its words: two
        // lines joined into one, each of whose words went to it, and a line
        // kept as it was below them.)
        let mut joined = vec![
            numbered("-", "let a = first(x);", 10),
            numbered("-", "let b = second(y);", 11),
            numbered("-", "unrelated();", 12),
            numbered("+", "let (a, b) = (first(x), second(y));", 20),
            numbered("+", "  unrelated();", 21),
        ];
        mark_word_changes(&mut joined);
        assert_eq!(joined[3].pair_lines, vec![10, 11]);
        assert_eq!(joined[0].pair_lines, vec![20]);
        assert_eq!(joined[1].pair_lines, vec![20]);
        assert_eq!(joined[2].pair_lines, vec![21]);
        assert_eq!(joined[4].pair_lines, vec![12]);

        // (A blank line among lines whose indentation is removed has a
        // phantom mark, as wide as the narrower of theirs; one past their
        // last doesn't.)
        let mut dedented = vec![
            numbered("-", "        foo();", 1),
            numbered("-", "", 2),
            numbered("-", "      bar();", 3),
            numbered("-", "", 4),
            numbered("+", "    foo();", 1),
            numbered("+", "", 2),
            numbered("+", "    bar();", 3),
            numbered("+", "", 4),
        ];
        mark_word_changes(&mut dedented);
        let then = dedented[1].then_html.as_deref().unwrap_or("");
        assert!(
            then.starts_with(r#"<mark class="tr-indent-removed tr-indent-phantom" title="This is a blank line and has no whitespace"#)
                && then.contains(">  </mark>"),
            "{}",
            then
        );
        assert_eq!(dedented[3].then_html, None);
        assert_eq!(
            dedented[0].then_html.as_deref(),
            Some(r#"<mark class="tr-indent-removed">    </mark>    foo();"#)
        );
    }

    #[test]
    fn test_landings() {
        assert_eq!(
            reland_key("Bug 1417837 part 4: Move narrate stuff to toolkit. r=Gijs"),
            reland_key("Bug 1417837 - Part 4: Move narrate stuff to toolkit r=Gijs,mconley")
        );
        assert_ne!(
            reland_key("Bug 1 part 4: Fix"),
            reland_key("Bug 1 part 5: Fix")
        );
        let commit = |rev: &str, summary: &str, backs_out: &[&str]| {
            (
                rev.to_string(),
                summary.to_string(),
                !backs_out.is_empty(),
                backs_out
                    .iter()
                    .map(|rev| rev.to_string())
                    .collect::<Vec<_>>(),
                None,
            )
        };
        // (Two patches land, are backed out, land again with a third, which
        // alone is backed out and lands again.)
        let commits = vec![
            commit("a1", "Bug 1 part 1: A. r=x", &[]),
            commit("b1", "Bug 1 part 2: B. r=x", &[]),
            commit(
                "x",
                "Backed out 2 changesets (bug 1) for failures",
                &["a1", "b1"],
            ),
            commit("a2", "Bug 1 part 1: A. r=x", &[]),
            commit("b2", "Bug 1 - Part 2: B r=x,y", &[]),
            commit("c2", "Bug 1 part 3: C. r=x", &[]),
            commit("y", "Backed out changeset c2 (bug 1) for leaks", &["c2"]),
            commit("c3", "Bug 1 part 3: C. r=x", &[]),
        ];
        let (finals, landed) = landings(&commits).expect("it bounced");
        assert_eq!(finals, vec![3, 4, 7]);
        assert_eq!((landed.backouts, landed.landings), (2, 3));
        assert_eq!(
            landed.versions,
            vec![
                (2, vec![("a1".to_string(), 1)]),
                (2, vec![("b1".to_string(), 1)]),
                (3, vec![("c2".to_string(), 2)]),
            ]
        );
        // (None without a backout of the page's commits, nor if they're all
        // backed out.)
        assert!(landings(&commits[..2]).is_none());
        assert!(landings(&commits[..3]).is_none());

        // (By their Phabricator revisions, if they link them: a part
        // reworded on its relanding is the same patch, and two of one
        // summary but different revisions aren't.)
        let phab = |rev: &str, summary: &str, backs_out: &[&str], revision: u64| {
            let mut commit = commit(rev, summary, backs_out);
            commit.4 = Some(revision).filter(|_| backs_out.is_empty());
            commit
        };
        let commits = vec![
            phab("a1", "Bug 1 part 1: Add the thing. r=x", &[], 101),
            phab("b1", "Bug 1 part 2: Use it. r=x", &[], 102),
            phab("x", "Backed out 2 changesets (bug 1)", &["a1", "b1"], 0),
            phab(
                "a2",
                "Bug 1 part 1: Add the thing, carefully. r=x",
                &[],
                101,
            ),
            phab("b2", "Bug 1 part 2: Use it. r=x", &[], 202),
        ];
        let (finals, landed) = landings(&commits).expect("it bounced");
        assert_eq!(finals, vec![3, 4]);
        assert_eq!(
            landed.versions,
            vec![(2, vec![("a1".to_string(), 1)]), (2, vec![])]
        );
    }

    #[test]
    fn test_moved_source_clusters() {
        let line = |kind: &str, text: &str| HunkLine {
            kind: kind.to_string(),
            text: text.to_string(),
            ..Default::default()
        };
        // (Line 0 gave a token, then 20 removed lines another move took, then
        // lines 21-24 most of them.)
        let mut lines = vec![line("-", "let path = doc.path;")];
        lines.extend((0..20).map(|i| line("-", &format!("other_{}();", i))));
        lines.extend((0..4).map(|i| line("-", &format!("moved_{}();", i))));
        let mut tokens: BTreeMap<usize, u32> = BTreeMap::new();
        tokens.insert(0, 2);
        for l in 21..25 {
            tokens.insert(l, 10);
        }
        assert_eq!(moved_source_clusters(&lines, &tokens), vec![(21, 24)]);
        // (Unless it gave enough of them, as a cluster of its own.)
        tokens.insert(0, 20);
        assert_eq!(
            moved_source_clusters(&lines, &tokens),
            vec![(0, 0), (21, 24)]
        );
        // (Sources a few lines apart, and blank lines, stay together.)
        let mut near = vec![
            line("-", "a();"),
            line("-", ""),
            line("-", "b();"),
            line("-", "c();"),
        ];
        near.push(line("-", "d();"));
        let near_tokens: BTreeMap<usize, u32> = [(0, 5), (4, 5)].into_iter().collect();
        assert_eq!(moved_source_clusters(&near, &near_tokens), vec![(0, 4)]);
    }

    #[test]
    fn test_rename_rivals() {
        let file = |path: &str, old: Option<&str>, status: &str| ReviewFile {
            id: format!("f:r:{}", path),
            path: path.to_string(),
            old_path: old.map(str::to_string),
            status: status.to_string(),
            path_kind: "normal".to_string(),
            subsystem: None,
            defs: vec![],
            hunks: vec![],
            truncated: false,
            removed: None,
            rivals: None,
            rival_of: None,
            old_defs: vec![],
            reorders: vec![],
        };
        let mut patches = vec![ReviewPatch {
            id: "p:r".to_string(),
            parent: Some("base".to_string()),
            rev: "r".to_string(),
            files: vec![
                file("Cargo.lock", Some("wasm/Cargo.lock"), "renamed"),
                file("tools/Cargo.lock", None, "removed"),
                file("other.txt", None, "removed"),
            ],
            ..Default::default()
        }];
        let big: String = (0..10).map(|i| format!("package {}\n", i)).collect();
        let small = "package 0\npackage 1\n".to_string();
        let texts: BTreeMap<(String, String), Option<String>> = [
            (
                ("r".to_string(), "Cargo.lock".to_string()),
                Some(big.clone()),
            ),
            (
                ("base".to_string(), "wasm/Cargo.lock".to_string()),
                Some(small),
            ),
            (
                ("base".to_string(), "tools/Cargo.lock".to_string()),
                Some(big),
            ),
        ]
        .into_iter()
        .collect();
        add_rename_rivals(&mut patches, &texts);
        let rivals = patches[0].files[0].rivals.clone().expect("rivals");
        assert_eq!((rivals.lines, rivals.from.lines), (10, 2));
        assert!(rivals.from.alike < 0.5, "{}", rivals.from.alike);
        assert_eq!(rivals.removed.len(), 1);
        assert_eq!(
            (rivals.removed[0].path.as_str(), rivals.removed[0].lines),
            ("tools/Cargo.lock", 10)
        );
        assert_eq!(rivals.removed[0].alike, 1.0);
        assert_eq!(
            patches[0].files[1]
                .rival_of
                .as_ref()
                .map(|(path, _)| path.as_str()),
            Some("Cargo.lock")
        );
        assert!(patches[0].files[2].rival_of.is_none());
        let html = file_status_html(&patches[0], &patches[0].files[0]);
        assert!(
            html.contains("(10 lines, ") && html.contains("% alike its 2 lines; the patch also removes <code>tools/Cargo.lock</code>: 10 lines, identical)"),
            "{}",
            html
        );
        let removed = file_status_html(&patches[0], &patches[0].files[1]);
        assert!(removed.contains("(10 lines; the patch renames another file to <code>Cargo.lock</code> instead, identical to this one)"), "{}", removed);
    }

    const DIFF: &str = "diff --git a.cpp a.cpp
index 1111111..2222222 100644
--- a.cpp
+++ a.cpp
@@ -1,4 +1,5 @@ namespace a {
 int f() {
-  return 1;
+  int x = 2;
+  return x;
 }

diff --git \"b c.h\" \"b c.h\"
new file mode 100644
index 0000000..3333333
--- /dev/null
+++ \"b c.h\"
@@ -0,0 +1,2 @@
+// b
+int g();
diff --git old.txt new.txt
similarity index 90%
rename from old.txt
rename to new.txt
diff --git img.png img.png
index 4444444..5555555 100644
Binary files img.png and img.png differ
";

    #[test]
    fn test_parse_diff() {
        let files = parse_diff(DIFF);
        assert_eq!(files.len(), 4);
        assert_eq!(files[0].path, "a.cpp");
        assert_eq!(files[0].status, "changed");
        let hunk = &files[0].hunks[0];
        assert_eq!(hunk.lines.len(), 5);
        assert_eq!(hunk.lines[1].kind, "-");
        assert_eq!((hunk.lines[1].old, hunk.lines[1].new), (Some(2), None));
        assert_eq!((hunk.lines[3].old, hunk.lines[3].new), (None, Some(3)));
        assert_eq!((hunk.lines[4].old, hunk.lines[4].new), (Some(3), Some(4)));
        assert_eq!(hunk.new_range(), Some((2, 3)));
        assert_eq!(hunk.old_range(), Some((2, 2)));
        assert_eq!(files[1].path, "b c.h");
        assert_eq!(files[1].status, "added");
        assert_eq!(files[1].hunks[0].lines[0].new, Some(1));
        assert_eq!(files[2].path, "new.txt");
        assert_eq!(files[2].old_path.as_deref(), Some("old.txt"));
        assert_eq!(files[2].status, "renamed");
        assert_eq!(files[3].status, "binary");
    }

    /// A commit's files as its history pairs them (see `history_paired`): a
    /// copy of a file it doesn't change, files whose contents it swaps, and a
    /// rename git found too; the others are as git shows them.
    #[test]
    fn test_history_paired() {
        let file = |path: &str, status: &str| FileDiff {
            path: path.to_string(),
            status: status.to_string(),
            hunks: vec![Hunk::default()],
            ..FileDiff::default()
        };
        let files = vec![
            file("dom/Inner.cpp", "added"),
            file("gfx/Child.h", "changed"),
            file("gfx/Parent.h", "changed"),
            file("new.txt", "added"),
            file("old.txt", "removed"),
            file("plain.cpp", "changed"),
        ];
        let continued_from = |path: &str| -> Option<String> {
            match path {
                "dom/Inner.cpp" => Some("dom/Window.cpp"),
                "gfx/Child.h" => Some("gfx/Parent.h"),
                "gfx/Parent.h" => Some("gfx/Child.h"),
                "new.txt" => Some("old.txt"),
                _ => None,
            }
            .map(str::to_string)
        };
        // (Identical files' changes are none.)
        let pair_diff = |old: &str, _path: &str| -> Option<FileDiff> {
            (old != "dom/Window.cpp").then(|| FileDiff {
                hunks: vec![Hunk::default(), Hunk::default()],
                ..FileDiff::default()
            })
        };
        let paired = history_paired(files, &continued_from, &pair_diff);
        let summary: Vec<(&str, Option<&str>, &str, usize)> = paired
            .iter()
            .map(|f| {
                (
                    f.path.as_str(),
                    f.old_path.as_deref(),
                    f.status.as_str(),
                    f.hunks.len(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("dom/Inner.cpp", Some("dom/Window.cpp"), "copied", 0),
                ("gfx/Child.h", Some("gfx/Parent.h"), "renamed", 2),
                ("gfx/Parent.h", Some("gfx/Child.h"), "renamed", 2),
                ("new.txt", Some("old.txt"), "renamed", 2),
                ("plain.cpp", None, "changed", 1),
            ]
        );
    }

    #[test]
    fn test_message_refs() {
        let (bugs, phab) = message_refs(
            "Bug 2090040 - Use nsIPrincipal. r?#ipc-reviewers",
            "Bug 2090040 - Use nsIPrincipal.\n\nDifferential Revision: https://phabricator.services.mozilla.com/D271234\n",
        );
        assert_eq!(bugs, vec![2090040]);
        assert_eq!(phab, Some(271234));
    }

    fn patch(rev: &str, files: &[&str], bug: u64, lines: u32) -> ReviewPatch {
        ReviewPatch {
            id: format!("p:{}", rev),
            rev: rev.to_string(),
            shown: None,
            parent: None,
            summary: String::new(),
            message: String::new(),
            author: String::new(),
            date: String::new(),
            backout: false,
            bugs: vec![bug],
            phab: None,
            files: files
                .iter()
                .map(|path| ReviewFile {
                    id: format!("f:{}:{}", rev, path),
                    path: path.to_string(),
                    old_path: None,
                    status: "changed".to_string(),
                    path_kind: "normal".to_string(),
                    subsystem: None,
                    defs: vec![],
                    hunks: vec![ReviewHunk {
                        id: String::new(),
                        def: None,
                        section: Section::Uses,
                        lines: vec![],
                        // (The patch's lines, across its files.)
                        added: lines / files.len() as u32,
                        removed: 0,
                        moved: vec![],
                        moved_to: vec![],
                        diff_hunk: 0,
                        expand_before: vec![],
                        expand_after: vec![],
                        beyond_before: 0,
                        beyond_after: 0,
                        continues_before: None,
                        continues_after: None,
                        changed_later: vec![],
                        folded_into_move: false,
                        renames_only: vec![],
                    }],
                    truncated: false,
                    removed: None,
                    rivals: None,
                    rival_of: None,
                    old_defs: vec![],
                    reorders: vec![],
                })
                .collect(),
            files_left_out: 0,
            evolutions: vec![],
            renames: vec![],
            name_counts: vec![],
        }
    }

    /// A patch's commit message after its summary (without its Phabricator
    /// trailer), and its files renamed or copied without changes, which its
    /// sections don't have: swapped files say so.
    #[test]
    fn test_patch_message_and_unchanged_files() {
        assert_eq!(
            message_body(
                "Swap the GPU actor file names\n\nNo changes to file contents are made\n\nDifferential Revision: https://phabricator.services.mozilla.com/D1\n"
            ),
            "No changes to file contents are made"
        );
        assert_eq!(message_body("Just a summary"), "");
        // (Phabricator's template, as try pushes of revisions' diffs have
        // it: only its fields with values, its summary's without its label;
        // none, if none has one, as D347450's try push's.)
        assert_eq!(
            message_body(
                "Bug 2095187 - Add a moz-ai: URL scheme - part 1\n\nSummary:\n\n\nTest Plan:\n\n\nReviewers: \n\nSubscribers:\n\nBug #: 2095187\nDifferential Diff: PHID-DIFF-rm7qzffgctnypzx4xfgh"
            ),
            ""
        );
        assert_eq!(
            message_body(
                "Bug 1 - Set the GC parameters for workers\n\nSummary:\nThese weren't set for workers.\n\nThis adds prefs for them.\n\n\nTest Plan: ./mach test dom/workers\n\nReviewers: jonco\n\nSubscribers: a, b\n\nBug #: 1\n\nDepends on D2\n\nDifferential Diff: PHID-DIFF-x\nDifferential Revision: https://phabricator.services.mozilla.com/D3"
            ),
            "These weren't set for workers.\n\nThis adds prefs for them.\n\nTest Plan: ./mach test dom/workers\n\nReviewers: jonco"
        );
        // (Its bug, from its bug field, if its summary names none.)
        assert_eq!(
            message_refs("Add a moz-ai: URL scheme", "Add a moz-ai: URL scheme\n\nSummary:\n\nBug #: 2095187\nDifferential Diff: PHID-DIFF-x").0,
            vec![2095187]
        );
        let mut swap = patch("ssss", &["gfx/Child.cpp"], 3, 2);
        swap.message = "No changes to file contents are made <b>".to_string();
        swap.files[0].status = "renamed".to_string();
        swap.files[0].old_path = Some("gfx/Parent.cpp".to_string());
        for (path, old, status) in [
            ("gfx/Child.h", "gfx/Parent.h", "renamed"),
            ("gfx/Parent.h", "gfx/Child.h", "renamed"),
            ("dom/Inner.h", "dom/Window.h", "copied"),
        ] {
            swap.files.push(ReviewFile {
                id: format!("f:ssss:{}", path),
                path: path.to_string(),
                old_path: Some(old.to_string()),
                status: status.to_string(),
                hunks: vec![],
                ..swap.files[0].clone()
            });
        }
        let view = ReviewView {
            push: "ssss".to_string(),
            key: String::new(),
            indices: vec![],
            patches: vec![swap],
            groups: vec![],
            task_selections: 0,
            truncated: false,
            semantic_head: None,
            semantic_failure: None,
            semantic_trunk: None,
            landed: vec![],
            slicing: None,
            sym_infos: None,
            blame_infos: vec![],
            later: vec![],
            moved: vec![],
            moved_to: vec![],
            block_sym_info: None,
            landed_of: None,
            semantic_pending: None,
        };
        let html = patch_html("tests", &view, 0);
        assert!(html.contains(
            r#"<span class="tr-evolutions-head">Commit message</span><div class="tr-patch-message">No changes to file contents are made &lt;b&gt;</div>"#
        ));
        assert!(
            html.contains(r##"</span> <a class="tr-hash tr-hash-label" href="#tr-patch-1" title="A link to this patch""##)
                && html.contains(r#"<span class="tr-patch-n">Patch 1 of "#),
            "{}",
            html
        );
        assert!(html.contains("Renamed or copied without changes"));
        assert!(html.contains(
            r#"gfx/Child.h</a> <span class="tr-file-status">swapped with gfx/Parent.h</span>"#
        ));
        assert!(html.contains(
            r#"gfx/Parent.h</a> <span class="tr-file-status">swapped with gfx/Child.h</span>"#
        ));
        assert!(html.contains(
            r#"dom/Inner.h</a> <span class="tr-file-status">copied from dom/Window.h</span>"#
        ));
        // (A changed file's heading, in its section.)
        assert!(
            html.contains(r#"<span class="tr-file-status">renamed from gfx/Parent.cpp</span>"#)
        );
        assert!(!html.contains("It changes no text."));
    }

    #[test]
    fn test_group_slicings() {
        // (Two patches in two groups: the first changes A::f in a.cpp, and
        // the second b.cpp.)
        let mut first = patch("aaaa", &["a.cpp"], 1, 10);
        first.files[0].defs.push(ReviewDef {
            id: "d:aaaa:a.cpp:A::f".to_string(),
            pretty: "A::f".to_string(),
            name: "f".to_string(),
            kind: "method".to_string(),
            level: "function".to_string(),
            parent: None,
            status: "changed".to_string(),
            decl: false,
            replaces: vec![],
        });
        let view = ReviewView {
            push: "bbbb".to_string(),
            key: String::new(),
            indices: vec![],
            patches: vec![first, patch("bbbb", &["b.cpp"], 2, 10)],
            groups: vec![],
            task_selections: 0,
            truncated: false,
            semantic_head: None,
            semantic_failure: None,
            semantic_trunk: None,
            landed: vec![],
            slicing: None,
            sym_infos: None,
            blame_infos: vec![],
            later: vec![],
            moved: vec![],
            moved_to: vec![],
            block_sym_info: None,
            landed_of: None,
            semantic_pending: None,
        };
        // (The first's commit rebased is "rrrr"; what the push removes from
        // a.cpp has no commits.)
        let slicing: crate::dataflow::slice::Slicing = serde_json::from_value(json!({
            "units": [
                {"id": 0, "path": "a.cpp", "lines": [3], "func": "A::f", "func_sym": "_ZN1A1fEv",
                 "class": "T_A", "commits": ["rrrr"], "keys": [], "text": ["  x = 1;"]},
                {"id": 1, "path": "b.cpp", "lines": [7], "func": "g", "commits": ["bbbb"],
                 "keys": [], "text": ["  g();"]},
                {"id": 2, "path": "a.cpp", "lines": [9], "removed": true, "keys": [], "text": ["old();"]},
                {"id": 3, "path": "a.cpp", "lines": [3], "func": "A::f", "removed": true,
                 "commits": ["rrrr"], "keys": [], "text": ["  x = 0;"]},
            ],
            "links": [
                {"from": 0, "to": 1, "why": "field mX"},
                {"from": 1, "to": 0, "why": "function _ZN1A1fEv"},
                {"from": 0, "to": 2, "why": "local V_1"},
                {"from": 3, "to": 1, "why": "field mY"},
                {"from": 3, "to": 0, "why": "flows: x"},
            ],
            "clusters": [[0, 1, 2]],
            "notes": [],
        }))
        .unwrap();
        let rebased: BTreeMap<String, String> = [("rrrr".to_string(), "aaaa".to_string())]
            .into_iter()
            .collect();
        let groups = group_slicings(&view, &slicing, &rebased);
        assert_eq!(groups.len(), 2);
        // The first's: its units (A::f's, by its rebased commit, under its
        // definition, what it removes and adds of it one node; and what it
        // removes from its file), then the second group's neighbor.
        let first = &groups[0];
        let labels: Vec<&str> = first.nodes.iter().map(|n| n.label.as_str()).collect();
        assert_eq!(labels, vec!["A::f", "a.cpp", "g"]);
        assert_eq!(first.nodes[0].part.as_deref(), Some("d:aaaa:a.cpp:A::f"));
        assert_eq!(first.nodes[0].scope.as_deref(), Some("A"));
        assert_eq!(first.nodes[0].change, "changed");
        assert_eq!(first.nodes[0].text, vec!["  x = 1;"]);
        assert_eq!(first.nodes[0].old_text, vec!["  x = 0;"]);
        assert_eq!(first.nodes[1].part.as_deref(), Some("f:aaaa:a.cpp"));
        assert_eq!(first.nodes[1].change, "removed");
        assert_eq!(first.nodes[2].other, Some(1));
        // (A pair's links are one edge, with their reasons.)
        let edges: Vec<(usize, usize, Vec<String>)> = first
            .edges
            .iter()
            .map(|e| (e.from, e.to, e.why.clone()))
            .collect();
        assert_eq!(
            edges,
            vec![
                (0, 1, vec!["a local value".to_string()]),
                (
                    0,
                    2,
                    vec![
                        "the field mX".to_string(),
                        "calls or changes A::f".to_string(),
                        "the field mY".to_string()
                    ]
                ),
            ]
        );
        // The second's: its unit, and the first's neighbor.
        let second: Vec<(&str, Option<usize>)> = groups[1]
            .nodes
            .iter()
            .map(|n| (n.label.as_str(), n.other))
            .collect();
        assert_eq!(second, vec![("g", None), ("A::f", Some(0))]);

        // Its cards' lines: A::f's added line, and the likeliest lines on its
        // dataflow (of its unit's lines), from the head's file.
        let mut groups = groups;
        let lines = json!({
            "files": {"a.cpp": {
                "1": {"d": 0.5, "why": ["Carries x"]},
                "2": {"d": 1.0, "why": ["Writes x, which line 3 reads"]},
                "5": {"d": 0.7, "why": ["Not A::f's"]},
            }},
            "units": {"0": [1, 2], "1": [5]},
        });
        let text: BTreeMap<String, Vec<String>> = [(
            "a.cpp".to_string(),
            ["void A::f() {", "  int x;", "  x = 1;", "}", "g();"]
                .iter()
                .map(|line| line.to_string())
                .collect(),
        )]
        .into_iter()
        .collect();
        card_lines(&mut groups, &lines, &text);
        let card: Vec<(u32, &str, bool, Option<f32>)> = groups[0].nodes[0]
            .card
            .iter()
            .map(|line| (line.line, line.text.as_str(), line.added, line.d))
            .collect();
        assert_eq!(
            card,
            vec![
                (1, "void A::f() {", false, Some(0.5)),
                (2, "  int x;", false, Some(1.0)),
                (3, "  x = 1;", true, None),
            ]
        );
        // (Not what's removed, which isn't in the head.)
        assert!(groups[0].nodes[1].card.is_empty());
    }

    #[test]
    fn test_add_later_changes() {
        // (Patch 1 adds `x = 1;`, which patch 2 changes to `x = 2;`.)
        let line = |kind: &str, old: Option<u32>, new: Option<u32>, text: &str| HunkLine {
            kind: kind.to_string(),
            old,
            new,
            text: text.to_string(),
            ..Default::default()
        };
        let hunk = |id: &str, lines: Vec<HunkLine>| ReviewHunk {
            id: id.to_string(),
            def: None,
            section: Section::Uses,
            lines,
            added: 1,
            removed: 0,
            moved: vec![],
            moved_to: vec![],
            diff_hunk: 0,
            expand_before: vec![],
            expand_after: vec![],
            beyond_before: 0,
            beyond_after: 0,
            continues_before: None,
            continues_after: None,
            changed_later: vec![],
            folded_into_move: false,
            renames_only: vec![],
        };
        let mut first = patch("r1", &["a.cpp"], 1, 1);
        first.parent = Some("p0".to_string());
        first.files[0].hunks = vec![hunk(
            "h1",
            vec![
                line(" ", Some(1), Some(1), "a"),
                line("+", None, Some(2), "x = 1;"),
                line(" ", Some(2), Some(3), "b"),
            ],
        )];
        let mut second = patch("r2", &["a.cpp"], 1, 2);
        second.parent = Some("r1".to_string());
        second.files[0].hunks = vec![hunk(
            "h2",
            vec![
                line(" ", Some(1), Some(1), "a"),
                line("-", Some(2), None, "x = 1;"),
                line("+", None, Some(2), "x = 2;"),
                line(" ", Some(3), Some(3), "b"),
            ],
        )];
        let mut view = ReviewView {
            push: "r2".to_string(),
            key: String::new(),
            indices: vec![],
            patches: vec![first, second],
            groups: vec![],
            task_selections: 0,
            truncated: false,
            semantic_head: None,
            semantic_failure: None,
            semantic_trunk: None,
            landed: vec![],
            slicing: None,
            sym_infos: None,
            blame_infos: vec![],
            later: vec![],
            moved: vec![],
            moved_to: vec![],
            block_sym_info: None,
            landed_of: None,
            semantic_pending: None,
        };
        let texts: BTreeMap<(String, String), Option<String>> = [
            ("p0", "a\nb\n"),
            ("r1", "a\nx = 1;\nb\n"),
            ("r2", "a\nx = 2;\nb\n"),
        ]
        .into_iter()
        .map(|(rev, text)| {
            (
                (rev.to_string(), "a.cpp".to_string()),
                Some(text.to_string()),
            )
        })
        .collect();
        add_later_changes(&mut view, &texts);
        let lines = &view.patches[0].files[0].hunks[0].lines;
        assert_eq!(
            lines[1].later,
            Some(0),
            "patch 2 changes the line patch 1 adds"
        );
        assert_eq!(lines[0].later, None, "but not the lines around it");
        // (Its key in patch 2's parent, which its row names, the key of its
        // rows in its "Changed in" group and in patch 2's hunk.)
        assert_eq!(lines[1].later_line.as_deref(), Some("1:o:a.cpp:2"));
        assert!(
            side_html(lines, false, "0:n:a.cpp", "0:o:a.cpp").contains(
                r#"data-later="0" data-later-line="1:o:a.cpp:2" data-line="0:n:a.cpp:2""#
            )
        );
        assert!(
            later_html("tree", &view.patches[0].files[0].hunks[0]).contains(
                r#"class="source-line-with-number tr-line tr-removed" data-line="1:o:a.cpp:2""#
            )
        );
        assert_eq!(
            view.later,
            vec![LaterChange {
                patch: 1,
                element: element_id("h2", Section::Uses),
                lines: vec!["x = 2;".to_string()],
                removed: false,
            }]
        );
        // (And patch 2's own lines have no later changes.)
        assert!(
            view.patches[1].files[0].hunks[0]
                .lines
                .iter()
                .all(|l| l.later.is_none())
        );
        // (Below patch 1's hunk, patch 2's change of its line, as patch 2's
        // hunk has it, with its context.)
        let groups = &view.patches[0].files[0].hunks[0].changed_later;
        assert_eq!(groups.len(), 1, "{:?}", groups);
        let group = &groups[0];
        assert_eq!(
            (group.patch, group.element.clone(), group.first, group.last),
            (1, element_id("h2", Section::Uses), 2, 2)
        );
        assert_eq!(
            group
                .lines
                .iter()
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "x = 1;", "x = 2;", "b"]
        );
        assert!(view.patches[1].files[0].hunks[0].changed_later.is_empty());
    }

    /// Landed stacks' reviews' names: bugs' and Phabricator revisions', their
    /// pages' paths, and how they're named.
    #[test]
    fn test_landed_review_name() {
        assert_eq!(
            landed_review_name("bug/1975601").as_deref(),
            Some("bug/1975601")
        );
        assert_eq!(
            landed_review_name("phab/d123,D456").as_deref(),
            Some("phab/D123,D456")
        );
        assert_eq!(
            landed_review_name("PHAB/D123").as_deref(),
            Some("phab/D123")
        );
        for bad in [
            "bug/",
            "bug/12a",
            "bug/0",
            "phab/123",
            "phab/D",
            "github/7",
            "abcdef012345",
            "bug/1,2,3,4,5,6,7,8,9,10,11",
        ] {
            assert_eq!(landed_review_name(bad), None, "{}", bad);
        }
        assert_eq!(review_stack_path("bug/1975601"), "explore/bug/1975601");
        assert_eq!(review_stack_path("abcdef012345"), "try/hg/abcdef012345");
        assert_eq!(review_stack_path("github/7"), "try/github/7");
        assert_eq!(
            review_label("phab/D123,D456"),
            ("revisions".to_string(), "D123, D456".to_string())
        );
        assert_eq!(
            review_label("bug/1975601"),
            ("bug".to_string(), "1975601".to_string())
        );
        assert_eq!(
            review_label("abcdef0123456789"),
            ("try push".to_string(), "abcdef012345".to_string())
        );
        // (A push's, by its key.)
        assert_eq!(
            landed_review_name("push/Autoland-172898").as_deref(),
            Some("push/autoland-172898")
        );
        for bad in ["push/autoland", "push/172898", "push/autoland-1,autoland-2"] {
            assert_eq!(landed_review_name(bad), None, "{}", bad);
        }
        assert_eq!(
            review_stack_path("push/mozilla-central-41"),
            "explore/push/mozilla-central-41"
        );
        assert_eq!(
            review_label("push/autoland-172898"),
            ("autoland push".to_string(), "172898".to_string())
        );
    }

    /// The pushes a landed stack's commits landed in (see `LandedPush`), and
    /// its review's notes of them, and a push's review's note.
    #[test]
    fn test_landed_pushes() {
        let data = json!({"pushes": [
            {"key": "autoland-7", "repo": "integration/autoland", "id": 7,
             "pushed": "2026-12-12T12:43:54Z", "user": "lander@example.com",
             "tip": "o1", "hg_tip": "h1", "more": 0,
             "commits": [
                {"rev": "r1", "summary": "Bug 100 - Part 1", "bugs": ["100"], "phab": 5, "backout": false},
                {"rev": "r2", "summary": "Bug 100 - Part 2", "bugs": ["100"], "phab": 6, "backout": false},
                {"rev": "o1", "summary": "Bug 200 - Something else", "bugs": ["200"], "phab": 9, "backout": false}]},
            {"key": "autoland-8", "repo": "integration/autoland", "id": 8,
             "pushed": "2026-12-12T13:00:00Z", "user": "", "tip": "r3", "hg_tip": "", "more": 0,
             "commits": [{"rev": "r3", "summary": "Bug 100 - Part 3", "bugs": ["100"], "phab": null, "backout": false}]},
            // (A bounced landing's push, which the final landing isn't in.)
            {"key": "autoland-6", "repo": "integration/autoland", "id": 6,
             "pushed": "2026-12-11T12:00:00Z", "user": "", "tip": "x1", "hg_tip": "", "more": 0,
             "commits": [{"rev": "x1", "summary": "Bug 100 - Part 1", "bugs": ["100"], "phab": 5, "backout": false}]}
        ]});
        let stack: Vec<String> = ["r1", "r2", "r3"].map(String::from).to_vec();
        let mut pushes = landed_pushes(&data, &stack);
        assert_eq!(pushes.len(), 2);
        assert_eq!(pushes[0].revs, vec!["r1", "r2"]);
        assert_eq!(
            pushes[0]
                .others
                .iter()
                .map(|c| c.rev.as_str())
                .collect::<Vec<_>>(),
            vec!["o1"]
        );
        assert_eq!((pushes[0].phab, pushes[1].phab), (Some(5), None));
        pushes[0].lando = Some(crate::lando::LandoLanding {
            job: 12,
            url: "https://lando.example.com/landings/12".to_string(),
            requester: "lander@example.com".to_string(),
            others: vec![(10, "LANDED".to_string())],
            ..Default::default()
        });
        let mut view = ReviewView {
            push: "bug/100".to_string(),
            key: String::new(),
            indices: vec![],
            patches: stack
                .iter()
                .map(|rev| patch(rev, &["a.cpp"], 100, 1))
                .collect(),
            groups: vec![],
            task_selections: 0,
            truncated: false,
            semantic_head: None,
            semantic_failure: None,
            semantic_trunk: None,
            landed: vec![],
            slicing: None,
            sym_infos: None,
            blame_infos: vec![],
            later: vec![],
            moved: vec![],
            moved_to: vec![],
            block_sym_info: None,
            landed_of: Some(LandedOf {
                kind: "bug".to_string(),
                keys: vec!["100".to_string()],
                pushes: pushes.clone(),
                ..Default::default()
            }),
            semantic_pending: None,
        };
        let html = landed_notes_html("t", &view);
        assert!(html.contains("Its patches landed in 2 pushes:"), "{}", html);
        assert!(
            html.contains("<li>patches <a href=\"#tr-patch-1\">1</a>\u{2013}<a href=\"#tr-patch-2\">2</a> in <a class=\"tr-push-review\" href=\"/t/explore/push/autoland-7\">autoland push 7</a> on 2026-12-12 at 12:43 UTC, by lander@example.com, with 1 other commit (its review has them all)."),
            "{}",
            html
        );
        assert!(
            html.contains(r#"<a class="tr-push-treeherder" href="https://treeherder.mozilla.org/jobs?repo=autoland&amp;revision=h1">Treeherder's push</a>"#)
                && html.contains(r#"<a class="tr-push-pushlog" href="https://hg.mozilla.org/integration/autoland/pushloghtml?startID=6&amp;endID=7">its pushlog</a>"#)
                && html.contains(r#"<a class="tr-push-lando" href="https://lando.example.com/landings/12">Lando's landing job 12</a> (asked for by lander@example.com), besides its revision's other job, <a href="https://lando.example.com/landings/10">10</a> (landed)"#),
            "{}",
            html
        );
        assert!(
            html.contains(r#"<ul class="tr-push-others"><li><a href="/t/commit/o1">Bug 200 - Something else</a></li></ul>"#),
            "the other bug's patch: {}",
            html
        );
        assert!(
            html.contains("<li>patch <a href=\"#tr-patch-3\">3</a> in <a class=\"tr-push-review\" href=\"/t/explore/push/autoland-8\">autoland push 8</a> on 2026-12-12 at 13:00 UTC, on their own."),
            "{}",
            html
        );
        // (One push: said in one sentence.)
        view.landed_of.as_mut().unwrap().pushes.truncate(1);
        let one = landed_notes_html("t", &view);
        assert!(
            one.contains(r#"<div class="tr-note tr-landed-pushes">Its patches landed in <a class="tr-push-review""#),
            "{}",
            one
        );

        // (A push's review: what it is, and what its commits mention, by
        // bug.)
        let mut summaries = ["Bug 100 - Part 1", "Bug 200 - Else", "Bug 100 - Part 2"].iter();
        for patch in &mut view.patches {
            patch.summary = summaries.next().unwrap().to_string();
        }
        view.landed_of = Some(LandedOf {
            kind: "push".to_string(),
            keys: vec!["autoland-7".to_string()],
            pushes: pushes[..1].to_vec(),
            ..Default::default()
        });
        let note = landed_notes_html("t", &view);
        assert!(
            note.contains("The commits of autoland push 7 (pushed on 2026-12-12 at 12:43 UTC, by lander@example.com), in their order, each as it changed the files when it landed.  They mention <a class=\"tr-landed-key\" href=\"https://bugzilla.mozilla.org/show_bug.cgi?id=100\">bug 100</a> (patches <a href=\"#tr-patch-1\">1</a> and <a href=\"#tr-patch-3\">3</a>) and <a class=\"tr-landed-key\" href=\"https://bugzilla.mozilla.org/show_bug.cgi?id=200\">bug 200</a> (patch <a href=\"#tr-patch-2\">2</a>)."),
            "{}",
            note
        );
        assert!(
            note.contains(r#"href="/t/explore/push/autoland-7?view=outline">their overview</a>"#),
            "{}",
            note
        );
    }

    /// A later hunk's lines changing some lines: their change blocks, with a
    /// little context.
    #[test]
    fn test_later_window() {
        let line = |kind: &str, old: Option<u32>, text: &str| HunkLine {
            kind: kind.to_string(),
            old,
            text: text.to_string(),
            ..Default::default()
        };
        let lines = vec![
            line(" ", Some(1), "1"),
            line(" ", Some(2), "2"),
            line(" ", Some(3), "3"),
            line("-", Some(4), "4"),
            line("+", None, "4'"),
            line(" ", Some(5), "5"),
            line(" ", Some(6), "6"),
            line(" ", Some(7), "7"),
            line("-", Some(8), "8"),
            line("-", Some(9), "9"),
            line("+", None, "9'"),
            line(" ", Some(10), "10"),
        ];
        let texts = |positions: &[u32]| -> Vec<String> {
            later_window(&lines, &positions.iter().copied().collect())
                .iter()
                .map(|l| l.text.clone())
                .collect()
        };
        assert_eq!(texts(&[9]), vec!["6", "7", "8", "9", "9'", "10"]);
        assert_eq!(texts(&[4]), vec!["2", "3", "4", "4'", "5", "6"]);
        assert_eq!(
            texts(&[4, 8]),
            vec!["2", "3", "4", "4'", "5", "6", "7", "8", "9", "9'", "10"],
            "from the first's block to the last's"
        );
        assert!(texts(&[5]).is_empty(), "(a kept line isn't changed)");
    }

    /// A patch's added lines most of whose tokens were lines it removes in
    /// another file are moved from there (as one group, with a blank line
    /// between them, and their words' changes marked against where they were),
    /// but not a same hunk's edit, a line with new tokens, nor a lone `}`.
    #[test]
    fn test_add_moved_lines_prefers_own_file() {
        // (Copies of one file, a.h and b.h, from which a patch removes the
        // same lines (the same tokens, by their lineage), b.h moving them up,
        // in another diff hunk, as bug 1416384's patch 3's
        // nsGlobalWindowOuter.h moved its Cast, which nsGlobalWindowInner.h
        // removed too.)
        let run = |first: u32, last: u32| TokenRun {
            commit: "c0".to_string(),
            path: "w.h".to_string(),
            first,
            last,
        };
        let line = |kind: &str, n: u32, text: &str, tokens: Vec<TokenRun>| HunkLine {
            kind: kind.to_string(),
            old: Some(n).filter(|_| kind != "+"),
            new: Some(n).filter(|_| kind != "-"),
            text: text.to_string(),
            then_tokens: match kind {
                "-" => tokens.clone(),
                _ => vec![],
            },
            now_tokens: match kind {
                "+" => tokens,
                _ => vec![],
            },
            ..Default::default()
        };
        let hunk = |id: &str, diff_hunk: usize, lines: Vec<HunkLine>| ReviewHunk {
            id: id.to_string(),
            def: Some("d:Cast".to_string()),
            section: Section::Definitions,
            lines,
            added: 0,
            removed: 0,
            moved: vec![],
            moved_to: vec![],
            diff_hunk,
            expand_before: vec![],
            expand_after: vec![],
            beyond_before: 0,
            beyond_after: 0,
            continues_before: None,
            continues_after: None,
            changed_later: vec![],
            folded_into_move: false,
            renames_only: vec![],
        };
        let removal = |id: &str| {
            hunk(
                id,
                1,
                vec![line(
                    "-",
                    2007,
                    "  static Outer* Cast(nsPIDOMWindowOuter* aPIWin) {",
                    vec![run(30, 40)],
                )],
            )
        };
        let mut moving = patch("r1", &["a.h", "b.h"], 1, 1);
        moving.files[0].hunks = vec![removal("a-removal")];
        moving.files[1].hunks = vec![
            hunk(
                "b-addition",
                0,
                vec![line(
                    "+",
                    245,
                    "  static Outer* Cast(nsPIDOMWindowOuter* aPIWin) {",
                    vec![run(30, 40)],
                )],
            ),
            removal("b-removal"),
        ];
        let mut moved = vec![];
        let mut moved_to = vec![];
        add_moved_lines(&mut moved, &mut moved_to, &mut moving);
        assert_eq!(moved.len(), 1);
        assert_eq!((moved[0].path.as_str(), moved[0].first), ("b.h", 2007));
        assert!(moving.files[0].hunks[0].moved_to.is_empty());
        assert_eq!(moving.files[1].hunks[1].moved_to.len(), 1);
    }

    #[test]
    fn test_add_moved_lines_same_definition_parts() {
        // (A diff hunk's parts (see `split_hunk`): ToSupports's removal,
        // another definition's, and ToSupports's addition, its line taking
        // the removed one's tokens but one, past the other's change, as bug
        // 1416384's patch 3's nsGlobalWindowInner.h's; and v.h, a copy of the
        // same lineage, which removes the same tokens, as nsGlobalWindowOuter.h
        // did.)
        let run = |first: u32, last: u32| TokenRun {
            commit: "c0".to_string(),
            path: "w.h".to_string(),
            first,
            last,
        };
        let line = |kind: &str, n: u32, text: &str, tokens: Vec<TokenRun>| HunkLine {
            kind: kind.to_string(),
            old: Some(n).filter(|_| kind != "+"),
            new: Some(n).filter(|_| kind != "-"),
            text: text.to_string(),
            then_tokens: match kind {
                "-" => tokens.clone(),
                _ => vec![],
            },
            now_tokens: match kind {
                "+" => tokens,
                _ => vec![],
            },
            ..Default::default()
        };
        let hunk = |id: &str, def: &str, lines: Vec<HunkLine>| ReviewHunk {
            id: id.to_string(),
            def: Some(def.to_string()),
            section: Section::Definitions,
            lines,
            added: 0,
            removed: 0,
            moved: vec![],
            moved_to: vec![],
            diff_hunk: 7,
            expand_before: vec![],
            expand_after: vec![],
            beyond_before: 0,
            beyond_after: 0,
            continues_before: None,
            continues_after: None,
            changed_later: vec![],
            folded_into_move: false,
            renames_only: vec![],
        };
        let mut moving = patch("r1", &["v.h", "w.h"], 1, 1);
        moving.files[0].hunks = vec![hunk(
            "copy",
            "d:ToSupports",
            vec![
                line(
                    "-",
                    1987,
                    "ToSupports(nsGlobalWindow *p)",
                    vec![run(10, 16)],
                ),
                line("-", 1988, "{", vec![run(17, 17)]),
                line(
                    "-",
                    1989,
                    "  return static_cast<nsIDOMEventTarget*>(p);",
                    vec![run(18, 27)],
                ),
            ],
        )];
        moving.files[1].hunks = vec![
            hunk(
                "removal",
                "d:ToSupports",
                vec![
                    line(
                        "-",
                        1987,
                        "ToSupports(nsGlobalWindow *p)",
                        vec![run(10, 16)],
                    ),
                    line("-", 1988, "{", vec![run(17, 17)]),
                    line(
                        "-",
                        1989,
                        "  return static_cast<nsIDOMEventTarget*>(p);",
                        vec![run(18, 27)],
                    ),
                ],
            ),
            hunk(
                "other",
                "d:Outer",
                vec![line(
                    "-",
                    1999,
                    "class nsGlobalWindowOuter",
                    vec![run(40, 42)],
                )],
            ),
            hunk(
                "addition",
                "d:ToSupports",
                vec![
                    // (Its old nsGlobalWindowInner class's kept end, which
                    // the addition is past.)
                    HunkLine {
                        old: Some(2000),
                        ..line(" ", 1979, "};", vec![])
                    },
                    line(
                        "+",
                        1980,
                        "ToSupports(nsGlobalWindowInner *p)",
                        vec![run(10, 12), run(14, 16)],
                    ),
                    line("+", 1981, "{", vec![run(17, 17)]),
                    line(
                        "+",
                        1982,
                        "  return static_cast<nsIDOMEventTarget*>(p);",
                        vec![run(18, 27)],
                    ),
                ],
            ),
        ];
        let mut moved = vec![];
        let mut moved_to = vec![];
        add_moved_lines(&mut moved, &mut moved_to, &mut moving);
        let file = &moving.files[1];
        assert_eq!(
            file.hunks[2]
                .lines
                .iter()
                .map(|l| l.moved)
                .collect::<Vec<_>>(),
            vec![None, Some(0), Some(0), Some(0)],
            "moved past the other definition's change, within the diff hunk"
        );
        // (From its own file's removal: the copy's tokens are those its diff
        // hunk removes, so they're not a move's from the copy.)
        assert_eq!(moved.len(), 1);
        assert_eq!(
            (moved[0].path.as_str(), moved[0].first, moved[0].last),
            ("w.h", 1987, 1989)
        );
        assert!(moving.files[0].hunks[0].moved_to.is_empty());
        let group = &file.hunks[2].moved[0];
        assert_eq!(
            group.lines[3].now_html.as_deref(),
            Some(r#"ToSupports(<mark class="tr-word-added">nsGlobalWindowInner</mark> *p)"#),
            "its word changed against the removed one"
        );
        // (So the removal is folded into the move: see `fold_moved_removals`.)
        fold_moved_removals(&mut moved, &moved_to, &mut moving);
        assert!(moving.files[1].hunks[0].folded_into_move);
        assert!(!moving.files[1].hunks[1].folded_into_move);
        assert!(!moving.files[0].hunks[0].folded_into_move);

        // (But not where no kept line is between them: UseWidget's body
        // replaced by a shorter one, past a declaration added before it, in
        // one block of changes, as the trydelta tree's f00dfeedbeef's
        // user.cpp.)
        let kept = |old: u32, new: u32| HunkLine {
            old: Some(old),
            new: Some(new),
            ..line(" ", 0, "", vec![])
        };
        let mut editing = patch("r1", &["w.h"], 1, 1);
        editing.files[0].hunks = vec![
            hunk(
                "removal",
                "d:UseWidget",
                vec![
                    kept(5, 5),
                    line("-", 6, "int UseWidget() {", vec![run(10, 14)]),
                    line("-", 7, "  Widget widget(3);", vec![run(15, 20)]),
                    line("-", 8, "  return widget.Size();", vec![run(21, 28)]),
                    line("-", 9, "}", vec![run(29, 29)]),
                ],
            ),
            hunk(
                "declaration",
                "d:FrobbedSize",
                vec![line("+", 6, "int FrobbedSize(int aSize);", vec![])],
            ),
            hunk(
                "addition",
                "d:UseWidget",
                vec![
                    line(
                        "+",
                        7,
                        "int UseWidget() { return FrobbedSize(3); }",
                        vec![run(10, 14), run(21, 21), run(27, 29)],
                    ),
                    kept(10, 8),
                ],
            ),
        ];
        let mut moved = vec![];
        let mut moved_to = vec![];
        add_moved_lines(&mut moved, &mut moved_to, &mut editing);
        assert_eq!(
            editing.files[0].hunks[2].lines[0].moved, None,
            "edited where it was"
        );
        assert!(moved.is_empty());
    }

    #[test]
    fn test_add_moved_lines() {
        let run = |commit: &str, path: &str, first: u32, last: u32| TokenRun {
            commit: commit.to_string(),
            path: path.to_string(),
            first,
            last,
        };
        let line = |kind: &str, n: u32, text: &str, tokens: Vec<TokenRun>| HunkLine {
            kind: kind.to_string(),
            old: Some(n).filter(|_| kind != "+"),
            new: Some(n).filter(|_| kind != "-"),
            text: text.to_string(),
            then_tokens: match kind {
                "-" => tokens.clone(),
                _ => vec![],
            },
            now_tokens: match kind {
                "+" => tokens,
                _ => vec![],
            },
            ..Default::default()
        };
        let hunk = |id: &str, def: Option<&str>, lines: Vec<HunkLine>| ReviewHunk {
            id: id.to_string(),
            def: def.map(str::to_string),
            section: Section::Uses,
            lines,
            added: 0,
            removed: 0,
            moved: vec![],
            moved_to: vec![],
            diff_hunk: 0,
            expand_before: vec![],
            expand_after: vec![],
            beyond_before: 0,
            beyond_after: 0,
            continues_before: None,
            continues_after: None,
            changed_later: vec![],
            folded_into_move: false,
            renames_only: vec![],
        };
        let mut moving = patch("r1", &["a.cpp", "b.cpp"], 1, 2);
        moving.files[0].defs.push(ReviewDef {
            id: "d:a".to_string(),
            pretty: "A::f".to_string(),
            name: "f".to_string(),
            kind: "method".to_string(),
            level: "function".to_string(),
            parent: None,
            status: "changed".to_string(),
            decl: false,
            replaces: vec![],
        });
        moving.files[0].hunks = vec![
            hunk(
                "ha",
                Some("d:a"),
                vec![
                    line(" ", 1, "void A::f() {", vec![]),
                    line(
                        "-",
                        2,
                        "  nsCOMPtr<nsIURI> uri = Make(aUrl);",
                        vec![run("c0", "a.cpp", 10, 16)],
                    ),
                    line("-", 3, "  Use(uri);", vec![run("c0", "a.cpp", 17, 21)]),
                    line("-", 4, "  Log();", vec![run("c1", "a.cpp", 5, 8)]),
                    line(
                        "+",
                        2,
                        "  Log(1);",
                        vec![run("c1", "a.cpp", 5, 7), run("r1", "a.cpp", 0, 0)],
                    ),
                    line(" ", 5, "}", vec![]),
                ],
            ),
            hunk(
                "ha2",
                None,
                vec![line("-", 9, "  }", vec![run("c2", "a.cpp", 30, 30)])],
            ),
        ];
        moving.files[0].hunks[1].diff_hunk = 1;
        moving.files[1].hunks = vec![
            hunk(
                "hb",
                None,
                vec![
                    line(" ", 1, "void B::g() {", vec![]),
                    line(
                        "+",
                        2,
                        "  nsCOMPtr<nsIURI> uri = Make(aSpec);",
                        vec![
                            run("c0", "a.cpp", 10, 14),
                            run("r1", "b.cpp", 0, 0),
                            run("c0", "a.cpp", 16, 16),
                        ],
                    ),
                    line("+", 3, "", vec![]),
                    line("+", 4, "  Use(uri);", vec![run("c0", "a.cpp", 17, 21)]),
                    line("+", 5, "  return;", vec![run("r1", "b.cpp", 1, 3)]),
                    line(" ", 6, "}", vec![]),
                ],
            ),
            hunk(
                "hb2",
                None,
                vec![line("+", 9, "  }", vec![run("c2", "a.cpp", 30, 30)])],
            ),
            // (A part of a diff hunk split by definitions, whose line is
            // an edit of a removed line of another part, another
            // definition's.)
            hunk(
                "hb3",
                Some("d:new"),
                vec![line(
                    "+",
                    20,
                    "  Shrink(a, b);",
                    vec![run("c3", "b.cpp", 40, 46)],
                )],
            ),
            hunk(
                "hb4",
                Some("d:old"),
                vec![line(
                    "-",
                    20,
                    "  Shrink(a);",
                    vec![run("c3", "b.cpp", 40, 45)],
                )],
            ),
        ];
        moving.files[1].hunks[1].diff_hunk = 1;
        moving.files[1].hunks[2].diff_hunk = 2;
        moving.files[1].hunks[3].diff_hunk = 2;
        let mut moved = vec![];
        let mut moved_to = vec![];
        add_moved_lines(&mut moved, &mut moved_to, &mut moving);
        let lines = |f: usize, h: usize| -> Vec<Option<usize>> {
            moving.files[f].hunks[h]
                .lines
                .iter()
                .map(|line| line.moved)
                .collect()
        };
        assert_eq!(
            lines(1, 0),
            vec![None, Some(0), Some(0), Some(0), None, None],
            "b.cpp's lines from A::f moved, with the blank line between them, but not its new lines"
        );
        assert_eq!(lines(1, 1), vec![None], "a lone `}}` isn't a move");
        assert_eq!(
            lines(1, 2),
            vec![None],
            "an edit of a diff hunk's other part isn't a move"
        );
        assert!(
            lines(0, 0).iter().all(Option::is_none),
            "a same hunk's edit isn't a move"
        );
        assert_eq!(
            moved,
            vec![MovedFrom {
                path: "a.cpp".to_string(),
                first: 2,
                last: 3,
                element: element_id("ha", Section::Uses),
                def: Some("A::f".to_string()),
                lines: vec![
                    "  nsCOMPtr&lt;nsIURI&gt; uri = Make(aUrl);".to_string(),
                    "  Use(uri);".to_string(),
                ],
                was: None,
            }]
        );
        let groups = &moving.files[1].hunks[0].moved;
        assert_eq!(groups.len(), 1);
        let group = &groups[0];
        assert_eq!((group.from_index, group.then_path.as_str()), (0, "a.cpp"));
        assert_eq!(
            group
                .lines
                .iter()
                .map(|line| (line.kind.as_str(), line.old, line.new, line.moved))
                .collect::<Vec<_>>(),
            vec![
                ("-", Some(2), None, None),
                ("-", Some(3), None, None),
                ("+", None, Some(2), Some(0)),
                ("+", None, Some(3), Some(0)),
                ("+", None, Some(4), Some(0)),
            ],
            "as they were there, and as they are here"
        );
        assert_eq!(
            group.lines[0].then_html.as_deref(),
            Some(
                r#"  nsCOMPtr&lt;nsIURI&gt; uri = Make(<mark class="tr-word-removed">aUrl</mark>);"#
            )
        );
        assert_eq!(
            group.lines[2].now_html.as_deref(),
            Some(
                r#"  nsCOMPtr&lt;nsIURI&gt; uri = Make(<mark class="tr-word-added">aSpec</mark>);"#
            )
        );
        assert_eq!(group.lines[4].now_html, None, "(Use(uri) is as it was)");
        // (And where they moved to, from the lines they were.)
        assert_eq!(
            moving.files[0].hunks[0]
                .lines
                .iter()
                .map(|line| line.moved_to)
                .collect::<Vec<_>>(),
            vec![None, Some(0), Some(0), None, None, None],
            "A::f's removed lines moved to B::g, but not its edited Log()"
        );
        assert_eq!(moved_to.len(), 1);
        assert_eq!(
            (
                moved_to[0].path.as_str(),
                moved_to[0].first,
                moved_to[0].last
            ),
            ("b.cpp", 2, 4)
        );
        assert_eq!(moved_to[0].element, element_id("hb", Section::Uses));
        assert_eq!(
            moved_to[0].lines,
            vec![
                "  nsCOMPtr&lt;nsIURI&gt; uri = Make(aSpec);".to_string(),
                "  Use(uri);".to_string(),
            ]
        );
        assert_eq!(
            moving.files[0].hunks[0].moved_to, moved_to,
            "its hunk sums up where to"
        );
        assert!(
            moving.files[0].hunks[1].moved_to.is_empty(),
            "(a lone `}}` isn't a move)"
        );
        let summary = moved_to_html(&moving.files[0].hunks[0]);
        assert_eq!(
            summary,
            format!(
                r##"<div class="tr-moved-to">Moved to <a href="#{}">b.cpp lines 2&ndash;4</a>.</div>"##,
                element_id("hb", Section::Uses)
            )
        );
    }

    /// The lines around a file's hunks which its page can show: up to
    /// `EXPAND_LINES` on each side, or all of a gap of at most twice as many,
    /// not into another hunk, nor past a changed line; and how many more.
    #[test]
    fn test_expansions() {
        // (100 lines as patched, line 50 added, and those after it a line
        // further on than they were, ex: line 53 was 54.)
        let old_of: Vec<Option<u32>> = (1..=100u32)
            .map(|new| match new {
                50 => None,
                1..=49 => Some(new),
                _ => Some(new + 1),
            })
            .collect();
        let spans = [Some((30, 35)), Some((48, 52)), Some((90, 95)), None];
        let found = expansions(&spans, &old_of, 100);
        let lines = |pairs: &[(u32, u32)]| pairs.iter().map(|(new, _)| *new).collect::<Vec<_>>();
        assert_eq!(lines(&found[0].before), (20..=29).collect::<Vec<_>>());
        assert_eq!(found[0].beyond_before, 19, "lines 1-19");
        assert_eq!(
            lines(&found[0].after),
            (36..=47).collect::<Vec<_>>(),
            "all of a gap of 12 lines"
        );
        assert_eq!(found[0].beyond_after, 0);
        assert_eq!(lines(&found[1].before), (36..=47).collect::<Vec<_>>());
        assert_eq!(
            found[1].after.first(),
            Some(&(53, 54)),
            "with their old lines"
        );
        assert_eq!(lines(&found[1].after), (53..=62).collect::<Vec<_>>());
        assert_eq!(found[1].beyond_after, 27, "lines 63-89");
        assert_eq!(lines(&found[2].before), (80..=89).collect::<Vec<_>>());
        assert_eq!(found[2].beyond_before, 27);
        assert_eq!(lines(&found[2].after), (96..=100).collect::<Vec<_>>());
        assert_eq!(
            found[3],
            Expansion::default(),
            "(a hunk without lines as patched)"
        );
        // (The hunks just past all of the lines between them, if any; not the
        // file's start or end.)
        assert_eq!((found[0].before_hunk, found[0].after_hunk), (None, Some(1)));
        assert_eq!((found[1].before_hunk, found[1].after_hunk), (Some(0), None));
        assert_eq!((found[2].before_hunk, found[2].after_hunk), (None, None));

        // (Hunks one after the other, with no lines between: the longest of
        // those ending there, ex: not a part only removing lines, whose
        // context is the other's last line.)
        let old_of: Vec<Option<u32>> = (1..=30u32).map(Some).collect();
        let found = expansions(
            &[Some((10, 20)), Some((20, 20)), Some((21, 25))],
            &old_of,
            30,
        );
        assert_eq!(found[0].after_hunk, Some(2));
        assert_eq!(found[2].before_hunk, Some(0));
        assert!(found[0].after.is_empty() && found[2].before.is_empty());

        // (Not past a changed line, which another hunk would have shown.)
        let old_of = [Some(1), Some(2), None, Some(3), Some(4), Some(5)];
        let found = expansions(&[Some((5, 5))], &old_of, 6);
        assert_eq!(found[0].before, vec![(4, 3)]);
        assert_eq!(found[0].beyond_before, 3);
        assert_eq!(found[0].after, vec![(6, 5)]);
    }

    /// The rows linking hunks whose lines are one after the other (or with
    /// only lines the page can show between them): at each end, unless the
    /// page has them one after the other anyway.
    /// A patch's renames are listed below its message, with the instances it
    /// and the stack's other patches changed, and those left now.
    #[test]
    fn test_evolutions_html() {
        let mut first = patch("aaaa", &[], 1, 1);
        first.evolutions = vec![
            TokenEvolution {
                from: "BackstagePass".to_string(),
                to: "SystemGlobal".to_string(),
                symbols: 3,
                changed: Some(46),
                now: Some(1),
                ..Default::default()
            },
            TokenEvolution {
                from: "js/BackstagePass.h".to_string(),
                to: "js/SystemGlobal.h".to_string(),
                file: true,
                ..Default::default()
            },
        ];
        // (Left in a comment, which the stack leaves, and in code.)
        let comment = crate::hyperblame::leftovers::LeftoverPlace {
            path: "js/xpconnect/src/XPCShellImpl.cpp".to_string(),
            line: 120,
            count: 1,
            kind: "comment".to_string(),
            symbol: Some("XPCShellEnvironment::Init".to_string()),
            text: None,
            in_stack: false,
        };
        let code = crate::hyperblame::leftovers::LeftoverPlace {
            path: "js/xpconnect/src/xpcprivate.h".to_string(),
            line: 40,
            count: 1,
            kind: "code".to_string(),
            symbol: None,
            text: None,
            in_stack: false,
        };
        let leftovers = |places: Vec<crate::hyperblame::leftovers::LeftoverPlace>| Leftovers {
            count: places.len() as i64,
            found: places.len() as u32,
            places,
            stack: None,
        };
        first.evolutions[0].after = Some(leftovers(vec![comment.clone(), code.clone()]));
        // (After the stack, looked for in all of its files first, which have
        // the comment.)
        first.evolutions[0].after_stack = Some(Leftovers {
            stack: Some(crate::hyperblame::leftovers::StackCoverage {
                files: 2,
                searched: 2,
            }),
            ..leftovers(vec![crate::hyperblame::leftovers::LeftoverPlace {
                in_stack: true,
                ..comment.clone()
            }])
        });
        let mut second = patch("bbbb", &[], 1, 1);
        second.evolutions = vec![TokenEvolution {
            from: "BackstagePass".to_string(),
            to: "SystemGlobal".to_string(),
            symbols: 1,
            changed: Some(1),
            now: Some(1),
            after: Some(leftovers(vec![comment.clone()])),
            ..Default::default()
        }];
        let view = ReviewView {
            push: "landed".to_string(),
            key: String::new(),
            indices: vec![],
            patches: vec![first, second],
            groups: vec![],
            task_selections: 0,
            truncated: false,
            semantic_head: None,
            semantic_failure: None,
            semantic_trunk: None,
            landed: vec![],
            slicing: None,
            sym_infos: None,
            blame_infos: vec![],
            later: vec![],
            moved: vec![],
            moved_to: vec![],
            block_sym_info: None,
            landed_of: None,
            semantic_pending: None,
        };
        let html = evolutions_html("tests", &view, 0);
        assert!(
            html.contains(
                r##"Renamed <code>BackstagePass</code> to <code>SystemGlobal</code> in 3 symbols (46 instances of <code>BackstagePass</code> here; 1 more in <a href="#tr-patch-2">patch 2</a>; 2 left after this patch, 1 after its stack (<a href="/tests/query/default?q=token-history%3ABackstagePass">as now</a>))"##
            ),
            "{}",
            html
        );
        // (Where: after the stack, as of its last patch, linked to the query
        // listing them, with the stack's commits.)
        assert!(
            html.contains(
                r#"<div class="tr-leftovers"><a class="tr-leftovers-query" href="/tests/query/default?q=leftovers%3ABackstagePass%20renamed-in%3Aaaaa%20left-at%3Abbbb%20stack%3Aaaaa%2Cbbbb">1 instance left after its stack</a>. In files touched by the stack: <a href="/tests/try/hg/landed/source/bbbb/js/xpconnect/src/XPCShellImpl.cpp#120" title="js/xpconnect/src/XPCShellImpl.cpp">XPCShellImpl.cpp:120</a> (comment in <code>XPCShellEnvironment::Init</code>).</div>"#
            ),
            "{}",
            html
        );
        assert!(
            html.contains(
                "Renamed <code>js/BackstagePass.h</code> to <code>js/SystemGlobal.h</code>"
            )
        );
        // (A common name says so, rather than what's left of it.)
        let mut common = view.clone();
        common.patches[0].evolutions[0].now = Some(81058);
        let html = evolutions_html("tests", &common, 0);
        assert!(
            html.contains(r##"46 instances of <code>BackstagePass</code> here; 1 more in <a href="#tr-patch-2">patch 2</a>; <a href="/tests/query/default?q=token-history%3ABackstagePass">a common name, with 81,058 instances in the tree</a>)</li>"##),
            "{}",
            html
        );
        assert!(!html.contains("left after"), "{}", html);
        // (A name renamed to two, once, with both.)
        let mut split = view.clone();
        let other = TokenEvolution {
            from: "BackstagePass".to_string(),
            to: "OtherGlobal".to_string(),
            symbols: 1,
            ..split.patches[0].evolutions[0].clone()
        };
        split.patches[0].evolutions.insert(1, other);
        let html = evolutions_html("tests", &split, 0);
        assert_eq!(
            html.matches("Renamed <code>BackstagePass</code>").count(),
            1,
            "{}",
            html
        );
        assert!(
            html.contains("Renamed <code>BackstagePass</code> to <code>SystemGlobal</code> in 3 symbols and <code>OtherGlobal</code> (46 instances"),
            "{}",
            html
        );
        // (The stack's last patch says what it left, and now.)
        let html = evolutions_html("tests", &view, 1);
        assert!(
            html.contains(
                r#"1 left after this patch (<a href="/tests/query/default?q=token-history%3ABackstagePass">as now</a>)"#
            ),
            "{}",
            html
        );
        // (Without its stack's leftovers, those found after it.)
        assert!(
            html.contains("1 instance left after this patch</a>. Found: <a"),
            "{}",
            html
        );
        assert!(
            evolutions_html(
                "tests",
                &ReviewView {
                    patches: vec![patch("cccc", &[], 1, 1)],
                    ..view
                },
                0
            )
            .is_empty()
        );
    }

    /// A commit's renames from its rev-summary, with their journals' counts.
    #[test]
    fn test_commit_evolutions() {
        let (dir, history) = crate::hyperblame::token_history::tests::test_history("evolutions");
        let rename = crate::hyperblame::token_history::tests::RENAME;
        let (evolutions, renames, _) = commit_evolutions(&history, rename, &|_| None);
        let names: Vec<_> = evolutions
            .iter()
            .map(|e| {
                (
                    e.from.as_str(),
                    e.to.as_str(),
                    e.file,
                    e.symbols,
                    e.changed,
                    e.scope,
                )
            })
            .collect();
        // (A class's name, as `BackstagePass::GetPrincipal`'s scope's.)
        assert_eq!(
            renames,
            vec![NameRename {
                from: "BackstagePass".to_string(),
                to: "SystemGlobal".to_string(),
                scope: true,
            }]
        );
        assert_eq!(
            names,
            vec![
                ("BackstagePass", "SystemGlobal", false, 2, Some(38), true),
                (
                    "js/xpconnect/src/BackstagePass.h",
                    "js/xpconnect/src/SystemGlobal.h",
                    true,
                    0,
                    None,
                    false
                ),
            ]
        );
        // (Its journal has no count, as older histories' don't.)
        assert_eq!(evolutions[0].after, None);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Where a renamed name is left: how many, linked to the query listing
    /// them; those in the files the stack touched, and how many in others; or,
    /// without the stack's files, those found and how many weren't; each
    /// place's line, what its instances are and where.
    #[test]
    fn test_leftovers_html() {
        use crate::hyperblame::leftovers::{LeftoverPlace, StackCoverage};
        let place =
            |path: &str, line: u32, count: u32, kind: &str, symbol: Option<&str>| LeftoverPlace {
                path: path.to_string(),
                line,
                count,
                kind: kind.to_string(),
                symbol: symbol.map(str::to_string),
                text: None,
                in_stack: false,
            };
        let find = LeftoversFind {
            name: "Old Name",
            renamed_in: "aa11",
            at: "bb22",
            stack: "aa11aa11aa11aa11,bb22",
        };
        let leftovers = Leftovers {
            count: 5,
            places: vec![
                place("a/b.cpp", 7, 2, "string", Some("ns::F")),
                place("c.txt", 0, 1, "text", None),
            ],
            found: 3,
            stack: None,
        };
        // (Without the stack's files: those found, and how many weren't, with
        // a button listing them here.)
        assert_eq!(
            leftovers_html(
                "t",
                "bug/1",
                "r2",
                "after this patch",
                "the stack",
                &leftovers,
                None
            ),
            r##"<div class="tr-leftovers">5 instances left after this patch. Found: <a href="/t/explore/bug/1/source/r2/a/b.cpp#7" title="a/b.cpp">b.cpp:7</a> (string in <code>ns::F</code>, 2 instances); <a href="/t/explore/bug/1/source/r2/c.txt" title="c.txt">c.txt</a> (text). And 2 not found in the files looked at.</div>"##
        );
        let html = leftovers_html(
            "t",
            "bug/1",
            "r2",
            "after this patch",
            "the stack",
            &leftovers,
            Some(&find),
        );
        assert!(
            html.starts_with(r#"<div class="tr-leftovers"><a class="tr-leftovers-query" href="/t/query/default?q=leftovers%3AOld%20Name%20renamed-in%3Aaa11%20left-at%3Abb22%20stack%3Aaa11aa11aa11%2Cbb22">5 instances left after this patch</a>. Found: "#),
            "{}",
            html
        );
        assert!(
            html.ends_with(&format!(
                r#"And 2 not found in the files looked at. <button type="button" class="tr-leftovers-find" data-url="/t/api/v1/rename-leftovers?commit=aa11&amp;at=bb22&amp;name=Old%20Name" data-name="Old Name" data-source="/t/explore/bug/1/source/r2/" data-known="{}">List them here</button></div>"#,
                escape(r#"["a/b.cpp:7","c.txt:0"]"#)
            )),
            "{}",
            html
        );

        // (With all of the stack's files looked in: those in them, and how
        // many in other files, with those found there.)
        let stack = Leftovers {
            count: 160,
            places: vec![
                LeftoverPlace {
                    in_stack: true,
                    ..place("a/b.cpp", 7, 2, "code", Some("ns::F"))
                },
                place("d/e.h", 3, 1, "code", Some("ns")),
            ],
            found: 3,
            stack: Some(StackCoverage {
                files: 40,
                searched: 40,
            }),
        };
        assert_eq!(
            leftovers_html(
                "t",
                "bug/1",
                "r2",
                "after its stack",
                "the stack",
                &stack,
                Some(&find)
            ),
            r##"<div class="tr-leftovers"><a class="tr-leftovers-query" href="/t/query/default?q=leftovers%3AOld%20Name%20renamed-in%3Aaa11%20left-at%3Abb22%20stack%3Aaa11aa11aa11%2Cbb22">160 instances left after its stack</a>. In files touched by the stack: <a href="/t/explore/bug/1/source/r2/a/b.cpp#7" title="a/b.cpp">b.cpp:7</a> (code in <code>ns::F</code>, 2 instances). And 158 in files not touched by the stack, including <a href="/t/explore/bug/1/source/r2/d/e.h#3" title="d/e.h">e.h:3</a> (code in <code>ns</code>).</div>"##
        );
        // (None in them; and a single patch's.)
        let none = Leftovers {
            places: vec![],
            found: 0,
            ..stack.clone()
        };
        assert!(
            leftovers_html(
                "t",
                "bug/1",
                "r2",
                "after this patch",
                "the patch",
                &none,
                None
            )
            .ends_with("160 instances left after this patch. None in files touched by the patch. And 160 in files not touched by the patch.</div>"),
        );
        // (None of them looked in, in time: as without them.)
        let unsearched = Leftovers {
            stack: Some(StackCoverage {
                files: 40,
                searched: 0,
            }),
            ..stack.clone()
        };
        assert!(
            leftovers_html(
                "t",
                "bug/1",
                "r2",
                "after its stack",
                "the stack",
                &unsearched,
                None
            )
            .contains("160 instances left after its stack. Found: "),
        );
        // (Not all of them looked in, in time.)
        let partly = Leftovers {
            stack: Some(StackCoverage {
                files: 40,
                searched: 25,
            }),
            ..stack.clone()
        };
        let html = leftovers_html(
            "t",
            "bug/1",
            "r2",
            "after its stack",
            "the stack",
            &partly,
            None,
        );
        assert!(
            html.contains(". In the first 25 of the 40 files touched by the stack: ")
                && html.contains(
                    "And 158 in its other files and files not touched by the stack, including "
                ),
            "{}",
            html
        );
        // (All of them found: no button.)
        let all = Leftovers {
            count: 2,
            places: vec![LeftoverPlace {
                in_stack: true,
                ..place("a/b.cpp", 7, 2, "code", None)
            }],
            found: 2,
            stack: Some(StackCoverage {
                files: 40,
                searched: 3,
            }),
        };
        let html = leftovers_html(
            "t",
            "bug/1",
            "r2",
            "after its stack",
            "the stack",
            &all,
            Some(&find),
        );
        assert!(
            html.ends_with(r#"In files touched by the stack: <a href="/t/explore/bug/1/source/r2/a/b.cpp#7" title="a/b.cpp">b.cpp:7</a> (code, 2 instances).</div>"#),
            "{}",
            html
        );

        // (Past the first few found, the others found collapsed after them.)
        let many = Leftovers {
            count: 14,
            places: (1..=14)
                .map(|line| place("d.cpp", line, 1, "code", None))
                .collect(),
            found: 14,
            stack: None,
        };
        let html = leftovers_html(
            "t",
            "bug/1",
            "r2",
            "after this patch",
            "the stack",
            &many,
            None,
        );
        assert!(
            html.contains(r##"d.cpp:12</a> (code); <details class="tr-leftovers-more"><summary>and 2 more in 2 more places</summary><a href="/t/explore/bug/1/source/r2/d.cpp#13""##)
                && !html.contains("not found"),
            "{}",
            html
        );
        // (None found: how many, and the query.)
        let unfound = Leftovers {
            count: 306,
            ..Default::default()
        };
        assert_eq!(
            leftovers_html(
                "t",
                "bug/1",
                "r2",
                "after this patch",
                "the stack",
                &unfound,
                Some(&LeftoversFind {
                    name: "nsPIDOMWindow",
                    stack: "",
                    ..find
                })
            ),
            r#"<div class="tr-leftovers"><a class="tr-leftovers-query" href="/t/query/default?q=leftovers%3AnsPIDOMWindow%20renamed-in%3Aaa11%20left-at%3Abb22">306 instances left after this patch</a>. None found in the files looked at.</div>"#
        );
        // (None left, nothing said.)
        assert_eq!(
            leftovers_html(
                "t",
                "bug/1",
                "r2",
                "after this patch",
                "the stack",
                &Leftovers::default(),
                Some(&find)
            ),
            ""
        );
    }

    #[test]
    fn test_continues_html() {
        let line = |new: u32| HunkLine {
            kind: "+".to_string(),
            old: None,
            new: Some(new),
            text: String::new(),
            ..Default::default()
        };
        let hunk = |id: &str, def: &str, lines: std::ops::RangeInclusive<u32>| ReviewHunk {
            id: id.to_string(),
            def: Some(def.to_string()),
            section: Section::Definitions,
            lines: lines.map(line).collect(),
            added: 0,
            removed: 0,
            moved: vec![],
            moved_to: vec![],
            diff_hunk: 0,
            expand_before: vec![],
            expand_after: vec![],
            beyond_before: 0,
            beyond_after: 0,
            continues_before: None,
            continues_after: None,
            changed_later: vec![],
            folded_into_move: false,
            renames_only: vec![],
        };
        let def = |id: &str, name: &str| ReviewDef {
            id: id.to_string(),
            pretty: name.to_string(),
            name: name.to_string(),
            kind: "function".to_string(),
            level: "function".to_string(),
            parent: None,
            status: "added".to_string(),
            decl: false,
            replaces: vec![],
        };
        let mut file = ReviewFile {
            id: "f:r:a.cpp".to_string(),
            path: "a.cpp".to_string(),
            old_path: None,
            status: "changed".to_string(),
            path_kind: "normal".to_string(),
            subsystem: None,
            defs: vec![def("d:check", "Check"), def("d:bytes", "Bytes<T>")],
            hunks: vec![
                hunk("h:check", "d:check", 762..=775),
                hunk("h:bytes", "d:bytes", 776..=781),
                hunk("h:bytes2", "d:bytes", 782..=783),
            ],
            truncated: false,
            removed: None,
            rivals: None,
            rival_of: None,
            old_defs: vec![],
            reorders: vec![],
        };
        // (Check's lines its patch moved, which the page has after them.)
        file.hunks[0].moved.push(MovedGroup::default());
        file.hunks[0].continues_after = Some(1);
        file.hunks[1].continues_before = Some(0);
        file.hunks[1].continues_after = Some(2);
        file.hunks[2].continues_before = Some(1);
        let pair = format!(
            "{}-{}",
            element_id("h:check", Section::Definitions),
            element_id("h:bytes", Section::Definitions)
        );
        let after = continues_html(&file, &file.hunks[0], false);
        assert_eq!(
            after,
            format!(
                r##"<div role="row" class="source-line-with-number tr-line tr-continues" data-continues="{}"><div role="cell" class="tr-blame"></div><span class="tr-lno"></span><span role="cell" class="tr-text"><a class="tr-continues-link" href="#{}">↓ Lines 776&ndash;781 are below, in <code>Bytes&lt;T&gt;</code></a></span></div>"##,
                pair,
                element_id("h:bytes", Section::Definitions)
            )
        );
        let before = continues_html(&file, &file.hunks[1], true);
        assert!(before.contains(&format!(r#"data-continues="{}""#, pair)));
        assert!(before.contains("\u{2191} Lines 762&ndash;775 are above, in <code>Check</code>"));
        // (Not between hunks the page has one after the other, but for the
        // second's headings.)
        assert_eq!(continues_html(&file, &file.hunks[1], false), "");
        assert_eq!(continues_html(&file, &file.hunks[2], true), "");
        file.hunks[0].moved.clear();
        assert_eq!(continues_html(&file, &file.hunks[0], false), "");
        assert_eq!(continues_html(&file, &file.hunks[1], true), "");
        // (Unless another section has the other, which its link names.)
        file.hunks[2].section = Section::Uses;
        assert!(
            continues_html(&file, &file.hunks[1], false)
                .contains("\u{2193} Lines 782&ndash;783 are under Uses</a>")
        );
        // (And none without another hunk there.)
        assert_eq!(continues_html(&file, &file.hunks[0], true), "");
    }

    #[test]
    fn test_split_hunk_rewritten_into_added_definition() {
        // (A hunk removing S and adding V where it was, keeping some of S's
        // lines, as firefox-try's 17be6fbb3b22's
        // dom/cookiestore/CookieStoreParent.cpp's
        // SubscriptionPrincipalMatchesScope and
        // ValidateSubscriptionPrincipalInfo: V's rewritten `if`, beside a
        // blank line S had, is V's, rather than the shorter S's.)
        let diff = "diff --git d.cpp d.cpp
--- d.cpp
+++ d.cpp
@@ -1,8 +1,9 @@
-bool S(int a) {
+int V(Actor* b, int a) {
+  check(b);
   int x = a;
-  if (bad(x)) {
-    return false;
+  if (bad(x) ||
+      !ok(x)) {
+    return fail();
   }
-
-  return ok(x);
+  return 0;
 }
";
        let hunk = &parse_diff(diff)[0].hunks[0];
        let entries: Vec<OutlineEntry> = serde_json::from_value(json!([
            {"pretty": "V", "name": "V", "kind": "function", "depth": 0, "status": "added", "lines": [1, 9]},
            {"pretty": "S", "name": "S", "kind": "function", "depth": 0, "status": "removed", "from_lines": [1, 8]},
        ]))
        .unwrap();
        let parts = split_hunk(&entries, hunk);
        let held = |text: &str| -> usize {
            let part = parts
                .iter()
                .find(|part| part.lines.iter().any(|l| l.kind != " " && l.text == text))
                .unwrap();
            hunk_entries(&entries, part)[0]
        };
        assert_eq!(held("  if (bad(x) ||"), 0);
        assert_eq!(held("int V(Actor* b, int a) {"), 0);
        assert_eq!(held("  return 0;"), 0);
        // (S's removed lines are S's.)
        assert_eq!(held("  if (bad(x)) {"), 1);
        assert_eq!(held("  return ok(x);"), 1);
        assert_eq!(held("bool S(int a) {"), 1);

        // (But V took S's place, keeping its `int x = a;`: merged, the
        // hunk is V's alone, whole, as the diff has it, and V's heading
        // names S; see `merge_replacements`.)
        assert_eq!(
            replacements(&entries, std::slice::from_ref(hunk)),
            BTreeMap::from([(1, 0)])
        );
        let (merged, replaced_by) = merge_replacements(&entries, std::slice::from_ref(hunk));
        // (S's entry is V's, with S's old lines.)
        assert_eq!(
            merged.iter().map(|e| e.pretty.as_str()).collect::<Vec<_>>(),
            vec!["V", "V"]
        );
        assert_eq!(merged[1].status, OutlineStatus::Added);
        assert_eq!(merged[1].from_lines, Some((1, 8)));
        assert_eq!(replaced_by["V"], vec![("S".to_string(), "S".to_string())]);
        let parts = split_hunk(&merged, hunk);
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].lines.len(), hunk.lines.len());
        assert_eq!(hunk_entries(&merged, &parts[0]), vec![0]);

        // (Not a definition the diff keeps only braces or blank lines of:
        // ex: a function removed, and another added where it was.)
        let diff = "diff --git e.cpp e.cpp
--- e.cpp
+++ e.cpp
@@ -1,4 +1,4 @@
-void Old() {
-  Gone();
+void New() {
+  Fresh();
 }
 
";
        let hunk = &parse_diff(diff)[0].hunks[0];
        let entries: Vec<OutlineEntry> = serde_json::from_value(json!([
            {"pretty": "New", "name": "New", "kind": "function", "depth": 0, "status": "added", "lines": [1, 3]},
            {"pretty": "Old", "name": "Old", "kind": "function", "depth": 0, "status": "removed", "from_lines": [1, 3]},
        ]))
        .unwrap();
        assert!(replacements(&entries, std::slice::from_ref(hunk)).is_empty());
    }

    #[test]
    fn test_split_hunk_rewritten_into_kept_definition() {
        // (Base's class kept with Inner's name in its head, as bug 1416384's
        // nsGlobalWindowInner.h's nsGlobalWindow, whose own small class
        // further down the patch removes: the outline has Inner as a
        // changed class, which was elsewhere, and Base as a removed one.)
        let diff = "diff --git w.h w.h
--- w.h
+++ w.h
@@ -1,19 +1,10 @@
-class Base : public A,
-             public B
+class Inner : public A,
+              public B
 {
 public:
   void Run();
-  static Base* From(int);
 };
\x20
 void Kept(int aArgument);
\x20
-// Gone.
-int gGone;
-
 void AlsoKept();
-
-class Inner : public Base
-{
-  static Inner* Cast(int);
-};
";
        let hunk = &parse_diff(diff)[0].hunks[0];
        let entries: Vec<OutlineEntry> = serde_json::from_value(json!([
            {"pretty": "Inner", "name": "Inner", "kind": "class", "depth": 0, "status": "changed", "lines": [1, 6], "from_lines": [16, 19]},
            {"pretty": "Base", "name": "Base", "kind": "class", "depth": 0, "status": "removed", "from_lines": [1, 7]},
            {"pretty": "Inner::Run", "name": "Run", "kind": "method", "depth": 1, "status": "renamed", "lines": [5, 5], "from_lines": [5, 5], "evolved_from": {"pretty": "Base::Run"}},
            {"pretty": "Base::From", "name": "From", "kind": "method", "depth": 1, "status": "removed", "from_lines": [6, 6]},
            {"pretty": "Inner::Cast", "name": "Cast", "kind": "method", "depth": 1, "status": "removed", "from_lines": [18, 18]},
            {"pretty": "Kept", "name": "Kept", "kind": "function", "depth": 0, "status": "unchanged", "lines": [8, 8], "from_lines": [9, 9]},
        ]))
        .unwrap();
        // (Inner took Base's place: its kept `public:` and `void Run();`,
        // which are in Inner's renamed method, count for the class.)
        assert_eq!(
            replacements(&entries, std::slice::from_ref(hunk)),
            BTreeMap::from([(1, 0)])
        );
        let (merged, replaced_by) = merge_replacements(&entries, std::slice::from_ref(hunk));
        assert_eq!(
            replaced_by["Inner"],
            vec![("Base".to_string(), "Base".to_string())]
        );
        // (Base's entry is Inner's, but for its own old lines; Inner's are
        // still its own, rather than spanning both's.)
        assert_eq!(merged[1].pretty, "Inner");
        assert_eq!(merged[1].status, OutlineStatus::Changed);
        assert_eq!(merged[1].from_lines, Some((1, 7)));
        assert_eq!(merged[0].from_lines, Some((16, 19)));
        // (Base's method, without a heading of Base's to be under, is named
        // past Base's ancestors.)
        assert_eq!(merged[3].name, "Base::From");
        assert_eq!(merged[2].name, "Run");
        assert_eq!(merged[4].name, "Cast");
        let parts = split_hunk(&merged, hunk);
        let part = |text: &str| -> &Hunk {
            parts
                .iter()
                .find(|part| part.lines.iter().any(|l| l.kind != " " && l.text == text))
                .unwrap()
        };
        let pretty = |part: &Hunk| -> Vec<&str> {
            hunk_entries(&merged, part)
                .into_iter()
                .map(|i| merged[i].pretty.as_str())
                .collect()
        };
        // (The class's head, removed and added, is one part, Inner's.)
        let head = part("class Base : public A,");
        assert!(std::ptr::eq(head, part("class Inner : public A,")));
        assert_eq!(pretty(head), vec!["Inner"]);
        assert_eq!(pretty(part("  static Base* From(int);"))[0], "Base::From");
        // (What was between Base's and Inner's old lines isn't Inner's
        // (nor any definition's, at its new-side position, before
        // `AlsoKept`, which the outline doesn't have here).)
        let gone = part("int gGone;");
        assert!(!std::ptr::eq(gone, part("class Inner : public Base")));
        assert!(pretty(gone).is_empty());
        assert_eq!(pretty(part("class Inner : public Base")), vec!["Inner"]);
    }

    #[test]
    fn test_split_hunk_part_without_new_lines() {
        // (A hunk removing a function and, after it, lines outside any
        // definition: the latter's part has no context, between the
        // function's change and the hunk's end, nor new-side lines of its
        // own.)
        let diff = "diff --git p.cpp p.cpp
--- p.cpp
+++ p.cpp
@@ -1,6 +1,3 @@
 int A() {
   return 1;
 }
-void Old() {}
-int gGone;
-int gAlsoGone;
";
        let hunk = &parse_diff(diff)[0].hunks[0];
        let entries: Vec<OutlineEntry> = serde_json::from_value(json!([
            {"pretty": "A", "name": "A", "kind": "function", "depth": 0, "status": "unchanged", "lines": [1, 3], "from_lines": [1, 3]},
            {"pretty": "Old", "name": "Old", "kind": "function", "depth": 0, "status": "removed", "from_lines": [4, 4]},
        ]))
        .unwrap();
        let parts = split_hunk(&entries, hunk);
        assert_eq!(parts.len(), 2);
        let gone = &parts[1];
        assert!(gone.lines.iter().all(|line| line.new.is_none()));
        // (Its position is where its lines were, after the hunk's last line,
        // rather than the file's first line, which is A's.)
        assert_eq!(gone.next_new, Some(4));
        assert_eq!(gone.new_range(), Some((4, 4)));
        assert!(hunk_entries(&entries, gone).is_empty());
        assert_eq!(hunk_entries(&entries, &parts[0]), vec![1]);
    }

    /// A hunk whose split is fragmented (bug 1767888's XPCShellImpl.cpp,
    /// a class reformatted badly) is kept whole, in its class.
    #[test]
    fn test_fragmented_split() {
        let diff = "diff --git a.cpp a.cpp
--- a.cpp
+++ a.cpp
@@ -128,15 +128,16 @@
   nsCOMPtr<nsIFile> mAppDir;
   nsCOMPtr<nsIFile> mAppFile;
 };
 
 #ifdef XP_WIN
-class MOZ_STACK_CLASS AutoAudioSession {
- public:
-  AutoAudioSession() { widget::StartAudioSession(); }
+class MOZ_STACK_CLASS
+AutoAudioSession{public : AutoAudioSession(){widget::StartAudioSession();
+}
 
-  ~AutoAudioSession() { widget::StopAudioSession(); }
-};
+~AutoAudioSession() { widget::StopAudioSession(); }
+}
+;
 #endif
 
 #define EXITCODE_RUNTIME_ERROR 3
 #define EXITCODE_FILE_NOT_FOUND 4
";
        let hunk = &parse_diff(diff)[0].hunks[0];
        let entries: Vec<OutlineEntry> = serde_json::from_value(json!([
            {"pretty": "AutoAudioSession", "name": "AutoAudioSession", "kind": "class", "depth": 0, "status": "changed", "lines": [133, 139], "from_lines": [133, 138]},
            {"pretty": "AutoAudioSession::AutoAudioSession", "name": "AutoAudioSession", "kind": "constructor", "depth": 1, "status": "changed", "lines": [134, 135], "from_lines": [135, 135]},
            {"pretty": "AutoAudioSession::~AutoAudioSession", "name": "~AutoAudioSession", "kind": "destructor", "depth": 1, "status": "changed", "lines": [137, 137], "from_lines": [137, 137]},
        ]))
        .unwrap();
        let parts = split_hunk(&entries, hunk);
        assert!(parts.len() >= FRAGMENTED_PARTS, "{} parts", parts.len());
        assert!(fragmented(&entries, hunk, &parts));
        // (Whole, it's the class's.)
        assert_eq!(hunk_entries(&entries, hunk).first(), Some(&0));

        // (A split into a few big parts isn't.)
        let diff = "diff --git a.cpp a.cpp
--- a.cpp
+++ a.cpp
@@ -1,4 +1,8 @@
-int f(int a) {
+int f(int a, bool b) {
   return a;
 }
 
+int g() {
+  return 1;
+}
+
";
        let hunk = &parse_diff(diff)[0].hunks[0];
        let entries: Vec<OutlineEntry> = serde_json::from_value(json!([
            {"pretty": "f", "name": "f", "kind": "function", "depth": 0, "status": "changed", "lines": [1, 3]},
            {"pretty": "g", "name": "g", "kind": "function", "depth": 0, "status": "added", "lines": [5, 7]},
        ]))
        .unwrap();
        assert!(!fragmented(&entries, hunk, &split_hunk(&entries, hunk)));

        // (A class whose members' changes are substantial isn't either.)
        let diff = "diff --git a.cpp a.cpp
--- a.cpp
+++ a.cpp
@@ -1,15 +1,15 @@
 class C {
   void f() {
-    int a = One();
-    int b = Two(a);
-    Three(a, b);
-    Four(b);
+    int a = Uno();
+    int b = Dos(a);
+    Tres(a, b);
+    Cuatro(b);
   }
   void g() {
-    int c = Five();
-    int d = Six(c);
-    Seven(c, d);
-    Eight(d);
+    int c = Cinco();
+    int d = Seis(c);
+    Siete(c, d);
+    Ocho(d);
   }
   int mX;
 };
";
        let hunk = &parse_diff(diff)[0].hunks[0];
        let entries: Vec<OutlineEntry> = serde_json::from_value(json!([
            {"pretty": "C", "name": "C", "kind": "class", "depth": 0, "status": "changed", "lines": [1, 15], "from_lines": [1, 15]},
            {"pretty": "C::f", "name": "f", "kind": "method", "depth": 1, "status": "changed", "lines": [2, 7], "from_lines": [2, 7]},
            {"pretty": "C::g", "name": "g", "kind": "method", "depth": 1, "status": "changed", "lines": [8, 13], "from_lines": [8, 13]},
        ]))
        .unwrap();
        let parts = split_hunk(&entries, hunk);
        assert_eq!(parts.len(), 2);
        assert!(!fragmented(&entries, hunk, &parts));
    }

    #[test]
    fn test_split_hunk() {
        // (A hunk changing f's signature, and adding g after it.)
        let diff = "diff --git a.cpp a.cpp
--- a.cpp
+++ a.cpp
@@ -1,4 +1,8 @@
-int f(int a) {
+int f(int a, bool b) {
   return a;
 }
 
+int g() {
+  return 1;
+}
+
";
        let hunk = &parse_diff(diff)[0].hunks[0];
        let entries: Vec<OutlineEntry> = serde_json::from_value(json!([
            {"pretty": "f", "name": "f", "kind": "function", "depth": 0, "status": "changed", "lines": [1, 3]},
            {"pretty": "g", "name": "g", "kind": "function", "depth": 0, "status": "added", "lines": [5, 7]},
        ]))
        .unwrap();
        let parts = split_hunk(&entries, hunk);
        assert_eq!(parts.len(), 2);
        // (Each with its context, but not the other's changes.)
        assert_eq!(parts[0].lines.first().unwrap().text, "int f(int a) {");
        assert!(parts[0].lines.iter().all(|line| !line.text.contains("g()")));
        assert_eq!(
            parts[1].lines.iter().find(|l| l.kind == "+").unwrap().text,
            "int g() {"
        );
        assert_eq!(hunk_entries(&entries, &parts[0]), vec![0]);
        assert_eq!(hunk_entries(&entries, &parts[1]), vec![1]);

        // (A hunk declaring f before g, whose body it replaces with a call
        // of f: g's removed lines are g's, as the file was, rather than f's
        // declaration's, at their new-side position; its part before f's
        // declaration, and g's new line after it.)
        let diff = "diff --git b.cpp b.cpp
--- b.cpp
+++ b.cpp
@@ -1,6 +1,4 @@
-int g() {
-  int x = 3;
-  return x;
-}
+int f(int x);
+
+int g() { return f(3); }
 
 }
";
        let hunk = &parse_diff(diff)[0].hunks[0];
        let entries: Vec<OutlineEntry> = serde_json::from_value(json!([
            {"pretty": "f", "name": "f", "kind": "function", "decl": true, "depth": 0, "status": "added", "lines": [1, 1]},
            {"pretty": "g", "name": "g", "kind": "function", "depth": 0, "status": "changed", "lines": [3, 3], "from_lines": [1, 4]},
        ]))
        .unwrap();
        let parts = split_hunk(&entries, hunk);
        let changed = |part: &Hunk| -> Vec<String> {
            part.lines
                .iter()
                .filter(|line| line.kind != " ")
                .map(|line| format!("{}{}", line.kind, line.text))
                .collect()
        };
        assert_eq!(
            parts.iter().map(changed).collect::<Vec<_>>(),
            vec![
                vec!["-int g() {", "-  int x = 3;", "-  return x;", "-}"],
                vec!["+int f(int x);", "+"],
                vec!["+int g() { return f(3); }"],
            ]
        );
        assert_eq!(hunk_entries(&entries, &parts[0]), vec![1]);
        assert_eq!(hunk_entries(&entries, &parts[2]), vec![1]);

        // (A hunk changing Prev, and adding IsOrphaned after it, in an
        // `#ifdef`, with its comment: the `#ifdef`, the comment, the
        // `#endif` and the blank line after it are IsOrphaned's, rather than
        // parts of their own around it, as firefox-try's 65f9020f0b48's
        // dom/cache/Manager.cpp had them.)
        let diff = "diff --git c.cpp c.cpp
--- c.cpp
+++ c.cpp
@@ -1,6 +1,13 @@
 bool Prev() {
-  return false;
+  return true;
 }
 
+#ifdef MOZ_DIAGNOSTIC_ASSERT_ENABLED
+// Whether it's orphaned.
+bool IsOrphaned() const {
+  return true;
+}
+#endif
+
 // TODO
 bool Next() {
";
        let hunk = &parse_diff(diff)[0].hunks[0];
        let entries: Vec<OutlineEntry> = serde_json::from_value(json!([
            {"pretty": "Prev", "name": "Prev", "kind": "function", "depth": 0, "status": "changed", "lines": [1, 3], "from_lines": [1, 3]},
            {"pretty": "IsOrphaned", "name": "IsOrphaned", "kind": "function", "depth": 0, "status": "added", "lines": [7, 9]},
            {"pretty": "Next", "name": "Next", "kind": "function", "depth": 0, "status": "unchanged", "lines": [13, 15], "from_lines": [6, 8]},
        ]))
        .unwrap();
        let parts = split_hunk(&entries, hunk);
        assert_eq!(
            parts.iter().map(changed).collect::<Vec<_>>(),
            vec![
                vec!["-  return false;", "+  return true;"],
                vec![
                    "+#ifdef MOZ_DIAGNOSTIC_ASSERT_ENABLED",
                    "+// Whether it's orphaned.",
                    "+bool IsOrphaned() const {",
                    "+  return true;",
                    "+}",
                    "+#endif",
                    "+",
                ],
            ]
        );
        assert_eq!(hunk_entries(&entries, &parts[1]), vec![1]);
        assert_eq!(glue_line("  # endif  // X"), Some(Glue::Closer));
        assert_eq!(glue_line("#include <a.h>"), None);
        assert_eq!(glue_line(" * More of it."), Some(Glue::Opener));
    }

    #[test]
    fn test_with_context() {
        let lines = |kinds: &str| Hunk {
            lines: kinds
                .chars()
                .enumerate()
                .map(|(i, kind)| HunkLine {
                    kind: kind.to_string(),
                    old: Some(i as u32 + 1),
                    new: Some(i as u32 + 1),
                    text: format!("{}", i),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        // (Changes at 2 and 12, with 2 lines of context: two hunks; at 2 and
        // 5: one.)
        let far = with_context(&lines("  -         +   "), 2);
        assert_eq!(far.len(), 2);
        assert_eq!(far[0].lines.first().unwrap().text, "0");
        assert_eq!(far[0].lines.last().unwrap().text, "4");
        assert_eq!(far[1].lines.first().unwrap().text, "10");
        let near = with_context(&lines("  -  +     "), 2);
        assert_eq!(near.len(), 1);
        assert_eq!(near[0].lines.len(), 8);
    }

    #[test]
    fn test_group_patches() {
        let patches = vec![
            patch("a", &["x.h", "x.cpp"], 1, 50),
            patch("b", &["x.cpp", "y.cpp"], 1, 50),
            // (Too big to join, and alone.)
            patch("c", &["y.cpp"], 1, 500),
            patch("d", &["z.cpp"], 2, 10),
            // (Shares x.h with the first group, but isn't next to it.)
            patch("e", &["x.h"], 3, 10),
        ];
        let groups = group_patches(&patches);
        let members: Vec<Vec<usize>> = groups.iter().map(|g| g.patches.clone()).collect();
        assert_eq!(members, vec![vec![0, 1], vec![2], vec![3], vec![4]]);
        assert_eq!(groups[0].shared[0], "x.cpp");
        assert_eq!(groups[0].honorary, vec![2, 4]);
        assert_eq!(groups[2].honorary, Vec::<usize>::new());
    }

    /// Bug 2090040's push 2be539751b0f, its patches' files: 1 and 5 share
    /// PBackground's files (but aren't consecutive), 3 and 4
    /// NeckoChannelParams.ipdlh and BackgroundUtils.cpp, 5 and 6 only
    /// dom/storage, and 2 nothing; and all of them share ipc/glue, but 2 and
    /// 6, and the bug.
    #[test]
    fn test_group_patches_bug_2090040() {
        let bug = 2090040;
        let patches = vec![
            patch(
                "1",
                &[
                    "dom/broadcastchannel/BroadcastChannel.cpp",
                    "dom/network/UDPSocketChild.cpp",
                    "dom/storage/StorageActivityService.cpp",
                    "ipc/glue/BackgroundChildImpl.cpp",
                    "ipc/glue/BackgroundChildImpl.h",
                    "ipc/glue/BackgroundParentImpl.cpp",
                    "ipc/glue/BackgroundParentImpl.h",
                    "ipc/glue/PBackground.ipdl",
                ],
                bug,
                126,
            ),
            patch(
                "2",
                &[
                    "netwerk/protocol/http/HttpChannelChild.cpp",
                    "netwerk/protocol/http/HttpChannelParent.cpp",
                    "netwerk/protocol/http/PHttpChannel.ipdl",
                ],
                bug,
                22,
            ),
            patch(
                "3",
                &[
                    "dom/serviceworkers/ServiceWorkerPrivate.cpp",
                    "ipc/glue/BackgroundUtils.cpp",
                    "ipc/glue/BackgroundUtils.h",
                    "netwerk/ipc/NeckoChannelParams.ipdlh",
                ],
                bug,
                83,
            ),
            patch(
                "4",
                &[
                    "ipc/glue/BackgroundUtils.cpp",
                    "netwerk/ipc/DocumentLoadListener.cpp",
                    "netwerk/ipc/NeckoChannelParams.ipdlh",
                    "netwerk/ipc/NeckoParent.cpp",
                ],
                bug,
                129,
            ),
            patch(
                "5",
                &[
                    "dom/storage/LocalStorageManager.cpp",
                    "dom/storage/PBackgroundLocalStorageCache.ipdl",
                    "dom/storage/StorageIPC.cpp",
                    "ipc/glue/BackgroundChildImpl.cpp",
                    "ipc/glue/BackgroundChildImpl.h",
                    "ipc/glue/BackgroundParentImpl.cpp",
                    "ipc/glue/BackgroundParentImpl.h",
                    "ipc/glue/PBackground.ipdl",
                ],
                bug,
                124,
            ),
            patch(
                "6",
                &[
                    "dom/storage/PBackgroundSessionStorageCache.ipdl",
                    "dom/storage/SessionStorageManager.cpp",
                    "toolkit/components/sessionstore/SessionStoreUtils.cpp",
                ],
                bug,
                53,
            ),
        ];
        let groups = group_patches(&patches);
        let members: Vec<Vec<usize>> = groups.iter().map(|g| g.patches.clone()).collect();
        assert_eq!(members, vec![vec![0], vec![1], vec![2, 3], vec![4, 5]]);
        assert_eq!(groups[0].honorary, vec![4]);
        assert_eq!(groups[3].honorary, vec![0]);
        assert_eq!(groups[3].shared, vec!["dom/storage/"]);
    }

    #[test]
    fn test_hunk_hash_ignores_context() {
        let files = parse_diff(DIFF);
        let mut moved = files[0].hunks[0].clone();
        for line in &mut moved.lines {
            line.old = line.old.map(|n| n + 10);
            line.new = line.new.map(|n| n + 10);
            if line.kind == " " {
                line.text.push_str(" // changed context");
            }
        }
        assert_eq!(
            hunk_hash("a.cpp", &files[0].hunks[0]),
            hunk_hash("a.cpp", &moved)
        );
    }

    #[test]
    fn test_token_index_covered() {
        let mut index = TokenIndex::default();
        index.runs.insert(
            ("c0".to_string(), "a.cpp".to_string()),
            vec![(0, 4), (10, 19)],
        );
        let run = |first: u32, last: u32| TokenRun {
            commit: "c0".to_string(),
            path: "a.cpp".to_string(),
            first,
            last,
        };
        assert_eq!(index.covered(&run(0, 4)), 5);
        assert_eq!(
            index.covered(&run(3, 12)),
            5,
            "2 of the first run, 3 of the second"
        );
        assert_eq!(index.covered(&run(5, 9)), 0);
        assert_eq!(index.covered(&run(15, 30)), 5);
        let other = TokenRun {
            path: "b.cpp".to_string(),
            ..run(0, 4)
        };
        assert_eq!(index.covered(&other), 0, "another path's tokens");
    }

    /// A removed file of `count` lines, line n's tokens commit c0's a.cpp's
    /// n*10..n*10+9, in one hunk.
    fn removed_file(count: u32) -> ReviewFile {
        let lines: Vec<HunkLine> = (1..=count)
            .map(|n| HunkLine {
                kind: "-".to_string(),
                old: Some(n),
                text: format!("  Line{}();", n),
                then_tokens: vec![TokenRun {
                    commit: "c0".to_string(),
                    path: "a.cpp".to_string(),
                    first: n * 10,
                    last: n * 10 + 9,
                }],
                ..Default::default()
            })
            .collect();
        ReviewFile {
            id: "f:r2:a.cpp".to_string(),
            path: "a.cpp".to_string(),
            old_path: None,
            status: "removed".to_string(),
            path_kind: "normal".to_string(),
            subsystem: None,
            defs: vec![],
            hunks: vec![ReviewHunk {
                id: "h:r2:a.cpp:x".to_string(),
                def: None,
                section: Section::Uses,
                added: 0,
                removed: count,
                lines,
                moved: vec![],
                moved_to: vec![],
                diff_hunk: 0,
                expand_before: vec![],
                expand_after: vec![],
                beyond_before: 0,
                beyond_after: 0,
                continues_before: None,
                continues_after: None,
                changed_later: vec![],
                folded_into_move: false,
                renames_only: vec![],
            }],
            truncated: false,
            removed: None,
            rivals: None,
            rival_of: None,
            old_defs: vec![],
            reorders: vec![],
        }
    }

    #[test]
    fn test_removed_summary() {
        assert!(removed_file(31).summarized());
        assert!(!removed_file(30).summarized(), "30 lines are shown");
        let mut kept = removed_file(40);
        kept.status = "changed".to_string();
        assert!(!kept.summarized(), "only removed files");

        // (Its lines 1-10 moved to b.cpp, in two places, and 11-12 to c.cpp;
        // a copy by patch 1 has lines 1-30 (and line 31's first half), one by
        // patch 2 none of them; lines 33-40 are blank, with no tokens.)
        let mut file = removed_file(40);
        let to = |path: &str, first: u32, element: &str| MovedTo {
            path: path.to_string(),
            first,
            last: first + 4,
            element: element.to_string(),
            def: None,
            lines: vec![],
        };
        let moved_to = vec![
            to("b.cpp", 5, "e1"),
            to("b.cpp", 50, "e2"),
            to("c.cpp", 1, "e3"),
        ];
        for (l, line) in file.hunks[0].lines.iter_mut().enumerate() {
            line.moved_to = match l {
                0..=4 => Some(0),
                5..=9 => Some(1),
                10..=11 => Some(2),
                _ => None,
            };
            if l >= 32 {
                line.then_tokens.clear();
            }
        }
        let mut copy = TokenIndex::default();
        copy.runs.insert(
            ("c0".to_string(), "a.cpp".to_string()),
            vec![(10, 309), (310, 313)],
        );
        let copies = vec![
            (0, "a2.cpp".to_string(), Some(copy)),
            (1, "a3.cpp".to_string(), Some(TokenIndex::default())),
        ];
        let summary = removed_summary(&file, &moved_to, &copies, &BTreeSet::new());
        assert_eq!(
            (
                summary.section,
                summary.lines,
                summary.known,
                summary.elsewhere
            ),
            (Section::Uses, 40, 32, 30),
            "lines 1-30 elsewhere; 31 (4 of 10 tokens) and 32 not; 33-40 blank"
        );
        assert_eq!(
            (summary.rest.clone(), summary.rest_more),
            (vec![(31, 32)], 0)
        );
        // (Its ranges: blank lines don't split them, a line elsewhere does,
        // and the first `SUMMARY_PLACES` of them are kept.)
        let mut ranged = removed_file(40);
        for (l, line) in ranged.hunks[0].lines.iter_mut().enumerate() {
            match l + 1 {
                2 | 20 => line.then_tokens.clear(),
                4 | 10 | 12 | 14 | 16 => line.moved_to = Some(0),
                _ => {}
            }
        }
        let ranges = removed_summary(&ranged, &moved_to[..1], &[], &BTreeSet::new());
        assert_eq!(
            (
                ranges.rest.clone(),
                ranges.rest_more,
                ranges.rest_beyond.clone()
            ),
            (
                vec![(1, 3), (5, 9), (11, 11), (13, 13)],
                2,
                vec![(15, 15), (17, 40)]
            ),
            "and 15, 17-40"
        );
        // ("Its other N lines" links to them all, and "N more places" to
        // those past the first.)
        ranged.removed = Some(ranges);
        let removing = ReviewPatch {
            rev: "r2".to_string(),
            files: vec![ranged.clone()],
            ..Default::default()
        };
        let html = removed_summary_html(
            "t",
            "explore/bug/1",
            &removing,
            &ranged,
            ranged.removed.as_ref().unwrap(),
        );
        assert!(
            html.contains(r##"Its <a href="/t/explore/bug/1/source-parent/r2/a.cpp#1-3,5-9,11,13,15,17-40">other "##)
                && html.contains(r##"<a href="/t/explore/bug/1/source-parent/r2/a.cpp#15,17-40">2 more places</a>"##),
            "{}",
            html
        );
        // (And its lines without tokens the history follows, counted, so that
        // all of its lines are accounted for.)
        let mut untracked = ranged.clone();
        untracked.removed = None;
        for (l, line) in untracked.hunks[0].lines.iter_mut().enumerate() {
            match l + 1 {
                30 => {
                    line.text = String::new();
                    line.then_tokens.clear();
                }
                31 | 32 => {
                    line.text = "}".to_string();
                    line.then_tokens.clear();
                }
                _ => {}
            }
        }
        let untracked_summary = removed_summary(&untracked, &moved_to[..1], &[], &BTreeSet::new());
        assert_eq!(
            (
                untracked_summary.blank_lines,
                untracked_summary.untracked_lines,
                untracked_summary.untracked_example.as_deref()
            ),
            (1, 4, Some("Line2();")),
            "lines 2 and 20 have no tokens either"
        );
        let html = removed_summary_html(
            "t",
            "explore/bug/1",
            &removing,
            &untracked,
            &untracked_summary,
        );
        assert!(
            html.contains("<p>Its remaining 5 lines are blank (1) or have no tokens the history follows (4, ex: <code>Line2();</code>), so where they went isn't known.</p>"),
            "{}",
            html
        );
        assert_eq!(
            summary.copies,
            vec![
                RemovedCopy {
                    patch: 0,
                    path: "a2.cpp".to_string(),
                    lines: 30
                },
                RemovedCopy {
                    patch: 1,
                    path: "a3.cpp".to_string(),
                    lines: 0
                },
            ]
        );
        assert_eq!(
            summary.moves,
            vec![
                RemovedMove {
                    path: "b.cpp".to_string(),
                    lines: 10,
                    places: vec![moved_to[0].clone(), moved_to[1].clone()],
                    more: 0,
                },
                RemovedMove {
                    path: "c.cpp".to_string(),
                    lines: 2,
                    places: vec![moved_to[2].clone()],
                    more: 0,
                },
            ]
        );

        let patch = ReviewPatch {
            rev: "r2".to_string(),
            ..patch("r2", &[], 1, 0)
        };
        file.removed = Some(summary);
        file.hunks.clear();
        let html = removed_summary_html(
            "t",
            "explore/bug/1",
            &patch,
            &file,
            file.removed.as_ref().unwrap(),
        );
        assert_eq!(
            html,
            concat!(
                r#"<div class="tr-removed-summary">"#,
                r#"<p>It had 40 lines, left out here: <a href="/t/explore/bug/1/source-parent/r2/a.cpp">the file as it was</a> has them.</p>"#,
                r##"<p><a href="#tr-patch-1">Patch 1</a> copied it to <a href="/t/rev/r2/a2.cpp?stack=explore/bug/1">a2.cpp</a>, which has 30 of its lines (93%).</p>"##,
                r##"<p><a href="#tr-patch-2">Patch 2</a> copied it to <a href="/t/rev/r2/a3.cpp?stack=explore/bug/1">a3.cpp</a>, which has none of its lines.</p>"##,
                r##"<p>12 of its lines moved: 10 to b.cpp (<a href="#e1">lines 5&ndash;9</a> and <a href="#e2">lines 50&ndash;54</a>) and 2 to c.cpp (<a href="#e3">lines 1&ndash;5</a>).</p>"##,
                r##"<p>Its other 2 lines didn't go elsewhere: <a href="/t/explore/bug/1/source-parent/r2/a.cpp#31-32">lines 31&ndash;32</a>.</p><p>Its remaining 8 lines have no tokens the history follows (ex: <code>Line33();</code>), so where they went isn't known.</p>"##,
                "</div>"
            )
        );

        // (A copy with all of its lines, two of the same patch's.)
        let all = RemovedSummary {
            section: Section::Uses,
            lines: 15169,
            known: 13000,
            elsewhere: 13000,
            copies: vec![
                RemovedCopy {
                    patch: 0,
                    path: "Inner.cpp".to_string(),
                    lines: 13000,
                },
                RemovedCopy {
                    patch: 0,
                    path: "Outer.cpp".to_string(),
                    lines: 13000,
                },
            ],
            moves: vec![],
            rest: vec![],
            rest_more: 0,
            rest_beyond: vec![],
            blank_lines: 0,
            untracked_lines: 0,
            untracked_example: None,
            boilerplate: vec![],
            boilerplate_lines: 0,
        };
        let html = removed_summary_html("t", "explore/bug/1", &patch, &file, &all);
        assert!(html.contains("It had 15,169 lines"), "{}", html);
        assert!(
            html.contains(r#">Inner.cpp</a> and <a href="/t/rev/r2/Outer.cpp?stack=explore/bug/1">Outer.cpp</a>, which have all of its lines.</p>"#),
            "{}",
            html
        );
        assert!(!html.contains("didn't go elsewhere"), "{}", html);
        // (Copies with all but a few of its lines, ex: bug 1416384's, whose
        // license headers the history doesn't follow into them.)
        let most = RemovedSummary {
            elsewhere: 12995,
            copies: all
                .copies
                .iter()
                .map(|copy| RemovedCopy {
                    lines: 12995,
                    ..copy.clone()
                })
                .collect(),
            rest: vec![(1, 5)],
            ..all.clone()
        };
        let html = removed_summary_html("t", "explore/bug/1", &patch, &file, &most);
        assert!(
            html.contains("which have all but 5 of its lines.</p>"),
            "{}",
            html
        );
        assert!(
            html.contains(r##"<p>Its other 5 lines didn't go elsewhere: <a href="/t/explore/bug/1/source-parent/r2/a.cpp#1-5">lines 1&ndash;5</a>.</p>"##),
            "{}",
            html
        );
        // (Its license header, which the history keeps each file's own,
        // rather than the rest: ex: bug 1416384's copies, which have all of
        // nsGlobalWindow.cpp's lines but lines 1-5's.)
        let headed = RemovedSummary {
            known: 12995,
            boilerplate: vec![(1, 5)],
            boilerplate_lines: 5,
            ..most.clone()
        };
        let html = removed_summary_html("t", "explore/bug/1", &patch, &file, &headed);
        assert!(
            html.contains("which have all of its lines.</p>"),
            "{}",
            html
        );
        assert!(
            html.contains(r##"<p>Its license header (<a href="/t/explore/bug/1/source-parent/r2/a.cpp#1-5">lines 1&ndash;5</a>) stays its own: the history only follows license headers and modelines from file to file into verbatim copies"##),
            "{}",
            html
        );
        assert!(!html.contains("didn't go elsewhere"), "{}", html);
        // (Nothing elsewhere; and nothing known, ex: a remote server's.)
        let none = RemovedSummary {
            copies: vec![],
            elsewhere: 0,
            ..all.clone()
        };
        let html = removed_summary_html("t", "explore/bug/1", &patch, &file, &none);
        assert!(
            html.contains("<p>None of its lines moved to the patch's other files.</p>"),
            "{}",
            html
        );
        let unknown = RemovedSummary {
            known: 0,
            ..none.clone()
        };
        let html = removed_summary_html("t", "explore/bug/1", &patch, &file, &unknown);
        assert!(!html.contains("None of its lines"), "{}", html);
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1000), "1,000");
        assert_eq!(thousands(1234567), "1,234,567");
    }

    #[test]
    fn test_boilerplate_lines() {
        let text = concat!(
            "/* -*- Mode: C++; tab-width: 8; indent-tabs-mode: nil; c-basic-offset: 2 -*- */\n",
            "/* This Source Code Form is subject to the terms of the Mozilla Public\n",
            " * License, v. 2.0. If a copy of the MPL was not distributed with this\n",
            " * file, You can obtain one at http://mozilla.org/MPL/2.0/. */\n",
            "\n",
            "// Gears turn.\n",
            "int Gear() { return 1; }\n",
        );
        assert_eq!(
            boilerplate_lines("a.cpp", text),
            BTreeSet::from([1, 2, 3, 4]),
            "its modeline and license header, not its comment or code"
        );
        // (A removed file's boilerplate which didn't go elsewhere is its
        // boilerplate's, not its rest's.)
        let file = removed_file(40);
        let summary = removed_summary(&file, &[], &[], &BTreeSet::from([1, 2, 3, 39]));
        assert_eq!(
            (
                summary.known,
                summary.boilerplate.clone(),
                summary.boilerplate_lines,
                summary.rest.clone()
            ),
            (36, vec![(1, 3), (39, 39)], 4, vec![(4, 40)])
        );
    }

    /// A hunk of a.cpp, in its definition `def` (if any), of lines of a kind
    /// ("+" or "-"), from line `first`, each `text` with its number.
    fn kind_hunk(
        id: &str,
        def: Option<&str>,
        kind: &str,
        first: u32,
        texts: &[&str],
    ) -> ReviewHunk {
        ReviewHunk {
            id: id.to_string(),
            def: def.map(str::to_string),
            section: Section::Uses,
            lines: texts
                .iter()
                .enumerate()
                .map(|(i, text)| HunkLine {
                    kind: kind.to_string(),
                    old: (kind == "-").then_some(first + i as u32),
                    new: (kind == "+").then_some(first + i as u32),
                    text: text.to_string(),
                    ..Default::default()
                })
                .collect(),
            added: 0,
            removed: 0,
            moved: vec![],
            moved_to: vec![],
            diff_hunk: 0,
            expand_before: vec![],
            expand_after: vec![],
            beyond_before: 0,
            beyond_after: 0,
            continues_before: None,
            continues_after: None,
            changed_later: vec![],
            folded_into_move: false,
            renames_only: vec![],
        }
    }

    #[test]
    fn test_moved_lines_copies_lineages() {
        // (a.cpp and b.cpp are copies of orig.cpp, whose tokens they share:
        // the patch edits a.cpp's line in place, and removes b.cpp's, as
        // bug 1416384's patch 13 did EnsureScriptEnvironment's in
        // nsGlobalWindowOuter.cpp and nsGlobalWindowInner.cpp.)
        let run = |commit: &str, path: &str, first: u32, last: u32| TokenRun {
            commit: commit.to_string(),
            path: path.to_string(),
            first,
            last,
        };
        let line = |kind: &str, n: u32, text: &str, tokens: Vec<TokenRun>| HunkLine {
            kind: kind.to_string(),
            old: Some(n).filter(|_| kind != "+"),
            new: Some(n).filter(|_| kind != "-"),
            text: text.to_string(),
            then_tokens: if kind == "-" { tokens.clone() } else { vec![] },
            now_tokens: if kind == "+" { tokens } else { vec![] },
            ..Default::default()
        };
        let mut patch = patch("r9", &["a.cpp", "b.cpp"], 1, 2);
        patch.files[0].hunks = vec![ReviewHunk {
            lines: vec![
                line(
                    "-",
                    5,
                    "  if (outer->Get()) {",
                    vec![run("c0", "orig.cpp", 10, 16)],
                ),
                line(
                    "+",
                    5,
                    "  if (Get()) {",
                    vec![run("c0", "orig.cpp", 12, 16), run("r9", "a.cpp", 0, 1)],
                ),
            ],
            ..kind_hunk("ha", None, "+", 1, &[])
        }];
        patch.files[1].hunks = vec![ReviewHunk {
            lines: vec![
                line(
                    "-",
                    5,
                    "  if (outer->Get()) {",
                    vec![run("c0", "orig.cpp", 10, 16)],
                ),
                line(
                    "+",
                    5,
                    "  return outer->Get();",
                    vec![run("r9", "b.cpp", 0, 6)],
                ),
            ],
            ..kind_hunk("hb", None, "+", 1, &[])
        }];
        let (mut moved, mut moved_to) = (vec![], vec![]);
        add_moved_lines(&mut moved, &mut moved_to, &mut patch);
        assert_eq!(
            patch.files[0].hunks[0].lines[1].moved, None,
            "a.cpp's line is an edit, not b.cpp's"
        );
        assert_eq!(
            patch.files[1].hunks[0].lines[0].moved_to, None,
            "and b.cpp's removal didn't move to it"
        );
        assert!(moved.is_empty() && moved_to.is_empty());
    }

    #[test]
    fn test_later_removals_in_class() {
        // (c.h: patch 1 adds C's members mA, mB and F (on two lines); patch 2
        // changes mB and F's second line; patch 3 removes mA, whose own
        // member wasn't changed, its sibling mB's change notwithstanding, and
        // F's first line, whose member was.)
        let line = |kind: &str, old: Option<u32>, new: Option<u32>, text: &str| HunkLine {
            kind: kind.to_string(),
            old,
            new,
            text: text.to_string(),
            ..Default::default()
        };
        let hunk = |id: &str, def: Option<&str>, lines: Vec<HunkLine>| ReviewHunk {
            lines,
            ..kind_hunk(id, def, "+", 1, &[])
        };
        let class = |rev: &str| ReviewDef {
            id: format!("d:{}:c.h:C", rev),
            pretty: "C".to_string(),
            name: "C".to_string(),
            kind: "class".to_string(),
            level: "class".to_string(),
            parent: None,
            status: "changed".to_string(),
            decl: false,
            replaces: vec![],
        };
        let mut first = patch("r1", &["c.h"], 1, 1);
        first.parent = Some("p0".to_string());
        first.files[0].defs = vec![class("r1")];
        first.files[0].hunks = vec![hunk(
            "hc1",
            Some("d:r1:c.h:C"),
            vec![
                line(" ", Some(1), Some(1), "class C {"),
                line("+", None, Some(2), "  // The A."),
                line("+", None, Some(3), "  int mA;"),
                line("+", None, Some(4), "  int mB;"),
                line("+", None, Some(5), "  void F(int a,"),
                line("+", None, Some(6), "         int b);"),
                line(" ", Some(2), Some(7), "};"),
            ],
        )];
        let mut second = patch("r2", &["c.h"], 1, 1);
        second.parent = Some("r1".to_string());
        second.files[0].hunks = vec![hunk(
            "hc2",
            None,
            vec![
                line(" ", Some(3), Some(3), "  int mA;"),
                line("-", Some(4), None, "  int mB;"),
                line("+", None, Some(4), "  long mB;"),
                line(" ", Some(5), Some(5), "  void F(int a,"),
                line("-", Some(6), None, "         int b);"),
                line("+", None, Some(6), "         long b);"),
                line(" ", Some(7), Some(7), "};"),
            ],
        )];
        let mut third = patch("r3", &["c.h"], 1, 1);
        third.parent = Some("r2".to_string());
        third.files[0].hunks = vec![hunk(
            "hc3",
            None,
            vec![
                line(" ", Some(1), Some(1), "class C {"),
                line("-", Some(2), None, "  // The A."),
                line("-", Some(3), None, "  int mA;"),
                line(" ", Some(4), Some(2), "  long mB;"),
                line("-", Some(5), None, "  void F(int a,"),
                line(" ", Some(6), Some(3), "         long b);"),
            ],
        )];
        let mut view = ReviewView {
            push: "r3".to_string(),
            key: String::new(),
            indices: vec![],
            patches: vec![first, second, third],
            groups: vec![],
            task_selections: 0,
            truncated: false,
            semantic_head: None,
            semantic_failure: None,
            semantic_trunk: None,
            landed: vec![],
            slicing: None,
            sym_infos: None,
            blame_infos: vec![],
            later: vec![],
            moved: vec![],
            moved_to: vec![],
            block_sym_info: None,
            landed_of: None,
            semantic_pending: None,
        };
        let texts: BTreeMap<(String, String), Option<String>> = [
            ("p0", "c.h", "class C {\n};\n"),
            ("r1", "c.h", "class C {\n  // The A.\n  int mA;\n  int mB;\n  void F(int a,\n         int b);\n};\n"),
            ("r2", "c.h", "class C {\n  // The A.\n  int mA;\n  long mB;\n  void F(int a,\n         long b);\n};\n"),
            ("r3", "c.h", "class C {\n  long mB;\n         long b);\n};\n"),
        ]
        .iter()
        .map(|(rev, path, text)| ((rev.to_string(), path.to_string()), Some(text.to_string())))
        .collect();
        add_later_changes(&mut view, &texts);
        let c = &view.patches[0].files[0].hunks[0];
        let groups: Vec<(usize, bool, bool, u32, u32)> = c
            .changed_later
            .iter()
            .map(|group| {
                (
                    group.patch,
                    group.removed,
                    group.intact,
                    group.first,
                    group.last,
                )
            })
            .collect();
        // (Patch 3's removals are one group: mA (and its comment) intact, F's
        // first line not; so the group isn't, as some of its lines' members
        // changed first.)
        assert_eq!(
            groups,
            vec![(1, false, true, 4, 6), (2, true, false, 2, 5)],
            "{:?}",
            c.changed_later
        );
        // (Without F's line among them, mA's removal is intact, though its
        // sibling mB changed first.)
        let blocks = statement_blocks(&c.lines);
        assert_eq!(
            blocks,
            vec![
                Some(0),
                Some(1),
                Some(1),
                Some(2),
                Some(3),
                Some(3),
                Some(4)
            ]
        );
        let fates: BTreeMap<usize, LineFate> = [
            (
                1,
                LineFate {
                    changed: Some(2),
                    lost: None,
                },
            ),
            (
                2,
                LineFate {
                    changed: Some(2),
                    lost: None,
                },
            ),
            (
                3,
                LineFate {
                    changed: Some(1),
                    lost: None,
                },
            ),
            (
                4,
                LineFate {
                    changed: Some(2),
                    lost: None,
                },
            ),
            (
                5,
                LineFate {
                    changed: Some(1),
                    lost: None,
                },
            ),
        ]
        .into_iter()
        .collect();
        let file = &view.patches[0].files[0];
        assert!(lines_intact(
            file,
            c,
            &fates,
            &[1, 2].into_iter().collect(),
            2
        ));
        assert!(!lines_intact(
            file,
            c,
            &fates,
            &[4].into_iter().collect(),
            2
        ));
        // (Outside a class, its siblings count.)
        let mut outside = c.clone();
        outside.def = None;
        assert!(!lines_intact(
            file,
            &outside,
            &fates,
            &[1, 2].into_iter().collect(),
            2
        ));
    }

    #[test]
    fn test_later_removals() {
        // (a.cpp: patch 1 adds a call, patch 2 changes its last argument, and
        // patch 3 removes its first: a removal after a change around it.
        // b.cpp: patch 1 adds F, which patch 3 removes as it is.)
        let line = |kind: &str, old: Option<u32>, new: Option<u32>, text: &str| HunkLine {
            kind: kind.to_string(),
            old,
            new,
            text: text.to_string(),
            ..Default::default()
        };
        let hunk = |id: &str, lines: Vec<HunkLine>| ReviewHunk {
            lines,
            ..kind_hunk(id, None, "+", 1, &[])
        };
        let mut first = patch("r1", &["a.cpp", "b.cpp"], 1, 1);
        first.parent = Some("p0".to_string());
        first.files[0].hunks = vec![hunk(
            "ha1",
            vec![
                line(" ", Some(1), Some(1), "a"),
                line("+", None, Some(2), "call("),
                line("+", None, Some(3), "  one,"),
                line("+", None, Some(4), "  two);"),
                line(" ", Some(2), Some(5), "b"),
            ],
        )];
        first.files[1].hunks = vec![hunk(
            "hb1",
            vec![
                line(" ", Some(1), Some(1), "x"),
                line("+", None, Some(2), "void F() {"),
                line("+", None, Some(3), "  f();"),
                line("+", None, Some(4), "}"),
                line(" ", Some(2), Some(5), "y"),
            ],
        )];
        let mut second = patch("r2", &["a.cpp"], 1, 1);
        second.parent = Some("r1".to_string());
        second.files[0].hunks = vec![hunk(
            "ha2",
            vec![
                line(" ", Some(3), Some(3), "  one,"),
                line("-", Some(4), None, "  two);"),
                line("+", None, Some(4), "  three);"),
                line(" ", Some(5), Some(5), "b"),
            ],
        )];
        let mut third = patch("r3", &["a.cpp", "b.cpp"], 1, 1);
        third.parent = Some("r2".to_string());
        third.files[0].hunks = vec![hunk(
            "ha3",
            vec![
                line(" ", Some(2), Some(2), "call("),
                line("-", Some(3), None, "  one,"),
                line(" ", Some(4), Some(3), "  three);"),
                line(" ", Some(5), Some(4), "b"),
            ],
        )];
        third.files[1].hunks = vec![hunk(
            "hb3",
            vec![
                line(" ", Some(1), Some(1), "x"),
                line("-", Some(2), None, "void F() {"),
                line("-", Some(3), None, "  f();"),
                line("-", Some(4), None, "}"),
                line(" ", Some(5), Some(2), "y"),
            ],
        )];
        let mut view = ReviewView {
            push: "r3".to_string(),
            key: String::new(),
            indices: vec![],
            patches: vec![first, second, third],
            groups: vec![],
            task_selections: 0,
            truncated: false,
            semantic_head: None,
            semantic_failure: None,
            semantic_trunk: None,
            landed: vec![],
            slicing: None,
            sym_infos: None,
            blame_infos: vec![],
            later: vec![],
            moved: vec![],
            moved_to: vec![],
            block_sym_info: None,
            landed_of: None,
            semantic_pending: None,
        };
        let texts: BTreeMap<(String, String), Option<String>> = [
            ("p0", "a.cpp", "a\nb\n"),
            ("r1", "a.cpp", "a\ncall(\n  one,\n  two);\nb\n"),
            ("r2", "a.cpp", "a\ncall(\n  one,\n  three);\nb\n"),
            ("r3", "a.cpp", "a\ncall(\n  three);\nb\n"),
            ("p0", "b.cpp", "x\ny\n"),
            ("r1", "b.cpp", "x\nvoid F() {\n  f();\n}\ny\n"),
            ("r2", "b.cpp", "x\nvoid F() {\n  f();\n}\ny\n"),
            ("r3", "b.cpp", "x\ny\n"),
        ]
        .iter()
        .map(|(rev, path, text)| ((rev.to_string(), path.to_string()), Some(text.to_string())))
        .collect();
        add_later_changes(&mut view, &texts);
        let a = &view.patches[0].files[0].hunks[0];
        let summary = |group: &LaterGroup| {
            (
                group.patch,
                group.removed,
                group.intact,
                group
                    .lines
                    .iter()
                    .filter(|l| l.changed_since)
                    .map(|l| l.text.clone())
                    .collect::<Vec<_>>(),
            )
        };
        assert_eq!(
            a.changed_later.iter().map(summary).collect::<Vec<_>>(),
            vec![
                (1, false, true, vec![]),
                (2, true, false, vec!["  three);".to_string()]),
            ],
            "patch 2 changes `two`; patch 3 removes `one`, after patch 2's change around it"
        );
        assert!(a.lines[2].later_removed && !a.lines[3].later_removed);
        // (Patch 3's removal is shown again, saying why: patch 2 changed the
        // hunk's other lines first, linked to its hunk; asuth, 2026-12-15.)
        let html = later_html("t", a);
        assert!(
            html.contains(&format!(
                r##"line 3 here, shown because <a href="#{}" title="">patch 2</a> changed this hunk's other lines first (line 4 here), among lines changed since this patch (tinted):"##,
                a.changed_later[0].element
            )),
            "{}",
            html
        );
        // (And without an earlier patch's change, that where some lines went
        // isn't known.)
        let mut lost = a.clone();
        lost.changed_later.remove(0);
        let html = later_html("t", &lost);
        assert!(
            html.contains(
                "shown because where some of this hunk's lines went before it isn't known"
            ),
            "{}",
            html
        );
        let b = &view.patches[0].files[1].hunks[0];
        assert_eq!(
            b.changed_later.iter().map(summary).collect::<Vec<_>>(),
            vec![(2, true, true, vec![])],
            "patch 3 removes F as patch 1 has it"
        );
        let html = later_html("t", b);
        assert!(
            html.contains(r##"Removed in <a href="#"##)
                && html.contains("as shown above (lines 2&ndash;4 here).</div></div>"),
            "{}",
            html
        );
        assert!(
            !html.contains("then-now"),
            "without its lines again: {}",
            html
        );
        assert!(
            html.contains(r#" data-patch="3"><div class="tr-later-head">"#),
            "naming its patch, for its rows' notes: {}",
            html
        );
        // (A backout's removal says it's a backout's.)
        let mut backed_out = b.clone();
        backed_out.changed_later[0].backout = true;
        let html = later_html("t", &backed_out);
        assert!(
            html.contains("patch 3</a> (a backout) as shown above")
                && html.contains(r#" data-patch="3" data-backout>"#),
            "{}",
            html
        );
        // (With its patch's label, its summary in full on hover, and a
        // backout's label which says so doesn't say it again; see
        // `patch_labels`.)
        let mut labeled = b.clone();
        labeled.changed_later[0].summary = "Bug 1 - Part 3: Remove F, r=me".to_string();
        labeled.changed_later[0].label = "Remove F".to_string();
        let html = later_html("t", &labeled);
        assert!(
            html.contains(r#"patch 3</a> <q class="tr-patch-label" title="Bug 1 - Part 3: Remove F, r=me">Remove F</q> as shown above"#),
            "{}",
            html
        );
        labeled.changed_later[0].backout = true;
        labeled.changed_later[0].label = "Backed out changeset 0123456789ab".to_string();
        let html = later_html("t", &labeled);
        assert!(
            html.contains(">Backed out changeset 0123456789ab</q> as shown above")
                && !html.contains("(a backout)"),
            "{}",
            html
        );
        let html = later_html("t", a);
        assert!(html.contains("Changed in <a"), "{}", html);
        assert!(
            html.contains("(line 4 here), among lines changed since this patch (tinted):"),
            "{}",
            html
        );
        assert!(html.contains("tr-changed-since"), "{}", html);
        // (A line both moved and changed later has both classes, and both
        // data attributes.)
        let both = HunkLine {
            moved: Some(4),
            later: Some(7),
            later_removed: true,
            ..line("+", None, Some(2), "z")
        };
        let row = side_html(&[both], false, "k", "o");
        assert!(
            row.contains(r#"class="source-line-with-number tr-line tr-added tr-later tr-later-removed tr-moved" data-later="7" data-moved="4""#),
            "{}",
            row
        );
    }

    #[test]
    fn test_hunk_position() {
        // (A hunk replacing its definition's head: its removed lines first,
        // at their old lines, are where its added lines are.)
        let mut head = kind_hunk("h", Some("d:C"), "-", 263, &["class Old : public A,"]);
        head.lines.extend(
            kind_hunk("h", None, "+", 218, &["class C : public A,"])
                .lines
                .into_iter(),
        );
        assert_eq!(head.position(), Some(218));
        // (So it's before C's methods after it, at 244, rather than after.)
        assert!(
            head.position() < kind_hunk("m", None, "+", 244, &["  static C* Cast();"]).position()
        );
        // (A hunk only removing lines is at its old lines.)
        assert_eq!(
            kind_hunk("r", None, "-", 1985, &["};"]).position(),
            Some(1985)
        );
    }

    #[test]
    fn test_removed_lead() {
        // (A hunk only removing lines says so before its "was lines", naming
        // its definition, ex: bug 1416384's DialogValueHolder's.)
        let mut file = removed_file(40);
        file.defs.push(ReviewDef {
            id: "d:c".to_string(),
            pretty: "mozilla::DialogValueHolder".to_string(),
            name: "DialogValueHolder".to_string(),
            kind: "class".to_string(),
            level: "class".to_string(),
            parent: None,
            status: "changed".to_string(),
            decl: false,
            replaces: vec![],
        });
        let removal = kind_hunk(
            "h:r",
            Some("d:c"),
            "-",
            221,
            &["  nsCOMPtr<nsIVariant> mValue;"],
        );
        let html = hunk_html("t", "r2", "explore/bug/1", 0, &file, &removal, false);
        assert!(
            html.contains(r#"<span class="tr-hunk-lead">Removed from <code title="mozilla::DialogValueHolder">DialogValueHolder</code>:</span> <a class="tr-hunk-lines""#),
            "{}",
            html
        );
        assert!(
            html.contains(">was line 221</a>"),
            "its lines as before: {}",
            html
        );
        let bare = kind_hunk("h:b", None, "-", 5, &["int x;"]);
        assert!(
            hunk_html("t", "r2", "explore/bug/1", 0, &file, &bare, false)
                .contains(r#"<span class="tr-hunk-lead">Removed:</span> "#)
        );
        let added = kind_hunk("h:a", Some("d:c"), "+", 5, &["int y;"]);
        assert!(
            !hunk_html("t", "r2", "explore/bug/1", 0, &file, &added, false)
                .contains("tr-hunk-lead")
        );
        assert!(
            !hunk_html("t", "r2", "explore/bug/1", 0, &file, &removal, true)
                .contains("tr-hunk-lead"),
            "a hunk folded onto its definition's heading has that heading"
        );
    }

    #[test]
    fn test_fold_moved_removals() {
        // (GetFoo moved up its file, within its definition's heading; Bar's
        // removal also has a line that didn't move; Baz moved into another
        // definition.)
        let mut patch = ReviewPatch {
            rev: "r3".to_string(),
            ..patch("r3", &["a.cpp"], 1, 0)
        };
        let to = |hunk: &ReviewHunk| MovedTo {
            path: "a.cpp".to_string(),
            first: 1,
            last: 2,
            element: element_id(&hunk.id, hunk.section),
            def: None,
            lines: vec![],
        };
        let new_foo = kind_hunk(
            "h:new-foo",
            Some("d:foo"),
            "+",
            10,
            &["int GetFoo() {", "}"],
        );
        let mut old_foo = kind_hunk(
            "h:old-foo",
            Some("d:foo"),
            "-",
            90,
            &["int GetFoo() {", "}", ""],
        );
        let new_bar = kind_hunk("h:new-bar", Some("d:bar"), "+", 20, &["int Bar() {", "}"]);
        let mut old_bar = kind_hunk(
            "h:old-bar",
            Some("d:bar"),
            "-",
            95,
            &["int Bar() {", "  Gone();", "}"],
        );
        let new_baz = kind_hunk("h:new-baz", Some("d:other"), "+", 30, &["int Baz() {", "}"]);
        let mut old_baz = kind_hunk("h:old-baz", Some("d:baz"), "-", 99, &["int Baz() {", "}"]);
        let moved_to = vec![to(&new_foo), to(&new_bar), to(&new_baz)];
        for line in &mut old_foo.lines[..2] {
            line.moved_to = Some(0);
        }
        old_bar.lines[0].moved_to = Some(1);
        old_bar.lines[2].moved_to = Some(1);
        for line in &mut old_baz.lines {
            line.moved_to = Some(2);
        }
        let from = MovedFrom {
            path: "a.cpp".to_string(),
            first: 90,
            last: 91,
            element: element_id("h:old-foo", Section::Uses),
            def: None,
            lines: vec![],
            was: None,
        };
        let mut new_foo = new_foo;
        new_foo.moved.push(MovedGroup {
            from: from.clone(),
            from_index: 0,
            then_path: "a.cpp".to_string(),
            lines: vec![],
        });
        patch.files[0].hunks = vec![new_foo, old_foo, new_bar, old_bar, new_baz, old_baz];
        let mut moved = vec![from];
        fold_moved_removals(&mut moved, &moved_to, &mut patch);
        let folded: Vec<bool> = patch.files[0]
            .hunks
            .iter()
            .map(|hunk| hunk.folded_into_move)
            .collect();
        assert_eq!(
            folded,
            vec![false, true, false, false, false, false],
            "GetFoo's removal, whose blank line needn't move; not Bar's (a line didn't move), nor Baz's (another definition's)"
        );
        let foo_heading = element_id("d:foo", Section::Uses);
        assert_eq!(
            (moved[0].element.as_str(), moved[0].was.as_deref()),
            (foo_heading.as_str(), Some("r3"))
        );
        let group = &patch.files[0].hunks[0].moved[0];
        assert_eq!(
            (group.from.element.as_str(), group.from.was.as_deref()),
            (foo_heading.as_str(), Some("r3"))
        );
    }

    #[test]
    fn test_moved_html_how() {
        let file = removed_file(40);
        let group = |was: &[&str], is: &[&str]| {
            let mut hunk = kind_hunk("h:x", None, "+", 1, &[]);
            let mut lines = kind_hunk("h:was", None, "-", 1, was).lines;
            lines.extend(kind_hunk("h:is", None, "+", 1, is).lines);
            hunk.moved.push(MovedGroup {
                from: MovedFrom {
                    path: "b.cpp".to_string(),
                    first: 1,
                    last: was.len() as u32,
                    element: "tr-b".to_string(),
                    def: None,
                    lines: vec![],
                    was: None,
                },
                from_index: 0,
                then_path: "b.cpp".to_string(),
                lines,
            });
            moved_html("t", "explore/bug/1", 0, &file, &hunk)
        };
        let unchanged = group(&["int F() {", "", "}"], &["int F() {", "", "}"]);
        assert!(
            unchanged.contains(
                r##"Moved from <a href="#tr-b">b.cpp lines 1&ndash;3</a>, unchanged.</div>"##
            ),
            "{}",
            unchanged
        );
        assert!(
            !unchanged.contains("then-now"),
            "with no lines again: {}",
            unchanged
        );
        let spaced = group(
            &["int F() {", "  return 1;", "}"],
            &["int F() {", "    return  1;", "", "}"],
        );
        assert!(
            spaced.contains(
                "b.cpp lines 1&ndash;3</a>, with whitespace changes to only 1 of its 3 non-blank lines, and 1 blank line added, as it was there"
            ),
            "{}",
            spaced
        );
        assert!(spaced.contains("then-now"), "{}", spaced);
        // (A uniform change of their indentation is said, without their
        // lines; see `whitespace_move`.)
        let body: Vec<String> = (0..30).map(|i| format!("  x{} = {};", i, i)).collect();
        let was: Vec<&str> = body.iter().map(String::as_str).collect();
        let indented: Vec<String> = body.iter().map(|line| format!("    {}", line)).collect();
        let is: Vec<&str> = indented.iter().map(String::as_str).collect();
        let uniform = group(&was, &is);
        assert!(
            uniform.contains(
                "lines 1&ndash;30</a>, with only a uniform whitespace change, indenting its non-blank lines by 4 more spaces.</div>"
            ) && !uniform.contains("then-now"),
            "{}",
            uniform
        );
        let tabs: Vec<String> = body
            .iter()
            .map(|line| line.replacen("  ", "\t", 1))
            .collect();
        let spaces: Vec<String> = tabs.iter().map(|line| line.replace('\t', "    ")).collect();
        let tabbed = group(
            &tabs.iter().map(String::as_str).collect::<Vec<_>>(),
            &spaces.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        assert!(
            tabbed.contains("replacing its indentation's tabs by 4 spaces each."),
            "{}",
            tabbed
        );
        // (And where some lines' changes aren't the others', excerpts of
        // them, with their context, the rest elided.)
        let mut uneven = indented.clone();
        uneven[20] = format!("      {}", body[20]);
        let diverging = group(&was, &uneven.iter().map(String::as_str).collect::<Vec<_>>());
        assert!(
            diverging.contains(
                "with only whitespace changes, most of them indenting its non-blank lines by 4 more spaces, but these excerpts diverge from that"
            ),
            "{}",
            diverging
        );
        assert!(
            diverging.contains("&#x22EF; 12 lines changed as most of them are &#x22EF;")
                && diverging.contains("&#x22EF; 1 more line &#x22EF;")
                && diverging.matches(r#"class="then-now""#).count() == 1,
            "{}",
            diverging
        );
        // (Re-wrapped lines where the others' change is uniform: said, and
        // shown with their context, as PR 1161's unindented match arm, whose
        // `| C` rustfmt moved to the end of the line before.)
        let mut wrapped_was = indented.clone();
        wrapped_was[15] = "        A | B".to_string();
        wrapped_was.insert(16, "        | C | D => None,".to_string());
        let mut wrapped_is = body.clone();
        wrapped_is[15] = "    A | B | C".to_string();
        wrapped_is.insert(16, "    | D => None,".to_string());
        let wrapped = group(
            &wrapped_was.iter().map(String::as_str).collect::<Vec<_>>(),
            &wrapped_is.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        assert!(
            wrapped.contains(
                "with 1 re-wrapped line as part of what is otherwise a uniform whitespace change, unindenting its non-blank lines by 4 spaces, as it was there and as it is here:"
            ) && wrapped.matches(r#"class="then-now""#).count() == 1
                && wrapped.contains("&#x22EF; 7 lines changed as most of them are &#x22EF;")
                && wrapped.contains("&#x22EF; 6 more lines &#x22EF;"),
            "{}",
            wrapped
        );
        // (And among other lines whose change isn't the others'.)
        let mut uneven_wrapped = wrapped_is.clone();
        uneven_wrapped[2] = format!("  {}", body[2]);
        let both = group(
            &wrapped_was.iter().map(String::as_str).collect::<Vec<_>>(),
            &uneven_wrapped
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
        );
        assert!(
            both.contains(
                "with only whitespace changes, most of them unindenting its non-blank lines by 4 spaces, but these excerpts diverge from that (1 re-wrapped line among them)"
            ),
            "{}",
            both
        );
        // (Most of its lines unchanged: not "most of them" the few lines'
        // change, as bug 1416384's GetInnerWindowWithId, whose `MOZ_ASSERT`'s
        // second line moved with 1 more space, its 12 other lines unchanged.)
        let assertion = [
            "  static nsGlobalWindowInner*",
            "  GetInnerWindowWithId(uint64_t aInnerWindowID)",
            "  {",
            "    AssertIsOnMainThread();",
            "",
            "    if (!sInnerWindowsById) {",
            "      return nullptr;",
            "    }",
            "",
            "    nsGlobalWindowInner* innerWindow =",
            "      sInnerWindowsById->Get(aInnerWindowID);",
            "    MOZ_ASSERT(!innerWindow || innerWindow->IsInnerWindow(),",
            "               \"Outer window in sInnerWindowsById?\");",
            "    return innerWindow;",
            "  }",
        ];
        let mut realigned: Vec<String> = assertion.iter().map(|line| line.to_string()).collect();
        realigned[12] = format!(" {}", realigned[12]);
        let mostly_same = group(
            &assertion,
            &realigned.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        assert!(
            mostly_same.contains(
                "b.cpp lines 1&ndash;15</a>, with whitespace changes to only 1 of its 13 non-blank lines (indenting it by 1 more space), as it was there and as it is here:"
            ) && !mostly_same.contains("most of them")
                && mostly_same.matches(r#"class="then-now""#).count() == 1
                && mostly_same.contains("&#x22EF; 2 lines unchanged &#x22EF;"),
            "{}",
            mostly_same
        );
        // (And as many unchanged as changed alike: neither is most of them.)
        let half: Vec<String> = body[..10]
            .iter()
            .enumerate()
            .map(|(i, line)| match i < 5 {
                true => line.clone(),
                false => format!("  {}", line),
            })
            .collect();
        let halved = group(
            &was[..10],
            &half.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        assert!(
            halved.contains(
                "with whitespace changes to only 5 of its 10 non-blank lines (indenting them by 2 more spaces), as it was there"
            ),
            "{}",
            halved
        );
        let changed = group(&["int F() {", "}"], &["int G() {", "}"]);
        assert!(
            changed.contains("b.cpp lines 1&ndash;2</a>, as it was there"),
            "{}",
            changed
        );
    }

    #[test]
    fn test_def_reorders() {
        assert_eq!(
            increasing_run(&[1, 5, 2, 3, 9, 4]),
            [0, 2, 3, 5].into_iter().collect()
        );
        // (Ties keep their order.)
        assert_eq!(increasing_run(&[2, 2, 1, 2]).len(), 3);
        let entry = |pretty: &str,
                     status: &str,
                     from: Option<(u32, u32)>,
                     to: Option<(u32, u32)>| {
            json!({"pretty": pretty, "name": pretty.rsplit("::").next().unwrap(), "kind": "function",
                   "depth": pretty.matches("::").count(), "status": status,
                   "from_lines": from, "lines": to})
        };
        // (C's B moved before A, D stayed; Gone removed and New added between
        // them don't move them; F, a top-level function, kept its order.)
        let value = json!({
            "path": "c.cpp", "from": {"rev": "a", "date": ""}, "to": {"rev": "b", "date": ""},
            "complete": true, "commits": [], "toplevel": {"added": 0, "removed": 0},
            "entries": [
                entry("C", "changed", Some((1, 30)), Some((1, 32))),
                entry("C::B", "unchanged", Some((10, 15)), Some((3, 8))),
                entry("C::New", "added", None, Some((9, 10))),
                entry("C::A", "changed", Some((3, 8)), Some((12, 18))),
                entry("C::D", "unchanged", Some((20, 25)), Some((20, 25))),
                entry("C::Gone", "removed", Some((26, 28)), None),
                entry("F", "unchanged", Some((40, 45)), Some((42, 47))),
            ],
        });
        let outline: OutlineDiff = serde_json::from_value(value.clone()).unwrap();
        let places = def_reorders(&outline);
        assert_eq!(
            places
                .iter()
                .map(|place| (place.pretty.as_str(), place.moved))
                .collect::<Vec<_>>(),
            vec![
                ("C", false),
                ("C::B", true),
                ("C::A", false),
                ("C::D", false),
                ("F", false)
            ]
        );
        // (None if nothing moved.)
        let mut still: OutlineDiff = serde_json::from_value(value).unwrap();
        still.entries.retain(|entry| entry.pretty != "C::B");
        assert!(def_reorders(&still).is_empty());

        // (A hunk only moving lines within its file, unchanged, and one moving
        // them with a change.)
        let line = |kind: &str, text: &str, moved: bool| HunkLine {
            kind: kind.to_string(),
            text: text.to_string(),
            moved: (moved && kind == "+").then_some(0),
            moved_to: (moved && kind == "-").then_some(0),
            ..Default::default()
        };
        let group = |was: &str, is: &str, path: &str| MovedGroup {
            from: MovedFrom {
                path: path.to_string(),
                ..Default::default()
            },
            lines: vec![line("-", was, false), line("+", is, false)],
            ..Default::default()
        };
        let mut file = ReviewFile {
            path: "c.cpp".to_string(),
            status: "changed".to_string(),
            reorders: places,
            ..removed_file(0)
        };
        let mut moving = kind_hunk("hm", None, "+", 1, &[]);
        moving.lines = vec![line("+", "void B() {}", true), line("+", "", false)];
        moving.moved = vec![group("void B() {}", "void B() {}", "c.cpp")];
        let mut changing = moving.clone();
        changing.id = "hc".to_string();
        changing.moved = vec![group("void B() {}", "void B(int) {}", "c.cpp")];
        let mut elsewhere = moving.clone();
        elsewhere.id = "he".to_string();
        elsewhere.moved = vec![group("void B() {}", "void B() {}", "d.cpp")];
        let mut leaving = kind_hunk("hl", None, "-", 1, &[]);
        leaving.lines = vec![line("-", "void B() {}", true)];
        leaving.moved_to = vec![MovedTo {
            path: "c.cpp".to_string(),
            ..Default::default()
        }];
        assert!(hunk_only_reorders(&file, &moving));
        assert!(hunk_only_reorders(&file, &leaving));
        assert!(!hunk_only_reorders(&file, &changing));
        assert!(!hunk_only_reorders(&file, &elsewhere));
        file.hunks = vec![moving, changing, leaving];
        let html = reorder_html(&file);
        assert!(
            html.starts_with(r#"<details class="tr-reorder"><summary>Moves 1 of its 5 definitions out of their order (2 hunks only move lines)</summary>"#)
                && html.contains(r#"<li class="tr-reorder-place tr-reorder-moved" data-place="1"><code title="C::B">B</code> <span class="tr-reorder-lines">lines 10&ndash;15</span></li>"#)
                && html.contains(r#"<li class="tr-reorder-place tr-reorder-moved" data-place="1"><code title="C::B">B</code> <span class="tr-reorder-lines">lines 3&ndash;8</span></li>"#)
                && html.contains("Hide the 2 hunks only moving lines within the file, unchanged"),
            "{}",
            html
        );
        // (And the hunks say so, for try-review.js.)
        let moving_html = hunk_html("t", "r", "x", 0, &file, &file.hunks[0], false);
        assert!(moving_html.contains(" data-reordered>"), "{}", moving_html);
        assert!(
            !hunk_html("t", "r", "x", 0, &file, &file.hunks[1], false).contains("data-reordered")
        );
    }

    #[test]
    fn test_rename_only_hunks() {
        let rename = |from: &str, to: &str, scope: bool| NameRename {
            from: from.to_string(),
            to: to.to_string(),
            scope,
        };
        let inner = rename("nsGlobalWindow", "nsGlobalWindowInner", true);
        let outer = rename("nsGlobalWindow", "nsGlobalWindowOuter", true);
        let get = rename("GetFoo", "GetBar", false);
        let short = rename("Foo", "Baz", false);
        let renames = vec![inner.clone(), outer.clone(), get.clone(), short.clone()];
        let hunk = |id: &str, lines: &[(&str, &str)]| ReviewHunk {
            lines: lines
                .iter()
                .map(|(kind, text)| HunkLine {
                    kind: kind.to_string(),
                    text: text.to_string(),
                    ..Default::default()
                })
                .collect(),
            ..kind_hunk(id, None, "+", 1, &[])
        };
        // (A class's head, its continuation lines realigned, and its include
        // guard, a name derived from it.)
        let realigned = hunk(
            "h1",
            &[
                ("-", "#ifndef nsGlobalWindow_h___"),
                ("+", "#ifndef nsGlobalWindowInner_h___"),
                (" ", "// A window."),
                ("-", "class nsGlobalWindow : public A,"),
                ("-", "                       public B"),
                ("+", "class nsGlobalWindowInner : public A,"),
                ("+", "                            public B"),
                (" ", "{"),
            ],
        );
        assert_eq!(hunk_renames(&renames, &realigned), vec![inner.clone()]);
        // (Two renames, each once; and rewrapped lines.)
        let two = hunk(
            "h2",
            &[
                ("-", "  nsGlobalWindow::GetFoo(a, b);"),
                ("+", "  nsGlobalWindowOuter::GetBar("),
                ("+", "    a, b);"),
            ],
        );
        assert_eq!(
            hunk_renames(&renames, &two),
            vec![get.clone(), outer.clone()]
        );
        // (Not with other changes, nor names it didn't rename, nor a name
        // declared twice where it was once, nor without renames.)
        for (lines, why) in [
            (
                vec![
                    ("-", "nsGlobalWindow* w = Get();"),
                    ("+", "nsGlobalWindowInner* w = GetOther();"),
                ],
                "another change",
            ),
            (
                vec![("-", "Thing();"), ("+", "Other();")],
                "an unrenamed name",
            ),
            (
                vec![
                    ("-", "class nsGlobalWindow;"),
                    ("+", "class nsGlobalWindowInner;"),
                    ("+", "class nsGlobalWindowOuter;"),
                ],
                "a split declaration",
            ),
            (vec![("-", "  x();"), ("+", "    x();")], "only whitespace"),
            (vec![("+", "nsGlobalWindowInner();")], "only added lines"),
            // (A short name's derived names aren't its; its own name is.)
            (
                vec![("-", "#ifdef Foo_h"), ("+", "#ifdef Baz_h")],
                "a short name's derived name",
            ),
        ] {
            assert!(
                hunk_renames(&renames, &hunk("h", &lines)).is_empty(),
                "{}",
                why
            );
        }
        assert_eq!(
            hunk_renames(&renames, &hunk("h", &[("-", "Foo();"), ("+", "Baz();")])),
            vec![short.clone()]
        );

        // (By all of the stack's renames: the second patch's hunk renaming
        // to nsGlobalWindowOuter, which only the first renamed.)
        let file = |path: &str, hunks: Vec<ReviewHunk>| ReviewFile {
            id: format!("f:r:{}", path),
            path: path.to_string(),
            status: "changed".to_string(),
            hunks,
            ..removed_file(0)
        };
        let other = hunk("h3", &[("-", "  Other();"), ("+", "  Another();")]);
        let mut patches = vec![
            ReviewPatch {
                id: "p:r1".to_string(),
                rev: "r1".to_string(),
                files: vec![file(
                    "nsGlobalWindowInner.h",
                    vec![realigned.clone(), other.clone()],
                )],
                renames: vec![inner.clone(), outer.clone()],
                name_counts: vec![NameCounts {
                    path: "nsGlobalWindowInner.h".to_string(),
                    name: "nsGlobalWindow".to_string(),
                    comment: 2,
                    ..Default::default()
                }],
                ..Default::default()
            },
            ReviewPatch {
                id: "p:r2".to_string(),
                rev: "r2".to_string(),
                files: vec![file("nsGlobalWindowInner.cpp", vec![two.clone()])],
                renames: vec![get.clone()],
                name_counts: vec![NameCounts {
                    path: "nsGlobalWindowInner.cpp".to_string(),
                    name: "GetFoo".to_string(),
                    code: 3,
                    ..Default::default()
                }],
                ..Default::default()
            },
        ];
        add_rename_only(&mut patches);
        assert_eq!(
            patches[0].files[0].hunks[0].renames_only,
            vec![inner.clone()]
        );
        assert!(patches[0].files[0].hunks[1].renames_only.is_empty());
        assert_eq!(
            patches[1].files[0].hunks[0].renames_only,
            vec![get.clone(), outer.clone()]
        );

        // (The facet: the hunks, by their renames' kinds, then renames,
        // scopes' first, of checkboxes, counting hunks.)
        let view = ReviewView {
            push: "x".to_string(),
            key: String::new(),
            indices: vec![],
            patches,
            groups: vec![],
            task_selections: 0,
            truncated: false,
            semantic_head: None,
            semantic_failure: None,
            semantic_trunk: None,
            landed: vec![],
            slicing: None,
            sym_infos: None,
            blame_infos: vec![],
            later: vec![],
            moved: vec![],
            moved_to: vec![],
            block_sym_info: None,
            landed_of: None,
            semantic_pending: None,
        };
        let facets = view_facets(&view);
        let facet = facets["facets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|facet| facet["key"] == "rename")
            .unwrap();
        assert_eq!(facet["label"], "Rename-only hunks");
        // (Not checkboxes, whose shown values look selected: as the other
        // facets are.)
        assert_eq!(
            (facet["toggles"].clone(), facet["parts"].clone()),
            (json!(false), json!(true))
        );
        let shape: Vec<(String, u64, Vec<(String, u64)>)> = facet["values"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| {
                (
                    value["name"].as_str().unwrap().to_string(),
                    value["count"].as_u64().unwrap(),
                    value["values"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|nested| {
                            (
                                nested["value"].as_str().unwrap().to_string(),
                                nested["count"].as_u64().unwrap(),
                            )
                        })
                        .collect(),
                )
            })
            .collect();
        assert_eq!(
            shape,
            vec![
                (
                    "Classes and namespaces".to_string(),
                    2,
                    vec![
                        ("scope/nsGlobalWindow>nsGlobalWindowInner".to_string(), 1),
                        ("scope/nsGlobalWindow>nsGlobalWindowOuter".to_string(), 1),
                    ]
                ),
                (
                    "Other names".to_string(),
                    1,
                    vec![("name/GetFoo>GetBar".to_string(), 1)]
                ),
            ]
        );
        // (A rename-only hunk's values, and another's none, for facets.js.)
        let file = &view.patches[1].files[0];
        let html = hunk_html("tests", "r2", "x", 1, file, &file.hunks[0], false);
        assert!(
            html.contains(&format!(
                r#"data-facets="{}""#,
                escape(r#"{"rename":["name","name/GetFoo>GetBar","scope","scope/nsGlobalWindow>nsGlobalWindowOuter"]}"#)
            )),
            "{}",
            html
        );
        let file = &view.patches[0].files[0];
        let html = hunk_html("tests", "r1", "x", 0, file, &file.hunks[1], false);
        assert!(
            html.contains(&format!(r#"data-facets="{}""#, escape("{}"))),
            "{}",
            html
        );

        // (The prose: the patch's, with its button, and what's left of the
        // old names in their files' code, by their counts.)
        let prose = renames_only_html(&view, 0);
        assert!(
            prose.contains(
                "1 of its 2 hunks only renames (whitespace aside), in 1 file: <code>nsGlobalWindow</code> to <code>nsGlobalWindowInner</code> (a class or namespace). None of <code>nsGlobalWindow</code> is left in the code of its file right after this patch (2 in comments)."
            ) && prose.contains(&format!(
                r#"data-renames="{}""#,
                escape(r#"["scope/nsGlobalWindow>nsGlobalWindowInner"]"#)
            )),
            "{}",
            prose
        );
        let prose = renames_only_html(&view, 1);
        assert!(
            prose.contains("<code>GetFoo</code> is left in the code of <code>nsGlobalWindowInner.cpp</code> (3).")
                // (Without counts of nsGlobalWindow there, nothing of it.)
                && !prose.contains("None of"),
            "{}",
            prose
        );
        // (A patch's button says which other patches' hunks only making its
        // renames it hides too: not the first patch's, which has another
        // rename, but a third's only renaming GetFoo.)
        assert!(prose.contains(r#">Hide this hunk</button>"#), "{}", prose);
        let mut more = view.clone();
        let mut get_only = hunk("h4", &[("-", "GetFoo();"), ("+", "GetBar();")]);
        get_only.renames_only = vec![get.clone()];
        more.patches.push(ReviewPatch {
            id: "p:r3".to_string(),
            rev: "r3".to_string(),
            files: vec![ReviewFile {
                id: "f:r3:c.cpp".to_string(),
                path: "c.cpp".to_string(),
                status: "changed".to_string(),
                hunks: vec![get_only],
                ..removed_file(0)
            }],
            ..Default::default()
        });
        let prose = renames_only_html(&more, 1);
        assert!(
            prose.contains(r#"data-show="Show this hunk (and 1 more hunk in patch 3)" hidden>Hide this hunk (and 1 more hunk in patch 3)</button>"#),
            "{}",
            prose
        );
        // (And the file's, under its heading.)
        let file = &view.patches[0].files[0];
        let hunks: Vec<&ReviewHunk> = file.hunks.iter().collect();
        assert_eq!(
            renames_file_html(&view.patches[0], file, &hunks),
            r#"<p class="tr-renames-file">1 of its 2 hunks here only renames (whitespace aside): <code>nsGlobalWindow</code> to <code>nsGlobalWindowInner</code>. None of <code>nsGlobalWindow</code> is left in its code right after this patch (2 in comments).</p>"#
        );
        let file = &view.patches[1].files[0];
        let hunks: Vec<&ReviewHunk> = file.hunks.iter().collect();
        assert!(
            renames_file_html(&view.patches[1], file, &hunks).contains(
                "<code>GetFoo</code> is left in its code 3 times right after this patch."
            ),
        );
    }

    #[test]
    fn test_patch_facet() {
        // (Twelve patches, the facet's values all of them, in their order,
        // by their labels, with their summaries on hover, collapsed; asuth,
        // 2026-12-15, who saw bug 1416384's shown out of order, as the
        // biggest nine, the rest elided.)
        let patches: Vec<ReviewPatch> = (1..=12)
            .map(|n| ReviewPatch {
                id: format!("p:r{}", n),
                rev: format!("r{}", n),
                summary: format!("Bug 1416384 - Part {}: Change thing {}, r=smaug", n, n),
                files: (0..(13 - n))
                    .map(|f| ReviewFile {
                        id: format!("f:r{}:f{}.cpp", n, f),
                        path: format!("f{}.cpp", f),
                        ..removed_file(2)
                    })
                    .collect(),
                ..Default::default()
            })
            .collect();
        let view = ReviewView {
            push: "x".to_string(),
            key: String::new(),
            indices: vec![],
            patches,
            groups: vec![],
            task_selections: 0,
            truncated: false,
            semantic_head: None,
            semantic_failure: None,
            semantic_trunk: None,
            landed: vec![],
            slicing: None,
            sym_infos: None,
            blame_infos: vec![],
            later: vec![],
            moved: vec![],
            moved_to: vec![],
            block_sym_info: None,
            landed_of: None,
            semantic_pending: None,
        };
        let facets = view_facets(&view);
        let patch = facets["facets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|facet| facet["key"] == "patch")
            .unwrap();
        assert_eq!(patch["collapsed"], true);
        assert_eq!(patch["more"], 0);
        let values = patch["values"].as_array().unwrap();
        assert_eq!(
            values
                .iter()
                .map(|value| (
                    value["name"].as_str().unwrap(),
                    value["elided"].as_bool().unwrap()
                ))
                .collect::<Vec<_>>(),
            (1..=12)
                .map(|n| (format!("{}. Change thing {}", n, n), false))
                .collect::<Vec<_>>()
                .iter()
                .map(|(name, elided)| (name.as_str(), *elided))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            values[0]["title"],
            "Bug 1416384 - Part 1: Change thing 1, r=smaug"
        );
    }

    #[test]
    fn test_patch_labels() {
        // (Mozilla's: bug numbers, parts and reviewers, as bug 1416384's.)
        let bug = [
            "Bug 1416384 - Part 1: Copy nsGlobalWindow.{h,cpp} to nsGlobalWindow{Inner,Outer}.{h,cpp}, r=smaug",
            "Bug 1416384 - Part 2a: Delete nsGlobalWindow.{h,cpp}, r=smaug",
            "Bug 1416384 - Part 6: Eliminate calls to Assert{Inner,Outer} and As{Inner,Outer} in nsGlobalWindow, r=smaug",
            "Bug 1416384 part 9 - Deduplicate more code when possible. r=smaug a=me DONTBUILD",
        ];
        assert_eq!(
            patch_labels(&bug),
            vec![
                "Copy nsGlobalWindow.{h,cpp} to nsGlobalWindow{Inner,Outer}.{h,cpp}",
                "Delete nsGlobalWindow.{h,cpp}",
                "Eliminate calls to Assert{Inner,Outer} and As{Inner,Outer} in…",
                "Deduplicate more code when possible",
            ]
        );
        // (The bug's summary, which all of them repeat, up to a clause's
        // end, and parts after it.)
        let api = [
            "Bug 1 - Implement the Foo API, part 1: add the IDL. r=a",
            "Bug 1 - Implement the Foo API, part 2: implement it r?b",
            "Bug 1 - Implement the Foo API, part 3: tests",
        ];
        assert_eq!(
            patch_labels(&api),
            vec!["add the IDL", "implement it", "tests"]
        );
        // (A prefix all of them have; but not one only some have, nor a
        // shared first word which isn't a clause.)
        assert_eq!(
            patch_labels(&[
                "scip-indexer: remove subtree_root",
                "scip-indexer: remove subtree_name"
            ]),
            vec!["remove subtree_root", "remove subtree_name"]
        );
        assert_eq!(
            patch_labels(&[
                "Use a Cargo workspace for tools and wasm-css-analyzer",
                "scip-indexer: remove subtree_root"
            ]),
            vec![
                "Use a Cargo workspace for tools and wasm-css-analyzer",
                "scip-indexer: remove subtree_root"
            ]
        );
        assert_eq!(
            patch_labels(&["Add the tree", "Add the other tree"]),
            vec!["Add the tree", "Add the other tree"]
        );
        // (A backout's, a summary which is all boilerplate, and one which is
        // long, cut at a word.)
        assert_eq!(
            patch_labels(&[
                "Backed out changeset 0123456789ab (bug 1416384) for causing build bustages. CLOSED TREE",
                "Bug 123 - Part 2",
                "Bug 1517978 - Part 947: A try push's (or pull request's) review says nothing of its semantic analysis having failed while the analysis is waiting",
            ]),
            vec![
                "Backed out changeset 0123456789ab for causing build bustages",
                "Part 2",
                "A try push's (or pull request's) review says nothing of its semantic…",
            ]
        );
        // (Cut at a clause's end, if there's one past a third of the limit.)
        assert_eq!(
            shorten_label(
                "Make the frobnicator faster, by caching its widgets' doodads across calls",
                40
            ),
            "Make the frobnicator faster…"
        );
    }

    #[test]
    fn test_align_whitespace_lines() {
        use WhitespaceUnit::*;
        assert_eq!(
            align_whitespace_lines(&["  a b", "  c"], &["a  b", "c"]),
            Some(vec![Pair(0, 0), Pair(1, 1)])
        );
        // (A word moved to the line before; lines joined; a method chain
        // split.)
        assert_eq!(
            align_whitespace_lines(
                &["x", "  A | B", "  | C | D", "y"],
                &["x", "A | B | C", "| D", "y"]
            ),
            Some(vec![Pair(0, 0), Rewrapped(1..3, 1..3), Pair(3, 3)])
        );
        assert_eq!(
            align_whitespace_lines(&["f(a,", "  b);"], &["f(a, b);"]),
            Some(vec![Rewrapped(0..2, 0..1)])
        );
        assert_eq!(
            align_whitespace_lines(&["a.b().c();"], &["a.b()", "    .c();"]),
            Some(vec![Rewrapped(0..1, 0..2)])
        );
        // (Not a change within a line, of its words' spacing, nor of words,
        // nor of lines.)
        assert_eq!(align_whitespace_lines(&["a+b;"], &["a + b;"]), None);
        assert_eq!(
            align_whitespace_lines(&["A | B", "| C"], &["A | B | X", "| C"]),
            None
        );
        assert_eq!(align_whitespace_lines(&["a", "b"], &["a"]), None);
    }

    #[test]
    fn test_moved_from_summarized_file() {
        // (A hunk's lines moved from a file summed up rather than shown link
        // to its summary and to the lines as it was.)
        let file = removed_file(40);
        let mut hunk = file.hunks[0].clone();
        hunk.moved = vec![MovedGroup {
            from: MovedFrom {
                path: "a.cpp".to_string(),
                first: 3,
                last: 9,
                element: "tr-sum".to_string(),
                def: None,
                lines: vec![],
                was: Some("r2".to_string()),
            },
            from_index: 0,
            then_path: "a.cpp".to_string(),
            lines: vec![],
        }];
        let html = moved_html("t", "explore/bug/1", 1, &file, &hunk);
        assert!(
            html.contains(r##"Moved from <a href="#tr-sum">a.cpp</a> <a href="/t/explore/bug/1/source-parent/r2/a.cpp#3-9">lines 3&ndash;9</a>"##),
            "{}",
            html
        );
    }

    #[test]
    fn test_semantic_pending_hides_failure() {
        // (A pull request whose analysis is at its php step: its log's last
        // semantic step is the running one, which hasn't failed.)
        let mut view = ReviewView {
            push: "github/187".to_string(),
            key: String::new(),
            indices: vec![],
            patches: vec![],
            groups: vec![],
            task_selections: 0,
            truncated: false,
            semantic_head: None,
            semantic_failure: Some(crate::try_import::SemanticFailure {
                step: "php".to_string(),
                error: None,
                conflicts: vec![],
                conflicting_commit: None,
                all_landed: false,
            }),
            semantic_trunk: None,
            landed: vec![],
            slicing: None,
            sym_infos: None,
            blame_infos: vec![],
            later: vec![],
            moved: vec![],
            moved_to: vec![],
            block_sym_info: None,
            landed_of: None,
            semantic_pending: None,
        };
        let failed = semantic_notes_html("phabricator", &view);
        assert!(
            failed.contains("failed in its <code>php</code> step."),
            "{}",
            failed
        );
        let status = crate::try_import::ImportStatus::Analyzing {
            head: "abc".to_string(),
            tus: None,
            ahead: None,
            seconds: Some(130),
            step: Some("php".to_string()),
        };
        set_semantic_pending(&mut view, semantic_pending_note(&status));
        let pending = semantic_notes_html("phabricator", &view);
        assert!(
            pending.contains("Its semantic analysis is running (2 min so far, at php)")
                && !pending.contains("tr-semantic-failure"),
            "{}",
            pending
        );
        // (Once it's done, its view, from its log again, says what it says.)
        set_semantic_pending(&mut view, None);
        assert!(view.semantic_pending.is_none() && view.semantic_failure.is_none());
    }
}
