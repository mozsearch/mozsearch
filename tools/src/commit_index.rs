//! The commit index: which commits mention a bug or a Phabricator revision,
//! for the `/explore/` endpoints (see "Commit index" in the hyperblame notes).
//!
//! It's derived from the commit messages by `build-commit-index` in the setup
//! phase, and kept beside the history (in `commit-index/` under the tree's
//! `history_path`) so that updates only need to process new commits.  Each
//! branch has its own index, in `commit-index/<branch>/` (see `branch_dir`),
//! like the history repos' branches, since trees like firefox-main and
//! firefox-beta share a history: one index for all of them couldn't tell
//! which commits are on a tree's branch quickly (checking that a commit is an
//! ancestor of a tree's head took 1-7s on firefox-main without a
//! commit-graph), and each copy is small (~80 MB for firefox-main).  In each:
//! - `state.json` has the schema version and the heads processed so far.  A
//!   different schema version means rebuilding from scratch, which is cheap
//!   (a revwalk and parsing the messages), as does a processed head which isn't
//!   an ancestor of the new head (ex: a rebased branch in development), whose
//!   commits may no longer be in the history, unless the index accumulates
//!   heads (see `UpdateOptions`).
//! - `by-bug` has `BUG<TAB>REV<TAB>ISO_DATE<TAB>FLAGS` lines and `by-phab` has
//!   `DNNN<TAB>REV<TAB>ISO_DATE<TAB>FLAGS` lines, sorted, so lookups can
//!   bisect.  FLAGS is "b" for backouts (by their summary lines) or "-".
//! - `by-rev` has `REV<TAB>LANDED<TAB>POSITION<TAB>JOIN` lines, sorted, for
//!   each commit's place in the history (see `CommitPosition`).  Commit dates
//!   aren't when commits landed, nor in their order: Mercurial had one date,
//!   the author's, which git-cinnabar's commits have as their committer
//!   dates, and which a patch kept when it landed weeks later or was relanded
//!   after a backout (in firefox-main, 30% of 2016-2017's commits are dated
//!   more than a day before one of their ancestors, and 8% more than 14
//!   days).  A commit can't have landed before its parents, so LANDED is the
//!   latest of its and its ancestors' commit dates (or, for hg's commits with
//!   a push dates file, see `UpdateOptions::push_dates`, their push dates),
//!   and POSITION numbers the commits parents first, so that ordering by both
//!   is topological, with dates which only go forward.  JOIN is "-" for a
//!   commit on the main line (the head's first parents), or, for another, the
//!   main line's merge which brought it in, the earliest of its descendants
//!   there, and which of the merge's parents it's in (`MERGE/PARENT`), from
//!   which a side branch's changes which the main line didn't keep can be
//!   told (ex: cvs2svn's creation of firefox's SOURCEFORGE_DIST branch, in
//!   2005, deleting the 23,832 files the branch didn't have, which its merge
//!   kept; see `hyperblame::history_grep`), or "?" where the index doesn't
//!   know (a try index's, whose heads aren't one line).
//! - `by-landed` has `LANDED<TAB>POSITION<TAB>REV` lines (POSITION padded to
//!   12 digits), sorted, for the main line's commits (`by-rev`'s with "-"
//!   JOINs), so that the head the branch had at a time can be bisected for,
//!   roughly: its last commit on the main line which had landed by then (see
//!   `CommitIndex::rev_at`).  Roughly, since LANDED is when a commit first
//!   landed anywhere: an hg revision's first push was usually to an
//!   integration repo (ex: autoland), up to a day or so before
//!   mozilla-central (and its nightly builds) had it, and a git commit's date
//!   is its commit's.
//! - With a pushes file (see `UpdateOptions::pushes`), `pushes` has
//!   `REV<TAB>KEY<TAB>PUSHED<TAB>REPO<TAB>PUSH_ID<TAB>HG_REV<TAB>USER` lines,
//!   sorted, for the push each of the branch's commits first landed in (ex:
//!   an autoland push), and `by-push` has `KEY<TAB>POSITION<TAB>REV` lines
//!   (POSITION padded to 12 digits), sorted, for each push's commits in their
//!   order, so that a landed stack's review can say what else landed with it
//!   (ex: other bugs' patches) and a push can be reviewed (see
//!   `format::explore_page_data`).  KEY names the push by its repo's last
//!   path component and its ID (ex: "autoland-172898"; see `push_key`).  They're
//!   derived from `by-rev` and the pushes file on each update, as the pushes
//!   file grows with each run (rather than rebuilding the index).
//!
//! Trees like try (or review), which process many unrelated heads based on
//! other branches' revisions, accumulate their heads in one index, which
//! reads through to the indexes of the branches they're based on (ex: "main")
//! rather than having their commits too, like `source_mapping`'s NOTES_REF and
//! READ_NOTES_REFS.  And explore pages look for a bug's commits on other
//! branches (ex: uplifts) in their indexes (see `other_branches`).
//!
//! This doesn't come from the history processing (which has the messages in
//! its rev-summaries), because this covers more: all of the repo's commits,
//! not just the history's (ex: a window's), including try and review heads,
//! for 14s of processing for firefox-main from scratch.  What the history
//! knows besides, which commits backed out which, is in the rev-summaries
//! (`backs_out` and `backed_out_by`), which the explore pages read (see
//! `hyperblame::explore::mark_history_backouts`).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use git2::{Oid, Repository, Sort};
use lazy_static::lazy_static;
use memmap::Mmap;
use regex::Regex;
use serde::{Deserialize, Serialize};

/// Bump this when the files' contents change so existing indexes get rebuilt.
pub const SCHEMA_VERSION: u32 = 3;

#[derive(Debug, Default, Deserialize, Serialize)]
struct State {
    schema: u32,
    /// The heads whose history has been processed.
    heads: Vec<String>,
    /// See `UpdateOptions`.
    #[serde(default)]
    accumulate: bool,
    #[serde(default)]
    read: Vec<String>,
    /// How many commits `by-rev` has numbered (the next one's POSITION).
    #[serde(default)]
    revs: u64,
    /// The push dates file `by-rev`'s landing dates are from (see
    /// `UpdateOptions::push_dates`): its size and a hash of it.
    #[serde(default)]
    push_dates: Option<String>,
}

