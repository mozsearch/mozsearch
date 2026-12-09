// This binary consumes the "syntax" repo built by `build-syntax-token-tree.rs`
// to produce the "timeline" repo and the (non-git) "rev-summaries" directory.
//
// Usage:
//   build-timeline-tree SOURCE_REPO SYNTAX_REPO TIMELINE_REPO REV_SUMMARIES_DIR
//
// (`EXTRA_HEADS`, whitespace-separated source revisions, are heads processed in
// the same run, besides `BLAME_REF`'s.)
// The environment variables `BLAME_REF`, `COMMIT_LIMIT`, and `CINNABAR` (set to 0
// to not ask git-cinnabar about the hg revisions in backout messages) are handled
// the same as by `build-syntax-token-tree`.  `CONSOLIDATE=0` disables the
// consolidation of journals into weekly summaries (see below), which is useful
// for checking consolidation.  Like it, we record the revisions
// we've processed in git notes (in the timeline repo), and we find the syntax
// commits of source revisions via the syntax repo's notes; see
// `source_mapping`.  `MAX_CHECKPOINTS` and `MAX_WRITTEN_BYTES` end the run
// early after that many git fast-import checkpoints or bytes of blobs (see
// `main`).
//
// ## Timeline repo contents
//
// - `annotated/PATH`: The token-centric blame for each file in the syntax
//   repo's `files/` subtree.  See `timeline_annotated.rs`.
// - `future/PATH.ndjson`: Physical-path journal of what happened to tokens in
//   and the file at PATH.  See `timeline_future.rs`.
// - `files-delta/PATH.ndjson`: Logical-path journal of per-symbol changes to
//   the file at PATH.  See `timeline_files_delta.rs`.
// - `tokens/AB/CD/TOKEN.ndjson`: Journal of changes involving TOKEN, where ABCD
//   starts a hash of TOKEN.  See `timeline_tokens.rs`.
//
// Journals start with a header line and then have one record per revision
// ordered from newest to oldest.
//
// ## Processing model
//
// Like `build-blame.rs`, we have compute threads which do the CPU-intensive
// work required for each revision which can only depend on the syntax and
// source repos: they diff the token files, run the move/evolution inference in
// `hyperblame::inference`, and derive the statistics.  The main thread then
// processes the revisions in order, applying the results against the state of
// the parent timeline revision(s) which is the only way to resolve the
// canonical token refs, and writes out the new timeline revision via
// git-fast-import.
//
// Unlike `build-blame.rs` we don't use "deleteall" and re-propagate everything.
// Instead each new timeline commit starts from the tree of its first parent and
// we only write the paths that changed.
//
// ### Merges
//
// For merge commits we don't perform any inference, except of their renamed
// and copied files against the first parent, to decide those pairings as
// linear revisions' are (see `decide_merge_pairings`).  For annotated files,
// like `build-blame.rs`, we propagate unchanged tokens from all parents with
// the first parent taking precedence, and any other tokens are treated as
// newly added by the merge.  For journals, we union the records from all of
// the parents so that the records from commits on the non-first-parent
// branches are not lost.  The merge commit itself only gets token journal
// records correcting the union to its own instances (see
// `merge_token_journal`), but it does get a rev-summary.  Merges read their
// parents from the repo on disk rather than through git-fast-import; see
// `MergeParents`.
//
// To determine which journals may differ between parents, we look at the files
// which differ between the first parent and each other parent in the syntax
// repo, and the tokens that differ in those files, and at the journals which
// differ between the parents' timeline commits, which the syntax repo's
// differences miss when a branch's changes cancelled out (ex: a token added
// and then removed on the branch, whose journal has the branch's records).
//
// ### Backouts
//
// For a revision which backs out earlier revisions (see `hyperblame::backouts`)
// we want blame to point at the history from before the backed out revisions
// landed rather than at the backout.  The compute thread aligns each file the
// backout writes with the file from before the earliest backed out revision
// which touched it (identical token lines, via the same diff used for merges).
// When building the annotated file, aligned tokens get the record from that
// earlier version unless their record has information from a revision which
// landed in between (see `restore_backed_out_records`).  So a backout that
// exactly undoes its revisions restores the earlier annotated file exactly, and
// one with other changes mixed in restores what lines up.  Aligning with the
// earlier version rather than following the diffs also puts the right records
// on duplicated tokens.
//
// The backout's journal records and rev-summary list the revisions it backs
// out in `backs_out`, and the backed out revisions' rev-summaries get
// `backed_out_by`.  Journal records are never rewritten, which keeps journal
// merging simple.
//
// ### Consolidation
//
// When a revision appends to a journal, older weeks' records get consolidated
// into weekly summary records whose details can be recovered from the journal
// versions they reference, and merges union summaries as well as details; see
// `hyperblame::consolidation`.

extern crate env_logger;
extern crate git2;
#[macro_use]
extern crate log;
extern crate num_cpus;
extern crate tools;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::env;
use std::fmt;
use std::fs;
use std::io::{BufRead, Read, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::rc::{Rc, Weak};
use std::sync::mpsc::{Receiver, Sender, channel, sync_channel};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread;
use std::time::Instant;

use git2::{Delta, DiffFindOptions, ObjectType, Oid, Repository, Sort};
use serde::Serialize;
use serde::de::DeserializeOwned;

use tools::fast_import::{FastImportInput, FastImportOutput};
use tools::file_format::config::{
    HistorySyntaxCommitMeta, syntax_commit_to_meta, timeline_commit_to_meta,
};
use tools::file_format::history::io_helpers::{
    read_record_file_contents, record_file_contents_to_string,
};
use tools::file_format::history::rev_summaries::{
    MAX_REV_SUMMARY_FILES, RevFileSummaryRecord, RevSummaryRecord, file_deltas_or_totals,
    rev_summary_path,
};
use tools::file_format::history::rev_token_index::{self, rev_token_index_path};
use tools::file_format::history::syntax_files::token_file_lines;
use tools::file_format::history::syntax_files_struct::{FileStructureHeader, FileStructureRow};
use tools::file_format::history::syntax_symdex::{SymdexHeader, SymdexRecord, symdex_file_path};
use tools::file_format::history::timeline_annotated::{
    self, EncodedFile, HyperLineData, PATH_UNCHANGED, RemovalMarker, encode_annotated,
    encode_annotated_from,
};
use tools::file_format::history::timeline_common::{
    ChangeKind, DetailRecordRef, FileSyntaxDelta, JournalVersionRef, TokenDeltaDetails,
    token_ref_set_insert,
};
use tools::file_format::history::timeline_files_delta::{
    FileDeltaDetailRecord, FileDeltaHeader, FileDeltaRecord,
};
use tools::file_format::history::timeline_future::{
    FutureDetailRecord, FutureHeader, FutureRecord,
};
use tools::file_format::history::timeline_tokens::{
    KEY_RULES_FILE, KeyRules, TokenDeltaDetailRecord, TokenDeltaRecord, TokenHeader,
    token_timeline_path,
};
use tools::git_notes::NotesWriter;
use tools::git_ops::{fast_import_git, history_compute_threads};
use tools::history_stop::{ENDED_EARLY_EXIT_CODE, STOPPED_EXIT_CODE, stop_requested};
use tools::hyperblame::backouts::{BackoutTargetResolver, find_backed_out};
use tools::hyperblame::consolidation::{
    IsoWeek, Summarize, consolidate_appended_by_week, fill_in_pred_revs, iso_week, line_iso_week,
    merge_journal_texts, merge_journal_versions, prepend_unconsolidated,
};
use tools::hyperblame::inference::{
    FileChangeInput, FileChangeKind, FileInference, InferenceConfig, PairingSupport, RemovedFate,
    TokenOrigin, diff_token_lines, infer_revision, is_content,
};
use tools::hyperblame::landing::{LandingDates, PushDates, commit_seconds, iso_seconds};
use tools::hyperblame::pairing::{
    Pairing, continuations, continued_kind, keeps_copy, keeps_rename,
};
use tools::hyperblame::renames::{self, SharedBlobs};
use tools::hyperblame::segments::{self, SPLIT_BYTES};
use tools::hyperblame::stats::compute_revision_stats;
use tools::hyperblame::token_counts::{
    CountedFile, add_tracked_counts, exact_totals, file_namespace, journal_sum,
};
use tools::source_mapping::{
    NOTES_BATCH_SIZE, NotesRefs, SourceMapping, notes_writer, point_branch_at,
    require_notes_for_existing_branch,
};
use tools::tree_sitter_support::cst_tokenizer::namespace_for_file;

/// A journal to write once we have the hex id of the commit's first parent: its
/// path, the first year its head keeps if it's a token journal (see
/// `write_journal`), and its contents given that id; see `FastImport`'s
/// `deferred`.
type DeferredJournal = (PathBuf, Option<i32>, Box<dyn FnOnce(&str) -> String>);

/// git-fast-import writing the timeline repo, and what we know of the tree of
/// the commit we're writing through it.
struct FastImport {
    child: Child,
    input: FastImportInput,
    output: FastImportOutput,
    /// The requests whose answers we haven't read yet, in order: the marks
    /// we've asked for the commit ids of (see `request_mark`), and the paths
    /// we've asked for the objects of (see `request_names`).
    unread: VecDeque<Unread>,
    /// Where to write the ids and paths of the trees and blobs the commits we
    /// write have at the paths they change (HISTORY_OBJECT_NAMES, which
    /// scripts/build-history.py gives us), for its repacks, which give them to
    /// git pack-objects rather than have it walk the commits' trees for them.
    names: Option<std::io::BufWriter<fs::File>>,
    /// The hex ids of the commits this run wrote whose answers we've read.
    mark_revs: HashMap<usize, String>,
    /// Their marks by their hex ids, and the last mark git fast-import wrote out
    /// (see `checkpoint`), so that we know which of the commits we wrote are
    /// on disk (see `on_disk`).
    rev_marks: HashMap<String, usize>,
    checkpointed: usize,
    cache: TreeCache,
    /// Journals to write once we have the hex id of the commit's first parent,
    /// given it (and if they're token journals, the first year their heads
    /// keep; see `write_journal`); see `prepend_journal_record`.
    deferred: Vec<DeferredJournal>,
    readers: DiskReaders,
    preds: PredCache,
    decoded: DecodedAnnotated,
    /// The bytes of blobs we've given it (see MAX_WRITTEN_BYTES in `main`),
    /// and by the top directory of their paths (ex: "tokens"), for the log.
    written: u64,
    written_by_dir: BTreeMap<String, u64>,
    phases: PhaseTimes,
}

/// What the main thread spent its time on, for the log.
#[derive(Clone, Copy)]
enum Phase {
    Compute,
    Read,
    Annotated,
    Future,
    FilesDelta,
    Tokens,
    Merge,
    Finish,
    Checkpoint,
}

const PHASE_NAMES: [&str; 9] = [
    "waiting on compute",
    "reading parents' files",
    "annotated files",
    "future journals",
    "files-delta journals",
    "token journals",
    "merges",
    "rev-summaries and notes",
    "checkpoints",
];

#[derive(Default)]
struct PhaseTimes {
    nanos: [u128; PHASE_NAMES.len()],
}

impl PhaseTimes {
    /// Add the time since `since` to `phase`, returning now.
    fn add(&mut self, phase: Phase, since: Instant) -> Instant {
        let now = Instant::now();
        self.nanos[phase as usize] += (now - since).as_nanos();
        now
    }

    fn describe(&self, total: std::time::Duration) -> String {
        let seconds = |nanos: u128| nanos as f64 / 1e9;
        let mut parts: Vec<String> = PHASE_NAMES
            .iter()
            .zip(self.nanos)
            .map(|(name, nanos)| format!("{} {:.1}s", name, seconds(nanos)))
            .collect();
        let other = total.as_nanos().saturating_sub(self.nanos.iter().sum());
        parts.push(format!("other {:.1}s", seconds(other)));
        parts.join(", ")
    }
}

/// A request to git fast-import whose answer we read later (see
/// `FastImport::unread`).
enum Unread {
    /// The id of the commit with this mark.
    Mark(usize),
    /// The object at this path of the commit being written (as `sanitize`
    /// writes it).
    Name(String),
}

impl FastImport {
    /// Read the answer to `unread`.
    fn read_answer(&mut self, unread: Unread) {
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        match unread {
            Unread::Mark(mark) => {
                self.rev_marks.insert(line.trim().to_string(), mark);
                self.mark_revs.insert(mark, line.trim().to_string());
            }
            // ("<mode> <type> <id>\t<path>", or "missing <path>" for a path
            // the commit deleted.)
            Unread::Name(path) => {
                if let (Some(names), Some(oid)) = (
                    self.names.as_mut(),
                    line.split_whitespace()
                        .nth(2)
                        .filter(|_| !line.starts_with("missing ")),
                ) {
                    writeln!(names, "{} {}", oid, path).unwrap();
                }
            }
        }
    }

    /// git fast-import's output, for reading its answers to the requests we've
    /// written, which this sends on to it first, after any answers to
    /// `request_mark` and `request_names` before them.
    fn output(&mut self) -> &mut FastImportOutput {
        self.input.flush().unwrap();
        while let Some(unread) = self.unread.pop_front() {
            self.read_answer(unread);
        }
        &mut self.output
    }

    /// If we're writing the objects' names (see `names`), ask for the objects
    /// at `paths`, which the commit being written changed, and at their
    /// directories, which the commit must not change after this, reading the
    /// answers later.  (git fast-import stores the trees then, to answer,
    /// rather than when the commit ends, and so it stores some twice.)
    fn request_names<'a>(&mut self, paths: impl Iterator<Item = &'a PathBuf>) {
        if self.names.is_none() {
            return;
        }
        let mut wanted = BTreeSet::new();
        for path in paths {
            let mut path = path.as_path();
            wanted.insert(path.to_path_buf());
            while let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
                if !wanted.insert(dir.to_path_buf()) {
                    break;
                }
                path = dir;
            }
        }
        for path in wanted {
            writeln!(self.input, "ls {}", quote_path(&path)).unwrap();
            self.unread
                .push_back(Unread::Name(sanitize(&path).into_owned()));
        }
    }

    /// Ask for the id of the commit with `mark`, which must have been
    /// terminated, without waiting for git fast-import to write it, which it
    /// does only once it has processed everything before.  `mark_rev` reads the
    /// answer.
    fn request_mark(&mut self, mark: usize) {
        writeln!(self.input, "get-mark :{}", mark).unwrap();
        // (So that it can answer while we go on.)
        self.input.flush().unwrap();
        self.unread.push_back(Unread::Mark(mark));
    }

    /// Whether the commit with the hex id `rev` is on disk: one of an earlier
    /// run's, or one this run wrote by its last checkpoint.
    fn on_disk(&self, rev: &str) -> bool {
        self.rev_marks
            .get(rev)
            .is_none_or(|mark| *mark <= self.checkpointed)
    }

    /// The hex id of the commit with `mark`, which must have been requested,
    /// reading the answers to the requests before it, but not those after it,
    /// which git fast-import may not have got to yet.
    fn mark_rev(&mut self, mark: usize) -> String {
        if !self.mark_revs.contains_key(&mark) {
            self.input.flush().unwrap();
        }
        while !self.mark_revs.contains_key(&mark) {
            let unread = self.unread.pop_front().expect("the mark was requested");
            self.read_answer(unread);
        }
        self.mark_revs[&mark].clone()
    }

    /// The hex id of `commit`, which if it's a mark must have been requested.
    fn commit_rev(&mut self, commit: &TimelineRepoCommit) -> String {
        match commit {
            TimelineRepoCommit::Commit(oid) => oid.to_string(),
            TimelineRepoCommit::Mark(mark) => self.mark_rev(*mark),
        }
    }

    /// The hex id of `commit` if we have it without waiting for git
    /// fast-import.
    fn known_commit_rev(&mut self, commit: &TimelineRepoCommit) -> Option<String> {
        let TimelineRepoCommit::Mark(mark) = commit else {
            return Some(commit.to_string());
        };
        if !self.mark_revs.contains_key(mark) {
            self.output.take_available();
            while !self.unread.is_empty() && self.output.has_line() {
                let unread = self.unread.pop_front().unwrap();
                self.read_answer(unread);
            }
        }
        self.mark_revs.get(mark).cloned()
    }

    /// Check that `path` isn't one of the journals we've put off writing, which
    /// we'd otherwise read or write out of order.
    fn check_not_deferred(&self, path: &Path) {
        assert!(
            !self
                .deferred
                .iter()
                .any(|(deferred, _, _)| deferred == path),
            "{} was used after its write was deferred",
            path.display()
        );
    }

    /// Close git fast-import's input once it has everything we wrote, and wait
    /// for it to exit.
    fn finish(&mut self) -> std::process::ExitStatus {
        self.input.finish().unwrap();
        let status = self.child.wait().unwrap();
        // (The answers it wrote before it exited.)
        if status.success() {
            while let Some(unread) = self.unread.pop_front() {
                self.read_answer(unread);
            }
        }
        if let Some(names) = self.names.as_mut() {
            names.flush().unwrap();
        }
        status
    }
}

/// The contents of paths in the first parent of the commit being written, from
/// what we wrote to them and read from them, carried over from each commit to
/// its child when that's the next commit we write, as it almost always is.  So
/// a revision rarely needs to read its parent's annotated files and journals
/// back through git fast-import, which answers each request only after it has
/// processed everything we sent before it, making us and it take turns: when
/// building 2 years of firefox history, the main thread spent 80% of its time
/// waiting on it, and it spent over 40% of its time on our reads.
///
/// What the entries don't have is mostly paths the run hasn't touched yet (ex:
/// the journals of tokens it hasn't seen), which the parent has the same
/// version of as `base`, a commit on disk which the cache started from, and
/// which `DiskReaders` read from it without waiting on git fast-import.
///
/// All changes to the commit being written must go through `write_inline_blob`,
/// `write_existing_blob` and `delete_path`, which record them in `pending`.
#[derive(Default)]
struct TreeCache {
    /// The first parent of the commit being written, which `entries` describe.
    parent: Option<TimelineRepoCommit>,
    entries: HashMap<PathBuf, CachedPath>,
    /// The total size of the blobs in `entries`.
    bytes: usize,
    /// The paths the commit being written has changed, with their new contents
    /// if we know them.
    pending: HashMap<PathBuf, Option<CachedPath>>,
    /// A commit on disk which `parent` descends from through commits we wrote
    /// (or is), if we know of one, and the paths they changed, so that the
    /// parent has the same version of every other path.
    base: Option<Oid>,
    changed: HashSet<PathBuf>,
    hits: usize,
    misses: usize,
    clears: usize,
    disk_reads: usize,
    fast_import_reads: usize,
}

#[derive(Clone)]
enum CachedPath {
    Blob(Rc<[u8]>),
    Missing,
}

/// How much blob data `TreeCache` holds before we clear it (which is simpler
/// than tracking use, and it quickly fills with the hot paths again).
const TREE_CACHE_MAX_BYTES: usize = 8 << 30;

impl TreeCache {
    /// Whether the entries describe `parent`.
    fn describes(&self, parent: Option<&TimelineRepoCommit>) -> bool {
        parent.is_some() && self.parent.as_ref() == parent
    }

    /// Start writing a commit whose first parent is `parent`, whose id is
    /// `on_disk` if it's on disk (which only matters if the entries don't
    /// describe it).
    fn begin(&mut self, parent: Option<&TimelineRepoCommit>, on_disk: Option<Oid>) {
        assert!(self.pending.is_empty());
        if !self.describes(parent) {
            self.entries.clear();
            self.bytes = 0;
            self.base = on_disk;
            self.changed.clear();
        }
        self.parent = parent.copied();
    }

    /// Finish writing the commit with mark `mark`, which becomes the parent the
    /// entries describe.  Returns whether that cleared the entries, after which
    /// the caller should `rebase` (once the commit is on disk), since the
    /// entries were the only versions of `changed` we could read without asking
    /// git fast-import: in the full firefox reblame, a chunk read 633,255 paths
    /// through it after a clear, and took 36 minutes rather than ~6.
    fn end(&mut self, mark: usize) -> bool {
        for (path, change) in self.pending.drain() {
            if self.base.is_some() {
                self.changed.insert(path.clone());
            }
            let old = match change {
                Some(contents) => {
                    if let CachedPath::Blob(blob) = &contents {
                        self.bytes += blob.len();
                    }
                    self.entries.insert(path, contents)
                }
                None => self.entries.remove(&path),
            };
            if let Some(CachedPath::Blob(blob)) = old {
                self.bytes -= blob.len();
            }
        }
        self.parent = Some(TimelineRepoCommit::Mark(mark));
        if self.bytes > TREE_CACHE_MAX_BYTES {
            self.entries.clear();
            self.bytes = 0;
            self.clears += 1;
            return true;
        }
        false
    }

    /// Make `base`, the parent (which must now be on disk), the base.
    fn rebase(&mut self, base: Oid) {
        self.base = Some(base);
        self.changed.clear();
    }

    /// Whether a read from `from` sees the entries (as opposed to a change the
    /// commit being written made, or another commit).
    fn reads_parent(&self, from: ReadFrom, path: &Path) -> bool {
        match from {
            ReadFrom::Active => !self.pending.contains_key(path),
            ReadFrom::Commit(commit) => self.parent.as_ref() == Some(commit),
        }
    }

    /// The commit on disk with the same version of `path` as `from`, if any.
    fn on_disk(&self, from: ReadFrom, path: &Path) -> Option<Oid> {
        self.base
            .filter(|_| self.reads_parent(from, path) && !self.changed.contains(path))
    }

    /// The contents of `path` read from `from`, if we know them: `Some(None)`
    /// means the path doesn't exist.
    fn get(&mut self, from: ReadFrom, path: &Path) -> Option<Option<Rc<[u8]>>> {
        let found = match from {
            ReadFrom::Active => match self.pending.get(path) {
                Some(change) => change.as_ref(),
                None => self.entries.get(path),
            },
            ReadFrom::Commit(_) if self.reads_parent(from, path) => self.entries.get(path),
            ReadFrom::Commit(_) => None,
        };
        let found = found.map(|contents| match contents {
            CachedPath::Blob(blob) => Some(blob.clone()),
            CachedPath::Missing => None,
        });
        if found.is_some() {
            self.hits += 1;
        } else {
            self.misses += 1;
        }
        found
    }

    /// Record the contents of `path` read from `from`.
    fn note_read(&mut self, from: ReadFrom, path: &Path, blob: Option<&Rc<[u8]>>) {
        if !self.reads_parent(from, path) {
            return;
        }
        let contents = match blob {
            Some(blob) => {
                self.bytes += blob.len();
                CachedPath::Blob(blob.clone())
            }
            None => CachedPath::Missing,
        };
        if let Some(CachedPath::Blob(old)) = self.entries.insert(path.to_path_buf(), contents) {
            self.bytes -= old.len();
        }
    }
}

/// How many `DiskReaders` threads read at once.
const DISK_READER_THREADS: usize = 8;

/// A disk reader thread's requests (a commit and paths in it) and answers (the
/// paths' blobs, if any, or None if the commit isn't on disk); see
/// `DiskReaders`.
type DiskReaderThread = (
    Sender<(Oid, Vec<PathBuf>)>,
    Receiver<Option<Vec<Option<Vec<u8>>>>>,
);

/// Threads which read paths from commits on disk with git2, for `TreeCache`.
/// Reading through git fast-import took as long, but meant waiting for it to
/// catch up, and it was usually the busier of us.
struct DiskReaders {
    /// Each thread's requests and answers.
    threads: Vec<DiskReaderThread>,
}

impl DiskReaders {
    fn new(repo_path: &Path) -> Self {
        let threads = (0..DISK_READER_THREADS)
            .map(|_| {
                let (request_sender, requests) = channel::<(Oid, Vec<PathBuf>)>();
                let (answer_sender, answers) = channel();
                let repo_path = repo_path.to_path_buf();
                thread::spawn(move || {
                    let repo = Repository::open(&repo_path).unwrap();
                    for (commit, paths) in requests {
                        // (A commit git fast-import hasn't written out yet.)
                        let Ok(commit) = repo.find_commit(commit) else {
                            if answer_sender.send(None).is_err() {
                                break;
                            }
                            continue;
                        };
                        let tree = commit.tree().unwrap();
                        let blobs = paths
                            .iter()
                            .map(|path| match tree.get_path(path) {
                                Ok(entry) => {
                                    Some(repo.find_blob(entry.id()).unwrap().content().to_vec())
                                }
                                Err(e) if e.code() == git2::ErrorCode::NotFound => None,
                                Err(e) => panic!("failed to read {}: {}", path.display(), e),
                            })
                            .collect();
                        if answer_sender.send(Some(blobs)).is_err() {
                            break;
                        }
                    }
                });
                (request_sender, answers)
            })
            .collect();
        DiskReaders { threads }
    }

    /// Start reading `paths` from `commit`, returning how many threads are
    /// reading them, for `finish`.
    fn start(&self, commit: Oid, paths: &[PathBuf]) -> usize {
        let per_thread = paths.len().div_ceil(self.threads.len()).max(1);
        let mut started = 0;
        for (chunk, (requests, _)) in paths.chunks(per_thread).zip(&self.threads) {
            requests.send((commit, chunk.to_vec())).unwrap();
            started += 1;
        }
        started
    }

    /// The contents of the paths of the last `start`, in order, `None` for
    /// those which don't exist, or None if its commit isn't on disk.
    fn try_finish(&self, started: usize) -> Option<Vec<Option<Vec<u8>>>> {
        let answers: Vec<Option<Vec<Option<Vec<u8>>>>> = self.threads[..started]
            .iter()
            .map(|(_, answers)| answers.recv().expect("a disk reader thread failed"))
            .collect();
        answers
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .map(|answers| answers.into_iter().flatten().collect())
    }

    /// `try_finish` for a commit which is on disk.
    fn finish(&self, started: usize) -> Vec<Option<Vec<u8>>> {
        self.try_finish(started)
            .expect("the commit to read from is on disk")
    }

