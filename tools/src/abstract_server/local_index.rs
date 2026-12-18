use async_trait::async_trait;
use flate2::read::GzDecoder;
use futures_core::stream::BoxStream;
use serde_json::{Value, from_str};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;
use tokio::fs::File;
use tokio::io::AsyncReadExt;
use tracing::trace;
use ustr::{Ustr, UstrMap, ustr};

use super::server_interface::{
    AbstractServer, ErrorDetails, ErrorLayer, FileMatches, HtmlFileRoot, Result,
    SearchfoxIndexRoot, ServerError, TextBounds, TextMatchInFile,
};
use super::{CommitInfo, TextMatches, TextMatchesByFile, TreeInfo};

use crate::blame;
use crate::cmd_pipeline::interface::split_file_key;
use crate::file_format::analysis::{read_analyses, read_source};
use crate::file_format::analysis_manglings::escape_record_symbol_commas;
use crate::file_format::bisectable_mmap::BisectableMmap;
use crate::file_format::chunked_gzip::{self, Row};
use crate::file_format::code_coverage_report;
use crate::file_format::config::{GitData, TreeConfig, TreeConfigPaths, load};
use crate::file_format::crossref::CrossrefData;
use crate::file_format::history::timeline_common::JournalVersionRef;
use crate::file_format::identifiers::IdentMap;
use crate::file_format::jumpref::{JumprefData, TreeJumprefs};
use crate::file_format::local_symbols::process_local_symbols;
use crate::file_format::per_file_info::FileLookupMap;
use crate::file_format::per_file_info::read_detailed_file_info;
use crate::file_format::recency::FileRecency;
use crate::file_format::repo_data_ingestion::{PathKindConfig, RepoIngestionConfig};
use crate::file_format::token_names::{NameMatch, TokenNameMatches, TokenNames};
use crate::format::format_code;
use crate::git_ops::{RevisionCoverage, coverage_history, coverage_summary, git_time_to_chrono};
use crate::hyperblame::history_grep::TipFiles;
use crate::hyperblame::journals::{JournalKind, JournalReader};
use crate::hyperblame::token_history::{
    TokenHistory, TokenHistoryOptions, header_html, token_history,
};
use crate::hyperblame::token_timeline::{TokenTimeline, TokenTimelineOptions, token_timeline};
use crate::js_environments::scope::EnvironmentScope;
use crate::languages::select_formatting;
use crate::source_mapping::{NotesRefs, SourceMapping, default_notes_ref};
use crate::tree_sitter_support::preprocessor::PpExpansions;
use crate::try_delta::TryDelta;

use super::TryOverlay;
use std::sync::Arc;

pub mod livegrep {
    // Compilation gets upset about IndexSpec, CloneOptions, PathSpec, and
    // RepoSpec never being constructed in `_.rs` without this.  (It's named
    // `_.rs` because no package name is specified and this is also why we're
    // saying to include "_".)
    #![allow(dead_code)]
    tonic::include_proto!("_");
}

use livegrep::code_search_client::CodeSearchClient;
use livegrep::{Query, search_stats};

/// IO errors amount to a 404 for our purposes which means a sticky problem.
impl From<std::io::Error> for ServerError {
    fn from(err: std::io::Error) -> ServerError {
        ServerError::StickyProblem(ErrorDetails {
            layer: ErrorLayer::ServerLayer,
            message: err.to_string(),
        })
    }
}

impl From<tonic::Status> for ServerError {
    fn from(status: tonic::Status) -> ServerError {
        // There are gRPC codes accessible via code() but for now, especially
        // since we lack the ability to restart the server, it seems safe to
        // assume any problem will not magically fix itself.
        ServerError::StickyProblem(ErrorDetails {
            layer: ErrorLayer::ServerLayer,
            message: status.to_string(),
        })
    }
}

impl From<tonic::transport::Error> for ServerError {
    fn from(err: tonic::transport::Error) -> ServerError {
        // There are gRPC codes accessible via code() but for now, especially
        // since we lack the ability to restart the server, it seems safe to
        // assume any problem will not magically fix itself.
        ServerError::StickyProblem(ErrorDetails {
            layer: ErrorLayer::ServerLayer,
            message: err.to_string(),
        })
    }
}

/// Read newline-delimited JSON that's possibly been gzip-compressed.
/// A file's length decoded: a gzipped one's (by its name) from gzip's trailer
/// (mod 2^32), else its length.
pub(crate) fn decoded_file_len(path: &str) -> Option<u64> {
    use std::io::{Seek, SeekFrom};
    let mut file = fs::File::open(path).ok()?;
    if !path.ends_with(".gz") {
        return Some(file.metadata().ok()?.len());
    }
    file.seek(SeekFrom::End(-4)).ok()?;
    let mut trailer = [0u8; 4];
    file.read_exact(&mut trailer).ok()?;
    Some(u32::from_le_bytes(trailer) as u64)
}

async fn read_maybe_gzipped_ndjson_from_file(path: &str) -> Result<Vec<Value>> {
    let used_path = if path.ends_with(".gz") && !fs::exists(path).unwrap_or(false) {
        &path[..path.len() - 3]
    } else {
        path
    };

    let mut f = File::open(used_path).await?;

    let mut raw_str = String::new();

    // We read the entirety to a buffer because
    // https://github.com/serde-rs/json/issues/160 suggests that the buffered
    // reader performance is likely to be much worse.
    //
    // When we want to go async here,
    // https://github.com/rust-lang/flate2-rs/pull/214 suggests that we want to
    // use the `async-compression` crate.
    if used_path.ends_with(".gz") {
        let mut buffer = Vec::new();
        f.read_to_end(&mut buffer).await?;
        let mut gz = GzDecoder::new(&buffer[..]);

        gz.read_to_string(&mut raw_str)?;
    } else {
        f.read_to_string(&mut raw_str).await?;
    }

    raw_str
        .lines()
        .map(|s| from_str(s).map_err(ServerError::from))
        .collect()
}

/// Helper to ensure that our path-ish use of &str's does not ever try and do
/// something that can escape a hackily constructed path.  We probably should
/// move to using path types more directly.
fn bad_input(message: String) -> ServerError {
    ServerError::StickyProblem(ErrorDetails {
        layer: ErrorLayer::BadInput,
        message,
    })
}

/// A try push's name, normalized (see `try_import::normalize_push`).
fn normalized_push(push: &str) -> Result<String> {
    crate::try_import::normalize_push(push)
        .ok_or_else(|| bad_input(format!("Not a try push: {}", push)))
}