fn read_state(dir: &Path) -> State {
    fs::read_to_string(dir.join("state.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// How a branch's index is updated (see `update_branch`).
#[derive(Clone, Debug, Default)]
pub struct UpdateOptions {
    /// Keep every head's history, for trees like try (or review) which process
    /// many unrelated heads: a head which doesn't descend from the processed
    /// ones is added to them, rather than replacing them (and rebuilding the
    /// index).
    pub accumulate: bool,
    /// The branches (under the same `commit-index/`) whose indexes have the
    /// history this branch's heads are based on (ex: "main" for try), whose
    /// processed commits aren't processed again here, and which lookups read
    /// through to.
    pub read: Vec<String>,
    /// A push dates file (see `hyperblame::landing::PushDates`), whose dates
    /// are hg's revisions' own dates for `by-rev`'s landing dates.  A
    /// different file rebuilds the index.
    pub push_dates: Option<PathBuf>,
    /// A pushes file (scripts/pushlog/update_pushes.py's), of
    /// `GIT_REV<TAB>HG_REV<TAB>PUSHED<TAB>REPO<TAB>PUSH_ID<TAB>USER` lines
    /// sorted by git revision, for `pushes` and `by-push`.  (Without one,
    /// they're removed.)
    pub pushes: Option<PathBuf>,
}

/// A push's key (see `pushes`): its repo's last path component and its ID,
/// ex: "autoland-172898" for integration/autoland's push 172898.
pub fn push_key(repo: &str, id: &str) -> String {
    format!("{}-{}", repo.rsplit('/').next().unwrap_or(repo), id)
}

/// A push key's repo name and ID (see `push_key`), if it's one.
pub fn parse_push_key(key: &str) -> Option<(&str, u64)> {
    let (repo, id) = key.rsplit_once('-')?;
    let valid_repo = !repo.is_empty()
        && repo
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.');
    let valid_id = !id.is_empty() && id.len() <= 12 && id.bytes().all(|b| b.is_ascii_digit());
    if !(valid_repo && valid_id) {
        return None;
    }
    Some((repo, id.parse().ok()?))
}

/// The push a commit first landed in (see `pushes`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitPush {
    pub key: String,
    /// Its repo's path on hg.mozilla.org (ex: "integration/autoland").
    pub repo: String,
    pub id: u64,
    /// When it was pushed (ISO 8601, in UTC).
    pub pushed: String,
    /// The commit's hg revision, if known (ex: for Treeherder, whose pushes
    /// are hg's).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub hg: String,
    /// Who pushed it, if known (since the git migration, the lander).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub user: String,
}

/// `pushes`' and `by-push`'s lines for the commits of `by_rev` (sorted) which
/// the pushes file at `path` (sorted by git revision) has, by merging them.
fn push_lines(by_rev: &[String], path: &Path) -> Result<(Vec<String>, Vec<String>), String> {
    use std::io::BufRead;
    let file = fs::File::open(path).map_err(|e| format!("{}: {}", path.display(), e))?;
    let mut pushes = vec![];
    let mut by_push = vec![];
    let mut revs = by_rev.iter().peekable();
    for line in std::io::BufReader::new(file).lines() {
        let line = line.map_err(|e| e.to_string())?;
        let fields: Vec<&str> = line.split('\t').collect();
        let [git_rev, hg_rev, pushed, repo, id, rest @ ..] = fields.as_slice() else {
            continue;
        };
        while revs
            .peek()
            .is_some_and(|rev_line| rev_line.split('\t').next().unwrap_or("") < *git_rev)
        {
            revs.next();
        }
        let Some(rev_line) = revs.peek() else {
            break;
        };
        let mut rev_fields = rev_line.split('\t');
        if rev_fields.next() != Some(git_rev) {
            continue;
        }
        let Some(position) = rev_fields.nth(1).and_then(|p| p.parse::<u64>().ok()) else {
            continue;
        };
        let key = push_key(repo, id);
        pushes.push(format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}",
            git_rev,
            key,
            pushed,
            repo,
            id,
            hg_rev,
            rest.first().copied().unwrap_or("")
        ));
        by_push.push(format!("{}\t{:012}\t{}", key, position, git_rev));
    }
    Ok((pushes, by_push))
}

/// A push dates file's identity, for `State::push_dates`: its size and hash.
fn file_identity(path: &Path) -> Result<String, String> {
    use std::hash::Hasher;
    let bytes = fs::read(path).map_err(|e| format!("{}: {}", path.display(), e))?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    hasher.write(&bytes);
    Ok(format!("{} bytes, {:016x}", bytes.len(), hasher.finish()))
}

/// A commit which mentions a bug or Phabricator revision.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
pub struct CommitRef {
    pub rev: String,
    #[serde(rename = "isoDate")]
    pub iso_date: String,
    /// Whether the commit is a backout.
    pub backout: bool,
    /// The Phabricator revision its message's "Differential Revision:" line
    /// links to (ex: 123456, for D123456), where it's wanted: a try push's
    /// stack's commits (see `try_import::try_push`), so that review dashboards
    /// can tell which of a stack's revisions a push has, and link to their
    /// commits.
    #[serde(
        rename = "phabricatorRevision",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub phabricator_revision: Option<u64>,
}

/// A commit's ref, as the index has it (its date in UTC, and whether it's a
/// backout by its summary line), for commits which aren't from the index (ex:
/// a try push's; see `try_import`).
pub fn commit_ref(commit: &git2::Commit) -> CommitRef {
    let message = String::from_utf8_lossy(commit.message_bytes());
    CommitRef {
        rev: commit.id().to_string(),
        iso_date: iso_date(commit),
        backout: is_backout(&message),
        phabricator_revision: None,
    }
}

/// A commit's date as the index has it, in UTC.
fn iso_date(commit: &git2::Commit) -> String {
    iso_seconds(commit.time().seconds())
}

fn iso_seconds(seconds: i64) -> String {
    chrono::DateTime::from_timestamp(seconds, 0)
        .map(|date| date.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_default()
}

fn iso_to_seconds(iso: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(iso)
        .ok()
        .map(|date| date.timestamp())
}

/// Where a commit is in the history (see `by-rev` in the module's comment).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitPosition {
    /// When it landed, at the earliest: the latest of its and its ancestors'
    /// commit dates (ISO 8601, in UTC).
    pub landed: String,
    /// Whether it's from an index this one reads through to (see
    /// `UpdateOptions::read`), whose commits come before this one's.
    pub base: bool,
    /// Its place among its index's commits, parents first.
    pub position: u64,
    /// Whether it's on the main line, or else, which of the main line's
    /// merges brought it in, if the index knows (see `by-rev`'s JOIN).
    pub join: Option<Join>,
}

/// How a commit reached the main line (see `CommitPosition::join`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Join {
    /// It's on it: one of the head's first parents.
    Mainline,
    /// It's in the `parent`th parent (from 0) of the main line's `merge`.
    Merge { merge: String, parent: usize },
}

impl Join {
    fn parse(field: &str) -> Option<Join> {
        match field {
            "-" => Some(Join::Mainline),
            _ => {
                let (merge, parent) = field.split_once('/')?;
                Some(Join::Merge {
                    merge: merge.to_string(),
                    parent: parent.parse().ok()?,
                })
            }
        }
    }

    fn field(join: Option<&Join>) -> String {
        match join {
            Some(Join::Mainline) => "-".to_string(),
            Some(Join::Merge { merge, parent }) => format!("{}/{}", merge, parent),
            None => "?".to_string(),
        }
    }
}

impl CommitPosition {
    /// A key ordering commits topologically (parents first), by when they
    /// landed.
    pub fn order_key(&self) -> (&str, bool, u64) {
        (&self.landed, !self.base, self.position)
    }
}

/// The bug numbers a commit message's summary line mentions, like
/// `links::linkify_bug_numbers`.
pub fn message_bugs(message: &str) -> Vec<String> {
    lazy_static! {
        static ref BUG_REGEX: Regex =
            Regex::new(r"\b(?i)bug\s*(?P<bugno>[1-9][0-9]{2,6})\b").unwrap();
    }
    let summary = message.lines().next().unwrap_or("");
    let mut bugs: Vec<String> = BUG_REGEX
        .captures_iter(summary)
        .map(|c| c["bugno"].to_string())
        .collect();
    bugs.dedup();
    bugs
}

/// The number of the first Phabricator revision a commit message links to
/// with a "Differential Revision:" line (ex: 12345, for D12345), if any.
pub fn message_phab_revision(message: &str) -> Option<u64> {
    message_phab_revs(message).first()?[1..].parse().ok()
}

/// The Phabricator revisions (ex: "D12345") a commit message links to with a
/// "Differential Revision:" line.
pub fn message_phab_revs(message: &str) -> Vec<String> {
    lazy_static! {
        static ref PHAB_REGEX: Regex =
            Regex::new(r"(?m)^Differential Revision: \S*/(?P<rev>D[0-9]+)\s*$").unwrap();
    }
    PHAB_REGEX
        .captures_iter(message)
        .map(|c| c["rev"].to_string())
        .collect()
}

/// Whether a commit message's summary line says it's a backout (or a
/// revert).
pub fn is_backout(message: &str) -> bool {
    lazy_static! {
        static ref BACKOUT_REGEX: Regex = Regex::new(r"^(?i)(back(ed|ing)? ?out|revert)").unwrap();
    }
    BACKOUT_REGEX.is_match(message.lines().next().unwrap_or(""))
}

/// The directory of `branch`'s index under a history's `commit-index/`, ex:
/// "commit-index/main", or "commit-index/HEAD" for trees without a
/// `git_branch`.
pub fn branch_dir(index_root: &Path, branch: &str) -> PathBuf {
    index_root.join(branch.replace('%', "%25").replace('/', "%2F"))
}

