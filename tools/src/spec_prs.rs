//! A tree of specs' summaries of its spec repositories' open pull requests
//! (`/{tree}/spec-prs`, and a spec repository's at `/{tree}/spec-prs/{spec}`;
//! see `format::format_spec_prs`): their metadata (titles, authors, review
//! decisions, drafts, labels), and what each changes relative to the spec's
//! trunk (files, hunks, sections), for knowing which pull requests there are
//! and what they touch, and filtering them (ex: only approved ones, or those
//! authored by people who can review), without importing them (see
//! `try_import`, which their pages link to).  Not a history: only the pull
//! requests' current heads.
//!
//! The summaries are written to `HISTORY_ROOT/spec-prs/{spec}.json` by the
//! tree's `sync-spec-prs` hook (in its config repo directory, like
//! `import-try`; it runs mozsearch's scripts/spec-prs/sync.py, see its
//! README.md), which the web server runs when asked (a POST to
//! `/{tree}/spec-prs/sync`, for all of the configured repositories, or with
//! `?spec=`, one), one sync at a time, at most once every `MIN_INTERVAL` for
//! the same repositories, with its output in `HISTORY_ROOT/spec-prs/sync.log`.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs;
use std::ops::{Range, RangeInclusive};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::cmd_pipeline::facets::{FacetValueView, FacetView};
use crate::file_format::config::Config;

/// How long a sync can take before it's killed.
pub const TIME_LIMIT: Duration = Duration::from_secs(30 * 60);
/// How long after a sync of the same repositories another can be asked for.
pub const MIN_INTERVAL: Duration = Duration::from_secs(2 * 60);
/// How many syncs can wait (of different repositories, or trees).
const MAX_QUEUED: usize = 8;

/// The syncs of the server, which `run` performs.
pub static SYNCS: LazyLock<SpecPrSyncs> = LazyLock::new(SpecPrSyncs::default);

/// The hook which syncs a tree's pull request summaries, if it can.
pub fn hook(cfg: &Config, tree_name: &str) -> Option<PathBuf> {
    let tree_config = cfg.trees.get(tree_name)?;
    tree_config.paths.history_path.as_ref()?;
    let hook = Path::new(&cfg.config_repo_path)
        .join(tree_name)
        .join("sync-spec-prs");
    let executable = {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(&hook)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    };
    executable.then_some(hook)
}

/// Where a tree's summaries are, if it has a history.
fn summaries_dir(cfg: &Config, tree_name: &str) -> Option<PathBuf> {
    let history = cfg.trees.get(tree_name)?.paths.history_path.as_ref()?;
    Some(Path::new(history).join("spec-prs"))
}

/// A spec repository's summary, as sync.py writes it.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RepoSummary {
    /// Its directory in the forest.
    pub spec: String,
    /// Its GitHub repository (OWNER/NAME), or its directory.
    pub repo: String,
    pub url: String,
    /// When the summary was written, and the metadata's snapshot taken.
    pub synced: String,
    #[serde(default)]
    pub snapshot: Option<String>,
    pub trunk: String,
    pub prs: Vec<PrSummary>,
}

/// An open pull request's summary.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PrSummary {
    pub number: u32,
    pub title: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    /// The author's association with the repository, as GitHub says it (ex:
    /// "MEMBER", "CONTRIBUTOR").
    #[serde(default)]
    pub association: Option<String>,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub labels: Vec<String>,
    /// Its review decision ("APPROVED", "CHANGES_REQUESTED",
    /// "REVIEW_REQUIRED"), if known.
    #[serde(default)]
    pub review: Option<String>,
    #[serde(default)]
    pub head: Option<String>,
    #[serde(default)]
    pub updated: Option<String>,
    #[serde(default)]
    pub files: Vec<FileSummary>,
    /// The specs whose directories it changes (for repositories of several).
    #[serde(default)]
    pub specs: Vec<String>,
    /// Why it has no summary of its changes, if it doesn't.
    #[serde(default)]
    pub error: Option<String>,
    /// Its commits since its merge base with the trunk, oldest first, unless
    /// it has too many (see sync.py's `commits`), for finding the pull
    /// requests which have others' commits (see `containments`).
    #[serde(default)]
    pub commits: Option<Vec<PrCommit>>,
}

/// One of a pull request's commits (see `PrSummary::commits`): its hash, its
/// patch id (none for a merge), which its versions with the same changes
/// have too (ex: rebased), the hashes of its message (whitespace collapsed),
/// which its versions with other changes may have too (ex: amended), and of
/// its author's email, and its subject.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct PrCommit {
    pub sha: String,
    #[serde(default)]
    pub patch_id: Option<String>,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub subject: String,
}

/// How a pull request's commits are another's (see `Containment`), from the
/// most to the least certain.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ContainedHow {
    /// The commits themselves.
    Commits,
    /// Versions of them with the same changes (patch ids), ex: rebased.
    Changes,
    /// Versions of them by the same author with the same messages, ex: an
    /// earlier version of the other's, amended since.
    Messages,
}

/// That a pull request's first commits are another's (ex: its branch is
/// stacked on the other's), whose changes it leaves out of its own (see
/// `format::spec_pr_blocks_json`'s `base`): the other pull request, how many
/// of its commits (its first) they are, of how many, the last of them (its
/// own commit, after which its own changes are), and how they're the
/// other's (the least certain of them).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Containment {
    pub number: u32,
    pub matched: usize,
    pub of: usize,
    /// How many commits it has.
    pub own: usize,
    pub base: String,
    pub how: ContainedHow,
}

/// How a commit is another's, if it is (see `ContainedHow`): the same
/// commit, the same changes, or the same message by the same author.
fn same_commit(theirs: &PrCommit, ours: &PrCommit) -> Option<ContainedHow> {
    if theirs.sha == ours.sha {
        Some(ContainedHow::Commits)
    } else if theirs.patch_id.is_some() && theirs.patch_id == ours.patch_id {
        Some(ContainedHow::Changes)
    } else if !theirs.message.is_empty()
        && theirs.message == ours.message
        && !theirs.author.is_empty()
        && theirs.author == ours.author
    {
        Some(ContainedHow::Messages)
    } else {
        None
    }
}

/// The pull requests whose first commits are another's (see `Containment`),
/// by number: those whose commits start with all of another's and have more
/// (ex: stacked on it), and of two which start with the same commits and
/// both have more, or have no others, the newer (by number), so that their
/// changes are one's.  Of the others whose commits a pull request starts
/// with, the one with the most of them (ex: the nearest of a stack's), then
/// with all of its, then the most certainly, then the older.  (Pull requests
/// with too many commits for their summaries have none of this.)
pub fn containments(prs: &[PrSummary]) -> BTreeMap<u32, Containment> {
    let lists: Vec<(u32, &[PrCommit])> = prs
        .iter()
        .filter_map(|pr| {
            let commits = pr.commits.as_deref()?;
            (!commits.is_empty()).then_some((pr.number, commits))
        })
        .collect();
    let mut found = BTreeMap::new();
    for &(number, commits) in &lists {
        let mut best: Option<Containment> = None;
        for &(other, other_commits) in &lists {
            if other == number {
                continue;
            }
            let mut matched = 0;
            let mut how = ContainedHow::Commits;
            for (theirs, ours) in other_commits.iter().zip(commits) {
                let Some(this) = same_commit(theirs, ours) else {
                    break;
                };
                how = how.max(this);
                matched += 1;
            }
            if matched == 0 {
                continue;
            }
            let contains = if matched == other_commits.len() && matched < commits.len() {
                true
            } else if matched == commits.len() && matched < other_commits.len() {
                false
            } else {
                number > other
            };
            if !contains {
                continue;
            }
            let candidate = Containment {
                number: other,
                matched,
                of: other_commits.len(),
                own: commits.len(),
                base: commits[matched - 1].sha.clone(),
                how,
            };
            let rank = |c: &Containment| {
                (
                    c.matched,
                    c.matched == c.of,
                    std::cmp::Reverse(c.how),
                    std::cmp::Reverse(c.number),
                )
            };
            if best
                .as_ref()
                .is_none_or(|best| rank(&candidate) > rank(best))
            {
                best = Some(candidate);
            }
        }
        if let Some(best) = best {
            found.insert(number, best);
        }
    }
    found
}