fn validate_absoluteish_path(path: &str) -> Result<()> {
    if path.split("/").any(|x| x == "..") {
        Err(ServerError::StickyProblem(ErrorDetails {
            layer: ErrorLayer::BadInput,
            message: "All paths must be absolute-ish".to_string(),
        }))
    } else {
        Ok(())
    }
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct LocalIndex {
    // We only hold onto the TreeConfigPaths portion of the config because the
    // git data is not `Sync`.  Specifically, the compiler says:
    //
    // "within `TreeConfig`, the trait `Sync` is not implemented for
    // `*mut libgit2_sys::git_repository`"
    //
    // When we need to do local git stuff, we will be able to accomplish this by
    // creating a new `git2::Repository` on demand from the git path.  This is
    // already done in `build-blame.rs` for its compute threads and that's
    // likely the model we should use.
    config_paths: TreeConfigPaths,
    /// Every configured tree's index path, for the tree's `linked_trees`.
    tree_index_paths: BTreeMap<String, String>,
    config_repo_path: String,
    /// The config file, for what needs the tree's whole configuration, git
    /// repositories included (ex: its try pushes' imports), which it loads
    /// then (see `tree_config_loaded`), since they aren't `Sync`.
    config_file: String,
    tree_name: String,
    // Note: IdentMap internally handles the identifiers db not existing
    ident_map: Option<IdentMap>,
    // But for crossref, it's on us.
    crossref_lookup_map: Option<BisectableMmap<CrossrefData>>,
    /// The linked trees' crossrefs (see `TreeConfigPaths::linked_trees`), with
    /// their prefixes, names, and index paths, whose data the tree's symbols
    /// with those prefixes get too (see `CrossrefData::add_linked`).
    linked_crossrefs: Vec<(String, Ustr, String, BisectableMmap<CrossrefData>)>,
    /// The tree's jumpref, and its linked trees'.
    jumprefs: TreeJumprefs,
    /// The files' history digests, for trees with histories (see
    /// `file_format::recency::FileRecency`).
    file_recency_lookup_map: Option<BisectableMmap<FileRecency>>,
    /// The files' concise information, loaded when first needed (it's big,
    /// ex: ~260 MB of JSON for firefox), from `file_lookup_path`.
    file_lookup_map: Arc<OnceLock<FileLookupMap>>,
    file_lookup_path: String,
    /// The history's token-name index, mapped when first needed (see
    /// `file_format::token_names`), if the index has one.
    token_names: Arc<OnceLock<Option<TokenNames>>>,
    /// The conditions of the macro expansions results are inside (see
    /// `SearchResult::ppx`), read when first needed, if the index has them.
    pp_expansions: Arc<OnceLock<Arc<PpExpansions>>>,
    /// The files in any JS environment, read when first needed, if the index
    /// has them (see `js_environments::scope`).
    js_environment_paths: Arc<OnceLock<Option<Arc<HashSet<String>>>>>,
    /// The tree's path kinds' keys and names, in display order.
    path_kinds: Vec<(Ustr, Ustr)>,
    /// And their rules, which guess a path's kind from its path (see
    /// `heuristic_path_kind`), for paths the index doesn't have.
    path_kind_configs: Arc<BTreeMap<Ustr, PathKindConfig>>,
    /// The subsystems whose nested values facets show at first (see
    /// `FacetsConfig`).
    expanded_subsystems: Vec<String>,
    head_info: Option<CommitInfo>,
    /// Whether its gzipped analysis files are as `fetch_raw_analysis` gives
    /// them (its `analysis-normalized` stamp; see compress-outputs.sh and
    /// the normalize-analyses tool).
    analysis_normalized: bool,
}

impl LocalIndex {
    /// `f` of the tree's git data (`tree_config_loaded`'s), or None if the
    /// tree has no coverage repo (or no git data): directory listings look up
    /// each directory's coverage (firefox's ~44k), and opening the git data
    /// opens the tree's repos and its history (~2.7 ms each time on config8).
    fn with_coverage_git<T>(&self, f: impl FnOnce(&GitData) -> Option<T>) -> Option<T> {
        self.config_paths.coverage_repo()?;
        let cfg = self.tree_config_loaded();
        f(cfg.trees.get(&self.tree_name)?.git.as_ref()?)
    }

    /// The tree's configuration, with its git repositories (see
    /// `config_file`), loaded once per thread (git repositories aren't
    /// `Sync`, but they're `Send`).
    fn tree_config_loaded(&self) -> std::rc::Rc<crate::file_format::config::Config> {
        thread_local! {
            static LOADED: std::cell::RefCell<
                HashMap<(String, String), std::rc::Rc<crate::file_format::config::Config>>,
            > = Default::default();
        }
        LOADED.with(|loaded| {
            loaded
                .borrow_mut()
                .entry((self.config_file.clone(), self.tree_name.clone()))
                .or_insert_with(|| {
                    std::rc::Rc::new(load(
                        &self.config_file,
                        false,
                        Some(&self.tree_name),
                        None,
                        None,
                    ))
                })
                .clone()
        })
    }

    fn file_lookup_map(&self) -> &FileLookupMap {
        self.file_lookup_map
            .get_or_init(|| FileLookupMap::new(&self.file_lookup_path))
    }

    fn normalize_and_validate_path<'a>(&self, sf_path: &'a str) -> Result<&'a str> {
        // We normalize off any leading "/" mainly to support our test cases
        // being able to use "/" to indicate they're interested in a root dir.
        let norm_path = sf_path.strip_prefix('/').unwrap_or(sf_path);
        // We don't want anyone trying to construct a path that escapes the
        // sub-tree.
        validate_absoluteish_path(norm_path)?;

        Ok(norm_path)
    }
}

#[async_trait]
impl AbstractServer for LocalIndex {
    fn clonify(&self) -> Box<dyn AbstractServer + Send + Sync> {
        Box::new(self.clone())
    }

    fn tree_info(&self) -> Result<TreeInfo> {
        Ok(TreeInfo {
            name: self.tree_name.clone(),
        })
    }

    fn commit_info(&self) -> Result<Option<CommitInfo>> {
        Ok(self.head_info.clone())
    }

    async fn try_import_status(&self, push: &str) -> Result<crate::try_import::ImportStatus> {
        let push = normalized_push(push)?;
        let cfg = self.tree_config_loaded();
        Ok(crate::try_import::IMPORTS.status(&cfg, &self.tree_name, &push))
    }

    async fn request_try_import(&self, push: &str) -> Result<()> {
        let push = normalized_push(push)?;
        let cfg = self.tree_config_loaded();
        crate::try_import::IMPORTS
            .request(&cfg, &self.tree_name, &push)
            .map(|_| ())
            .map_err(|message| bad_input(message.to_string()))
    }

    async fn note_try_review(&self, push: &str, accepted: bool) -> Result<()> {
        let push = normalized_push(push)?;
        let cfg = self.tree_config_loaded();
        crate::try_carry_over::note_review(&cfg, &self.tree_name, &push, accepted);
        Ok(())
    }

    async fn try_push(&self, push: &str) -> Result<Option<crate::try_import::TryPush>> {
        let push = normalized_push(push)?;
        let cfg = self.tree_config_loaded();
        Ok(crate::try_import::try_push(&cfg, &self.tree_name, &push))
    }

    async fn phabricator_try_push(
        &self,
        revision: u64,
    ) -> Result<Option<crate::code_review::RevisionTryPush>> {
        // (The config, which isn't Send, only until the bot's API is asked.)
        let base = {
            let cfg = self.tree_config_loaded();
            if crate::format::hg_try_importing(&cfg, &self.tree_name).is_none() {
                return Err(ServerError::Unsupported);
            }
            cfg.code_review_url
                .clone()
                .unwrap_or_else(|| crate::code_review::CODE_REVIEW_URL.to_string())
        };
        Ok(crate::code_review::cached_try_push_of_revision(&base, revision).await)
    }

    async fn phabricator_try_diffs(
        &self,
        revision: u64,
    ) -> Result<Vec<crate::code_review::RevisionDiff>> {
        // (The tree importing its try pushes, whose imports these are; see
        // `format::hg_try_importing`.)
        let (base, importing) = {
            let cfg = self.tree_config_loaded();
            let Some(importing) = crate::format::hg_try_importing(&cfg, &self.tree_name) else {
                return Err(ServerError::Unsupported);
            };
            let base = cfg
                .code_review_url
                .clone()
                .unwrap_or_else(|| crate::code_review::CODE_REVIEW_URL.to_string());
            (base, importing)
        };
        let Some(diffs) = crate::code_review::cached_try_diffs(&base, revision).await else {
            return Err(ServerError::TransientProblem(ErrorDetails {
                layer: ErrorLayer::ServerLayer,
                message: "The code review bot's API didn't answer".to_string(),
            }));
        };
        let cfg = self.tree_config_loaded();
        Ok(diffs
            .into_iter()
            .map(|push| {
                let status = crate::try_import::IMPORTS.status(&cfg, &importing, &push.push);
                let analyzing = matches!(status, crate::try_import::ImportStatus::Analyzing { .. });
                let imported =
                    crate::try_import::imported_head(&cfg, &importing, &push.push).is_some();
                let commits = match imported {
                    true => {
                        let (stack, _) =
                            crate::try_import::push_commits(&cfg, &importing, &push.push);
                        let repo = cfg.trees.get(&importing).and_then(|tree| tree.git.as_ref());
                        stack
                            .into_iter()
                            .map(|oid| crate::code_review::DiffCommit {
                                rev: oid.to_string(),
                                phab: repo
                                    .and_then(|git| git.repo.find_commit(oid).ok())
                                    .and_then(|commit| {
                                        crate::commit_index::message_phab_revision(
                                            &String::from_utf8_lossy(commit.message_bytes()),
                                        )
                                    }),
                            })
                            .collect()
                    }
                    false => vec![],
                };
                crate::code_review::RevisionDiff {
                    review: format!("/{}/review/phab/D{}/{}", importing, revision, push.push),
                    semantic: imported
                        && !analyzing
                        && crate::try_import::semantic_head(&cfg, &importing, &push.push).is_some(),
                    status,
                    commits,
                    push,
                }
            })
            .collect())
    }

    async fn spec_prs(&self, spec: Option<&str>) -> Result<Vec<crate::spec_prs::RepoSummary>> {
        let cfg = self.tree_config_loaded();
        Ok(match spec {
            Some(spec) => crate::spec_prs::repo_summary(&cfg, &self.tree_name, spec)
                .into_iter()
                .collect(),
            None => crate::spec_prs::repo_summaries(&cfg, &self.tree_name),
        })
    }

