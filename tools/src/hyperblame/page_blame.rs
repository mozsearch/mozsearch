//! Token-centric blame as presented on source listing pages: what the blame
//! strip shows for each line, the `BLAME_INFO` data the page's JS uses to
//! colorize the strip, describe lines in the blame popup, and map `#tokens=`
//! hashes to lines, and the per-token data for the popup, which the page loads
//! separately in chunks of lines (the "hyperblame" data files).  See "Token
//! blame UI plan" in the hyperblame notes.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write;
use std::ops::RangeInclusive;

use serde::{Deserialize, Serialize};

use super::file_changes::ScopeChange;
use super::token_blame::FileTokenBlame;
use crate::file_format::history::timeline_annotated::RemovalMarker;

/// What the page needs to know about a commit.
pub struct CommitMeta {
    /// When it landed (see `tools::commit_index`), or its commit time if
    /// that's not known, in seconds since the epoch.
    pub time: i64,
    /// Its place among the commits which landed at `time`, if known (see
    /// `CommitPosition::order_key`).
    pub rank: Option<(bool, u64)>,
    pub author: String,
}

#[derive(Deserialize, Serialize)]
pub struct BlameInfo {
    /// `[rev, landing time, author index]` for each commit (see `CommitMeta`), indexed by the
    /// commit indices in the strip's classes and data attributes.
    pub commits: Vec<(String, i64, usize)>,
    pub authors: Vec<String>,
    /// The paths the strip's data attributes refer to; index 0 is the file
    /// itself.
    pub paths: Vec<String>,
    /// The number of tokens on each line, for mapping `#tokens=` hashes, which
    /// name tokens by their (1-based) index in the file, to lines.
    #[serde(rename = "tokenCounts")]
    pub token_counts: Vec<u32>,
    /// The (0-based) first line of each chunk of the popup's data; see
    /// `LinesChunk`.
    pub chunks: Vec<usize>,
    /// The URL of the directory with the page's hyperblame data files
    /// (`commits.json` and `lines-K.json` for each chunk K), which depends on
    /// whether the page is for the tip or a revision.
    #[serde(rename = "dataUrl", skip_serializing_if = "Option::is_none")]
    pub data_url: Option<String>,
    /// The URL prefix of the peephole histories of the page's tokens (see
    /// `hyperblame::peephole`), which are `{peepholeUrl}/{token}.json`.
    #[serde(rename = "peepholeUrl", skip_serializing_if = "Option::is_none")]
    pub peephole_url: Option<String>,
    /// The URL of the history page of the file as of the page's revision (see
    /// `format::history_data`), which the token menu links to with a token's
    /// `?token=N`, for the history of the context it's in.
    #[serde(rename = "historyUrl", skip_serializing_if = "Option::is_none")]
    pub history_url: Option<String>,
    /// How many tokens each commit added and removed in the file (see
    /// `hyperblame::file_changes`), for the heights of the file timeline's
    /// ticks: null for those which didn't change it, or whose changes we
    /// don't know.  (A source page's, if the history has the file's journal.)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<Option<u32>>,
    /// The path most of each commit's tokens had in it (an index into
    /// `paths`), for the commits whose tokens mostly weren't in the file's own
    /// path then (ex: before a rename, or a file it got code from), or, for a
    /// commit without any, the path of its removals, for the file timeline's
    /// links to the commit's diff of the file and the file then.
    #[serde(
        rename = "commitPaths",
        default,
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub commit_paths: BTreeMap<usize, usize>,
}

/// About how many tokens each chunk of the popup's data has.  Chunks end at
/// line boundaries.
pub const CHUNK_TOKENS: usize = 16384;

/// The popup's data for a chunk of lines, the `lines-K.json` hyperblame file
/// for chunk K.
#[derive(Debug, PartialEq, Deserialize, Serialize)]
pub struct LinesChunk {
    /// The (0-based) index of the chunk's first line.
    #[serde(rename = "firstLine")]
    pub first_line: usize,
    /// For each line, its tokens as `[GAP, LENGTH, COMMIT, LINENO]` or
    /// `[GAP, LENGTH, COMMIT, LINENO, PATH]`, where:
    /// - GAP is the number of UTF-16 code units between the end of the
    ///   previous token on the line (or the start of the line) and the token,
    ///   and LENGTH is the token's length in them.
    /// - COMMIT and PATH (0, the file itself, if omitted) are the commit which
    ///   introduced the token and the token's path there, as indices into
    ///   `BlameInfo::commits` and `BlameInfo::paths`.
    /// - LINENO is the token's (1-based) index in the file in that commit, as
    ///   a delta from the previous token in the chunk with the same commit and
    ///   path.
    pub lines: Vec<Vec<Vec<i64>>>,
    /// The predecessors of the tokens that evolved from other tokens, by the
    /// (1-based) index of the token in the file, as `[COMMIT, PATH, LINENO]`.
    pub preds: BTreeMap<u32, (usize, usize, u32)>,
}

