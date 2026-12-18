//! A tree as a try push changes it (see `try_delta`): the tree's index, with
//! the push's semantic delta on top, for queries in the push's context (see
//! pipeline-server's `rev`) and its head's pages.
//!
//! - Symbols' crossref data is the tree's with the push's patches, and their
//!   jumprefs the push's if it changes them.
//! - Identifier searches find the identifiers it adds too.
//! - Text searches find the base's matches in files it doesn't change, and
//!   matches in its versions of the files it changes or adds.
//! - File searches find the files it adds, and not those it removes.
//! - The files it changes, and those whose analysis it changes, have its
//!   sources, analysis, and rendered lines.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use async_trait::async_trait;
use futures_core::stream::BoxStream;
use serde_json::Value;
use ustr::{Ustr, UstrMap, ustr};

use super::server_interface::{
    AbstractServer, CommitInfo, ErrorDetails, ErrorLayer, FileMatch, FileMatches, HtmlFileRoot,
    Result, SearchfoxIndexRoot, ServerError, TextBounds, TextMatchInFile, TextMatches,
    TextMatchesByFile, TreeInfo,
};
use crate::blame;
use crate::file_format::analysis::{
    AnalysisSource, WithLocation, read_analysis, read_analysis_values, read_source,
};
use crate::file_format::chunked_gzip::{Row, extract_rows};
use crate::file_format::code_coverage_report;
use crate::file_format::crossref::CrossrefData;
use crate::file_format::jumpref::{JumprefData, TreeJumprefs};
use crate::file_format::recency::FileRecency;
use crate::file_format::repo_data_ingestion::ConcisePerFileInfo;
use crate::file_format::token_names::{NameMatch, TokenNameMatches};
use crate::format::{format_code, source_rows_html};
use crate::git_ops::{RevisionCoverage, git_time_to_chrono};
use crate::hyperblame::journals::JournalKind;
use crate::hyperblame::token_history::{TokenHistory, TokenHistoryOptions};
use crate::hyperblame::token_timeline::{TokenTimeline, TokenTimelineOptions};
use crate::js_environments::scope::EnvironmentScope;
use crate::languages::select_formatting;
use crate::tree_sitter_support::preprocessor::PpExpansions;
use crate::try_delta::{FileChange, TryDelta};

fn not_found(path: &str) -> ServerError {
    ServerError::StickyProblem(ErrorDetails {
        layer: ErrorLayer::DataLayer,
        message: format!("The try push removes {}", path),
    })
}

pub struct TryOverlay {
    base: Box<dyn AbstractServer + Send + Sync>,
    delta: Arc<TryDelta>,
    /// The tree's git repository, which has the head's commit.
    git_path: Option<String>,
    /// The tree's jumprefs, with the push's (see `TreeJumprefs::delta`).
    jumprefs: TreeJumprefs,
}

impl TryOverlay {
    pub fn new(
        base: Box<dyn AbstractServer + Send + Sync>,
        delta: Arc<TryDelta>,
        git_path: Option<String>,
        mut jumprefs: TreeJumprefs,
    ) -> Self {
        jumprefs.delta = delta.jumprefs();
        TryOverlay {
            base,
            delta,
            git_path,
            jumprefs,
        }
    }

    fn repo(&self) -> Result<git2::Repository> {
        let path = self.git_path.as_deref().ok_or(ServerError::Unsupported)?;
        git2::Repository::open(path).map_err(|err| {
            ServerError::StickyProblem(ErrorDetails {
                layer: ErrorLayer::ServerLayer,
                message: err.to_string(),
            })
        })
    }

    /// The file's contents at the head.
    fn head_source(&self, path: &str) -> Result<String> {
        if let Some(file) = self.delta.generated_source(path) {
            return std::fs::read_to_string(&file).map_err(|err| {
                ServerError::StickyProblem(ErrorDetails {
                    layer: ErrorLayer::DataLayer,
                    message: format!("{}: {}", file.display(), err),
                })
            });
        }
        let repo = self.repo()?;
        let blob = repo
            .revparse_single(&self.delta.meta.head)
            .and_then(|object| object.peel_to_tree())
            .and_then(|tree| tree.get_path(std::path::Path::new(path)))
            .and_then(|entry| entry.to_object(&repo))
            .and_then(|object| object.peel_to_blob())
            .map_err(|err| {
                ServerError::StickyProblem(ErrorDetails {
                    layer: ErrorLayer::DataLayer,
                    message: format!("{} at {}: {}", path, self.delta.meta.head, err),
                })
            })?;
        Ok(String::from_utf8_lossy(blob.content()).into_owned())
    }