    async fn spec_prs_sync_status(
        &self,
        spec: Option<&str>,
    ) -> Result<crate::spec_prs::SyncStatus> {
        let cfg = self.tree_config_loaded();
        Ok(crate::spec_prs::SYNCS.status(&cfg, &self.tree_name, spec))
    }

    async fn request_spec_prs_sync(&self, spec: Option<&str>) -> Result<()> {
        let cfg = self.tree_config_loaded();
        crate::spec_prs::SYNCS
            .request(&cfg, &self.tree_name, spec)
            .map(|_| ())
            .map_err(|message| bad_input(message.to_string()))
    }

    async fn typo_corrections(&self, query: &str) -> Result<Vec<String>> {
        let cfg = self.tree_config_loaded();
        let Some(tree_config) = cfg.trees.get(&self.tree_name) else {
            return Ok(vec![]);
        };
        Ok(crate::typos::Words::open(&tree_config.paths.index_path)
            .map(|words| crate::typos::correct_query(&words, query))
            .unwrap_or_default())
    }

    async fn spec_prs_imported(&self) -> Result<Vec<String>> {
        let cfg = self.tree_config_loaded();
        Ok(crate::try_import::imported_pull_requests(
            &cfg,
            &self.tree_name,
        ))
    }

    async fn spec_pr_imports(&self, spec: &str) -> Result<Vec<crate::spec_prs::PrImport>> {
        let cfg = self.tree_config_loaded();
        Ok(crate::spec_prs::pr_imports(&cfg, &self.tree_name, spec))
    }

    async fn request_spec_pr_imports(&self, spec: &str, numbers: Option<&[u32]>) -> Result<usize> {
        let cfg = self.tree_config_loaded();
        crate::spec_prs::request_pr_imports(&cfg, &self.tree_name, spec, numbers)
            .map_err(|message| bad_input(message.to_string()))
    }

    async fn rev_file(&self, rev: &str, path: &str) -> Result<Option<crate::format::RevFile>> {
        let cfg = self.tree_config_loaded();
        crate::format::rev_file_data(&cfg, &self.tree_name, rev, path)
            .map_err(|message| bad_input(message.to_string()))
    }

    async fn hyperblame_json(&self, rev: &str, path: &str, file: &str) -> Result<String> {
        let cfg = self.tree_config_loaded();
        crate::format::hyperblame_json(&cfg, &self.tree_name, rev, path, file)
            .map_err(|message| bad_input(message.to_string()))
    }

    async fn stack_strip_json(&self, stack: &str, rev: &str, path: &str) -> Result<String> {
        let cfg = self.tree_config_loaded();
        crate::format::stack_strip_json(&cfg, &self.tree_name, stack, rev, path)
            .map_err(|message| bad_input(message.to_string()))
    }

    async fn history(
        &self,
        rev: &str,
        path: &str,
        scope: Option<&str>,
        token: Option<usize>,
    ) -> Result<Value> {
        let cfg = self.tree_config_loaded();
        crate::format::history_data(&cfg, &self.tree_name, rev, path, scope, token)
            .map_err(|message| bad_input(message.to_string()))
    }

    async fn commit_diff(&self, rev: &str) -> Result<crate::try_review::CommitDiff> {
        let cfg = self.tree_config_loaded();
        crate::try_review::commit_diff_data(&cfg, &self.tree_name, rev)
            .map_err(|message| bad_input(message.to_string()))
    }

    async fn rename_leftovers(
        &self,
        renamed_in: &str,
        at: &str,
        all_of: Option<&str>,
        stack: Option<&str>,
    ) -> Result<Vec<(String, crate::hyperblame::leftovers::Leftovers)>> {
        let cfg = self.tree_config_loaded();
        crate::try_review::rename_leftovers_data(
            &cfg,
            &self.tree_name,
            renamed_in,
            at,
            all_of,
            stack,
        )
        .map_err(|message| bad_input(message.to_string()))
    }

    async fn rev_diff(&self, rev: &str, path: &str) -> Result<Option<crate::format::RevDiff>> {
        let cfg = self.tree_config_loaded();
        crate::format::rev_diff_data(&cfg, &self.tree_name, rev, path)
            .map_err(|message| bad_input(message.to_string()))
    }

    async fn commit_page(&self, rev: &str) -> Result<Value> {
        let cfg = self.tree_config_loaded();
        crate::format::commit_page_data(&cfg, &self.tree_name, rev)
            .map_err(|message| bad_input(message.to_string()))
    }

    async fn commit_info_json(&self, revs: &str) -> Result<String> {
        let cfg = self.tree_config_loaded();
        crate::blame::get_commit_info(&cfg, &self.tree_name, revs)
            .map_err(|message| bad_input(message.to_string()))
    }

    async fn interdiff_files(&self, a: &str, b: &str) -> Result<Value> {
        let cfg = self.tree_config_loaded();
        crate::format::interdiff_files_data(&cfg, &self.tree_name, a, b)
            .map_err(|message| bad_input(message.to_string()))
    }

    async fn interdiff_file(
        &self,
        a: &str,
        b: &str,
        path: &str,
    ) -> Result<crate::format::InterdiffFile> {
        let cfg = self.tree_config_loaded();
        crate::format::interdiff_file_data(&cfg, &self.tree_name, a, b, path)
            .map_err(|message| bad_input(message.to_string()))
    }

    async fn outline_diff(
        &self,
        from: &str,
        to: &str,
        path: &str,
        all_from_lines: bool,
    ) -> Result<Value> {
        let cfg = self.tree_config_loaded();
        let diff =
            crate::format::outline_diff_data(&cfg, &self.tree_name, from, to, path, all_from_lines)
                .map_err(|message| bad_input(message.to_string()))?;
        Ok(serde_json::to_value(diff)?)
    }

    async fn landing(&self) -> Result<Value> {
        // (The whole tree's roll-ups, for its system diagrams.)
        let root = self
            .crossref_lookup(&crate::file_format::rollup::root_subsystem_sym())
            .await?;
        let data_rollups = root.as_ref().is_some_and(|data| data.data_rollup.is_some());
        let call_rollup = root.and_then(|data| data.call_rollup);
        let cfg = self.tree_config_loaded();
        crate::format::landing_data(&cfg, &self.tree_name, call_rollup, data_rollups)
            .map_err(|message| bad_input(message.to_string()))
    }

    async fn explore_keys(&self, kind: &str, keys: &str) -> Result<Value> {
        let cfg = self.tree_config_loaded();
        crate::format::explore_page_data(&cfg, &self.tree_name, kind, keys)
            .map_err(|message| bad_input(message.to_string()))
    }

    async fn landings(&self, days: u32, interesting: bool, pushes: bool) -> Result<Value> {
        let cfg = self.tree_config_loaded();
        crate::format::landings_data(&cfg, &self.tree_name, days, interesting, pushes)
            .map_err(|message| bad_input(message.to_string()))
    }

    async fn lando_landing(
        &self,
        revision: u64,
        revs: &[String],
    ) -> Option<crate::lando::LandoLanding> {
        // (Not holding the config, which isn't Send, while fetching.)
        let base = self.tree_config_loaded().lando_url.clone()?;
        let mut landing = crate::lando::push_landing(&base, revision, revs).await?;
        // (Who asked for it, as the tree's mailmap names them.)
        let cfg = self.tree_config_loaded();
        if let Some(git) = cfg
            .trees
            .get(&self.tree_name)
            .and_then(|tree| tree.get_git().ok())
        {
            landing.requester = git.mailmap.display_email(&landing.requester);
        }
        Some(landing)
    }

    async fn crash_report(&self, id: &str) -> Result<std::sync::Arc<Value>> {
        // (A crash set's crash, from the store, even once crash-stats has
        // dropped it; see `crash_sets`.)
        if let Some(store) = self.crash_sets()
            && let Ok(Some(crash)) = store.crash(id)
        {
            return Ok(std::sync::Arc::new(crash));
        }
        // (Not holding the config, which isn't Send, while fetching.)
        let template = self
            .tree_config_loaded()
            .crash_reports_url
            .clone()
            .unwrap_or_else(|| crate::crash_stack::CRASH_REPORTS_URL.to_string());
        crate::crash_stack::fetch_crash_report(&template, id).await
    }