    /// The contents of `paths` in `commit`, in order, `None` for those which
    /// don't exist, if the commit is on disk.
    fn try_read(&self, commit: Oid, paths: &[PathBuf]) -> Option<Vec<Option<Vec<u8>>>> {
        let started = self.start(commit, paths);
        self.try_finish(started)
    }
}

/// Starts the git-fast-import subcommand, to which data
/// is fed for adding to the blame repo. Refer to
/// https://git-scm.com/docs/git-fast-import for detailed
/// documentation on git-fast-import.
fn start_fast_import(git_repo: &Repository) -> FastImport {
    // Note that we use the `--force` flag here, because there
    // are cases where the blame repo branch we're building was
    // initialized from some other branch (e.g. gecko-dev beta
    // being initialized from gecko-dev master) just to take
    // advantage of work already done (the commits shared between
    // beta and master). After writing the new blame information
    // (for beta) the new branch head (beta) is not going to be a
    // a descendant of the original (master), and we need `--force`
    // to make git-fast-import allow that.
    let mut child = fast_import_git()
        // We rewrite big files (ex: journals) a lot, and compressing them was
        // half of git fast-import's time in the full firefox reblame, but even
        // the fastest zlib level only made them a quarter smaller.  So it just
        // stores them, which made 4,000 recent firefox revisions 45% faster,
        // and scripts/build-history.py's repacks compress them.
        .arg("-c")
        .arg("core.compression=0")
        // git fast-import tries to delta each blob against the previous blob it
        // was given, which for us is almost always a different file, so that's
        // mostly wasted time, and reading the blobs back means resolving the
        // deltas which do work out.  So blobs over 1k are stored whole (the
        // option is `core.bigFileThreshold`, since fast-import's
        // --big-file-threshold is ignored as of git 2.55), and repacking deltas
        // them: on a firefox window, this made build-timeline-tree 22% faster,
        // and what it wrote twice as big until it's repacked.
        .arg("-c")
        .arg("core.bigFileThreshold=1k")
        // Objects aren't looked up in the repo's packs (from earlier chunks,
        // dozens of which can be waiting for the background repacks) before
        // they're stored, since they're nearly all new: looking took 20% of
        // git fast-import's time in the 10-year firefox reblame.  (An object
        // the repo has gets stored again, which a repack drops; see
        // nix/mozsearch/git-fast-import-lookup-packs.patch.)
        .arg("-c")
        .arg("fastimport.lookupPacks=false")
        .arg("fast-import")
        .arg("--force")
        .arg("--quiet")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .current_dir(git_repo.path())
        .spawn()
        .unwrap();
    let input = FastImportInput::new(child.stdin.take().unwrap());
    let output = FastImportOutput::new(child.stdout.take().unwrap());
    FastImport {
        child,
        input,
        output,
        unread: VecDeque::new(),
        names: env::var_os("HISTORY_OBJECT_NAMES").map(|path| {
            std::io::BufWriter::new(
                fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .unwrap(),
            )
        }),
        mark_revs: HashMap::new(),
        rev_marks: HashMap::new(),
        checkpointed: 0,
        cache: TreeCache::default(),
        deferred: vec![],
        readers: DiskReaders::new(git_repo.path()),
        preds: PredCache::default(),
        decoded: DecodedAnnotated::default(),
        written: 0,
        written_by_dir: BTreeMap::new(),
        phases: PhaseTimes::default(),
    }
}

/// When writing to a git-fast-import stream, we can insert temporary
/// names (called "marks") for commits as we create them. This allows
/// us to refer to them later in the stream without knowing the final
/// oid for that commit. This enum abstracts over that, so bits of code
/// can refer to a specific commit that is either pre-existing in the
/// blame repo (and for which we have an oid) or that was written
/// earlier in the stream (and has a mark).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TimelineRepoCommit {
    Commit(git2::Oid),
    Mark(usize),
}

impl fmt::Display for TimelineRepoCommit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Commit(oid) => write!(f, "{}", oid),
            // Mark-type commit references take the form :<idnum>
            Self::Mark(id) => write!(f, ":{}", id),
        }
    }
}

/// The timeline commit a previous run derived from `syntax_rev`, if any.  The
/// notes are keyed by source revision, so we check that the timeline commit was
/// derived from this syntax commit rather than another syntax commit for the
/// same source revision (ex: if the syntax repo was regenerated, or had a
/// commit left incomplete by a crash which was since replaced).
fn processed_timeline_commit(
    syntax_repo: &Repository,
    timeline_repo: &Repository,
    mapping: &SourceMapping,
    syntax_rev: Oid,
) -> Option<Oid> {
    let source_rev = syntax_commit_to_meta(&syntax_repo.find_commit(syntax_rev).ok()?).source_rev;
    let timeline_rev = mapping.lookup(timeline_repo, source_rev)?;
    let meta = timeline_commit_to_meta(&timeline_repo.find_commit(timeline_rev).ok()?);
    (meta.syntax_rev == syntax_rev).then_some(timeline_rev)
}

/// The timeline commits for syntax commits: those written by this run and
/// those written by previous runs.
struct TimelineCommits<'a> {
    syntax_repo: &'a Repository,
    timeline_repo: &'a Repository,
    mapping: SourceMapping,
    /// The commits written by this run and the processed parents of the first
    /// revisions it processes.
    known: HashMap<Oid, TimelineRepoCommit>,
}

impl TimelineCommits<'_> {
    fn get(&self, syntax_rev: Oid) -> Option<TimelineRepoCommit> {
        self.known.get(&syntax_rev).copied().or_else(|| {
            processed_timeline_commit(
                self.syntax_repo,
                self.timeline_repo,
                &self.mapping,
                syntax_rev,
            )
            .map(TimelineRepoCommit::Commit)
        })
    }
}

/// Where to read timeline repo data from.  Reading from the commit being
/// written (`Active`) gives the first parent's version of any path not yet
/// modified in it, since it starts out with the first parent's tree, and is
/// much cheaper than reading from the first parent itself, which makes
/// git-fast-import load the first parent's trees along the path again.
#[derive(Clone, Copy)]
enum ReadFrom<'a> {
    Active,
    Commit(&'a TimelineRepoCommit),
}

/// Quote a path with git-fast-import's C-style quoting, which is required when
/// reading from the active commit.
fn quote_path(path: &Path) -> String {
    let escaped = path
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('"', "\\\"");
    format!("\"{}\"", escaped)
}

/// Read the oid of the object at the given path in the given
/// commit. Returns None if there is no such object.
/// Documentation for the fast-import command used is at
/// https://git-scm.com/docs/git-fast-import#Documentation/git-fast-import.txt-Readingfromanamedtree
fn read_path_oid(import_helper: &mut FastImport, from: ReadFrom, path: &Path) -> Option<String> {
    let input = &mut import_helper.input;
    match from {
        ReadFrom::Active => writeln!(input, "ls {}", quote_path(path)),
        ReadFrom::Commit(commit) => writeln!(input, "ls {} {}", commit, sanitize(path)),
    }
    .unwrap();
    read_ls_response(import_helper.output())
}

/// Read git fast-import's answer to an `ls`.
fn read_ls_response(reader: &mut impl BufRead) -> Option<String> {
    let mut result = String::new();
    reader.read_line(&mut result).unwrap();
    // result will be of format
    //   <mode> SP ('blob' | 'tree' | 'commit') SP <dataref> HT <path> LF
    // where SP is a single space, HT is a tab character, and LF is the end of line.
    // We just want to extract the <dataref> piece which is the git oid of the
    // object we care about.
    // If the path doesn't exist, the response will instead be
    //   'missing' SP <path> LF
    // and in that case we return None
    let mut tokens = result.split_ascii_whitespace();
    if tokens.next()? == "missing" {
        return None;
    }
    tokens.nth(1).map(str::to_string)
}

/// Return the contents of the object with the given oid.
/// Documentation for the fast-import command used is at
/// https://git-scm.com/docs/git-fast-import#_cat_blob
fn read_blob(import_helper: &mut FastImport, oid: &str) -> Vec<u8> {
    writeln!(import_helper.input, "cat-blob {}", oid).unwrap();
    read_cat_blob_response(import_helper.output())
}

/// Read git fast-import's answer to a `cat-blob`.
fn read_cat_blob_response(reader: &mut impl BufRead) -> Vec<u8> {
    let mut description = String::new();
    reader.read_line(&mut description).unwrap();
    // description will be of the format:
    //   <sha1> SP 'blob' SP <size> LF
    let size: usize = description
        .split_ascii_whitespace()
        .nth(2)
        .unwrap()
        .parse()
        .unwrap();
    // The stream will now have <size> bytes of content followed
    // by a LF character that we want to discard. So we read size+1
    // bytes and then trim off the LF
    let mut blob = Vec::with_capacity(size + 1);
    reader
        .take((size + 1) as u64)
        .read_to_end(&mut blob)
        .unwrap();
    blob.truncate(size);
    blob
}

/// Return the contents of the object at the given path in the
/// given commit. Returns None if there is no such object.
fn read_path_blob(import_helper: &mut FastImport, from: ReadFrom, path: &Path) -> Option<Rc<[u8]>> {
    if matches!(from, ReadFrom::Active) {
        import_helper.check_not_deferred(path);
    }
    if let Some(found) = import_helper.cache.get(from, path) {
        return found;
    }
    let blob = match import_helper.cache.on_disk(from, path) {
        Some(commit) => {
            import_helper.cache.disk_reads += 1;
            let readers = &import_helper.readers;
            let started = readers.start(commit, &[path.to_path_buf()]);
            readers.finish(started).pop().unwrap().map(Rc::from)
        }
        None => {
            import_helper.cache.fast_import_reads += 1;
            read_path_oid(import_helper, from, path)
                .map(|oid| Rc::from(read_blob(import_helper, &oid)))
        }
    };
    import_helper.cache.note_read(from, path, blob.as_ref());
    blob
}

/// Read the first parent's version of each of `paths` that the cache doesn't
/// have: from disk where we can (see `TreeCache`), and otherwise asking git
/// fast-import about many at once, so that we wait for it to catch up once per
/// batch rather than once per path.  This must be done before the commit being
/// written changes anything.
fn prefetch_parent_paths(import_helper: &mut FastImport, paths: Vec<PathBuf>) {
    // (The batches keep how many answers git fast-import has to write before
    // we read them small.)
    const MAX_BATCH_PATHS: usize = 64;
    const MAX_BATCH_BYTES: usize = 16 * 1024;

    assert!(import_helper.cache.pending.is_empty());
    let mut missing: Vec<PathBuf> = paths
        .into_iter()
        .filter(|path| !import_helper.cache.entries.contains_key(path))
        .collect();
    missing.sort();
    missing.dedup();
    let cache = &mut import_helper.cache;
    let (on_disk, missing): (Vec<PathBuf>, Vec<PathBuf>) = missing
        .into_iter()
        .partition(|path| cache.on_disk(ReadFrom::Active, path).is_some());
    cache.disk_reads += on_disk.len();
    cache.fast_import_reads += missing.len();
    // (The threads read from disk while we wait on git fast-import.)
    let started = match cache.base {
        Some(base) => import_helper.readers.start(base, &on_disk),
        None => 0,
    };

    let mut rest = &missing[..];
    while !rest.is_empty() {
        let mut len = 0;
        let mut bytes = 0;
        while len < rest.len() && len < MAX_BATCH_PATHS && bytes < MAX_BATCH_BYTES {
            bytes += rest[len].as_os_str().len();
            len += 1;
        }
        let (batch, remaining) = rest.split_at(len);
        rest = remaining;

        let requests: String = batch
            .iter()
            .map(|path| format!("ls {}\n", quote_path(path)))
            .collect();
        import_helper.input.write_all(requests.as_bytes()).unwrap();
        let reader = import_helper.output();
        let oids: Vec<Option<String>> = batch.iter().map(|_| read_ls_response(reader)).collect();
        let requests: String = oids
            .iter()
            .flatten()
            .map(|oid| format!("cat-blob {}\n", oid))
            .collect();
        import_helper.input.write_all(requests.as_bytes()).unwrap();
        let reader = import_helper.output();
        let blobs: Vec<Option<Rc<[u8]>>> = oids
            .iter()
            .map(|oid| {
                oid.as_ref()
                    .map(|_| Rc::from(read_cat_blob_response(reader)))
            })
            .collect();
        for (path, blob) in batch.iter().zip(blobs) {
            import_helper
                .cache
                .note_read(ReadFrom::Active, path, blob.as_ref());
        }
    }

    let blobs = import_helper.readers.finish(started);
    for (path, blob) in on_disk.iter().zip(blobs) {
        let blob: Option<Rc<[u8]>> = blob.map(Rc::from);
        import_helper
            .cache
            .note_read(ReadFrom::Active, path, blob.as_ref());
    }
}

fn write_inline_blob(import_helper: &mut FastImport, path: &Path, contents: &[u8]) {
    // For the inline data format documentation, refer to
    // https://git-scm.com/docs/git-fast-import#Documentation/git-fast-import.txt-Inlinedataformat
    // https://git-scm.com/docs/git-fast-import#Documentation/git-fast-import.txt-Exactbytecountformat
    import_helper.check_not_deferred(path);
    let import_stream = &mut import_helper.input;
    writeln!(import_stream, "M 100644 inline {}", sanitize(path)).unwrap();
    writeln!(import_stream, "data {}", contents.len()).unwrap();
    import_stream.write_all(contents).unwrap();
    import_helper.written += contents.len() as u64;
    let dir = path
        .components()
        .next()
        .map_or("", |dir| dir.as_os_str().to_str().unwrap_or(""));
    match import_helper.written_by_dir.get_mut(dir) {
        Some(bytes) => *bytes += contents.len() as u64,
        None => {
            import_helper
                .written_by_dir
                .insert(dir.to_string(), contents.len() as u64);
        }
    }
    // We skip the optional trailing LF character here since in practice it
    // wasn't particularly useful for debugging.
    import_helper.cache.pending.insert(
        path.to_path_buf(),
        Some(CachedPath::Blob(Rc::from(contents))),
    );
}

fn write_existing_blob(import_helper: &mut FastImport, path: &Path, oid: &str) {
    import_helper.check_not_deferred(path);
    writeln!(import_helper.input, "M 100644 {} {}", oid, sanitize(path)).unwrap();
    import_helper.cache.pending.insert(path.to_path_buf(), None);
}

fn delete_path(import_helper: &mut FastImport, path: &Path) {
    import_helper.check_not_deferred(path);
    writeln!(import_helper.input, "D {}", sanitize(path)).unwrap();
    import_helper
        .cache
        .pending
        .insert(path.to_path_buf(), Some(CachedPath::Missing));
}