fn utf16_len(s: &str) -> usize {
    if s.is_ascii() {
        s.len()
    } else {
        s.chars().map(char::len_utf16).sum()
    }
}

/// The tokens on a line from one commit (and path).
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct StripEntry {
    pub commit: usize,
    pub path: usize,
    /// The ranges of the tokens' indices in the file in that commit.
    pub tokens: Vec<RangeInclusive<u32>>,
}

/// A removal of a run of tokens; see `RemovalMarker`.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct StripRemoval {
    pub commit: usize,
    /// The path of the file in the commit's parent.
    pub path: usize,
    /// The index of the first removed token in the file in the commit's parent.
    pub first_token: u32,
    pub num_removed: u32,
    pub num_moved: u32,
}

/// Which neighbor a line without tokens got its commit from.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
pub enum Interpolation {
    /// The lines on both sides, which have the same commit.
    Between,
    /// The line above, because the lines on either side have different
    /// commits or there are no lines with tokens below.
    Above,
    /// The line below, because there are no lines with tokens above.
    Below,
}

/// What the blame strip shows for a line.
#[derive(Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct StripLine {
    /// The commit whose color the line gets.
    pub commit: Option<usize>,
    /// Set if the line has no tokens and got its commit from its neighbors.
    pub interpolated: Option<Interpolation>,
    /// The line's tokens by commit, newest first.
    pub entries: Vec<StripEntry>,
    /// A removal before the first token of the file; only for the first line.
    pub removal_above: Option<StripRemoval>,
    /// A removal between this line and the next line with tokens.
    pub removal_below: Option<StripRemoval>,
    /// Removals between the tokens of this line, newest first.
    pub removals_within: Vec<StripRemoval>,
}

#[derive(Deserialize, Serialize)]
pub struct PageBlame {
    pub lines: Vec<StripLine>,
    pub info: BlameInfo,
    pub chunks: Vec<LinesChunk>,
    /// Each commit's most changed definitions (see `BlameInfo::changes`), for
    /// `commits.json`.
    #[serde(skip)]
    pub scope_changes: Vec<Vec<ScopeChange>>,
}

struct Indexer {
    info: BlameInfo,
    /// Each commit's `CommitMeta::rank`.
    ranks: Vec<Option<(bool, u64)>>,
    commit_indices: HashMap<String, usize>,
    author_indices: HashMap<String, usize>,
    path_indices: HashMap<String, usize>,
}

impl Indexer {
    fn commit(&mut self, rev: &str, meta: &mut impl FnMut(&str) -> CommitMeta) -> usize {
        if let Some(&index) = self.commit_indices.get(rev) {
            return index;
        }
        let CommitMeta { time, rank, author } = meta(rev);
        let author_index = match self.author_indices.get(&author) {
            Some(&index) => index,
            None => {
                let index = self.info.authors.len();
                self.info.authors.push(author.clone());
                self.author_indices.insert(author, index);
                index
            }
        };
        let index = self.info.commits.len();
        self.info
            .commits
            .push((rev.to_string(), time, author_index));
        self.ranks.push(rank);
        self.commit_indices.insert(rev.to_string(), index);
        index
    }

    fn path(&mut self, path: &str) -> usize {
        if let Some(&index) = self.path_indices.get(path) {
            return index;
        }
        let index = self.info.paths.len();
        self.info.paths.push(path.to_string());
        self.path_indices.insert(path.to_string(), index);
        index
    }

    fn removal(
        &mut self,
        marker: &RemovalMarker,
        meta: &mut impl FnMut(&str) -> CommitMeta,
    ) -> StripRemoval {
        StripRemoval {
            commit: self.commit(&marker.source_rev, meta),
            path: self.path(&marker.path),
            first_token: marker.lineno,
            num_removed: marker.num_removed,
            num_moved: marker.num_moved,
        }
    }
}