/// What a pull request changes in a file: lines added and removed, its hunks
/// (`[base start, base lines, head start, head lines]`, in the merge base's
/// and the head's versions), and the sections they're in (in the merge
/// base's version).
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct FileSummary {
    pub path: String,
    /// The spec whose source it is, if it's one's (whose rendering its
    /// sections' ids are anchors of).
    #[serde(default)]
    pub spec: Option<String>,
    pub added: u32,
    pub removed: u32,
    #[serde(default)]
    pub hunks: Vec<[u32; 4]>,
    #[serde(default)]
    pub sections: Vec<SectionRef>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SectionRef {
    pub line: u32,
    pub id: Option<String>,
    pub title: String,
}

/// Whether `spec` could be a spec repository's directory in the forest (ex:
/// "dom", "csswg-drafts").
pub fn valid_spec(spec: &str) -> bool {
    !spec.is_empty()
        && !spec.starts_with('.')
        && spec
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// A spec repository's summary, if it has one.
pub fn repo_summary(cfg: &Config, tree_name: &str, spec: &str) -> Option<RepoSummary> {
    if !valid_spec(spec) {
        return None;
    }
    let text =
        fs::read_to_string(summaries_dir(cfg, tree_name)?.join(format!("{}.json", spec))).ok()?;
    serde_json::from_str(&text).ok()
}

/// A spec repository's open pull request's import into the tree (see
/// `try_import`), for its summaries' page: its `number`, its import's
/// `status`, and whether it's imported at its head (the summary's; spec pull
/// requests are imported again for their newer commits).
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct PrImport {
    pub number: u32,
    pub status: crate::try_import::ImportStatus,
    pub current: bool,
}

impl PrImport {
    /// Whether it needs importing: it isn't imported at its head, and it isn't
    /// waiting or running, nor did it fail less than `RETRY_AFTER` ago.
    pub fn needed(&self) -> bool {
        use crate::try_import::ImportStatus;
        match &self.status {
            ImportStatus::NotImported | ImportStatus::Failed { retry: true, .. } => true,
            ImportStatus::Imported { .. } => !self.current,
            _ => false,
        }
    }
}

/// The imports of a spec repository's open pull requests with heads (see
/// `PrImport`), in its summary's order.
pub fn pr_imports(cfg: &Config, tree_name: &str, spec: &str) -> Vec<PrImport> {
    let Some(summary) = repo_summary(cfg, tree_name, spec) else {
        return vec![];
    };
    let repo = cfg
        .trees
        .get(tree_name)
        .and_then(|tree| tree.git.as_ref())
        .map(|git| &git.repo);
    summary
        .prs
        .iter()
        .filter_map(|pr| {
            let head = pr.head.as_deref()?;
            let rev = format!("{}/{}", spec, pr.number);
            let status = crate::try_import::IMPORTS.status(cfg, tree_name, &rev);
            // (The import's upstream head, from its forest commit's trailer.)
            let current = matches!(status, crate::try_import::ImportStatus::Imported { .. })
                && repo
                    .and_then(|repo| {
                        let commit = repo
                            .find_reference(&format!("refs/try/{}", rev))
                            .ok()?
                            .peel_to_commit()
                            .ok()?;
                        let message = commit.message().ok()?;
                        crate::spec_forest::parse_upstream_trailer(message)
                            .map(|(_, oid)| oid.to_string() == head)
                    })
                    .unwrap_or(false);
            Some(PrImport {
                number: pr.number,
                status,
                current,
            })
        })
        .collect()
}

/// Ask for the imports of a spec repository's open pull requests which need
/// them (see `PrImport::needed`), or of those of `numbers` which do (ex: those
/// its summaries' page shows, filtered), all of them or none (see
/// `try_import::TryImports::request_all`); how many it asked for.
pub fn request_pr_imports(
    cfg: &Config,
    tree_name: &str,
    spec: &str,
    numbers: Option<&[u32]>,
) -> Result<usize, &'static str> {
    let revs: Vec<String> = pr_imports(cfg, tree_name, spec)
        .iter()
        .filter(|import| import.needed())
        .filter(|import| numbers.is_none_or(|numbers| numbers.contains(&import.number)))
        .map(|import| format!("{}/{}", spec, import.number))
        .collect();
    if revs.is_empty() {
        return Ok(0);
    }
    crate::try_import::IMPORTS.request_all(cfg, tree_name, &revs)
}

/// Pull requests' numbers separated by commas (ex: "4,5"), if `numbers` is
/// given, or None if they aren't numbers.
pub fn parse_numbers(numbers: Option<&str>) -> Option<Option<Vec<u32>>> {
    match numbers {
        None => Some(None),
        Some(numbers) => numbers
            .split(',')
            .filter(|number| !number.is_empty())
            .map(|number| number.parse().ok())
            .collect::<Option<Vec<u32>>>()
            .map(Some),
    }
}

/// Where a new index's web server finds the spec pull requests the previous
/// index's had imported, which the indexer asked it for (see
/// infrastructure/aws/carry-over-imports.py), as JSON (`{"pushes": [...]}`,
/// `SPEC/NUMBER`s), to import them again (see `start`).
fn restore_path(cfg: &Config, tree_name: &str) -> Option<PathBuf> {
    let history = cfg.trees.get(tree_name)?.paths.history_path.as_ref()?;
    Some(Path::new(history).join("try-imports").join("restore.json"))
}

#[derive(Deserialize)]
struct RestoreList {
    pushes: Vec<String>,
}

/// How long `start` waits for the summaries' sync, to restore imports.
const RESTORE_SYNC_LIMIT: Duration = Duration::from_secs(2 * 60 * 60);

/// What a web server does for a tree once it starts, if the tree syncs pull
/// request summaries (see `hook`): syncs them if it has none, as a new
/// index's web server doesn't (the indexer carries over neither them nor the
/// imports from the previous index's web server; a server restarting with
/// them doesn't sync again); and then imports again the spec pull requests
/// which the previous index's web server had imported, if the indexer
/// carried them over (see `restore_path`), those still open, at their heads:
/// those of the summaries' open pull requests (or all of a spec repository's,
/// if it has no summary, ex: its sync failed).  Restoring is done once: the
/// list is renamed to restored.json once they're asked for.  (It waits for
/// the sync, on its own thread.)
pub fn start(cfg: &Config, tree_name: &str) {
    if hook(cfg, tree_name).is_none() {
        return;
    }
    let syncing =
        repo_summaries(cfg, tree_name).is_empty() && SYNCS.request(cfg, tree_name, None).is_ok();
    if syncing {
        eprintln!(
            "{}: syncing its pull requests' summaries, which it has none of",
            tree_name
        );
    }
    let Some(path) = restore_path(cfg, tree_name) else {
        return;
    };
    let Ok(text) = fs::read_to_string(&path) else {
        return;
    };
    let pushes = match serde_json::from_str::<RestoreList>(&text) {
        Ok(list) => list.pushes,
        Err(err) => {
            eprintln!(
                "{}: {} isn't a list of pushes: {}",
                tree_name,
                path.display(),
                err
            );
            vec![]
        }
    };
    if !pushes.is_empty() && syncing {
        let started = Instant::now();
        while started.elapsed() < RESTORE_SYNC_LIMIT {
            std::thread::sleep(Duration::from_secs(10));
            if matches!(
                SYNCS.status(cfg, tree_name, None),
                SyncStatus::Idle { .. } | SyncStatus::Unavailable
            ) {
                break;
            }
        }
    }
    let revs = restorable(pushes, &repo_summaries(cfg, tree_name));
    let queued = crate::try_import::IMPORTS.restore(cfg, tree_name, &revs);
    eprintln!(
        "{}: importing again {} of the previous index's imported spec pull requests ({} still open)",
        tree_name,
        queued,
        revs.len()
    );
    let _ = fs::rename(&path, path.with_file_name("restored.json"));
}

/// Which of the spec pull requests `pushes` (`SPEC/NUMBER`) to import again
/// (see `start`): those open as the `summaries` say, or all of a
/// spec repository's if it has no summary.
fn restorable(pushes: Vec<String>, summaries: &[RepoSummary]) -> Vec<String> {
    let open: BTreeSet<String> = summaries
        .iter()
        .flat_map(|summary| {
            summary
                .prs
                .iter()
                .map(|pr| format!("{}/{}", summary.spec, pr.number))
        })
        .collect();
    let synced: BTreeSet<&str> = summaries
        .iter()
        .map(|summary| summary.spec.as_str())
        .collect();
    pushes
        .into_iter()
        .filter(|push| {
            let spec = push.split('/').next().unwrap_or_default();
            !synced.contains(spec) || open.contains(push)
        })
        .collect()
}

/// The tree's spec repositories' summaries, by their directories.
pub fn repo_summaries(cfg: &Config, tree_name: &str) -> Vec<RepoSummary> {
    let Some(dir) = summaries_dir(cfg, tree_name) else {
        return vec![];
    };
    let mut summaries: Vec<RepoSummary> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let spec = name.strip_suffix(".json")?;
            repo_summary(cfg, tree_name, spec)
        })
        .collect();
    summaries.sort_by(|a, b| a.spec.cmp(&b.spec));
    summaries
}