    fn lock_regions(&self, path: &str) -> Option<Arc<crate::dataflow::locks::FileLocks>> {
        type Locks = HashMap<String, Arc<crate::dataflow::locks::FileLocks>>;
        // (Each index's, read once: it doesn't change while it's served.)
        static LOCKS: std::sync::LazyLock<std::sync::Mutex<HashMap<String, Arc<Locks>>>> =
            std::sync::LazyLock::new(Default::default);
        let index_path = &self.config_paths.index_path;
        let locks = LOCKS
            .lock()
            .unwrap()
            .entry(index_path.clone())
            .or_insert_with(|| {
                let text = std::fs::read_to_string(format!("{}/lock-regions", index_path))
                    .unwrap_or_default();
                Arc::new(
                    text.lines()
                        .filter_map(|line| {
                            serde_json::from_str::<crate::dataflow::locks::FileLocks>(line).ok()
                        })
                        .map(|locks| (locks.path.clone(), Arc::new(locks)))
                        .collect(),
                )
            })
            .clone();
        locks.get(path).cloned()
    }

    fn crash_sets(&self) -> Option<crate::crash_sets::CrashSetStore> {
        let cfg = self.tree_config_loaded();
        let root = cfg
            .crash_sets_path
            .clone()
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                crate::sidecars::sidecar_root(&self.config_paths.index_path)
                    .with_file_name("crash-sets")
            });
        Some(
            crate::crash_sets::CrashSetStore::new(root)
                .with_seed(cfg.crash_sets_seed.clone().map(std::path::PathBuf::from)),
        )
    }

    fn crash_thread_rules(&self) -> Option<std::sync::Arc<crate::crash_threads::ThreadRules>> {
        // (Read each time, and compiled when it changed.)
        let text = self
            .tree_config_loaded()
            .read_tree_config_file_with_default("crash-threads.toml")
            .ok()?;
        crate::crash_threads::ThreadRules::cached(&text)
    }

    fn dataflow_mapping(
        &self,
    ) -> Option<std::sync::Arc<crate::dataflow::mapping::DataflowMapping>> {
        // (Read each time, and parsed when it changed.)
        let text = self
            .tree_config_loaded()
            .read_tree_config_file_with_default("dataflow-mapping.toml")
            .ok()?;
        crate::dataflow::mapping::DataflowMapping::cached(&text)
    }

    fn diagram_mapping(
        &self,
    ) -> Option<std::sync::Arc<crate::cmd_pipeline::diagram_mapping::DiagramMapping>> {
        // (Read each time, and parsed when it changed.)
        let text = self
            .tree_config_loaded()
            .read_tree_config_file_with_default("diagram-mapping.toml")
            .ok()?;
        crate::cmd_pipeline::diagram_mapping::DiagramMapping::cached(&text)
    }

    async fn ui_screenshots_document(&self, path: &str) -> Result<Option<Value>> {
        if path.split('/').any(|part| part == ".." || part.is_empty()) {
            return Ok(None);
        }
        let file = format!(
            "{}/ui-screenshots/documents/{}.json",
            self.config_paths.index_path, path
        );
        Ok(std::fs::read_to_string(file)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok()))
    }

    async fn bugzilla_json(&self, path: &str) -> Result<std::sync::Arc<Value>> {
        // (Not holding the config, which isn't Send, while fetching.)
        let base = self
            .tree_config_loaded()
            .bugzilla_url
            .clone()
            .unwrap_or_else(|| crate::bug_comment::BUGZILLA_URL.to_string());
        crate::bug_comment::fetch_bugzilla(&base, path).await
    }

    async fn bugzilla_page(&self, path: &str) -> Result<String> {
        let base = self
            .tree_config_loaded()
            .bugzilla_url
            .clone()
            .unwrap_or_else(|| crate::bug_comment::BUGZILLA_URL.to_string());
        crate::bug_comment::fetch_bugzilla_page(&base, path).await
    }

    async fn rev_at(&self, time: &str) -> Result<Option<crate::commit_index::RevAt>> {
        let cfg = self.tree_config_loaded();
        crate::format::rev_at(&cfg, &self.tree_name, time)
            .map_err(|message| bad_input(message.to_string()))
    }

    async fn line_map(&self, rev: &str, path: &str) -> Result<Option<Vec<Option<u32>>>> {
        let cfg = self.tree_config_loaded();
        Ok(crate::format::rev_line_map(
            &cfg,
            &self.tree_name,
            rev,
            path,
        ))
    }

    async fn rev_text(&self, rev: &str, path: &str) -> Result<Option<String>> {
        let cfg = self.tree_config_loaded();
        Ok(crate::format::rev_text(&cfg, &self.tree_name, rev, path))
    }

    async fn token_blame(
        &self,
        rev: &str,
        path: &str,
    ) -> Result<Option<crate::hyperblame::page_blame::PageBlame>> {
        let cfg = self.tree_config_loaded();
        Ok(crate::format::rev_token_blame(
            &cfg,
            &self.tree_name,
            rev,
            path,
        ))
    }

    async fn map_rev(&self, kind: &str, rev: &str) -> Result<Option<String>> {
        match kind {
            "hg" => {
                let Some(git_path) = &self.config_paths.git_path else {
                    return Ok(None);
                };
                // (Mercurial's revisions are hex.)
                if !crate::git_ops::is_hex_rev(rev) {
                    return Ok(None);
                }
                // (The system git, with SHA-1 collision detection, since
                // this works on a source repo; see `fast_import_git` for our
                // git.)
                let output = std::process::Command::new("git")
                    .arg("cinnabar")
                    .arg("hg2git")
                    .arg(rev)
                    .current_dir(git_path)
                    .output()?;
                let mapped = crate::git_ops::decode_bytes(output.stdout)
                    .trim()
                    .to_string();
                // (Unknown revisions map to zeroes.)
                Ok((output.status.success()
                    && !mapped.is_empty()
                    && mapped.bytes().any(|b| b != b'0'))
                .then_some(mapped))
            }
            "old" => {
                let cfg = self.tree_config_loaded();
                let Ok(old) = git2::Oid::from_str(rev) else {
                    return Ok(None);
                };
                Ok(cfg
                    .trees
                    .get(&self.tree_name)
                    .and_then(|tree| tree.git.as_ref())
                    .and_then(|git| git.new_rev_for_old_rev(old))
                    .map(|new| new.to_string()))
            }
            "ref" => {
                let cfg = self.tree_config_loaded();
                Ok(cfg
                    .trees
                    .get(&self.tree_name)
                    .and_then(|tree| tree.git.as_ref())
                    .and_then(|git| crate::git_ops::resolve_ref_name(&git.repo, rev)))
            }
            // (A commit's first parent: ex: a review's patch's, whose file
            // the review's removed lines link, as it was; see the
            // web-server's `source-parent` routes.)
            "parent" => {
                if !crate::git_ops::is_hex_rev(rev) {
                    return Ok(None);
                }
                let cfg = self.tree_config_loaded();
                Ok(cfg
                    .trees
                    .get(&self.tree_name)
                    .and_then(|tree| tree.git.as_ref())
                    .and_then(|git| {
                        let commit = git.repo.revparse_single(rev).ok()?.peel_to_commit().ok()?;
                        Some(commit.parent_id(0).ok()?.to_string())
                    }))
            }
            _ => Err(bad_input(format!("Unknown kind of revision: {}", kind))),
        }
    }

    async fn rev_dir(&self, rev: &str, path: &str) -> Result<Option<Value>> {
        let cfg = self.tree_config_loaded();
        crate::format::rev_dir_data(&cfg, &self.tree_name, rev, path)
            .map_err(|message| bad_input(message.to_string()))
    }

    async fn explore(&self, revs: &[String], stack_url: Option<&str>) -> Result<Value> {
        let cfg = self.tree_config_loaded();
        let git = cfg
            .trees
            .get(&self.tree_name)
            .and_then(|tree| tree.git.as_ref())
            .ok_or(ServerError::Unsupported)?;
        let mut refs = vec![];
        for rev in revs {
            let commit = git
                .repo
                .revparse_single(rev)
                .and_then(|object| object.peel_to_commit())
                .map_err(|_| bad_input(format!("No commit {}", rev)))?;
            refs.push(crate::commit_index::commit_ref(&commit));
        }
        crate::hyperblame::explore::mark_history_backouts(
            git.history.as_ref().map(|h| Path::new(&h.path)),
            &mut refs,
        );
        crate::format::explore_data(&cfg, &self.tree_name, &refs, None, stack_url)
            .map_err(|message| bad_input(message.to_string()))
    }

    fn tree_config(&self) -> Result<Value> {
        let mut config = serde_json::to_value(&self.config_paths)?;
        if let Some(config) = config.as_object_mut() {
            config.remove("private");
        }
        Ok(config)
    }

    fn cache_identity(&self) -> Option<String> {
        // (Its `all-files`, which indexing rewrites, as the sidecars' stamp.)
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(format!("{}/all-files", self.config_paths.index_path)).ok()?;
        Some(format!(
            "{} {} {} {}",
            self.tree_name,
            meta.ino(),
            meta.mtime(),
            meta.len()
        ))
    }

    fn rev_changed_lines(&self, spec: &str) -> Result<crate::dataflow::slice::ChangedLines> {
        // (The indexed revision's files.)
        let head = self
            .head_info
            .as_ref()
            .map_or("HEAD".to_string(), |info| info.rev.clone());
        self.rev_changed_lines_at(&head, spec)
    }

    fn rev_changed_lines_at(
        &self,
        context: &str,
        spec: &str,
    ) -> Result<crate::dataflow::slice::ChangedLines> {
        let bad = |message: String| {
            ServerError::StickyProblem(ErrorDetails {
                layer: ErrorLayer::BadInput,
                message,
            })
        };
        let path = self
            .config_paths
            .git_path
            .as_deref()
            .ok_or(ServerError::Unsupported)?;
        let repo = git2::Repository::open(path).map_err(|err| bad(err.message().to_string()))?;
        // (Its token-centric history, if it has one, for the lines' commits.)
        let cfg = self.tree_config_loaded();
        let history = cfg
            .trees
            .get(&self.tree_name)
            .and_then(|tree| tree.git.as_ref())
            .and_then(|git| git.history.as_ref());
        crate::rev_lines::rev_changed_lines(&repo, history, context, spec).map_err(bad)
    }

    fn file_facet_info(&self, path: &str) -> Option<(Ustr, Option<Ustr>)> {
        self.file_lookup_map()
            .lookup_file_from_str(path)
            .map(|info| (info.path_kind, info.subsystem))
    }

    fn path_platforms(&self, path: &str) -> Vec<Ustr> {
        self.file_lookup_map()
            .lookup_file_from_str(path)
            .map(|info| info.platforms.clone())
            .unwrap_or_default()
    }

    fn is_minified(&self, path: &str) -> bool {
        self.file_lookup_map()
            .lookup_file_from_str(path)
            .is_some_and(|info| {
                info.tags
                    .iter()
                    .any(|tag| tag == crate::file_format::repo_data_ingestion::MINIFIED_TAG)
            })
    }

    fn rendered_line_template(&self, path: &str) -> Option<String> {
        let cfg = self.tree_config_loaded();
        crate::format::rendered_line_template(&cfg, &self.tree_name, path)
    }

    fn spec_excerpts(&self, path: &str, lines: &[u32]) -> Vec<Option<crate::format::SpecExcerpt>> {
        let cfg = self.tree_config_loaded();
        match cfg.trees.get(&self.tree_name) {
            Some(tree_config) => {
                crate::format::spec_excerpts(&self.tree_name, tree_config, path, lines)
            }
            None => vec![None; lines.len()],
        }
    }

    fn path_kinds(&self) -> Vec<(Ustr, Ustr)> {
        self.path_kinds.clone()
    }

    fn path_facet_info(&self, path: &str) -> (Ustr, bool, Option<Ustr>) {
        match self.file_facet_info(path) {
            Some((kind, subsystem)) => (kind, true, subsystem),
            None if !self.path_kind_configs.is_empty() => (
                crate::file_format::repo_data_ingestion::heuristic_path_kind(
                    &self.path_kind_configs,
                    path,
                ),
                false,
                None,
            ),
            None => (ustr::ustr(""), false, None),
        }
    }

    fn expanded_subsystems(&self) -> Vec<String> {
        self.expanded_subsystems.clone()
    }

    fn translate_path(&self, root: SearchfoxIndexRoot, sf_path: &str) -> Result<String> {
        match root {
            SearchfoxIndexRoot::CompressedAnalysis => Ok(format!(
                "{}/analysis/{}.gz",
                self.config_paths.index_path, sf_path
            )),
            SearchfoxIndexRoot::ConfigRepo => Ok(format!("{}/{}", self.config_repo_path, sf_path)),
            SearchfoxIndexRoot::IndexTemplates => Ok(format!(
                "{}/templates/{}",
                self.config_paths.index_path, sf_path
            )),
            SearchfoxIndexRoot::IndexPages => Ok(format!(
                "{}/pages/{}",
                self.config_paths.index_path, sf_path
            )),
            SearchfoxIndexRoot::UncompressedDirectoryListing => Ok(format!(
                "{}/dir/{}/index.html",
                self.config_paths.index_path, sf_path
            )),
        }
    }

    async fn coverage_history(&self, sf_path: &str) -> Result<Option<Vec<RevisionCoverage>>> {
        let norm_path = self.normalize_and_validate_path(sf_path)?;
        Ok(self.with_coverage_git(|git| coverage_history(Some(git), norm_path)))
    }

    async fn coverage_summary(
        &self,
        sf_path: &str,
    ) -> Result<Option<code_coverage_report::NodeMetadata>> {
        let norm_path = self.normalize_and_validate_path(sf_path)?;
        Ok(self.with_coverage_git(|git| {
            let commit = git.repo.head().ok()?.peel_to_commit().ok()?;
            let coverage_rev = format!("refs/tags/reverse/all/all/{}", commit.id());
            coverage_summary(Some(git), &coverage_rev, norm_path)
        }))
    }

    async fn fetch_raw_analysis<'a>(&self, sf_path: &str) -> Result<BoxStream<'a, Value>> {
        let norm_path = self.normalize_and_validate_path(sf_path)?;
        let full_path = self.translate_path(SearchfoxIndexRoot::CompressedAnalysis, norm_path)?;
        let mut values = read_maybe_gzipped_ndjson_from_file(&full_path).await?;
        // (As `read_analyses` reads them, unless they're written so; see
        // `escape_record_symbol_commas` and `normalized_analysis_file`.)
        if !self.analysis_normalized {
            values.iter_mut().for_each(escape_record_symbol_commas);
            process_local_symbols(&mut values);
        }
        Ok(Box::pin(tokio_stream::iter(values)))
    }

    fn normalized_analysis_file(&self, sf_path: &str) -> Option<String> {
        if !self.analysis_normalized {
            return None;
        }
        let norm_path = self.normalize_and_validate_path(sf_path).ok()?;
        let full_path = self
            .translate_path(SearchfoxIndexRoot::CompressedAnalysis, norm_path)
            .ok()?;
        Path::new(&full_path).is_file().then_some(full_path)
    }

    fn analysis_file_len(&self, sf_path: &str) -> Option<u64> {
        let norm_path = self.normalize_and_validate_path(sf_path).ok()?;
        let full_path = self
            .translate_path(SearchfoxIndexRoot::CompressedAnalysis, norm_path)
            .ok()?;
        // (Or uncompressed, as `read_maybe_gzipped_ndjson_from_file` reads it.)
        decoded_file_len(&full_path).or_else(|| decoded_file_len(full_path.strip_suffix(".gz")?))
    }

    async fn fetch_raw_source(&self, sf_path: &str) -> Result<String> {
        let norm_path = self.normalize_and_validate_path(sf_path)?;
        let full_path = if norm_path.starts_with("__GENERATED__/") {
            format!(
                "{}/{}",
                self.config_paths.objdir_path,
                norm_path.strip_prefix("__GENERATED__/").unwrap()
            )
        } else {
            format!("{}/{}", self.config_paths.files_path, norm_path)
        };

        let mut f = File::open(full_path).await?;
        let mut raw_str = String::new();
        f.read_to_string(&mut raw_str).await?;
        Ok(raw_str)
    }

    async fn fetch_history_journal(
        &self,
        kind: JournalKind,
        target: &str,
        source_rev: Option<&str>,
        expand: bool,
    ) -> Result<Vec<Value>> {
        let problem = |layer: ErrorLayer, message: String| {
            ServerError::StickyProblem(ErrorDetails { layer, message })
        };
        let Some(history_path) = &self.config_paths.history_path else {
            return Err(problem(
                ErrorLayer::ConfigLayer,
                "this tree has no history".to_string(),
            ));
        };
        let repo = git2::Repository::open(format!("{}/timeline", history_path))
            .map_err(|e| problem(ErrorLayer::DataLayer, e.to_string()))?;
        let branch_ref = self
            .config_paths
            .git_branch
            .as_ref()
            .map_or("HEAD".to_string(), |branch| {
                format!("refs/heads/{}", branch)
            });
        let timeline_rev = match source_rev {
            // The timeline repo's notes map source revisions to timeline commits;
            // see `source_mapping`.
            Some(rev) => {
                let rev = git2::Oid::from_str(rev)
                    .map_err(|e| problem(ErrorLayer::BadInput, e.to_string()))?;
                let notes_refs = NotesRefs {
                    write: default_notes_ref(&repo, &branch_ref),
                    read: vec![],
                };
                SourceMapping::open(&repo, &notes_refs)
                    .lookup(&repo, rev)
                    .ok_or_else(|| {
                        problem(
                            ErrorLayer::BadInput,
                            format!("no history for source revision {}", rev),
                        )
                    })?
            }
            None => repo
                .refname_to_id(&branch_ref)
                .map_err(|e| problem(ErrorLayer::DataLayer, e.to_string()))?,
        };
        let version = JournalVersionRef {
            timeline_rev: timeline_rev.to_string(),
            path: kind.journal_path(target),
        };
        JournalReader::new(&repo)
            .records_json(kind, &version, expand)
            .map_err(|e| problem(ErrorLayer::DataLayer, e))
    }

    async fn token_history(
        &self,
        token: &str,
        opts: TokenHistoryOptions,
    ) -> Result<Option<TokenHistory>> {
        // (Trees without the token-centric history have none.)
        let cfg = self.tree_config_loaded();
        let Some(git) = cfg
            .trees
            .get(&self.tree_name)
            .and_then(|tree| tree.git.as_ref())
        else {
            return Err(ServerError::Unsupported);
        };
        let Some(history) = &git.history else {
            return Err(ServerError::Unsupported);
        };
        // (The view's records' commits' headers, from the tree's repo.)
        let header = |rev: &str| {
            let commit = git2::Oid::from_str(rev)
                .ok()
                .and_then(|oid| git.repo.find_commit(oid).ok())?;
            Some(header_html(commit.message().ok()?))
        };
        token_history(history, token, opts, &header).map_err(|message| {
            ServerError::StickyProblem(ErrorDetails {
                layer: ErrorLayer::DataLayer,
                message,
            })
        })
    }

    async fn history_grep(
        &self,
        args: &crate::hyperblame::history_grep::HistoryGrepArgs,
        limits: &crate::query_limits::QueryLimits,
        tier: crate::query_limits::Tier,
    ) -> Result<crate::hyperblame::history_grep::HistoryGrep> {
        // (Trees without the token-centric history have none.)
        let cfg = self.tree_config_loaded();
        let Some(git) = cfg
            .trees
            .get(&self.tree_name)
            .and_then(|tree| tree.git.as_ref())
        else {
            return Err(ServerError::Unsupported);
        };
        let Some(history) = &git.history else {
            return Err(ServerError::Unsupported);
        };
        let names = |query: &str, how: NameMatch, limit: usize| {
            let names = self.token_names.get_or_init(|| {
                TokenNames::open(&Path::new(&self.config_paths.index_path).join("token-names"))
            });
            names.as_ref().map(|names| names.find(query, how, limit))
        };
        // (A timeline's tip's files with its tokens, from the tree's text
        // search, if they're not too many.  A pattern the search rejects is
        // ours, and wrong, which is an error; it being unavailable isn't, but
        // the timeline says so, as does the log.)
        let tip_files = |tokens: &[String]| -> Result<TipFiles> {
            let words: BTreeSet<String> = tokens.iter().map(|token| token.to_lowercase()).collect();
            if words.is_empty() {
                return Ok(TipFiles::Unknown("it has no tokens".to_string()));
            }
            // (livegrep's RE2 has POSIX syntax, without `(?:`.)
            let pattern = format!(
                r"\b({})\b",
                words
                    .iter()
                    .map(|word| regex::escape(word))
                    .collect::<Vec<_>>()
                    .join("|")
            );
            match tokio::runtime::Handle::current().block_on(self.search_text(
                &pattern,
                true,
                "",
                "",
                MAX_TIP_FILES_MATCHES,
            )) {
                Ok(found) if found.timed_out => Ok(TipFiles::Unknown(
                    "the tree's text search for its tokens timed out".to_string(),
                )),
                Ok(found) if found.limit_hit => Ok(TipFiles::Unknown(format!(
                    "the tree has over {} lines with its tokens",
                    MAX_TIP_FILES_MATCHES
                ))),
                Ok(found) => Ok(TipFiles::Files(
                    found
                        .by_file
                        .into_iter()
                        .map(|file| file.file.to_string())
                        .collect(),
                )),
                Err(
                    err @ ServerError::StickyProblem(ErrorDetails {
                        layer: ErrorLayer::BadInput,
                        ..
                    }),
                ) => Err(err),
                Err(err) => {
                    eprintln!(
                        "history_grep: the text search for {:?} failed: {:?}",
                        pattern, err
                    );
                    Ok(TipFiles::Unknown(format!(
                        "the tree's text search failed ({})",
                        match &err {
                            ServerError::StickyProblem(details)
                            | ServerError::TransientProblem(details) => details.message.clone(),
                            err => format!("{:?}", err),
                        }
                    )))
                }
            }
        };
        // (It reads many blobs; block_in_place lets the runtime's other tasks
        // run meanwhile.)
        tokio::task::block_in_place(|| {
            crate::hyperblame::history_grep::history_grep(
                history, &git.repo, args, limits, tier, &names, &tip_files,
            )
        })
    }

    async fn token_names(
        &self,
        query: &str,
        how: NameMatch,
        limit: usize,
    ) -> Result<TokenNameMatches> {
        let names = self.token_names.get_or_init(|| {
            TokenNames::open(&Path::new(&self.config_paths.index_path).join("token-names"))
        });
        let Some(names) = names else {
            return Err(ServerError::Unsupported);
        };
        let (names, more) = names.find(query, how, limit);
        Ok(TokenNameMatches { names, more })
    }

    async fn token_timeline(
        &self,
        tokens: &[String],
        opts: TokenTimelineOptions,
    ) -> Result<TokenTimeline> {
        // (Trees without the token-centric history have none.)
        let cfg = self.tree_config_loaded();
        let Some(history) = cfg
            .trees
            .get(&self.tree_name)
            .and_then(|tree| tree.git.as_ref())
            .and_then(|git| git.history.as_ref())
        else {
            return Err(ServerError::Unsupported);
        };
        token_timeline(history, tokens, opts).map_err(|message| {
            ServerError::StickyProblem(ErrorDetails {
                layer: ErrorLayer::DataLayer,
                message,
            })
        })
    }

    async fn fetch_formatted_lines(&self, sf_path: &str) -> Result<(Vec<String>, String)> {
        let norm_path = self.normalize_and_validate_path(sf_path)?;
        let source = self.fetch_raw_source(sf_path).await?;
        let analysis_path =
            self.translate_path(SearchfoxIndexRoot::CompressedAnalysis, norm_path)?;
        let analysis = read_analyses(&[analysis_path], &mut read_source);

        let (raw_lines, sym_json) = format_code(
            None,
            &self.jumprefs,
            select_formatting(sf_path),
            sf_path,
            source.as_str(),
            &analysis,
        );

        let lines = raw_lines.into_iter().map(|line| line.line).collect();

        Ok((lines, sym_json))
    }

    async fn fetch_html_lines(
        &self,
        requests: Vec<(Ustr, BTreeSet<u32>)>,
    ) -> Result<UstrMap<HashMap<u32, Row>>> {
        let mut files = Vec::with_capacity(requests.len());
        for (key, lines) in requests {
            // (A linked tree's file's rows are in its index; see `file_key`.)
            let (tree, path) = split_file_key(&key);
            let index_path = match tree {
                None => &self.config_paths.index_path,
                Some(tree) => match self.linked_crossrefs.iter().find(|(_, t, _, _)| t == tree) {
                    Some((_, _, index_path, _)) => index_path,
                    None => continue,
                },
            };
            let norm_path = self.normalize_and_validate_path(path)?;
            let gz_path = format!("{}/file/{}.gz", index_path, norm_path);
            files.push((key, gz_path, lines));
        }
        tokio::task::spawn_blocking(move || read_rows_of_files(files)).await?
    }

    async fn fetch_html(&self, root: HtmlFileRoot, sf_path: &str) -> Result<String> {
        let norm_path = self.normalize_and_validate_path(sf_path)?;
        let (full_path, is_gzipped) = match root {
            HtmlFileRoot::FormattedFile => (
                format!("{}/file/{}.gz", self.config_paths.index_path, norm_path),
                true,
            ),
            HtmlFileRoot::FormattedDir => {
                // Our tree-relative paths should not start with a slash

                // We want a trailing slash for directories, and the input is allowed
                // to do either.  The exception is that for the root directory, ""
                // is the right choice because our "no leading /" rule trumps our
                // "yes trailing /" rule for path manipulation.
                let norm_path = if norm_path.is_empty() {
                    "".to_string()
                } else if norm_path.ends_with('/') {
                    norm_path.to_string()
                } else {
                    format!("{}/", norm_path)
                };
                (
                    format!(
                        "{}/dir/{}index.html.gz",
                        self.config_paths.index_path, norm_path
                    ),
                    true,
                )
            }
            HtmlFileRoot::FormattedTemplate => (
                format!("{}/templates/{}", self.config_paths.index_path, norm_path),
                false,
            ),
        };

        if !is_gzipped {
            let mut f = File::open(full_path).await?;
            let mut raw_str = String::new();
            f.read_to_string(&mut raw_str).await?;
            return Ok(raw_str);
        }

        let mut f = File::open(full_path).await?;
        let mut buffer = Vec::new();
        f.read_to_end(&mut buffer).await?;

        // When we want to go async here,
        // https://github.com/rust-lang/flate2-rs/pull/214 suggests that we want
        // to use the `async-compression` crate.
        let mut gz = GzDecoder::new(&buffer[..]);

        let mut raw_str = String::new();
        gz.read_to_string(&mut raw_str)?;

        Ok(raw_str)
    }

    async fn crossref_lookup(&self, symbol: &str) -> Result<Option<CrossrefData>> {
        let now = Instant::now();
        let mut result = match &self.crossref_lookup_map {
            Some(crossref) => crossref.lookup(symbol),
            None => Ok(None),
        };
        for (prefix, tree, _, crossref) in &self.linked_crossrefs {
            if !symbol.starts_with(prefix.as_str()) {
                continue;
            }
            if let Ok(own) = &mut result
                && let Ok(Some(linked)) = crossref.lookup(symbol)
            {
                own.get_or_insert_with(CrossrefData::default)
                    .add_linked(linked, *tree);
            }
        }
        trace!(
            duration_us = now.elapsed().as_micros() as u64,
            "crossref_lookup: {}", symbol
        );
        result
    }

    async fn linked_crossref_lookup(
        &self,
        tree: &str,
        symbol: &str,
    ) -> Result<Option<CrossrefData>> {
        let Some((_, tree, _, crossref)) =
            self.linked_crossrefs.iter().find(|(_, t, _, _)| t == tree)
        else {
            return Ok(None);
        };
        let mut data = crossref.lookup(symbol)?;
        if let Some(data) = &mut data {
            data.tag_tree(*tree);
        }
        Ok(data)
    }

    async fn file_recency_lookup(&self, path: &str) -> Result<Option<FileRecency>> {
        match &self.file_recency_lookup_map {
            Some(file_recency) => file_recency.lookup(path),
            None => Ok(None),
        }
    }

    async fn js_environment_scope(&self, test: &str) -> Result<Option<EnvironmentScope>> {
        let index_path = &self.config_paths.index_path;
        let in_any = self.js_environment_paths.get_or_init(|| {
            let text = std::fs::read_to_string(Path::new(index_path).join("js-environments-paths"))
                .ok()?;
            Some(Arc::new(
                text.lines()
                    .filter(|line| !line.is_empty())
                    .map(String::from)
                    .collect(),
            ))
        });
        let Some(in_any) = in_any.clone() else {
            return Ok(None);
        };
        let Some(info) = read_detailed_file_info(test, index_path) else {
            return Ok(None);
        };
        Ok(info
            .info
            .get("js_environments")
            .and_then(|envs| EnvironmentScope::of_test(test, envs, in_any)))
    }

    async fn jumpref_lookup(&self, symbol: &str) -> Result<Option<JumprefData>> {
        let now = Instant::now();
        let result = self.jumprefs.lookup(symbol);
        trace!(
            duration_us = now.elapsed().as_micros() as u64,
            "jumpref_lookup: {}", symbol
        );
        result
    }

    async fn pp_expansions(&self) -> Result<Arc<PpExpansions>> {
        Ok(self
            .pp_expansions
            .get_or_init(|| {
                let path = format!("{}/pp-expansions.json", self.config_paths.index_path);
                Arc::new(
                    std::fs::read(&path)
                        .ok()
                        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                        .unwrap_or_default(),
                )
            })
            .clone())
    }

    async fn search_files(
        &self,
        pathre: &str,
        also_pathre: &str,
        not_pathre: &str,
        include_dirs: bool,
        limit: usize,
    ) -> Result<FileMatches> {
        self.file_lookup_map()
            .search_files(pathre, also_pathre, not_pathre, include_dirs, limit)
    }

    async fn search_identifiers(
        &self,
        needle: &str,
        exact_match: bool,
        ignore_case: bool,
        match_limit: usize,
    ) -> Result<Vec<(Ustr, Ustr)>> {
        if let Some(ident_map) = &self.ident_map {
            let now = Instant::now();
            let mut results = vec![];
            for ir in ident_map.lookup(needle, exact_match, ignore_case, match_limit) {
                results.push((ir.symbol, ir.id));
            }
            trace!(
                duration_us = now.elapsed().as_micros() as u64,
                result_count = results.len(),
                "search_identifiers: {}",
                needle
            );
            Ok(results)
        } else {
            Ok(vec![])
        }
    }

    async fn search_text(
        &self,
        pattern: &str,
        fold_case: bool,
        path: &str,
        not_path: &str,
        limit: usize,
    ) -> Result<TextMatches> {
        let now = Instant::now();

        let endpoint = format!("http://localhost:{}", self.config_paths.codesearch_port);
        trace!("search_text: connecting to {}", endpoint);

        let mut client = CodeSearchClient::connect(endpoint).await?;

        // Before multiple paths were allowed, an empty path constraint allowed
        // us to skip the match; now if we pass an empty path in a vec, that
        // will fail to match, so we want to pass an empty vec.
        let use_path = if path.is_empty() {
            vec![]
        } else {
            vec![path.into()]
        };

        let query = tonic::Request::new(Query {
            line: pattern.into(),
            file: use_path,
            repo: "".into(),
            tags: "".into(),
            fold_case,
            not_file: if not_path.is_empty() {
                vec![]
            } else {
                vec![not_path.into()]
            },
            not_repo: "".into(),
            not_tags: "".into(),
            // 0 falls back to the default, I believe.
            max_matches: limit as i32,
            filename_only: false,
            // 0 should pick the default of 0.
            context_lines: 0,
        });

        trace!("search_text: connected, issuing query: {}", pattern);
        let response = match client.search(query).await {
            Ok(response) => response.into_inner(),
            // (What codesearch says of a pattern it won't run, too wide or
            // too big; see `cmd_search_text::MAX_PATTERN_WIDTH`.)
            Err(status)
                if status.code() == tonic::Code::InvalidArgument
                    && status.message() == "Parse error" =>
            {
                return Err(ServerError::StickyProblem(ErrorDetails {
                    layer: ErrorLayer::BadInput,
                    message: format!(
                        "The text search can't run this regular expression: it can match more than {} characters, or it's too complex.",
                        crate::cmd_pipeline::cmd_search_text::MAX_PATTERN_WIDTH
                    ),
                }));
            }
            // (Another pattern it rejects, ex: with syntax its RE2's POSIX
            // syntax doesn't have, like `(?:`.)
            Err(status) if status.code() == tonic::Code::InvalidArgument => {
                return Err(ServerError::StickyProblem(ErrorDetails {
                    layer: ErrorLayer::BadInput,
                    message: format!(
                        "The text search rejected the regular expression {:?}: {}",
                        pattern,
                        status.message()
                    ),
                }));
            }
            Err(status) => return Err(status.into()),
        };

        trace!(
            duration_us = now.elapsed().as_micros() as u64,
            result_count = response.results.len(),
            "search_text: query completed: {}",
            pattern
        );

        let mut by_file: BTreeMap<String, TextMatchesByFile> = BTreeMap::new();
        for result in response.results {
            let left = result.bounds.as_ref().map_or(0, |b| b.left);
            let right = result.bounds.as_ref().map_or(0, |b| b.right);
            by_file
                .entry(result.path.to_string())
                .or_insert_with(|| {
                    let path = ustr(&result.path);
                    let path_kind = self
                        .file_lookup_map()
                        .lookup_file_from_ustr(&path)
                        .map_or_else(|| ustr(""), |fi| fi.path_kind);
                    TextMatchesByFile {
                        file: path,
                        path_kind,
                        matches: vec![],
                    }
                })
                .matches
                .push(TextMatchInFile {
                    line_num: result.line_number as u32,
                    bounds: TextBounds {
                        start: left,
                        end_exclusive: right,
                    },
                    line_str: result.line,
                    hits: vec![],
                    more_lines: vec![],
                });
        }

        let exit_reason = response
            .stats
            .as_ref()
            .map(|stats| stats.exit_reason())
            .unwrap_or_default();
        Ok(TextMatches {
            by_file: by_file.into_values().collect(),
            limit_hit: exit_reason == search_stats::ExitReason::MatchLimit,
            timed_out: exit_reason == search_stats::ExitReason::Timeout,
            pattern: None,
        })
    }

    fn try_overlay(&self, head: &str) -> Option<Box<dyn AbstractServer + Send + Sync>> {
        let delta = TryDelta::open(&self.config_paths.index_path, head)?;
        Some(Box::new(TryOverlay::new(
            self.clonify(),
            Arc::new(delta),
            self.config_paths.git_path.clone(),
            self.jumprefs.clone(),
        )))
    }

    async fn perform_query(&self, _q: &str) -> Result<Value> {
        // TODO: For this to work, we want to be able to directly invoke the
        // underpinnings of the web server, which entails porting router.py into
        // web-server.rs, an act which may involve building it on some of this
        // infrastructure...
        Err(ServerError::Unsupported)
    }
}