    /// Whether the push changes the file's contents or analysis, so that its
    /// lines are rendered here rather than the base's.
    fn renders(&self, path: &str) -> bool {
        matches!(
            self.delta.change(path),
            Some(FileChange::Added | FileChange::Modified)
        ) || self.delta.meta.analyzed.contains_key(path)
    }

    /// The file's source records at the head: the push's if it changes them,
    /// else the base's.
    fn head_sources(&self, path: &str) -> Vec<WithLocation<Vec<AnalysisSource>>> {
        let file = match self.delta.analysis_file(path) {
            Some(file) => file.to_string_lossy().into_owned(),
            // (The push changes the file, and its analysis doesn't have it,
            // ex: Rust, or C++ the platform doesn't build: none, rather than
            // the base's, at its lines.)
            None if self.delta.change(path).is_some() => return vec![],
            None => match self
                .base
                .translate_path(SearchfoxIndexRoot::CompressedAnalysis, path)
            {
                Ok(file) => file,
                Err(_) => return vec![],
            },
        };
        if !std::path::Path::new(&file).exists() {
            return vec![];
        }
        read_analysis(&file, &mut read_source)
    }

    /// The source text of the file at the head (changed files' from git).
    fn source_at_head<'a>(&'a self, path: &'a str) -> impl Future<Output = Result<String>> + 'a {
        async move {
            match self.delta.change(path) {
                Some(FileChange::Added | FileChange::Modified) => self.head_source(path),
                Some(FileChange::Removed) => Err(not_found(path)),
                None => self.base.fetch_raw_source(path).await,
            }
        }
    }
}

#[async_trait]
impl AbstractServer for TryOverlay {
    fn clonify(&self) -> Box<dyn AbstractServer + Send + Sync> {
        Box::new(TryOverlay {
            base: self.base.clonify(),
            delta: self.delta.clone(),
            git_path: self.git_path.clone(),
            jumprefs: self.jumprefs.clone(),
        })
    }

    fn tree_info(&self) -> Result<TreeInfo> {
        self.base.tree_info()
    }

    fn commit_info(&self) -> Result<Option<CommitInfo>> {
        let repo = self.repo()?;
        let Ok(commit) = repo
            .revparse_single(&self.delta.meta.head)
            .and_then(|object| object.peel_to_commit())
        else {
            return Ok(None);
        };
        Ok(Some(CommitInfo {
            rev: commit.id().to_string(),
            header: blame::commit_header(&commit).unwrap_or_default(),
            summary: commit
                .summary()
                .ok()
                .flatten()
                .unwrap_or_default()
                .to_string(),
            date: git_time_to_chrono(commit.time()),
        }))
    }

    // (The indexed revision's; the push's added files' are none.)
    fn path_platforms(&self, path: &str) -> Vec<Ustr> {
        self.base.path_platforms(path)
    }

    fn file_facet_info(&self, path: &str) -> Option<(Ustr, Option<Ustr>)> {
        self.base.file_facet_info(path)
    }

    // (Of the indexed revision's file; the push's own rows have notes in
    // place of long lines; see `chunked_gzip::LONG_LINE_CHARS`.)
    fn is_minified(&self, path: &str) -> bool {
        !self.renders(path) && self.base.is_minified(path)
    }

    fn path_facet_info(&self, path: &str) -> (Ustr, bool, Option<Ustr>) {
        self.base.path_facet_info(path)
    }

    // (A try push's context has its branch's crash reports and rules.)
    async fn crash_report(&self, id: &str) -> Result<std::sync::Arc<Value>> {
        self.base.crash_report(id).await
    }

    fn crash_thread_rules(&self) -> Option<std::sync::Arc<crate::crash_threads::ThreadRules>> {
        self.base.crash_thread_rules()
    }

    fn crash_sets(&self) -> Option<crate::crash_sets::CrashSetStore> {
        self.base.crash_sets()
    }

    fn dataflow_mapping(
        &self,
    ) -> Option<std::sync::Arc<crate::dataflow::mapping::DataflowMapping>> {
        self.base.dataflow_mapping()
    }

    fn diagram_mapping(
        &self,
    ) -> Option<std::sync::Arc<crate::cmd_pipeline::diagram_mapping::DiagramMapping>> {
        self.base.diagram_mapping()
    }