/// Whether a pull request's author can review the repository's pull requests,
/// as their association says (its owners, its organization's members, and its
/// collaborators).
pub fn can_review(association: Option<&str>) -> bool {
    matches!(association, Some("OWNER" | "MEMBER" | "COLLABORATOR"))
}

/// How the pages name a review decision.
pub fn review_name(review: Option<&str>) -> &'static str {
    match review {
        Some("APPROVED") => "Approved",
        Some("CHANGES_REQUESTED") => "Changes requested",
        Some("REVIEW_REQUIRED") => "Review required",
        _ => "No review decision",
    }
}

/// The "Updated" facet's values (see `pr_facets`): how long ago pull
/// requests were last updated (by GitHub's `updatedAt`, which their commits,
/// comments, reviews and labels update), as the "Last changed" facet's of
/// lines are named (see `file_format::recency::LAST_CHANGED`): each a key, a
/// name, a title, and the most days ago it's for.
const UPDATED: [(&str, &str, &str, i64); 6] = [
    ("week", "past week", "Updated under 1 week ago", 7),
    ("month", "past month", "Updated 1-4 weeks ago", 28),
    ("quarter", "past 3 months", "Updated 1-3 months ago", 91),
    ("year", "past year", "Updated 3-12 months ago", 365),
    ("years", "1-4 years", "Updated 1-4 years ago", 4 * 365),
    ("older", "4+ years", "Updated over 4 years ago", i64::MAX),
];

/// The "Updated" value of a pull request updated at `updated` (RFC 3339, ex:
/// "2026-10-29T12:00:00Z"), as of `now`: "unknown" if it doesn't say.
fn updated_value(updated: Option<&str>, now: chrono::DateTime<chrono::Utc>) -> &'static str {
    let Some(updated) = updated.and_then(|u| chrono::DateTime::parse_from_rfc3339(u).ok()) else {
        return "unknown";
    };
    let days = (now - updated.with_timezone(&chrono::Utc)).num_days();
    UPDATED
        .iter()
        .find(|(_, _, _, most)| days < *most)
        .map_or("older", |(key, _, _, _)| key)
}

/// A pull request's values of the facets of a repository's pull requests
/// (see `pr_facets`), by facet, as of `now` (for when it was updated).
pub fn pr_facet_values(
    pr: &PrSummary,
    now: chrono::DateTime<chrono::Utc>,
) -> BTreeMap<&'static str, Vec<String>> {
    let mut values = BTreeMap::new();
    values.insert(
        "review",
        vec![pr.review.clone().unwrap_or_else(|| "NONE".to_string())],
    );
    values.insert(
        "author",
        vec![
            if can_review(pr.association.as_deref()) {
                "reviewer"
            } else {
                "contributor"
            }
            .to_string(),
        ],
    );
    values.insert(
        "draft",
        vec![if pr.draft { "draft" } else { "ready" }.to_string()],
    );
    values.insert(
        "updated",
        vec![updated_value(pr.updated.as_deref(), now).to_string()],
    );
    values.insert("label", pr.labels.clone());
    values.insert("spec", pr.specs.clone());
    let sections: BTreeSet<String> = pr
        .files
        .iter()
        .flat_map(|file| file.sections.iter())
        .map(|section| section.title.clone())
        .collect();
    values.insert("section", sections.into_iter().collect());
    values
}

/// The facets of a repository's pull requests: their review decisions,
/// whether their authors can review, whether they're drafts, how long ago
/// they were updated (as of `now`; see `UPDATED`), their labels, the specs
/// they change (for repositories of several), and the sections they change
/// (see `pr_facet_values`).
pub fn pr_facets(prs: &[PrSummary], now: chrono::DateTime<chrono::Utc>) -> Vec<FacetView> {
    let mut counts: HashMap<&'static str, BTreeMap<String, u32>> = HashMap::new();
    for pr in prs {
        for (facet, values) in pr_facet_values(pr, now) {
            for value in values {
                *counts.entry(facet).or_default().entry(value).or_default() += 1;
            }
        }
    }
    let named = |facet: &str, value: &str| -> (String, String) {
        match (facet, value) {
            ("review", _) => (
                review_name(Some(value)).to_string(),
                "Its review decision, as GitHub says it".to_string(),
            ),
            ("author", "reviewer") => (
                "Can review".to_string(),
                "Authored by people who can review the repository's pull requests (its owners, members and collaborators)".to_string(),
            ),
            ("author", _) => (
                "Other contributors".to_string(),
                "Authored by other contributors".to_string(),
            ),
            ("updated", "unknown") => (
                "unknown".to_string(),
                "When it was last updated isn't known".to_string(),
            ),
            ("updated", _) => UPDATED
                .iter()
                .find(|(key, _, _, _)| *key == value)
                .map_or((value.to_string(), value.to_string()), |(_, name, title, _)| {
                    (name.to_string(), title.to_string())
                }),
            ("draft", "draft") => ("Drafts".to_string(), "Draft pull requests".to_string()),
            ("draft", _) => (
                "Ready for review".to_string(),
                "Pull requests which aren't drafts".to_string(),
            ),
            _ => (value.to_string(), value.to_string()),
        }
    };
    let order: &[(&'static str, &str)] = &[
        ("review", "Review"),
        ("author", "Author"),
        ("draft", "Draft"),
        ("updated", "Updated"),
        ("label", "Label"),
        ("spec", "Spec"),
        ("section", "Section"),
    ];
    let mut facets = vec![];
    for (key, label) in order {
        let Some(values) = counts.remove(key) else {
            continue;
        };
        // (A facet with one value filters nothing.)
        if values.len() < 2 {
            continue;
        }
        let mut views: Vec<FacetValueView> = values
            .into_iter()
            .map(|(value, count)| {
                let (name, title) = named(key, &value);
                FacetValueView {
                    value,
                    name,
                    title,
                    count,
                    ..Default::default()
                }
            })
            .collect();
        // (The update times newest first, the others biggest first.)
        let updated_order = |value: &str| {
            UPDATED
                .iter()
                .position(|(key, _, _, _)| *key == value)
                .unwrap_or(UPDATED.len())
        };
        match *key {
            "updated" => views.sort_by_key(|view| updated_order(&view.value)),
            _ => views.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.cmp(&b.name))),
        }
        facets.push(FacetView::new(key, label.to_string(), views));
    }
    facets
}