/// Coalesce sorted token indices into ranges.
fn token_ranges(mut indices: Vec<u32>) -> Vec<RangeInclusive<u32>> {
    indices.sort_unstable();
    indices.dedup();
    let mut ranges: Vec<RangeInclusive<u32>> = vec![];
    for index in indices {
        match ranges.last_mut() {
            Some(range) if *range.end() + 1 == index => *range = *range.start()..=index,
            _ => ranges.push(index..=index),
        }
    }
    ranges
}

/// Build the page's token blame for the file at `path` whose contents are
/// `source`.  `meta` provides the metadata of the commits the blame refers to.
pub fn page_blame(
    blame: &FileTokenBlame,
    source: &str,
    path: &str,
    meta: impl FnMut(&str) -> CommitMeta,
) -> PageBlame {
    page_blame_with_chunk_tokens(blame, source, path, meta, CHUNK_TOKENS)
}

fn page_blame_with_chunk_tokens(
    blame: &FileTokenBlame,
    source: &str,
    path: &str,
    mut meta: impl FnMut(&str) -> CommitMeta,
    chunk_size: usize,
) -> PageBlame {
    let mut indexer = Indexer {
        info: BlameInfo {
            commits: vec![],
            authors: vec![],
            paths: vec![],
            token_counts: vec![],
            chunks: vec![],
            data_url: None,
            peephole_url: None,
            history_url: None,
            changes: vec![],
            commit_paths: BTreeMap::new(),
        },
        ranks: vec![],
        commit_indices: HashMap::new(),
        author_indices: HashMap::new(),
        path_indices: HashMap::new(),
    };
    indexer.path(path);

    // `FileTokenBlame::lines` orders revisions by when they landed, so learn
    // that as part of assigning commit indices.
    let line_blames = blame.lines(|rev| {
        let index = indexer.commit(rev, &mut meta);
        (indexer.info.commits[index].1, indexer.ranks[index])
    });

    let mut lines = Vec::with_capacity(line_blames.len());
    let mut chunks: Vec<LinesChunk> = vec![];
    let mut chunk_tokens = 0;
    // The last LINENO in the chunk for each commit and path, for deltas.
    let mut last_linenos: HashMap<(usize, usize), u32> = HashMap::new();
    // How many tokens each commit has in each path, for `commit_paths`.
    let mut path_tokens: HashMap<(usize, usize), u32> = HashMap::new();
    for (line_index, line_blame) in line_blames.iter().enumerate() {
        let tokens = &blame.tokens[line_blame.tokens.clone()];
        indexer.info.token_counts.push(tokens.len() as u32);

        if chunks.is_empty() || chunk_tokens >= chunk_size {
            indexer.info.chunks.push(line_index);
            chunks.push(LinesChunk {
                first_line: line_index,
                lines: vec![],
                preds: BTreeMap::new(),
            });
            chunk_tokens = 0;
            last_linenos.clear();
        }
        let chunk = chunks.last_mut().unwrap();
        chunk_tokens += tokens.len();

        // Group the line's tokens by commit and path for the strip, and
        // describe them for the popup.
        let mut groups: Vec<(usize, usize, Vec<u32>)> = vec![];
        let mut chunk_line = Vec::with_capacity(tokens.len());
        let mut prev_end = blame.line_starts[line_index];
        for (offset, token) in tokens.iter().enumerate() {
            let introduced = &token.data.introduced;
            let commit = indexer.commit(&introduced.source_rev, &mut meta);
            let path = indexer.path(&introduced.path);
            *path_tokens.entry((commit, path)).or_default() += 1;
            match groups.iter_mut().find(|g| g.0 == commit && g.1 == path) {
                Some(group) => group.2.push(introduced.lineno),
                None => groups.push((commit, path, vec![introduced.lineno])),
            }

            let last_lineno = last_linenos
                .insert((commit, path), introduced.lineno)
                .unwrap_or(0);
            // (A token which overlaps the one before it, which the tokenizer
            // can make of source it misreads, ex: spec-html's tag names with
            // non-ASCII whitespace in them, only gets the rest of itself.)
            let start = token.range.start.max(prev_end);
            let end = token.range.end.max(start);
            let mut desc = vec![
                utf16_len(&source[prev_end..start]) as i64,
                utf16_len(&source[start..end]) as i64,
                commit as i64,
                introduced.lineno as i64 - last_lineno as i64,
            ];
            if path != 0 {
                desc.push(path as i64);
            }
            chunk_line.push(desc);
            prev_end = end;

            if let Some(predecessor) = &token.data.predecessor {
                let token_index = (line_blame.tokens.start + offset + 1) as u32;
                chunk.preds.insert(
                    token_index,
                    (
                        indexer.commit(&predecessor.source_rev, &mut meta),
                        indexer.path(&predecessor.path),
                        predecessor.lineno,
                    ),
                );
            }
        }
        chunk.lines.push(chunk_line);
        let mut entries: Vec<StripEntry> = groups
            .into_iter()
            .map(|(commit, path, indices)| StripEntry {
                commit,
                path,
                tokens: token_ranges(indices),
            })
            .collect();
        let mut removals_within: Vec<StripRemoval> = line_blame
            .removals_within
            .iter()
            .map(|marker| indexer.removal(marker, &mut meta))
            .collect();
        let commits = &indexer.info.commits;
        let newest_first =
            |a: usize, b: usize| (commits[b].1, &commits[b].0).cmp(&(commits[a].1, &commits[a].0));
        entries.sort_by(|a, b| newest_first(a.commit, b.commit));
        removals_within.sort_by(|a, b| newest_first(a.commit, b.commit));

        lines.push(StripLine {
            commit: line_blame.rev.map(|rev| indexer.commit(rev, &mut meta)),
            interpolated: None,
            entries,
            removal_above: None,
            removal_below: line_blame
                .removal_below
                .map(|marker| indexer.removal(marker, &mut meta)),
            removals_within,
        });
    }
    if let (Some(first), Some(marker)) = (lines.first_mut(), blame.removal_above()) {
        first.removal_above = Some(indexer.removal(marker, &mut meta));
    }
    interpolate_blank_lines(&mut lines);
    indexer.info.commit_paths = commit_paths(&path_tokens, &lines);

    PageBlame {
        lines,
        info: indexer.info,
        chunks,
        scope_changes: vec![],
    }
}