/// Sanitizes a path into a format that git-fast-import wants.
fn sanitize(path: &Path) -> std::borrow::Cow<'_, str> {
    // Technically, I'm not sure what git-fast-import expects to happen with
    // non-unicode sequences in the path; the documentation is a bit unclear.
    // But in practice that hasn't come up yet.
    let mut result = path.to_string_lossy();
    if result.starts_with('"') || result.contains('\n') {
        // From git-fast-import documentation:
        // A path can use C-style string quoting; this is accepted
        // in all cases and mandatory if the filename starts with
        // double quote or contains LF. In C-style quoting, the complete
        // name should be surrounded with double quotes, and any LF,
        // backslash, or double quote characters must be escaped by
        // preceding them with a backslash.
        let escaped = result
            .replace("\\", "\\\\")
            // (LF must be written as `\n`; a backslash followed by an actual LF
            // would end the command line.)
            .replace("\n", "\\n")
            .replace("\"", "\\\"");
        result = std::borrow::Cow::Owned(format!(r#""{}""#, escaped));
    }
    result
}

/// Copies of files a revision doesn't change (see `unmodified_copy_source`):
/// an identical file is a copy, whether in its source's directory or not (by
/// the symdex); a changed one only if the revision's message says it copies;
/// and an unrelated one is an addition either way.
#[test]
fn test_unmodified_copies() {
    use tools::tree_sitter_support::cst_tokenizer::{
        default_profile_for_path, hypertokenize_with_profile,
    };

    let _ = env_logger::builder().is_test(true).try_init();
    let dir = std::env::temp_dir().join(format!("mozsearch-copies-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let repo = Repository::init_bare(&dir).unwrap();
    // (A syntax tree of sources: their token files, structure and symdex.)
    let syntax_tree = |sources: &[(&str, String)]| -> Oid {
        let mut blobs: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        let mut symdex: BTreeMap<String, Vec<SymdexRecord>> = BTreeMap::new();
        for (path, source) in sources {
            let profile = default_profile_for_path(Path::new(path)).unwrap();
            let tokenized = hypertokenize_with_profile(profile.clone(), source).unwrap();
            blobs.insert(
                format!("files/{}", path),
                tokenized.tokenized.join("\n").into_bytes(),
            );
            let header = FileStructureHeader {
                lang: Some(profile.lang.to_string()),
                namespace: Some(profile.namespace.to_string()),
                ..Default::default()
            };
            blobs.insert(
                format!("files-struct/{}", path),
                record_file_contents_to_string(&header, &tokenized.structure).into_bytes(),
            );
            for row in tokenized.structure {
                symdex
                    .entry(symdex_file_path(profile.namespace, &row.pretty))
                    .or_default()
                    .push(SymdexRecord {
                        file_row: row,
                        path: path.to_string(),
                    });
            }
        }
        for (path, mut records) in symdex {
            records.sort();
            blobs.insert(
                path,
                record_file_contents_to_string(&SymdexHeader {}, &records).into_bytes(),
            );
        }
        let empty = repo
            .find_tree(repo.treebuilder(None).unwrap().write().unwrap())
            .unwrap();
        let mut update = git2::build::TreeUpdateBuilder::new();
        for (path, contents) in &blobs {
            update.upsert(path, repo.blob(contents).unwrap(), git2::FileMode::Blob);
        }
        update.create_updated(&repo, &empty).unwrap()
    };
    let methods = |names: &[&str], body: &str| -> String {
        let mut source = String::from("#include \"Window.h\"\n\nnamespace mozilla {\n\n");
        for name in names {
            source.push_str(&format!(
                "void Window::{}(int aWidth, int aHeight) {{\n  // Resizes the window to the given size first.\n  mWidth = aWidth;\n  mHeight = aHeight;\n  {};\n}}\n\n",
                name, body
            ));
        }
        source.push_str("}  // namespace mozilla\n");
        source
    };
    let names = [
        "Open", "Close", "Resize", "Move", "Focus", "Blur", "Show", "Hide",
    ];
    let window = methods(&names, "Resize(aWidth, aHeight)");
    let parent_sources = vec![
        ("dom/Window.cpp", window.clone()),
        (
            "other/Unrelated.cpp",
            "int unrelated() { return 1; }\n".to_string(),
        ),
    ];
    // (The outer window's methods do something else after the same start.)
    let outer = methods(&names, "Notify(aWidth)");
    let other = methods(
        &[
            "Ping", "Pong", "Bounce", "Drop", "Catch", "Throw", "Spin", "Toss",
        ],
        "Count(aHeight)",
    )
    .replace("Window", "Gadget");
    // (A rewrite of the same methods, which only shares their names.)
    let mut rewrite = String::from("namespace mozilla {\n");
    for name in names {
        rewrite.push_str(&format!(
            "void Window::{}(int aWidth, int aHeight) {{\n  if (!mVisible) {{ return; }}\n  gfx::Rect rect = Bounds(aWidth, aHeight);\n  Dispatch(rect, kRepaintFlags | kSyncFlags);\n  NotifyObservers(\"window-{}\");\n}}\n",
            name,
            name.to_lowercase()
        ));
    }
    rewrite.push_str("}\n");
    let mut sources = parent_sources.clone();
    sources.extend([
        ("dom/WindowInner.cpp", window.clone()),
        ("gfx/WindowCopy.cpp", window.clone()),
        ("dom/WindowOuter.cpp", outer),
        ("dom/Gadget.cpp", other),
        ("widget/WindowRewrite.cpp", rewrite),
    ]);
    let sig = git2::Signature::new("t", "t@example.com", &git2::Time::new(0, 0)).unwrap();
    let parent_tree = repo.find_tree(syntax_tree(&parent_sources)).unwrap();
    let parent = repo
        .find_commit(
            repo.commit(None, &sig, &sig, "parent", &parent_tree, &[])
                .unwrap(),
        )
        .unwrap();
    let tree = repo.find_tree(syntax_tree(&sources)).unwrap();
    let commit = repo
        .find_commit(
            repo.commit(None, &sig, &sig, "child", &tree, &[&parent])
                .unwrap(),
        )
        .unwrap();

    let pairings = |message: &str| -> BTreeMap<String, (FileChangeKind, Option<String>)> {
        let RevisionChanges::Linear { files, .. } =
            preprocess_linear(&repo, &commit, &InferenceConfig::default(), message).unwrap()
        else {
            panic!("not linear");
        };
        files
            .into_iter()
            .map(|file| {
                (
                    file.new_path.unwrap_or_default(),
                    (file.kind, file.old_path),
                )
            })
            .collect()
    };
    let copy = |path: &str| (FileChangeKind::Copied, Some(path.to_string()));
    let added = (FileChangeKind::Added, None);

    let unhinted = pairings("Add window variants");
    // (The source is unchanged.)
    assert!(!unhinted.contains_key("dom/Window.cpp"));
    assert_eq!(unhinted["dom/WindowInner.cpp"], copy("dom/Window.cpp"));
    assert_eq!(unhinted["gfx/WindowCopy.cpp"], copy("dom/Window.cpp"));
    assert_eq!(unhinted["dom/WindowOuter.cpp"], added);
    assert_eq!(unhinted["dom/Gadget.cpp"], added);

    let hinted = pairings("Copy Window.cpp to WindowInner.cpp and WindowOuter.cpp");
    assert_eq!(hinted["dom/WindowInner.cpp"], copy("dom/Window.cpp"));
    assert_eq!(hinted["dom/WindowOuter.cpp"], copy("dom/Window.cpp"));
    assert_eq!(hinted["dom/Gadget.cpp"], added);
    // (Not even a copy which is then an addition: its tokens' origins are its
    // own.)
    assert_eq!(hinted["widget/WindowRewrite.cpp"], added);
    assert_eq!(unhinted["widget/WindowRewrite.cpp"], added);

    assert!(says_copies(
        "Bug 1416384 - Part 1: Copy nsGlobalWindow.{h,cpp} to ..."
    ));
    assert!(!says_copies(
        "Swap the GPU, RDD and VR actor source file names"
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_restore_backed_out_records() {
    use tools::file_format::history::timeline_annotated::HyperTokenRef;
    let line = |rev: &str, lineno: u32, pred: Option<(&str, u32)>| {
        let mut data = HyperLineData::new_introduced(rev, lineno);
        data.predecessor = pred.map(|(rev, lineno)| HyperTokenRef::new_unchanged_path(rev, lineno));
        data.serialize()
    };
    // `x = 1` (r0), backed out `x = 2` (A), intervening `x = 3` (I), and a
    // backout (B) of A making it `x = 1`, whose `1` B evolved from I's `3`.
    let base = vec![
        line("r0", 0, None),
        line("r0", 1, None),
        line("r0", 2, None),
        line("r0", 3, None),
    ];
    let mut lines = vec![
        line("r0", 0, None),
        line("r0", 1, None),
        line("r0", 2, None),
        line("B", 3, Some(("I", 3))),
    ];
    let backout_revs: BTreeSet<&str> = ["A", "B"].into_iter().collect();
    let intervening: HashSet<String> = ["I".to_string()].into_iter().collect();
    let aligned = vec![Some(1), Some(2), Some(3)];
    let (restored, unrestored) =
        restore_backed_out_records(&mut lines, &base, &aligned, &backout_revs, &intervening);
    assert_eq!(lines, base);
    assert_eq!(restored, BTreeSet::from([3]));
    assert_eq!(unrestored, 0);

    // But tokens an intervening revision introduced, or evolved, are its.
    let mut lines = vec![
        line("r0", 0, None),
        line("I", 1, None),
        line("r0", 2, None),
        line("I", 3, Some(("A", 3))),
    ];
    let expected = lines.clone();
    let (restored, unrestored) =
        restore_backed_out_records(&mut lines, &base, &aligned, &backout_revs, &intervening);
    assert_eq!(lines, expected);
    assert!(restored.is_empty());
    assert_eq!(unrestored, 0);
}

#[test]
fn test_parallel_map() {
    // (In order, whichever thread did each, and however long each took.)
    let items: Vec<u64> = (0..1000).collect();
    let squares = parallel_map(&items, |&n| {
        if n % 7 == 0 {
            std::thread::sleep(std::time::Duration::from_micros(50));
        }
        n * n
    });
    assert_eq!(squares, items.iter().map(|n| n * n).collect::<Vec<_>>());
    assert_eq!(parallel_map(&[] as &[u64], |&n| n), Vec::<u64>::new());
    assert_eq!(parallel_map(&[3u64], |&n| n + 1), vec![4]);
}

#[test]
fn test_sanitize() {
    let p1 = PathBuf::from("first/second/third");
    assert_eq!(sanitize(&p1), "first/second/third");
    let p2 = PathBuf::from(r#""starts/with/quote"#);
    assert_eq!(sanitize(&p2), r#""\"starts/with/quote""#);
    let p3 = PathBuf::from(r#"internal/quote/"/is/ok"#);
    assert_eq!(sanitize(&p3), r#"internal/quote/"/is/ok"#);
    let p4 = PathBuf::from("internal/lf/\n/needs/escaping");
    assert_eq!(sanitize(&p4), "\"internal/lf/\\n/needs/escaping\"");
}

fn annotated_path(path: &str) -> PathBuf {
    PathBuf::from(format!("annotated/{}", path))
}

fn future_path(path: &str) -> PathBuf {
    PathBuf::from(format!("future/{}.ndjson", path))
}

fn files_delta_path(path: &str) -> PathBuf {
    PathBuf::from(format!("files-delta/{}.ndjson", path))
}

// ## Compute thread logic

/// The results of processing a changed file in a non-merge revision.
struct FileChange {
    kind: FileChangeKind,
    /// The path of the file in the parent revision; None for added files except
    /// for copies which were downgraded to additions because most of their
    /// tokens were not copied, in which case tokens can still be `Unchanged`
    /// relative to this path.
    old_path: Option<String>,
    /// The path of the file in this revision; None for deleted files.
    new_path: Option<String>,
    inference: FileInference,
    delta: FileSyntaxDelta,
    /// For files written by a backout, the earlier version of the file to
    /// restore token records from.
    restore: Option<RestoreBase>,
}

/// The version of a file (at the same path) from before the revisions a backout
/// backs out.
struct RestoreBase {
    /// The parent of the earliest backed out revision which touched the file.
    syntax_rev: Oid,
    /// For each token in the backout's version of the file, the 1-based line
    /// number of the identical token in the earlier version, if any.
    aligned: Vec<Option<u32>>,
    /// The source revisions which landed between the earlier version and the
    /// backout, other than the backed out revisions.
    intervening: Arc<HashSet<String>>,
}

/// How a file in a merge commit relates to a specific parent.
enum ParentMapping {
    /// The file is identical to the file at `path` in the parent.
    Identical { path: String },
    /// For each token in the merge's version of the file, the 1-based line
    /// number of the unchanged token in the parent's file at `path`, if any.
    Diffed {
        path: String,
        unchanged: Vec<Option<u32>>,
    },
}

/// The results of processing a file that differs between a merge commit and
/// its first parent.
struct MergeFileChange {
    /// The path of the file in the merge commit; None if deleted relative to
    /// the first parent.
    new_path: Option<String>,
    /// The path of the file in the first parent if it was deleted or renamed.
    removed_path: Option<String>,
    /// The number of tokens in the file in the merge commit.
    num_tokens: u32,
    /// Parallel to the commit's parents.
    parents: Vec<Option<ParentMapping>>,
}

struct MergeChanges {
    files: Vec<MergeFileChange>,
    /// Paths whose physical/logical journals may differ between parents, and
    /// whether the path exists in the merge commit.
    candidate_paths: BTreeMap<String, bool>,
    /// How the merge changes tokens' instances against its first parent (see
    /// `token_counts`), for the records making up the difference with what its
    /// journals' unions bring (see `merge_token_journal`).
    token_changes: BTreeMap<String, i64>,
}

enum RevisionChanges {
    Linear {
        files: Vec<FileChange>,
        token_totals: BTreeMap<String, TokenDeltaDetails>,
    },
    Merge(MergeChanges),
}

struct TimelineData {
    meta: HistorySyntaxCommitMeta,
    /// When it landed (see `hyperblame::landing`), and its commit date if
    /// that's another time.
    iso_date: String,
    commit_date: Option<String>,
    unmapped_author: String,
    message: String,
    changes: RevisionChanges,
    /// The source revisions this revision backs out, earliest first.
    backed_out: Vec<String>,
}

fn subtree<'r>(repo: &'r Repository, root: &git2::Tree, name: &str) -> Option<git2::Tree<'r>> {
    root.get_path(Path::new(name))
        .ok()?
        .to_object(repo)
        .ok()?
        .peel_to_tree()
        .ok()
}

/// Big blobs (of at least 1 MiB, up to 4 GiB of them), shared by the threads
/// (see `renames::SharedBlobs`).  (HISTORY_SHARED_BLOB_MIN_BYTES and
/// HISTORY_SHARED_BLOB_BYTES are for tests.)
static SHARED_BLOBS: LazyLock<SharedBlobs> = LazyLock::new(|| {
    let bytes = |name: &str, default: usize| {
        env::var(name)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    SharedBlobs::new(
        bytes("HISTORY_SHARED_BLOB_MIN_BYTES", 1 << 20),
        bytes("HISTORY_SHARED_BLOB_BYTES", 4 << 30),
    )
});

fn blob_string(repo: &Repository, oid: Oid) -> String {
    SHARED_BLOBS
        .with_blob(repo, oid, |contents| {
            String::from_utf8_lossy(contents).into_owned()
        })
        .unwrap_or_default()
}

fn path_blob_string(repo: &Repository, tree: Option<&git2::Tree>, path: &str) -> Option<String> {
    let entry = tree?.get_path(Path::new(path)).ok()?;
    Some(blob_string(repo, entry.id()))
}

/// Load the set of symbol "pretty" identifiers from a "files-struct" file.
/// The parts of a "files-struct" file we care about.
#[derive(Default)]
struct FilesStruct {
    /// The namespace recorded in the header, if any.
    namespace: Option<String>,
    /// The set of symbol "pretty" identifiers.
    symbols: BTreeSet<String>,
    /// Whether the `searchfox-handler-moves` heuristic applies to the file
    /// (see `inference::infer_handler_moves`).
    handler_moves: bool,
}

fn load_files_struct(repo: &Repository, tree: Option<&git2::Tree>, path: &str) -> FilesStruct {
    let Some(contents) = path_blob_string(repo, tree, path) else {
        return FilesStruct::default();
    };
    let parsed: Option<(FileStructureHeader, Vec<FileStructureRow>)> =
        read_record_file_contents(contents.as_bytes());
    match parsed {
        Some((header, rows)) => FilesStruct {
            namespace: header.effective_namespace().map(str::to_string),
            symbols: rows.into_iter().map(|row| row.pretty).collect(),
            handler_moves: header.handler_moves,
        },
        None => FilesStruct::default(),
    }
}

/// The namespace for a file for inference purposes.  This comes from the
/// "files-struct" header when available because it accounts for language
/// overrides, falling back to the default for the path.
fn struct_namespace(path: &str, file_struct: &FilesStruct) -> String {
    file_struct
        .namespace
        .clone()
        .unwrap_or_else(|| namespace_for_file(Path::new(path)).to_string())
}

fn path_string(path: Option<&Path>) -> Option<String> {
    path.map(|p| p.to_string_lossy().into_owned())
}

fn diff_files_trees<'r>(
    repo: &'r Repository,
    old: Option<&git2::Tree>,
    new: Option<&git2::Tree>,
    find_similar: bool,
) -> Result<git2::Diff<'r>, git2::Error> {
    let mut diff = repo.diff_tree_to_tree(old, new, None)?;
    if find_similar {
        // (libgit2's, with its comparisons of files on threads for big diffs,
        // which are otherwise minutes of one thread's time; the machine's
        // other cores are mostly idle meanwhile.)
        let threads = thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(32);
        renames::find_similar_shared(
            repo,
            &mut diff,
            DiffFindOptions::new()
                .copies(true)
                .copy_threshold(30)
                .renames(true)
                .rename_threshold(30)
                .rename_limit(1000000)
                .break_rewrites(true)
                .break_rewrites_for_renames_only(true),
            threads,
            &SHARED_BLOBS,
        )?;
    }
    Ok(diff)
}

fn delta_kind(status: Delta) -> Option<FileChangeKind> {
    match status {
        Delta::Added => Some(FileChangeKind::Added),
        Delta::Deleted => Some(FileChangeKind::Deleted),
        Delta::Modified | Delta::Typechange => Some(FileChangeKind::Modified),
        Delta::Renamed => Some(FileChangeKind::Renamed),
        Delta::Copied => Some(FileChangeKind::Copied),
        _ => None,
    }
}

/// The fewest tokens an added file has for its copy from a file the revision
/// doesn't change to be looked for (see `unmodified_copy_source`): smaller
/// files are often the same as others without being their copies (ex: empty
/// `__init__.py`s, license files, tests' identical fixtures).
const MIN_UNMODIFIED_COPY_TOKENS: usize = 100;

/// The most of a revision's added files whose copies from files it doesn't
/// change are looked for (see `unmodified_copy_source`), ex: of a vendored
/// library's thousands.
const MAX_UNMODIFIED_COPY_FILES: usize = 500;

/// The most of an added file's symbols whose symdex files are read to find the
/// files that defined them (see `unmodified_copy_source`).
const MAX_COPY_SYMDEX_LOOKUPS: usize = 24;

/// The time preprocessing threads spent looking for copies from unchanged
/// files (see `unmodified_copy_source`), in nanoseconds, and for how many
/// added files, for `--pairings`.
static COPY_SEARCH_NANOS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static COPY_SEARCH_FILES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether a commit's message says it copies files (ex: "Copy
/// nsGlobalWindow.{h,cpp} to nsGlobalWindow{Inner,Outer}.{h,cpp}"), for
/// `unmodified_copy_source`.
fn says_copies(message: &str) -> bool {
    message.split(|c: char| !c.is_alphanumeric()).any(|word| {
        matches!(
            word.to_lowercase().as_str(),
            "copy"
                | "copies"
                | "copied"
                | "copying"
                | "duplicate"
                | "duplicated"
                | "fork"
                | "forked"
        )
    })
}

/// The source of an added file's copy from a file the revision doesn't change,
/// which libgit2's copy detection doesn't consider (copying only from changed
/// files, unless it compares every added file with every file, as git's
/// `--find-copies-harder` does): a file of the parent revision with its
/// extension, in its directory or which defined its symbols (some of them,
/// by the parent's symdex; ex: a class's methods, which a copy of its file
/// defines too), whose content is the same; or, if the commit's message says
/// it copies (see `says_copies`), the one which defined the most of them (at
/// least half of those looked up, and 2), if most of the added file's content
/// tokens are unchanged from it (as `keeps_copy` checks a copy's content, after
/// which a copy it makes an addition still has its unchanged tokens' origins
/// in its source, which shouldn't be a file which only shares its symbols'
/// names).  And whether it's the same.
#[allow(clippy::too_many_arguments)]
fn unmodified_copy_source(
    repo: &Repository,
    parent_root: &git2::Tree,
    parent_files: &git2::Tree,
    new_path: &str,
    new_id: Oid,
    new_lines: &[&str],
    namespace: &str,
    symbols: &BTreeSet<String>,
    copies_said: bool,
) -> Option<(String, bool)> {
    let path = Path::new(new_path);
    let extension = path.extension();
    let same_kind =
        |candidate: &str| candidate != new_path && Path::new(candidate).extension() == extension;
    let blob_at = |candidate: &str| {
        parent_files
            .get_path(Path::new(candidate))
            .ok()
            .filter(|entry| entry.kind() == Some(ObjectType::Blob))
            .map(|entry| entry.id())
    };

    // (Its directory's files.)
    let dir = path.parent().filter(|dir| !dir.as_os_str().is_empty());
    let dir_tree = match dir {
        Some(dir) => parent_files
            .get_path(dir)
            .ok()
            .and_then(|entry| entry.to_object(repo).ok())
            .and_then(|object| object.into_tree().ok()),
        None => Some(parent_files.clone()),
    };
    if let Some(dir_tree) = dir_tree {
        for entry in dir_tree.iter() {
            if entry.id() != new_id || entry.kind() != Some(ObjectType::Blob) {
                continue;
            }
            let Ok(name) = entry.name() else {
                continue;
            };
            let candidate = match dir {
                Some(dir) => format!("{}/{}", dir.to_string_lossy(), name),
                None => name.to_string(),
            };
            if same_kind(&candidate) {
                return Some((candidate, true));
            }
        }
    }

    // (The files which defined its symbols, by how many.)
    let step = symbols.len().div_ceil(MAX_COPY_SYMDEX_LOOKUPS).max(1);
    let looked_up: Vec<&String> = symbols.iter().step_by(step).collect();
    let mut definers: BTreeMap<String, usize> = BTreeMap::new();
    for pretty in &looked_up {
        let Some(contents) = path_blob_string(
            repo,
            Some(parent_root),
            &symdex_file_path(namespace, pretty),
        ) else {
            continue;
        };
        let parsed: Option<(SymdexHeader, Vec<SymdexRecord>)> =
            read_record_file_contents(contents.as_bytes());
        let Some((_, records)) = parsed else {
            continue;
        };
        let paths: BTreeSet<String> = records
            .into_iter()
            .map(|record| record.path)
            .filter(|candidate| same_kind(candidate))
            .collect();
        for candidate in paths {
            *definers.entry(candidate).or_default() += 1;
        }
    }
    // (The most shared first, then by path.)
    let mut ranked: Vec<(String, usize)> = definers.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    if let Some((candidate, _)) = ranked
        .iter()
        .find(|(candidate, _)| blob_at(candidate) == Some(new_id))
    {
        return Some((candidate.clone(), true));
    }
    match ranked.first() {
        Some((candidate, count)) if copies_said && *count >= 2 && *count * 2 >= looked_up.len() => {
            let old = path_blob_string(repo, Some(parent_files), candidate)?;
            // (Its content tokens, as `keeps_copy` counts them.)
            let unchanged = diff_token_lines(&token_file_lines(&old), new_lines)
                .iter()
                .map(|op| match op {
                    similar::DiffOp::Equal { new_index, len, .. } => new_lines
                        [*new_index..new_index + len]
                        .iter()
                        .filter(|line| is_content(line))
                        .count(),
                    _ => 0,
                })
                .sum::<usize>();
            let content = new_lines.iter().filter(|line| is_content(line)).count();
            (content > 0 && unchanged * 2 >= content).then(|| (candidate.clone(), false))
        }
        _ => None,
    }
}

/// Process a non-merge revision (including root revisions), whose source
/// commit's message is `message`.
fn preprocess_linear(
    repo: &Repository,
    commit: &git2::Commit,
    config: &InferenceConfig,
    message: &str,
) -> Result<RevisionChanges, git2::Error> {
    let cur_root = commit.tree()?;
    let cur_files = subtree(repo, &cur_root, "files");
    let cur_structs = subtree(repo, &cur_root, "files-struct");
    let parent_root = match commit.parents().next() {
        Some(parent) => Some(parent.tree()?),
        None => None,
    };
    let parent_files = parent_root.as_ref().and_then(|r| subtree(repo, r, "files"));
    let parent_structs = parent_root
        .as_ref()
        .and_then(|r| subtree(repo, r, "files-struct"));

    struct Pending {
        kind: FileChangeKind,
        /// The path in the parent revision.  Usually None for added files, but
        /// see the copy downgrade logic below.
        old_path: Option<String>,
        new_path: Option<String>,
        old_contents: String,
        new_contents: String,
        /// The new file's blob, for `unmodified_copy_source`.
        new_id: Oid,
        old_struct: FilesStruct,
        new_struct: FilesStruct,
        /// The namespace for inference purposes.  This comes from the
        /// "files-struct" header when available because it accounts for
        /// language overrides, falling back to the default for the path.
        namespace: String,
    }

    fn inputs_for(pending: &[Pending]) -> Vec<FileChangeInput<'_>> {
        pending
            .iter()
            .map(|p| FileChangeInput {
                kind: p.kind,
                namespace: &p.namespace,
                old_lines: token_file_lines(&p.old_contents),
                new_lines: token_file_lines(&p.new_contents),
                // (The old version's: the heuristic follows what it loses.)
                handler_moves: p.old_struct.handler_moves,
            })
            .collect()
    }

    let diff = diff_files_trees(repo, parent_files.as_ref(), cur_files.as_ref(), true)?;
    let mut pending = vec![];
    for delta in diff.deltas() {
        let Some(kind) = delta_kind(delta.status()) else {
            continue;
        };
        let old_path = match kind {
            FileChangeKind::Added => None,
            _ => path_string(delta.old_file().path()),
        };
        let new_path = match kind {
            FileChangeKind::Deleted => None,
            _ => path_string(delta.new_file().path()),
        };
        let old_struct = match &old_path {
            Some(path) => load_files_struct(repo, parent_structs.as_ref(), path),
            None => FilesStruct::default(),
        };
        let new_struct = match &new_path {
            Some(path) => load_files_struct(repo, cur_structs.as_ref(), path),
            None => FilesStruct::default(),
        };
        let namespace = new_struct
            .namespace
            .clone()
            .or_else(|| old_struct.namespace.clone())
            .unwrap_or_else(|| {
                let path = new_path.as_deref().or(old_path.as_deref()).unwrap();
                namespace_for_file(Path::new(path)).to_string()
            });
        pending.push(Pending {
            kind,
            old_struct,
            new_struct,
            namespace,
            old_contents: match old_path {
                Some(_) => blob_string(repo, delta.old_file().id()),
                None => String::new(),
            },
            new_contents: match new_path {
                Some(_) => blob_string(repo, delta.new_file().id()),
                None => String::new(),
            },
            new_id: delta.new_file().id(),
            old_path,
            new_path,
        });
    }

    // Copies of files the revision doesn't change (see
    // `unmodified_copy_source`), which are then copies as libgit2's are: the
    // checks below keep them only if most of their content was copied.
    if let (Some(parent_root), Some(parent_files)) = (&parent_root, &parent_files) {
        let copies_said = says_copies(message);
        let added: Vec<usize> = pending
            .iter()
            .enumerate()
            .filter(|(_, p)| {
                p.kind == FileChangeKind::Added
                    && token_file_lines(&p.new_contents).len() >= MIN_UNMODIFIED_COPY_TOKENS
            })
            .map(|(idx, _)| idx)
            .take(MAX_UNMODIFIED_COPY_FILES)
            .collect();
        let searching = Instant::now();
        COPY_SEARCH_FILES.fetch_add(added.len() as u64, std::sync::atomic::Ordering::Relaxed);
        for idx in added {
            let p = &pending[idx];
            let new_path = p.new_path.clone().unwrap_or_default();
            let Some((source, same)) = unmodified_copy_source(
                repo,
                parent_root,
                parent_files,
                &new_path,
                p.new_id,
                &token_file_lines(&p.new_contents),
                &p.namespace,
                &p.new_struct.symbols,
                copies_said,
            ) else {
                continue;
            };
            info!(
                "Copy of unchanged {} -> {} ({})",
                source,
                new_path,
                if same {
                    "the same content"
                } else {
                    "the message says it copies"
                }
            );
            let old_contents =
                path_blob_string(repo, Some(parent_files), &source).unwrap_or_default();
            let old_struct = load_files_struct(repo, parent_structs.as_ref(), &source);
            let p = &mut pending[idx];
            p.kind = FileChangeKind::Copied;
            p.old_contents = old_contents;
            p.old_struct = old_struct;
            p.old_path = Some(source);
        }
        COPY_SEARCH_NANOS.fetch_add(
            searching.elapsed().as_nanos() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    let mut inferences = infer_revision(&inputs_for(&pending), config);
    // (Copies' too, for choosing renames below.)
    let supports: Vec<Option<PairingSupport>> = inputs_for(&pending)
        .iter()
        .zip(&inferences)
        .enumerate()
        .map(|(idx, (input, inference))| {
            matches!(input.kind, FileChangeKind::Renamed | FileChangeKind::Copied)
                .then(|| PairingSupport::compute(idx, input, inference))
        })
        .collect();

    // One rename per deleted file (see `pairing::continuations`): the others
    // are copies.
    let pairings: Vec<Pairing> = pending
        .iter()
        .zip(&supports)
        .map(|(p, support)| Pairing {
            kind: p.kind,
            old_path: p.old_path.as_deref(),
            new_path: p.new_path.as_deref(),
            support: support.as_ref(),
        })
        .collect();
    let best_renames = continuations(&pairings);
    let kinds: Vec<FileChangeKind> = pairings
        .iter()
        .enumerate()
        .map(|(idx, pairing)| continued_kind(idx, pairing, &best_renames))
        .collect();
    drop(pairings);
    let new_paths: Vec<String> = pending
        .iter()
        .map(|p| p.new_path.clone().unwrap_or_default())
        .collect();
    let mut changed = false;
    for (idx, (p, kind)) in pending.iter_mut().zip(kinds).enumerate() {
        if p.kind == kind {
            continue;
        }
        let old_path = p.old_path.as_deref().unwrap_or_default();
        let best_idx = best_renames[old_path];
        match kind {
            FileChangeKind::Copied => info!(
                "Treating rename {} -> {} as a copy because {} continues it",
                old_path, new_paths[idx], new_paths[best_idx]
            ),
            _ => info!(
                "Treating copy {} -> {} as the rename because it has clearly the most of its content",
                old_path, new_paths[idx]
            ),
        }
        p.kind = kind;
        changed = true;
    }

    // Only keep renames whose content supports them (see
    // `MIN_RENAME_CONTENT_SIMILARITY`).  Splitting a rename into a deletion and
    // an addition means the old file's tokens become potential move sources for
    // every file, so we need to re-run the inference.  Any real shared content
    // (ex: a large comment) can still be found as moved.
    let mut split = vec![];
    for (p, support) in pending.iter_mut().zip(&supports) {
        let Some(support) = support else {
            continue;
        };
        if p.kind != FileChangeKind::Renamed {
            continue;
        }
        let similarity = support.similarity();
        let keep = keeps_rename(support);
        info!(
            "{} {} -> {}: {:?} similarity {:?}",
            if keep {
                "Keeping rename"
            } else {
                "Splitting rename"
            },
            p.old_path.as_deref().unwrap_or_default(),
            p.new_path.as_deref().unwrap_or_default(),
            support,
            similarity
        );
        if !keep {
            let old_path = p.old_path.take().unwrap();
            let old_struct = std::mem::take(&mut p.old_struct);
            split.push(Pending {
                kind: FileChangeKind::Deleted,
                namespace: struct_namespace(&old_path, &old_struct),
                old_path: Some(old_path),
                new_path: None,
                old_contents: std::mem::take(&mut p.old_contents),
                new_contents: String::new(),
                new_id: Oid::ZERO_SHA1,
                old_struct,
                new_struct: FilesStruct::default(),
            });
            p.kind = FileChangeKind::Added;
            p.namespace = struct_namespace(p.new_path.as_deref().unwrap(), &p.new_struct);
        }
    }
    if changed || !split.is_empty() {
        pending.extend(split);
        inferences = infer_revision(&inputs_for(&pending), config);
    }

    // git's copy detection is similarity based, so a new file which was split
    // out of an existing file (and which the inference determined was mainly
    // moved tokens) or which just shares boilerplate with an existing file can
    // be detected as a copy.  For the purposes of the file-level history
    // (sentinel, files-delta, symbol changes) we only want to treat the file as
    // a copy if the majority of its content (see `PairingSupport`) was actually
    // copied, otherwise it's a new file.  Note that the token origins still
    // reference the copy source for the tokens that were copied (but for its
    // boilerplate, which is only its own file's unless it's a verbatim copy;
    // see inference's `detach_foreign_boilerplate`).
    let downgrade: Vec<bool> = inputs_for(&pending)
        .iter()
        .zip(&inferences)
        .enumerate()
        .map(|(idx, (input, inference))| {
            if input.kind != FileChangeKind::Copied {
                return false;
            }
            let support = PairingSupport::compute(idx, input, inference);
            let keep = keeps_copy(&support);
            info!(
                "{} {} -> {}: {:?}",
                if keep {
                    "Keeping copy"
                } else {
                    "Downgrading copy"
                },
                pending[idx].old_path.as_deref().unwrap_or_default(),
                pending[idx].new_path.as_deref().unwrap_or_default(),
                support
            );
            !keep
        })
        .collect();
    for (p, downgrade) in pending.iter_mut().zip(downgrade) {
        if downgrade {
            p.kind = FileChangeKind::Added;
        }
    }
    let inputs = inputs_for(&pending);

    let old_symbols: Vec<BTreeSet<String>> = pending
        .iter()
        .map(|p| match p.kind {
            // (Downgraded copies are `Added` but still have an `old_path`.)
            FileChangeKind::Added => BTreeSet::new(),
            _ => p.old_struct.symbols.clone(),
        })
        .collect();
    let new_symbols: Vec<BTreeSet<String>> = pending
        .iter()
        .map(|p| p.new_struct.symbols.clone())
        .collect();
    let old_paths: Vec<Option<&str>> = pending
        .iter()
        .map(|p| match p.kind {
            FileChangeKind::Added => None,
            _ => p.old_path.as_deref(),
        })
        .collect();
    let new_paths: Vec<Option<&str>> = pending.iter().map(|p| p.new_path.as_deref()).collect();
    let mut stats = compute_revision_stats(
        config.key_rules,
        &inputs,
        &inferences,
        &old_symbols,
        &new_symbols,
        &old_paths,
        &new_paths,
    );
    drop(old_paths);
    drop(new_paths);
    drop(inputs);

    // The token journals' records change their tokens' instances by exactly
    // as much as the files do (see `token_counts::exact_totals`): each file's
    // old version (in its own namespace) unless it stays (an addition, or a
    // copy's source), and its new version.
    let old_namespaces: Vec<Option<String>> = pending
        .iter()
        .map(|p| match (p.kind, &p.old_path) {
            (
                FileChangeKind::Modified | FileChangeKind::Renamed | FileChangeKind::Deleted,
                Some(path),
            ) => Some(struct_namespace(path, &p.old_struct)),
            _ => None,
        })
        .collect();
    let counted: Vec<CountedFile> = pending
        .iter()
        .zip(&old_namespaces)
        .map(|(p, old_namespace)| CountedFile {
            old: old_namespace
                .as_deref()
                .map(|namespace| (namespace, p.old_contents.as_str())),
            new: p
                .new_path
                .as_ref()
                .map(|_| (p.namespace.as_str(), p.new_contents.as_str())),
        })
        .collect();
    exact_totals(config.key_rules, &mut stats.token_totals, &counted);
    drop(counted);

    let files = pending
        .into_iter()
        .zip(inferences)
        .zip(stats.file_groups)
        .map(|((p, inference), symbol_group)| {
            let (change, moved_from) = match p.kind {
                FileChangeKind::Added => (ChangeKind::Added, None),
                FileChangeKind::Deleted => (ChangeKind::Removed, None),
                FileChangeKind::Modified => (ChangeKind::Changed, None),
                FileChangeKind::Renamed | FileChangeKind::Copied => {
                    (ChangeKind::Evolved, p.old_path.clone())
                }
            };
            FileChange {
                kind: p.kind,
                old_path: p.old_path,
                new_path: p.new_path,
                inference,
                delta: FileSyntaxDelta {
                    change,
                    moved_from,
                    copied: p.kind == FileChangeKind::Copied,
                    symbol_group,
                },
                restore: None,
            }
        })
        .collect();

    Ok(RevisionChanges::Linear {
        files,
        token_totals: stats.token_totals,
    })
}

/// For each of `new_lines`, the 1-based line number of the identical token in
/// `old_lines` per their diff, if any.
fn unchanged_mapping(old_lines: &[&str], new_lines: &[&str]) -> Vec<Option<u32>> {
    let mut unchanged = vec![None; new_lines.len()];
    for op in diff_token_lines(old_lines, new_lines) {
        if let similar::DiffOp::Equal {
            old_index,
            new_index,
            len,
        } = op
        {
            for j in 0..len {
                unchanged[new_index + j] = Some((old_index + j) as u32 + 1);
            }
        }
    }
    unchanged
}

/// For each file written by a backout, find the version of the file from before
/// the earliest backed out revision (`backed_out`, earliest first) which touched
/// it, and align the backout's tokens with it.
fn add_restore_bases(
    repo: &Repository,
    commit: &git2::Commit,
    backed_out: &[Oid],
    files: &mut [FileChange],
) -> Result<(), git2::Error> {
    let cur_files = subtree(repo, &commit.tree()?, "files");
    let mut intervening_by_base: HashMap<Oid, Arc<HashSet<String>>> = HashMap::new();
    let mut intervening_since = |base: Oid| -> Result<Arc<HashSet<String>>, git2::Error> {
        if let Some(revs) = intervening_by_base.get(&base) {
            return Ok(revs.clone());
        }
        let mut revs = HashSet::new();
        if let Some(parent) = commit.parent_ids().next() {
            let mut walk = repo.revwalk()?;
            walk.push(parent)?;
            walk.hide(base)?;
            for oid in walk {
                let oid = oid?;
                if !backed_out.contains(&oid) {
                    let meta = syntax_commit_to_meta(&repo.find_commit(oid)?);
                    revs.insert(meta.source_rev.to_string());
                }
            }
        }
        let revs = Arc::new(revs);
        intervening_by_base.insert(base, revs.clone());
        Ok(revs)
    };
    let mut targets = vec![];
    for oid in backed_out {
        let target = repo.find_commit(*oid)?;
        let target_files = subtree(repo, &target.tree()?, "files");
        let base = match target.parents().next() {
            Some(parent) => Some((parent.id(), subtree(repo, &parent.tree()?, "files"))),
            None => None,
        };
        targets.push((target_files, base));
    }
    let entry_id = |tree: &Option<git2::Tree>, path: &str| {
        tree.as_ref()
            .and_then(|t| t.get_path(Path::new(path)).ok())
            .map(|e| e.id())
    };
    for change in files.iter_mut() {
        let Some(new_path) = change.new_path.as_deref() else {
            continue;
        };
        let touched_by = targets.iter().find(|(target_files, base)| {
            let base_id = base.as_ref().and_then(|(_, tree)| entry_id(tree, new_path));
            entry_id(target_files, new_path) != base_id
        });
        let Some((_, Some((base_rev, base_files)))) = touched_by else {
            continue;
        };
        let (Some(base_contents), Some(new_contents)) = (
            path_blob_string(repo, base_files.as_ref(), new_path),
            path_blob_string(repo, cur_files.as_ref(), new_path),
        ) else {
            continue;
        };
        change.restore = Some(RestoreBase {
            syntax_rev: *base_rev,
            aligned: unchanged_mapping(
                &token_file_lines(&base_contents),
                &token_file_lines(&new_contents),
            ),
            intervening: intervening_since(*base_rev)?,
        });
    }
    Ok(())
}

/// Decide a merge's pairings against its first parent (`deltas`' renames and
/// copies) as linear revisions' are (see `hyperblame::pairing`), from the
/// inference of their files' tokens alone (merges aren't otherwise inferred;
/// see "Merges" above): one rename per deleted file, renames whose files share
/// too little split into a deletion and an addition, and copies most of whose
/// content wasn't copied as additions.  (libgit2's pairings of merges were
/// taken as they came before, 2026-10-21, which mattered for the files no
/// other parent has as the merge does, ex: a conflict's resolution, whose
/// lines shared with a wrongly paired file, ex: a license header, got that
/// file's history, and for a file several renames came from, whose instances
/// were counted as removed by each.  Merges' files mostly come from another
/// parent as they are: none of the 605 pairings of a firefox window's 30
/// merges, of which these split 16 renames and made 128 copies additions.)
fn decide_merge_pairings(
    repo: &Repository,
    cur_root: &git2::Tree,
    deltas: &mut Vec<MergeDelta>,
    config: &InferenceConfig,
) {
    let paired: Vec<usize> = (0..deltas.len())
        .filter(|&i| {
            matches!(
                deltas[i].kind,
                FileChangeKind::Renamed | FileChangeKind::Copied
            )
        })
        .collect();
    if paired.is_empty() {
        return;
    }
    let contents: Vec<(String, String, String)> = paired
        .iter()
        .map(|&i| {
            let delta = &deltas[i];
            let new_path = delta.new_path.as_deref().unwrap_or_default();
            (
                file_namespace(repo, cur_root, new_path),
                blob_string(repo, delta.old_oid),
                blob_string(repo, delta.new_oid),
            )
        })
        .collect();
    let supports = |deltas: &[MergeDelta]| -> Vec<PairingSupport> {
        let inputs: Vec<FileChangeInput> = paired
            .iter()
            .zip(&contents)
            .map(|(&i, (namespace, old, new))| FileChangeInput {
                kind: deltas[i].kind,
                namespace,
                old_lines: token_file_lines(old),
                new_lines: token_file_lines(new),
                handler_moves: false,
            })
            .collect();
        let inferences = infer_revision(&inputs, config);
        inputs
            .iter()
            .zip(&inferences)
            .enumerate()
            .map(|(idx, (input, inference))| PairingSupport::compute(idx, input, inference))
            .collect()
    };
    let first = supports(deltas);
    let pairings: Vec<Pairing> = paired
        .iter()
        .zip(&first)
        .map(|(&i, support)| Pairing {
            kind: deltas[i].kind,
            old_path: deltas[i].old_path.as_deref(),
            new_path: deltas[i].new_path.as_deref(),
            support: Some(support),
        })
        .collect();
    let best = continuations(&pairings);
    let kinds: Vec<FileChangeKind> = pairings
        .iter()
        .enumerate()
        .map(|(idx, pairing)| continued_kind(idx, pairing, &best))
        .collect();
    drop(pairings);
    let mut changed = false;
    let mut split = vec![];
    for ((&i, kind), support) in paired.iter().zip(kinds).zip(&first) {
        let delta = &mut deltas[i];
        if delta.kind != kind {
            info!(
                "Merge: treating {:?} {} -> {} as {:?}",
                delta.kind,
                delta.old_path.as_deref().unwrap_or_default(),
                delta.new_path.as_deref().unwrap_or_default(),
                kind
            );
            delta.kind = kind;
            changed = true;
        }
        if delta.kind == FileChangeKind::Renamed && !keeps_rename(support) {
            info!(
                "Merge: splitting rename {} -> {}: {:?} similarity {:?}",
                delta.old_path.as_deref().unwrap_or_default(),
                delta.new_path.as_deref().unwrap_or_default(),
                support,
                support.similarity()
            );
            delta.kind = FileChangeKind::Added;
            split.push(MergeDelta {
                kind: FileChangeKind::Deleted,
                old_path: delta.old_path.clone(),
                new_path: None,
                old_oid: delta.old_oid,
                new_oid: Oid::ZERO_SHA1,
            });
        }
    }
    // (Copies' support with the renames decided, as linear revisions' is.)
    let last = if changed || !split.is_empty() {
        supports(deltas)
    } else {
        first
    };
    for (&i, support) in paired.iter().zip(&last) {
        let delta = &mut deltas[i];
        if delta.kind == FileChangeKind::Copied && !keeps_copy(support) {
            info!(
                "Merge: downgrading copy {} -> {}: {:?}",
                delta.old_path.as_deref().unwrap_or_default(),
                delta.new_path.as_deref().unwrap_or_default(),
                support
            );
            delta.kind = FileChangeKind::Added;
        }
    }
    deltas.extend(split);
}

/// A merge's change of a file against its first parent; see `preprocess_merge`.
struct MergeDelta {
    kind: FileChangeKind,
    old_path: Option<String>,
    new_path: Option<String>,
    old_oid: Oid,
    new_oid: Oid,
}

/// Process a merge revision.
fn preprocess_merge(
    repo: &Repository,
    commit: &git2::Commit,
    config: &InferenceConfig,
) -> Result<RevisionChanges, git2::Error> {
    let cur_root = commit.tree()?;
    let cur_files = subtree(repo, &cur_root, "files");
    let parent_files: Vec<Option<git2::Tree>> = commit
        .parents()
        .map(|p| p.tree().ok().and_then(|root| subtree(repo, &root, "files")))
        .collect();

    // ## Changes relative to the first parent, with their pairings (renames
    // and copies) decided as linear revisions' are (see `hyperblame::pairing`),
    // from the inference of the renamed and copied files' tokens alone.
    let first_root = commit.parent(0).ok().and_then(|p| p.tree().ok());
    let diff = diff_files_trees(repo, parent_files[0].as_ref(), cur_files.as_ref(), true)?;
    let mut deltas: Vec<MergeDelta> = diff
        .deltas()
        .filter_map(|delta| {
            Some(MergeDelta {
                kind: delta_kind(delta.status())?,
                old_path: path_string(delta.old_file().path()),
                new_path: path_string(delta.new_file().path()),
                old_oid: delta.old_file().id(),
                new_oid: delta.new_file().id(),
            })
        })
        .collect();
    decide_merge_pairings(repo, &cur_root, &mut deltas, config);

    let mut files = vec![];
    let mut token_counts: HashMap<String, i64> = HashMap::new();
    for delta in deltas {
        let (kind, old_path) = (delta.kind, delta.old_path);
        // (The change of the tokens' instances: the first parent's version,
        // unless it stays, and the merge's.)
        if let (Some(path), Some(root)) = (&old_path, &first_root)
            && matches!(
                kind,
                FileChangeKind::Modified | FileChangeKind::Renamed | FileChangeKind::Deleted
            )
            && !delta.old_oid.is_zero()
        {
            let contents = blob_string(repo, delta.old_oid);
            add_tracked_counts(
                config.key_rules,
                &file_namespace(repo, root, path),
                &contents,
                -1,
                &mut token_counts,
            );
        }
        if kind == FileChangeKind::Deleted {
            files.push(MergeFileChange {
                new_path: None,
                removed_path: old_path,
                num_tokens: 0,
                parents: vec![],
            });
            continue;
        }
        let new_path = delta.new_path.unwrap();
        let new_oid = delta.new_oid;
        let new_contents = blob_string(repo, new_oid);
        add_tracked_counts(
            config.key_rules,
            &file_namespace(repo, &cur_root, &new_path),
            &new_contents,
            1,
            &mut token_counts,
        );
        let new_lines = token_file_lines(&new_contents);

        let mut parents = vec![];
        for (i, parent_tree) in parent_files.iter().enumerate() {
            let parent_path = if i == 0 {
                match kind {
                    FileChangeKind::Added => None,
                    _ => old_path.clone(),
                }
            } else {
                Some(new_path.clone())
            };
            let entry = parent_path.as_ref().and_then(|path| {
                parent_tree
                    .as_ref()
                    .and_then(|t| t.get_path(Path::new(path)).ok())
            });
            let mapping = match (parent_path, entry) {
                (Some(path), Some(entry)) if entry.id() == new_oid => {
                    Some(ParentMapping::Identical { path })
                }
                (Some(path), Some(entry)) => {
                    let old_contents = blob_string(repo, entry.id());
                    let old_lines = token_file_lines(&old_contents);
                    let unchanged = unchanged_mapping(&old_lines, &new_lines);
                    Some(ParentMapping::Diffed { path, unchanged })
                }
                _ => None,
            };
            parents.push(mapping);
        }

        files.push(MergeFileChange {
            new_path: Some(new_path),
            removed_path: if kind == FileChangeKind::Renamed {
                old_path
            } else {
                None
            },
            num_tokens: new_lines.len() as u32,
            parents,
        });
    }

    // ## Journal candidates: differences between the first parent and others.
    // (The token journals which differ between the parents are their timeline
    // commits' differing journals, so the tokens of these files' differences
    // needn't be found, which for hg's merges of closed branches, ~130k files
    // from their old branch heads, was most of their time once their journals
    // were quick; see `process_merge_revision`.)
    let mut candidate_paths = BTreeMap::new();
    for other_files in parent_files.iter().skip(1) {
        let diff = diff_files_trees(repo, parent_files[0].as_ref(), other_files.as_ref(), false)?;
        for delta in diff.deltas() {
            for path in [delta.old_file().path(), delta.new_file().path()]
                .into_iter()
                .flatten()
            {
                let path = path.to_string_lossy().into_owned();
                let exists = cur_files
                    .as_ref()
                    .is_some_and(|t| t.get_path(Path::new(&path)).is_ok());
                candidate_paths.insert(path, exists);
            }
        }
    }

    Ok(RevisionChanges::Merge(MergeChanges {
        files,
        candidate_paths,
        token_changes: token_counts
            .into_iter()
            .filter(|(_, change)| *change != 0)
            .collect(),
    }))
}

// Does the CPU-intensive work required for pre-computation of a given revision
// that can depend on any source tree revision and syntax token tree revisions
// (which will already have been generated through the current revision), but
// cannot depend on any revisions timeline revisions because those will not have
// been created yet.  (Anything that depends on timeline revisions needs to
// happen in our main thread logic.)
fn thread_preprocess_revision(
    syntax_repo: &Repository,
    source_repo: &Repository,
    backout_resolver: &BackoutTargetResolver,
    rev_meta: &HistorySyntaxCommitMeta,
    config: &InferenceConfig,
    landing: &LandingDates,
) -> Result<TimelineData, git2::Error> {
    let commit = syntax_repo.find_commit(rev_meta.syntax_rev)?;

    // (The syntax commit has the source commit's author and committer.)
    let landed = landing.syntax(&commit);
    let iso_date = iso_seconds(landed);
    let commit_date =
        (commit_seconds(&commit) != landed).then(|| iso_seconds(commit_seconds(&commit)));
    let (unmapped_author, message) = match source_repo.find_commit(rev_meta.source_rev) {
        Ok(source_commit) => {
            let author = source_commit.author();
            (
                format!(
                    "{} <{}>",
                    author.name().unwrap_or(""),
                    author.email().unwrap_or("")
                ),
                source_commit.message().unwrap_or("").to_string(),
            )
        }
        // It's possible to run against a syntax repo without the source repo
        // having all the revisions.
        Err(_) => (String::new(), String::new()),
    };

    let mut changes = if commit.parent_count() <= 1 {
        preprocess_linear(syntax_repo, &commit, config, &message)?
    } else {
        preprocess_merge(syntax_repo, &commit, config)?
    };

    let mut backed_out = vec![];
    if let RevisionChanges::Linear { files, .. } = &mut changes {
        let targets = find_backed_out(
            syntax_repo,
            source_repo,
            backout_resolver,
            &commit,
            rev_meta.source_rev,
            &message,
            landing,
        );
        if !targets.is_empty() {
            add_restore_bases(syntax_repo, &commit, &targets, files)?;
            for target in targets {
                let meta = syntax_commit_to_meta(&syntax_repo.find_commit(target)?);
                backed_out.push(meta.source_rev.to_string());
            }
        }
    }

    Ok(TimelineData {
        meta: rev_meta.clone(),
        iso_date,
        commit_date,
        unmapped_author,
        message,
        changes,
        backed_out,
    })
}

/// The compute threads, which take the revisions to preprocess (by their index
/// in the revisions to process) from a shared queue, so that a revision which
/// takes a while (ex: a merge whose parents differ a lot) only delays itself,
/// rather than the revisions queued behind it on its thread, which is how it
/// was when each thread had its own queue.  (On a firefox window, the main
/// thread spent half of its time waiting on such revisions.)  Results arrive in
/// any order, and `result` returns them in order.
struct ComputePool {
    query_tx: Sender<(usize, HistorySyntaxCommitMeta)>,
    response_rx: Receiver<(usize, TimelineData)>,
    /// Results which arrived before the ones before them.
    early: HashMap<usize, TimelineData>,
}

impl ComputePool {
    fn new(
        num_threads: usize,
        syntax_repo_path: &str,
        source_repo_path: &str,
        backout_resolver: Arc<BackoutTargetResolver>,
        landing: Arc<LandingDates>,
        key_rules: KeyRules,
    ) -> Self {
        let (query_tx, query_rx) = channel();
        let query_rx = Arc::new(Mutex::new(query_rx));
        let (response_tx, response_rx) = channel();
        for _ in 0..num_threads {
            let query_rx = query_rx.clone();
            let response_tx = response_tx.clone();
            let syntax_repo_path = syntax_repo_path.to_string();
            let source_repo_path = source_repo_path.to_string();
            let backout_resolver = backout_resolver.clone();
            let landing = landing.clone();
            thread::spawn(move || {
                compute_thread_main(
                    query_rx,
                    response_tx,
                    syntax_repo_path,
                    source_repo_path,
                    backout_resolver,
                    landing,
                    key_rules,
                );
            });
        }
        ComputePool {
            query_tx,
            response_rx,
            early: HashMap::new(),
        }
    }

    fn compute(&self, index: usize, rev_meta: &HistorySyntaxCommitMeta) {
        self.query_tx.send((index, rev_meta.clone())).unwrap();
    }

    /// The result for the revision with the given index.
    fn result(&mut self, index: usize) -> TimelineData {
        if let Some(result) = self.early.remove(&index) {
            return result;
        }
        let mut waited = false;
        loop {
            let (i, result) = match self.response_rx.try_recv() {
                Ok(response) => response,
                Err(_) => {
                    if !waited {
                        info!("Waiting on compute, work on optimizing that...");
                        waited = true;
                    }
                    self.response_rx.recv().unwrap()
                }
            };
            if i == index {
                return result;
            }
            self.early.insert(i, result);
        }
    }
}

/// Which keys the timeline's token journals track tokens under (see
/// `tracked_token_keys`): an existing timeline's (by its branch, a processed
/// revision's commit, or any branch's; see `KeyRules::of_tree`), which its
/// journals must keep, or a new timeline's, by TOKEN_KEY_RULES (`1` or `2`;
/// V2 by default).
fn timeline_key_rules(
    repo: &Repository,
    blame_ref: &str,
    processed: &HashMap<Oid, TimelineRepoCommit>,
) -> KeyRules {
    let asked = match env::var("TOKEN_KEY_RULES").as_deref() {
        Err(_) | Ok("") => None,
        Ok("1") => Some(KeyRules::V1),
        Ok("2") => Some(KeyRules::V2),
        Ok(other) => {
            error!("TOKEN_KEY_RULES {:?} isn't 1 or 2", other);
            std::process::exit(1);
        }
    };
    let existing = repo
        .refname_to_id(blame_ref)
        .ok()
        .or_else(|| {
            processed.values().find_map(|commit| match commit {
                TimelineRepoCommit::Commit(oid) => Some(*oid),
                TimelineRepoCommit::Mark(_) => None,
            })
        })
        .or_else(|| {
            repo.references_glob("refs/heads/*")
                .ok()?
                .flatten()
                .find_map(|reference| reference.target())
        });
    let Some(existing) = existing else {
        return asked.unwrap_or_default();
    };
    let tree = repo
        .find_commit(existing)
        .and_then(|commit| commit.tree())
        .unwrap();
    let rules = KeyRules::of_tree(repo, &tree).unwrap_or_else(|e| {
        error!("{}", e);
        std::process::exit(1);
    });
    if let Some(asked) = asked
        && asked != rules
    {
        error!(
            "TOKEN_KEY_RULES asks for {:?}'s keys, but the timeline has {:?}'s",
            asked, rules
        );
        std::process::exit(1);
    }
    rules
}

fn compute_thread_main(
    query_rx: Arc<Mutex<Receiver<(usize, HistorySyntaxCommitMeta)>>>,
    response_tx: Sender<(usize, TimelineData)>,
    syntax_repo_path: String,
    source_repo_path: String,
    backout_resolver: Arc<BackoutTargetResolver>,
    landing: Arc<LandingDates>,
    key_rules: KeyRules,
) {
    let syntax_repo = Repository::open(syntax_repo_path).unwrap();
    let source_repo = Repository::open(source_repo_path).unwrap();
    let config = InferenceConfig {
        key_rules,
        ..InferenceConfig::default()
    };
    loop {
        // (The lock is only held while waiting for the next revision.)
        let Ok((index, rev)) = query_rx.lock().unwrap().recv() else {
            break;
        };
        let result = catch_unwind(AssertUnwindSafe(|| {
            thread_preprocess_revision(
                &syntax_repo,
                &source_repo,
                &backout_resolver,
                &rev,
                &config,
                &landing,
            )
            .unwrap()
        }));
        match result {
            Ok(result) => response_tx.send((index, result)).unwrap(),
            // The other threads keep the response channel open, so the main
            // thread would wait for this result forever.
            Err(_) => {
                error!("Preprocessing {} failed", rev.source_rev);
                std::process::exit(101);
            }
        }
    }
}

// ## Main thread logic

/// An annotated file's records' line forms (see `timeline_annotated`).
fn annotated_lines(blob: &[u8]) -> Vec<String> {
    timeline_annotated::annotated_lines(&String::from_utf8_lossy(blob))
        .unwrap_or_else(|e| panic!("Bad annotated file: {}", e))
}

/// An annotated file of records' line forms, encoded (see
/// `timeline_annotated`).
fn join_annotated(lines: &[String]) -> String {
    encode_annotated(lines)
}

/// The line forms of the big annotated files we wrote (see `annotated_lines`),
/// by path, with the blobs we wrote them as (in `TreeCache`), so that a revision
/// changing a file the one before it did needn't decode its annotated file
/// again: the HTML Standard's `source`, `index` and `complete.html` (2-8 MB
/// each, millions of tokens) are changed by most of its revisions, and decoding
/// their annotated files was a fifth of the wubspecs reblame's main thread.
/// (The blobs are compared by allocation, as a read of the file returns the
/// blob we wrote if it's still the parent's; the `Weak`s keep the allocations
/// from being reused.)
/// (HISTORY_DECODED_MIN_LINES and HISTORY_CHECK_DECODED=1, which decodes them
/// anyway and checks they're the same, are for tests.)
///
/// And what encoding their next versions from them needs (see
/// `timeline_annotated::encode_annotated_from`), which mostly copies their
/// record lines rather than encoding them all again: encoding the HTML
/// Standard's annotated files was then 70% of the main thread.
/// (HISTORY_CHECK_ENCODED=1, which encodes them all anyway and checks it's the
/// same, is for tests.)
struct DecodedAnnotated {
    files: HashMap<PathBuf, (Weak<[u8]>, Rc<Vec<String>>, Rc<EncodedFile>)>,
    lines: usize,
    hits: usize,
    encoded_from: usize,
    min_lines: usize,
    check: bool,
    check_encoded: bool,
}

impl Default for DecodedAnnotated {
    fn default() -> Self {
        DecodedAnnotated {
            files: HashMap::new(),
            lines: 0,
            hits: 0,
            encoded_from: 0,
            min_lines: env::var("HISTORY_DECODED_MIN_LINES")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(DECODED_MIN_LINES),
            check: env::var("HISTORY_CHECK_DECODED").is_ok_and(|v| v == "1"),
            check_encoded: env::var("HISTORY_CHECK_ENCODED").is_ok_and(|v| v == "1"),
        }
    }
}

/// The fewest lines an annotated file needs for `DecodedAnnotated` to keep it.
const DECODED_MIN_LINES: usize = 10_000;

/// How many lines `DecodedAnnotated` holds before we clear it.
const DECODED_MAX_LINES: usize = 20_000_000;

impl DecodedAnnotated {
    /// The line forms of the annotated file at `path` whose contents are
    /// `blob`, if we kept them, or else None, to decode it (on several threads;
    /// see `process_linear_revision`).
    fn kept_lines(&mut self, path: &Path, blob: &Rc<[u8]>) -> Option<Rc<Vec<String>>> {
        let (written, lines, _) = self.files.get(path)?;
        if !Weak::ptr_eq(written, &Rc::downgrade(blob)) {
            return None;
        }
        self.hits += 1;
        if self.check {
            assert!(
                **lines == annotated_lines(blob),
                "reused lines of {} differ from its decoded annotated file",
                path.display()
            );
        }
        Some(lines.clone())
    }

    /// What encoding the next version of the annotated file at `path` whose
    /// contents are `blob` (a parent's) from it needs, if we wrote it.
    fn encoded(&self, path: &Path, blob: &Rc<[u8]>) -> Option<Rc<EncodedFile>> {
        let (written, _, encoded) = self.files.get(path)?;
        Weak::ptr_eq(written, &Rc::downgrade(blob)).then(|| encoded.clone())
    }

    /// The contents of the annotated file of `lines`, encoded from `previous`
    /// (its previous version: its lines, what encoding it gave, and its
    /// contents) if given, where `copied` says (see
    /// `encode_annotated_from`), what encoding its next version from it needs,
    /// if it's big, and whether it was encoded from `previous`.  (Without
    /// `self`, which it only reads settings from, so that threads can encode.)
    fn encode(
        min_lines: usize,
        check_encoded: bool,
        lines: &[String],
        copied: &[Option<u32>],
        previous: Option<(&[String], &EncodedFile, &[u8])>,
    ) -> (String, Option<EncodedFile>, bool) {
        if lines.len() < min_lines {
            return (join_annotated(lines), None, false);
        }
        let previous = previous.and_then(|(lines, encoded, contents)| {
            Some((lines, encoded, std::str::from_utf8(contents).ok()?))
        });
        let encoded_from = previous.is_some();
        let (text, encoded) = encode_annotated_from(lines, copied, previous);
        if check_encoded {
            assert!(
                text == join_annotated(lines),
                "an annotated file encoded from its previous version differs from encoding it"
            );
        }
        (text, Some(encoded), encoded_from)
    }

    /// Keep the line forms of the annotated file at `path` which we just wrote
    /// as `written`, and what encoding it gave, if it's big.
    fn wrote(
        &mut self,
        path: &Path,
        written: &Rc<[u8]>,
        lines: Vec<String>,
        encoded: Option<EncodedFile>,
    ) {
        if let Some((_, old, _)) = self.files.remove(path) {
            self.lines -= old.len();
        }
        let Some(encoded) = encoded else {
            return;
        };
        if lines.len() < self.min_lines {
            return;
        }
        if self.lines + lines.len() > DECODED_MAX_LINES {
            self.files.clear();
            self.lines = 0;
        }
        self.lines += lines.len();
        self.files.insert(
            path.to_path_buf(),
            (Rc::downgrade(written), Rc::new(lines), Rc::new(encoded)),
        );
    }
}

/// Journal versions' records of a week (as their header and record lines),
/// which consolidation loads to summarize weeks again (see `load_journal_week`),
/// kept as a week summarized again on each of several revisions (ex: as merges
/// bring in branches' records of it) has its preds loaded each time, and they
/// grow by a version each time.
#[derive(Default)]
struct PredCache {
    weeks: HashMap<(JournalVersionRef, IsoWeek), Rc<str>>,
    bytes: usize,
    loads: usize,
    hits: usize,
}

/// How much `PredCache` holds before we clear it.
const PRED_CACHE_MAX_BYTES: usize = 1 << 30;

/// Load the records of a journal version (a summary's pred, for summarizing
/// `week` again) of `week`, and those without a week, which is all that
/// expanding the week's summaries needs (see
/// `consolidation::consolidate_appended_by_week`), parsing only their lines
/// (picked by `line_iso_week`), rather than the years of a hot token's
/// journal; or all of its records, without a week.
fn load_journal_week<H: DeserializeOwned + Default, R: DeserializeOwned>(
    import_helper: &mut FastImport,
    version: &JournalVersionRef,
    week: Option<IsoWeek>,
) -> Result<Vec<R>, String> {
    let parse = |text: &str| {
        read_record_file_contents::<H, R>(text.as_bytes())
            .map(|(_, records): (H, Vec<R>)| records)
            .unwrap_or_default()
    };
    let Some(week) = week else {
        return Ok(journal_version_text(import_helper, version, None)?
            .map(|text| parse(&text))
            .unwrap_or_default());
    };
    let key = (version.clone(), week);
    import_helper.preds.loads += 1;
    let text = match import_helper.preds.weeks.get(&key) {
        Some(text) => {
            import_helper.preds.hits += 1;
            text.clone()
        }
        None => {
            // (A week's records are the head's or its year's segment's.)
            let text =
                journal_version_text(import_helper, version, Some(week.0))?.unwrap_or_default();
            let mut lines = text.lines();
            let mut week_text = lines.next().unwrap_or("").to_string();
            for line in lines.filter(|line| line_iso_week(line).is_none_or(|w| w == week)) {
                week_text.push('\n');
                week_text.push_str(line);
            }
            let week_text: Rc<str> = Rc::from(week_text);
            let preds = &mut import_helper.preds;
            if preds.bytes + week_text.len() > PRED_CACHE_MAX_BYTES {
                preds.weeks.clear();
                preds.bytes = 0;
            }
            preds.bytes += week_text.len();
            preds.weeks.insert(key, week_text.clone());
            week_text
        }
    };
    if text.is_empty() {
        return Ok(vec![]);
    }
    Ok(parse(&text))
}

/// The text of a journal version, with its segments (see
/// `hyperblame::segments`), or if `year` is given, that year's segment alone,
/// if it exists: from the repo on disk if its commit is there, as it usually
/// is, or else through git fast-import, which has the commits written since
/// its last checkpoint.  (Reading summaries' preds through git fast-import,
/// which answers once it has caught up with what we wrote, was a fifth of the
/// main thread's time in the full firefox reblame's 2016.)
fn journal_version_text(
    import_helper: &mut FastImport,
    version: &JournalVersionRef,
    year: Option<i32>,
) -> Result<Option<String>, String> {
    let oid = Oid::from_str(&version.timeline_rev).map_err(|e| e.to_string())?;
    let path = Path::new(&version.path);
    // (Through git fast-import if the commit isn't on disk after all.)
    let on_disk = import_helper
        .on_disk(&version.timeline_rev)
        .then(|| journal_text_on_disk(&import_helper.readers, oid, path, year))
        .flatten();
    Ok(match on_disk {
        Some(text) => text,
        None => journal_text_through_fast_import(import_helper, oid, path, year),
    })
}

/// The text of the journal at `path` in `commit`, with its segments (see
/// `hyperblame::segments`), or `year`'s alone if given, if any, if the commit
/// is on disk.
fn journal_text_on_disk(
    readers: &DiskReaders,
    commit: Oid,
    path: &Path,
    year: Option<i32>,
) -> Option<Option<String>> {
    let head = readers
        .try_read(commit, &[path.to_path_buf()])?
        .pop()
        .unwrap();
    let Some(head) = head else {
        return Some(None);
    };
    let head = String::from_utf8(head).unwrap();
    let segment_paths: Vec<PathBuf> = segments::segment_years(head.lines().next().unwrap_or(""))
        .into_iter()
        .filter(|segment_year| year.is_none_or(|year| year == *segment_year))
        .map(|year| segments::segment_path(path, year))
        .collect();
    if segment_paths.is_empty() {
        return Some(Some(head));
    }
    let texts: Vec<String> = readers
        .try_read(commit, &segment_paths)?
        .into_iter()
        .flatten()
        .map(|text| String::from_utf8(text).unwrap())
        .collect();
    Some(Some(segments::join(
        &head,
        texts.iter().map(String::as_str),
    )))
}

/// `journal_text_on_disk` for a commit git fast-import hasn't written out yet.
fn journal_text_through_fast_import(
    import_helper: &mut FastImport,
    commit: Oid,
    path: &Path,
    year: Option<i32>,
) -> Option<String> {
    let commit = TimelineRepoCommit::Commit(commit);
    let head = read_path_blob(import_helper, ReadFrom::Commit(&commit), path)?;
    let head = std::str::from_utf8(&head).unwrap();
    let mut segment_texts = vec![];
    for segment_year in segments::segment_years(head.lines().next().unwrap_or("")) {
        if year.is_some_and(|year| year != segment_year) {
            continue;
        }
        let segment = segments::segment_path(path, segment_year);
        if let Some(text) = read_path_blob(import_helper, ReadFrom::Commit(&commit), &segment) {
            segment_texts.push(String::from_utf8(text.to_vec()).unwrap());
        }
    }
    Some(segments::join(
        head,
        segment_texts.iter().map(String::as_str),
    ))
}

/// `segments::SPLIT_BYTES`, or HISTORY_SPLIT_BYTES (for tests, whose journals
/// are small).
fn split_bytes() -> usize {
    static SPLIT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *SPLIT.get_or_init(|| {
        env::var("HISTORY_SPLIT_BYTES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(SPLIT_BYTES)
    })
}

/// The first ISO year the heads of the token journals a revision dated
/// `iso_date` writes keep; see `hyperblame::segments`.
fn keep_from(iso_date: &str) -> Option<i32> {
    iso_week(iso_date).map(segments::keep_from)
}

/// Write a journal's new head, given the first year it keeps if it's a token
/// journal: then once it's bigger than `split_bytes` (or has segments), the
/// records of earlier years go into their segments; see `hyperblame::segments`.
fn write_journal(
    import_helper: &mut FastImport,
    path: &Path,
    contents: &str,
    keep_from: Option<i32>,
) {
    let header = contents
        .split_once('\n')
        .map_or(contents, |(header, _)| header);
    let split =
        keep_from.filter(|_| contents.len() > split_bytes() || header.contains("\"segments\""));
    let Some((head, old)) =
        split.and_then(|keep_from| segments::take_old_years(contents, keep_from))
    else {
        write_inline_blob(import_helper, path, contents.as_bytes());
        return;
    };
    let mut years = segments::segment_years(header);
    for (year, lines) in old {
        let segment = segments::segment_path(path, year);
        let existing = if years.contains(&year) {
            read_path_blob(import_helper, ReadFrom::Active, &segment)
        } else {
            years.push(year);
            None
        };
        let existing = existing
            .as_deref()
            .map(|text| std::str::from_utf8(text).unwrap());
        let text = segments::add_to_segment(existing, &lines);
        write_inline_blob(import_helper, &segment, text.as_bytes());
    }
    years.sort_unstable_by(|a, b| b.cmp(a));
    let header = segments::with_segment_years(header, &years);
    let head = match head.split_once('\n') {
        Some((_, records)) => format!("{}\n{}", header, records),
        None => header,
    };
    write_inline_blob(import_helper, path, head.as_bytes());
}

/// What a linear revision needs to consolidate the journals it appends to.
struct Consolidation<'a> {
    /// The revision's date.
    iso_date: &'a str,
}

/// Prepend a record to the journal at `from_path` in the parent timeline commit
/// and write it to `to_path` in the new commit, consolidating it if requested.
/// `touched` has the paths already deleted or written in the new commit, which
/// we can't read the parent's version of from it.  For a token journal,
/// `count_change` is how the record changes its token's instances, which its
/// header's count follows (see `TokenHeader::count`).  Returns the number of
/// summary records written.
///
/// Summaries reference the parent's version of the journal, so when git
/// fast-import hasn't given us the parent's id yet, a journal with new ones is
/// written once it has, or at the end of the revision (see
/// `write_deferred_journals`), rather than waiting for it to catch up in the
/// middle of the revision.
#[allow(clippy::too_many_arguments)]
fn prepend_journal_record<
    H: DeserializeOwned + Default + Serialize + 'static,
    R: Summarize + 'static,
>(
    import_helper: &mut FastImport,
    parent: Option<&TimelineRepoCommit>,
    from_path: &Path,
    to_path: &Path,
    record: R,
    consolidation: Option<&Consolidation>,
    keep_from: Option<i32>,
    touched: &mut HashSet<PathBuf>,
    count_change: Option<i64>,
) -> usize {
    let blob = parent.and_then(|parent| {
        let from = if touched.contains(from_path) {
            ReadFrom::Commit(parent)
        } else {
            ReadFrom::Active
        };
        read_path_blob(import_helper, from, from_path)
    });
    touched.insert(to_path.to_path_buf());
    let new = blob.is_none();
    let counted = move |contents: String| match count_change {
        Some(change) => segments::change_header_count(&contents, change, new).unwrap_or(contents),
        None => contents,
    };
    // Almost always, no weeks get summarized, and the journal's other records
    // stay as they are.
    if let Some(blob) = &blob {
        let now = consolidation.map(|consolidation| consolidation.iso_date);
        if let Some(contents) =
            prepend_unconsolidated(std::str::from_utf8(blob).unwrap(), &record, now)
        {
            write_journal(import_helper, to_path, &counted(contents), keep_from);
            return 0;
        }
    }
    let (header, mut records): (H, Vec<R>) = blob
        .and_then(|blob| read_record_file_contents(&blob))
        .unwrap_or_else(|| (H::default(), vec![]));
    records.insert(0, record);
    let mut num_summaries = 0;
    if let (Some(consolidation), Some(_)) = (consolidation, parent) {
        // (Without the parent's id; see `fill_in_pred_revs`.)
        let pred = JournalVersionRef {
            timeline_rev: String::new(),
            path: from_path.to_string_lossy().into_owned(),
        };
        num_summaries = consolidate_appended_by_week(
            &mut records,
            consolidation.iso_date,
            &pred,
            &mut |version, week| load_journal_week::<H, R>(import_helper, version, week),
        )
        .unwrap();
    }
    if num_summaries > 0 {
        let parent = parent.unwrap();
        match import_helper.known_commit_rev(parent) {
            Some(parent_rev) => {
                write_deferred_journals(import_helper, parent);
                fill_in_pred_revs(&mut records, &parent_rev);
            }
            None => {
                let contents = move |parent_rev: &str| {
                    fill_in_pred_revs(&mut records, parent_rev);
                    counted(record_file_contents_to_string(&header, &records))
                };
                import_helper
                    .deferred
                    .push((to_path.to_path_buf(), keep_from, Box::new(contents)));
                return num_summaries;
            }
        }
    }
    let contents = counted(record_file_contents_to_string(&header, &records));
    write_journal(import_helper, to_path, &contents, keep_from);
    num_summaries
}

/// How many annotated files a linear revision builds at once (see
/// `process_linear_revision`), and how many tokens they can have together
/// (unless one has more), which bounds how much of their new versions it holds
/// before writing them.
const ANNOTATED_BATCH: usize = 64;
const ANNOTATED_BATCH_TOKENS: usize = 4_000_000;

/// How many journals `prepend_journal_records` works out at once.
const JOURNAL_BATCH: usize = 256;

/// A record to prepend to a journal, written where it's read from (see
/// `prepend_journal_record`).
struct JournalPrepend<R> {
    path: PathBuf,
    record: R,
    keep_from: Option<i32>,
    count_change: Option<i64>,
}

/// `prepend_journal_record` for each of `prepends`, which must be of journals
/// the commit being written hasn't touched (ex: its token journals), with their
/// new contents worked out on several threads (see `parallel_map`) from their
/// parents' versions (which the revision's prefetch read), in batches, and
/// written in order: scanning their records' weeks and serializing was much of
/// the main thread's time.  One whose week needs consolidating (which reads
/// summaries' preds) is left to `prepend_journal_record`, in its turn.  Returns
/// the number of summary records written.
fn prepend_journal_records<H, R>(
    import_helper: &mut FastImport,
    parent: Option<&TimelineRepoCommit>,
    prepends: Vec<JournalPrepend<R>>,
    consolidation: Option<&Consolidation>,
    touched: &mut HashSet<PathBuf>,
) -> usize
where
    H: DeserializeOwned + Default + Serialize + 'static,
    R: Summarize + Sync + 'static,
{
    let now = consolidation.map(|consolidation| consolidation.iso_date);
    let mut num_summaries = 0;
    let mut prepends = prepends.into_iter().peekable();
    while prepends.peek().is_some() {
        let batch: Vec<JournalPrepend<R>> = prepends.by_ref().take(JOURNAL_BATCH).collect();
        let blobs: Vec<Option<Rc<[u8]>>> = batch
            .iter()
            .map(|prepend| {
                assert!(!touched.contains(&prepend.path));
                parent.and_then(|_| read_path_blob(import_helper, ReadFrom::Active, &prepend.path))
            })
            .collect();
        let items: Vec<(&JournalPrepend<R>, Option<&[u8]>)> = batch
            .iter()
            .zip(blobs.iter().map(|blob| blob.as_deref()))
            .collect();
        // (As `prepend_journal_record` would: a new journal has the record
        // alone, which there's nothing to consolidate with.)
        let contents: Vec<Option<String>> = parallel_map(&items, |(prepend, blob)| {
            let contents = match blob {
                Some(blob) => prepend_unconsolidated(
                    std::str::from_utf8(blob).unwrap(),
                    &prepend.record,
                    now,
                )?,
                None => record_file_contents_to_string(
                    &H::default(),
                    std::slice::from_ref(&prepend.record),
                ),
            };
            Some(match prepend.count_change {
                Some(change) => segments::change_header_count(&contents, change, blob.is_none())
                    .unwrap_or(contents),
                None => contents,
            })
        });
        drop(items);
        for (prepend, contents) in batch.into_iter().zip(contents) {
            match contents {
                Some(contents) => {
                    touched.insert(prepend.path.clone());
                    write_journal(import_helper, &prepend.path, &contents, prepend.keep_from);
                }
                None => {
                    num_summaries += prepend_journal_record::<H, R>(
                        import_helper,
                        parent,
                        &prepend.path,
                        &prepend.path,
                        prepend.record,
                        consolidation,
                        prepend.keep_from,
                        touched,
                        prepend.count_change,
                    );
                }
            }
        }
    }
    num_summaries
}

/// Write the journals `prepend_journal_record` deferred, given the commit's
/// first parent, waiting for its id if need be.
fn write_deferred_journals(import_helper: &mut FastImport, parent: &TimelineRepoCommit) {
    let deferred = std::mem::take(&mut import_helper.deferred);
    if deferred.is_empty() {
        return;
    }
    let parent_rev = import_helper.commit_rev(parent);
    for (path, keep_from, contents) in deferred {
        write_journal(import_helper, &path, &contents(&parent_rev), keep_from);
    }
}

/// The parent commits of a merge, which we read from the timeline repo on disk
/// with git2 rather than through git fast-import (which requires a checkpoint
/// if they were written by this run).  Unlike linear revisions, which can read
/// most things from the commit being written (see `ReadFrom`), merges read
/// from other commits, and git fast-import reloads a commit's trees along the
/// path for every such read.  Loading a tree looks up the name of every entry in
/// a hash table which has a fixed number of buckets (4451, as of git 2.53) and
/// holds every name git fast-import has seen, which gets very slow with
/// millions of names: ex: over 10s per journal for all of firefox-main.
struct MergeParents<'r> {
    repo: &'r Repository,
    trees: Vec<git2::Tree<'r>>,
    /// The tree of a two-parent merge's merge base, if it has one, for the
    /// journals only the first parent changed (see `union_journal`), and its
    /// commit's oid (for the threads' own `MergeParents`).
    base: Option<git2::Tree<'r>>,
    base_oid: Option<Oid>,
}

impl<'r> MergeParents<'r> {
    /// The parents with the given hex ids, and their merge base, if known
    /// (see `merge_base`).
    fn new(repo: &'r Repository, parent_revs: &[String], base: Option<Oid>) -> Self {
        let trees = parent_revs
            .iter()
            .map(|rev| {
                repo.find_commit(Oid::from_str(rev).unwrap())
                    .and_then(|commit| commit.tree())
                    .unwrap()
            })
            .collect();
        let base_oid = base;
        let base = base.and_then(|oid| repo.find_commit(oid).and_then(|c| c.tree()).ok());
        MergeParents {
            repo,
            trees,
            base,
            base_oid,
        }
    }

    /// The merge base of a two-parent merge's parents (with the given hex
    /// ids), if they have one.
    fn merge_base(repo: &Repository, parent_revs: &[String]) -> Option<Oid> {
        let [first, second] = parent_revs else {
            return None;
        };
        repo.merge_base(Oid::from_str(first).ok()?, Oid::from_str(second).ok()?)
            .ok()
    }

    /// The oid of the object at the given path in the `i`th parent, if any.
    fn path_oid(&self, i: usize, path: &Path) -> Option<Oid> {
        self.trees[i].get_path(path).ok().map(|entry| entry.id())
    }

    fn blob(&self, oid: Oid) -> Vec<u8> {
        self.repo.find_blob(oid).unwrap().content().to_vec()
    }

    fn path_blob(&self, i: usize, path: &Path) -> Option<Vec<u8>> {
        self.path_oid(i, path).map(|oid| self.blob(oid))
    }

    /// The text of the journal at `path` in the `i`th parent, with its
    /// segments (see `hyperblame::segments`), if any.
    fn journal_text(&self, i: usize, path: &Path) -> Option<String> {
        journal_text_in(self.repo, &self.trees[i], path)
    }

    /// The journal at `path` in the `i`th parent, if any, with its segments
    /// but those `skip` gives (by their years and ids).
    fn journal_parts(
        &self,
        i: usize,
        path: &Path,
        skip: impl Fn(i32, Oid) -> bool,
    ) -> Option<JournalParts> {
        journal_parts_in(self.repo, &self.trees[i], path, skip)
    }

    /// Load the records of a journal version, which must be in a commit on disk
    /// (as the parents' journals and their predecessors are): those of its head
    /// and of its segment of `year` (a week's records are there), or all of
    /// them without one.
    fn load_journal_version<H: DeserializeOwned + Default, R: DeserializeOwned>(
        &self,
        version: &JournalVersionRef,
        year: Option<i32>,
    ) -> Result<Vec<R>, String> {
        let oid = Oid::from_str(&version.timeline_rev).map_err(|e| e.to_string())?;
        let tree = self
            .repo
            .find_commit(oid)
            .and_then(|commit| commit.tree())
            .map_err(|e| e.to_string())?;
        let skip = |segment_year, _| year.is_some_and(|year| segment_year != year);
        let text = journal_parts_in(self.repo, &tree, Path::new(&version.path), skip)
            .map(|parts| parts.joined());
        Ok(text
            .and_then(|text| read_record_file_contents::<H, R>(text.as_bytes()))
            .map(|(_, records)| records)
            .unwrap_or_default())
    }
}

/// The text of the journal at `path` in `tree`, with its segments (see
/// `hyperblame::segments`), if any.
fn journal_text_in(repo: &Repository, tree: &git2::Tree, path: &Path) -> Option<String> {
    journal_parts_in(repo, tree, path, |_, _| false).map(|parts| parts.joined())
}

/// A version of a journal as its files: its head and its segments (see
/// `hyperblame::segments`), newest first, with their years and ids.
struct JournalParts {
    head: String,
    segments: Vec<(i32, Oid, String)>,
}

impl JournalParts {
    /// The journal's text (see `segments::join`).
    fn joined(&self) -> String {
        segments::join(
            &self.head,
            self.segments.iter().map(|(_, _, text)| text.as_str()),
        )
    }

    /// `token_counts::journal_sum` of the journal's text, without joining it.
    fn sum(&self) -> i64 {
        journal_sum(&self.head)
            + self
                .segments
                .iter()
                .map(|(_, _, text)| journal_sum(text))
                .sum::<i64>()
    }

    /// The text of the journal's file at `file` (its head's, `path`, or a
    /// segment's), if it has it.
    fn file_text(&self, path: &Path, file: &Path) -> Option<&str> {
        if file == path {
            return Some(&self.head);
        }
        self.segments
            .iter()
            .find(|(year, _, _)| segments::segment_path(path, *year) == file)
            .map(|(_, _, text)| text.as_str())
    }
}

/// The journal at `path` in `tree`, if any, with its segments but those
/// `skip` gives (by their years and ids).
fn journal_parts_in(
    repo: &Repository,
    tree: &git2::Tree,
    path: &Path,
    skip: impl Fn(i32, Oid) -> bool,
) -> Option<JournalParts> {
    let blob_text =
        |oid: Oid| String::from_utf8(repo.find_blob(oid).unwrap().content().to_vec()).unwrap();
    let head = blob_text(tree.get_path(path).ok()?.id());
    let years = segments::segment_years(head.lines().next().unwrap_or(""));
    let segments = years
        .into_iter()
        .filter_map(|year| {
            let oid = tree
                .get_path(&segments::segment_path(path, year))
                .ok()?
                .id();
            (!skip(year, oid)).then(|| (year, oid, blob_text(oid)))
        })
        .collect();
    Some(JournalParts { head, segments })
}

/// Make git fast-import write out its pack and refs so that we can read the
/// commits it wrote with git2, and wait for that by asking it for the oid of
/// `mark`.
fn checkpoint(import_helper: &mut FastImport, mark: usize) {
    writeln!(import_helper.input, "checkpoint").unwrap();
    import_helper.request_mark(mark);
    import_helper.output();
    import_helper.checkpointed = mark;
}

/// The union of the journal at `path` across all parents (whose hex ids are
/// `parent_revs`), if the parents' versions differ: the files to write (the
/// journal and its segments) which differ from the first parent's.
fn union_journal<H: DeserializeOwned + Default + Serialize, R: Summarize>(
    parents: &MergeParents,
    parent_revs: &[String],
    path: &Path,
    keep_from: Option<i32>,
) -> Vec<(PathBuf, String)> {
    // (With their segments, if any.)
    let mut dir = path.as_os_str().to_owned();
    dir.push(".d");
    let dir = PathBuf::from(dir);
    let oids: Vec<(Option<Oid>, Option<Oid>)> = (0..parent_revs.len())
        .map(|i| (parents.path_oid(i, path), parents.path_oid(i, &dir)))
        .collect();
    if oids.iter().all(|oid| *oid == oids[0]) {
        // The tree already has the first parent's version.
        return vec![];
    }
    // A journal which only the first parent changed since the merge base is
    // the first parent's: the second parent's version is the base's, whose
    // records the first parent's history has, so the second parent adds
    // nothing (ex: hg's merges of closed branches into default, bookkeeping
    // which differs from its old branch heads in ~130k files).  The union
    // would only bring back the base's records which the first parent
    // dropped, ex: of a file it deleted and added again, whose history
    // started over.
    let base_oids = parents.base.as_ref().map(|base| {
        let oid = |path: &Path| base.get_path(path).ok().map(|entry| entry.id());
        (oid(path), oid(&dir))
    });
    if base_oids.is_some_and(|base| oids[1..].iter().all(|oid| *oid == base)) {
        return vec![];
    }
    let (contents, first) = union_journal_texts::<H, R>(parents, parent_revs, path);
    journal_files(path, &oids, first.as_ref(), contents, keep_from)
}

/// The ids of a journal's head and its segments' directory in each parent.
fn journal_oids(
    parents: &MergeParents,
    parent_revs: &[String],
    path: &Path,
) -> Vec<(Option<Oid>, Option<Oid>)> {
    let mut dir = path.as_os_str().to_owned();
    dir.push(".d");
    let dir = PathBuf::from(dir);
    (0..parent_revs.len())
        .map(|i| (parents.path_oid(i, path), parents.path_oid(i, &dir)))
        .collect()
}

/// A token journal of a merge: the union of its parents' versions (see
/// `union_journal`), and, if the instances that union's records add to the
/// first parent's version (the difference of their sums; see
/// `token_counts::journal_sum`) aren't the merge's change of the token's
/// instances against its first parent's files (`change`), a record for the
/// merge (`desc`) with the difference, so that the journal's records sum to
/// the token's instances.  Ex: a branch's changes which the merge didn't keep
/// (firefox's CVS conversion merged branches whose commits "deleted" files the
/// trunk kept), or a token the merge itself added (resolving a conflict).
fn merge_token_journal(
    parents: &MergeParents,
    parent_revs: &[String],
    path: &Path,
    keep_from: Option<i32>,
    change: i64,
    desc: &DetailRecordRef,
) -> Vec<(PathBuf, String)> {
    let oids = journal_oids(parents, parent_revs, path);
    let first_stands = oids.iter().all(|oid| *oid == oids[0])
        || parents.base.as_ref().is_some_and(|base| {
            let oid = |path: &Path| base.get_path(path).ok().map(|entry| entry.id());
            let mut dir = path.as_os_str().to_owned();
            dir.push(".d");
            let base_oids = (oid(path), oid(Path::new(&dir)));
            oids[1..].iter().all(|oid| *oid == base_oids)
        });
    let (union, first) = match first_stands {
        true => (None, None),
        false => {
            let (union, first) =
                union_journal_texts::<TokenHeader, TokenDeltaRecord>(parents, parent_revs, path);
            (Some(union), Some(first))
        }
    };
    if union.is_none() && change == 0 {
        return vec![];
    }
    // (The first parent's version, which the union read.)
    let first = first.unwrap_or_else(|| parents.journal_parts(0, path, |_, _| false));
    let union_adds = match &union {
        Some(union) => journal_sum(union) - first.as_ref().map_or(0, JournalParts::sum),
        None => 0,
    };
    let correction = change - union_adds;
    // (The token's instances: the first parent's, and the merge's change,
    // if the first parent's journal has its count, or none.)
    let counted = |contents: String| match &first {
        Some(first) => match segments::header_count(first.head.lines().next().unwrap_or("")) {
            Some(count) => {
                let (header, rest) = contents.split_once('\n').unwrap_or((&contents, ""));
                format!(
                    "{}\n{}",
                    segments::with_header_count(header, count + change),
                    rest
                )
                .trim_end_matches('\n')
                .to_string()
            }
            None => contents,
        },
        None => segments::change_header_count(&contents, change, true).unwrap_or(contents),
    };
    let mut contents = match (union, correction) {
        (Some(union), 0) => {
            return journal_files(path, &oids, first.as_ref(), counted(union), keep_from);
        }
        (Some(union), _) => union,
        (None, _) => first
            .as_ref()
            .map_or_else(|| "{}".to_string(), JournalParts::joined),
    };
    let record = TokenDeltaRecord::Detail(TokenDeltaDetailRecord {
        desc: desc.clone(),
        delta: TokenDeltaDetails {
            added: correction.max(0) as u32,
            removed: (-correction).max(0) as u32,
            ..Default::default()
        },
    });
    let header_end = contents.find('\n').unwrap_or(contents.len());
    contents.insert_str(
        header_end,
        &format!("\n{}", serde_json::to_string(&record).unwrap()),
    );
    journal_files(path, &oids, first.as_ref(), counted(contents), keep_from)
}

/// The files of a merge's version of a journal (its head and segments; see
/// `hyperblame::segments`) which differ from its first parent's (`first`),
/// given its `contents` (and its parents' ids, `oids`).  (Compared with the
/// first parent's texts, which the merge read, rather than hashing them, as
/// libgit2's collision-detecting SHA-1 is slow on big journals.)
fn journal_files(
    path: &Path,
    oids: &[(Option<Oid>, Option<Oid>)],
    first: Option<&JournalParts>,
    contents: String,
    keep_from: Option<i32>,
) -> Vec<(PathBuf, String)> {
    let segmented = oids.iter().any(|(_, dir)| dir.is_some());
    let Some(keep_from) = keep_from.filter(|_| segmented || contents.len() > split_bytes()) else {
        return vec![(path.to_path_buf(), contents)];
    };
    // Only the files which differ from the first parent's.
    let split = segments::split(&contents, keep_from);
    std::iter::once((path.to_path_buf(), split.head))
        .chain(
            split
                .segments
                .into_iter()
                .map(|(year, text)| (segments::segment_path(path, year), text)),
        )
        .filter(|(file, text)| first.and_then(|first| first.file_text(path, file)) != Some(text))
        .collect()
}

/// `union_journal`'s union, of the parents' versions, as the journal's text
/// (its head and segments, joined), and the first parent's version.
///
/// The other parents' segments which are the first parent's (the same year
/// and blob) aren't read: their records are the first parent's, which the
/// union has first, so they add nothing to it (`merge_versions` keeps a
/// summary's first version by its revisions and a detail's by its revision),
/// and a hot token's journal has a segment for each year since its first
/// (ex: 18 by 2016 in firefox's history), which merges mostly left as they
/// were.  (Unless the union needs summaries summarized again, from whole
/// versions as before.)
fn union_journal_texts<H: DeserializeOwned + Default + Serialize, R: Summarize>(
    parents: &MergeParents,
    parent_revs: &[String],
    path: &Path,
) -> (String, Option<JournalParts>) {
    let first = parents.journal_parts(0, path, |_, _| false);
    let first_segments: HashSet<(i32, Oid)> = first
        .iter()
        .flat_map(|parts| parts.segments.iter().map(|(year, oid, _)| (*year, *oid)))
        .collect();
    let version = |parent_rev: &String| JournalVersionRef {
        timeline_rev: parent_rev.clone(),
        path: path.to_string_lossy().into_owned(),
    };
    let texts: Vec<(JournalVersionRef, String)> = (0..parent_revs.len())
        .zip(parent_revs)
        .filter_map(|(i, parent_rev)| {
            let text = match i {
                0 => first.as_ref()?.joined(),
                _ => parents
                    .journal_parts(i, path, |year, oid| first_segments.contains(&(year, oid)))?
                    .joined(),
            };
            Some((version(parent_rev), text))
        })
        .collect();
    let refs: Vec<(JournalVersionRef, &str)> = texts
        .iter()
        .map(|(version, text)| (version.clone(), text.as_str()))
        .collect();
    let union = merge_journal_texts(&refs).unwrap_or_else(|| {
        let blobs: Vec<(JournalVersionRef, Vec<u8>)> = (0..parent_revs.len())
            .zip(parent_revs)
            .filter_map(|(i, parent_rev)| {
                Some((
                    version(parent_rev),
                    parents.journal_text(i, path)?.into_bytes(),
                ))
            })
            .collect();
        let mut header: Option<H> = None;
        let mut versions = vec![];
        for (version, blob) in &blobs {
            if let Some((h, records)) = read_record_file_contents::<H, R>(blob) {
                header.get_or_insert(h);
                versions.push((version.clone(), records));
            }
        }
        // A version is often the pred of several of the summaries.
        let mut loaded: HashMap<(JournalVersionRef, i32), Vec<R>> = HashMap::new();
        let records = merge_journal_versions(versions, &mut |version, (year, _)| {
            let key = (version.clone(), year);
            if let Some(records) = loaded.get(&key) {
                return Ok(records.clone());
            }
            let records = parents.load_journal_version::<H, R>(version, Some(year))?;
            loaded.insert(key, records.clone());
            Ok(records)
        })
        .unwrap();
        record_file_contents_to_string(&header.unwrap_or_default(), &records)
    });
    (union, first)
}

/// A journal which a merge unions across its parents or deletes: a token's,
/// with how the merge changes its instances against its first parent (see
/// `merge_token_journal`).
enum MergeJournal {
    Future(PathBuf),
    FilesDelta(PathBuf),
    Tokens(PathBuf, i64),
    Delete(PathBuf),
}

impl MergeJournal {
    fn path(&self) -> &Path {
        match self {
            MergeJournal::Future(path)
            | MergeJournal::FilesDelta(path)
            | MergeJournal::Tokens(path, _)
            | MergeJournal::Delete(path) => path,
        }
    }

    /// The files to write for the journal (its new contents and, for a token
    /// journal, segments; see `hyperblame::segments`), given the first year a
    /// token journal's head keeps.
    fn merged(
        &self,
        parents: &MergeParents,
        parent_revs: &[String],
        keep_from: Option<i32>,
        desc: &DetailRecordRef,
    ) -> Vec<(PathBuf, String)> {
        match self {
            MergeJournal::Future(path) => {
                union_journal::<FutureHeader, FutureRecord>(parents, parent_revs, path, None)
            }
            MergeJournal::FilesDelta(path) => {
                union_journal::<FileDeltaHeader, FileDeltaRecord>(parents, parent_revs, path, None)
            }
            MergeJournal::Tokens(path, change) => {
                merge_token_journal(parents, parent_revs, path, keep_from, *change, desc)
            }
            MergeJournal::Delete(_) => vec![],
        }
    }

    fn write(&self, import_helper: &mut FastImport, files: Vec<(PathBuf, String)>) {
        if let MergeJournal::Delete(path) = self {
            delete_path(import_helper, path);
        }
        for (path, contents) in files {
            write_inline_blob(import_helper, &path, contents.as_bytes());
        }
    }
}

/// How many journals a merge needs to have for us to union them on threads.
const MIN_JOURNALS_FOR_THREADS: usize = 16;

/// Union or delete the journals of a merge.  Firefox's merges can have
/// thousands of journals, whose parents' versions all need to be read and
/// parsed, so the unions are done on threads, each with its own handle on the
/// timeline repo (since git2's can't be shared between threads).  They're
/// written as they're done, since the merge's tree is the same in any order
/// (each journal's files are its own), with the journals with segments (hot
/// tokens', the slowest) done first: writing them in order had 2016's merges
/// mostly waiting on a slow journal with most of the threads idle.
fn merge_journals(
    import_helper: &mut FastImport,
    parents: &MergeParents,
    parent_revs: &[String],
    journals: &[MergeJournal],
    keep_from: Option<i32>,
    desc: &DetailRecordRef,
) {
    let num_threads = history_compute_threads("TIMELINE_COMPUTE_THREADS").min(journals.len());
    if journals.len() < MIN_JOURNALS_FOR_THREADS || num_threads < 2 {
        for journal in journals {
            journal.write(
                import_helper,
                journal.merged(parents, parent_revs, keep_from, desc),
            );
        }
        return;
    }
    let repo_path = parents.repo.path();
    let base = parents.base_oid;
    let mut order: Vec<usize> = (0..journals.len()).collect();
    order.sort_by_key(|&idx| {
        let journal = &journals[idx];
        let segmented = matches!(journal, MergeJournal::Tokens(..)) && {
            let mut dir = journal.path().as_os_str().to_owned();
            dir.push(".d");
            parents.path_oid(0, Path::new(&dir)).is_some()
        };
        !segmented
    });
    let (job_tx, job_rx) = channel::<usize>();
    for idx in order {
        job_tx.send(idx).unwrap();
    }
    drop(job_tx);
    let job_rx = Mutex::new(job_rx);
    // (Bounded, so that the merged journals wait for us to write them in it,
    // rather than piling up.)
    let (result_tx, result_rx) = sync_channel::<(usize, Vec<(PathBuf, String)>)>(2 * num_threads);
    thread::scope(|scope| {
        for _ in 0..num_threads {
            let job_rx = &job_rx;
            let result_tx = result_tx.clone();
            scope.spawn(move || {
                let repo = Repository::open(repo_path).unwrap();
                let parents = MergeParents::new(&repo, parent_revs, base);
                loop {
                    let Ok(idx) = job_rx.lock().unwrap().recv() else {
                        break;
                    };
                    let journal = &journals[idx];
                    match catch_unwind(AssertUnwindSafe(|| {
                        journal.merged(&parents, parent_revs, keep_from, desc)
                    })) {
                        Ok(contents) => result_tx.send((idx, contents)).unwrap(),
                        // The main thread would wait for this result forever.
                        Err(_) => {
                            error!("Merging {} failed", journal.path().display());
                            std::process::exit(101);
                        }
                    }
                }
            });
        }
        drop(result_tx);
        for (idx, contents) in result_rx {
            journals[idx].write(import_helper, contents);
        }
    });
}

/// The parent annotated files for the old paths of all changed files in a
/// linear revision.
type ParentAnnotated = HashMap<String, Rc<Vec<String>>>;

/// The parent annotated files' lines (see `ParentAnnotated`), borrowed, for
/// building a revision's annotated files on several threads.
type ParentLines<'a> = HashMap<&'a str, &'a [String]>;

fn parent_lines(parents: &ParentAnnotated) -> ParentLines<'_> {
    parents
        .iter()
        .map(|(path, lines)| (path.as_str(), lines.as_slice()))
        .collect()
}

fn parent_line<'a>(parents: &ParentLines<'a>, path: &str, lineno: u32) -> Option<&'a str> {
    parents.get(path)?.get(lineno as usize).map(|s| s.as_str())
}

/// How many threads a linear revision's parallel steps use (see
/// `parallel_map`): TIMELINE_MAIN_THREADS, or 8.  (In the 2026-10-25 firefox
/// reblame's 2020s, the main thread was the timeline's bottleneck, busy 80-100%
/// of the time building annotated files and prepending to journals, while most
/// of the machine was idle.)
fn main_threads() -> usize {
    static THREADS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *THREADS.get_or_init(|| {
        env::var("TIMELINE_MAIN_THREADS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(8)
            .max(1)
    })
}

/// `items.iter().map(f).collect()`, on up to `main_threads` threads, each
/// taking the next item.
fn parallel_map<T: Sync, U: Send>(items: &[T], f: impl Fn(&T) -> U + Sync) -> Vec<U> {
    let threads = main_threads().min(items.len());
    if threads <= 1 {
        return items.iter().map(f).collect();
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let done: Vec<Vec<(usize, U)>> = thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut done = vec![];
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(item) = items.get(i) else {
                            break;
                        };
                        done.push((i, f(item)));
                    }
                    done
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect()
    });
    let mut results: Vec<Option<U>> = (0..items.len()).map(|_| None).collect();
    for (i, result) in done.into_iter().flatten() {
        results[i] = Some(result);
    }
    results.into_iter().map(Option::unwrap).collect()
}

/// Build the annotated file lines for a changed file in a linear revision, and
/// which of them are its parent's lines (see `encode_annotated_from`).
fn build_linear_annotated(
    rev: &str,
    change: &FileChange,
    changes: &[FileChange],
    parents: &ParentLines,
) -> (Vec<String>, Vec<Option<u32>>) {
    let new_path = change.new_path.as_deref().unwrap();
    let old_path = change.old_path.as_deref();
    let origins = &change.inference.origins;
    let mut lines: Vec<String> = Vec::with_capacity(origins.len() + 1);
    let mut copied: Vec<Option<u32>> = Vec::with_capacity(origins.len() + 1);

    // ## Sentinel
    let parent_sentinel = old_path.and_then(|p| parent_line(parents, p, 0));
    copied.push(match (change.kind, parent_sentinel) {
        (FileChangeKind::Modified, Some(_)) => Some(0),
        _ => None,
    });
    let sentinel = match (change.kind, old_path, parent_sentinel) {
        (FileChangeKind::Modified, _, Some(line)) => line.to_string(),
        (FileChangeKind::Renamed | FileChangeKind::Copied, Some(old_path), Some(line)) => {
            let mut pred = HyperLineData::parse(line).introduced;
            pred.resolve_path(old_path);
            pred.relativize_path(new_path);
            let mut data = HyperLineData::new_introduced(rev, 0);
            data.predecessor = Some(pred);
            data.serialize()
        }
        _ => HyperLineData::new_introduced(rev, 0).serialize(),
    };
    lines.push(sentinel);

    // ## Tokens
    let mut missing_history = 0;
    for (new_idx, origin) in origins.iter().enumerate() {
        let lineno = new_idx as u32 + 1;
        copied.push(match *origin {
            TokenOrigin::Unchanged { old_lineno } if old_path == Some(new_path) => Some(old_lineno),
            _ => None,
        });
        let line = match *origin {
            TokenOrigin::Unchanged { old_lineno } => {
                let old_path = old_path.unwrap();
                match parent_line(parents, old_path, old_lineno) {
                    Some(line) if old_path == new_path => Some(line.to_string()),
                    Some(line) => {
                        let mut data = HyperLineData::parse(line);
                        data.transplant(old_path, new_path);
                        Some(data.serialize())
                    }
                    None => None,
                }
            }
            TokenOrigin::Moved {
                from_file,
                old_lineno,
            } => {
                let from_path = changes[from_file as usize].old_path.as_deref().unwrap();
                parent_line(parents, from_path, old_lineno).map(|line| {
                    let mut data = HyperLineData::parse(line);
                    // The removal marker described removals after the token's
                    // old position, which is no longer meaningful.
                    data.removal_marker = None;
                    data.transplant(from_path, new_path);
                    data.serialize()
                })
            }
            TokenOrigin::Evolved {
                from_file,
                old_lineno,
            } => {
                let from_path = changes[from_file as usize].old_path.as_deref().unwrap();
                let mut data = HyperLineData::new_introduced(rev, lineno);
                if let Some(line) = parent_line(parents, from_path, old_lineno) {
                    let mut pred = HyperLineData::parse(line).introduced;
                    pred.resolve_path(from_path);
                    pred.relativize_path(new_path);
                    data.predecessor = Some(pred);
                }
                Some(data.serialize())
            }
            TokenOrigin::Added => Some(HyperLineData::new_introduced(rev, lineno).serialize()),
        };
        lines.push(line.unwrap_or_else(|| {
            missing_history += 1;
            HyperLineData::new_introduced(rev, lineno).serialize()
        }));
    }
    if missing_history > 0 {
        warn!(
            "  {} tokens in {} lacked parent history and were treated as added",
            missing_history, new_path
        );
    }

    // ## Removal markers
    if let Some(old_path) = old_path {
        for run in &change.inference.removal_runs {
            let Some(first) = parent_line(parents, old_path, run.first_old_lineno) else {
                continue;
            };
            let mut first_removed = HyperLineData::parse(first).introduced;
            first_removed.resolve_path(old_path);
            first_removed.relativize_path(new_path);
            let host = run.host_new_lineno as usize;
            let host_line = std::mem::take(&mut lines[host]);
            let mut host_data = HyperLineData::parse(&host_line);
            host_data.removal_marker = Some(RemovalMarker {
                source_rev: Cow::Borrowed(rev),
                path: Cow::Borrowed(if old_path == new_path {
                    PATH_UNCHANGED
                } else {
                    old_path
                }),
                lineno: run.first_old_lineno,
                first_removed,
                num_removed: run.num_removed,
                num_moved: run.num_moved,
            });
            lines[host] = host_data.serialize();
        }
    }

    (lines, copied)
}

/// For a file written by a backout, give each token which is aligned with a
/// token in the file's earlier version (`base`, see `RestoreBase`) the earlier
/// token's record, unless its record has information from one of the
/// `intervening` revisions which landed in between, like a removal marker from
/// an unrelated commit (but not a predecessor from one, if the backout itself
/// introduced the token, by evolving an intervening revision's token back
/// into the earlier version's).  Records which reference the backout or the backed out
/// revisions are replaced, but so are records which only reference older
/// revisions, because the backed out revisions' and the backout's diffs can
/// shuffle records between identical tokens (ex: punctuation), moves clear
/// removal markers, and a token moved to another file and back can get a
/// record from the other file.  Returns the line numbers of the restored tokens
/// and how many tokens are still introduced by one of `backout_revs` (the
/// backout and the backed out revisions), which happens when the backout
/// didn't exactly undo the backed out revisions.
fn restore_backed_out_records(
    lines: &mut [String],
    base: &[String],
    aligned: &[Option<u32>],
    backout_revs: &BTreeSet<&str>,
    intervening: &HashSet<String>,
) -> (BTreeSet<u32>, usize) {
    // (A token which the backout itself evolved from an intervening
    // revision's, back into the earlier version's, has nothing new from it:
    // ex: `x = 1`, backed out `x = 2`, intervening `x = 3`, and the backout's
    // `x = 1`, whose `1` is the earlier version's again.)
    let has_new_info = |line: &str| {
        let data = HyperLineData::parse(line);
        let introduced = data.introduced.source_rev.as_ref();
        intervening.contains(introduced)
            || (!backout_revs.contains(introduced)
                && data
                    .predecessor
                    .is_some_and(|pred| intervening.contains(pred.source_rev.as_ref())))
            || data
                .removal_marker
                .is_some_and(|marker| intervening.contains(marker.source_rev.as_ref()))
    };
    let mut restored = BTreeSet::new();
    // The sentinel (ex: when the backout restores a file that was deleted).
    if let (Some(sentinel), Some(base_sentinel)) = (lines.first(), base.first())
        && sentinel != base_sentinel
        && !has_new_info(sentinel)
    {
        lines[0] = base_sentinel.clone();
    }
    for (idx, base_lineno) in aligned.iter().enumerate() {
        let lineno = idx + 1;
        if let Some(base_line) = base_lineno.and_then(|l| base.get(l as usize))
            && lines
                .get(lineno)
                .is_some_and(|line| line != base_line && !has_new_info(line))
        {
            lines[lineno] = base_line.clone();
            restored.insert(lineno as u32);
        }
    }
    let unrestored = lines
        .iter()
        .skip(1)
        .filter(|line| {
            backout_revs.contains(HyperLineData::parse(line).introduced.source_rev.as_ref())
        })
        .count();
    (restored, unrestored)
}

/// Build the future records for all of the physical paths touched by a linear
/// revision.
///
/// `restored` has the line numbers of tokens whose records a backout restored
/// for each path (see `restore_backed_out_records`); they aren't newly added.
fn build_linear_future(
    desc: &DetailRecordRef,
    changes: &[FileChange],
    parents: &ParentLines,
    restored: &HashMap<String, BTreeSet<u32>>,
) -> BTreeMap<String, FutureDetailRecord> {
    let mut records: BTreeMap<String, FutureDetailRecord> = BTreeMap::new();
    fn record_for<'r>(
        records: &'r mut BTreeMap<String, FutureDetailRecord>,
        desc: &DetailRecordRef,
        path: &str,
    ) -> &'r mut FutureDetailRecord {
        records
            .entry(path.to_string())
            .or_insert_with(|| FutureDetailRecord::new(desc.clone()))
    }

    for (idx, change) in changes.iter().enumerate() {
        let old_path = change.old_path.as_deref();
        let new_path = change.new_path.as_deref();

        // ## File-level changes
        match change.kind {
            FileChangeKind::Deleted => {
                record_for(&mut records, desc, old_path.unwrap())
                    .file_changes
                    .file_deleted = true;
            }
            FileChangeKind::Renamed => {
                record_for(&mut records, desc, old_path.unwrap())
                    .file_changes
                    .file_moved_to = new_path.map(str::to_string);
                record_for(&mut records, desc, new_path.unwrap())
                    .file_changes
                    .file_moved_from = old_path.map(str::to_string);
            }
            FileChangeKind::Copied => {
                let rec = record_for(&mut records, desc, new_path.unwrap());
                rec.file_changes.file_moved_from = old_path.map(str::to_string);
                rec.file_changes.file_copied = true;
            }
            FileChangeKind::Added | FileChangeKind::Modified => {}
        }

        // ## Removed tokens, recorded against the old physical path.
        if let Some(old_path) = old_path {
            for removed in &change.inference.removed {
                let Some(line) = parent_line(parents, old_path, removed.old_lineno) else {
                    continue;
                };
                // The ref's "%" means `old_path`, which is also what it means in
                // the future file for `old_path`, so no fixup is needed.
                let intro = HyperLineData::parse(line).introduced;
                let rec = record_for(&mut records, desc, old_path);
                let set = match removed.fate {
                    RemovedFate::Extinguished => &mut rec.extinguished_tokens,
                    RemovedFate::EvolvedInto { .. } => &mut rec.evolved_tokens,
                    RemovedFate::MovedTo { to_file, .. } if to_file as usize != idx => {
                        &mut rec.moved_out_tokens
                    }
                    // Moves within the same file don't need to be recorded.
                    RemovedFate::MovedTo { .. } => continue,
                };
                token_ref_set_insert(set, &intro.source_rev, &intro.path, intro.lineno);
            }
        }

        // ## Added and moved-in tokens, recorded against the new physical path.
        if let Some(new_path) = new_path {
            let restored = restored.get(new_path);
            for (new_idx, origin) in change.inference.origins.iter().enumerate() {
                if restored.is_some_and(|r| r.contains(&(new_idx as u32 + 1))) {
                    continue;
                }
                match *origin {
                    TokenOrigin::Added | TokenOrigin::Evolved { .. } => {
                        record_for(&mut records, desc, new_path)
                            .added_tokens
                            .insert(new_idx as u32 + 1);
                    }
                    TokenOrigin::Moved {
                        from_file,
                        old_lineno,
                    } if from_file as usize != idx => {
                        let from_path = changes[from_file as usize].old_path.as_deref().unwrap();
                        let Some(line) = parent_line(parents, from_path, old_lineno) else {
                            continue;
                        };
                        let mut intro = HyperLineData::parse(line).introduced;
                        intro.resolve_path(from_path);
                        intro.relativize_path(new_path);
                        token_ref_set_insert(
                            &mut record_for(&mut records, desc, new_path).moved_in_tokens,
                            &intro.source_rev,
                            &intro.path,
                            intro.lineno,
                        );
                    }
                    _ => {}
                }
            }
        }
    }

    records.retain(|_, rec| !rec.is_empty());
    records
}

#[allow(clippy::too_many_arguments)]
fn process_linear_revision(
    import_helper: &mut FastImport,
    data: &TimelineData,
    files: &[FileChange],
    token_totals: &BTreeMap<String, TokenDeltaDetails>,
    timeline_parents: &[TimelineRepoCommit],
    timeline_commits: &TimelineCommits,
    consolidation: Option<&Consolidation>,
    num_summaries: &mut usize,
) -> BTreeMap<String, RevFileSummaryRecord> {
    let rev = data.meta.source_rev.to_string();
    let parent = timeline_parents.first();
    let desc = DetailRecordRef {
        source_rev: rev.clone(),
        syntax_rev: data.meta.syntax_rev.to_string(),
        iso_date: data.iso_date.clone(),
        backs_out: data.backed_out.clone(),
    };
    let backout_revs: BTreeSet<&str> = std::iter::once(rev.as_str())
        .chain(data.backed_out.iter().map(String::as_str))
        .collect();
    let mut phase_start = Instant::now();

    // ## Load the parent annotated files.
    let mut parent_annotated: ParentAnnotated = HashMap::new();
    // (And what encoding their next versions from them needs, with their
    // contents, if we have that; see `DecodedAnnotated`.)
    let mut parent_encoded: HashMap<String, (Rc<EncodedFile>, Rc<[u8]>)> = HashMap::new();
    if parent.is_some() {
        // Along with the other files we read from the parent, below.
        let mut paths = vec![];
        for change in files {
            if let Some(old_path) = &change.old_path {
                paths.push(annotated_path(old_path));
                paths.push(future_path(old_path));
            }
            if let Some(new_path) = &change.new_path {
                paths.push(future_path(new_path));
                let from_path = match change.kind {
                    FileChangeKind::Renamed | FileChangeKind::Copied => {
                        change.old_path.as_ref().unwrap()
                    }
                    _ => new_path,
                };
                paths.push(files_delta_path(from_path));
            }
        }
        for (token, delta) in token_totals {
            if delta.has_non_move_changes() {
                paths.push(token_timeline_path(token));
            }
        }
        prefetch_parent_paths(import_helper, paths);

        // (Those we didn't keep decoded are decoded on several threads; see
        // `parallel_map`.)
        let mut to_decode: Vec<(String, Rc<[u8]>)> = vec![];
        let mut seen: HashSet<&str> = HashSet::new();
        for change in files {
            if let Some(old_path) = &change.old_path
                && seen.insert(old_path)
            {
                // (Nothing has been modified in the new commit yet.)
                let path = annotated_path(old_path);
                match read_path_blob(import_helper, ReadFrom::Active, &path) {
                    Some(blob) => {
                        if let Some(encoded) = import_helper.decoded.encoded(&path, &blob) {
                            parent_encoded.insert(old_path.clone(), (encoded, blob.clone()));
                        }
                        match import_helper.decoded.kept_lines(&path, &blob) {
                            Some(lines) => {
                                parent_annotated.insert(old_path.clone(), lines);
                            }
                            None => to_decode.push((old_path.clone(), blob)),
                        }
                    }
                    None => {
                        parent_annotated.insert(old_path.clone(), Rc::new(vec![]));
                    }
                }
            }
        }
        let blobs: Vec<&[u8]> = to_decode.iter().map(|(_, blob)| &**blob).collect();
        let decoded = parallel_map(&blobs, |blob| annotated_lines(blob));
        for ((old_path, _), lines) in to_decode.into_iter().zip(decoded) {
            parent_annotated.insert(old_path, Rc::new(lines));
        }
    }

    phase_start = import_helper.phases.add(Phase::Read, phase_start);

    // ## Deletions (before modifications so renames/swaps work out)
    // The journal paths deleted or written so far; see `prepend_journal_record`.
    let mut touched: HashSet<PathBuf> = HashSet::new();
    for change in files {
        if matches!(
            change.kind,
            FileChangeKind::Deleted | FileChangeKind::Renamed
        ) {
            let old_path = change.old_path.as_deref().unwrap();
            delete_path(import_helper, &annotated_path(old_path));
            delete_path(import_helper, &files_delta_path(old_path));
            touched.insert(files_delta_path(old_path));
        }
    }

    // ## Annotated files
    // Built and encoded on several threads (see `parallel_map`), in batches,
    // and written in order: only reading backouts' restore bases (first, from
    // their commits) and writing use git fast-import.
    let mut restored_tokens: HashMap<String, BTreeSet<u32>> = HashMap::new();
    let (mut num_restored, mut num_unrestored) = (0, 0);
    let parents = parent_lines(&parent_annotated);
    let previous_encoded: HashMap<&str, (&EncodedFile, &[u8])> = parent_encoded
        .iter()
        .map(|(path, (encoded, contents))| (path.as_str(), (&**encoded, &**contents)))
        .collect();
    let annotated: Vec<(&FileChange, Option<Vec<String>>)> = files
        .iter()
        .filter(|change| change.new_path.is_some())
        .map(|change| {
            let base = change.restore.as_ref().and_then(|restore| {
                let base_commit = timeline_commits.get(restore.syntax_rev)?;
                let blob = read_path_blob(
                    import_helper,
                    ReadFrom::Commit(&base_commit),
                    &annotated_path(change.new_path.as_ref().unwrap()),
                )?;
                Some(annotated_lines(&blob))
            });
            (change, base)
        })
        .collect();
    let (min_lines, check_encoded) = (
        import_helper.decoded.min_lines,
        import_helper.decoded.check_encoded,
    );
    let mut batches: Vec<&[(&FileChange, Option<Vec<String>>)]> = vec![];
    let (mut start, mut tokens) = (0, 0);
    for (i, (change, _)) in annotated.iter().enumerate() {
        let file_tokens = change.inference.origins.len();
        if i > start
            && (i - start >= ANNOTATED_BATCH || tokens + file_tokens > ANNOTATED_BATCH_TOKENS)
        {
            batches.push(&annotated[start..i]);
            (start, tokens) = (i, 0);
        }
        tokens += file_tokens;
    }
    if start < annotated.len() {
        batches.push(&annotated[start..]);
    }
    for batch in batches {
        let built = parallel_map(batch, |(change, base)| {
            let new_path = change.new_path.as_ref().unwrap();
            let (mut lines, copied) = build_linear_annotated(&rev, change, files, &parents);
            let restored = base.as_ref().map(|base_lines| {
                let restore = change.restore.as_ref().unwrap();
                restore_backed_out_records(
                    &mut lines,
                    base_lines,
                    &restore.aligned,
                    &backout_revs,
                    &restore.intervening,
                )
            });
            // (From the parent's version, if it's the same file's; see
            // `DecodedAnnotated`.)
            let previous = change
                .old_path
                .as_ref()
                .filter(|old_path| *old_path == new_path)
                .and_then(|old_path| {
                    let (encoded, contents) = previous_encoded.get(old_path.as_str())?;
                    let lines = parents.get(old_path.as_str())?;
                    Some((*lines, *encoded, *contents))
                });
            let (text, encoded, encoded_from) =
                DecodedAnnotated::encode(min_lines, check_encoded, &lines, &copied, previous);
            (lines, text, encoded, encoded_from, restored)
        });
        for ((change, _), (lines, text, encoded, encoded_from, restored)) in batch.iter().zip(built)
        {
            let new_path = change.new_path.as_ref().unwrap();
            debug!("  Writing annotated {}", new_path);
            if let Some((restored, unrestored)) = restored {
                num_restored += restored.len();
                num_unrestored += unrestored;
                restored_tokens.insert(new_path.clone(), restored);
            }
            if encoded_from {
                import_helper.decoded.encoded_from += 1;
            }
            let path = annotated_path(new_path);
            write_inline_blob(import_helper, &path, text.as_bytes());
            if let Some(Some(CachedPath::Blob(written))) = import_helper.cache.pending.get(&path) {
                let written = written.clone();
                import_helper.decoded.wrote(&path, &written, lines, encoded);
            }
        }
    }
    if !data.backed_out.is_empty() {
        info!(
            "  Backout of {}: restored {} token records; {} tokens are still attributed to the \
             backout or the backed out revisions",
            data.backed_out.join(", "),
            num_restored,
            num_unrestored
        );
    }

    phase_start = import_helper.phases.add(Phase::Annotated, phase_start);

    // ## Future journals
    let future_records = build_linear_future(&desc, files, &parents, &restored_tokens);
    let prepends = future_records
        .into_iter()
        .map(|(path, record)| JournalPrepend {
            path: future_path(&path),
            record: FutureRecord::Detail(record),
            keep_from: None,
            count_change: None,
        })
        .collect();
    *num_summaries += prepend_journal_records::<FutureHeader, FutureRecord>(
        import_helper,
        parent,
        prepends,
        consolidation,
        &mut touched,
    );

    phase_start = import_helper.phases.add(Phase::Future, phase_start);

    // ## Files-delta journals
    // (Those of files written where they were, at paths the revision hasn't
    // touched, together, after the others, ex: renames' and copies'.  Either way
    // each reads its parent's version: a copy of a file the revision also
    // changed reads it from the parent once it's touched.)
    let mut summaries = BTreeMap::new();
    let mut prepends = vec![];
    for change in files {
        let summary_path = change
            .new_path
            .as_ref()
            .or(change.old_path.as_ref())
            .unwrap();
        // (A file rewritten in place is its removal and its addition, at the
        // same path: both of their changes; see `FileSyntaxDelta::merge`.)
        match summaries.entry(summary_path.clone()) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(RevFileSummaryRecord {
                    delta: change.delta.clone(),
                });
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                entry.get_mut().delta.merge(&change.delta)
            }
        }
        let Some(new_path) = &change.new_path else {
            continue;
        };
        let from_path = match change.kind {
            FileChangeKind::Renamed | FileChangeKind::Copied => change.old_path.as_ref().unwrap(),
            _ => new_path,
        };
        let record = FileDeltaRecord::Detail(FileDeltaDetailRecord {
            desc: desc.clone(),
            delta: change.delta.clone(),
        });
        let path = files_delta_path(new_path);
        if from_path == new_path && !touched.contains(&path) {
            prepends.push(JournalPrepend {
                path,
                record,
                keep_from: None,
                count_change: None,
            });
            continue;
        }
        *num_summaries += prepend_journal_record::<FileDeltaHeader, FileDeltaRecord>(
            import_helper,
            parent,
            &files_delta_path(from_path),
            &path,
            record,
            consolidation,
            None,
            &mut touched,
            None,
        );
    }
    *num_summaries += prepend_journal_records::<FileDeltaHeader, FileDeltaRecord>(
        import_helper,
        parent,
        prepends,
        consolidation,
        &mut touched,
    );

    phase_start = import_helper.phases.add(Phase::FilesDelta, phase_start);

    // ## Token journals
    let token_keep_from = keep_from(&data.iso_date);
    let prepends = token_totals
        .iter()
        .filter(|(_, delta)| delta.has_non_move_changes())
        .map(|(token, delta)| JournalPrepend {
            path: token_timeline_path(token),
            record: TokenDeltaRecord::Detail(TokenDeltaDetailRecord {
                desc: desc.clone(),
                delta: delta.clone(),
            }),
            keep_from: token_keep_from,
            count_change: Some(
                (delta.added + delta.evolved_from) as i64
                    - (delta.removed + delta.evolved_into) as i64,
            ),
        })
        .collect();
    *num_summaries += prepend_journal_records::<TokenHeader, TokenDeltaRecord>(
        import_helper,
        parent,
        prepends,
        consolidation,
        &mut touched,
    );
    import_helper.phases.add(Phase::Tokens, phase_start);

    summaries
}