    fn lock_regions(
        &self,
        path: &str,
    ) -> Option<std::sync::Arc<crate::dataflow::locks::FileLocks>> {
        self.base.lock_regions(path)
    }

    fn tree_config(&self) -> Result<Value> {
        self.base.tree_config()
    }

    async fn try_import_status(&self, push: &str) -> Result<crate::try_import::ImportStatus> {
        self.base.try_import_status(push).await
    }

    async fn request_try_import(&self, push: &str) -> Result<()> {
        self.base.request_try_import(push).await
    }

    async fn spec_prs(&self, spec: Option<&str>) -> Result<Vec<crate::spec_prs::RepoSummary>> {
        self.base.spec_prs(spec).await
    }

    async fn spec_prs_sync_status(
        &self,
        spec: Option<&str>,
    ) -> Result<crate::spec_prs::SyncStatus> {
        self.base.spec_prs_sync_status(spec).await
    }

    async fn request_spec_prs_sync(&self, spec: Option<&str>) -> Result<()> {
        self.base.request_spec_prs_sync(spec).await
    }

    async fn typo_corrections(&self, query: &str) -> Result<Vec<String>> {
        self.base.typo_corrections(query).await
    }

    async fn spec_prs_imported(&self) -> Result<Vec<String>> {
        self.base.spec_prs_imported().await
    }

    async fn spec_pr_imports(&self, spec: &str) -> Result<Vec<crate::spec_prs::PrImport>> {
        self.base.spec_pr_imports(spec).await
    }

    async fn request_spec_pr_imports(&self, spec: &str, numbers: Option<&[u32]>) -> Result<usize> {
        self.base.request_spec_pr_imports(spec, numbers).await
    }

    async fn try_push(&self, push: &str) -> Result<Option<crate::try_import::TryPush>> {
        self.base.try_push(push).await
    }

    async fn explore(&self, revs: &[String], stack_url: Option<&str>) -> Result<Value> {
        self.base.explore(revs, stack_url).await
    }

    async fn rev_dir(&self, rev: &str, path: &str) -> Result<Option<Value>> {
        self.base.rev_dir(rev, path).await
    }

    async fn rev_file(&self, rev: &str, path: &str) -> Result<Option<crate::format::RevFile>> {
        self.base.rev_file(rev, path).await
    }

    async fn hyperblame_json(&self, rev: &str, path: &str, file: &str) -> Result<String> {
        self.base.hyperblame_json(rev, path, file).await
    }

    async fn history(
        &self,
        rev: &str,
        path: &str,
        scope: Option<&str>,
        token: Option<usize>,
    ) -> Result<Value> {
        self.base.history(rev, path, scope, token).await
    }

    async fn rev_diff(&self, rev: &str, path: &str) -> Result<Option<crate::format::RevDiff>> {
        self.base.rev_diff(rev, path).await
    }

    async fn commit_diff(&self, rev: &str) -> Result<crate::try_review::CommitDiff> {
        self.base.commit_diff(rev).await
    }

    async fn rename_leftovers(
        &self,
        renamed_in: &str,
        at: &str,
        all_of: Option<&str>,
        stack: Option<&str>,
    ) -> Result<Vec<(String, crate::hyperblame::leftovers::Leftovers)>> {
        self.base
            .rename_leftovers(renamed_in, at, all_of, stack)
            .await
    }

    async fn rev_text(&self, rev: &str, path: &str) -> Result<Option<String>> {
        self.base.rev_text(rev, path).await
    }

    async fn token_blame(
        &self,
        rev: &str,
        path: &str,
    ) -> Result<Option<crate::hyperblame::page_blame::PageBlame>> {
        self.base.token_blame(rev, path).await
    }

    async fn commit_page(&self, rev: &str) -> Result<Value> {
        self.base.commit_page(rev).await
    }

    async fn map_rev(&self, kind: &str, rev: &str) -> Result<Option<String>> {
        self.base.map_rev(kind, rev).await
    }

    async fn explore_keys(&self, kind: &str, keys: &str) -> Result<Value> {
        self.base.explore_keys(kind, keys).await
    }

    async fn interdiff_files(&self, a: &str, b: &str) -> Result<Value> {
        self.base.interdiff_files(a, b).await
    }

    async fn interdiff_file(
        &self,
        a: &str,
        b: &str,
        path: &str,
    ) -> Result<crate::format::InterdiffFile> {
        self.base.interdiff_file(a, b, path).await
    }