/// The path most of each commit's tokens had in it (see
/// `BlameInfo::commit_paths`), from how many each commit has in each path, or,
/// for a commit without tokens, its removals' (by how many tokens they
/// removed), for the commits whose path isn't the file's own (index 0).  Ties
/// go to the file's own, and then to the first path.
fn commit_paths(
    path_tokens: &HashMap<(usize, usize), u32>,
    lines: &[StripLine],
) -> BTreeMap<usize, usize> {
    let mut counts: BTreeMap<usize, BTreeMap<usize, u32>> = BTreeMap::new();
    for (&(commit, path), &count) in path_tokens {
        *counts.entry(commit).or_default().entry(path).or_default() += count;
    }
    let mut removal_counts: BTreeMap<usize, BTreeMap<usize, u32>> = BTreeMap::new();
    for line in lines {
        let removals = line
            .removal_above
            .iter()
            .chain(&line.removal_below)
            .chain(&line.removals_within);
        for removal in removals {
            *removal_counts
                .entry(removal.commit)
                .or_default()
                .entry(removal.path)
                .or_default() += removal.num_removed;
        }
    }
    for (commit, paths) in removal_counts {
        counts.entry(commit).or_insert(paths);
    }
    counts
        .into_iter()
        .filter_map(|(commit, paths)| {
            let (&path, _) = paths
                .iter()
                .max_by_key(|&(&path, &count)| (count, path == 0, std::cmp::Reverse(path)))?;
            (path != 0).then_some((commit, path))
        })
        .collect()
}

/// Give runs of lines without tokens (blank lines) a commit so that they don't
/// look like they're significant: the commit of the lines on both sides of
/// them if those are the same, otherwise the line above's, which puts the
/// color change at the start of the next line with tokens.
pub fn interpolate_blank_lines(lines: &mut [StripLine]) {
    let interpolate_run = |run: &mut [StripLine], above: Option<usize>, below: Option<usize>| {
        let (commit, how) = match (above, below) {
            (Some(above), Some(below)) if above == below => (above, Interpolation::Between),
            (Some(above), _) => (above, Interpolation::Above),
            (None, Some(below)) => (below, Interpolation::Below),
            (None, None) => return,
        };
        for line in run {
            line.commit = Some(commit);
            line.interpolated = Some(how);
        }
    };
    let mut above = None;
    let mut run_start = None;
    for i in 0..lines.len() {
        if lines[i].entries.is_empty() {
            run_start.get_or_insert(i);
            continue;
        }
        let commit = lines[i].commit;
        if let Some(start) = run_start.take() {
            interpolate_run(&mut lines[start..i], above, commit);
        }
        above = commit;
    }
    if let Some(start) = run_start {
        interpolate_run(&mut lines[start..], above, None);
    }
}