/// A change of a file by a pull request, from the diff of the file's trunk
/// version and its merged version (the trunk with the pull request's changes
/// merged; see `format::spec_pr_blocks_json`): the (0-based) lines it replaces
/// in the trunk's, and those replacing them in the merged version's (either
/// may be empty).
#[derive(Clone, Debug, PartialEq)]
pub struct LineHunk {
    pub trunk: Range<usize>,
    pub merged: Range<usize>,
}

/// The changes of the merged version of a file from its trunk version (see
/// `LineHunk`), as git diffs them.
pub fn line_hunks(trunk: &str, merged: &str) -> Vec<LineHunk> {
    let mut options = git2::DiffOptions::new();
    options.context_lines(0);
    let Ok(patch) = git2::Patch::from_buffers(
        trunk.as_bytes(),
        None,
        merged.as_bytes(),
        None,
        Some(&mut options),
    ) else {
        return vec![];
    };
    // (A hunk's start is 1-based, or for an empty side, the line before.)
    let range = |start: u32, lines: u32| match lines {
        0 => start as usize..start as usize,
        lines => start as usize - 1..(start + lines) as usize - 1,
    };
    (0..patch.num_hunks())
        .filter_map(|i| patch.hunk(i).ok())
        .map(|(hunk, _)| LineHunk {
            trunk: range(hunk.old_start(), hunk.old_lines()),
            merged: range(hunk.new_start(), hunk.new_lines()),
        })
        .collect()
}

/// A pull request's change of a rendered page (see `block_changes`).
#[derive(Clone, Debug, PartialEq)]
pub struct BlockChange {
    /// The trunk's (0-based) line beside whose block the change goes: the
    /// first it replaces, or the one it adds lines after.
    pub anchor: usize,
    /// The lines it replaces in the trunk's version, and those replacing
    /// them in the merged version's (see `LineHunk`).
    pub trunk: Range<usize>,
    pub merged: Range<usize>,
    /// The merged version's page's blocks with the lines replacing them (none
    /// if it only removes lines).
    pub blocks: Vec<usize>,
}

/// The changes of a merged version's rendered page from the trunk's: for each
/// of the file's changes (see `line_hunks`), the page's blocks with its merged
/// lines (`block_lines`, the merged version's blocks' lines; see
/// `rendered_docs::block_lines`), if any (else it changes nothing the page
/// shows, ex: a comment, or another page), or if it only removes lines and
/// they were where the page's lines are (`page_lines`), none; changes with
/// blocks in common are one.  Each goes beside the trunk's block with the
/// first line it replaces, or the line it adds lines after (at most the last
/// of the trunk's `trunk_lines`).
pub fn block_changes(
    hunks: &[LineHunk],
    block_lines: &[Option<RangeInclusive<usize>>],
    page_lines: &Range<usize>,
    trunk_lines: usize,
) -> Vec<BlockChange> {
    let mut changes: Vec<BlockChange> = vec![];
    for hunk in hunks {
        let blocks: Vec<usize> = block_lines
            .iter()
            .enumerate()
            .filter(|(_, lines)| {
                lines.as_ref().is_some_and(|lines| {
                    !hunk.merged.is_empty()
                        && *lines.start() < hunk.merged.end
                        && *lines.end() >= hunk.merged.start
                })
            })
            .map(|(i, _)| i)
            .collect();
        if hunk.merged.is_empty() {
            if !page_lines.contains(&hunk.merged.start) {
                continue;
            }
        } else if blocks.is_empty() {
            continue;
        }
        match changes.last_mut() {
            Some(last) if blocks.iter().any(|block| last.blocks.contains(block)) => {
                last.trunk.end = last.trunk.end.max(hunk.trunk.end);
                last.merged.end = last.merged.end.max(hunk.merged.end);
                for block in blocks {
                    if !last.blocks.contains(&block) {
                        last.blocks.push(block);
                    }
                }
            }
            _ => changes.push(BlockChange {
                anchor: anchor_line(&hunk.trunk, trunk_lines),
                trunk: hunk.trunk.clone(),
                merged: hunk.merged.clone(),
                blocks,
            }),
        }
    }
    changes
}

/// The trunk's (0-based) line beside whose block a change replacing its lines
/// `trunk` goes: the first it replaces, or if it only adds lines, the one it
/// adds them after (at most the last of the trunk's `trunk_lines`).
fn anchor_line(trunk: &Range<usize>, trunk_lines: usize) -> usize {
    match trunk.is_empty() {
        true => trunk.start.saturating_sub(1),
        false => trunk.start,
    }
    .min(trunk_lines.saturating_sub(1))
}

/// The most lines of each side of a `SourceChange`.
pub const SOURCE_CHANGE_LINES: usize = 40;

/// A pull request's change of a spec's source, for its rendered page's view
/// when it has no rendering of the pull request's version (see
/// `source_changes`).
#[derive(Clone, Debug, PartialEq)]
pub struct SourceChange {
    /// The trunk's line it goes beside, and the trunk's lines it replaces
    /// (see `BlockChange`).
    pub anchor: usize,
    pub trunk: Range<usize>,
    /// The lines it removes and adds (at most `SOURCE_CHANGE_LINES` of each),
    /// and how many more there are.
    pub removed: Vec<String>,
    pub added: Vec<String>,
    pub more_removed: usize,
    pub more_added: usize,
}

/// The changes of a file's source from `old` to `new` (see `line_hunks`), for
/// its trunk version's rendered page, whose lines (`trunk_lines` of them)
/// `old`'s lines are at as `trunk_of` maps them: either the trunk's own (ex:
/// the trunk with a pull request's changes merged, a Bikeshed spec's before
/// its import renders them), or its pull request's base's (when its changes
/// conflict with the trunk's; see `map_lines`).
pub fn source_changes(
    old: &str,
    new: &str,
    trunk_of: impl Fn(&Range<usize>) -> Range<usize>,
    trunk_lines: usize,
) -> Vec<SourceChange> {
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let some = |lines: &[&str], range: &Range<usize>| -> (Vec<String>, usize) {
        let lines = lines.get(range.clone()).unwrap_or_default();
        let shown = lines.len().min(SOURCE_CHANGE_LINES);
        (
            lines[..shown].iter().map(|line| line.to_string()).collect(),
            lines.len() - shown,
        )
    };
    line_hunks(old, new)
        .into_iter()
        .map(|hunk| {
            let trunk = trunk_of(&hunk.trunk);
            let (removed, more_removed) = some(&old_lines, &hunk.trunk);
            let (added, more_added) = some(&new_lines, &hunk.merged);
            SourceChange {
                anchor: anchor_line(&trunk, trunk_lines),
                trunk,
                removed,
                added,
                more_removed,
                more_added,
            }
        })
        .collect()
}