/// The most threads reading the lines of rendered files for a query (see
/// `fetch_html_lines`).
const MAX_HTML_LINES_THREADS: usize = 8;

/// The most matching lines a timeline's text search of the tip for its tokens
/// may have (more, and it's anchored at the tip only for the files it
/// changes; see `history_grep`).
const MAX_TIP_FILES_MATCHES: usize = 100_000;

/// The rows of lines of the rendered files at paths (see
/// `chunked_gzip::read_rows`), by path and line, several files at a time,
/// since big queries' results are in many files (ex: 1477 for "nsIPrincipal"
/// on firefox).
fn read_rows_of_files(
    files: Vec<(Ustr, String, BTreeSet<u32>)>,
) -> Result<UstrMap<HashMap<u32, Row>>> {
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(MAX_HTML_LINES_THREADS)
        .min(files.len())
        .max(1);
    let next = AtomicUsize::new(0);
    let results = Mutex::new(Vec::with_capacity(files.len()));
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                while let Some((path, gz_path, lines)) =
                    files.get(next.fetch_add(1, Ordering::Relaxed))
                {
                    let rows = chunked_gzip::read_rows(Path::new(gz_path), lines);
                    results.lock().unwrap().push((*path, rows));
                }
            });
        }
    });
    let mut rows = UstrMap::default();
    for (path, file_rows) in results.into_inner().unwrap() {
        rows.insert(path, file_rows?);
    }
    Ok(rows)
}