impl PageBlame {
    /// What the blame strip of a block of lines shows (ex: a paragraph of a
    /// rendered document; see `rendered_docs`): all of their tokens, by
    /// commit (and the newest commit's color), the removals between their
    /// tokens, and the removal after them.
    pub fn merge_lines(&self, lines: RangeInclusive<usize>) -> StripLine {
        let lines = *lines.start()..(*lines.end() + 1).min(self.lines.len());
        let last_with_tokens = lines
            .clone()
            .rev()
            .find(|&l| !self.lines[l].entries.is_empty());
        let mut entries: Vec<StripEntry> = vec![];
        let mut removals_within = vec![];
        let mut removal_below = None;
        let mut removal_above = None;
        for l in lines {
            let line = &self.lines[l];
            for entry in &line.entries {
                match entries
                    .iter_mut()
                    .find(|e| e.commit == entry.commit && e.path == entry.path)
                {
                    Some(merged) => merged.tokens.extend(entry.tokens.iter().cloned()),
                    None => entries.push(entry.clone()),
                }
            }
            removals_within.extend(line.removals_within.iter().cloned());
            if let Some(removal) = &line.removal_below {
                if Some(l) == last_with_tokens {
                    removal_below = Some(removal.clone());
                } else {
                    removals_within.push(removal.clone());
                }
            }
            if removal_above.is_none() {
                removal_above = line.removal_above.clone();
            }
        }
        for entry in &mut entries {
            entry.tokens = token_ranges(
                entry
                    .tokens
                    .iter()
                    .flat_map(|range| range.clone())
                    .collect(),
            );
        }
        let commits = &self.info.commits;
        let newest_first =
            |a: usize, b: usize| (commits[b].1, &commits[b].0).cmp(&(commits[a].1, &commits[a].0));
        entries.sort_by(|a, b| newest_first(a.commit, b.commit));
        removals_within.sort_by(|a, b| newest_first(a.commit, b.commit));
        StripLine {
            commit: entries.first().map(|entry| entry.commit),
            interpolated: None,
            entries,
            removal_above,
            removal_below,
            removals_within,
        }
    }
}

impl StripEntry {
    /// "COMMIT:PATH:TOKENS" where TOKENS is comma-separated ranges like
    /// "5-7,9".
    fn write_attr(&self, out: &mut String) {
        write!(out, "{}:{}:", self.commit, self.path).unwrap();
        for (i, range) in self.tokens.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            if range.start() == range.end() {
                write!(out, "{}", range.start()).unwrap();
            } else {
                write!(out, "{}-{}", range.start(), range.end()).unwrap();
            }
        }
    }
}

impl StripRemoval {
    /// "COMMIT:PATH:FIRST_TOKEN:NUM_REMOVED:NUM_MOVED".
    fn write_attr(&self, out: &mut String) {
        write!(
            out,
            "{}:{}:{}:{}:{}",
            self.commit, self.path, self.first_token, self.num_removed, self.num_moved
        )
        .unwrap();
    }
}