/// Where a file's (0-based) lines `lines` are in its later version, from the
/// changes between them (`hunks`, as `line_hunks` gives them, the earlier
/// version's lines as `trunk` and the later's as `merged`): the lines they
/// are, with those changes made to them, or for none, where they were, before
/// the lines it added there.
pub fn map_lines(hunks: &[LineHunk], lines: &Range<usize>) -> Range<usize> {
    // (A position between lines, as the start of lines or their end: lines
    // added there are before the start and after the end, and one in lines
    // it changed is the start or end of their change.)
    let map = |position: usize, end: bool| {
        let mut offset = 0isize;
        for hunk in hunks {
            if position < hunk.trunk.start
                || (position == hunk.trunk.start && (end || !hunk.trunk.is_empty()))
            {
                break;
            }
            if position < hunk.trunk.end {
                return if end {
                    hunk.merged.end
                } else {
                    hunk.merged.start
                };
            }
            offset = hunk.merged.end as isize - hunk.trunk.end as isize;
        }
        position.saturating_add_signed(offset)
    };
    let start = map(lines.start, lines.is_empty());
    start..map(lines.end, true).max(start)
}

/// What's become of a tree's syncs, for its pages and their polling.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum SyncStatus {
    /// The tree can't sync its pull requests' summaries.
    Unavailable,
    /// Not syncing, and the last sync's outcome, if any: how many seconds
    /// ago it finished, and its error, if it failed.
    Idle {
        finished: Option<u64>,
        error: Option<String>,
    },
    Queued {
        ahead: usize,
    },
    Running {
        seconds: u64,
        step: String,
    },
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Job {
    tree: String,
    spec: Option<String>,
}

#[derive(Default)]
struct State {
    queue: VecDeque<Job>,
    running: Option<(Job, Instant, String)>,
    /// The syncs' last outcomes, by tree and spec.
    finished: HashMap<Job, (Option<String>, Instant)>,
}

#[derive(Default)]
pub struct SpecPrSyncs {
    state: Mutex<State>,
    queued: Condvar,
}

impl SpecPrSyncs {
    /// The status of the tree's syncs (or of one spec repository's).
    pub fn status(&self, cfg: &Config, tree_name: &str, spec: Option<&str>) -> SyncStatus {
        if hook(cfg, tree_name).is_none() {
            return SyncStatus::Unavailable;
        }
        let job = Job {
            tree: tree_name.to_string(),
            spec: spec.map(str::to_string),
        };
        let state = self.state.lock().unwrap();
        if let Some((running, started, step)) = &state.running
            && running.tree == job.tree
        {
            return SyncStatus::Running {
                seconds: started.elapsed().as_secs(),
                step: step.clone(),
            };
        }
        if let Some(ahead) = state
            .queue
            .iter()
            .position(|queued| queued.tree == job.tree)
        {
            return SyncStatus::Queued {
                ahead: ahead + state.running.is_some() as usize,
            };
        }
        let last = state.finished.get(&job).or_else(|| {
            state.finished.get(&Job {
                spec: None,
                ..job.clone()
            })
        });
        SyncStatus::Idle {
            finished: last.map(|(_, at)| at.elapsed().as_secs()),
            error: last.and_then(|(error, _)| error.clone()),
        }
    }