fn fab_server(
    tree_config: TreeConfig,
    tree_name: &str,
    config_file: &str,
    config_repo_path: &str,
    tree_index_paths: &BTreeMap<String, String>,
    per_file_info_toml: Option<String>,
) -> Result<Box<dyn AbstractServer + Send + Sync>> {
    let per_file_info =
        per_file_info_toml.and_then(|toml| toml::from_str::<RepoIngestionConfig>(&toml).ok());
    let expanded_subsystems = per_file_info
        .as_ref()
        .map_or_else(Vec::new, |config| config.facets.expanded_subsystems.clone());
    let path_kind_configs: Arc<BTreeMap<Ustr, PathKindConfig>> = Arc::new(
        per_file_info
            .map(|config| config.pathkind)
            .unwrap_or_default(),
    );
    let path_kinds = {
        let mut kinds: Vec<_> = path_kind_configs.iter().collect();
        kinds.sort_by_key(|(_, kind)| kind.sort_order);
        kinds
            .into_iter()
            .map(|(key, kind)| (*key, kind.name))
            .collect()
    };
    let ident_path = format!("{}/identifiers", tree_config.paths.index_path);
    let ident_map = IdentMap::new(&ident_path);

    let crossref_path = format!("{}/crossref", tree_config.paths.index_path);
    let crossref_extra_path = format!("{}/crossref-extra", tree_config.paths.index_path);

    let crossref_lookup_map = BisectableMmap::new(&crossref_path, &crossref_extra_path);

    let jumprefs = TreeJumprefs::open(&tree_config.paths, tree_index_paths);
    let linked_crossrefs = tree_config
        .paths
        .linked_trees
        .iter()
        .filter_map(|(prefix, tree)| {
            let index_path = tree_index_paths.get(tree)?;
            // (A linked tree which isn't indexed (yet) has no data.)
            let (inline, extra) = (
                format!("{}/crossref", index_path),
                format!("{}/crossref-extra", index_path),
            );
            if !Path::new(&inline).exists() || !Path::new(&extra).exists() {
                return None;
            }
            let crossref = BisectableMmap::new(&inline, &extra)?;
            Some((prefix.clone(), ustr(tree), index_path.clone(), crossref))
        })
        .collect();

    // (Only trees with histories have these, and `BisectableMmap::new` expects
    // them.)
    let file_recency_path = format!("{}/file-recency", tree_config.paths.index_path);
    let file_recency_extra_path = format!("{}/file-recency-extra", tree_config.paths.index_path);
    let file_recency_lookup_map =
        if Path::new(&file_recency_path).exists() && Path::new(&file_recency_extra_path).exists() {
            BisectableMmap::new(&file_recency_path, &file_recency_extra_path)
        } else {
            None
        };

    let file_lookup_path = format!(
        "{}/concise-per-file-info.json",
        tree_config.paths.index_path
    );

    let head_info = match tree_config.get_git() {
        Ok(git) => match git.repo.head() {
            Ok(r) => match r.target() {
                Some(rev) => {
                    let commit = git.repo.find_commit(rev).unwrap();
                    let header = blame::commit_header(&commit).unwrap();
                    let date = git_time_to_chrono(commit.time());
                    Some(CommitInfo {
                        rev: rev.to_string(),
                        header,
                        summary: commit
                            .summary()
                            .ok()
                            .flatten()
                            .unwrap_or_default()
                            .to_string(),
                        date,
                    })
                }
                None => None,
            },
            Err(_) => None,
        },
        Err(_) => None,
    };

    let analysis_normalized = Path::new(&tree_config.paths.index_path)
        .join("analysis-normalized")
        .is_file();
    Ok(Box::new(LocalIndex {
        // We don't need the blame and hg maps (yet)
        config_paths: tree_config.paths,
        tree_index_paths: tree_index_paths.clone(),
        config_repo_path: config_repo_path.to_string(),
        config_file: config_file.to_string(),
        tree_name: tree_name.to_string(),
        ident_map,
        crossref_lookup_map,
        linked_crossrefs,
        jumprefs,
        file_recency_lookup_map,
        file_lookup_map: Arc::new(OnceLock::new()),
        token_names: Arc::new(OnceLock::new()),
        pp_expansions: Arc::new(OnceLock::new()),
        js_environment_paths: Arc::new(OnceLock::new()),
        file_lookup_path,
        path_kinds,
        path_kind_configs,
        expanded_subsystems,
        head_info,
        analysis_normalized,
    }))
}