impl StripLine {
    /// The classes and data attributes for the line's `.blame-strip` element,
    /// other than the alternating color class and accessibility attributes.
    ///
    /// Classes: `bc-N` names the line's commit, `scar-above`, `scar-below`, and
    /// `scar-within` mark removals (with `sa-N`, `sb-N`, and `sw-N` naming the
    /// newest removal's commit), and `blame-interpolated` marks lines colored
    /// by their neighbors.
    ///
    /// Data attributes: `data-hyperblame` has the line's entries separated by
    /// ";" (see `StripEntry::write_attr`), `data-rm-above`, `data-rm-below`,
    /// and `data-rm-within` have removals separated by ";" (see
    /// `StripRemoval::write_attr`), and `data-interp` is "above" or "below" for
    /// lines colored by only one of their neighbors.
    pub fn strip_attrs(&self) -> (String, String) {
        let mut classes = String::new();
        let mut data = String::new();
        if let Some(commit) = self.commit {
            write!(classes, " bc-{}", commit).unwrap();
        }
        if self.interpolated.is_some() {
            classes.push_str(" blame-interpolated");
        }
        let removal_classes = [
            ("sa", "scar-above", self.removal_above.as_ref()),
            ("sb", "scar-below", self.removal_below.as_ref()),
            ("sw", "scar-within", self.removals_within.first()),
        ];
        for (prefix, class, removal) in removal_classes {
            if let Some(removal) = removal {
                write!(classes, " {} {}-{}", class, prefix, removal.commit).unwrap();
            }
        }

        data.push_str(r#" data-hyperblame=""#);
        for (i, entry) in self.entries.iter().enumerate() {
            if i > 0 {
                data.push(';');
            }
            entry.write_attr(&mut data);
        }
        data.push('"');
        match self.interpolated {
            Some(Interpolation::Above) => data.push_str(r#" data-interp="above""#),
            Some(Interpolation::Below) => data.push_str(r#" data-interp="below""#),
            _ => {}
        }
        let removal_attrs = [
            ("above", self.removal_above.iter().collect::<Vec<_>>()),
            ("below", self.removal_below.iter().collect()),
            ("within", self.removals_within.iter().collect()),
        ];
        for (name, removals) in removal_attrs {
            if removals.is_empty() {
                continue;
            }
            write!(data, r#" data-rm-{}=""#, name).unwrap();
            for (i, removal) in removals.iter().enumerate() {
                if i > 0 {
                    data.push(';');
                }
                removal.write_attr(&mut data);
            }
            data.push('"');
        }
        (classes, data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_overlapping_tokens() {
        use crate::file_format::history::timeline_annotated::HyperLineData;
        use crate::hyperblame::token_blame::{FileHistory, blame_tokens};
        use crate::tree_sitter_support::cst_tokenizer::{
            hypertokenize_with_profile, profile_for_lang,
        };

        // spec-html made a token of the tag name up to the attribute's value
        // when the tag name and the attribute are separated by an ideographic
        // space, and another of the value, which overlap (ex: the WCAG
        // technique ARIA27.html's), so the second only gets the rest of it.
        // (Before TOKENIZER_VERSION 19, whose first token here was `<a　href`,
        // rather than `<a　href="https:`, which the blame's tokens are made
        // to have below.)
        let source = "<p>is <a\u{3000}href=\"https://x\">x</a></p>\n";
        let tokenized =
            hypertokenize_with_profile(profile_for_lang("spec-html").unwrap(), source).unwrap();
        let mut annotated = vec![HyperLineData::new_introduced("0", 0).serialize()];
        for i in 0..tokenized.tokenized.len() {
            annotated.push(HyperLineData::new_introduced("1", i as u32 + 1).serialize());
        }
        let history = FileHistory {
            path: "a.html".to_string(),
            source_rev: git2::Oid::ZERO_SHA1,
            lang: "spec-html".to_string(),
            syntax: tokenized.tokenized.join("\n"),
            annotated: crate::file_format::history::timeline_annotated::encode_annotated(
                &annotated,
            ),
        };
        let mut blame = blame_tokens(source, &history).unwrap();
        let name = source.find("<a").unwrap();
        let overlapped = blame
            .tokens
            .iter_mut()
            .find(|t| t.range.start == name)
            .unwrap();
        overlapped.range.end = source.find("//x").unwrap();
        let ranges: Vec<_> = blame.tokens.iter().map(|t| t.range.clone()).collect();
        assert!(
            ranges.windows(2).any(|w| w[1].start < w[0].end),
            "{:?}",
            ranges
        );
        let meta = |rev: &str| CommitMeta {
            time: rev.parse().unwrap(),
            rank: None,
            author: String::new(),
        };
        let page = page_blame(&blame, source, "a.html", meta);
        // The line's gaps and lengths cover it up to its last token's end
        // (in UTF-16 code units, the ideographic space being 1).
        let line = &page.chunks[0].lines[0];
        let covered: i64 = line.iter().map(|token| token[0] + token[1]).sum();
        let last_end = ranges.iter().map(|r| r.end).max().unwrap();
        assert_eq!(covered as usize, utf16_len(&source[..last_end]));
    }

    #[test]
    fn test_chunks() {
        use crate::file_format::history::timeline_annotated::{HyperLineData, HyperTokenRef};
        use crate::hyperblame::token_blame::{FileHistory, blame_tokens};
        use crate::tree_sitter_support::cst_tokenizer::hypertokenize_source_file;

        // "é" is 2 bytes of UTF-8 but 1 UTF-16 code unit.
        let source = "int x;\n\n  s = \"é\" + x;\n";
        let tokenized = hypertokenize_source_file("a.cpp", source).unwrap();
        // int x ; | s = "é" + x ;
        let revs = ["1", "1", "1", "2", "2", "2", "1", "2", "2"];
        assert_eq!(tokenized.tokenized.len(), revs.len());
        let mut annotated = vec![HyperLineData::new_introduced("0", 0).serialize()];
        for (i, rev) in revs.iter().enumerate() {
            let mut data = HyperLineData::new_introduced(rev, i as u32 + 1);
            if i == 3 {
                data.predecessor = Some(HyperTokenRef {
                    source_rev: "1".into(),
                    path: "old.cpp".into(),
                    lineno: 9,
                });
            }
            annotated.push(data.serialize());
        }
        let history = FileHistory {
            path: "a.cpp".to_string(),
            source_rev: git2::Oid::ZERO_SHA1,
            lang: "cpp".to_string(),
            syntax: tokenized.tokenized.join("\n"),
            annotated: crate::file_format::history::timeline_annotated::encode_annotated(
                &annotated,
            ),
        };
        let blame = blame_tokens(source, &history).unwrap();
        let meta = |rev: &str| CommitMeta {
            time: rev.parse().unwrap(),
            rank: None,
            author: format!("author {}", rev),
        };

        let page = page_blame(&blame, source, "a.cpp", meta);
        assert_eq!(page.info.chunks, vec![0]);
        let commit = |rev: &str| page.info.commits.iter().position(|c| c.0 == rev).unwrap() as i64;
        let (c1, c2) = (commit("1"), commit("2"));
        assert_eq!(
            page.chunks,
            vec![LinesChunk {
                first_line: 0,
                lines: vec![
                    vec![vec![0, 3, c1, 1], vec![1, 1, c1, 1], vec![0, 1, c1, 1]],
                    vec![],
                    vec![
                        vec![2, 1, c2, 4],
                        vec![1, 1, c2, 1],
                        vec![1, 3, c2, 1],
                        vec![1, 1, c1, 4],
                        vec![1, 1, c2, 2],
                        vec![0, 1, c2, 1],
                    ],
                ],
                preds: BTreeMap::from([(4, (c1 as usize, 1, 9))]),
            }]
        );
        assert_eq!(page.info.paths, vec!["a.cpp", "old.cpp"]);

        // With tiny chunks, each chunk starts at a line boundary once the
        // previous one has enough tokens, and deltas start over.
        let page = page_blame_with_chunk_tokens(&blame, source, "a.cpp", meta, 3);
        assert_eq!(page.info.chunks, vec![0, 1]);
        assert_eq!(page.chunks[1].first_line, 1);
        assert_eq!(page.chunks[1].lines[1][0], vec![2, 1, c2, 4]);
        assert_eq!(page.chunks[1].lines[1][3], vec![1, 1, c1, 7]);
    }

    #[test]
    fn test_commit_paths() {
        // Commit 0's tokens are the file's own, commit 1's mostly path 2's
        // (ex: a file it got code from), commit 2's are tied between path 1
        // and the file's own, and commit 3 only removed tokens, from path 1.
        let path_tokens = HashMap::from([
            ((0, 0), 10),
            ((1, 0), 1),
            ((1, 2), 5),
            ((2, 0), 3),
            ((2, 1), 3),
        ]);
        let removal = |commit, path| StripRemoval {
            commit,
            path,
            first_token: 1,
            num_removed: 4,
            num_moved: 0,
        };
        let lines = vec![StripLine {
            removal_below: Some(removal(3, 1)),
            // (Removals don't count for commits with tokens.)
            removals_within: vec![removal(0, 2)],
            ..Default::default()
        }];
        assert_eq!(
            commit_paths(&path_tokens, &lines),
            BTreeMap::from([(1, 2), (3, 1)])
        );
    }

    #[test]
    fn test_token_ranges() {
        assert_eq!(token_ranges(vec![]), vec![]);
        assert_eq!(token_ranges(vec![7, 5, 6, 9, 9]), vec![5..=7, 9..=9]);
    }

    fn line(commit: Option<usize>) -> StripLine {
        StripLine {
            commit,
            entries: commit
                .map(|commit| StripEntry {
                    commit,
                    path: 0,
                    tokens: vec![1..=1],
                })
                .into_iter()
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn test_interpolate_blank_lines() {
        let mut lines: Vec<StripLine> = [None, Some(1), None, None, Some(1), None, Some(2), None]
            .into_iter()
            .map(line)
            .collect();
        interpolate_blank_lines(&mut lines);
        use Interpolation::*;
        assert_eq!(
            lines
                .iter()
                .map(|l| (l.commit, l.interpolated))
                .collect::<Vec<_>>(),
            vec![
                (Some(1), Some(Below)),
                (Some(1), None),
                (Some(1), Some(Between)),
                (Some(1), Some(Between)),
                (Some(1), None),
                (Some(1), Some(Above)),
                (Some(2), None),
                (Some(2), Some(Above)),
            ]
        );

        // A file without any tokens has nothing to interpolate from.
        let mut lines: Vec<StripLine> = [None, None].into_iter().map(line).collect();
        interpolate_blank_lines(&mut lines);
        assert!(
            lines
                .iter()
                .all(|l| l.commit.is_none() && l.interpolated.is_none())
        );
    }

    #[test]
    fn test_merge_lines() {
        let removal = |commit| StripRemoval {
            commit,
            path: 0,
            first_token: 1,
            num_removed: 2,
            num_moved: 0,
        };
        let entry = |commit, tokens: Vec<RangeInclusive<u32>>| StripEntry {
            commit,
            path: 0,
            tokens,
        };
        let page = PageBlame {
            lines: vec![
                StripLine {
                    commit: Some(0),
                    entries: vec![entry(0, vec![1..=2])],
                    removal_below: Some(removal(1)),
                    ..Default::default()
                },
                StripLine::default(),
                StripLine {
                    commit: Some(1),
                    entries: vec![entry(1, vec![1..=1]), entry(0, vec![3..=3])],
                    removal_below: Some(removal(0)),
                    ..Default::default()
                },
            ],
            info: BlameInfo {
                commits: vec![("a".into(), 1, 0), ("b".into(), 2, 0)],
                authors: vec![],
                paths: vec![],
                token_counts: vec![],
                chunks: vec![],
                data_url: None,
                peephole_url: None,
                history_url: None,
                changes: vec![],
                commit_paths: BTreeMap::new(),
            },
            chunks: vec![],
            scope_changes: vec![],
        };
        // The newest commit's tokens come first, and the removal after the
        // first line is within the block.
        let merged = page.merge_lines(0..=2);
        assert_eq!(merged.commit, Some(1));
        assert_eq!(
            merged.entries,
            vec![entry(1, vec![1..=1]), entry(0, vec![1..=3])]
        );
        assert_eq!(merged.removals_within, vec![removal(1)]);
        assert_eq!(merged.removal_below, Some(removal(0)));
    }

    #[test]
    fn test_strip_attrs() {
        let removal = |commit| StripRemoval {
            commit,
            path: 0,
            first_token: 10,
            num_removed: 3,
            num_moved: 1,
        };
        let line = StripLine {
            commit: Some(2),
            interpolated: None,
            entries: vec![
                StripEntry {
                    commit: 2,
                    path: 0,
                    tokens: vec![5..=7, 9..=9],
                },
                StripEntry {
                    commit: 0,
                    path: 1,
                    tokens: vec![3..=3],
                },
            ],
            removal_above: None,
            removal_below: Some(removal(4)),
            removals_within: vec![removal(3), removal(1)],
        };
        assert_eq!(
            line.strip_attrs(),
            (
                " bc-2 scar-below sb-4 scar-within sw-3".to_string(),
                concat!(
                    r#" data-hyperblame="2:0:5-7,9;0:1:3""#,
                    r#" data-rm-below="4:0:10:3:1""#,
                    r#" data-rm-within="3:0:10:3:1;1:0:10:3:1""#
                )
                .to_string()
            )
        );
    }
}
