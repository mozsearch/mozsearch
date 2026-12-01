//! Token-centric blame for presenting a revision of a file: pairs the file's
//! tokens with the timeline repo's "annotated" records for them and summarizes
//! them per source line for the blame strip.
//!
//! The history doesn't record where tokens are in the source (that way a
//! file's syntax and annotated representations only change when its tokens
//! do), so we re-tokenize the source to recover the tokens' byte offsets.  We
//! check that the tokens match the syntax repo's "files" representation, which
//! catches tokenizer changes on histories that weren't regenerated, and callers
//! should fall back to classic blame for any error.
//!
//! See "Token blame UI plan" in the hyperblame notes for how this is used.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::ops::Range;
use std::path::Path;
use std::sync::Mutex;

use git2::{Commit, Oid, Repository};

use crate::cinnabar::OldRevisionMap;
use crate::file_format::config::{ThreadLocalRepository, timeline_commit_to_meta};
use crate::file_format::history::syntax_files::{TokenClass, split_token_line, token_file_lines};
use crate::file_format::history::syntax_files_struct::{FileStructureHeader, FileStructureRow};
use crate::file_format::history::timeline_annotated::{
    HyperLineData, RemovalMarker, decode_annotated,
};
use crate::source_mapping::{NotesRefs, SourceMapping, TRY_BRANCH, default_notes_ref};
use crate::tree_sitter_support::cst_tokenizer::{
    HyperTokenized, hypertokenize_with_profile, profile_for_lang,
};

/// A tree's history repos (see `TreeConfigPaths::history_path`) for its branch.
pub struct TreeHistory {
    /// The directory with the history's repos and rev-summaries.
    pub path: String,
    pub syntax: ThreadLocalRepository,
    pub timeline: ThreadLocalRepository,
    branch_ref: String,
    mapping: SourceMapping,
    /// The notes of the try pushes imported into the history (see
    /// `source_mapping::TRY_BRANCH`), which revisions the branch's notes don't
    /// have are looked up in: their notes ref's commit when last read, and
    /// those notes, read again when the ref moves (ex: after an import).
    try_mapping: Mutex<Option<(Oid, SourceMapping)>>,
    /// The syntax repo's old revision notes (see `tools::cinnabar`), which
    /// build-syntax-token-tree writes as build-blame does in the blame repo.
    old_revisions: OldRevisionMap,
}

impl TreeHistory {
    /// Open the history at `history_path` for `git_branch`, or HEAD if None.
    pub fn open(history_path: &str, git_branch: Option<&str>) -> Result<TreeHistory, git2::Error> {
        let syntax = Repository::open(format!("{}/syntax", history_path))?;
        let timeline = Repository::open(format!("{}/timeline", history_path))?;
        let branch_ref = git_branch.map_or("HEAD".to_string(), |branch| {
            format!("refs/heads/{}", branch)
        });
        let notes_refs = NotesRefs {
            write: default_notes_ref(&timeline, &branch_ref),
            read: vec![],
        };
        let mapping = SourceMapping::open(&timeline, &notes_refs);
        let old_revisions = OldRevisionMap::from_notes(&syntax, &branch_ref).unwrap_or_default();
        Ok(TreeHistory {
            path: history_path.to_string(),
            syntax: syntax.into(),
            timeline: timeline.into(),
            branch_ref,
            mapping,
            try_mapping: Mutex::new(None),
            old_revisions,
        })
    }