    async fn outline_diff(
        &self,
        from: &str,
        to: &str,
        path: &str,
        all_from_lines: bool,
    ) -> Result<Value> {
        self.base.outline_diff(from, to, path, all_from_lines).await
    }

    async fn commit_info_json(&self, revs: &str) -> Result<String> {
        self.base.commit_info_json(revs).await
    }

    async fn stack_strip_json(&self, stack: &str, rev: &str, path: &str) -> Result<String> {
        self.base.stack_strip_json(stack, rev, path).await
    }

    fn path_kinds(&self) -> Vec<(Ustr, Ustr)> {
        self.base.path_kinds()
    }

    fn expanded_subsystems(&self) -> Vec<String> {
        self.base.expanded_subsystems()
    }

    fn translate_path(&self, root: SearchfoxIndexRoot, sf_path: &str) -> Result<String> {
        self.base.translate_path(root, sf_path)
    }

    async fn coverage_history(&self, sf_path: &str) -> Result<Option<Vec<RevisionCoverage>>> {
        self.base.coverage_history(sf_path).await
    }

    async fn coverage_summary(
        &self,
        sf_path: &str,
    ) -> Result<Option<code_coverage_report::NodeMetadata>> {
        self.base.coverage_summary(sf_path).await
    }

    async fn fetch_raw_analysis<'a>(&self, sf_path: &str) -> Result<BoxStream<'a, Value>> {
        let path = sf_path.strip_prefix('/').unwrap_or(sf_path);
        let Some(file) = self.delta.analysis_file(path) else {
            // (Like `head_sources`.)
            if self.delta.change(path).is_some() {
                return Ok(Box::pin(tokio_stream::iter(vec![])));
            }
            return self.base.fetch_raw_analysis(sf_path).await;
        };
        // (With their locations, which `read_analysis` takes out of them, as
        // the base's raw records have them.)
        let values = read_analysis_values(&file.to_string_lossy()).unwrap_or_default();
        Ok(Box::pin(tokio_stream::iter(values)))
    }

    fn normalized_analysis_file(&self, sf_path: &str) -> Option<String> {
        // (The base's, for the files the push doesn't change.)
        let path = sf_path.strip_prefix('/').unwrap_or(sf_path);
        if self.delta.analysis_file(path).is_some() || self.delta.change(path).is_some() {
            return None;
        }
        self.base.normalized_analysis_file(sf_path)
    }

    fn analysis_file_len(&self, sf_path: &str) -> Option<u64> {
        let path = sf_path.strip_prefix('/').unwrap_or(sf_path);
        match self.delta.analysis_file(path) {
            Some(file) => super::local_index::decoded_file_len(&file.to_string_lossy()),
            None if self.delta.change(path).is_some() => Some(0),
            None => self.base.analysis_file_len(sf_path),
        }
    }

    async fn fetch_raw_source(&self, sf_path: &str) -> Result<String> {
        let path = sf_path.strip_prefix('/').unwrap_or(sf_path);
        self.source_at_head(path).await
    }

    async fn fetch_formatted_lines(&self, sf_path: &str) -> Result<(Vec<String>, String)> {
        let path = sf_path.strip_prefix('/').unwrap_or(sf_path);
        if !self.renders(path) {
            return self.base.fetch_formatted_lines(sf_path).await;
        }
        let source = self.source_at_head(path).await?;
        let sources = self.head_sources(path);
        let (lines, sym_json) = format_code(
            None,
            &self.jumprefs,
            select_formatting(path),
            path,
            &source,
            &sources,
        );
        Ok((lines.into_iter().map(|line| line.line).collect(), sym_json))
    }

    async fn fetch_html(&self, root: HtmlFileRoot, sf_path: &str) -> Result<String> {
        let path = sf_path.strip_prefix('/').unwrap_or(sf_path);
        if root != HtmlFileRoot::FormattedFile || !self.renders(path) {
            return self.base.fetch_html(root, sf_path).await;
        }
        let source = self.source_at_head(path).await?;
        let sources = self.head_sources(path);
        Ok(source_rows_html(&self.jumprefs, path, &source, &sources).0)
    }