fn process_merge_revision(
    import_helper: &mut FastImport,
    data: &TimelineData,
    merge: &MergeChanges,
    parents: &MergeParents,
    parent_revs: &[String],
) {
    let rev = data.meta.source_rev.to_string();

    // ## Annotated files
    for change in &merge.files {
        if let Some(removed_path) = &change.removed_path {
            delete_path(import_helper, &annotated_path(removed_path));
        }
    }
    for change in &merge.files {
        let Some(new_path) = &change.new_path else {
            continue;
        };
        let new_annotated = annotated_path(new_path);

        // Fast path: propagate an identical parent's annotated file.
        let identical = change
            .parents
            .iter()
            .enumerate()
            .find_map(|(i, m)| match m {
                Some(ParentMapping::Identical { path }) => Some((i, path)),
                _ => None,
            });
        if let Some((i, path)) = identical
            && path == new_path
            && let Some(oid) = parents.path_oid(i, &annotated_path(path))
        {
            write_existing_blob(import_helper, &new_annotated, &oid.to_string());
            continue;
        }

        let mut lines: Vec<Option<String>> = vec![None; change.num_tokens as usize + 1];
        // Process parents in reverse so the first parent takes precedence.
        for (i, mapping) in change.parents.iter().enumerate().rev() {
            let Some(mapping) = mapping else {
                continue;
            };
            let (path, unchanged) = match mapping {
                ParentMapping::Identical { path } => (path, None),
                ParentMapping::Diffed { path, unchanged } => (path, Some(unchanged)),
            };
            let Some(blob) = parents.path_blob(i, &annotated_path(path)) else {
                continue;
            };
            let parent_lines = annotated_lines(&blob);
            let mut take = |new_lineno: usize, old_lineno: usize| {
                if let Some(line) = parent_lines.get(old_lineno) {
                    let mut data = HyperLineData::parse(line);
                    data.transplant(path, new_path);
                    lines[new_lineno] = Some(data.serialize());
                }
            };
            // The sentinel.
            take(0, 0);
            match unchanged {
                None => {
                    for lineno in 1..=change.num_tokens as usize {
                        take(lineno, lineno);
                    }
                }
                Some(unchanged) => {
                    for (new_idx, old_lineno) in unchanged.iter().enumerate() {
                        if let Some(old_lineno) = old_lineno {
                            take(new_idx + 1, *old_lineno as usize);
                        }
                    }
                }
            }
        }
        let lines: Vec<String> = lines
            .into_iter()
            .enumerate()
            .map(|(lineno, line)| {
                line.unwrap_or_else(|| {
                    HyperLineData::new_introduced(&rev, lineno as u32).serialize()
                })
            })
            .collect();
        write_inline_blob(
            import_helper,
            &new_annotated,
            join_annotated(&lines).as_bytes(),
        );
    }

    // ## Journals
    let mut journals = vec![];
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for (path, exists) in &merge.candidate_paths {
        journals.push(MergeJournal::Future(future_path(path)));
        if *exists {
            journals.push(MergeJournal::FilesDelta(files_delta_path(path)));
        } else {
            journals.push(MergeJournal::Delete(files_delta_path(path)));
        }
    }
    // (The token journals whose tokens' instances the merge changes, which get
    // records for the merge, and those which differ between the parents,
    // below; the others are the first parent's.)
    let token_change = |token: &str| merge.token_changes.get(token).copied().unwrap_or(0);
    for token in merge.token_changes.keys() {
        journals.push(MergeJournal::Tokens(
            token_timeline_path(token),
            token_change(token),
        ));
    }
    seen.extend(journals.iter().map(|journal| journal.path().to_path_buf()));
    // (And the journals which differ between the parents' timeline commits but
    // weren't candidates, whose files exist in the merge if the first parent
    // has them and the merge doesn't remove them, or the merge adds them.)
    let removed: HashSet<&str> = merge
        .files
        .iter()
        .filter_map(|change| change.removed_path.as_deref())
        .collect();
    let added: HashSet<&str> = merge
        .files
        .iter()
        .filter_map(|change| change.new_path.as_deref())
        .collect();
    // With a merge base, the journals which the other parent left as the
    // base's are the first parent's (see `union_journal` and
    // `merge_token_journal`), so only those it changed are unioned (`changed`),
    // and the others needn't be looked up in each parent's tree on the merge
    // threads: for hg's merges of closed branches into default (37 on
    // 2015-01-28), which differ from their old branch heads in ~130k files,
    // that was most of their ~30 s each.  So the token and future journals
    // which differ between the parents needn't be found either (which for those
    // merges is everything the first parent's history changed since 2010); the
    // files-delta journals are, as those whose files the merge lacks are
    // deleted.
    let changed = other_parent_changed_journals(parents);
    let differing = match &changed {
        Some(changed) => {
            let mut paths = BTreeSet::new();
            for other in &parents.trees[1..] {
                add_differing_journals(
                    parents.repo,
                    &parents.trees[0],
                    other,
                    &["files-delta"],
                    &mut paths,
                );
            }
            paths.extend(
                changed
                    .iter()
                    .filter(|path| !path.starts_with("files-delta"))
                    .cloned(),
            );
            paths
        }
        None => differing_journals(parents),
    };
    for path in differing {
        if seen.contains(&path) {
            continue;
        }
        let path_str = path.to_string_lossy();
        let journal = if path_str.starts_with("tokens/") {
            // (The journal's file name is its token's.)
            let token = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_suffix(".ndjson"))
                .unwrap_or_default();
            MergeJournal::Tokens(path.clone(), token_change(token))
        } else if path_str.starts_with("future/") {
            MergeJournal::Future(path.clone())
        } else {
            let source = path_str
                .strip_prefix("files-delta/")
                .and_then(|rest| rest.strip_suffix(".ndjson"))
                .unwrap_or_default();
            let exists = added.contains(source)
                || (!removed.contains(source)
                    && parents.path_oid(0, &annotated_path(source)).is_some());
            if exists {
                MergeJournal::FilesDelta(path.clone())
            } else {
                MergeJournal::Delete(path.clone())
            }
        };
        seen.insert(path);
        journals.push(journal);
    }
    // (Of those, only the ones the other parent changed are unioned (see
    // above), and token journals whose instances the merge changes get their
    // records, and deleted journals are deleted, regardless.)
    if let Some(changed) = changed {
        journals.retain(|journal| match journal {
            MergeJournal::Delete(_) => true,
            MergeJournal::Tokens(path, change) => *change != 0 || changed.contains(path),
            MergeJournal::Future(path) | MergeJournal::FilesDelta(path) => changed.contains(path),
        });
    }
    let desc = DetailRecordRef {
        source_rev: rev.clone(),
        syntax_rev: data.meta.syntax_rev.to_string(),
        iso_date: data.iso_date.clone(),
        backs_out: vec![],
    };
    merge_journals(
        import_helper,
        parents,
        parent_revs,
        &journals,
        keep_from(&data.iso_date),
        &desc,
    );
}