    /// The timeline commit derived from `source_rev`, if the history has it,
    /// on its branch or from an imported try push.
    pub fn timeline_commit(&self, source_rev: Oid) -> Option<Commit<'_>> {
        let timeline_rev = self
            .mapping
            .lookup(&self.timeline, source_rev)
            .or_else(|| self.try_lookup(source_rev))?;
        self.timeline.find_commit(timeline_rev).ok()
    }

    /// The timeline commit id derived from `source_rev` by a try import, if
    /// there's one (see `try_mapping`).
    fn try_lookup(&self, source_rev: Oid) -> Option<Oid> {
        let try_ref = default_notes_ref(&self.timeline, &format!("refs/heads/{}", TRY_BRANCH));
        let tip = self.timeline.refname_to_id(&try_ref).ok()?;
        let mut cached = self.try_mapping.lock().unwrap();
        if cached.as_ref().is_none_or(|(read, _)| *read != tip) {
            let notes = NotesRefs {
                write: try_ref,
                read: vec![],
            };
            *cached = Some((tip, SourceMapping::open(&self.timeline, &notes)));
        }
        cached.as_ref()?.1.lookup(&self.timeline, source_rev)
    }

    /// The hg revision of `source_rev`, if the history has it and knows it.
    pub fn hg_rev(&self, source_rev: Oid) -> Option<String> {
        timeline_commit_to_meta(&self.timeline_commit(source_rev)?).source_hg_rev
    }

    /// The comma-separated old revisions of `source_rev` (see
    /// `tools::cinnabar`), if the history has it and it has any.
    pub fn oldrevs(&self, source_rev: Oid) -> Option<String> {
        timeline_commit_to_meta(&self.timeline_commit(source_rev)?).oldrevs
    }

    /// The source revision of the old revision `old_rev`, if the history knows
    /// it (ex: the firefox-main revision of a gecko-dev revision).
    pub fn new_rev_for_old_rev(&self, old_rev: Oid) -> Option<Oid> {
        self.old_revisions.get(Some(&*self.syntax), old_rev)
    }

    /// The commit index of the history's branch (see `tools::commit_index`),
    /// if it has one.
    pub fn commit_index(&self) -> Option<crate::commit_index::CommitIndex> {
        crate::commit_index::CommitIndex::open_branch(
            &std::path::Path::new(&self.path).join("commit-index"),
            crate::commit_index::ref_branch(&self.branch_ref),
        )
    }

    /// The timeline commit at the head of the branch.
    pub fn head_timeline_commit(&self) -> Option<Commit<'_>> {
        let timeline_rev = self.timeline.refname_to_id(&self.branch_ref).ok()?;
        self.timeline.find_commit(timeline_rev).ok()
    }

    /// The `annotated/PATH` file of `path` in the history of `source_rev` (see
    /// `timeline_annotated`), if the history has the revision and the file.
    pub fn annotated(&self, source_rev: Oid, path: &str) -> Option<String> {
        let timeline_commit = self.timeline_commit(source_rev)?;
        let tree = timeline_commit.tree().ok()?;
        read_path(&self.timeline, &tree, &format!("annotated/{}", path))
            .ok()
            .flatten()
    }

    /// The path `path`'s file was continued from in `source_rev`, if the
    /// history renamed or copied it from another file in that revision: its
    /// file sentinel's predecessor's path (see `timeline_annotated`), ex: of
    /// a copy of a file the revision doesn't change, which git's diffs
    /// (without `--find-copies-harder`) show as an addition, or of one of two
    /// files whose contents the revision swaps, which they show as rewrites.
    pub fn continued_from(&self, source_rev: Oid, path: &str) -> Option<String> {
        let annotated = self.annotated(source_rev, path)?;
        let mut sentinel = decode_annotated(&annotated).ok()?.into_iter().next()?;
        sentinel.introduced.resolve_path(path);
        let mut predecessor = sentinel.predecessor?;
        predecessor.resolve_path(path);
        (sentinel.introduced.source_rev == source_rev.to_string() && predecessor.path != path)
            .then(|| predecessor.path.into_owned())
    }

    /// The history representation of `path` as of `timeline_commit`, or None
    /// if the history doesn't have the file (ex: binary files, or files the
    /// history configuration excludes).
    pub fn file_history(
        &self,
        timeline_commit: &Commit,
        path: &str,
    ) -> Result<Option<FileHistory>, TokenBlameError> {
        let meta = timeline_commit_to_meta(timeline_commit);
        let timeline_tree = timeline_commit.tree()?;
        let Some((lang, syntax)) = self.lang_and_syntax(timeline_commit, path)? else {
            return Ok(None);
        };
        let annotated = read_path(
            &self.timeline,
            &timeline_tree,
            &format!("annotated/{}", path),
        )?;
        match annotated {
            Some(annotated) => Ok(Some(FileHistory {
                path: path.to_string(),
                source_rev: meta.source_rev,
                lang,
                syntax,
                annotated,
            })),
            None => Err(TokenBlameError::BadHistory(format!(
                "files-struct/{} without its annotated file",
                path
            ))),
        }
    }

    /// The language `path` was tokenized as and its tokens' "files/PATH" lines
    /// as of `timeline_commit`, or None if the history doesn't have the file.
    fn lang_and_syntax(
        &self,
        timeline_commit: &Commit,
        path: &str,
    ) -> Result<Option<(String, String)>, TokenBlameError> {
        let meta = timeline_commit_to_meta(timeline_commit);
        let syntax_tree = self.syntax.find_commit(meta.syntax_rev)?.tree()?;
        let Some(files_struct) = read_path(
            &self.syntax,
            &syntax_tree,
            &format!("files-struct/{}", path),
        )?
        else {
            return Ok(None);
        };
        let header_line = files_struct.lines().next().unwrap_or_default();
        let header: FileStructureHeader = serde_json::from_str(header_line)
            .map_err(|e| TokenBlameError::BadHistory(format!("files-struct header: {}", e)))?;
        let lang = header
            .lang
            .ok_or_else(|| TokenBlameError::BadHistory("files-struct has no lang".to_string()))?;
        match read_path(&self.syntax, &syntax_tree, &format!("files/{}", path))? {
            Some(syntax) => Ok(Some((lang, syntax))),
            None => Err(TokenBlameError::BadHistory(format!(
                "files-struct/{} without its files",
                path
            ))),
        }
    }

    /// The outline of `path` (its "files-struct/PATH" header and containers, in
    /// source order) as of `timeline_commit`, or None if the history doesn't
    /// have the file.
    pub fn files_struct(
        &self,
        timeline_commit: &Commit,
        path: &str,
    ) -> Result<Option<(FileStructureHeader, Vec<FileStructureRow>)>, TokenBlameError> {
        let meta = timeline_commit_to_meta(timeline_commit);
        let syntax_tree = self.syntax.find_commit(meta.syntax_rev)?.tree()?;
        let Some(files_struct) = read_path(
            &self.syntax,
            &syntax_tree,
            &format!("files-struct/{}", path),
        )?
        else {
            return Ok(None);
        };
        let mut lines = files_struct.lines();
        let header: FileStructureHeader = serde_json::from_str(lines.next().unwrap_or_default())
            .map_err(|e| TokenBlameError::BadHistory(format!("files-struct header: {}", e)))?;
        let rows = lines
            .filter(|line| !line.is_empty())
            .map(serde_json::from_str)
            .collect::<Result<Vec<FileStructureRow>, _>>()
            .map_err(|e| TokenBlameError::BadHistory(format!("files-struct row: {}", e)))?;
        Ok(Some((header, rows)))
    }

    /// The byte ranges and classes of the tokens of `source`, which must be
    /// the contents of `path` in the revision `timeline_commit` describes, in
    /// the history's order (token N is the Nth), checked against the history's
    /// tokens as `blame_tokens` checks them, or None if the history doesn't
    /// have the file.  (Without reading the annotated file, which can be large,
    /// ex: ~110 MB for the HTML Standard's `source`.)
    pub fn token_ranges(
        &self,
        timeline_commit: &Commit,
        path: &str,
        source: &str,
    ) -> Result<Option<Vec<(Range<usize>, TokenClass)>>, TokenBlameError> {
        let Some((lang, syntax)) = self.lang_and_syntax(timeline_commit, path)? else {
            return Ok(None);
        };
        let profile =
            profile_for_lang(&lang).ok_or_else(|| TokenBlameError::UnknownLang(lang.clone()))?;
        let tokenized =
            hypertokenize_with_profile(profile, source).map_err(TokenBlameError::Tokenize)?;
        let syntax_lines = token_file_lines(&syntax);
        if syntax_lines.len() != tokenized.tokenized.len() {
            return Err(TokenBlameError::TokenMismatch(
                syntax_lines.len().min(tokenized.tokenized.len()),
            ));
        }
        let mut ranges = Vec::with_capacity(syntax_lines.len());
        for (index, (ours, theirs)) in tokenized.tokenized.iter().zip(syntax_lines).enumerate() {
            let (ours, theirs) = (split_token_line(ours), split_token_line(theirs));
            if ours.token != theirs.token {
                return Err(TokenBlameError::TokenMismatch(index));
            }
            let start =
                tokenized.offsets[index].ok_or(TokenBlameError::TokenMismatch(index))? as usize;
            ranges.push((start..start + ours.token.len(), theirs.effective_class()));
        }
        Ok(Some(ranges))
    }

    /// The lines (1-based, first and last) of the containers of `source`,
    /// which must be the contents of `path` in the revision `timeline_commit`
    /// describes, by their pretty identifiers as the history's tokens have
    /// them: those of their tokens (including their comments) and their nested
    /// containers' (and for overloads, which share a pretty identifier, the
    /// lines between them), or None if the history doesn't have the file.  (If
    /// the tokens differ from the history's, ex: if the tokenizer changed
    /// since, by the pretty identifiers the tokenizer gives them now, which
    /// mostly match.)
    pub fn container_lines(
        &self,
        timeline_commit: &Commit,
        path: &str,
        source: &str,
    ) -> Result<Option<HashMap<String, (u32, u32)>>, TokenBlameError> {
        let Some((lang, syntax)) = self.lang_and_syntax(timeline_commit, path)? else {
            return Ok(None);
        };
        let profile =
            profile_for_lang(&lang).ok_or_else(|| TokenBlameError::UnknownLang(lang.clone()))?;
        let tokenized =
            hypertokenize_with_profile(profile, source).map_err(TokenBlameError::Tokenize)?;
        match lines_by_container(&tokenized, &token_file_lines(&syntax), source) {
            Err(TokenBlameError::TokenMismatch(_)) => {
                let ours: Vec<&str> = tokenized.tokenized.iter().map(String::as_str).collect();
                lines_by_container(&tokenized, &ours, source).map(Some)
            }
            lines => lines.map(Some),
        }
    }
}