    async fn fetch_html_lines(
        &self,
        requests: Vec<(Ustr, BTreeSet<u32>)>,
    ) -> Result<UstrMap<HashMap<u32, Row>>> {
        let (rendered, rest): (Vec<_>, Vec<_>) = requests
            .into_iter()
            .partition(|(path, _)| self.renders(path));
        let mut rows = self.base.fetch_html_lines(rest).await?;
        for (path, lines) in rendered {
            let html = self.fetch_html(HtmlFileRoot::FormattedFile, &path).await?;
            rows.insert(path, extract_rows(&html, &lines));
        }
        Ok(rows)
    }

    async fn crossref_lookup(&self, symbol: &str) -> Result<Option<CrossrefData>> {
        let base = self.base.crossref_lookup(symbol).await?;
        match self.delta.crossref_patch(symbol)? {
            Some(patch) => Ok(patch.apply(base)),
            None => Ok(base),
        }
    }

    async fn linked_crossref_lookup(
        &self,
        tree: &str,
        symbol: &str,
    ) -> Result<Option<CrossrefData>> {
        self.base.linked_crossref_lookup(tree, symbol).await
    }

    async fn jumpref_lookup(&self, symbol: &str) -> Result<Option<JumprefData>> {
        self.jumprefs.lookup(symbol)
    }

    // (The tree's: a key of the push's results that it doesn't have says
    // nothing; see `SearchResult::ppx`.)
    async fn pp_expansions(&self) -> Result<Arc<PpExpansions>> {
        self.base.pp_expansions().await
    }

    async fn file_recency_lookup(&self, path: &str) -> Result<Option<FileRecency>> {
        self.base.file_recency_lookup(path).await
    }

    async fn js_environment_scope(&self, test: &str) -> Result<Option<EnvironmentScope>> {
        self.base.js_environment_scope(test).await
    }

    async fn search_files(
        &self,
        pathre: &str,
        also_pathre: &str,
        not_pathre: &str,
        include_dirs: bool,
        limit: usize,
    ) -> Result<FileMatches> {
        let mut matches = self
            .base
            .search_files(pathre, also_pathre, not_pathre, include_dirs, limit)
            .await?;
        let also_re = match also_pathre {
            "" => None,
            also_pathre => Some(regex::Regex::new(also_pathre)?),
        };
        let not_re = match not_pathre {
            "" => None,
            not_pathre => Some(regex::Regex::new(not_pathre)?),
        };
        matches
            .file_matches
            .retain(|file| self.delta.change(&file.path) != Some(FileChange::Removed));
        let re = regex::Regex::new(pathre)?;
        for (path, change) in &self.delta.meta.changed {
            if *change == FileChange::Added
                && re.is_match(path)
                && also_re.as_ref().is_none_or(|re| re.is_match(path))
                && !not_re.as_ref().is_some_and(|re| re.is_match(path))
            {
                matches.file_matches.push(FileMatch {
                    path: ustr(path),
                    concise: ConcisePerFileInfo {
                        path_kind: ustr(""),
                        is_dir: false,
                        file_size: 0,
                        bugzilla_component: None,
                        subsystem: None,
                        tags: vec![],
                        description: None,
                        info: Value::Null,
                        coverage: None,
                        platforms: vec![],
                    },
                });
            }
        }
        matches
            .file_matches
            .sort_by(|a, b| a.path.as_str().cmp(b.path.as_str()));
        if matches.file_matches.len() > limit {
            matches.file_matches.truncate(limit);
            matches.limit_hit = true;
        }
        Ok(matches)
    }

    async fn search_identifiers(
        &self,
        needle: &str,
        exact_match: bool,
        ignore_case: bool,
        match_limit: usize,
    ) -> Result<Vec<(Ustr, Ustr)>> {
        let mut results = self
            .base
            .search_identifiers(needle, exact_match, ignore_case, match_limit)
            .await?;
        if let Some(identifiers) = self.delta.identifiers() {
            for ir in identifiers.lookup(needle, exact_match, ignore_case, match_limit) {
                if !results.contains(&(ir.symbol, ir.id)) {
                    results.push((ir.symbol, ir.id));
                }
            }
        }
        results.truncate(match_limit);
        Ok(results)
    }