/// The journals (`tokens/`, `future/`, and `files-delta/` paths, with
/// segments' paths as their journals') which differ between a merge's first
/// parent and its other parents.
fn differing_journals(parents: &MergeParents) -> BTreeSet<PathBuf> {
    let mut paths = BTreeSet::new();
    for other in &parents.trees[1..] {
        add_differing_journals(
            parents.repo,
            &parents.trees[0],
            other,
            &JOURNAL_DIRS,
            &mut paths,
        );
    }
    paths
}

/// The directories of the journals.
const JOURNAL_DIRS: [&str; 3] = ["tokens", "future", "files-delta"];

/// The journals which a two-parent merge's other parent changed since their
/// merge base (see `differing_journals`), if it has one.
fn other_parent_changed_journals(parents: &MergeParents) -> Option<HashSet<PathBuf>> {
    let [_, other] = &parents.trees[..] else {
        return None;
    };
    let mut paths = BTreeSet::new();
    add_differing_journals(
        parents.repo,
        parents.base.as_ref()?,
        other,
        &JOURNAL_DIRS,
        &mut paths,
    );
    Some(paths.into_iter().collect())
}

/// Add the journals in `dirs` which differ between `a` and `b` (see
/// `differing_journals`) to `paths`.
fn add_differing_journals(
    repo: &Repository,
    a: &git2::Tree,
    b: &git2::Tree,
    dirs: &[&str],
    paths: &mut BTreeSet<PathBuf>,
) {
    for prefix in dirs.iter().copied() {
        let a = subtree(repo, a, prefix);
        let b = subtree(repo, b, prefix);
        let mut blobs = vec![];
        differing_blobs(repo, a.as_ref(), b.as_ref(), Path::new(prefix), &mut blobs);
        for path in blobs {
            // (A segment, `PATH.d/YEAR.ndjson`, is its journal's.)
            let text = path.to_string_lossy();
            paths.insert(match text.find(".ndjson.d/") {
                Some(at) => PathBuf::from(&text[..at + ".ndjson".len()]),
                None => path,
            });
        }
    }
}