/// `TreeHistory::container_lines` for the tokens `tokenized` of `source`, given
/// the history's lines for them, `syntax_lines`.
fn lines_by_container(
    tokenized: &HyperTokenized,
    syntax_lines: &[&str],
    source: &str,
) -> Result<HashMap<String, (u32, u32)>, TokenBlameError> {
    if syntax_lines.len() != tokenized.tokenized.len() {
        return Err(TokenBlameError::TokenMismatch(
            syntax_lines.len().min(tokenized.tokenized.len()),
        ));
    }
    let line_starts: Vec<usize> = std::iter::once(0)
        .chain(source.match_indices('\n').map(|(index, _)| index + 1))
        .collect();
    let mut lines: HashMap<String, (u32, u32)> = HashMap::new();
    for (index, (ours, theirs)) in tokenized.tokenized.iter().zip(syntax_lines).enumerate() {
        let (ours, theirs) = (split_token_line(ours), split_token_line(theirs));
        if ours.token != theirs.token {
            return Err(TokenBlameError::TokenMismatch(index));
        }
        let Some(offset) = tokenized.offsets[index] else {
            continue;
        };
        let line = line_starts.partition_point(|start| *start <= offset as usize) as u32;
        // (The token's container's, and its ancestors'.)
        let mut context = Some(theirs.context).filter(|context| *context != "%");
        while let Some(container) = context {
            match lines.get_mut(container) {
                Some((first, last)) => {
                    *first = (*first).min(line);
                    *last = (*last).max(line);
                }
                None => {
                    lines.insert(container.to_string(), (line, line));
                }
            }
            context = container.rfind("::").map(|index| &container[..index]);
        }
    }
    Ok(lines)
}