    async fn search_text(
        &self,
        pattern: &str,
        fold_case: bool,
        path: &str,
        not_path: &str,
        limit: usize,
    ) -> Result<TextMatches> {
        let mut matches = self
            .base
            .search_text(pattern, fold_case, path, not_path, limit)
            .await?;
        // (The push's versions of the files it changes replace the base's.)
        matches
            .by_file
            .retain(|file| self.delta.change(&file.file).is_none());
        let re = regex::RegexBuilder::new(pattern)
            .case_insensitive(fold_case)
            .build()?;
        let path_re = if path.is_empty() {
            None
        } else {
            Some(regex::Regex::new(path)?)
        };
        let not_path_re = if not_path.is_empty() {
            None
        } else {
            Some(regex::Regex::new(not_path)?)
        };
        let mut count: usize = matches.by_file.iter().map(|file| file.matches.len()).sum();
        let mut by_path: BTreeMap<String, TextMatchesByFile> = matches
            .by_file
            .drain(..)
            .map(|file| (file.file.to_string(), file))
            .collect();
        for (file, change) in &self.delta.meta.changed {
            if *change == FileChange::Removed
                || path_re.as_ref().is_some_and(|re| !re.is_match(file))
                || not_path_re.as_ref().is_some_and(|re| re.is_match(file))
            {
                continue;
            }
            let Ok(source) = self.head_source(file) else {
                continue;
            };
            let mut file_matches = vec![];
            for (i, line) in source.lines().enumerate() {
                if count >= limit {
                    matches.limit_hit = true;
                    break;
                }
                if let Some(m) = re.find(line) {
                    file_matches.push(TextMatchInFile {
                        line_num: i as u32 + 1,
                        bounds: TextBounds {
                            start: m.start() as i32,
                            end_exclusive: m.end() as i32,
                        },
                        line_str: line.to_string(),
                        hits: vec![],
                        more_lines: vec![],
                    });
                    count += 1;
                }
            }
            if !file_matches.is_empty() {
                let path_kind = self
                    .base
                    .file_facet_info(file)
                    .map_or_else(|| ustr(""), |(kind, _)| kind);
                by_path.insert(
                    file.clone(),
                    TextMatchesByFile {
                        file: ustr(file),
                        path_kind,
                        matches: file_matches,
                    },
                );
            }
        }
        matches.by_file = by_path.into_values().collect();
        Ok(matches)
    }

    async fn perform_query(&self, q: &str) -> Result<Value> {
        self.base.perform_query(q).await
    }

    fn try_delta_meta(&self) -> Option<crate::try_delta::TryDeltaMeta> {
        Some(self.delta.meta.clone())
    }

    fn old_side(&self, rev: &str) -> Option<Box<dyn AbstractServer + Send + Sync>> {
        // (Its base, the indexed revision.)
        (rev == self.delta.meta.base).then(|| self.base.clonify())
    }

    // (The base's, for the files whose source and analysis are the base's.)
    fn file_cache_identity(&self, path: &str) -> Option<String> {
        let path = path.strip_prefix('/').unwrap_or(path);
        if self.delta.change(path).is_none() && self.delta.analysis_file(path).is_none() {
            return self.base.file_cache_identity(path);
        }
        self.cache_identity()
    }

    fn cache_identity(&self) -> Option<String> {
        // (The delta's, in case it's analyzed again.)
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(self.delta.dir.join("meta.json")).ok()?;
        Some(format!(
            "{} try {} {} {}",
            self.base.cache_identity()?,
            self.delta.meta.head,
            meta.ino(),
            meta.mtime()
        ))
    }

    // (In the head's coordinates, by the tree's repo and history, which have
    // the push's commits rebased onto the indexed revision; see
    // import-try-rebased.sh.)
    fn rev_changed_lines(&self, spec: &str) -> Result<crate::dataflow::slice::ChangedLines> {
        self.base.rev_changed_lines_at(&self.delta.meta.head, spec)
    }

    async fn fetch_history_journal(
        &self,
        kind: JournalKind,
        target: &str,
        source_rev: Option<&str>,
        expand: bool,
    ) -> Result<Vec<Value>> {
        self.base
            .fetch_history_journal(kind, target, source_rev, expand)
            .await
    }

    // (The indexed revision's history; a try push's commits aren't in it.)
    async fn token_history(
        &self,
        token: &str,
        opts: TokenHistoryOptions,
    ) -> Result<Option<TokenHistory>> {
        self.base.token_history(token, opts).await
    }

    async fn token_timeline(
        &self,
        tokens: &[String],
        opts: TokenTimelineOptions,
    ) -> Result<TokenTimeline> {
        self.base.token_timeline(tokens, opts).await
    }

    async fn token_names(
        &self,
        query: &str,
        how: NameMatch,
        limit: usize,
    ) -> Result<TokenNameMatches> {
        self.base.token_names(query, how, limit).await
    }
}