/// The paths (under `prefix`) of the blobs which differ between two trees,
/// recursing only into subtrees whose ids differ.  (libgit2's tree diff takes
/// ~8 times as long, ex: 1.5s for a merge on the firefox history window.)
fn differing_blobs(
    repo: &Repository,
    a: Option<&git2::Tree>,
    b: Option<&git2::Tree>,
    prefix: &Path,
    out: &mut Vec<PathBuf>,
) {
    if a.map(|t| t.id()) == b.map(|t| t.id()) {
        return;
    }
    // Each name's (id, whether it's a tree) in each tree.
    type Side = Option<(Oid, bool)>;
    let mut entries: BTreeMap<Vec<u8>, (Side, Side)> = BTreeMap::new();
    for (tree, first) in [(a, true), (b, false)] {
        for entry in tree.into_iter().flat_map(|tree| tree.iter()) {
            let side = Some((entry.id(), entry.kind() == Some(ObjectType::Tree)));
            let slot = entries.entry(entry.name_bytes().to_vec()).or_default();
            if first {
                slot.0 = side;
            } else {
                slot.1 = side;
            }
        }
    }
    for (name, (x, y)) in entries {
        if x.map(|(id, _)| id) == y.map(|(id, _)| id) {
            continue;
        }
        let path = prefix.join(String::from_utf8_lossy(&name).as_ref());
        let tree_of = |side: Side| {
            side.filter(|(_, is_tree)| *is_tree)
                .and_then(|(id, _)| repo.find_tree(id).ok())
        };
        let (x_tree, y_tree) = (tree_of(x), tree_of(y));
        if x_tree.is_some() || y_tree.is_some() {
            differing_blobs(repo, x_tree.as_ref(), y_tree.as_ref(), &path, out);
        }
        if x.is_some_and(|(_, is_tree)| !is_tree) || y.is_some_and(|(_, is_tree)| !is_tree) {
            out.push(path);
        }
    }
}