fn read_path(
    repo: &Repository,
    tree: &git2::Tree,
    path: &str,
) -> Result<Option<String>, TokenBlameError> {
    let entry = match tree.get_path(Path::new(path)) {
        Ok(entry) => entry,
        Err(e) if e.code() == git2::ErrorCode::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let blob = repo.find_blob(entry.id())?;
    let text = std::str::from_utf8(blob.content())
        .map_err(|e| TokenBlameError::BadHistory(format!("{} isn't UTF-8: {}", path, e)))?;
    Ok(Some(text.to_string()))
}

/// The history representation of a file in one revision.
pub struct FileHistory {
    pub path: String,
    /// The source revision the history describes.
    pub source_rev: Oid,
    /// The language the file was tokenized as.
    pub lang: String,
    /// The `files/PATH` contents from the syntax repo.
    pub syntax: String,
    /// The `annotated/PATH` contents from the timeline repo.
    pub annotated: String,
}

#[derive(Debug)]
pub enum TokenBlameError {
    Git(git2::Error),
    /// The history's data isn't what we expect.
    BadHistory(String),
    /// The file's language has no tokenizer (anymore).
    UnknownLang(String),
    /// The tokenizer failed on the source.
    Tokenize(String),
    /// The source's tokens don't match the history's, as of the given token
    /// index (which is the token count if the counts differ).
    TokenMismatch(usize),
}

impl fmt::Display for TokenBlameError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            TokenBlameError::Git(e) => write!(f, "git error: {}", e),
            TokenBlameError::BadHistory(msg) => write!(f, "bad history: {}", msg),
            TokenBlameError::UnknownLang(lang) => write!(f, "unknown language {:?}", lang),
            TokenBlameError::Tokenize(msg) => write!(f, "tokenizing failed: {}", msg),
            TokenBlameError::TokenMismatch(index) => {
                write!(
                    f,
                    "the tokens don't match the history as of token {}",
                    index
                )
            }
        }
    }
}