/// The branch of a git ref, for `branch_dir`: "refs/heads/beta" -> "beta",
/// and other refs (ex: "HEAD") as they are.
pub fn ref_branch(git_ref: &str) -> &str {
    git_ref.strip_prefix("refs/heads/").unwrap_or(git_ref)
}

/// The files of the index from before branches had their own, directly in
/// `commit-index/`.
const UNBRANCHED_FILES: [&str; 3] = ["state.json", "by-bug", "by-phab"];

/// A sorted file of `KEY<TAB>FIELDS...` lines, mapped, for bisecting.
pub(crate) struct SortedLines {
    mmap: Option<Mmap>,
}

impl SortedLines {
    pub(crate) fn open(path: &Path) -> SortedLines {
        let mmap = fs::File::open(path)
            .ok()
            .and_then(|file| unsafe { Mmap::map(&file) }.ok());
        SortedLines { mmap }
    }

    /// The fields after the key of the lines for `key`.
    pub(crate) fn find(&self, key: &str) -> Vec<Vec<String>> {
        let Some(mmap) = &self.mmap else {
            return vec![];
        };
        let data = &mmap[..];
        let line_end = |start: usize| {
            data[start..]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(data.len(), |i| start + i)
        };
        // Bisect for the first line starting with the key.  Every line
        // starting before `low` sorts before it, and every line starting at or
        // after `high` doesn't.
        let prefix = format!("{}\t", key);
        let prefix = prefix.as_bytes();
        let mut low = 0;
        let mut high = data.len();
        while low < high {
            let mid = low + (high - low) / 2;
            let start = data[low..mid]
                .iter()
                .rposition(|&b| b == b'\n')
                .map_or(low, |i| low + i + 1);
            let end = line_end(start);
            if &data[start..end] < prefix {
                low = end + 1;
            } else {
                high = start;
            }
        }
        let mut found = vec![];
        let mut start = low;
        while start < data.len() && data[start..].starts_with(prefix) {
            let end = line_end(start);
            let line = String::from_utf8_lossy(&data[start + prefix.len()..end]);
            found.push(line.split('\t').map(str::to_string).collect());
            start = end + 1;
        }
        found
    }

    /// The fields of the lines which sort at or after `probe`, in order.
    pub(crate) fn from(&self, probe: &str) -> Vec<Vec<String>> {
        let Some(mmap) = &self.mmap else {
            return vec![];
        };
        let data = &mmap[..];
        let probe = probe.as_bytes();
        let line_end = |start: usize| {
            data[start..]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(data.len(), |i| start + i)
        };
        // (As `find`'s bisection.)
        let mut low = 0;
        let mut high = data.len();
        while low < high {
            let mid = low + (high - low) / 2;
            let start = data[low..mid]
                .iter()
                .rposition(|&b| b == b'\n')
                .map_or(low, |i| low + i + 1);
            let end = line_end(start);
            if &data[start..end] < probe {
                low = end + 1;
            } else {
                high = start;
            }
        }
        let mut found = vec![];
        let mut start = low;
        while start < data.len() {
            let end = line_end(start);
            if start < end {
                found.push(
                    String::from_utf8_lossy(&data[start..end])
                        .split('\t')
                        .map(str::to_string)
                        .collect(),
                );
            }
            start = end + 1;
        }
        found
    }

    /// The fields of the last line which sorts before `probe`, if any.
    pub(crate) fn last_before(&self, probe: &str) -> Option<Vec<String>> {
        let data = &self.mmap.as_ref()?[..];
        let probe = probe.as_bytes();
        let line_end = |start: usize| {
            data[start..]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(data.len(), |i| start + i)
        };
        // (As `find`'s: every line starting before `low` sorts before the
        // probe, and every line starting at or after `high` doesn't.)
        let mut low = 0;
        let mut high = data.len();
        while low < high {
            let mid = low + (high - low) / 2;
            let start = data[low..mid]
                .iter()
                .rposition(|&b| b == b'\n')
                .map_or(low, |i| low + i + 1);
            let end = line_end(start);
            if &data[start..end] < probe {
                low = end + 1;
            } else {
                high = start;
            }
        }
        // (The line ending just before `low`.)
        let end = low.min(data.len()).checked_sub(1)?;
        let end = match data[end] {
            b'\n' => end,
            _ => end + 1,
        };
        let start = data[..end]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |i| i + 1);
        (start < end).then(|| {
            String::from_utf8_lossy(&data[start..end])
                .split('\t')
                .map(str::to_string)
                .collect()
        })
    }
}

/// The head a branch had at a time, roughly (see `CommitIndex::rev_at`): its
/// main line's last commit which had landed by then, and when it landed.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RevAt {
    pub rev: String,
    pub landed: String,
}

/// A time (ex: "2024-08-30T07:26:47Z", "2024-08-30 07:26", or a day,
/// "2024-08-30", meaning its end), in UTC unless it says, as `by-landed`'s
/// dates are (ISO 8601, in UTC, to the second).
pub fn parse_time(text: &str) -> Option<String> {
    use chrono::{NaiveDate, NaiveDateTime, TimeZone, Utc};
    let text = text.trim();
    let text = text.strip_suffix(" UTC").unwrap_or(text);
    let utc = |time: chrono::DateTime<Utc>| time.format("%Y-%m-%dT%H:%M:%SZ").to_string();
    if let Ok(time) = chrono::DateTime::parse_from_rfc3339(text) {
        return Some(utc(time.with_timezone(&Utc)));
    }
    let bare = text.strip_suffix('Z').unwrap_or(text);
    for format in [
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(time) = NaiveDateTime::parse_from_str(bare, format) {
            return Some(utc(Utc.from_utc_datetime(&time)));
        }
    }
    let day = NaiveDate::parse_from_str(bare, "%Y-%m-%d").ok()?;
    Some(utc(Utc.from_utc_datetime(&day.and_hms_opt(23, 59, 59)?)))
}

/// The `by-rev` fields of a line (see `SortedLines::find`).
fn parse_position(fields: &[String], base: bool) -> Option<CommitPosition> {
    match fields {
        [landed, position, rest @ ..] => Some(CommitPosition {
            landed: landed.clone(),
            base,
            position: position.parse().ok()?,
            join: rest.first().and_then(|field| Join::parse(field)),
        }),
        _ => None,
    }
}