    /// Ask for a sync of the tree's pull requests' summaries (or of one spec
    /// repository's), unless the same is waiting or running, or finished
    /// less than `MIN_INTERVAL` ago; and its status.
    pub fn request(
        &self,
        cfg: &Config,
        tree_name: &str,
        spec: Option<&str>,
    ) -> Result<SyncStatus, &'static str> {
        if hook(cfg, tree_name).is_none() {
            return Err("This tree can't sync its pull requests");
        }
        let job = Job {
            tree: tree_name.to_string(),
            spec: spec.map(str::to_string),
        };
        {
            let mut state = self.state.lock().unwrap();
            let busy = state.running.as_ref().is_some_and(|(j, _, _)| *j == job)
                || state.queue.contains(&job);
            let recent = state
                .finished
                .get(&job)
                .is_some_and(|(_, at)| at.elapsed() < MIN_INTERVAL);
            if !busy && !recent {
                if state.queue.len() >= MAX_QUEUED {
                    return Err("Too many syncs are waiting; try again later");
                }
                state.queue.push_back(job);
                self.queued.notify_one();
            }
        }
        Ok(self.status(cfg, tree_name, spec))
    }

    /// Perform the syncs as they're asked for, forever.
    pub fn run(&self, cfg: &Config) {
        loop {
            let job = {
                let mut state = self.state.lock().unwrap();
                let job = loop {
                    if let Some(job) = state.queue.pop_front() {
                        break job;
                    }
                    state = self.queued.wait(state).unwrap();
                };
                state.running = Some((job.clone(), Instant::now(), String::new()));
                job
            };
            let result = self.sync(cfg, &job);
            let mut state = self.state.lock().unwrap();
            state.running = None;
            if let Err(message) = &result {
                eprintln!("Syncing {}'s pull requests failed: {}", job.tree, message);
            }
            state.finished.insert(job, (result.err(), Instant::now()));
        }
    }

    fn sync(&self, cfg: &Config, job: &Job) -> Result<(), String> {
        let tree_config = cfg.trees.get(&job.tree).ok_or("No such tree")?;
        let hook = hook(cfg, &job.tree).ok_or("The tree can't sync its pull requests")?;
        let dir = summaries_dir(cfg, &job.tree).ok_or("The tree has no history")?;
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let envs: Vec<(&str, &str)> = vec![
            ("MOZSEARCH_PATH", &cfg.mozsearch_path),
            ("CONFIG_REPO", &cfg.config_repo_path),
            ("TREE_NAME", &job.tree),
            (
                "GIT_ROOT",
                tree_config.paths.git_path.as_deref().unwrap_or_default(),
            ),
            (
                "HISTORY_ROOT",
                tree_config
                    .paths
                    .history_path
                    .as_deref()
                    .unwrap_or_default(),
            ),
            ("INDEX_ROOT", &tree_config.paths.index_path),
        ];
        let args: Vec<&str> = job.spec.as_deref().into_iter().collect();
        crate::try_import::run_hook(
            &hook,
            &args,
            &envs,
            &dir.join("sync.log"),
            &|| TIME_LIMIT,
            false,
            &mut |step| {
                if let Some((_, _, running)) = &mut self.state.lock().unwrap().running {
                    *running = step;
                }
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abstract_server::{
        AbstractServer, CommitInfo, HtmlFileRoot, Result, SearchfoxIndexRoot, ServerError, TreeInfo,
    };
    use crate::file_format::crossref::CrossrefData;
    use crate::file_format::jumpref::JumprefData;
    use async_trait::async_trait;
    use serde_json::Value;

    /// A tree of specs with `gizmo`'s pull requests' summaries (see `pr`).
    #[derive(Clone)]
    struct Fake(SyncStatus);

    #[async_trait]
    impl AbstractServer for Fake {
        fn clonify(&self) -> Box<dyn AbstractServer + Send + Sync> {
            Box::new(self.clone())
        }
        fn tree_info(&self) -> Result<TreeInfo> {
            Ok(TreeInfo {
                name: "specs".to_string(),
            })
        }
        fn commit_info(&self) -> Result<Option<CommitInfo>> {
            Ok(None)
        }
        fn translate_path(&self, _root: SearchfoxIndexRoot, _path: &str) -> Result<String> {
            Err(ServerError::Unsupported)
        }
        async fn coverage_history(
            &self,
            _path: &str,
        ) -> Result<Option<Vec<crate::git_ops::RevisionCoverage>>> {
            Err(ServerError::Unsupported)
        }
        async fn fetch_raw_source(&self, _path: &str) -> Result<String> {
            Err(ServerError::Unsupported)
        }
        async fn fetch_formatted_lines(&self, _path: &str) -> Result<(Vec<String>, String)> {
            Err(ServerError::Unsupported)
        }
        async fn fetch_html(&self, _root: HtmlFileRoot, _path: &str) -> Result<String> {
            Err(ServerError::Unsupported)
        }
        async fn crossref_lookup(&self, _symbol: &str) -> Result<Option<CrossrefData>> {
            Ok(None)
        }
        async fn jumpref_lookup(&self, _symbol: &str) -> Result<Option<JumprefData>> {
            Ok(None)
        }
        async fn coverage_summary(
            &self,
            _path: &str,
        ) -> Result<Option<crate::file_format::code_coverage_report::NodeMetadata>> {
            Err(ServerError::Unsupported)
        }
        async fn fetch_raw_analysis<'a>(
            &self,
            _path: &str,
        ) -> Result<futures_core::stream::BoxStream<'a, Value>> {
            Err(ServerError::Unsupported)
        }
        async fn search_files(
            &self,
            _pathre: &str,
            _also_pathre: &str,
            _not_pathre: &str,
            _include_dirs: bool,
            _limit: usize,
        ) -> Result<crate::abstract_server::FileMatches> {
            Err(ServerError::Unsupported)
        }
        async fn search_identifiers(
            &self,
            _needle: &str,
            _exact: bool,
            _ignore_case: bool,
            _limit: usize,
        ) -> Result<Vec<(ustr::Ustr, ustr::Ustr)>> {
            Err(ServerError::Unsupported)
        }
        async fn search_text(
            &self,
            _pattern: &str,
            _fold_case: bool,
            _path: &str,
            _not_path: &str,
            _limit: usize,
        ) -> Result<crate::abstract_server::TextMatches> {
            Err(ServerError::Unsupported)
        }
        async fn perform_query(&self, _q: &str) -> Result<Value> {
            Err(ServerError::Unsupported)
        }
        async fn fetch_history_journal(
            &self,
            _kind: crate::hyperblame::journals::JournalKind,
            _target: &str,
            _source_rev: Option<&str>,
            _expand: bool,
        ) -> Result<Vec<Value>> {
            Err(ServerError::Unsupported)
        }
        async fn spec_prs(&self, spec: Option<&str>) -> Result<Vec<RepoSummary>> {
            if spec.is_some_and(|spec| spec != "gizmo") {
                return Ok(vec![]);
            }
            Ok(vec![RepoSummary {
                spec: "gizmo".to_string(),
                repo: "example/gizmo".to_string(),
                url: "https://github.com/example/gizmo".to_string(),
                synced: "2026-10-26T14:03:07Z".to_string(),
                snapshot: None,
                trunk: "0".repeat(40),
                prs: vec![
                    pr(2, Some("CHANGES_REQUESTED"), "CONTRIBUTOR", true),
                    pr(1, None, "MEMBER", false),
                ],
            }])
        }
        async fn spec_prs_sync_status(&self, _spec: Option<&str>) -> Result<SyncStatus> {
            Ok(self.0.clone())
        }
    }

    #[test]
    fn test_format_spec_prs() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        // (The repository's spec, whose source the pull requests change, and
        // another's, elsewhere.)
        let specs: crate::spec_analyze::SpecsConfig = toml::from_str(
            r#"
            [[spec]]
            name = "dom"
            path = "gizmo"
            source = "dom.bs"
            format = "bikeshed"
            [[spec]]
            name = "other"
            format = "bikeshed"
            "#,
        )
        .unwrap();
        let render_with = |status: SyncStatus, spec: Option<&str>, specs| {
            let mut writer = Vec::new();
            crate::format::format_spec_prs(&Fake(status), "specs", spec, specs, None, &mut writer)
                .map(|()| String::from_utf8(writer).unwrap())
        };
        let render =
            |status: SyncStatus, spec: Option<&str>| render_with(status, spec, Some(&specs));
        let idle = SyncStatus::Idle {
            finished: None,
            error: None,
        };
        let page = render(idle.clone(), Some("gizmo")).unwrap();
        // (Its breadcrumbs are the tree's, "Spec PRs" and the repository's
        // directory, its title too, and its GitHub name is in the page.)
        assert!(
            page.contains(r#"<span class="path-separator">/</span><a href="/specs/spec-prs">Spec PRs</a><span class="path-separator">/</span><a href="/specs/spec-prs/gizmo">gizmo</a></div>"#),
            "{}",
            page
        );
        assert!(
            page.contains("<title>gizmo - Spec PRs - mozsearch</title>"),
            "{}",
            page
        );
        assert!(
            page.contains(r#"<a class="spec-prs-github" href="https://github.com/example/gizmo">example/gizmo</a> on GitHub. Synced 2026-10-26 14:03 UTC."#),
            "{}",
            page
        );
        assert!(page.contains(r#"href="/specs/try/gizmo/2""#), "{}", page);
        assert!(
            page.contains(r#"href="/specs/rendered/dom/dom.bs#s1""#),
            "{}",
            page
        );
        // (Its spec's view with all of its pull requests' changes, and each's
        // with only its own, at the first section it changes.)
        assert!(
            page.contains(r#"<a class="spec-prs-rendered-link" href="/specs/rendered-prs/gizmo/dom.bs">Rendered spec with all of its pull requests</a>"#),
            "{}",
            page
        );
        assert!(
            page.contains(r#"href="/specs/rendered-prs/dom/dom.bs?prs=2#s0""#),
            "{}",
            page
        );
        // (Its facets are in the panel, before its pull requests.)
        let facets = page.find(r#"data-nouns="pull requests""#).unwrap();
        assert!(
            page.find(r#"id="panel-content""#).unwrap() < facets
                && facets < page.find(r#"class="facet-items spec-pr-list""#).unwrap(),
            "{}",
            page
        );
        // (Without the tree's specs, no views of them.)
        let page = render_with(idle.clone(), Some("gizmo"), None).unwrap();
        assert!(!page.contains("spec-prs-rendered"), "{}", page);
        let page = render(idle, None).unwrap();
        assert!(
            page.contains("<title>Spec PRs - mozsearch</title>"),
            "{}",
            page
        );
        // (The repositories' specs' directories, then their GitHub names.)
        assert!(
            page.contains(r#"<td><a class="spec-prs-repo-page" href="/specs/spec-prs/gizmo">gizmo</a></td><td><a class="spec-prs-repo-github" href="https://github.com/example/gizmo">example/gizmo</a></td>"#),
            "{}",
            page
        );
        let page = render(
            SyncStatus::Running {
                seconds: 3,
                step: "gizmo: fetching".to_string(),
            },
            None,
        )
        .unwrap();
        assert!(page.contains("Syncing (3s so far)"), "{}", page);
        let page = render(
            SyncStatus::Idle {
                finished: Some(5),
                error: Some("No snapshot".to_string()),
            },
            Some("gizmo"),
        )
        .unwrap();
        assert!(page.contains("The last sync failed"), "{}", page);
        assert!(render(SyncStatus::Unavailable, None).is_err());
        // (A spec repository without a summary yet.)
        let mut writer = Vec::new();
        crate::format::format_spec_prs(
            &Fake(SyncStatus::Idle {
                finished: None,
                error: None,
            }),
            "specs",
            Some("other"),
            None,
            None,
            &mut writer,
        )
        .unwrap();
        let page = String::from_utf8(writer).unwrap();
        assert!(page.contains("haven't been synced yet"), "{}", page);
    }

    /// A spec's pull request's page's links to its changed specs' views with
    /// just its changes (see `format::spec_pr_views`).
    #[test]
    fn test_spec_pr_views() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let server = Fake(SyncStatus::Idle {
            finished: None,
            error: None,
        });
        assert_eq!(
            crate::format::spec_pr_views(&server, "specs", "gizmo/2"),
            vec![serde_json::json!({
                "path": "dom/dom.bs",
                "url": "/specs/rendered-prs/dom/dom.bs?prs=2#s0",
            })]
        );
        // (Not of a pull request it doesn't have, nor an hg push.)
        assert!(crate::format::spec_pr_views(&server, "specs", "gizmo/3").is_empty());
        assert!(crate::format::spec_pr_views(&server, "specs", "0123456789ab").is_empty());
    }

    /// The view of a pull request's changes of a spec is at the first
    /// section they change which has an anchor (see
    /// `format::just_this_pr_url`).
    #[test]
    fn test_just_this_pr_url() {
        let mut file = pr(7, None, "MEMBER", false).files.remove(0);
        file.sections = vec![
            SectionRef { line: 40, id: Some("later".to_string()), title: "Later".to_string() },
            SectionRef { line: 3, id: None, title: "Untitled".to_string() },
            SectionRef { line: 12, id: Some("api-x".to_string()), title: "X".to_string() },
        ];
        assert_eq!(
            crate::format::just_this_pr_url("specs", &file, 7),
            "/specs/rendered-prs/dom/dom.bs?prs=7#api-x"
        );
        file.sections.retain(|section| section.id.is_none());
        assert_eq!(
            crate::format::just_this_pr_url("specs", &file, 7),
            "/specs/rendered-prs/dom/dom.bs?prs=7"
        );
    }

    fn pr(number: u32, review: Option<&str>, association: &str, draft: bool) -> PrSummary {
        PrSummary {
            number,
            title: format!("PR {}", number),
            url: None,
            author: Some("someone".to_string()),
            association: Some(association.to_string()),
            draft,
            labels: vec![],
            review: review.map(str::to_string),
            head: None,
            updated: None,
            files: vec![FileSummary {
                path: "dom/dom.bs".to_string(),
                spec: Some("dom".to_string()),
                added: 1,
                removed: 0,
                hunks: vec![[10, 0, 10, 1]],
                sections: vec![SectionRef {
                    line: 5,
                    id: Some(format!("s{}", number % 2)),
                    title: format!("Section {}", number % 2),
                }],
            }],
            specs: vec!["dom".to_string()],
            error: None,
            commits: None,
        }
    }

    /// A pull request with commits: `sha` (a patch id and message of `p`
    /// and `m` and the author `a`, or without them, `-`), its own unless
    /// they're another's.
    fn with_commits(number: u32, commits: &[(&str, &str, &str)]) -> PrSummary {
        let mut summary = pr(number, None, "MEMBER", false);
        summary.commits = Some(
            commits
                .iter()
                .map(|(sha, patch_id, message)| PrCommit {
                    sha: sha.to_string(),
                    patch_id: (*patch_id != "-").then(|| patch_id.to_string()),
                    message: message.to_string(),
                    author: "a".to_string(),
                    subject: String::new(),
                })
                .collect(),
        );
        summary
    }

    /// Pull requests whose commits start with others' (see `containments`):
    /// stacked on them (by their commits, their changes' versions, or their
    /// messages' earlier versions), the same commits, or sharing only their
    /// first ones.
    #[test]
    fn test_containments() {
        let found = |prs: &[PrSummary]| -> Vec<(u32, u32, usize, usize, String, ContainedHow)> {
            containments(prs)
                .into_iter()
                .map(|(number, c)| (number, c.number, c.matched, c.of, c.base, c.how))
                .collect()
        };
        use ContainedHow::*;
        // (Stacked: #11's commits are #10's and one more.)
        let a = with_commits(10, &[("a1", "p1", "m1"), ("a2", "p2", "m2")]);
        let b = with_commits(
            11,
            &[("a1", "p1", "m1"), ("a2", "p2", "m2"), ("b1", "q1", "n1")],
        );
        assert_eq!(
            found(&[a.clone(), b.clone()]),
            vec![(11, 10, 2, 2, "a2".to_string(), Commits)]
        );
        // (Even if the stacked one is the older.)
        let mut older = b.clone();
        older.number = 9;
        assert_eq!(
            found(&[a.clone(), older]),
            vec![(9, 10, 2, 2, "a2".to_string(), Commits)]
        );
        // (#10's commits rebased: the same changes.)
        let rebased = with_commits(
            11,
            &[("x1", "p1", "m1"), ("x2", "p2", "m2"), ("b1", "q1", "n1")],
        );
        assert_eq!(
            found(&[a.clone(), rebased]),
            vec![(11, 10, 2, 2, "x2".to_string(), Changes)]
        );
        // (An earlier version of #10's second commit, amended since: its
        // message, by the same author, but not by another.)
        let amended = with_commits(
            11,
            &[("a1", "p1", "m1"), ("y2", "p9", "m2"), ("b1", "q1", "n1")],
        );
        assert_eq!(
            found(&[a.clone(), amended.clone()]),
            vec![(11, 10, 2, 2, "y2".to_string(), Messages)]
        );
        let mut by_another = amended.clone();
        by_another.commits.as_mut().unwrap()[1].author = "b".to_string();
        assert_eq!(
            found(&[a.clone(), by_another]),
            vec![(11, 10, 1, 2, "a1".to_string(), Commits)]
        );
        // (The same commits: the newer has none of its own.)
        let same = with_commits(12, &[("a1", "p1", "m1"), ("a2", "p2", "m2")]);
        assert_eq!(
            found(&[a.clone(), same]),
            vec![(12, 10, 2, 2, "a2".to_string(), Commits)]
        );
        // (Only their first commits in common: the newer leaves them out.)
        let sibling = with_commits(13, &[("a1", "p1", "m1"), ("c2", "r2", "o2")]);
        assert_eq!(
            found(&[a.clone(), sibling]),
            vec![(13, 10, 1, 2, "a1".to_string(), Commits)]
        );
        // (A stack of three: each leaves out the one it's on, the nearest.)
        let top = with_commits(
            14,
            &[
                ("a1", "p1", "m1"),
                ("a2", "p2", "m2"),
                ("b1", "q1", "n1"),
                ("d1", "s1", "t1"),
            ],
        );
        assert_eq!(
            found(&[a.clone(), b.clone(), top]),
            vec![
                (11, 10, 2, 2, "a2".to_string(), Commits),
                (14, 11, 3, 3, "b1".to_string(), Commits),
            ]
        );
        // (Nothing in common, or no commits listed.)
        let other = with_commits(15, &[("e1", "u1", "v1")]);
        let mut unlisted = b.clone();
        unlisted.commits = None;
        assert_eq!(found(&[a.clone(), other, unlisted]), vec![]);
    }

    #[test]
    fn test_block_changes() {
        let trunk = "a\nb\nc\nd\ne\nf\n";
        // (Changes c, adds after e, removes f.)
        let merged = "a\nb\nC\nd\ne\nnew\nnewer\n";
        let hunks = line_hunks(trunk, merged);
        assert_eq!(
            hunks,
            [
                LineHunk {
                    trunk: 2..3,
                    merged: 2..3
                },
                LineHunk {
                    trunk: 5..6,
                    merged: 5..7
                },
            ]
        );
        let hunks = vec![
            LineHunk {
                trunk: 2..3,
                merged: 2..3,
            },
            // (Changes the same block as the first.)
            LineHunk {
                trunk: 3..3,
                merged: 4..5,
            },
            // (Only removes lines.)
            LineHunk {
                trunk: 6..8,
                merged: 7..7,
            },
            // (Adds lines no block has.)
            LineHunk {
                trunk: 9..9,
                merged: 8..9,
            },
        ];
        let blocks = vec![Some(0..=1), Some(2..=4), None, Some(5..=7)];
        let changes = block_changes(&hunks, &blocks, &(0..10), 10);
        assert_eq!(
            changes,
            [
                BlockChange {
                    anchor: 2,
                    trunk: 2..3,
                    merged: 2..5,
                    blocks: vec![1],
                },
                BlockChange {
                    anchor: 6,
                    trunk: 6..8,
                    merged: 7..7,
                    blocks: vec![],
                },
            ]
        );
        // (A removal of another page's lines.)
        assert_eq!(block_changes(&hunks[2..3], &blocks, &(0..5), 10), []);
        // (Lines added go after the line before them.)
        let added = [LineHunk {
            trunk: 5..5,
            merged: 5..7,
        }];
        assert_eq!(block_changes(&added, &blocks, &(0..10), 10)[0].anchor, 4);
    }

    #[test]
    fn test_source_changes() {
        let trunk = "a\nb\nc\nd\ne\nf\n";
        let merged = "a\nb\nC\nd\ne\nnew\nnewer\n";
        assert_eq!(
            source_changes(trunk, merged, |lines| lines.clone(), 6),
            [
                SourceChange {
                    anchor: 2,
                    trunk: 2..3,
                    removed: vec!["c".to_string()],
                    added: vec!["C".to_string()],
                    more_removed: 0,
                    more_added: 0,
                },
                SourceChange {
                    anchor: 5,
                    trunk: 5..6,
                    removed: vec!["f".to_string()],
                    added: vec!["new".to_string(), "newer".to_string()],
                    more_removed: 0,
                    more_added: 0,
                },
            ]
        );
        // (At most `SOURCE_CHANGE_LINES` of each side.)
        let many = "x\n".repeat(SOURCE_CHANGE_LINES + 5);
        let changes = source_changes("a\n", &many, |lines| lines.clone(), 1);
        assert_eq!(changes[0].added.len(), SOURCE_CHANGE_LINES);
        assert_eq!(changes[0].more_added, 5);
        assert_eq!(changes[0].more_removed, 0);
    }

    #[test]
    fn test_restorable() {
        let summary: RepoSummary = serde_json::from_value(serde_json::json!({
            "spec": "dom",
            "repo": "whatwg/dom",
            "url": "https://github.com/whatwg/dom",
            "synced": "2026-10-27T12:00:00Z",
            "trunk": "0123456789abcdef0123456789abcdef01234567",
            "prs": [{ "number": 2, "title": "Still open" }],
        }))
        .unwrap();
        let pushes = ["dom/1", "dom/2", "html/3"].map(String::from).to_vec();
        // (dom/1 isn't open anymore, and html has no summary.)
        assert_eq!(restorable(pushes, &[summary]), ["dom/2", "html/3"]);
    }

    #[test]
    fn test_parse_numbers() {
        assert_eq!(parse_numbers(None), Some(None));
        assert_eq!(parse_numbers(Some("4,5")), Some(Some(vec![4, 5])));
        assert_eq!(parse_numbers(Some("")), Some(Some(vec![])));
        assert_eq!(parse_numbers(Some("4,x")), None);
    }

    #[test]
    fn test_map_lines() {
        // (The later version adds two lines after line 1, changes line 3 into
        // two, and removes line 5.)
        let earlier = "0\n1\n2\n3\n4\n5\n6\n";
        let later = "0\n1\nx\ny\n2\n3a\n3b\n4\n6\n";
        let hunks = line_hunks(earlier, later);
        assert_eq!(map_lines(&hunks, &(0..2)), 0..2);
        assert_eq!(map_lines(&hunks, &(2..3)), 4..5);
        assert_eq!(map_lines(&hunks, &(3..4)), 5..7);
        assert_eq!(map_lines(&hunks, &(4..5)), 7..8);
        // (Removed lines are where they were.)
        assert_eq!(map_lines(&hunks, &(5..6)), 8..8);
        assert_eq!(map_lines(&hunks, &(5..7)), 8..9);
        // (Lines added after line 1 are before the lines it added there.)
        assert_eq!(map_lines(&hunks, &(2..2)), 2..2);
    }

    #[test]
    fn test_pr_facets() {
        let prs = vec![
            pr(1, Some("APPROVED"), "MEMBER", false),
            pr(2, Some("CHANGES_REQUESTED"), "CONTRIBUTOR", false),
            pr(3, None, "NONE", true),
        ];
        let now = chrono::DateTime::parse_from_rfc3339("2026-10-30T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let facets = pr_facets(&prs, now);
        let keys: Vec<&str> = facets.iter().map(|f| f.key).collect();
        // (One spec, so no spec facet; and all updated at once, so no
        // update times' facet.)
        assert_eq!(keys, ["review", "author", "draft", "section"]);
        let author: Vec<(String, u32)> = facets[1]
            .values
            .iter()
            .map(|v| (v.name.clone(), v.count))
            .collect();
        assert_eq!(
            author,
            [
                ("Other contributors".to_string(), 2),
                ("Can review".to_string(), 1)
            ]
        );
        assert_eq!(pr_facet_values(&prs[2], now)["review"], ["NONE"]);
        // (How long ago they were updated, newest first.)
        let mut prs = prs;
        prs[0].updated = Some("2026-10-29T12:00:00Z".to_string());
        prs[1].updated = Some("2026-08-30T12:00:00Z".to_string());
        prs[2].updated = None;
        let updated = pr_facets(&prs, now)
            .into_iter()
            .find(|facet| facet.key == "updated")
            .unwrap();
        assert_eq!(
            updated
                .values
                .iter()
                .map(|v| (v.name.as_str(), v.count))
                .collect::<Vec<_>>(),
            [("past week", 1), ("past 3 months", 1), ("unknown", 1)]
        );
        assert_eq!(updated_value(Some("2026-10-10T12:00:00Z"), now), "month");
        assert_eq!(updated_value(Some("2020-10-02T12:00:00Z"), now), "older");
        assert!(can_review(Some("COLLABORATOR")) && !can_review(Some("FIRST_TIME_CONTRIBUTOR")));
    }
}