impl From<git2::Error> for TokenBlameError {
    fn from(e: git2::Error) -> Self {
        TokenBlameError::Git(e)
    }
}

/// A token of the source with its history.
#[derive(Debug)]
pub struct BlamedToken<'a> {
    /// The token's byte range in the source.
    pub range: Range<usize>,
    /// The (0-based) source line the token is on.  Tokens never span lines.
    pub line: usize,
    /// The token's history, with paths resolved (no "%").
    pub data: HyperLineData<'a>,
}

/// The tokens of a file with their history.
#[derive(Debug)]
pub struct FileTokenBlame<'a> {
    /// The history of the file sentinel, which hosts removals from the start
    /// of the file.
    pub sentinel: HyperLineData<'a>,
    pub tokens: Vec<BlamedToken<'a>>,
    /// The byte offset of the start of each source line.  Lines are separated
    /// by "\n" and a trailing "\n" doesn't start another line, matching
    /// `format_code`.
    pub line_starts: Vec<usize>,
}

/// Pair the tokens of `source`, which must be the contents of the file in the
/// revision `history` describes, with their history.
pub fn blame_tokens<'a>(
    source: &str,
    history: &'a FileHistory,
) -> Result<FileTokenBlame<'a>, TokenBlameError> {
    let profile = profile_for_lang(&history.lang)
        .ok_or_else(|| TokenBlameError::UnknownLang(history.lang.clone()))?;
    let tokenized =
        hypertokenize_with_profile(profile, source).map_err(TokenBlameError::Tokenize)?;

    let syntax_lines = token_file_lines(&history.syntax);
    if syntax_lines.len() != tokenized.tokenized.len() {
        return Err(TokenBlameError::TokenMismatch(
            syntax_lines.len().min(tokenized.tokenized.len()),
        ));
    }
    // The annotated file has a record for the sentinel and then one per token.
    let records = decode_annotated(&history.annotated)
        .map_err(|e| TokenBlameError::BadHistory(format!("annotated file: {}", e)))?;
    if records.len() != syntax_lines.len() + 1 {
        return Err(TokenBlameError::BadHistory(format!(
            "{} tokens but {} annotated lines",
            syntax_lines.len(),
            records.len()
        )));
    }
    let mut annotated_lines = records.into_iter();
    let parse = |mut data: HyperLineData<'a>| -> Result<HyperLineData<'a>, TokenBlameError> {
        data.introduced.resolve_path(&history.path);
        if let Some(predecessor) = &mut data.predecessor {
            predecessor.resolve_path(&history.path);
        }
        if let Some(marker) = &mut data.removal_marker {
            marker.resolve_path(&history.path);
        }
        Ok(data)
    };
    let sentinel = parse(annotated_lines.next().unwrap())?;

    let line_starts = line_starts(source);
    let mut tokens = Vec::with_capacity(syntax_lines.len());
    for (index, ((ours, theirs), annotated)) in tokenized
        .tokenized
        .iter()
        .zip(syntax_lines)
        .zip(annotated_lines)
        .enumerate()
    {
        let token = split_token_line(ours).token;
        if token != split_token_line(theirs).token {
            return Err(TokenBlameError::TokenMismatch(index));
        }
        let start = tokenized.offsets[index].ok_or(TokenBlameError::TokenMismatch(index))? as usize;
        tokens.push(BlamedToken {
            range: start..start + token.len(),
            line: line_starts.partition_point(|&line_start| line_start <= start) - 1,
            data: parse(annotated)?,
        });
    }

    Ok(FileTokenBlame {
        sentinel,
        tokens,
        line_starts,
    })
}