pub fn make_local_server(
    config_path: &str,
    tree_name: &str,
) -> Result<Box<dyn AbstractServer + Send + Sync>> {
    let mut config = load(config_path, false, Some(tree_name), None, None);
    let tree_config = match config.trees.remove(tree_name) {
        Some(t) => t,
        None => {
            return Err(ServerError::StickyProblem(ErrorDetails {
                layer: ErrorLayer::BadInput,
                message: format!("bad tree name: {}", &tree_name),
            }));
        }
    };

    let per_file_info_toml = config
        .read_tree_config_file_with_default("per-file-info.toml")
        .ok();
    fab_server(
        tree_config,
        tree_name,
        &config.config_file,
        &config.config_repo_path,
        &config.tree_index_paths,
        per_file_info_toml,
    )
}

pub fn make_all_local_servers(
    config_path: &str,
) -> Result<BTreeMap<String, Box<dyn AbstractServer + Send + Sync>>> {
    let config = load(config_path, false, None, None, None);
    // (The config repo's, so the same for every tree.)
    let per_file_info_toml = config
        .read_tree_config_file_with_default("per-file-info.toml")
        .ok();
    let mut servers = BTreeMap::new();
    for (tree_name, tree_config) in config.trees {
        let server = fab_server(
            tree_config,
            &tree_name,
            &config.config_file,
            &config.config_repo_path,
            &config.tree_index_paths,
            per_file_info_toml.clone(),
        )?;
        servers.insert(tree_name, server);
    }
    Ok(servers)
}