fn write_rev_summary(rev_summary_root: &Path, summary: &RevSummaryRecord) {
    let path = rev_summary_root.join(rev_summary_path(&summary.source_rev));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, serde_json::to_string(summary).unwrap()).unwrap();
}

/// Write the rev-summary of a revision with all of its file deltas: those, or
/// for one changing too many files to list them, totals, and the index of the
/// tokens its files changed (see `rev_token_index`).  (Here, on the writer's
/// thread, rather than on the main thread.)
fn write_new_rev_summary(rev_summary_root: &Path, mut summary: RevSummaryRecord) {
    if summary.file_deltas.len() > MAX_REV_SUMMARY_FILES {
        let index = rev_token_index::encode(rev_token_index::indexed_files(&summary.file_deltas));
        let path = rev_summary_root.join(rev_token_index_path(&summary.source_rev));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, index).unwrap();
    }
    let (file_deltas, file_totals) =
        file_deltas_or_totals(std::mem::take(&mut summary.file_deltas));
    summary.file_deltas = file_deltas;
    summary.file_totals = file_totals;
    write_rev_summary(rev_summary_root, &summary);
}

/// Record in the rev-summary of `backed_out_rev` that `backout_rev` backed it
/// out.
fn mark_rev_summary_backed_out(rev_summary_root: &Path, backed_out_rev: &str, backout_rev: &str) {
    let path = rev_summary_root.join(rev_summary_path(backed_out_rev));
    let Some(mut summary) = fs::read_to_string(&path)
        .ok()
        .and_then(|contents| serde_json::from_str::<RevSummaryRecord>(&contents).ok())
    else {
        warn!(
            "No rev-summary for {} to mark as backed out by {}",
            backed_out_rev, backout_rev
        );
        return;
    };
    if !summary.backed_out_by.iter().any(|r| r == backout_rev) {
        summary.backed_out_by.push(backout_rev.to_string());
        write_rev_summary(rev_summary_root, &summary);
    }
}

/// Writes rev-summaries on a thread of its own, in order (serializing big
/// revisions' took the main thread a while), and records backouts in their
/// targets' rev-summaries after those are written.  `wait` returns once what
/// was sent is done, which marking revisions processed (their notes) waits for,
/// as their rev-summaries must exist by then.
struct RevSummaryWriter {
    jobs: Option<Sender<RevSummaryJob>>,
    thread: Option<thread::JoinHandle<()>>,
}

enum RevSummaryJob {
    Write(Box<RevSummaryRecord>),
    /// (A backed out revision, and its backout.)
    MarkBackedOut(String, String),
    Wait(Sender<()>),
}

impl RevSummaryWriter {
    fn new(rev_summary_root: &Path) -> RevSummaryWriter {
        let (jobs, received) = channel::<RevSummaryJob>();
        let root = rev_summary_root.to_path_buf();
        let thread = thread::spawn(move || {
            for job in received {
                match job {
                    RevSummaryJob::Write(summary) => write_new_rev_summary(&root, *summary),
                    RevSummaryJob::MarkBackedOut(backed_out_rev, backout_rev) => {
                        mark_rev_summary_backed_out(&root, &backed_out_rev, &backout_rev)
                    }
                    RevSummaryJob::Wait(done) => {
                        let _ = done.send(());
                    }
                }
            }
        });
        RevSummaryWriter {
            jobs: Some(jobs),
            thread: Some(thread),
        }
    }

    fn send(&self, job: RevSummaryJob) {
        self.jobs
            .as_ref()
            .unwrap()
            .send(job)
            .expect("the rev-summary writer failed");
    }

    /// Wait for what was sent to be written.
    fn wait(&self) {
        let (done, wait) = channel();
        self.send(RevSummaryJob::Wait(done));
        wait.recv().expect("the rev-summary writer failed");
    }

    fn finish(mut self) {
        drop(self.jobs.take());
        self.thread.take().unwrap().join().unwrap();
    }
}

/// How many revisions' timeline commits we write before finishing the first of
/// them (see `UnfinishedRevision`): finishing each once the next one was
/// written, waiting for git fast-import's answer had the main thread and it
/// taking turns, in firefox's 2020s.
const UNFINISHED_REVISIONS: usize = 16;

/// A revision whose timeline commit we've written, but not the rev-summary and
/// note which need its id.
struct UnfinishedRevision {
    mark: usize,
    /// The rev-summary, but for `timeline_rev`.
    summary: RevSummaryRecord,
    source_rev: Oid,
    /// The commit time, for the note.
    time: i64,
}