fn line_starts(source: &str) -> Vec<usize> {
    let mut starts = vec![0];
    starts.extend(source.match_indices('\n').map(|(i, _)| i + 1));
    // A trailing newline (or an empty source) doesn't start a line.
    if starts.last() == Some(&source.len()) {
        starts.pop();
    }
    starts
}

/// What the blame strip shows for one source line.
#[derive(Debug, Default)]
pub struct LineBlame<'b> {
    /// The range of `FileTokenBlame::tokens` on the line.
    pub tokens: Range<usize>,
    /// The newest revision to have changed the line's tokens, or None if the
    /// line has no tokens.
    pub rev: Option<&'b str>,
    /// Whether more than one revision changed the line's tokens.
    pub mixed: bool,
    /// A removal between the end of this line and the next line with tokens
    /// (or the end of the file).
    pub removal_below: Option<&'b RemovalMarker<'b>>,
    /// Removals between the tokens of this line.
    pub removals_within: Vec<&'b RemovalMarker<'b>>,
}

impl<'a> FileTokenBlame<'a> {
    /// A removal at the start of the file, before its first token.
    pub fn removal_above(&self) -> Option<&RemovalMarker<'a>> {
        self.sentinel.removal_marker.as_ref()
    }

    /// Summarize the tokens per source line.  `order` orders revisions, for
    /// picking the newest revision of a line: by when they landed (ex: a
    /// commit index's `CommitPosition::order_key`), since commit dates don't
    /// (hg's are their authors').
    pub fn lines<'b, K: Ord>(&'b self, mut order: impl FnMut(&str) -> K) -> Vec<LineBlame<'b>> {
        let mut lines: Vec<LineBlame> = (0..self.line_starts.len())
            .map(|_| LineBlame::default())
            .collect();
        let mut revs = HashSet::new();
        let mut newest: Option<(K, &str)> = None;
        for (index, token) in self.tokens.iter().enumerate() {
            let line = &mut lines[token.line];
            if line.tokens.is_empty() {
                line.tokens = index..index;
                revs.clear();
                newest = None;
            }
            line.tokens.end = index + 1;

            let rev: &str = &token.data.introduced.source_rev;
            if revs.insert(rev) {
                let candidate = (order(rev), rev);
                if newest
                    .as_ref()
                    .is_none_or(|newest| candidate.cmp(newest) == Ordering::Greater)
                {
                    newest = Some(candidate);
                }
            }
            line.rev = newest.as_ref().map(|(_, rev)| *rev);
            line.mixed = revs.len() > 1;

            if let Some(marker) = &token.data.removal_marker {
                let next_line = self.tokens.get(index + 1).map(|next| next.line);
                if next_line == Some(token.line) {
                    line.removals_within.push(marker);
                } else {
                    line.removal_below = Some(marker);
                }
            }
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_format::history::timeline_annotated::{HyperTokenRef, encode_annotated};
    use crate::tree_sitter_support::cst_tokenizer::hypertokenize_source_file;

    #[test]
    fn test_lines_by_container() {
        let source = "struct S {\n    a: u32,\n}\n\nimpl S {\n    /// Doc.\n    fn f(&self) {\n        g();\n    }\n}\n";
        let tokenized = hypertokenize_source_file("x.rs", source).unwrap();
        let syntax: Vec<&str> = tokenized.tokenized.iter().map(String::as_str).collect();
        let lines = lines_by_container(&tokenized, &syntax, source).unwrap();
        let mut found: Vec<(&str, (u32, u32))> = lines
            .iter()
            .map(|(name, lines)| (name.as_str(), *lines))
            .collect();
        found.sort();
        let structure: Vec<&str> = tokenized
            .structure
            .iter()
            .map(|row| row.pretty.as_str())
            .collect();
        // (Every container has lines, and a method's start at its comment.)
        for pretty in &structure {
            assert!(lines.contains_key(*pretty), "{} in {:?}", pretty, found);
        }
        let f = structure
            .iter()
            .find(|pretty| pretty.ends_with('f'))
            .unwrap();
        assert_eq!(lines[*f], (6, 9), "{:?}", found);
        let mismatched: Vec<&str> = syntax[1..].to_vec();
        assert!(lines_by_container(&tokenized, &mismatched, source).is_err());
    }

    #[test]
    fn test_try_lookup() {
        use crate::git_notes::test_support::write_notes;

        // A history whose branch has one revision, and whose try notes get a
        // push after it's opened, which its lookups then find.
        let dir = std::env::temp_dir().join(format!("tree-history-try-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let syntax = Repository::init(dir.join("syntax")).unwrap();
        let timeline = Repository::init(dir.join("timeline")).unwrap();
        drop(syntax);
        let commit = |message: &str| {
            let sig = git2::Signature::new("t", "t@example.com", &git2::Time::new(0, 0)).unwrap();
            let tree = timeline.find_tree(timeline.treebuilder(None).unwrap().write().unwrap());
            timeline
                .commit(None, &sig, &sig, message, &tree.unwrap(), &[])
                .unwrap()
        };
        let (main_commit, try_commit) = (commit("main"), commit("try"));
        let source = |n: u8| Oid::from_bytes(&[n; 20]).unwrap();
        let notes_ref =
            |branch: &str| default_notes_ref(&timeline, &format!("refs/heads/{}", branch));
        write_notes(&timeline, &notes_ref("main"), &[(source(1), main_commit)]);
        let history = TreeHistory::open(dir.to_str().unwrap(), Some("main")).unwrap();
        let found = |n: u8| history.timeline_commit(source(n)).map(|c| c.id());
        assert_eq!(found(1), Some(main_commit));
        assert_eq!(found(2), None);
        write_notes(
            &timeline,
            &notes_ref(TRY_BRANCH),
            &[(source(2), try_commit)],
        );
        assert_eq!(found(2), Some(try_commit));
        assert_eq!(found(3), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_line_starts() {
        assert_eq!(line_starts(""), Vec::<usize>::new());
        assert_eq!(line_starts("a"), vec![0]);
        assert_eq!(line_starts("a\n"), vec![0]);
        assert_eq!(line_starts("a\n\nb"), vec![0, 2, 3]);
        assert_eq!(line_starts("a\n\n"), vec![0, 2]);
    }

    /// A history for `source` where token `i` was introduced by the revision
    /// `revs[i]` and `markers` maps token indices (0 for the sentinel, token
    /// `i` is `i + 1`) to (revision, number removed).
    fn history(source: &str, revs: &[&str], markers: &[(usize, &str, u32)]) -> FileHistory {
        history_of("a.cpp", "cpp", source, revs, markers)
    }

    /// `history` for a file at `path` in language `lang`.
    fn history_of(
        path: &str,
        lang: &str,
        source: &str,
        revs: &[&str],
        markers: &[(usize, &str, u32)],
    ) -> FileHistory {
        let tokenized = hypertokenize_source_file(path, source).unwrap();
        assert_eq!(
            tokenized.tokenized.len(),
            revs.len(),
            "{:?}",
            tokenized.tokenized
        );
        let mut annotated = vec![];
        for (line, rev) in std::iter::once("0").chain(revs.iter().copied()).enumerate() {
            let mut data = HyperLineData::new_introduced(rev, line as u32);
            if let Some((_, rm_rev, num_removed)) = markers.iter().find(|m| m.0 == line) {
                data.removal_marker = Some(RemovalMarker {
                    source_rev: (*rm_rev).into(),
                    path: "%".into(),
                    lineno: 1,
                    first_removed: HyperTokenRef::new_unchanged_path("0", 1),
                    num_removed: *num_removed,
                    num_moved: 0,
                });
            }
            annotated.push(data.serialize());
        }
        FileHistory {
            path: path.to_string(),
            source_rev: Oid::ZERO_SHA1,
            lang: lang.to_string(),
            syntax: tokenized.tokenized.join("\n"),
            annotated: encode_annotated(&annotated),
        }
    }

    #[test]
    fn test_blame_tokens() {
        let source = "int x;\n\nint y = f(x);\n";
        // int x ; | int y = f ( x ) ;
        let revs = ["1", "1", "1", "2", "3", "2", "2", "2", "3", "2", "2"];
        let history = history(source, &revs, &[(0, "4", 3), (3, "5", 2), (8, "6", 1)]);
        let blame = blame_tokens(source, &history).unwrap();
        assert_eq!(
            blame
                .tokens
                .iter()
                .map(|t| (&source[t.range.clone()], t.line))
                .collect::<Vec<_>>(),
            vec![
                ("int", 0),
                ("x", 0),
                (";", 0),
                ("int", 2),
                ("y", 2),
                ("=", 2),
                ("f", 2),
                ("(", 2),
                ("x", 2),
                (")", 2),
                (";", 2),
            ]
        );
        assert_eq!(blame.tokens[0].data.introduced.path, "a.cpp");
        assert_eq!(blame.removal_above().unwrap().source_rev, "4");

        // Revision N is newer than revision N-1.
        let lines = blame.lines(|rev| rev.parse::<i64>().unwrap());
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].tokens, 0..3);
        assert_eq!(lines[0].rev, Some("1"));
        assert!(!lines[0].mixed);
        // The ";" hosts a removal before the next token, on a later line.
        assert_eq!(lines[0].removal_below.unwrap().source_rev, "5");
        assert!(lines[0].removals_within.is_empty());

        assert_eq!(lines[1].tokens, 0..0);
        assert_eq!(lines[1].rev, None);

        assert_eq!(lines[2].tokens, 3..11);
        assert_eq!(lines[2].rev, Some("3"));
        assert!(lines[2].mixed);
        assert!(lines[2].removal_below.is_none());
        assert_eq!(lines[2].removals_within.len(), 1);
        assert_eq!(lines[2].removals_within[0].source_rev, "6");
    }

    #[test]
    fn test_blame_tokens_wpt_metadata() {
        // A test's URL in a section header is several tokens (see the config
        // tokenizer's `UrlParts`), which the popup's ranges follow.
        let source =
            "[cts.https.html?q=webgpu:api:*]\n  [dim=\"3d\";filt=\"linear\"]\n    expected: FAIL\n";
        let revs = [
            "1", "1", "2", "2", "1", "2", "2", "2", "4", "2", "2", "2", "3",
        ];
        let path = "meta/cts.https.html.ini";
        let history = history_of(path, "ini", source, &revs, &[]);
        let blame = blame_tokens(source, &history).unwrap();
        let line = |line: usize| -> Vec<&str> {
            blame
                .tokens
                .iter()
                .filter(|t| t.line == line)
                .map(|t| &source[t.range.clone()])
                .collect()
        };
        assert_eq!(
            line(0),
            vec!["[", "cts.https.html", "?", "q=webgpu:api:*", "]"]
        );
        // As are a subtest's name's words and `;`s.
        assert_eq!(
            line(1),
            vec!["[", "dim=\"3d\"", ";", "filt=\"linear\"", "]"]
        );
        // A history from before URLs were split has the whole name as a token,
        // so it doesn't match until it's regenerated.
        let old = FileHistory {
            syntax: history
                .syntax
                .replacen(
                    "cts.https.html::?q=webgpu:api:* i cts.https.html\ncts.https.html::?q=webgpu:api:* o ?\ncts.https.html::?q=webgpu:api:* i q=webgpu:api:*",
                    "cts.https.html?q=webgpu:api:* i cts.https.html?q=webgpu:api:*",
                    1,
                ),
            ..history
        };
        assert!(matches!(
            blame_tokens(source, &old),
            Err(TokenBlameError::TokenMismatch(_))
        ));
    }

    #[test]
    fn test_blame_tokens_mismatch() {
        let history = history("int x;", &["1", "1", "1"], &[]);
        assert!(matches!(
            blame_tokens("int y;", &history),
            Err(TokenBlameError::TokenMismatch(1))
        ));
        assert!(matches!(
            blame_tokens("int x; y", &history),
            Err(TokenBlameError::TokenMismatch(3))
        ));
        let bad_lang = FileHistory {
            lang: "cobol".to_string(),
            ..history
        };
        assert!(matches!(
            blame_tokens("int x;", &bad_lang),
            Err(TokenBlameError::UnknownLang(_))
        ));
    }
}