fn read_lines(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .map(|text| text.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

/// Write the lines sorted and without duplicates.
fn write_lines(path: &Path, mut lines: Vec<String>) -> std::io::Result<()> {
    lines.sort_unstable();
    lines.dedup();
    let tmp = path.with_extension("tmp");
    let mut file = std::io::BufWriter::new(fs::File::create(&tmp)?);
    for line in &lines {
        writeln!(file, "{}", line)?;
    }
    file.flush()?;
    drop(file);
    fs::rename(tmp, path)
}

/// The JOINs of `new` commits (parents first, with their POSITIONs; see
/// `by-rev`): those of `head`'s first parents among them are the main line's,
/// and each other's is the earliest (by POSITION) of the main line's merges
/// which has it, through the merge's first parent which has it, from its
/// children, children first.
fn joins_of(
    repo: &Repository,
    head: Oid,
    new: &[(Oid, i64, u64)],
) -> Result<HashMap<Oid, Join>, String> {
    let is_new: HashSet<Oid> = new.iter().map(|(oid, _, _)| *oid).collect();
    let position: HashMap<Oid, u64> = new.iter().map(|(oid, _, at)| (*oid, *at)).collect();
    let mut mainline: HashSet<Oid> = HashSet::new();
    let mut at = Some(head);
    while let Some(oid) = at.filter(|oid| is_new.contains(oid)) {
        mainline.insert(oid);
        at = repo
            .find_commit(oid)
            .map_err(|e| e.to_string())?
            .parent_id(0)
            .ok();
    }
    // (The merge's POSITION, the merge, and the parent.)
    let mut joins: HashMap<Oid, (u64, Oid, usize)> = HashMap::new();
    for (oid, _, _) in new.iter().rev() {
        let commit = repo.find_commit(*oid).map_err(|e| e.to_string())?;
        let own = if mainline.contains(oid) {
            None
        } else {
            match joins.get(oid) {
                Some(join) => Some(*join),
                None => continue,
            }
        };
        for (k, parent) in commit.parent_ids().enumerate() {
            if !is_new.contains(&parent) || mainline.contains(&parent) {
                continue;
            }
            let join = own.unwrap_or((position[oid], *oid, k));
            if joins
                .get(&parent)
                .is_none_or(|existing| join.0 < existing.0)
            {
                joins.insert(parent, join);
            }
        }
    }
    let mut out: HashMap<Oid, Join> = mainline
        .into_iter()
        .map(|oid| (oid, Join::Mainline))
        .collect();
    for (oid, (_, merge, parent)) in joins {
        out.insert(
            oid,
            Join::Merge {
                merge: merge.to_string(),
                parent,
            },
        );
    }
    Ok(out)
}

/// Update the commit index in `dir` with the history of `head` in `repo`,
/// returning how many commits we processed.
pub fn update(repo: &Repository, head: Oid, dir: &Path) -> Result<usize, String> {
    update_with(repo, head, dir, &UpdateOptions::default(), &[])
}

/// `update` with `options`, hiding the processed heads of `bases` (the indexes
/// of the branches `options.read` names), which have their commits.
fn update_with(
    repo: &Repository,
    head: Oid,
    dir: &Path,
    options: &UpdateOptions,
    bases: &[CommitIndex],
) -> Result<usize, String> {
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let state_path = dir.join("state.json");
    let mut state = read_state(dir);
    let rewritten = !options.accumulate
        && state
            .heads
            .iter()
            .any(|processed| match Oid::from_str(processed) {
                Ok(oid) => oid != head && !repo.graph_descendant_of(head, oid).unwrap_or(false),
                Err(_) => true,
            });
    let push_dates = options
        .push_dates
        .as_deref()
        .map(file_identity)
        .transpose()?;
    let rebuild = state.schema != SCHEMA_VERSION
        || rewritten
        || state.accumulate != options.accumulate
        || state.read != options.read
        || state.push_dates != push_dates;
    let (mut by_bug, mut by_phab, mut by_rev) = if rebuild {
        state = State {
            schema: SCHEMA_VERSION,
            heads: vec![],
            accumulate: options.accumulate,
            read: options.read.clone(),
            revs: 0,
            push_dates: push_dates.clone(),
        };
        (vec![], vec![], vec![])
    } else {
        (
            read_lines(&dir.join("by-bug")),
            read_lines(&dir.join("by-phab")),
            read_lines(&dir.join("by-rev")),
        )
    };
    // (The processed commits' lines, sorted as written, for their landing
    // dates.)
    let mut processed_revs = by_rev.len();
    // (The main line's processed commits keep their JOINs only if a processed
    // head is where the new head's first parents reach them; else, ex: a
    // head merged into another line as a side branch, it's rebuilt.)
    if !options.accumulate && processed_revs > 0 {
        let processed = |oid: Oid| {
            let rev = oid.to_string();
            let i = by_rev.partition_point(|line| line.as_str() < rev.as_str());
            by_rev
                .get(i)
                .is_some_and(|line| line.starts_with(&format!("{}\t", rev)))
        };
        let mut at = repo.find_commit(head).map_err(|e| e.to_string())?;
        while !processed(at.id()) {
            match at.parent(0) {
                Ok(parent) => at = parent,
                Err(_) => break,
            }
        }
        if processed(at.id()) && !state.heads.contains(&at.id().to_string()) {
            state = State {
                schema: SCHEMA_VERSION,
                heads: vec![],
                accumulate: options.accumulate,
                read: options.read.clone(),
                revs: 0,
                push_dates: push_dates.clone(),
            };
            by_bug.clear();
            by_phab.clear();
            by_rev.clear();
            processed_revs = 0;
        }
    }

    let mut walk = repo.revwalk().map_err(|e| e.to_string())?;
    // (Parents first, for their landing dates and positions.)
    walk.set_sorting(Sort::TOPOLOGICAL | Sort::REVERSE)
        .map_err(|e| e.to_string())?;
    walk.push(head).map_err(|e| e.to_string())?;
    for processed in &state.heads {
        let oid = Oid::from_str(processed).map_err(|e| e.to_string())?;
        // (An accumulated head may be gone, ex: a try push's.)
        if walk.hide(oid).is_err() && !options.accumulate {
            return Err(format!("Couldn't hide processed head {}", oid));
        }
    }
    for base in bases {
        for processed in read_state(&base.dir).heads {
            if let Ok(oid) = Oid::from_str(&processed) {
                let _ = walk.hide(oid);
            }
        }
    }
    let base_revs: Vec<SortedLines> = bases
        .iter()
        .map(|base| SortedLines::open(&base.dir.join("by-rev")))
        .collect();
    let pushes = options
        .push_dates
        .as_deref()
        .map(crate::hyperblame::landing::PushDates::open);
    let mut landed: HashMap<Oid, i64> = HashMap::new();
    // (The new commits, parents first, with their LANDED and POSITION.)
    let mut new: Vec<(Oid, i64, u64)> = vec![];
    let mut count = 0;
    for oid in walk {
        let oid = oid.map_err(|e| e.to_string())?;
        let commit = repo.find_commit(oid).map_err(|e| e.to_string())?;
        let message = String::from_utf8_lossy(commit.message_bytes());
        let date = iso_date(&commit);
        let flags = if is_backout(&message) { "b" } else { "-" };
        for bug in message_bugs(&message) {
            by_bug.push(format!("{}\t{}\t{}\t{}", bug, oid, date, flags));
        }
        for phab in message_phab_revs(&message) {
            by_phab.push(format!("{}\t{}\t{}\t{}", phab, oid, date, flags));
        }
        // (Its own date is when it was pushed, if it's hg's and the push
        // dates have it.  A parent is this walk's, or processed before, here
        // or in a base index, or else, ex: a gone try push's, has its own
        // date.)
        let mut when = pushes
            .as_ref()
            .and_then(|pushes| pushes.get(oid))
            .unwrap_or_else(|| commit.time().seconds());
        for parent in commit.parents() {
            let rev = parent.id().to_string();
            let parent_landed = landed
                .get(&parent.id())
                .copied()
                .or_else(|| {
                    let lines = &by_rev[..processed_revs];
                    let i = lines.partition_point(|line| line.as_str() < rev.as_str());
                    lines
                        .get(i)
                        .and_then(|line| line.strip_prefix(&format!("{}\t", rev)))
                        .and_then(|fields| iso_to_seconds(fields.split('\t').next()?))
                })
                .or_else(|| {
                    base_revs.iter().find_map(|lines| {
                        let fields = lines.find(&rev).into_iter().next()?;
                        iso_to_seconds(&parse_position(&fields, true)?.landed)
                    })
                })
                .unwrap_or_else(|| parent.time().seconds());
            when = when.max(parent_landed);
        }
        landed.insert(oid, when);
        new.push((oid, when, state.revs));
        state.revs += 1;
        count += 1;
    }
    let joins = if options.accumulate {
        HashMap::new()
    } else {
        joins_of(repo, head, &new)?
    };
    for (oid, when, position) in new {
        by_rev.push(format!(
            "{}\t{}\t{}\t{}",
            oid,
            iso_seconds(when),
            position,
            Join::field(joins.get(&oid))
        ));
    }

    // (The main line's commits by when they landed, from all of `by-rev`'s,
    // since processed heads' JOINs may have been rebuilt.)
    let by_landed: Vec<String> = by_rev
        .iter()
        .filter_map(
            |line| match line.split('\t').collect::<Vec<_>>().as_slice() {
                [rev, landed, position, "-", ..] => Some(format!(
                    "{}\t{:012}\t{}",
                    landed,
                    position.parse::<u64>().ok()?,
                    rev
                )),
                _ => None,
            },
        )
        .collect();

    // (The branch's commits' pushes, from all of `by-rev`'s, sorted for
    // merging with the pushes file's.)
    by_rev.sort_unstable();
    by_rev.dedup();
    match &options.pushes {
        Some(path) => {
            let (pushes, by_push) = push_lines(&by_rev, path)?;
            write_lines(&dir.join("pushes"), pushes).map_err(|e| e.to_string())?;
            write_lines(&dir.join("by-push"), by_push).map_err(|e| e.to_string())?;
        }
        None => {
            for file in ["pushes", "by-push"] {
                let _ = fs::remove_file(dir.join(file));
            }
        }
    }

    write_lines(&dir.join("by-bug"), by_bug).map_err(|e| e.to_string())?;
    write_lines(&dir.join("by-phab"), by_phab).map_err(|e| e.to_string())?;
    write_lines(&dir.join("by-rev"), by_rev).map_err(|e| e.to_string())?;
    write_lines(&dir.join("by-landed"), by_landed).map_err(|e| e.to_string())?;
    // Only the new head matters from now on, since it includes the others it
    // was built on, unless we accumulate heads.
    if !options.accumulate {
        state.heads.clear();
    }
    if !state.heads.contains(&head.to_string()) {
        state.heads.push(head.to_string());
    }
    fs::write(&state_path, serde_json::to_string(&state).unwrap()).map_err(|e| e.to_string())?;
    Ok(count)
}

/// Update the index of `branch` (see `branch_dir`) under `index_root` with the
/// history of `head` (see `update`, and `UpdateOptions`), removing an index
/// from before branches had their own.
pub fn update_branch(
    repo: &Repository,
    head: Oid,
    index_root: &Path,
    branch: &str,
    options: &UpdateOptions,
) -> Result<usize, String> {
    for file in UNBRANCHED_FILES {
        let path = index_root.join(file);
        if path.is_file() {
            fs::remove_file(&path).map_err(|e| e.to_string())?;
        }
    }
    let bases: Vec<CommitIndex> = options
        .read
        .iter()
        .map(|base| CommitIndex {
            dir: branch_dir(index_root, base),
            bases: vec![],
        })
        .collect();
    update_with(repo, head, &branch_dir(index_root, branch), options, &bases)
}

/// The branch whose index is in `dir` under a `commit-index/` (see
/// `branch_dir`).
fn dir_branch(dir: &Path) -> Option<String> {
    let name = dir.file_name()?.to_str()?;
    Some(name.replace("%2F", "/").replace("%25", "%"))
}

/// Where commits are in the history (see `CommitIndex::position_lookup`).
pub struct PositionLookup {
    own: SortedLines,
    bases: Vec<SortedLines>,
}

impl PositionLookup {
    /// Where `rev` is in the history, if the index has it: from the indexes
    /// it reads through to, whose commits come first, or else from its own.
    pub fn get(&self, rev: &str) -> Option<CommitPosition> {
        self.bases
            .iter()
            .find_map(|lines| parse_position(lines.find(rev).first()?, true))
            .or_else(|| parse_position(self.own.find(rev).first()?, false))
    }
}

/// Read access to a commit index.
pub struct CommitIndex {
    dir: PathBuf,
    /// The indexes it reads through to (see `UpdateOptions::read`).
    bases: Vec<CommitIndex>,
}

impl CommitIndex {
    pub fn open(dir: &Path) -> Option<CommitIndex> {
        dir.join("by-bug").exists().then(|| CommitIndex {
            dir: dir.to_path_buf(),
            bases: vec![],
        })
    }

    /// Open `branch`'s index under `index_root` (see `branch_dir`), with the
    /// indexes it reads through to.
    pub fn open_branch(index_root: &Path, branch: &str) -> Option<CommitIndex> {
        let mut index = Self::open(&branch_dir(index_root, branch))?;
        index.bases = read_state(&index.dir)
            .read
            .iter()
            .filter(|base| *base != branch)
            .filter_map(|base| Self::open(&branch_dir(index_root, base)))
            .collect();
        Some(index)
    }

    /// The branch of the index, if it's a branch's (see `open_branch`).
    pub fn branch(&self) -> Option<String> {
        dir_branch(&self.dir)
    }

    /// The head the branch had at `time` (as `parse_time`'s), roughly: its
    /// main line's last commit which had landed by then (see `by-landed`),
    /// here or in the indexes this reads through to (whose main line a try
    /// index's heads are based on).
    pub fn rev_at(&self, time: &str) -> Option<RevAt> {
        let probe = format!("{}\t~", time);
        std::iter::once(self)
            .chain(self.bases.iter())
            .filter_map(|index| {
                let fields = SortedLines::open(&index.dir.join("by-landed")).last_before(&probe)?;
                match fields.as_slice() {
                    [landed, _, rev] => Some(RevAt {
                        rev: rev.clone(),
                        landed: landed.clone(),
                    }),
                    _ => None,
                }
            })
            .max_by(|a, b| a.landed.cmp(&b.landed))
    }

    /// The main line's commits (this branch's own, not those it reads
    /// through to) which landed at or after `time` (as `by-landed` has them;
    /// see `parse_time`), oldest first, each with when it landed: ex: for
    /// the explore page's recent landings (see `format::landings_data`).
    pub fn landed_since(&self, time: &str) -> Vec<RevAt> {
        SortedLines::open(&self.dir.join("by-landed"))
            .from(time)
            .into_iter()
            .filter_map(|fields| match fields.as_slice() {
                [landed, _, rev] => Some(RevAt {
                    rev: rev.clone(),
                    landed: landed.clone(),
                }),
                _ => None,
            })
            .collect()
    }

    /// The main line's last landed commit (this branch's own), if any.
    pub fn last_landed(&self) -> Option<RevAt> {
        let fields = SortedLines::open(&self.dir.join("by-landed")).last_before("~")?;
        match fields.as_slice() {
            [landed, _, rev] => Some(RevAt {
                rev: rev.clone(),
                landed: landed.clone(),
            }),
            _ => None,
        }
    }

    /// The other branches' indexes under the same `commit-index/` as this
    /// branch's (not the ones it reads through to), by branch name, for
    /// finding a bug's commits on other branches (ex: uplifts).
    pub fn other_branches(&self) -> Vec<(String, CommitIndex)> {
        let Some(root) = self.dir.parent() else {
            return vec![];
        };
        let skip: Vec<&Path> = std::iter::once(self.dir.as_path())
            .chain(self.bases.iter().map(|base| base.dir.as_path()))
            .collect();
        let Ok(entries) = fs::read_dir(root) else {
            return vec![];
        };
        let mut branches: Vec<(String, CommitIndex)> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|dir| !skip.contains(&dir.as_path()))
            .filter_map(|dir| Some((dir_branch(&dir)?, Self::open(&dir)?)))
            .collect();
        branches.sort_by(|a, b| a.0.cmp(&b.0));
        branches
    }

    /// The refs for `key` in `file`, here and in the indexes this reads
    /// through to, oldest first.
    fn lookup_all(&self, file: &str, key: &str) -> Vec<CommitRef> {
        let mut refs = self.lookup(file, key);
        for base in &self.bases {
            refs.extend(base.lookup(file, key));
        }
        refs.sort_by(|a, b| a.iso_date.cmp(&b.iso_date).then(a.rev.cmp(&b.rev)));
        refs.dedup_by(|a, b| a.rev == b.rev);
        refs
    }

    fn lookup(&self, file: &str, key: &str) -> Vec<CommitRef> {
        let mut refs: Vec<CommitRef> = SortedLines::open(&self.dir.join(file))
            .find(key)
            .into_iter()
            .filter_map(|fields| match fields.as_slice() {
                [rev, iso_date, flags, ..] => Some(CommitRef {
                    rev: rev.clone(),
                    iso_date: iso_date.clone(),
                    backout: flags == "b",
                    phabricator_revision: None,
                }),
                _ => None,
            })
            .collect();
        refs.sort_by(|a, b| a.iso_date.cmp(&b.iso_date).then(a.rev.cmp(&b.rev)));
        refs
    }

    /// Looking up where commits are in the history (see `CommitPosition`),
    /// with the index's files kept open.
    pub fn position_lookup(&self) -> PositionLookup {
        PositionLookup {
            own: SortedLines::open(&self.dir.join("by-rev")),
            bases: self
                .bases
                .iter()
                .map(|base| SortedLines::open(&base.dir.join("by-rev")))
                .collect(),
        }
    }

    /// Where each of `revs` is in the history (see `CommitPosition`), of
    /// those the index has.
    pub fn positions<'a>(
        &self,
        revs: impl IntoIterator<Item = &'a str>,
    ) -> HashMap<String, CommitPosition> {
        let lookup = self.position_lookup();
        revs.into_iter()
            .filter_map(|rev| Some((rev.to_string(), lookup.get(rev)?)))
            .collect()
    }

    /// The commits mentioning a bug, oldest first.
    pub fn bug_commits(&self, bug: &str) -> Vec<CommitRef> {
        self.lookup_all("by-bug", bug)
    }

    /// The commits of a Phabricator revision (ex: "D12345"), oldest first.
    pub fn phab_commits(&self, phab_rev: &str) -> Vec<CommitRef> {
        self.lookup_all("by-phab", phab_rev)
    }

    /// The push `rev` first landed in, if the index knows (see `pushes`),
    /// here or in the indexes this reads through to.
    pub fn push_of(&self, rev: &str) -> Option<CommitPush> {
        std::iter::once(self)
            .chain(self.bases.iter())
            .find_map(|index| {
                let fields = SortedLines::open(&index.dir.join("pushes"))
                    .find(rev)
                    .into_iter()
                    .next()?;
                match fields.as_slice() {
                    [key, pushed, repo, id, hg, rest @ ..] => Some(CommitPush {
                        key: key.clone(),
                        repo: repo.clone(),
                        id: id.parse().ok()?,
                        pushed: pushed.clone(),
                        hg: hg.clone(),
                        user: rest.first().cloned().unwrap_or_default(),
                    }),
                    _ => None,
                }
            })
    }

    /// The commits of the push `key` (see `push_key`), in their order (as
    /// `by-rev`'s positions are), from the indexes this reads through to
    /// (whose commits come first) and then its own.
    pub fn push_revs(&self, key: &str) -> Vec<String> {
        self.bases
            .iter()
            .chain(std::iter::once(self))
            .flat_map(|index| {
                SortedLines::open(&index.dir.join("by-push"))
                    .find(key)
                    .into_iter()
                    .filter_map(|fields| fields.get(1).cloned())
            })
            .fold(vec![], |mut revs, rev| {
                if !revs.contains(&rev) {
                    revs.push(rev);
                }
                revs
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_update_and_lookup() {
        let dir = std::env::temp_dir().join(format!("commit-index-test-{}", std::process::id()));
        let repo = Repository::init(dir.join("repo")).unwrap();
        let tree_oid = repo.index().unwrap().write_tree().unwrap();
        let tree = repo.find_tree(tree_oid).unwrap();
        let mut parents: Vec<Oid> = vec![];
        let mut commit = |message: &str, seconds: i64| -> Oid {
            let sig =
                git2::Signature::new("A", "a@example.com", &git2::Time::new(seconds, 0)).unwrap();
            let parent_commits: Vec<git2::Commit> = parents
                .iter()
                .map(|p| repo.find_commit(*p).unwrap())
                .collect();
            let parent_refs: Vec<&git2::Commit> = parent_commits.iter().collect();
            let oid = repo
                .commit(None, &sig, &sig, message, &tree, &parent_refs)
                .unwrap();
            parents = vec![oid];
            oid
        };
        let a = commit("Bug 100 - Part 1: a", 1_700_000_000);
        let b = commit(
            "Bug 100 - Part 2: b\n\nDifferential Revision: https://phabricator.example.com/D5\n",
            1_700_000_100,
        );
        let c = commit(
            "Backed out changeset abc (bug 100) for failures",
            1_700_000_200,
        );

        let index_dir = dir.join("index");
        assert_eq!(update(&repo, c, &index_dir).unwrap(), 3);
        let index = CommitIndex::open(&index_dir).unwrap();
        let bug = index.bug_commits("100");
        assert_eq!(
            bug.iter().map(|r| r.rev.clone()).collect::<Vec<_>>(),
            vec![a.to_string(), b.to_string(), c.to_string()]
        );
        assert_eq!(
            bug.iter().map(|r| r.backout).collect::<Vec<_>>(),
            vec![false, false, true]
        );
        assert_eq!(bug[0].iso_date, "2023-11-14T22:13:20Z");
        assert_eq!(index.phab_commits("D5").len(), 1);
        assert!(index.bug_commits("1000").is_empty());

        // Only new commits are processed.
        assert_eq!(update(&repo, c, &index_dir).unwrap(), 0);
        let d = commit("Bug 1000 - Something else", 1_700_000_300);
        assert_eq!(update(&repo, d, &index_dir).unwrap(), 1);
        assert_eq!(index.bug_commits("1000").len(), 1);
        assert_eq!(index.bug_commits("100").len(), 3);

        // Rewriting the last commit (ex: amending it) replaces it.
        let sig =
            git2::Signature::new("A", "a@example.com", &git2::Time::new(1_700_000_400, 0)).unwrap();
        let amended = repo
            .commit(
                None,
                &sig,
                &sig,
                "Bug 1001 - Something else, amended",
                &tree,
                &[&repo.find_commit(c).unwrap()],
            )
            .unwrap();
        assert_eq!(update(&repo, amended, &index_dir).unwrap(), 4);
        assert!(index.bug_commits("1000").is_empty());
        assert_eq!(index.bug_commits("1001").len(), 1);
        assert_eq!(index.bug_commits("100").len(), 3);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_pushes() {
        let dir = std::env::temp_dir().join(format!("commit-index-pushes-{}", std::process::id()));
        let repo = Repository::init(dir.join("repo")).unwrap();
        let tree = repo
            .find_tree(repo.index().unwrap().write_tree().unwrap())
            .unwrap();
        let commit = |message: &str, parent: Option<Oid>, seconds: i64| -> Oid {
            let sig =
                git2::Signature::new("A", "a@example.com", &git2::Time::new(seconds, 0)).unwrap();
            let parents: Vec<git2::Commit> = parent
                .into_iter()
                .map(|p| repo.find_commit(p).unwrap())
                .collect();
            let refs: Vec<&git2::Commit> = parents.iter().collect();
            repo.commit(None, &sig, &sig, message, &tree, &refs)
                .unwrap()
        };
        let a = commit("Bug 100 - a", None, 1_700_000_000);
        let b = commit("Bug 200 - b", Some(a), 1_700_000_100);
        let c = commit("Bug 100 - c", Some(b), 1_700_000_200);
        let root = dir.join("commit-index");
        let pushes = dir.join("pushes.tsv");
        // (a and b landed together, c on its own, and a revision the branch
        // doesn't have.)
        let mut lines = vec![
            format!(
                "{}\th{}\t2023-11-14T22:20:00Z\tintegration/autoland\t7\tlander@example.com",
                b, 2
            ),
            format!(
                "{}\th{}\t2023-11-14T22:20:00Z\tintegration/autoland\t7\tlander@example.com",
                a, 1
            ),
            format!("{}\th{}\t2023-11-14T22:30:00Z\tmozilla-central\t8\t", c, 3),
            format!(
                "{}\th9\t2023-11-14T22:40:00Z\tintegration/autoland\t9\t",
                "f".repeat(40)
            ),
        ];
        lines.sort();
        fs::write(&pushes, lines.join("\n") + "\n").unwrap();
        let options = UpdateOptions {
            pushes: Some(pushes.clone()),
            ..Default::default()
        };
        update_branch(&repo, c, &root, "main", &options).unwrap();
        let index = CommitIndex::open_branch(&root, "main").unwrap();
        assert_eq!(
            index.push_of(&a.to_string()),
            Some(CommitPush {
                key: "autoland-7".to_string(),
                repo: "integration/autoland".to_string(),
                id: 7,
                pushed: "2023-11-14T22:20:00Z".to_string(),
                hg: "h1".to_string(),
                user: "lander@example.com".to_string(),
            })
        );
        // (A push's commits in their order, whatever their revisions'.)
        assert_eq!(
            index.push_revs("autoland-7"),
            vec![a.to_string(), b.to_string()]
        );
        assert_eq!(
            index.push_of(&c.to_string()).unwrap().key,
            "mozilla-central-8"
        );
        assert!(index.push_revs("autoland-9").is_empty());

        // (A try index reads through to them.)
        let try_options = UpdateOptions {
            accumulate: true,
            read: vec!["main".to_string()],
            ..Default::default()
        };
        let pushed = commit("Bug 300 - try", Some(c), 1_700_000_300);
        update_branch(&repo, pushed, &root, "try", &try_options).unwrap();
        let try_index = CommitIndex::open_branch(&root, "try").unwrap();
        assert_eq!(try_index.push_of(&b.to_string()).unwrap().id, 7);
        assert_eq!(try_index.push_revs("autoland-7").len(), 2);
        assert_eq!(try_index.push_of(&pushed.to_string()), None);

        // (Without a pushes file, they're gone.)
        update_branch(&repo, c, &root, "main", &UpdateOptions::default()).unwrap();
        assert_eq!(index.push_of(&a.to_string()), None);

        assert_eq!(push_key("integration/autoland", "7"), "autoland-7");
        assert_eq!(
            parse_push_key("mozilla-central-8"),
            Some(("mozilla-central", 8))
        );
        for bad in [
            "autoland",
            "autoland-",
            "-7",
            "Autoland-7",
            "auto land-7",
            "autoland-7a",
        ] {
            assert_eq!(parse_push_key(bad), None, "{}", bad);
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_branches() {
        let dir =
            std::env::temp_dir().join(format!("commit-index-branches-{}", std::process::id()));
        let repo = Repository::init(dir.join("repo")).unwrap();
        let tree = repo
            .find_tree(repo.index().unwrap().write_tree().unwrap())
            .unwrap();
        let commit = |message: &str, parent: Option<Oid>, seconds: i64| -> Oid {
            let sig =
                git2::Signature::new("A", "a@example.com", &git2::Time::new(seconds, 0)).unwrap();
            let parents: Vec<git2::Commit> = parent
                .iter()
                .map(|p| repo.find_commit(*p).unwrap())
                .collect();
            let parents: Vec<&git2::Commit> = parents.iter().collect();
            repo.commit(None, &sig, &sig, message, &tree, &parents)
                .unwrap()
        };
        let base = commit("Bug 101 - Landed before the cut", None, 1_700_000_000);
        let main = commit("Bug 102 - Landed after the cut", Some(base), 1_700_000_100);
        let beta = commit("Bug 200 - Uplift", Some(base), 1_700_000_200);

        let root = dir.join("commit-index");
        let plain = UpdateOptions::default();
        // (An index from before branches had their own goes.)
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("by-bug"), "999\tabc\t2020-01-01T00:00:00Z\t-\n").unwrap();
        assert_eq!(
            update_branch(&repo, main, &root, "main", &plain).unwrap(),
            2
        );
        assert_eq!(
            update_branch(&repo, beta, &root, ref_branch("refs/heads/beta"), &plain).unwrap(),
            2
        );
        assert!(!root.join("by-bug").exists());
        // Updating one branch doesn't disturb the other, or redo its commits.
        assert_eq!(
            update_branch(&repo, main, &root, "main", &plain).unwrap(),
            0
        );
        let bugs = |branch: &str| -> Vec<String> {
            let index = CommitIndex::open_branch(&root, branch).unwrap();
            ["101", "102", "200"]
                .into_iter()
                .filter(|bug| !index.bug_commits(bug).is_empty())
                .map(str::to_string)
                .collect()
        };
        assert_eq!(bugs("main"), vec!["101", "102"]);
        assert_eq!(bugs("beta"), vec!["101", "200"]);
        assert!(CommitIndex::open_branch(&root, "release").is_none());
        assert_eq!(branch_dir(&root, "a/b%c"), root.join("a%2Fb%25c"));

        // A try index accumulates unrelated pushes based on main, without
        // main's commits, which it reads through to.
        let try_options = UpdateOptions {
            accumulate: true,
            read: vec!["main".to_string()],
            ..Default::default()
        };
        let push1 = commit(
            "Bug 300 - Try this\n\nDifferential Revision: https://phab/D30",
            Some(main),
            1_700_000_300,
        );
        let push2 = commit("Bug 400 - Try that", Some(base), 1_700_000_400);
        assert_eq!(
            update_branch(&repo, push1, &root, "try", &try_options).unwrap(),
            1
        );
        assert_eq!(
            update_branch(&repo, push2, &root, "try", &try_options).unwrap(),
            1
        );
        // (Again, nothing.)
        assert_eq!(
            update_branch(&repo, push1, &root, "try", &try_options).unwrap(),
            0
        );
        let try_index = CommitIndex::open_branch(&root, "try").unwrap();
        assert_eq!(try_index.bug_commits("300")[0].rev, push1.to_string());
        assert_eq!(try_index.bug_commits("400")[0].rev, push2.to_string());
        assert_eq!(try_index.phab_commits("D30").len(), 1);
        assert_eq!(try_index.bug_commits("102")[0].rev, main.to_string());
        assert_eq!(bugs("try"), vec!["101", "102"]);
        // Its other branches (not main, which it reads through to).
        let others: Vec<String> = try_index
            .other_branches()
            .into_iter()
            .map(|(b, _)| b)
            .collect();
        assert_eq!(others, vec!["beta"]);
        let main_others: Vec<String> = CommitIndex::open_branch(&root, "main")
            .unwrap()
            .other_branches()
            .into_iter()
            .map(|(b, _)| b)
            .collect();
        assert_eq!(main_others, vec!["beta", "try"]);
        assert_eq!(try_index.branch().as_deref(), Some("try"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_positions() {
        let dir =
            std::env::temp_dir().join(format!("commit-index-positions-{}", std::process::id()));
        let repo = Repository::init(dir.join("repo")).unwrap();
        let tree = repo
            .find_tree(repo.index().unwrap().write_tree().unwrap())
            .unwrap();
        let commit = |message: &str, parents: &[Oid], seconds: i64| -> Oid {
            let sig =
                git2::Signature::new("A", "a@example.com", &git2::Time::new(seconds, 0)).unwrap();
            let parents: Vec<git2::Commit> = parents
                .iter()
                .map(|p| repo.find_commit(*p).unwrap())
                .collect();
            let parents: Vec<&git2::Commit> = parents.iter().collect();
            repo.commit(None, &sig, &sig, message, &tree, &parents)
                .unwrap()
        };
        // (A patch dated before it landed, as hg's were, backed out and
        // relanded with its date; and a branch merged in.)
        let a = commit("Bug 1 - a", &[], 1_000);
        let b = commit("Bug 2 - b", &[a], 2_000);
        let land = commit("Bug 3 - land", &[b], 500);
        let out = commit("Backed out changeset 0123456789ab (bug 3)", &[land], 3_000);
        let side = commit("Bug 4 - side", &[b], 2_500);
        let reland = commit("Bug 3 - land", &[out], 500);
        let merge = commit("Merge", &[reland, side], 3_100);

        let root = dir.join("commit-index");
        let plain = UpdateOptions::default();
        update_branch(&repo, reland, &root, "main", &plain).unwrap();
        let index = CommitIndex::open_branch(&root, "main").unwrap();
        let revs = [a, b, land, out, reland].map(|oid| oid.to_string());
        let positions = index.positions(revs.iter().map(String::as_str));
        let landed: Vec<&str> = revs
            .iter()
            .map(|rev| positions[rev].landed.as_str())
            .collect();
        assert_eq!(
            landed,
            vec![
                "1970-01-01T00:16:40Z",
                "1970-01-01T00:33:20Z",
                "1970-01-01T00:33:20Z",
                "1970-01-01T00:50:00Z",
                "1970-01-01T00:50:00Z"
            ]
        );
        let mut by_order = revs.to_vec();
        by_order.reverse();
        by_order.sort_by(|x, y| positions[x].order_key().cmp(&positions[y].order_key()));
        assert_eq!(by_order, revs.to_vec());

        // (An update numbers its commits after the processed ones, with
        // landing dates from their processed parents.)
        update_branch(&repo, merge, &root, "main", &plain).unwrap();
        let positions = index.positions(
            [side, merge, reland]
                .map(|oid| oid.to_string())
                .iter()
                .map(String::as_str),
        );
        assert!(positions[&merge.to_string()].position > positions[&reland.to_string()].position);
        assert_eq!(positions[&merge.to_string()].landed, "1970-01-01T00:51:40Z");
        assert_eq!(positions[&side.to_string()].landed, "1970-01-01T00:41:40Z");
        // (The main line's commits, and the side branch's merge.)
        assert_eq!(positions[&reland.to_string()].join, Some(Join::Mainline));
        assert_eq!(positions[&merge.to_string()].join, Some(Join::Mainline));
        assert_eq!(
            positions[&side.to_string()].join,
            Some(Join::Merge {
                merge: merge.to_string(),
                parent: 1
            })
        );
        // (An index of the side branch's head, updated to the merge, whose
        // first parents don't reach it, is rebuilt, for its JOINs.)
        update_branch(&repo, side, &root, "side", &plain).unwrap();
        let side_index = CommitIndex::open_branch(&root, "side").unwrap();
        let joins = |index: &CommitIndex, oid: Oid| {
            index.positions([oid.to_string()].iter().map(String::as_str))[&oid.to_string()]
                .join
                .clone()
        };
        assert_eq!(joins(&side_index, side), Some(Join::Mainline));
        assert_eq!(
            update_branch(&repo, merge, &root, "side", &plain).unwrap(),
            7
        );
        assert_eq!(
            joins(&side_index, side),
            Some(Join::Merge {
                merge: merge.to_string(),
                parent: 1
            })
        );

        // (A try index's commits come after its base's, which it reads
        // through to, and land after their parents there.)
        let try_options = UpdateOptions {
            accumulate: true,
            read: vec!["main".to_string()],
            ..Default::default()
        };
        let push = commit("Bug 5 - try", &[merge], 100);
        update_branch(&repo, push, &root, "try", &try_options).unwrap();
        let try_index = CommitIndex::open_branch(&root, "try").unwrap();
        let positions = try_index.positions(
            [push, merge]
                .map(|oid| oid.to_string())
                .iter()
                .map(String::as_str),
        );
        let (push_at, merge_at) = (
            &positions[&push.to_string()],
            &positions[&merge.to_string()],
        );
        assert!(!push_at.base && merge_at.base);
        assert_eq!(push_at.landed, merge_at.landed);
        assert!(push_at.order_key() > merge_at.order_key());

        // (With push dates, hg's revisions' own dates are their pushes', and
        // a different push dates file rebuilds the index.)
        let pushes = dir.join("pushes.tsv");
        let mut lines = vec![
            format!(
                "{}\t{}\t1970-01-01T00:40:00Z\tmozilla-central\t3",
                land,
                "a".repeat(40)
            ),
            format!(
                "{}\t{}\t1970-01-01T00:55:00Z\tmozilla-central\t5",
                reland,
                "b".repeat(40)
            ),
        ];
        lines.sort();
        fs::write(&pushes, lines.join("\n") + "\n").unwrap();
        let with_pushes = UpdateOptions {
            push_dates: Some(pushes.clone()),
            ..Default::default()
        };
        assert_eq!(
            update_branch(&repo, merge, &root, "main", &with_pushes).unwrap(),
            7
        );
        let positions = index.positions(
            [land, out, reland, merge]
                .map(|oid| oid.to_string())
                .iter()
                .map(String::as_str),
        );
        let landed = |oid: Oid| positions[&oid.to_string()].landed.clone();
        assert_eq!(landed(land), "1970-01-01T00:40:00Z");
        // (A parent's later push carries forward, as dates do.)
        assert_eq!(landed(out), "1970-01-01T00:50:00Z");
        assert_eq!(landed(reland), "1970-01-01T00:55:00Z");
        assert_eq!(landed(merge), "1970-01-01T00:55:00Z");
        assert_eq!(
            update_branch(&repo, merge, &root, "main", &with_pushes).unwrap(),
            0
        );

        // (The head at a time: the main line's last commit which had landed
        // by then, not the side branch's, nor before the first; the last of
        // those landing together; and from a try index, its base's.)
        let at = |index: &CommitIndex, time: &str| index.rev_at(time).map(|at| at.rev);
        assert_eq!(at(&index, "1970-01-01T00:45:00Z"), Some(land.to_string()));
        assert_eq!(at(&index, "1970-01-01T00:55:00Z"), Some(merge.to_string()));
        assert_eq!(at(&index, "1970-01-01T00:10:00Z"), None);
        assert_eq!(
            index.rev_at("1970-01-01T00:50:30Z"),
            Some(RevAt {
                rev: out.to_string(),
                landed: "1970-01-01T00:50:00Z".to_string()
            })
        );
        // (The main line's commits landed since a time, oldest first, and
        // its last.)
        let since: Vec<String> = index
            .landed_since("1970-01-01T00:45:00Z")
            .into_iter()
            .map(|at| at.rev)
            .collect();
        assert_eq!(since.first(), Some(&out.to_string()), "{:?}", since);
        assert_eq!(since.last(), Some(&merge.to_string()));
        assert!(!since.contains(&land.to_string()), "(it landed before)");
        assert_eq!(
            index.last_landed().map(|at| at.rev),
            Some(merge.to_string())
        );
        assert!(index.landed_since("1970-01-02T00:00:00Z").is_empty());
        assert_eq!(
            at(&try_index, "1970-01-02T00:00:00Z"),
            Some(merge.to_string())
        );
        assert_eq!(
            parse_time("2024-08-30").as_deref(),
            Some("2024-08-30T23:59:59Z")
        );
        assert_eq!(
            parse_time("2024-08-30 07:26").as_deref(),
            Some("2024-08-30T07:26:00Z")
        );
        assert_eq!(
            parse_time("2024-08-30T00:26:47-07:00").as_deref(),
            Some("2024-08-30T07:26:47Z")
        );
        assert_eq!(
            parse_time("2024-08-30T07:26:47Z").as_deref(),
            Some("2024-08-30T07:26:47Z")
        );
        assert_eq!(parse_time("yesterday"), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_message_parsing() {
        assert_eq!(
            message_bugs("Bug 1517978 - Part 1: Stuff."),
            vec!["1517978"]
        );
        assert_eq!(
            message_bugs("Backed out 2 changesets (bug 123456, bug 654321) for failures"),
            vec!["123456", "654321"]
        );
        assert_eq!(
            message_bugs("No bug: tidy things\n\nFixes bug 999999."),
            Vec::<String>::new()
        );
        assert!(is_backout("Backed out changeset abc (bug 123456)"));
        assert!(is_backout("Revert \"Bug 1 - Thing\""));
        assert!(!is_backout("Bug 123456 - Back out the old approach"));
        assert_eq!(
            message_phab_revs(
                "Bug 1 - Thing\n\nDifferential Revision: https://phabricator.services.mozilla.com/D12345\n"
            ),
            vec!["D12345"]
        );
        assert_eq!(
            message_phab_revision(
                "Bug 1 - Thing\n\nDifferential Revision: https://phabricator.services.mozilla.com/D12345\n"
            ),
            Some(12345)
        );
        assert_eq!(message_phab_revision("try_task_config for D12345"), None);
        // (Not in other commits' refs' JSON, which don't have it.)
        let commit = CommitRef {
            rev: "a".repeat(40),
            iso_date: "2026-11-19T00:00:00Z".to_string(),
            backout: false,
            phabricator_revision: None,
        };
        assert!(
            !serde_json::to_string(&commit)
                .unwrap()
                .contains("phabricator")
        );
        let with = CommitRef {
            phabricator_revision: Some(12345),
            ..commit
        };
        assert!(
            serde_json::to_string(&with)
                .unwrap()
                .contains(r#""phabricatorRevision":12345"#)
        );
    }
}