impl UnfinishedRevision {
    fn finish(
        mut self,
        import_helper: &mut FastImport,
        notes: &mut NotesWriter,
        rev_summaries: &RevSummaryWriter,
    ) {
        self.summary.timeline_rev = import_helper.mark_rev(self.mark);
        let timeline_rev = self.summary.timeline_rev.clone();
        let backout = self.summary.source_rev.clone();
        let backs_out = self.summary.backs_out.clone();
        rev_summaries.send(RevSummaryJob::Write(Box::new(self.summary)));
        for backed_out_rev in backs_out {
            rev_summaries.send(RevSummaryJob::MarkBackedOut(
                backed_out_rev,
                backout.clone(),
            ));
        }

        // Only record the revision as processed once its rev-summary exists.
        notes.add(self.source_rev, &timeline_rev, self.time);
        if notes.num_pending() >= NOTES_BATCH_SIZE {
            rev_summaries.wait();
            notes.flush(&mut import_helper.input).unwrap();
        }
    }
}

/// `--pairings SOURCE_REPO SYNTAX_REPO < SOURCE_REVS`: each linear source
/// revision's file pairings (renames and copies), as its preprocessing decides
/// them, and how long that took, without writing anything (ex: to check
/// changes to the pairings on a tree's history; on THREADS threads, 4 by
/// default), and then the time spent looking for copies from unchanged files
/// (see `unmodified_copy_source`).
fn print_pairings(source_path: &str, syntax_path: &str) {
    let revs: Vec<Oid> = std::io::stdin()
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| Oid::from_str(line.trim()).ok())
        .collect();
    let threads = env::var("THREADS")
        .ok()
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or(4)
        .max(1);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let started = Instant::now();
    thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                let source = Repository::open(source_path).unwrap();
                let syntax = Repository::open(syntax_path).unwrap();
                let mapping = SourceMapping::open(&syntax, &NotesRefs::from_env(&syntax, "HEAD"));
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(&rev) = revs.get(i) else {
                        break;
                    };
                    let Some(commit) = mapping
                        .lookup(&syntax, rev)
                        .and_then(|syntax_rev| syntax.find_commit(syntax_rev).ok())
                    else {
                        println!("{} has no syntax commit", rev);
                        continue;
                    };
                    if commit.parent_count() > 1 {
                        println!("{} is a merge", rev);
                        continue;
                    }
                    let message = source
                        .find_commit(rev)
                        .map(|c| c.message().unwrap_or("").to_string())
                        .unwrap_or_default();
                    let start = Instant::now();
                    let changes =
                        preprocess_linear(&syntax, &commit, &InferenceConfig::default(), &message);
                    let elapsed = start.elapsed().as_secs_f64();
                    let Ok(RevisionChanges::Linear { files, .. }) = changes else {
                        println!("{} failed", rev);
                        continue;
                    };
                    let mut out = format!("{} {:.3}s {} files", rev, elapsed, files.len());
                    for file in &files {
                        if matches!(file.kind, FileChangeKind::Renamed | FileChangeKind::Copied) {
                            out.push_str(&format!(
                                "\n  {:?} {} -> {}",
                                file.kind,
                                file.old_path.as_deref().unwrap_or_default(),
                                file.new_path.as_deref().unwrap_or_default()
                            ));
                        }
                    }
                    println!("{}", out);
                }
            });
        }
    });
    println!(
        "{} revisions in {:.1}s; looking for copies from unchanged files: {:.3}s (threads' time) for {} added files",
        revs.len(),
        started.elapsed().as_secs_f64(),
        COPY_SEARCH_NANOS.load(std::sync::atomic::Ordering::Relaxed) as f64 / 1e9,
        COPY_SEARCH_FILES.load(std::sync::atomic::Ordering::Relaxed)
    );
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    // The history repos are ours and git fast-import already hashed what it
    // wrote, so libgit2 needn't hash every object it reads to check it (the
    // collision-detecting SHA-1 was over a tenth of the compute threads' time).
    git2::opts::strict_hash_verification(false);
    // libgit2 maps windows of pack files (shared by all of our Repository
    // handles) under a global lock, and unmaps the least recently used ones
    // when more than a limit (8 GB by default) is mapped, which with the full
    // firefox history's 100 GB of timeline packs had the merge threads taking
    // turns unmapping and mapping windows.  Mapping only takes address space.
    unsafe { git2::opts::set_mwindow_mapped_limit(1 << 40) }.unwrap();
    // libgit2 only caches trees of up to 4 KB, and 256 MB of objects for all
    // of the process's repositories (each compute thread has its own).  In the
    // 4-year firefox reblame, that was full, the compute threads' diffs of the
    // syntax repo's trees had them mostly waiting for each other on libgit2's
    // pack locks, and each chunk's rate fell from about 1,000 revisions a
    // minute to 330.
    unsafe { git2::opts::set_cache_object_limit(git2::ObjectType::Tree, 16 << 20) }.unwrap();
    unsafe { git2::opts::set_cache_max_size(4 << 30) }.unwrap();

    let args: Vec<_> = env::args().collect();
    if args.len() == 4 && args[1] == "--pairings" {
        print_pairings(&args[2], &args[3]);
        return;
    }
    if args.len() != 5 {
        eprintln!(
            "Usage: {} SOURCE_REPO SYNTAX_REPO TIMELINE_REPO REV_SUMMARIES_DIR",
            args[0]
        );
        std::process::exit(1);
    }
    let source_repo_path = args[1].to_string();
    let syntax_repo_path = args[2].to_string();
    let syntax_repo = Repository::open(&syntax_repo_path).unwrap();
    let timeline_repo = Repository::open(&args[3]).unwrap();
    let rev_summary_root = PathBuf::from(&args[4]);

    let blame_ref = env::var("BLAME_REF").ok().unwrap_or("HEAD".to_string());
    let commit_limit = env::var("COMMIT_LIMIT")
        .ok()
        .and_then(|x| x.parse::<usize>().ok())
        .unwrap_or(0);
    let use_cinnabar = env::var("CINNABAR").map_or(true, |v| v != "0");
    // git fast-import keeps every pack it writes (with a .keep file) until it
    // exits, so that repacking can't delete them from under it, and each
    // checkpoint writes one (as does each run).  We checkpoint before most
    // merges (see `MergeParents`), so over a history with many merges, a run's
    // packs pile up (ex: ~735 in 10,000 revisions of firefox's 2008 history),
    // slowing every object lookup, and nothing can combine them.  So with
    // MAX_CHECKPOINTS, we end the run after that many checkpoints, exiting with
    // ENDED_EARLY_EXIT_CODE, and scripts/build-history.py repacks them before
    // it runs us again.
    let max_checkpoints = env::var("MAX_CHECKPOINTS")
        .ok()
        .and_then(|x| x.parse::<usize>().ok())
        .filter(|&max| max > 0);
    // Likewise, with MAX_WRITTEN_BYTES, we end the run once we've given git
    // fast-import that many bytes of blobs, which bounds how much there is for
    // scripts/build-history.py to repack after a run, since we rewrite whole
    // journals: ex: ~350 GiB in 10,000 revisions of firefox's 2020 history.
    let max_written_bytes = env::var("MAX_WRITTEN_BYTES")
        .ok()
        .and_then(|x| x.parse::<u64>().ok())
        .filter(|&max| max > 0);

    // The syntax repo's notes map source revisions to the syntax commits, which
    // we need to resolve backouts, and the timeline repo's notes map them to the
    // timeline commits we've already written.
    let syntax_notes_refs = NotesRefs::from_env(&syntax_repo, &blame_ref);
    let syntax_mapping = SourceMapping::open(&syntax_repo, &syntax_notes_refs);
    require_notes_for_existing_branch(
        &syntax_repo,
        &blame_ref,
        &syntax_notes_refs,
        &syntax_mapping,
    );
    let notes_refs = NotesRefs::from_env(&timeline_repo, &blame_ref);
    let mut mapping = SourceMapping::open(&timeline_repo, &notes_refs);
    require_notes_for_existing_branch(&timeline_repo, &blame_ref, &notes_refs, &mapping);
    info!("Using source mapping notes {}", notes_refs.write);
    // The walk below looks up every unprocessed revision in the notes, which is
    // all of them for each chunk of a reblame, which took minutes with the
    // full firefox history's notes.
    mapping.preload(&timeline_repo).unwrap();

    // We are primarily processing the "syntax" repo which is derived from the
    // "source" repo.  So start a walk in the syntax repo from the provided
    // BLAME_REF, hiding the syntax commits we've already processed (and so their
    // ancestors) and recording them as we go.  These are the processed parents
    // of the revisions we walk (plus the head if it has been processed).
    let mut processed = HashMap::new();
    let mut hide_processed = |syntax_rev: Oid| match processed_timeline_commit(
        &syntax_repo,
        &timeline_repo,
        &mapping,
        syntax_rev,
    ) {
        Some(timeline_rev) => {
            processed.insert(syntax_rev, TimelineRepoCommit::Commit(timeline_rev));
            true
        }
        None => false,
    };
    let syntax_head = syntax_repo.refname_to_id(&blame_ref).unwrap();
    let mut walk = syntax_repo.revwalk().unwrap();
    walk.set_sorting(Sort::TOPOLOGICAL | Sort::REVERSE).unwrap();
    walk.push(syntax_head).unwrap();
    // And the syntax commits of EXTRA_HEADS (whitespace-separated source
    // revisions), heads processed in the same run as BLAME_REF's (ex: several
    // spec pull requests' imports at once; see scripts/import-try-pushes.sh),
    // those the syntax has processed (the rest are processed by a later run,
    // ex: build-history.py's next chunk, when it pipelines the tools).
    // (With them, the syntax repo's branch is the last syntax commit written,
    // which needn't be BLAME_REF's head's, so that's looked up too.)
    let source_repo_for_heads = Repository::open(&source_repo_path).unwrap();
    let extra_heads = env::var("EXTRA_HEADS").unwrap_or_default();
    let mut heads: Vec<&str> = extra_heads.split_whitespace().collect();
    if !heads.is_empty() {
        heads.push(&blame_ref);
    }
    for extra in heads {
        let Ok(source_rev) = source_repo_for_heads
            .revparse_single(extra)
            .and_then(|object| object.peel_to_commit())
            .map(|commit| commit.id())
        else {
            error!("EXTRA_HEADS' {} isn't a commit", extra);
            std::process::exit(1);
        };
        match syntax_mapping.lookup(&syntax_repo, source_rev) {
            Some(syntax_rev) => walk.push(syntax_rev).unwrap(),
            None => info!("EXTRA_HEADS' {} isn't processed into the syntax yet", extra),
        }
    }
    let mut syntax_revs = walk
        .with_hide_callback(&mut hide_processed)
        .unwrap()
        .map(|r| r.unwrap()) // walk produces Result<git2::Oid> so we unwrap to just the Oid
        .collect::<Vec<_>>();
    info!(
        "{} revisions to process, building on {} processed revisions",
        syntax_revs.len(),
        processed.len()
    );
    if syntax_revs.is_empty()
        && let Some(TimelineRepoCommit::Commit(timeline_rev)) = processed.get(&syntax_head)
    {
        point_branch_at(&timeline_repo, &blame_ref, *timeline_rev);
    }
    let key_rules = timeline_key_rules(&timeline_repo, &blame_ref, &processed);
    info!("The timeline's token keys are {:?}'s", key_rules);
    let mut timeline_commits = TimelineCommits {
        syntax_repo: &syntax_repo,
        timeline_repo: &timeline_repo,
        mapping: mapping.clone(),
        known: processed,
    };
    if commit_limit > 0 && commit_limit < syntax_revs.len() {
        info!(
            "Truncating list of commits from {} to specified limit {}",
            syntax_revs.len(),
            commit_limit
        );
        syntax_revs.truncate(commit_limit);
    }
    // Read the commits so we can have all the relevant revision identifiers
    // (only after truncating, since build-history.py processes a chunk of all of
    // the unprocessed revisions at a time).
    let revs_to_process = syntax_revs
        .into_iter()
        .map(|syntax_oid| {
            let commit = syntax_repo.find_commit(syntax_oid).unwrap();
            syntax_commit_to_meta(&commit)
        })
        .collect::<Vec<_>>();
    let rev_count = revs_to_process.len();

    // When each revision landed, which is the history's date for it rather
    // than its commit date (see `hyperblame::landing`): the latest of its and
    // its parents' landing dates, parents first, those processed before from
    // their rev-summaries, and with PUSH_DATES (a push dates file), hg's
    // revisions' own dates are when they were pushed.
    let mut landing = LandingDates::new(&rev_summary_root);
    if let Ok(path) = env::var("PUSH_DATES")
        && !path.is_empty()
    {
        assert!(
            Path::new(&path).is_file(),
            "PUSH_DATES {} isn't a file",
            path
        );
        info!("Using push dates from {}", path);
        landing = landing.with_push_dates(PushDates::open(Path::new(&path)));
    }
    for rev_meta in &revs_to_process {
        let commit = syntax_repo.find_commit(rev_meta.syntax_rev).unwrap();
        landing.add(&commit, rev_meta.source_rev);
    }
    let landing = Arc::new(landing);

    let backout_resolver = Arc::new(BackoutTargetResolver::new(
        syntax_mapping,
        Path::new(&source_repo_path),
        use_cinnabar,
    ));

    let num_threads = history_compute_threads("TIMELINE_COMPUTE_THREADS");
    const COMPUTE_BUFFER_SIZE: usize = 10;

    info!("Starting {} compute threads...", num_threads);
    let mut compute_pool = ComputePool::new(
        num_threads,
        &syntax_repo_path,
        &source_repo_path,
        backout_resolver.clone(),
        landing.clone(),
        key_rules,
    );

    // This tracks the index of the next revision in revs_to_process for which
    // we want to request a compute. All revs at indices less than this index
    // have already been requested.
    let mut compute_index = 0;

    info!("Filling compute buffer...");
    let initial_request_count = rev_count.min(COMPUTE_BUFFER_SIZE * num_threads);
    while compute_index < initial_request_count {
        compute_pool.compute(compute_index, &revs_to_process[compute_index]);
        compute_index += 1;
    }

    let mut import_helper = start_fast_import(&timeline_repo);
    let mut notes = notes_writer(&timeline_repo, &notes_refs);
    // Journal consolidation (see `hyperblame::consolidation`).
    let consolidate = env::var("CONSOLIDATE").map_or(true, |v| v != "0");
    let mut num_summaries = 0;
    // The last revision written, until we finish it with the next.
    let mut unfinished: VecDeque<UnfinishedRevision> = VecDeque::new();
    // The last mark whose commit git fast-import has written to disk.
    let mut checkpointed_mark = 0;
    let mut checkpoints = 0;

    // Tracks completion count and serves as the basis for the mark <idnum>
    // assigned to each commit.
    let mut rev_done = 0;

    // The exit status if we stop before the last revision.
    let mut stopped_with = None;
    let rev_summaries = RevSummaryWriter::new(&rev_summary_root);
    let loop_started = Instant::now();
    for rev_meta in revs_to_process.iter() {
        if stop_requested() {
            info!("Stopping after {} revisions, as requested", rev_done);
            stopped_with = Some(STOPPED_EXIT_CODE);
            break;
        }
        if max_checkpoints.is_some_and(|max| checkpoints >= max) {
            info!(
                "Ending the run after {} revisions and {} checkpoints (MAX_CHECKPOINTS)",
                rev_done, checkpoints
            );
            stopped_with = Some(ENDED_EARLY_EXIT_CODE);
            break;
        }
        if max_written_bytes.is_some_and(|max| import_helper.written >= max) {
            info!(
                "Ending the run after {} revisions and {} bytes of blobs (MAX_WRITTEN_BYTES)",
                rev_done, import_helper.written
            );
            stopped_with = Some(ENDED_EARLY_EXIT_CODE);
            break;
        }
        let waiting = Instant::now();
        let data = compute_pool.result(rev_done);
        import_helper.phases.add(Phase::Compute, waiting);
        assert!(data.meta.syntax_rev == rev_meta.syntax_rev);

        // If there are more revisions that we haven't requested yet, request
        // another one.
        if compute_index < rev_count {
            compute_pool.compute(compute_index, &revs_to_process[compute_index]);
            compute_index += 1;
        }

        rev_done += 1;

        info!(
            "Transforming {} (syntax {}, hg {:?}) progress {}/{}",
            rev_meta.source_rev, rev_meta.syntax_rev, rev_meta.source_hg_rev, rev_done, rev_count
        );
        let syntax_commit = syntax_repo.find_commit(rev_meta.syntax_rev).unwrap();
        let timeline_parents = syntax_commit
            .parent_ids()
            .map(|pid| {
                timeline_commits
                    .get(pid)
                    .expect("parents are processed before their children")
            })
            .collect::<Vec<_>>();

        // Merges read their parents from disk; see `MergeParents`.
        if matches!(data.changes, RevisionChanges::Merge(_))
            && timeline_parents.iter().any(
                |parent| matches!(parent, TimelineRepoCommit::Mark(mark) if *mark > checkpointed_mark),
            )
        {
            let started = Instant::now();
            checkpoint(&mut import_helper, rev_done - 1);
            import_helper.phases.add(Phase::Checkpoint, started);
            checkpointed_mark = rev_done - 1;
            checkpoints += 1;
        }

        let first_parent = timeline_parents.first();
        let on_disk = match first_parent {
            _ if import_helper.cache.describes(first_parent) => None,
            Some(TimelineRepoCommit::Commit(oid)) => Some(*oid),
            Some(TimelineRepoCommit::Mark(mark)) if *mark <= checkpointed_mark => {
                Some(Oid::from_str(&import_helper.mark_rev(*mark)).unwrap())
            }
            _ => None,
        };
        import_helper.cache.begin(first_parent, on_disk);
        // Scope the import_helper borrow
        {
            // Here we write out the metadata for a new commit to the timeline
            // repo.  For details on the data format, refer to the documentation at
            // https://git-scm.com/docs/git-fast-import#_commit
            // https://git-scm.com/docs/git-fast-import#_mark
            let import_stream = &mut import_helper.input;
            writeln!(import_stream, "commit {}", blame_ref).unwrap();
            writeln!(import_stream, "mark :{}", rev_done).unwrap();
            timeline_commits
                .known
                .insert(rev_meta.syntax_rev, TimelineRepoCommit::Mark(rev_done));

            let mut write_role = |role: &str, sig: &git2::Signature| {
                write!(import_stream, "{} ", role).unwrap();
                import_stream.write_all(sig.name_bytes()).unwrap();
                write!(import_stream, " <").unwrap();
                import_stream.write_all(sig.email_bytes()).unwrap();
                write!(import_stream, "> ").unwrap();
                // git-fast-import can take a few different date formats, but the
                // default "raw" format is the easiest for us to write. Refer to
                // https://git-scm.com/docs/git-fast-import#Documentation/git-fast-import.txt-coderawcode
                let when = sig.when();
                writeln!(
                    import_stream,
                    "{} {}{:02}{:02}",
                    when.seconds(),
                    when.sign(),
                    when.offset_minutes().abs() / 60,
                    when.offset_minutes().abs() % 60,
                )
                .unwrap();
            };
            // The syntax commit has the same author/committer as the source.
            write_role("author", &syntax_commit.author());
            write_role("committer", &syntax_commit.committer());

            let mut commit_msg = if let Some(hg_rev) = &rev_meta.source_hg_rev {
                format!(
                    "git {}\nsyntax {}\nhg {}\n",
                    rev_meta.source_rev, rev_meta.syntax_rev, hg_rev
                )
            } else {
                format!(
                    "git {}\nsyntax {}\n",
                    rev_meta.source_rev, rev_meta.syntax_rev
                )
            };
            if let Some(oldrevs) = &rev_meta.oldrevs {
                commit_msg.push_str(&format!("oldrevs {}\n", oldrevs));
            }

            write!(import_stream, "data {}\n{}\n", commit_msg.len(), commit_msg).unwrap();
            if let Some(first_parent) = timeline_parents.first() {
                writeln!(import_stream, "from {}", first_parent).unwrap();
            } else {
                // This is a new root commit, so we need to use a special null
                // parent commit identifier for git-fast-import to know that.
                writeln!(
                    import_stream,
                    "from 0000000000000000000000000000000000000000"
                )
                .unwrap();
            }
            for additional_parent in timeline_parents.iter().skip(1) {
                writeln!(import_stream, "merge {}", additional_parent).unwrap();
            }
        }
        // (A timeline's root commits say its key rules, which its other
        // commits have from their first parents.)
        if timeline_parents.is_empty()
            && let Some(contents) = key_rules.file_contents()
        {
            write_inline_blob(
                &mut import_helper,
                Path::new(KEY_RULES_FILE),
                contents.as_bytes(),
            );
        }

        let file_deltas = match &data.changes {
            RevisionChanges::Linear {
                files,
                token_totals,
            } => {
                let consolidation = Consolidation {
                    iso_date: &data.iso_date,
                };
                process_linear_revision(
                    &mut import_helper,
                    &data,
                    files,
                    token_totals,
                    &timeline_parents,
                    &timeline_commits,
                    consolidate.then_some(&consolidation),
                    &mut num_summaries,
                )
            }
            RevisionChanges::Merge(merge) => {
                // The parents' hex ids, for journal versions referenced by
                // summaries.
                let parent_revs: Vec<String> = timeline_parents
                    .iter()
                    .map(|parent| import_helper.commit_rev(parent))
                    .collect();
                let started = Instant::now();
                let base = MergeParents::merge_base(&timeline_repo, &parent_revs);
                process_merge_revision(
                    &mut import_helper,
                    &data,
                    merge,
                    &MergeParents::new(&timeline_repo, &parent_revs, base),
                    &parent_revs,
                );
                import_helper.phases.add(Phase::Merge, started);
                BTreeMap::new()
            }
        };

        if let Some(parent) = first_parent {
            write_deferred_journals(&mut import_helper, parent);
        }
        // (The names of the objects it changed, for the repacks, which must be
        // asked for before it ends; see `request_names`.)
        if import_helper.names.is_some() {
            let changed: Vec<PathBuf> = import_helper.cache.pending.keys().cloned().collect();
            import_helper.request_names(changed.iter());
        }
        // Terminate the commit, and ask for its id for the rev-summary, which we
        // write once we've written `UNFINISHED_REVISIONS` more revisions, by
        // when git fast-import has usually answered, rather than waiting for it
        // to catch up now.
        writeln!(import_helper.input).unwrap();
        let cleared = import_helper.cache.end(rev_done);
        if unfinished.len() >= UNFINISHED_REVISIONS {
            let started = Instant::now();
            let previous = unfinished.pop_front().unwrap();
            previous.finish(&mut import_helper, &mut notes, &rev_summaries);
            import_helper.phases.add(Phase::Finish, started);
        }
        import_helper.request_mark(rev_done);
        // (Its file deltas become totals, if they're too many, as the
        // rev-summary is written; see `write_new_rev_summary`.)
        unfinished.push_back(UnfinishedRevision {
            mark: rev_done,
            summary: RevSummaryRecord {
                source_rev: rev_meta.source_rev.to_string(),
                hg_rev: rev_meta.source_hg_rev.clone(),
                old_revs: rev_meta
                    .oldrevs
                    .as_deref()
                    .map(|revs| revs.split(',').map(str::to_string).collect())
                    .unwrap_or_default(),
                syntax_rev: rev_meta.syntax_rev.to_string(),
                timeline_rev: String::new(),
                message: data.message.clone(),
                iso_date: data.iso_date.clone(),
                commit_date: data.commit_date.clone(),
                unmapped_author: data.unmapped_author.clone(),
                file_deltas,
                file_totals: None,
                backs_out: data.backed_out.clone(),
                backed_out_by: vec![],
            },
            source_rev: rev_meta.source_rev,
            time: syntax_commit.committer().when().seconds(),
        });

        if rev_done % 100000 == 0 || cleared {
            if cleared {
                info!("Cleared the tree cache, issuing checkpoint to rebase it...");
            } else {
                info!("Completed 100,000 commits, issuing checkpoint...");
            }
            let started = Instant::now();
            checkpoint(&mut import_helper, rev_done);
            import_helper.phases.add(Phase::Checkpoint, started);
            checkpointed_mark = rev_done;
            checkpoints += 1;
        }
        if cleared {
            let base = Oid::from_str(&import_helper.mark_rev(rev_done)).unwrap();
            import_helper.cache.rebase(base);
        }
    }

    for last in unfinished {
        last.finish(&mut import_helper, &mut notes, &rev_summaries);
    }
    rev_summaries.wait();
    notes.flush(&mut import_helper.input).unwrap();
    rev_summaries.finish();
    info!(
        "Main thread, over {:.1}s: {}",
        loop_started.elapsed().as_secs_f64(),
        import_helper.phases.describe(loop_started.elapsed())
    );
    info!("Wrote {} journal summary records.", num_summaries);
    info!(
        "Gave git fast-import {:.1} GiB of blobs ({}).",
        import_helper.written as f64 / (1u64 << 30) as f64,
        import_helper
            .written_by_dir
            .iter()
            .map(|(dir, bytes)| format!("{} {:.2} GiB", dir, *bytes as f64 / (1u64 << 30) as f64))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let cache = &import_helper.cache;
    info!(
        "Tree cache: {} hits, {} misses, cleared {} times; read {} paths from disk and {} through git fast-import",
        cache.hits, cache.misses, cache.clears, cache.disk_reads, cache.fast_import_reads
    );
    info!(
        "Pred cache: {} loads of a journal version's week, {} from the cache",
        import_helper.preds.loads, import_helper.preds.hits
    );
    info!(
        "Decoded annotated files: {} reused, {} encoded from their previous versions",
        import_helper.decoded.hits, import_helper.decoded.encoded_from
    );
    let (reads, hits, left) = SHARED_BLOBS.stats();
    info!(
        "Shared big blobs: {} read, {} reused; {} diffs left as they were without libgit2's rename detection",
        reads, hits, left
    );

    info!("Shutting down fast-import...");
    let exitcode = import_helper.finish();
    if exitcode.success() {
        info!("Done!");
    } else {
        info!("Fast-import exited with {:?}", exitcode.code());
    }
    if let Some(code) = stopped_with {
        std::process::exit(code);
    }
}
