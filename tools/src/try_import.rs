//! The web server's imports of try pushes into the token-centric history and
//! commit index of the trees which can import them, for reviewing them
//! (`/{tree}/try/hg/{rev}`, the URL naming the kind of push; see `url_push`
//! and `format::format_try`), whose views then have
//! them like the branch's revisions (see `TreeHistory`'s try notes, and the
//! commit index's other branches).  What's imported is what the history
//! derives (the token-centric blame, and the explore page's sparklines), and,
//! if the tree's hook does it, the push's semantic analysis (see `try_delta`),
//! whose steps the hook logs as "Performing semantic::STEP step" lines (like
//! the indexing's other steps), so that the push's page can say why it has no
//! semantic analysis if it failed (see `semantic_failure`).
//!
//! A tree can import try pushes if it has a history and its directory in the
//! config repo has an executable `import-try` hook (like `upload-after-index`
//! and others).  The hook gets the push's name as its argument (see
//! `normalize_push`): its hg revision on try (`/{tree}/try/hg/{rev}`), or a
//! git commit, `git/REV` (`/{tree}/try/git/{rev}`, all 40 hex digits, which
//! the hook fetches wherever it can, ex: the code review bot's pushes to
//! firefox-crb), or in a tree of specs (see `spec_repos`), a spec
//! repository's pull request,
//! `SPEC/NUMBER` (`/{tree}/try/{spec}/{number}`, which the hook makes into
//! forest commits with build-spec-pr, and which can be imported again for its
//! newer commits), and these
//! environment variables: MOZSEARCH_PATH, CONFIG_REPO, TREE_NAME, GIT_ROOT (the
//! tree's `git_path`), HISTORY_ROOT (its `history_path`), GIT_BRANCH (its
//! `git_branch`, or HEAD), and MAX_REVISIONS.  It fetches the push into the
//! tree's source repo (ex: with git-cinnabar, from hg's try repository) and
//! runs mozsearch's scripts/import-try-push.sh, which processes it into the
//! history's and the commit index's `try` branches (see `source_mapping`'s
//! "Multiple heads"), writes the push's own commits to
//! `HISTORY_ROOT/try-pushes/REV`, and last sets `refs/try/REV` in the source
//! repo (REV being the hook's argument), so that a push is imported once that
//! ref exists and the history has its head (see `imported_head`).
//!
//! An import is in two phases, if its hook takes them (`TRY_IMPORT_PHASE`;
//! see `Phase`): its history (fetching the push, its stack, its rebase and
//! its history's import), after which its review is there, and then its
//! semantic analysis, which the hook leaves the state of (with the number of
//! translation units it compiles, its predicted cost) for the semantic queue
//! (see `next_semantic`), which runs few at a time (`semantic_workers`, by
//! default one, with all of the cores but a few), the cheapest first, so that
//! small pushes' analyses don't wait behind big ones' (but those which have
//! waited `SEMANTIC_AGING`, the longest-waiting first), each with a time
//! limit by its cost (`semantic_time_limit`).  Meanwhile its status is
//! `ImportStatus::Analyzing`.  (On 2026-11-27, the cut-over gate's 19
//! restored firefox-try pushes ran as whole imports, 4 at a time, each
//! compiling with 24 jobs on 32 cores; the three of ~3,300 translation units
//! each took an hour, and two of them were killed at `TIME_LIMIT`.)
//!
//! Imports start in the order they were asked for (people's before those
//! restored from the previous index's web server; see `TryImports::restore`),
//! on `threads` threads, each running the hook at a lower priority than the
//! server's (`nice`) and in its own process group, so that it and what it runs
//! can be killed after `TIME_LIMIT`, with its output in
//! `HISTORY_ROOT/try-imports/REV.log`.  Each history takes its own writers, so
//! that imports into other histories run beside each other (ex: firefox-try's
//! try push's beside wubspecs' spec pull requests'; see `next_job`), and into
//! a history, a try push's import runs alone (the history repos and the commit
//! index take one writer at a time, and pushes based on the same new revisions
//! would process them twice at once), but up to `WORKERS` spec pull requests'
//! imports run at a time, mostly rendering and analyzing their specs, whose
//! hooks take turns for their history steps by locking the file
//! `TRY_IMPORT_LOCK` (ex: with flock(1); see
//! scripts/import-try-push-batched.sh, which imports the histories of those
//! waiting at once), and for their other steps writing to the source repo
//! with locks of their own, ex: a spec pull request's forest commits (which
//! write only its own refs, which the history steps don't; see the wubspecs
//! config's import-try hook), so that they can make them while the history's
//! is held, and wait for it together.  The
//! queue only lives in memory: a restart of the server loses the waiting and
//! running imports, but asking again resumes them (the history tools skip the
//! revisions they've processed), and finished imports are in the repos.  At
//! most `MAX_QUEUED` try pushes' imports wait at a time (and
//! `MAX_QUEUED_PULL_REQUESTS` spec pull requests', whose summaries' pages ask
//! for a spec's at once; see `TryImports::request_all`), and a failed import
//! can only be asked for again after `RETRY_AFTER`.
//!
//! Imports are on the web server's index volume, which the next indexing
//! replaces, but the indexer asks the web server which spec pull requests it
//! imported (see infrastructure/aws/carry-over-imports.py), and the next web
//! server imports them again, those still open (see
//! `spec_prs::start`); and its other try pushes, those wanted lately, which
//! the old web server serves until they're imported (see `try_carry_over`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

use git2::Oid;
use serde::{Deserialize, Serialize};

use crate::file_format::config::Config;

/// The step of an import's status while its pages' data is precomputed after
/// its hook (see `TryImports::run`).
pub const PRECOMPUTING: &str = "Precomputing its canvas and dataflow";

/// The most try pushes' imports which can be waiting at a time.
pub const MAX_QUEUED: usize = 8;
/// The most spec pull requests' imports which can be waiting at a time.
pub const MAX_QUEUED_PULL_REQUESTS: usize = 500;
/// The most spec pull requests which can be asked for at once (see
/// `TryImports::request_all`): all of a big spec's, ex: the HTML Standard's 315
/// open pull requests (2026-10-30).
pub const MAX_BATCH: usize = 500;
/// How many imports can run at a time (only spec pull requests' run beside
/// others; see the module's comment).  Spec pull requests' imports hold the
/// history's lock for their history steps, which import the histories of
/// those waiting at once, and then render and analyze unlocked.  On
/// 2026-10-30, with 6 workers on wubspecs' web server, whose hooks still made
/// their forest commits holding the history's lock (so that few could wait
/// for it together):
/// - 78 restored imports of smaller specs' pull requests took 207 s: 2.6 s of
///   history alone (1.2-1.6 s each in batches of 4 or 5), then about 11 s
///   unlocked, using half a core or so and at most 4 GB.
/// - The HTML Standard's 314 took 48 minutes, the lock busy 99% of the time:
///   11.9 s of history alone, 7-8 s each in batches of 2-4 (its 1.5 million
///   tokens, and many pull requests' many revisions), then about 25 s
///   unlocked, using a core or so, 3.3 GB at the median and 15 GB at the
///   99th percentile (19 GB at most).
///
/// With their forest commits beside the history steps, 10 workers don't wait
/// for the lock for smaller specs.  The HTML Standard's, which the lock bounds
/// whatever the workers, make batches of those waiting (while one batch's
/// history runs, the others render, analyze and wait for the next), at about
/// 7.5 s each, so about 39 minutes rather than 48 for those 314; and since
/// they finish their history steps a batch at a time, a batch's worth (not
/// all 10) render and analyze at once.
pub const WORKERS: usize = 10;
/// The most revisions an import processes (see import-try-push.sh), which
/// includes those of its base which are newer than the tree's revision.
pub const MAX_REVISIONS: usize = 2000;
/// How long an import can take before it's killed (its history phase, or
/// the whole import, for a hook without phases; see `Phase`).
pub const TIME_LIMIT: Duration = Duration::from_secs(60 * 60);
/// How long a semantic analysis waits at most before it goes before cheaper
/// ones (see `next_semantic`).
pub const SEMANTIC_AGING: Duration = Duration::from_secs(30 * 60);

/// How long a semantic analysis of `tus` translation units (see
/// `SemanticJob::tus`) can take before it's killed: 20 minutes and 2 s a
/// translation unit, but at least `TIME_LIMIT`; or, if its cost is unknown, 3
/// times that.  (On 2026-11-17, one at a time with 24 jobs, a push's 4,216
/// translation units took 42 minutes; on 2026-11-27, 83 took 320 s with
/// three others' builds beside it.)
pub fn semantic_time_limit(tus: Option<u64>) -> Duration {
    match tus {
        Some(tus) => TIME_LIMIT.max(Duration::from_secs(20 * 60 + 2 * tus)),
        None => TIME_LIMIT * 3,
    }
}

/// An import's phase, which its hook gets as `TRY_IMPORT_PHASE` (see the
/// module's comment): its history (`history`), after which, if it has a
/// semantic analysis to run, the hook leaves that analysis's state in
/// `semantic_state_path` (its `TUS=`, how many translation units it compiles,
/// if it knows), for its semantic analysis (`semantic`).  A hook which
/// doesn't take phases imports the whole push in its history phase.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Phase {
    History,
    Semantic,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Phase::History => "history",
            Phase::Semantic => "semantic",
        }
    }
}

/// Where the hook leaves the state of the try push `rev`'s semantic analysis
/// for its semantic phase (see `Phase`).
pub fn semantic_state_path(cfg: &Config, tree_name: &str, rev: &str) -> Option<PathBuf> {
    let history = cfg.trees.get(tree_name)?.paths.history_path.as_ref()?;
    Some(
        Path::new(history)
            .join("try-imports")
            .join(format!("{}.semantic", rev)),
    )
}

/// The predicted cost (`TUS=`) of the semantic analysis whose state is
/// `state` (see `semantic_state_path`), if it says.
fn parse_semantic_tus(state: &str) -> Option<u64> {
    state.lines().find_map(|line| {
        line.strip_prefix("TUS=")?
            .trim()
            .trim_matches('\'')
            .parse()
            .ok()
    })
}
/// The line a semantic phase leaves in its state (see `semantic_state_path`)
/// when it defers its analysis, rather than running it: having found the
/// costs (`TUS=`) of its own and its tree's other waiting analyses, which it
/// wrote in their states (ex: those which their history phases couldn't
/// predict, before the analysis's base was prepared, as after a new index,
/// which the first analysis prepares), it found another cheaper.  It's then
/// queued again, as it was, with its tree's waiting analyses' costs read
/// again, so that the cheapest runs first.  Or having found, once its build
/// knew, that it compiles more than predicted (ex: headers its stack's
/// changes to IDL, IPDL or YAML files regenerate, which many translation
/// units include, and which its prediction, from its stack's files, couldn't
/// know), more than the small lane takes, in the small lane (see `Lane`,
/// `TRY_SEMANTIC_SMALL_TUS`), so that the main lane builds it.  An analysis
/// can only defer itself if its cost wasn't known when it started, or if its
/// state now says it's higher; another's deferral fails it (so that none
/// defers forever).
pub const DEFERRED: &str = "DEFERRED=1";

/// A deferred semantic analysis's state without its `DEFERRED` line, if it
/// has one.
fn undeferred_state(state: &str) -> Option<String> {
    let lines: Vec<&str> = state.lines().collect();
    if !lines.iter().any(|line| line.trim() == DEFERRED) {
        return None;
    }
    Some(
        lines
            .into_iter()
            .filter(|line| line.trim() != DEFERRED)
            .map(|line| format!("{}\n", line))
            .collect(),
    )
}

/// Whether a semantic analysis whose cost was `predicted` when it started can
/// defer itself (see `DEFERRED`), its state's cost now being `revised`: if
/// its cost wasn't known, or is higher now.
fn may_defer(predicted: Option<u64>, revised: Option<u64>) -> bool {
    match (predicted, revised) {
        (None, _) => true,
        (Some(predicted), Some(revised)) => revised > predicted,
        (Some(_), None) => false,
    }
}

/// A running semantic analysis's time limit (see `semantic_time_limit`), by
/// the higher of its `predicted` cost and its state's (at `path`), which its
/// hook revises once its build knows (see `DEFERRED`).
fn revised_time_limit(predicted: Option<u64>, path: Option<&Path>) -> Duration {
    let revised = path
        .and_then(|path| fs::read_to_string(path).ok())
        .and_then(|state| parse_semantic_tus(&state));
    semantic_time_limit(match (predicted, revised) {
        (Some(predicted), Some(revised)) => Some(predicted.max(revised)),
        (predicted, revised) => predicted.or(revised),
    })
}

/// How long after an import failed it can be asked for again.
pub const RETRY_AFTER: Duration = Duration::from_secs(10 * 60);

/// The imports of the server, which `run` performs.
pub static IMPORTS: LazyLock<TryImports> = LazyLock::new(TryImports::default);

/// The hook which imports a tree's try pushes, if it can.
pub fn hook(cfg: &Config, tree_name: &str) -> Option<PathBuf> {
    let tree_config = cfg.trees.get(tree_name)?;
    tree_config.paths.history_path.as_ref()?;
    let hook = Path::new(&cfg.config_repo_path)
        .join(tree_name)
        .join("import-try");
    let executable = {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(&hook)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    };
    executable.then_some(hook)
}

/// The tree which imports try pushes for `tree_name`, if not itself: one
/// sharing its history which has a hook while it doesn't (ex: firefox-try,
/// firefox-disco's sibling with only the platform pushes are compiled for),
/// to which its pages for try pushes send people.
pub fn importing_tree(cfg: &Config, tree_name: &str) -> Option<String> {
    if hook(cfg, tree_name).is_some() {
        return None;
    }
    let history = cfg.trees.get(tree_name)?.paths.history_path.as_ref()?;
    cfg.trees
        .iter()
        .find(|(name, tree)| {
            name.as_str() != tree_name
                && tree.paths.history_path.as_ref() == Some(history)
                && hook(cfg, name).is_some()
        })
        .map(|(name, _)| name.clone())
}

/// A try push's revision, as the hook takes it: an abbreviated or full
/// revision (12 to 40 hex digits, lowercased), if it's one.
pub fn normalize_rev(rev: &str) -> Option<String> {
    let rev = rev.trim();
    ((12..=40).contains(&rev.len()) && rev.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| rev.to_ascii_lowercase())
}

/// A git try push's commit (see `is_git_push`), as its name has it: a full
/// revision (40 hex digits, lowercased; a fetch by revision needs all of it,
/// and an abbreviation could be ambiguous before it's fetched), if it's one.
pub fn normalize_git_rev(rev: &str) -> Option<String> {
    let rev = rev.trim();
    (rev.len() == 40 && rev.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| rev.to_ascii_lowercase())
}

/// A try push's name, as the hook takes it and as its import's refs and files
/// are named (`refs/try/NAME`, `try-pushes/NAME`; see the module's comment),
/// if `name` is one's (which keeps those paths in their directories): an hg
/// revision on try (see `normalize_rev`), a git commit, `git/REV` (see
/// `is_git_push`), or a spec's pull request, `SPEC/NUMBER` (see `url_push`).
pub fn normalize_push(name: &str) -> Option<String> {
    if let Some(rev) = normalize_rev(name) {
        return Some(rev);
    }
    if let Some(rev) = name.strip_prefix("git/") {
        return normalize_git_rev(rev).map(|rev| format!("git/{}", rev));
    }
    let (spec, number) = name.split_once('/')?;
    let spec_ok = !spec.is_empty()
        && spec.len() <= 100
        && spec != "hg"
        && !spec.starts_with('.')
        && spec
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    let number_ok = (1..=9).contains(&number.len())
        && !number.starts_with('0')
        && number.bytes().all(|b| b.is_ascii_digit());
    (spec_ok && number_ok).then(|| name.to_string())
}

/// Whether a try push (see `normalize_push`) is a pull request, which can be
/// imported again (for its newer commits), rather than a push of commits (an
/// hg push, or a git one; see `is_git_push`): a spec's (see
/// `is_spec_pull_request`), or a tree's GitHub repository's (see
/// `is_github_pull_request`).
pub fn is_pull_request(name: &str) -> bool {
    name.contains('/') && !is_git_push(name)
}

/// Whether a try push is a git commit (`git/REV`), as hg pushes are hg
/// revisions (ex: the code review bot's pushes of Phabricator revisions'
/// diffs to firefox-crb, the GitHub repository it pushes them to as well as
/// to hg's try, and pushes to firefox-dev's branches), which is the same push
/// whenever it's imported, as an hg push is, and whose import the hook
/// fetches from wherever it can (ex: GitHub's firefox repository, which has
/// the commits of those of its network).
pub fn is_git_push(name: &str) -> bool {
    name.starts_with("git/")
}

/// Whether a try push is a pull request of the tree's own GitHub repository
/// (`github/NUMBER`; see `github_pull_requests`), whose page is its review,
/// as an hg push's is, and which is carried over to the next index's web
/// server as they are (see `try_carry_over`), rather than a spec's.
pub fn is_github_pull_request(name: &str) -> bool {
    name.starts_with("github/")
}

/// Whether a try push is a spec repository's pull request (`SPEC/NUMBER`; see
/// `spec_repos`), whose page is its spec's views (see `spec_prs`).
pub fn is_spec_pull_request(name: &str) -> bool {
    is_pull_request(name) && !is_github_pull_request(name)
}

/// The GitHub repository whose pull requests the tree imports, as
/// `OWNER/REPO` (its `github_repo`'s, if it has `github_pull_requests` and an
/// import-try hook taking them, and isn't a tree of specs).
pub fn github_pull_requests(cfg: &Config, tree_name: &str) -> Option<String> {
    let tree = cfg.trees.get(tree_name)?;
    if !tree.paths.github_pull_requests || hook(cfg, tree_name).is_none() {
        return None;
    }
    if !spec_repos(cfg, tree_name).is_empty() {
        return None;
    }
    let repo = tree
        .paths
        .github_repo
        .as_deref()?
        .strip_prefix("https://github.com/")?
        .trim_end_matches('/')
        .trim_end_matches(".git");
    let (owner, name) = repo.split_once('/')?;
    let ok = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    (ok(owner) && ok(name) && !name.contains('/')).then(|| repo.to_string())
}

/// The spec repositories of a tree of specs (its index's specs.toml's specs
/// with upstreams; see `spec_forest`), whose pull requests it imports, or
/// none for other trees.
pub fn spec_repos(
    cfg: &Config,
    tree_name: &str,
) -> std::sync::Arc<Vec<crate::spec_forest::SpecConfig>> {
    static REPOS: LazyLock<
        Mutex<HashMap<String, std::sync::Arc<Vec<crate::spec_forest::SpecConfig>>>>,
    > = LazyLock::new(Default::default);
    let mut repos = REPOS.lock().unwrap();
    repos
        .entry(tree_name.to_string())
        .or_insert_with(|| {
            let specs = cfg
                .trees
                .get(tree_name)
                .map(|tree| Path::new(&tree.paths.index_path).join("specs.toml"))
                .filter(|path| path.exists())
                .and_then(|path| crate::spec_forest::ForestConfig::load(&path).ok())
                .map_or_else(Vec::new, |config| config.specs);
            std::sync::Arc::new(specs)
        })
        .clone()
}

/// The try push (as the hook takes it; see `normalize_push`) of a try push's
/// page's URL's kind and id (`/{tree}/try/{kind}/{id}`; see `push_url_path`),
/// if they're one's: in a tree of specs, a spec repository's pull request
/// (`try/SPEC/NUMBER`, ex: `try/dom/1512`), and in other trees, an hg revision
/// on try (`try/hg/REV`), a git commit (`try/git/REV`; see `is_git_push`),
/// or, in a tree importing its GitHub repository's pull requests, one of them
/// (`try/github/NUMBER`; see `github_pull_requests`).
pub fn url_push(cfg: &Config, tree_name: &str, kind: &str, id: &str) -> Option<String> {
    let repos = spec_repos(cfg, tree_name);
    if repos.is_empty() {
        return match kind {
            "hg" => normalize_rev(id),
            "git" => normalize_git_rev(id).map(|rev| format!("git/{}", rev)),
            "github" if github_pull_requests(cfg, tree_name).is_some() => {
                normalize_push(&format!("github/{}", id)).filter(|name| is_pull_request(name))
            }
            _ => None,
        };
    }
    if !repos.iter().any(|spec| spec.name == kind) {
        return None;
    }
    normalize_push(&format!("{}/{}", kind, id)).filter(|name| is_pull_request(name))
}

/// The try push of a stack context, the path of its page in the tree (ex:
/// "try/hg/abcdef012345", "try/git/{40 hex digits}" or "try/dom/1512"; see
/// `url_push`), if it's a try push's (by its form; see `normalize_push`).
pub fn stack_push(stack: &str) -> Option<String> {
    let (kind, id) = stack.strip_prefix("try/")?.split_once('/')?;
    match kind {
        "hg" => normalize_rev(id),
        "git" => normalize_git_rev(id).map(|rev| format!("git/{}", rev)),
        _ => normalize_push(&format!("{}/{}", kind, id)).filter(|name| is_pull_request(name)),
    }
}

/// The path of a try push's page in its tree (`/{tree}/{path}`), which is also
/// its stack context (see `stack_push`), ex: "try/hg/abcdef012345",
/// "try/git/{40 hex digits}" or "try/dom/1512".
pub fn push_url_path(push: &str) -> String {
    if push.contains('/') {
        format!("try/{}", push)
    } else {
        format!("try/hg/{}", push)
    }
}

/// How a try push's review and its page's links name it, briefly: what it is
/// and its name, ex: ("try push", "abcdef012345"), an hg or git push's
/// revision, abbreviated, or ("pull request", "#1512").
pub fn push_label(push: &str) -> (&'static str, String) {
    match push.split_once('/') {
        Some(("git", rev)) => ("try push", rev.chars().take(12).collect()),
        Some((_, number)) => ("pull request", format!("#{}", number)),
        None => ("try push", push.chars().take(12).collect()),
    }
}

/// The try push whose stack rebased onto the indexed revision (see
/// `try_delta`) has its head at `head` (`refs/try-rebased/{push}`), if any.
pub fn rebased_head_push(repo: &git2::Repository, head: &str) -> Option<String> {
    let oid = git2::Oid::from_str(head).ok()?;
    // (Spec pull requests' are `refs/try-rebased/{spec}/{number}`.)
    for glob in ["refs/try-rebased/*", "refs/try-rebased/*/*"] {
        for reference in repo.references_glob(glob).ok()?.flatten() {
            if reference.target() != Some(oid) {
                continue;
            }
            if let Some(push) = reference
                .name()
                .ok()
                .and_then(|name| name.strip_prefix("refs/try-rebased/"))
            {
                return Some(push.to_string());
            }
        }
    }
    None
}

/// How a try push's pages name it: their title (ex: "Try push abcdef012345",
/// or "Pull request #1512 of whatwg/dom"), and its upstream page, if any (ex:
/// the pull request's on GitHub, or a git push's commit's, in the tree's
/// GitHub repository, `github_repo`, which shows those of its network).
pub fn push_title(cfg: &Config, tree_name: &str, push: &str) -> (String, Option<String>) {
    if let Some(rev) = push.strip_prefix("git/") {
        let link = cfg
            .trees
            .get(tree_name)
            .and_then(|tree| tree.paths.github_repo.as_deref())
            .filter(|repo| repo.starts_with("https://github.com/"))
            .map(|repo| {
                format!(
                    "{}/commit/{}",
                    repo.trim_end_matches('/').trim_end_matches(".git"),
                    rev
                )
            });
        return (format!("Try push {}", rev), link);
    }
    let Some((spec, number)) = push
        .split_once('/')
        .and_then(|(spec, number)| Some((spec, number.parse::<u32>().ok()?)))
    else {
        return (format!("Try push {}", push), None);
    };
    // (The tree's GitHub repository's own; see `github_pull_requests`.)
    if is_github_pull_request(push)
        && let Some(repo) = github_pull_requests(cfg, tree_name)
    {
        return (
            format!("Pull request #{} of {}", number, repo),
            Some(format!("https://github.com/{}/pull/{}", repo, number)),
        );
    }
    let repos = spec_repos(cfg, tree_name);
    let config = repos.iter().find(|config| config.name == spec);
    let link = config.and_then(|config| config.pull_request_url(number));
    let repo = link
        .as_deref()
        .and_then(|link| link.strip_prefix("https://github.com/"))
        .and_then(|rest| rest.rsplit_once("/pull/"))
        .map_or(spec, |(repo, _)| repo);
    (format!("Pull request #{} of {}", number, repo), link)
}

/// The head of the try push `rev` (see `normalize_rev`), if the tree has
/// imported it.
pub fn imported_head(cfg: &Config, tree_name: &str, rev: &str) -> Option<Oid> {
    let git = cfg.trees.get(tree_name)?.git.as_ref()?;
    let head = git
        .repo
        .find_reference(&format!("refs/try/{}", rev))
        .ok()?
        .peel_to_commit()
        .ok()?
        .id();
    git.history.as_ref()?.timeline_commit(head)?;
    Some(head)
}

/// The spec pull requests imported into the tree (`SPEC/NUMBER`; see
/// `imported_head`), for importing them again into the next index's (see
/// `spec_prs::start`).
pub fn imported_pull_requests(cfg: &Config, tree_name: &str) -> Vec<String> {
    imported_pushes(cfg, tree_name, true)
}

/// The try pushes imported into the tree, but spec pull requests (their hg
/// revisions, and its GitHub repository's pull requests; see
/// `imported_head`), for importing them again into the next index's (see
/// `try_carry_over`).
pub fn imported_try_pushes(cfg: &Config, tree_name: &str) -> Vec<String> {
    imported_pushes(cfg, tree_name, false)
}

/// The spec pull requests imported into the tree, or (unless
/// `spec_pull_requests`) its other try pushes.
fn imported_pushes(cfg: &Config, tree_name: &str, spec_pull_requests: bool) -> Vec<String> {
    let Some(git) = cfg.trees.get(tree_name).and_then(|tree| tree.git.as_ref()) else {
        return vec![];
    };
    let Ok(references) = git.repo.references() else {
        return vec![];
    };
    let mut pushes: Vec<String> = references
        .flatten()
        .filter_map(|reference| {
            let push = reference
                .name()
                .ok()?
                .strip_prefix("refs/try/")?
                .to_string();
            (is_spec_pull_request(&push) == spec_pull_requests
                && normalize_push(&push).as_deref() == Some(push.as_str()))
            .then_some(push)
        })
        .filter(|push| imported_head(cfg, tree_name, push).is_some())
        .collect();
    pushes.sort();
    pushes
}

/// The stack of the imported try push `rev`, oldest first, which the import
/// listed (see import-try-push.sh), or else its head; and the number of its
/// commits which only select try's tasks, which aren't listed.
pub fn push_commits(cfg: &Config, tree_name: &str, rev: &str) -> (Vec<Oid>, usize) {
    let Some(head) = imported_head(cfg, tree_name, rev) else {
        return (vec![], 0);
    };
    let list = cfg.trees[tree_name]
        .paths
        .history_path
        .as_ref()
        .and_then(|history| {
            fs::read_to_string(Path::new(history).join("try-pushes").join(rev)).ok()
        })
        .unwrap_or_default();
    let mut stack = vec![];
    let mut task_selections = 0;
    for line in list.lines().map(str::trim) {
        match line.strip_prefix('-') {
            Some(_) => task_selections += 1,
            None => stack.extend(Oid::from_str(line).ok()),
        }
    }
    if stack.is_empty() && task_selections == 0 {
        stack.push(head);
    }
    (stack, task_selections)
}

/// The imported try push whose stack has the commit `rev` (see
/// `push_commits`), if any: its name (ex: an hg revision, or a spec's pull
/// request's SPEC/NUMBER).
pub fn commit_push(cfg: &Config, tree_name: &str, rev: &str) -> Option<String> {
    let history = cfg.trees.get(tree_name)?.paths.history_path.as_ref()?;
    let pushes = Path::new(history).join("try-pushes");
    // (A spec's pull request's list is in its spec's directory.)
    let mut lists = vec![];
    for entry in fs::read_dir(&pushes).ok()?.flatten() {
        let path = entry.path();
        if path.is_dir() {
            lists.extend(
                fs::read_dir(&path)
                    .ok()?
                    .flatten()
                    .map(|entry| entry.path()),
            );
        } else {
            lists.push(path);
        }
    }
    lists.into_iter().find_map(|list| {
        fs::read_to_string(&list)
            .ok()?
            .lines()
            .any(|line| line.trim() == rev)
            .then(|| {
                list.strip_prefix(&pushes)
                    .ok()?
                    .to_str()
                    .map(str::to_string)
            })?
    })
}

/// An imported try push, for its page (see `format::format_try` and
/// `AbstractServer::try_push`).
#[derive(Debug, Deserialize, Serialize)]
pub struct TryPush {
    /// Its stack, oldest first, with backouts marked (see
    /// `explore::mark_history_backouts`), at most `explore::MAX_COMMITS` of
    /// it.
    pub stack: Vec<crate::commit_index::CommitRef>,
    /// Whether its stack has more commits than `stack`.
    pub truncated: bool,
    /// How many of its commits only select try's tasks (see `push_commits`).
    pub task_selections: usize,
    /// The head of its stack rebased onto the indexed revision, if that has a
    /// semantic delta (see `try_delta`).
    pub semantic_head: Option<String>,
    /// And if it has none, why, if its import's analysis failed.
    pub semantic_failure: Option<SemanticFailure>,
    /// Its commits which have landed since it diverged from the trunk, which
    /// its semantic analysis left out (see scripts/rebase-try-push.sh).
    #[serde(default)]
    pub landed: Vec<LandedCommit>,
    /// If its stack is on a newer trunk revision than the indexed one and
    /// needs its changes, so that its semantic analysis is of it with the
    /// trunk's revisions since the indexed one (see
    /// `TryDeltaMeta::stack_base`): those revisions'.
    #[serde(default)]
    pub semantic_trunk: Option<SemanticTrunk>,
}

/// The trunk's revisions a try push's semantic analysis has besides its stack
/// (see `TryPush::semantic_trunk`): the revision its stack is on, and how many
/// revisions it is past the indexed one.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct SemanticTrunk {
    pub stack_base: String,
    pub revisions: usize,
}

/// A try push's commit which has landed, by its import's log (see
/// scripts/rebase-try-push.sh's "Landed: " lines).
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct LandedCommit {
    /// The push's commit.
    pub rev: String,
    /// The commit it landed as, in the tree's history.
    pub landed: String,
    /// Whether its changes are the landed commit's, rather than it being the
    /// same Phabricator revision (which may have changed before it landed).
    pub same_changes: bool,
    /// The landed commit's summary (its message's first line).
    #[serde(default)]
    pub summary: String,
    /// The push's commit's summary.
    #[serde(default)]
    pub rev_summary: String,
}

/// The head of the try push `push`'s stack rebased onto the indexed revision
/// (`refs/try-rebased/{push}`), if it has a semantic analysis (see
/// `try_delta`).
pub fn semantic_head(cfg: &Config, tree_name: &str, push: &str) -> Option<String> {
    let tree_config = cfg.trees.get(tree_name)?;
    let git = tree_config.git.as_ref()?;
    git.repo
        .refname_to_id(&format!("refs/try-rebased/{}", push))
        .ok()
        .map(|oid| oid.to_string())
        .filter(|head| {
            crate::try_delta::delta_dir(&tree_config.paths.index_path, head)
                .join("meta.json")
                .exists()
        })
}

/// The imported try push `rev` (see `normalize_rev`), if the tree imported
/// it.
pub fn try_push(cfg: &Config, tree_name: &str, rev: &str) -> Option<TryPush> {
    let tree_config = cfg.trees.get(tree_name)?;
    let git = tree_config.git.as_ref()?;
    imported_head(cfg, tree_name, rev)?;
    let (stack, task_selections) = push_commits(cfg, tree_name, rev);
    // (With each commit's Phabricator revision, for review dashboards; see
    // `CommitRef::phabricator_revision`.)
    let mut stack: Vec<crate::commit_index::CommitRef> = stack
        .into_iter()
        .filter_map(|oid| git.repo.find_commit(oid).ok())
        .map(|commit| crate::commit_index::CommitRef {
            phabricator_revision: crate::commit_index::message_phab_revision(
                &String::from_utf8_lossy(commit.message_bytes()),
            ),
            ..crate::commit_index::commit_ref(&commit)
        })
        .collect();
    let truncated = stack.len() > crate::hyperblame::explore::MAX_COMMITS;
    stack.truncate(crate::hyperblame::explore::MAX_COMMITS);
    crate::hyperblame::explore::mark_history_backouts(
        git.history.as_ref().map(|h| Path::new(&h.path)),
        &mut stack,
    );
    let semantic_head = semantic_head(cfg, tree_name, rev);
    let semantic_failure = match semantic_head {
        Some(_) => None,
        None => semantic_failure(cfg, tree_name, rev),
    };
    let landed = import_log(cfg, tree_name, rev)
        .map(|log| parse_landed(&log))
        .unwrap_or_default()
        .into_iter()
        .map(|mut landed| {
            let summary = |rev: &str| {
                Oid::from_str(rev)
                    .ok()
                    .and_then(|oid| git.repo.find_commit(oid).ok())
                    .map(|commit| {
                        commit
                            .summary()
                            .ok()
                            .flatten()
                            .unwrap_or_default()
                            .to_string()
                    })
                    .unwrap_or_default()
            };
            landed.summary = summary(&landed.landed);
            landed.rev_summary = summary(&landed.rev);
            landed
        })
        .collect();
    let semantic_trunk = semantic_head.as_ref().and_then(|head| {
        let dir = crate::try_delta::delta_dir(&tree_config.paths.index_path, head);
        let meta: crate::try_delta::TryDeltaMeta =
            serde_json::from_str(&std::fs::read_to_string(dir.join("meta.json")).ok()?).ok()?;
        let stack_base = meta.stack_base?;
        let revisions = git
            .repo
            .graph_ahead_behind(
                Oid::from_str(&stack_base).ok()?,
                Oid::from_str(&meta.base).ok()?,
            )
            .ok()?
            .0;
        Some(SemanticTrunk {
            stack_base,
            revisions,
        })
    });
    Some(TryPush {
        stack,
        truncated,
        task_selections,
        semantic_head,
        semantic_failure,
        landed,
        semantic_trunk,
    })
}

/// What's become of an import, for the try pages and their polling.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum ImportStatus {
    /// The tree can't import try pushes.
    Unavailable,
    NotImported,
    /// Waiting, after `ahead` others.
    Queued {
        ahead: usize,
    },
    /// Running for `seconds`, its output's last line being `step`.
    Running {
        seconds: u64,
        step: String,
    },
    Imported {
        head: String,
    },
    /// Its history is imported (at `head`), and its semantic analysis (of
    /// `tus` translation units, if known) is waiting, after `ahead` others,
    /// or running, for `seconds`, its output's last line being `step` (see
    /// `Phase`).
    Analyzing {
        head: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tus: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ahead: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seconds: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step: Option<String>,
    },
    /// It failed `seconds` ago, with its output's last lines as `message`; it
    /// can be asked for again after `RETRY_AFTER`.
    Failed {
        message: String,
        seconds: u64,
        retry: bool,
    },
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Job {
    tree: String,
    rev: String,
}

/// A try push's semantic analysis (its import's semantic phase; see `Phase`):
/// the job, how many translation units it compiles (`TUS=`), if known, and
/// when its history phase queued it.
#[derive(Clone, Debug)]
struct SemanticJob {
    job: Job,
    tus: Option<u64>,
    queued: Instant,
    /// Its lane, once it's started (see `next_semantic`).
    lane: Lane,
}

/// The lane a semantic analysis runs in (see `next_semantic`): its tree's
/// (`semantic_workers` at a time), or, while those are all busy (ex: with a
/// push of thousands of translation units, which can take most of an hour),
/// the small lane beside them, for one cheap analysis at a time (of
/// `SMALL_SEMANTIC_TUS` translation units at most), so that a small push's
/// review needn't wait for a big one's; its hook builds it with fewer jobs
/// (`TRY_SEMANTIC_LANE=small`), so that the cores aren't oversubscribed (ex:
/// firefox-try's analyze.sh, 4 rather than all but 8).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Lane {
    #[default]
    Main,
    Small,
}

impl Lane {
    fn name(self) -> &'static str {
        match self {
            Lane::Main => "main",
            Lane::Small => "small",
        }
    }
}

/// The most translation units an analysis in the small lane compiles (see
/// `Lane`).  (On 2026-11-27, on config8, pushes of 14 translation units built
/// in 74-91 s with 24 jobs, using 233-333 CPU seconds.)
pub const SMALL_SEMANTIC_TUS: u64 = 100;

#[derive(Default)]
struct State {
    queue: VecDeque<Job>,
    /// The jobs of `queue` restored from the previous index's web server (see
    /// `TryImports::restore`), which people's requests go before.
    restored: HashSet<Job>,
    /// The running jobs, when each started, and its step.
    running: Vec<(Job, Instant, String)>,
    failed: HashMap<Job, (String, Instant)>,
    /// The semantic analyses waiting (see `next_semantic`), and running, with
    /// when each started and its step.
    semantic_queue: Vec<SemanticJob>,
    semantic_running: Vec<(SemanticJob, Instant, String)>,
    /// Whether the pushes' semantic analyses which an earlier server left
    /// waiting are queued again (see `TryImports::resume_semantic`).
    resumed: bool,
    /// The trees' import priorities (see `try_import_priority`), from the
    /// config, once the imports run (see `TryImports::run`).
    priorities: HashMap<String, i32>,
}

/// The tree `tree_name`'s try pushes' imports' priority in the queue (see
/// `TreeConfigPaths::try_import_priority`): 0 if it isn't set.
pub fn try_import_priority(cfg: &Config, tree_name: &str) -> i32 {
    cfg.trees
        .get(tree_name)
        .and_then(|tree| tree.paths.try_import_priority)
        .unwrap_or(0)
}

/// How many of the tree `tree_name`'s try pushes' semantic analyses can run
/// at a time (see `TreeConfigPaths::try_semantic_workers`): at least 1.
pub fn semantic_workers(cfg: &Config, tree_name: &str) -> usize {
    cfg.trees
        .get(tree_name)
        .and_then(|tree| tree.paths.try_semantic_workers)
        .unwrap_or(1)
        .max(1)
}

/// The order in which `queue`'s semantic analyses start (see `next_semantic`):
/// those which have waited `SEMANTIC_AGING`, the longest-waiting first, then
/// the cheapest (by `SemanticJob::tus`, unknown costs last), each the
/// longest-waiting first among equals.
fn semantic_order(queue: &[SemanticJob]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..queue.len()).collect();
    order.sort_by_key(|&index| {
        let job = &queue[index];
        let aged = job.queued.elapsed() >= SEMANTIC_AGING;
        (
            !aged,
            if aged { 0 } else { job.tus.unwrap_or(u64::MAX) },
            std::cmp::Reverse(job.queued.elapsed()),
        )
    });
    order
}

/// Which of `queue`'s semantic analyses starts next beside the `running`
/// ones, and in which lane (see `Lane`): the first, in `semantic_order`'s
/// order, whose tree has room in its lane (fewer than `workers_of` its
/// running in the main lane), or, if it's small enough, in the small lane
/// (none running there).
fn next_semantic(
    queue: &[SemanticJob],
    running: &[&SemanticJob],
    workers_of: &dyn Fn(&str) -> usize,
) -> Option<(usize, Lane)> {
    semantic_order(queue).into_iter().find_map(|index| {
        let job = &queue[index];
        let in_lane = |lane: Lane| {
            running
                .iter()
                .filter(|running| running.job.tree == job.job.tree && running.lane == lane)
                .count()
        };
        if in_lane(Lane::Main) < workers_of(&job.job.tree) {
            Some((index, Lane::Main))
        } else if job.tus.is_some_and(|tus| tus <= SMALL_SEMANTIC_TUS) && in_lane(Lane::Small) == 0
        {
            Some((index, Lane::Small))
        } else {
            None
        }
    })
}

/// How many semantic analyses are ahead of the waiting `job` (its tree's,
/// running or before it in `semantic_order`), if it's waiting.
fn semantic_ahead(state: &State, job: &Job) -> Option<usize> {
    let position = state
        .semantic_queue
        .iter()
        .position(|queued| &queued.job == job)?;
    let before = semantic_order(&state.semantic_queue)
        .into_iter()
        .take_while(|&index| index != position)
        .filter(|&index| state.semantic_queue[index].job.tree == job.tree)
        .count();
    let running = state
        .semantic_running
        .iter()
        .filter(|(running, _, _)| running.job.tree == job.tree)
        .count();
    Some(before + running)
}

/// Whether the import of `rev` can start beside the imports of `running` into
/// the same history: a spec pull request's beside fewer than `WORKERS` others,
/// all spec pull requests', and a try push's beside fewer than `try_workers`
/// others (its tree's `try_import_workers`; see `try_workers`), all try
/// pushes' (by default alone).
fn can_start(rev: &str, running: &[&str], try_workers: usize) -> bool {
    match is_pull_request(rev) {
        true => running.len() < WORKERS && running.iter().all(|rev| is_pull_request(rev)),
        false => running.len() < try_workers && !running.iter().any(|rev| is_pull_request(rev)),
    }
}

/// How many of the tree `tree_name`'s try pushes' imports can run at a time
/// (see `TreeConfigPaths::try_import_workers`): at least 1.
pub fn try_workers(cfg: &Config, tree_name: &str) -> usize {
    cfg.trees
        .get(tree_name)
        .and_then(|tree| tree.paths.try_import_workers)
        .unwrap_or(1)
        .max(1)
}

/// How many threads run imports (see `TryImports::run`): `WORKERS` for a
/// history's spec pull requests, and as many as the most try pushes' imports
/// a tree runs at a time, so that another history's imports needn't wait for
/// a history's threads.  (On 2026-11-19, config8's web server restored 416 of
/// wubspecs' spec pull requests, mostly the HTML Standard's, which its
/// history's lock bounds, using 20-35% of its 32 cores and 15-22 GB of its
/// 123, while firefox-try's try push requested at the start waited behind all
/// of them; a firefox-try import uses up to 24 cores and 19 GB.)
pub fn threads(cfg: &Config) -> usize {
    let most = |workers: fn(&Config, &str) -> usize| {
        cfg.trees
            .keys()
            .filter(|tree| hook(cfg, tree).is_some())
            .map(|tree| workers(cfg, tree))
            .max()
            .unwrap_or(1)
    };
    // (And as many as the most semantic analyses a tree runs at a time,
    // with its small lane's; see `Lane`.)
    WORKERS + most(try_workers) + most(semantic_workers) + 1
}

/// The history the imports into the tree `tree_name` write (its history
/// directory), which takes its own writers (see `can_start`): trees sharing
/// one (ex: firefox-disco's and firefox-try's) share them.
fn history_key(cfg: &Config, tree_name: &str) -> String {
    cfg.trees
        .get(tree_name)
        .and_then(|tree| tree.paths.history_path.clone())
        .unwrap_or_else(|| tree_name.to_string())
}

/// Which of `queue`'s jobs starts next beside the `running` ones (the
/// histories of trees being `history_of`'s, and how many try pushes' imports
/// they run at a time `try_workers_of`'s): the first which can (see
/// `can_start`) beside those running into its history, but not after one into
/// its history which can't (into a history, imports start in the order they
/// were asked for: a try push's waits for the running ones, and those after it
/// for it).  Nor one whose push's semantic analysis is running (`analyzing`;
/// ex: a pull request's newer commits), which waits for it, as its history
/// phase would replace the state that analysis is of (see `Phase`), without
/// keeping the others waiting.
fn next_job(
    queue: &VecDeque<Job>,
    running: &[&Job],
    analyzing: &[&Job],
    history_of: &dyn Fn(&str) -> String,
    try_workers_of: &dyn Fn(&str) -> usize,
) -> Option<usize> {
    let mut waiting: HashSet<String> = HashSet::new();
    for (index, job) in queue.iter().enumerate() {
        if analyzing.contains(&job) {
            continue;
        }
        let history = history_of(&job.tree);
        if waiting.contains(&history) {
            continue;
        }
        let beside: Vec<&str> = running
            .iter()
            .filter(|running| history_of(&running.tree) == history)
            .map(|running| running.rev.as_str())
            .collect();
        if can_start(&job.rev, &beside, try_workers_of(&job.tree)) {
            return Some(index);
        }
        waiting.insert(history);
    }
    None
}

/// How many imports are ahead of the queued `job` in `state` into its history
/// (those running into it, and queued before it): those it waits for.
fn queued_ahead(state: &State, job: &Job, history_of: &dyn Fn(&str) -> String) -> Option<usize> {
    let position = state.queue.iter().position(|queued| queued == job)?;
    let history = history_of(&job.tree);
    let queued = state
        .queue
        .iter()
        .take(position)
        .filter(|queued| history_of(&queued.tree) == history)
        .count();
    let running = state
        .running
        .iter()
        .filter(|(running, _, _)| history_of(&running.tree) == history)
        .count();
    Some(queued + running)
}

#[derive(Default)]
pub struct TryImports {
    state: Mutex<State>,
    queued: Condvar,
}

impl TryImports {
    /// The status of the import of the try push `rev` (see `normalize_rev`)
    /// into the tree.
    pub fn status(&self, cfg: &Config, tree_name: &str, rev: &str) -> ImportStatus {
        if hook(cfg, tree_name).is_none() {
            return ImportStatus::Unavailable;
        }
        let job = Job {
            tree: tree_name.to_string(),
            rev: rev.to_string(),
        };
        {
            let state = self.state.lock().unwrap();
            if let Some((_, started, step)) =
                state.running.iter().find(|(running, _, _)| *running == job)
            {
                return ImportStatus::Running {
                    seconds: started.elapsed().as_secs(),
                    step: step.clone(),
                };
            }
            if let Some(ahead) = queued_ahead(&state, &job, &|tree| history_key(cfg, tree)) {
                return ImportStatus::Queued { ahead };
            }
            if let Some((message, at)) = state.failed.get(&job) {
                return ImportStatus::Failed {
                    message: message.clone(),
                    seconds: at.elapsed().as_secs(),
                    retry: at.elapsed() >= RETRY_AFTER,
                };
            }
            // (Its history imported, its semantic analysis waiting or
            // running; see `Phase`.)
            let head = || {
                imported_head(cfg, tree_name, rev)
                    .map(|head| head.to_string())
                    .unwrap_or_default()
            };
            if let Some((semantic, started, step)) = state
                .semantic_running
                .iter()
                .find(|(running, _, _)| running.job == job)
            {
                return ImportStatus::Analyzing {
                    head: head(),
                    tus: semantic.tus,
                    ahead: None,
                    seconds: Some(started.elapsed().as_secs()),
                    step: Some(step.clone()),
                };
            }
            if let Some(ahead) = semantic_ahead(&state, &job) {
                let tus = state
                    .semantic_queue
                    .iter()
                    .find(|queued| queued.job == job)
                    .and_then(|queued| queued.tus);
                return ImportStatus::Analyzing {
                    head: head(),
                    tus,
                    ahead: Some(ahead),
                    seconds: None,
                    step: None,
                };
            }
        }
        // (Or with its semantic analysis's state still there: one an earlier
        // server left waiting, or this server's, from another process, ex:
        // the pipeline-server's, whose `IMPORTS` doesn't run them.)
        let state =
            semantic_state_path(cfg, tree_name, rev).and_then(|path| fs::read_to_string(path).ok());
        match (imported_head(cfg, tree_name, rev), state) {
            (Some(head), Some(state)) => ImportStatus::Analyzing {
                head: head.to_string(),
                tus: parse_semantic_tus(&state),
                ahead: None,
                seconds: None,
                step: None,
            },
            (Some(head), None) => ImportStatus::Imported {
                head: head.to_string(),
            },
            (None, _) => ImportStatus::NotImported,
        }
    }

    /// Ask for the try push `rev` (see `normalize_push`) to be imported into
    /// the tree, unless it is (but for spec pull requests, which are imported
    /// again, for their newer commits) or will be, or it failed less than
    /// `RETRY_AFTER` ago, or too many imports are waiting; and its status.
    /// (Its request is noted, for the next index's web server to import it
    /// again if it's wanted lately; see `try_carry_over`.)
    pub fn request(
        &self,
        cfg: &Config,
        tree_name: &str,
        rev: &str,
    ) -> Result<ImportStatus, &'static str> {
        let status = self.status(cfg, tree_name, rev);
        if status != ImportStatus::Unavailable {
            crate::try_carry_over::note_requested(cfg, tree_name, rev);
        }
        match status {
            ImportStatus::NotImported | ImportStatus::Failed { retry: true, .. } => {}
            ImportStatus::Imported { .. } if is_pull_request(rev) => {}
            ImportStatus::Unavailable => return Err("This tree can't import try pushes"),
            _ => return Ok(status),
        }
        self.enqueue(tree_name, &[rev.to_string()])?;
        Ok(self.status(cfg, tree_name, rev))
    }

    /// Ask for the spec pull requests `revs` (`SPEC/NUMBER`: those of a spec's
    /// summaries which aren't imported at their heads; see
    /// `spec_prs::pr_imports`) to be imported into the tree, all of them, as
    /// `request` would each, or none: if there are more than `MAX_BATCH`, or
    /// not enough room for them in the queue.  Returns how many it asked for (not
    /// those waiting or running already).
    pub fn request_all(
        &self,
        cfg: &Config,
        tree_name: &str,
        revs: &[String],
    ) -> Result<usize, &'static str> {
        if hook(cfg, tree_name).is_none() {
            return Err("This tree can't import try pushes");
        }
        if revs.iter().any(|rev| !is_pull_request(rev)) {
            return Err("Only spec pull requests are imported together");
        }
        if revs.len() > MAX_BATCH {
            return Err("Too many pull requests to import at once; import them from their pages");
        }
        let revs: Vec<String> = revs
            .iter()
            .filter(|rev| {
                matches!(
                    self.status(cfg, tree_name, rev),
                    ImportStatus::NotImported
                        | ImportStatus::Failed { retry: true, .. }
                        | ImportStatus::Imported { .. }
                )
            })
            .cloned()
            .collect();
        self.enqueue(tree_name, &revs)
    }

    /// Queue the imports of the try pushes `revs` (see `normalize_push`)
    /// which the previous index's web server had imported (spec pull
    /// requests, see `spec_prs::start`; and others, see
    /// `try_carry_over::restore`), after people's requests, in order, but
    /// those imported, waiting or running, or which failed less than
    /// `RETRY_AFTER` ago, however many there are; how many it queued.
    pub fn restore(&self, cfg: &Config, tree_name: &str, revs: &[String]) -> usize {
        if hook(cfg, tree_name).is_none() {
            return 0;
        }
        let revs: Vec<String> = revs
            .iter()
            .filter(|rev| {
                normalize_push(rev).as_deref() == Some(rev.as_str())
                    && matches!(
                        self.status(cfg, tree_name, rev),
                        ImportStatus::NotImported | ImportStatus::Failed { retry: true, .. }
                    )
            })
            .cloned()
            .collect();
        self.enqueue_jobs(tree_name, &revs, false).unwrap_or(0)
    }

    /// Queue the imports of `revs` into the tree, but those waiting or
    /// running, all of them or (if there isn't room for them) none; how many
    /// it queued.
    fn enqueue(&self, tree_name: &str, revs: &[String]) -> Result<usize, &'static str> {
        self.enqueue_jobs(tree_name, revs, true)
    }

    /// As `enqueue`, or without the queue's limits (unless `limited`).
    fn enqueue_jobs(
        &self,
        tree_name: &str,
        revs: &[String],
        limited: bool,
    ) -> Result<usize, &'static str> {
        let jobs = {
            let mut state = self.state.lock().unwrap();
            let requested: Vec<Job> = revs
                .iter()
                .map(|rev| Job {
                    tree: tree_name.to_string(),
                    rev: rev.to_string(),
                })
                .collect();
            // (A person's request for a restored import moves it before the
            // restored ones, with the request's others.)
            let promoted: Vec<Job> = match limited {
                true => requested
                    .iter()
                    .filter(|job| state.restored.contains(job))
                    .cloned()
                    .collect(),
                false => vec![],
            };
            for job in &promoted {
                state.restored.remove(job);
                state.queue.retain(|queued| queued != job);
            }
            let jobs: Vec<Job> = requested
                .into_iter()
                .filter(|job| {
                    !state.queue.contains(job)
                        && !state.running.iter().any(|(running, _, _)| running == job)
                })
                .collect();
            for pull_requests in [false, true] {
                // (The restored imports don't count, as people's requests go
                // before them.)
                let queued = state
                    .queue
                    .iter()
                    .filter(|job| {
                        is_pull_request(&job.rev) == pull_requests && !state.restored.contains(job)
                    })
                    .count();
                let asked = jobs
                    .iter()
                    .filter(|job| is_pull_request(&job.rev) == pull_requests)
                    .count();
                match pull_requests {
                    _ if !limited => {}
                    false if asked > 0 && queued + asked > MAX_QUEUED => {
                        return Err(
                            "Too many try pushes are waiting to be imported; try again later",
                        );
                    }
                    true if asked > 0 && queued + asked > MAX_QUEUED_PULL_REQUESTS => {
                        // (Put back what was promoted, as it was.)
                        for job in &promoted {
                            state.restored.insert(job.clone());
                            state.queue.push_back(job.clone());
                        }
                        return Err(
                            "Too many pull requests are waiting to be imported; try again later",
                        );
                    }
                    _ => {}
                }
            }
            // People's requests go before the restored imports, which go last;
            // among each, a tree's before those of trees of lower priorities
            // (see `try_import_priority`), the same priority's in order.
            for job in &jobs {
                state.failed.remove(job);
                let priority = |tree: &str| state.priorities.get(tree).copied().unwrap_or(0);
                let mine = priority(&job.tree);
                let restored_start = state
                    .queue
                    .iter()
                    .position(|queued| state.restored.contains(queued))
                    .unwrap_or(state.queue.len());
                let (start, end) = match limited {
                    true => (0, restored_start),
                    false => (restored_start, state.queue.len()),
                };
                let at = (start..end)
                    .find(|&i| priority(&state.queue[i].tree) < mine)
                    .unwrap_or(end);
                if !limited {
                    state.restored.insert(job.clone());
                }
                state.queue.insert(at, job.clone());
            }
            jobs.len() - promoted.iter().filter(|job| jobs.contains(job)).count()
        };
        self.queued.notify_all();
        Ok(jobs)
    }

    /// Set the step of the running `job`.
    fn set_step(&self, job: &Job, step: String) {
        let mut state = self.state.lock().unwrap();
        if let Some((_, _, running)) = state
            .running
            .iter_mut()
            .find(|(running, _, _)| running == job)
        {
            *running = step;
        } else if let Some((_, _, running)) = state
            .semantic_running
            .iter_mut()
            .find(|(running, _, _)| &running.job == job)
        {
            *running = step;
        }
    }

    /// Queue again the semantic analyses which an earlier server (ex: before
    /// a restart) left waiting, by their states' files (see
    /// `semantic_state_path`), in the trees which import try pushes; once.
    fn resume_semantic(&self, cfg: &Config) {
        let mut found: Vec<SemanticJob> = vec![];
        for tree in cfg.trees.keys().filter(|tree| hook(cfg, tree).is_some()) {
            let Some(history) = cfg.trees[tree].paths.history_path.as_ref() else {
                continue;
            };
            let root = Path::new(history).join("try-imports");
            // (`try-imports/REV.semantic`, or `try-imports/KIND/NUMBER.semantic`.)
            let mut dirs = vec![root.clone()];
            while let Some(dir) = dirs.pop() {
                let Ok(entries) = fs::read_dir(&dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        dirs.push(path);
                        continue;
                    }
                    let Some(rev) = path
                        .strip_prefix(&root)
                        .ok()
                        .and_then(|rel| rel.to_str())
                        .and_then(|rel| rel.strip_suffix(".semantic"))
                    else {
                        continue;
                    };
                    if normalize_push(rev).as_deref() != Some(rev)
                        || imported_head(cfg, tree, rev).is_none()
                    {
                        continue;
                    }
                    found.push(SemanticJob {
                        job: Job {
                            tree: tree.clone(),
                            rev: rev.to_string(),
                        },
                        tus: fs::read_to_string(&path)
                            .ok()
                            .and_then(|state| parse_semantic_tus(&state)),
                        queued: Instant::now(),
                        lane: Lane::Main,
                    });
                }
            }
        }
        let mut state = self.state.lock().unwrap();
        for job in found {
            if !state
                .semantic_queue
                .iter()
                .any(|queued| queued.job == job.job)
            {
                state.semantic_queue.push(job);
            }
        }
    }

    /// Perform the imports as they're asked for, forever, as one of the
    /// `threads` threads running this, starting each when it can (see
    /// `next_job`), and after each which succeeds, `precompute` (tree, push)
    /// what its pages show which takes long to compute (ex: its canvas and
    /// its slicing; see the web-server's `precompute_try_push`), before its
    /// status says it's imported (as `Running` until then, with the step
    /// `PRECOMPUTING`).  Failing to precompute only means its pages compute
    /// it when asked.
    pub fn run(&self, cfg: &Config, precompute: &dyn Fn(&str, &str)) {
        // (Once, those an earlier server left waiting.)
        let resume = {
            let mut state = self.state.lock().unwrap();
            if state.priorities.is_empty() {
                state.priorities = cfg
                    .trees
                    .keys()
                    .map(|tree| (tree.clone(), try_import_priority(cfg, tree)))
                    .collect();
            }
            !std::mem::replace(&mut state.resumed, true)
        };
        if resume {
            self.resume_semantic(cfg);
        }
        loop {
            // (A history phase's job, or else a semantic analysis; see
            // `Phase`.)
            let (job, semantic) = {
                let mut state = self.state.lock().unwrap();
                loop {
                    // (Into a history, in the order they were asked for; see
                    // `next_job`.)
                    let next = {
                        let running: Vec<&Job> =
                            state.running.iter().map(|(job, _, _)| job).collect();
                        let analyzing: Vec<&Job> = state
                            .semantic_running
                            .iter()
                            .map(|(semantic, _, _)| &semantic.job)
                            .collect();
                        next_job(
                            &state.queue,
                            &running,
                            &analyzing,
                            &|tree| history_key(cfg, tree),
                            &|tree| try_workers(cfg, tree),
                        )
                    };
                    if let Some(job) = next.and_then(|index| state.queue.remove(index)) {
                        state.restored.remove(&job);
                        // (Its semantic analysis waiting, if any, is of the
                        // head this import replaces; its history phase leaves
                        // its own.)
                        state.semantic_queue.retain(|semantic| semantic.job != job);
                        state
                            .running
                            .push((job.clone(), Instant::now(), String::new()));
                        break (job, None);
                    }
                    let next = {
                        let running: Vec<&SemanticJob> = state
                            .semantic_running
                            .iter()
                            .map(|(job, _, _)| job)
                            .collect();
                        next_semantic(&state.semantic_queue, &running, &|tree| {
                            semantic_workers(cfg, tree)
                        })
                    };
                    if let Some((index, lane)) = next {
                        let mut semantic = state.semantic_queue.remove(index);
                        semantic.lane = lane;
                        state.semantic_running.push((
                            semantic.clone(),
                            Instant::now(),
                            String::new(),
                        ));
                        break (semantic.job.clone(), Some(semantic));
                    }
                    state = self.queued.wait(state).unwrap();
                }
            };
            let (result, deferred) = match &semantic {
                Some(semantic) => match self.analyze(cfg, semantic) {
                    Ok(deferred) => (Ok(()), deferred),
                    Err(message) => (Err(message), false),
                },
                None => (self.import(cfg, &job), false),
            };
            // (A semantic analysis which deferred itself, having found the
            // costs: queued again, as it was, with its tree's waiting ones'
            // costs read again; see `DEFERRED`.)
            if let (Some(semantic), true) = (&semantic, deferred) {
                let mut state = self.state.lock().unwrap();
                state
                    .semantic_running
                    .retain(|(running, _, _)| running.job != job);
                state.semantic_queue.push(semantic.clone());
                for queued in state
                    .semantic_queue
                    .iter_mut()
                    .filter(|queued| queued.job.tree == job.tree)
                {
                    if let Some(tus) = semantic_state_path(cfg, &queued.job.tree, &queued.job.rev)
                        .and_then(|path| fs::read_to_string(path).ok())
                        .map(|state| parse_semantic_tus(&state))
                    {
                        queued.tus = tus;
                    }
                }
                drop(state);
                self.queued.notify_all();
                continue;
            }
            // (A history phase which left its semantic analysis for later:
            // queued, and its pages precomputed after it.)
            let left = match (&semantic, &result) {
                (None, Ok(())) => semantic_state_path(cfg, &job.tree, &job.rev)
                    .and_then(|path| fs::read_to_string(path).ok())
                    .map(|state| parse_semantic_tus(&state)),
                _ => None,
            };
            if let Some(tus) = left {
                let mut state = self.state.lock().unwrap();
                state.running.retain(|(running, _, _)| *running != job);
                state.semantic_queue.push(SemanticJob {
                    job: job.clone(),
                    tus,
                    queued: Instant::now(),
                    lane: Lane::Main,
                });
                drop(state);
                self.queued.notify_all();
                continue;
            }
            if result.is_ok() {
                self.set_step(&job, PRECOMPUTING.to_string());
                let started = Instant::now();
                precompute(&job.tree, &job.rev);
                if let Some(log_path) = import_log_path(cfg, &job.tree, &job.rev) {
                    append_to_log(
                        &log_path,
                        &format!(
                            "try-import: precomputed its pages' canvas and dataflow in {:.1} s",
                            started.elapsed().as_secs_f64()
                        ),
                    );
                }
            }
            {
                let mut state = self.state.lock().unwrap();
                state.running.retain(|(running, _, _)| *running != job);
                state
                    .semantic_running
                    .retain(|(running, _, _)| running.job != job);
                match (result, semantic.is_some()) {
                    (Ok(()), _) => {}
                    // (A semantic analysis's failure leaves the push imported,
                    // its log saying why; see `semantic_failure`.)
                    (Err(message), true) => eprintln!(
                        "The semantic analysis of try push {} in {} failed: {}",
                        job.rev, job.tree, message
                    ),
                    (Err(message), false) => {
                        eprintln!(
                            "Importing try push {} into {} failed: {}",
                            job.rev, job.tree, message
                        );
                        state.failed.insert(job, (message, Instant::now()));
                    }
                }
            }
            // (The next ones may start now.)
            self.queued.notify_all();
        }
    }

    /// Run the tree's hook for the job's history phase (see `Phase`), or the
    /// whole import if it doesn't take phases, until it's done or
    /// `TIME_LIMIT`.  (`run` precomputes its pages' data after it, or after
    /// its semantic phase, if it left one.)
    fn import(&self, cfg: &Config, job: &Job) -> Result<(), String> {
        // (The state its previous import left, if its semantic analysis
        // didn't run, isn't this import's, whose history phase may leave
        // none, ex: if its stack no longer rebases.)
        if let Some(path) = semantic_state_path(cfg, &job.tree, &job.rev) {
            let _ = fs::remove_file(path);
        }
        self.run_phase(cfg, job, Phase::History, &|| TIME_LIMIT, Lane::Main)?;
        if imported_head(cfg, &job.tree, &job.rev).is_none() {
            return Err("The import finished, but the history doesn't have the push".to_string());
        }
        Ok(())
    }

    /// Run the tree's hook for the `semantic` job's semantic phase (see
    /// `Phase`), its output after the history phase's in the import's log,
    /// until it's done or its `semantic_time_limit`, after which its state is
    /// gone, and if it failed, the log says why (see `semantic_failure`);
    /// or, if it deferred itself (see `DEFERRED`), true, its state kept.
    fn analyze(&self, cfg: &Config, semantic: &SemanticJob) -> Result<bool, String> {
        let job = &semantic.job;
        let state_path = semantic_state_path(cfg, &job.tree, &job.rev);
        let result = self.run_phase(
            cfg,
            job,
            Phase::Semantic,
            &|| revised_time_limit(semantic.tus, state_path.as_deref()),
            semantic.lane,
        );
        if let Some(path) = semantic_state_path(cfg, &job.tree, &job.rev) {
            // (Kept, without its `DEFERRED=`, if it deferred itself, which
            // only one whose cost wasn't known, or is higher now, can.)
            if let (Ok(()), Ok(state)) = (&result, fs::read_to_string(&path)) {
                if let Some(kept) = undeferred_state(&state) {
                    if may_defer(semantic.tus, parse_semantic_tus(&kept))
                        && fs::write(&path, &kept).is_ok()
                    {
                        return Ok(true);
                    }
                    let _ = fs::remove_file(&path);
                    let message =
                        "It deferred its semantic analysis, whose cost was known and no higher"
                            .to_string();
                    if let Some(log_path) = import_log_path(cfg, &job.tree, &job.rev) {
                        append_to_log(&log_path, &format!("ERROR: {}", message));
                    }
                    return Err(message);
                }
            }
            let _ = fs::remove_file(path);
        }
        if let (Err(message), Some(log_path)) = (&result, import_log_path(cfg, &job.tree, &job.rev))
        {
            append_to_log(&log_path, &format!("ERROR: {}", message));
        }
        result.map(|()| false)
    }

    /// Run the tree's hook for `phase` of the job's import, until it's done or
    /// `time_limit`.
    fn run_phase(
        &self,
        cfg: &Config,
        job: &Job,
        phase: Phase,
        time_limit: &dyn Fn() -> Duration,
        lane: Lane,
    ) -> Result<(), String> {
        let tree_config = cfg.trees.get(&job.tree).ok_or("No such tree")?;
        let hook = hook(cfg, &job.tree).ok_or("The tree can't import try pushes")?;
        let history_root = tree_config
            .paths
            .history_path
            .as_ref()
            .ok_or("The tree has no history")?;
        // (A spec's pull request's, `SPEC/NUMBER`, in its spec's directory.)
        let log_path = Path::new(history_root)
            .join("try-imports")
            .join(format!("{}.log", job.rev));
        fs::create_dir_all(log_path.parent().unwrap()).map_err(|e| e.to_string())?;
        let max_revisions = MAX_REVISIONS.to_string();
        // (As many workspaces for semantic analyses as run at a time: the
        // semantic queue's, or whole imports' for hooks without phases.)
        // (And the small lane's; see `Lane`.)
        let workers = match phase {
            Phase::History => try_workers(cfg, &job.tree),
            Phase::Semantic => semantic_workers(cfg, &job.tree) + 1,
        }
        .to_string();
        let lock_path = Path::new(history_root)
            .join("try-imports")
            .join("history.lock");
        let small_tus = SMALL_SEMANTIC_TUS.to_string();
        let state_path = semantic_state_path(cfg, &job.tree, &job.rev)
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        let envs: Vec<(&str, &str)> = vec![
            ("MOZSEARCH_PATH", &cfg.mozsearch_path),
            ("CONFIG_REPO", &cfg.config_repo_path),
            ("TREE_NAME", &job.tree),
            (
                "GIT_ROOT",
                tree_config.paths.git_path.as_deref().unwrap_or_default(),
            ),
            ("HISTORY_ROOT", history_root),
            (
                "GIT_BRANCH",
                tree_config.paths.git_branch.as_deref().unwrap_or("HEAD"),
            ),
            // (For the semantic analysis of the push; see `try_delta`.)
            ("CONFIG_FILE", &cfg.config_file),
            ("INDEX_ROOT", &tree_config.paths.index_path),
            ("FILES_ROOT", &tree_config.paths.files_path),
            ("OBJDIR", &tree_config.paths.objdir_path),
            ("MAX_REVISIONS", &max_revisions),
            // (Which hooks of imports which can run beside others lock for
            // their steps which can't; see the module's comment.)
            ("TRY_IMPORT_LOCK", lock_path.to_str().unwrap_or_default()),
            // (How many of the tree's try pushes' imports run at a time, ex:
            // for as many semantic analyses' workspaces; see `try_workers`.)
            ("TRY_IMPORT_WORKERS", &workers),
            // (Which phase; see `Phase`.)
            ("TRY_IMPORT_PHASE", phase.name()),
            // (And a semantic analysis's lane, the most a small one compiles,
            // and its state, which its hook revises its cost in; see
            // `Lane` and `DEFERRED`.)
            ("TRY_SEMANTIC_LANE", lane.name()),
            ("TRY_SEMANTIC_SMALL_TUS", &small_tus),
            ("TRY_SEMANTIC_STATE", &state_path),
        ];
        run_hook(
            &hook,
            &[&job.rev],
            &envs,
            &log_path,
            time_limit,
            phase == Phase::Semantic,
            &mut |step| self.set_step(job, step),
        )
    }
}

/// Run a tree's hook (ex: `import-try`) with `args` and `envs`, at a lower
/// priority than the server's (`nice`) and in its own process group, with
/// its output in `log_path` (after what's there, if `append`), until it's
/// done or `time_limit` (when it and what it runs are killed), telling `step`
/// its output's last line every second.  Its error is its output's last
/// lines, if it fails.  Its log ends with how long it took and what it used
/// (see `HookUsage`).
pub fn run_hook(
    hook: &Path,
    args: &[&str],
    envs: &[(&str, &str)],
    log_path: &Path,
    time_limit: &dyn Fn() -> Duration,
    append: bool,
    step: &mut dyn FnMut(String),
) -> Result<(), String> {
    let log = match append {
        true => fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path),
        false => fs::File::create(log_path),
    }
    .map_err(|e| e.to_string())?;
    // (From what it writes, not what the log has before it.)
    let mut follower = StepFollower {
        offset: log.metadata().map(|meta| meta.len()).unwrap_or(0),
        ..StepFollower::default()
    };
    let mut command = Command::new("nice");
    command.arg("-n10").arg(hook).args(args);
    for (name, value) in envs {
        command.env(name, value);
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(|e| e.to_string())?)
        .stderr(log)
        .process_group(0)
        .spawn()
        .map_err(|e| format!("Couldn't run {}: {}", hook.display(), e))?;
    let started = Instant::now();
    let (status, usage) = loop {
        if let Some(exited) = try_wait_with_usage(&child).map_err(|e| e.to_string())? {
            break exited;
        }
        // (Asked each time: a semantic analysis's grows with its revised
        // cost; see `revised_time_limit`.)
        let limit = time_limit();
        if started.elapsed() > limit {
            // (The hook's process group, with what it runs.)
            let _ = Command::new("kill")
                .args(["-TERM", "--", &format!("-{}", child.id())])
                .status();
            let _ = child.wait();
            return Err(format!(
                "It took longer than {} minutes",
                limit.as_secs() / 60
            ));
        }
        step(follower.update(log_path));
        std::thread::sleep(Duration::from_secs(1));
    };
    // (Its error is from before the usage line.)
    let result = match status.success() {
        true => Ok(()),
        false => Err(last_lines(log_path, 12)),
    };
    append_to_log(log_path, &usage.describe(started.elapsed()));
    result
}

/// What a running hook is doing, for its import's status (see `run_hook`):
/// by its log's lines, as they're written, its last step (the hooks' and
/// the scripts' they run say when each starts: `Performing NAME step ...`;
/// ex: `semantic::build-analysis`), with its latest progress since (lines
/// `Progress: ...`; ex: compile.py's translation units compiled), or else
/// its last line, rather than its last line, whatever wrote it (ex: a
/// compiler's error, which a build of thousands of translation units has
/// some of).
#[derive(Default)]
struct StepFollower {
    /// How much of the log it has read.
    offset: u64,
    /// The last line's start, if it isn't whole yet.
    partial: String,
    step: Option<String>,
    progress: Option<String>,
    last: String,
}

/// How much of a log `StepFollower` reads at a time, at most: beyond it, it
/// reads the latest (missing the steps before).
const STEP_FOLLOWER_READ: u64 = 1 << 20;

impl StepFollower {
    /// Read what was written to `path` since, and say what the hook's doing.
    fn update(&mut self, path: &Path) -> String {
        if let Ok(mut file) = fs::File::open(path) {
            let len = file.metadata().map(|meta| meta.len()).unwrap_or(0);
            if len < self.offset {
                // (Written anew.)
                self.offset = 0;
                self.partial.clear();
            }
            if len - self.offset > STEP_FOLLOWER_READ {
                self.offset = len - STEP_FOLLOWER_READ;
                self.partial.clear();
            }
            let mut bytes = vec![];
            if file.seek(SeekFrom::Start(self.offset)).is_ok()
                && file.read_to_end(&mut bytes).is_ok()
            {
                self.offset += bytes.len() as u64;
                let text = std::mem::take(&mut self.partial) + &String::from_utf8_lossy(&bytes);
                let mut lines: Vec<&str> = text.split('\n').collect();
                self.partial = lines.pop().unwrap_or("").to_string();
                for line in lines {
                    self.line(line);
                }
            }
        }
        self.describe()
    }

    fn line(&mut self, line: &str) {
        let line = line.trim_end();
        if line.trim().is_empty() {
            return;
        }
        if let Some(rest) = line.strip_prefix("Performing ") {
            if let Some((name, after)) = rest.split_once(' ') {
                if after.starts_with("step") {
                    self.step = Some(name.to_string());
                    self.progress = None;
                }
            }
        } else if let Some(progress) = line.strip_prefix("Progress: ") {
            self.progress = Some(progress.to_string());
        }
        self.last = line.to_string();
    }

    fn describe(&self) -> String {
        match (&self.step, &self.progress) {
            (Some(step), Some(progress)) => format!("{}: {}", step, progress),
            (Some(step), None) => step.clone(),
            (None, _) => self.last.clone(),
        }
    }
}

/// What a hook's processes used (from wait4, which counts the processes it
/// waited for, and theirs, and so on).
#[derive(Debug, PartialEq)]
struct HookUsage {
    user_seconds: f64,
    system_seconds: f64,
    /// The biggest of its processes' peak resident memory.
    max_rss_bytes: u64,
}

impl HookUsage {
    fn describe(&self, wall: Duration) -> String {
        let wall = wall.as_secs_f64();
        let cpu = self.user_seconds + self.system_seconds;
        format!(
            "try-import: the hook took {:.0} s, using {:.0} CPU seconds ({:.0} user, {:.0} \
             system; {:.1} cores on average), and its biggest process peaked at {:.1} GB",
            wall,
            cpu,
            self.user_seconds,
            self.system_seconds,
            if wall > 0.0 { cpu / wall } else { 0.0 },
            self.max_rss_bytes as f64 / 1e9
        )
    }
}

/// The child's exit status and usage, if it has exited (reaping it, so it
/// mustn't be waited for again).
fn try_wait_with_usage(
    child: &std::process::Child,
) -> std::io::Result<Option<(std::process::ExitStatus, HookUsage)>> {
    let mut status = 0;
    // SAFETY: rusage is plain data, which wait4 fills in.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    let pid = unsafe { libc::wait4(child.id() as i32, &mut status, libc::WNOHANG, &mut usage) };
    if pid < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if pid == 0 {
        return Ok(None);
    }
    let seconds = |time: libc::timeval| time.tv_sec as f64 + time.tv_usec as f64 / 1e6;
    Ok(Some((
        std::process::ExitStatus::from_raw(status),
        HookUsage {
            user_seconds: seconds(usage.ru_utime),
            system_seconds: seconds(usage.ru_stime),
            // (In kilobytes, on Linux.)
            max_rss_bytes: usage.ru_maxrss.max(0) as u64 * 1024,
        },
    )))
}

/// Add a line to an import's log (after its hook is done).
fn append_to_log(log_path: &Path, line: &str) {
    if let Ok(mut log) = fs::OpenOptions::new().append(true).open(log_path) {
        let _ = writeln!(log, "{}", line);
    }
}

/// Why the imported try push `rev` has no semantic analysis, if its import's
/// failed (see the module's comment).
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct SemanticFailure {
    /// The step it failed in (the last one it started).
    pub step: String,
    /// Its error: its last "ERROR: " line after the step started (the hook's
    /// own messages), or else its last error line from what the step ran (ex:
    /// a Python exception's, or git's "error: " or "fatal: " lines).
    pub error: Option<String>,
    /// The files whose changes conflicted in the step, if it rebased the push
    /// (see scripts/rebase-try-push.sh).
    pub conflicts: Vec<String>,
    /// The commit whose changes conflicted, as its hash and summary, if the
    /// rebase said (it applies the push's commits one at a time).
    #[serde(default)]
    pub conflicting_commit: Option<String>,
    /// Whether the rebase found that all of the push's commits have landed
    /// (but those selecting try's tasks), so there's nothing to analyze.
    #[serde(default)]
    pub all_landed: bool,
}

/// Why the imported try push `rev` has no semantic analysis, from its
/// import's log, if its import tried one (see `SemanticFailure`).  (The caller
/// knows whether it has one; see `try_delta`.)
pub fn semantic_failure(cfg: &Config, tree_name: &str, rev: &str) -> Option<SemanticFailure> {
    parse_semantic_failure(&import_log(cfg, tree_name, rev)?)
}

/// Where the try push `rev`'s import's log is (see `TryImports::import`).
fn import_log_path(cfg: &Config, tree_name: &str, rev: &str) -> Option<PathBuf> {
    let history = cfg.trees.get(tree_name)?.paths.history_path.as_ref()?;
    Some(
        Path::new(history)
            .join("try-imports")
            .join(format!("{}.log", rev)),
    )
}

/// The imported try push `rev`'s import's log, if it's there.
fn import_log(cfg: &Config, tree_name: &str, rev: &str) -> Option<String> {
    let log = fs::read(import_log_path(cfg, tree_name, rev)?).ok()?;
    Some(String::from_utf8_lossy(&log).into_owned())
}

/// The commits an import's log says landed (see `LandedCommit`), without
/// their summaries.
fn parse_landed(log: &str) -> Vec<LandedCommit> {
    let mut landed: Vec<LandedCommit> = vec![];
    for line in log.lines() {
        let Some(rest) = line.strip_prefix("Landed: ") else {
            continue;
        };
        let mut words = rest.split_whitespace();
        let (Some(rev), Some("as"), Some(as_rev)) = (words.next(), words.next(), words.next())
        else {
            continue;
        };
        if landed.iter().any(|known| known.rev == rev) {
            continue;
        }
        landed.push(LandedCommit {
            rev: rev.to_string(),
            landed: as_rev.to_string(),
            same_changes: rest.ends_with("(the same changes)"),
            summary: String::new(),
            rev_summary: String::new(),
        });
    }
    landed
}

/// `semantic_failure` for an import's log.
fn parse_semantic_failure(log: &str) -> Option<SemanticFailure> {
    const STEP: &str = "Performing semantic::";
    // (Without the shell's traces of the commands, ex: of the step's echo.)
    let lines: Vec<&str> = log.lines().filter(|line| !line.starts_with('+')).collect();
    let start = lines.iter().rposition(|line| line.starts_with(STEP))?;
    let step = lines[start][STEP.len()..]
        .split(" step")
        .next()
        .unwrap_or_default()
        .to_string();
    // (Until the import's next step, if any: ex: after a failed rebase, its
    // history's import, of the push as it is.)
    let after = &lines[start + 1..];
    let after = match after
        .iter()
        .position(|line| line.starts_with("Performing try-import::"))
    {
        Some(end) => &after[..end],
        None => after,
    };
    let is_exception = |line: &str| {
        line.split_once(": ").is_some_and(|(name, _)| {
            !name.contains(char::is_whitespace)
                && (name.ends_with("Error") || name.ends_with("Exception"))
        })
    };
    let error = after
        .iter()
        .rev()
        .find_map(|line| line.strip_prefix("ERROR: "))
        .or_else(|| {
            after.iter().rev().copied().find(|line| {
                is_exception(line) || line.starts_with("error: ") || line.starts_with("fatal: ")
            })
        })
        .map(|error| error.trim().to_string());
    let mut conflicts: Vec<String> = vec![];
    let conflicting_commit = after
        .iter()
        .rev()
        .find_map(|line| line.strip_prefix("Conflicting commit: "))
        .map(|commit| commit.trim().to_string());
    let all_landed = after
        .iter()
        .any(|line| line.trim() == "All of the push's commits have landed.");
    for line in after {
        // (git apply's, for an hg push's commits, or a spec's pull request's
        // hook's, from build-spec-pr; see `spec_forest::pull_request_commits`.)
        let file = line
            .strip_prefix("Applied patch to '")
            .and_then(|rest| rest.strip_suffix("' with conflicts."))
            .or_else(|| {
                line.strip_prefix("error: ")
                    .and_then(|rest| rest.strip_suffix(": patch does not apply"))
            })
            .or_else(|| line.strip_prefix("Conflicting file: "));
        if let Some(file) = file
            && !conflicts.iter().any(|known| known == file)
        {
            conflicts.push(file.to_string());
        }
    }
    Some(SemanticFailure {
        step,
        error,
        conflicts,
        conflicting_commit,
        all_landed,
    })
}

/// The last `n` non-empty lines of a log (of its last 8 KiB).
fn last_lines(path: &Path, n: usize) -> String {
    let mut text = String::new();
    if let Ok(mut file) = fs::File::open(path) {
        let len = file.metadata().map(|meta| meta.len()).unwrap_or(0);
        let _ = file.seek(SeekFrom::Start(len.saturating_sub(8192)));
        let mut bytes = vec![];
        let _ = file.read_to_end(&mut bytes);
        text = String::from_utf8_lossy(&bytes).into_owned();
    }
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A hook's log ends with what its processes used, theirs included (ex:
    /// awk's, run by the shell the hook runs), after its error's lines.
    #[test]
    fn test_run_hook_usage() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("try-import-usage-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let hook = dir.join("hook");
        let log = dir.join("log");
        fs::write(
            &hook,
            "#!/bin/sh\n\
             echo started\n\
             sh -c 'awk \"BEGIN { s = sprintf(\\\"%80000000s\\\", \\\"\\\"); \
             for (i = 0; i < 2000000; i++) n += i }\"'\n\
             echo \"ERROR: it failed\"\n\
             exit \"$1\"\n",
        )
        .unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        for code in ["0", "1"] {
            let result = run_hook(
                &hook,
                &[code],
                &[],
                &log,
                &|| TIME_LIMIT,
                false,
                &mut |_| {},
            );
            let text = fs::read_to_string(&log).unwrap();
            let last = text.lines().last().unwrap();
            assert!(last.starts_with("try-import: the hook took "), "{}", last);
            let gb: f64 = last
                .rsplit(' ')
                .nth(1)
                .and_then(|gb| gb.parse().ok())
                .unwrap();
            assert!(gb >= 0.08, "awk's 80 MB string counts: {}", last);
            let cpu: f64 = last
                .split("using ")
                .nth(1)
                .and_then(|rest| rest.split(' ').next())
                .and_then(|cpu| cpu.parse().ok())
                .unwrap();
            assert!(cpu >= 0.0);
            match code {
                "0" => assert_eq!(result, Ok(())),
                _ => {
                    let error = result.unwrap_err();
                    assert!(error.ends_with("ERROR: it failed"), "{}", error);
                }
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_can_start() {
        // (Spec pull requests' imports run beside each other, up to `WORKERS`.)
        assert!(can_start("dom/1", &[], 1));
        assert!(can_start("dom/1", &["dom/2", "html/3"], 1));
        let full: Vec<String> = (0..WORKERS).map(|i| format!("dom/{}", i + 2)).collect();
        let full: Vec<&str> = full.iter().map(String::as_str).collect();
        assert!(!can_start("dom/1", &full, 1));
        // (Try pushes' imports run alone, by default.)
        assert!(can_start("0123456789ab", &[], 1));
        assert!(!can_start("0123456789ab", &["dom/2"], 1));
        assert!(!can_start("dom/1", &["0123456789ab"], 1));
        assert!(!can_start("0123456789ab", &["fedcba987654"], 1));
        // (Or beside fewer than the tree's `try_import_workers` others, try
        // pushes'.)
        assert!(can_start("0123456789ab", &["fedcba987654"], 3));
        assert!(can_start(
            "0123456789ab",
            &["fedcba987654", "abcdefabcdef"],
            3
        ));
        assert!(!can_start(
            "0123456789ab",
            &["fedcba987654", "abcdefabcdef", "a1b2c3d4e5f6"],
            3
        ));
        assert!(!can_start("0123456789ab", &["dom/2"], 3));
        assert!(!can_start("dom/1", &["0123456789ab"], 3));
    }

    fn job(tree: &str, rev: &str) -> Job {
        Job {
            tree: tree.to_string(),
            rev: rev.to_string(),
        }
    }

    /// Each history takes its own writers: imports into other histories run
    /// beside each other, and into a history, they start in the order they
    /// were asked for.  (firefox-disco and firefox-try share a history.)
    /// Semantic analyses start the cheapest first (unknown costs last), but
    /// those which have waited `SEMANTIC_AGING` first, and as many at a time
    /// as their trees allow; and their time limits by their costs.
    #[test]
    fn test_next_semantic() {
        let now = Instant::now();
        let semantic = |tree: &str, rev: &str, tus: Option<u64>, waited: u64| SemanticJob {
            job: Job {
                tree: tree.to_string(),
                rev: rev.to_string(),
            },
            tus,
            queued: now - Duration::from_secs(waited),
            lane: Lane::Main,
        };
        let queue = vec![
            semantic("try", "big", Some(3300), 60),
            semantic("try", "unknown", None, 120),
            semantic("try", "small", Some(14), 10),
            semantic("try", "mid", Some(83), 30),
        ];
        let order: Vec<&str> = semantic_order(&queue)
            .into_iter()
            .map(|index| queue[index].job.rev.as_str())
            .collect();
        assert_eq!(order, vec!["small", "mid", "big", "unknown"]);
        let one = |_: &str| 1;
        assert_eq!(next_semantic(&queue, &[], &one), Some((2, Lane::Main)));
        // (One at a time in a tree, by default, and beside it, a small one in
        // the small lane; see `Lane`.)
        let running = semantic("try", "running", Some(3300), 0);
        assert_eq!(
            next_semantic(&queue, &[&running], &one),
            Some((2, Lane::Small))
        );
        let small = SemanticJob {
            lane: Lane::Small,
            ..semantic("try", "small-running", Some(5), 0)
        };
        assert_eq!(next_semantic(&queue, &[&running, &small], &one), None);
        // (Not a big one, nor one whose cost isn't known.)
        let big = vec![
            semantic("try", "big", Some(3300), 60),
            semantic("try", "unknown", None, 120),
        ];
        assert_eq!(next_semantic(&big, &[&running], &one), None);
        // (The main lane, once the small lane's is the only one running.)
        assert_eq!(next_semantic(&big, &[&small], &one), Some((0, Lane::Main)));
        let other = semantic("other", "running", Some(1), 0);
        assert_eq!(
            next_semantic(&queue, &[&other], &one),
            Some((2, Lane::Main))
        );
        // (One which has waited `SEMANTIC_AGING` goes first, the
        // longest-waiting first.)
        let aged = vec![
            semantic("try", "small", Some(14), 10),
            semantic("try", "big", Some(3300), SEMANTIC_AGING.as_secs() + 60),
            semantic("try", "bigger", Some(9000), SEMANTIC_AGING.as_secs() + 600),
        ];
        assert_eq!(semantic_order(&aged), vec![2, 1, 0]);

        let mut state = State::default();
        state.semantic_queue = queue;
        state.semantic_running.push((running, now, String::new()));
        let job = |rev: &str| Job {
            tree: "try".to_string(),
            rev: rev.to_string(),
        };
        assert_eq!(
            semantic_ahead(&state, &job("small")),
            Some(1),
            "(the running one)"
        );
        assert_eq!(semantic_ahead(&state, &job("big")), Some(3));
        assert_eq!(semantic_ahead(&state, &job("nothing")), None);

        assert_eq!(semantic_time_limit(Some(14)), TIME_LIMIT);
        assert_eq!(
            semantic_time_limit(Some(3300)),
            Duration::from_secs(20 * 60 + 6600)
        );
        assert_eq!(semantic_time_limit(None), TIME_LIMIT * 3);
        assert_eq!(
            parse_semantic_tus("REBASED=abc\nALSO_REBASED=''\nTUS=3271\n"),
            Some(3271)
        );
        assert_eq!(parse_semantic_tus("REBASED=abc\nTUS=''\n"), None);
        // A deferred analysis's state, kept without its `DEFERRED` line.
        assert_eq!(
            undeferred_state("REBASED=abc\nTUS=12\nDEFERRED=1\n").as_deref(),
            Some("REBASED=abc\nTUS=12\n")
        );
        assert_eq!(undeferred_state("REBASED=abc\nTUS=12\n"), None);
        // (Only if its cost wasn't known, or is higher now.)
        assert!(may_defer(None, Some(12)));
        assert!(may_defer(None, None));
        assert!(may_defer(Some(345), Some(3365)));
        assert!(!may_defer(Some(345), Some(345)));
        assert!(!may_defer(Some(345), None));
        // (A running analysis's limit grows with its revised cost.)
        let dir = std::env::temp_dir().join(format!("try-import-limit-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let state = dir.join("push.semantic");
        fs::write(&state, "REBASED=abc\nALSO_REBASED=''\nTUS=3365\n").unwrap();
        assert_eq!(
            revised_time_limit(Some(345), Some(&state)),
            semantic_time_limit(Some(3365))
        );
        assert_eq!(
            revised_time_limit(Some(345), None),
            semantic_time_limit(Some(345))
        );
        assert_eq!(
            revised_time_limit(None, Some(&state)),
            semantic_time_limit(Some(3365))
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_next_job() {
        let history_of = |tree: &str| match tree {
            "firefox-disco" | "firefox-try" => "firefox-shared".to_string(),
            tree => tree.to_string(),
        };
        let queue = |jobs: &[Job]| jobs.iter().cloned().collect::<VecDeque<Job>>();
        // (One try push's import at a time; see test_next_job_try_workers.)
        let next = |queued: &[Job], running: &[Job]| {
            let running: Vec<&Job> = running.iter().collect();
            next_job(&queue(queued), &running, &[], &history_of, &|_| 1)
        };
        let push = job("firefox-try", "0123456789ab");
        let specs: Vec<Job> = (0..WORKERS)
            .map(|i| job("wubspecs", &format!("html/{}", i)))
            .collect();
        // A try push's import beside a spec's full set of pull requests'.
        assert_eq!(next(std::slice::from_ref(&push), &specs), Some(0));
        // But not beside another import into its history.
        let other = job("firefox-disco", "fedcba987654");
        assert_eq!(
            next(std::slice::from_ref(&push), std::slice::from_ref(&other)),
            None
        );
        // A spec pull request's after it, beside it.
        assert_eq!(
            next(
                &[push.clone(), job("wubspecs", "dom/1")],
                std::slice::from_ref(&other)
            ),
            Some(1)
        );
        // Into a history, those after one which can't start wait for it.
        let wub_push = job("wubspecs", "abcdefabcdef");
        assert_eq!(
            next(
                &[wub_push, job("wubspecs", "dom/2")],
                &[job("wubspecs", "dom/1")]
            ),
            None
        );
        assert_eq!(next(&[], &[]), None);
        // Not one whose push's semantic analysis is running, which the others
        // don't wait for.
        let analyzed = job("mozsearch-disco", "github/7");
        let after = job("mozsearch-disco", "github/8");
        let queued = queue(&[analyzed.clone(), after.clone()]);
        assert_eq!(
            next_job(&queued, &[], &[&analyzed], &history_of, &|_| 1),
            Some(1)
        );
        assert_eq!(
            next_job(&queued, &[], &[&after], &history_of, &|_| 1),
            Some(0)
        );
    }

    /// A tree whose `try_import_workers` allows it runs several of its try
    /// pushes' imports at a time, and those after them wait.
    #[test]
    fn test_next_job_try_workers() {
        let queue = |jobs: &[Job]| jobs.iter().cloned().collect::<VecDeque<Job>>();
        let next = |queued: &[Job], running: &[Job]| {
            let running: Vec<&Job> = running.iter().collect();
            next_job(
                &queue(queued),
                &running,
                &[],
                &|tree: &str| tree.to_string(),
                &|tree: &str| {
                    if tree == "firefox-try" { 3 } else { 1 }
                },
            )
        };
        let pushes: Vec<Job> = [
            "0123456789ab",
            "fedcba987654",
            "abcdefabcdef",
            "a1b2c3d4e5f6",
        ]
        .iter()
        .map(|rev| job("firefox-try", rev))
        .collect();
        assert_eq!(next(&pushes[2..], &pushes[..2]), Some(0));
        assert_eq!(next(&pushes[3..], &pushes[..3]), None);
        // (Another tree's alone, by default.)
        let other = [job("other", "0123456789ab"), job("other", "fedcba987654")];
        assert_eq!(next(&other[1..], &other[..1]), None);
    }

    /// People's requests go before the restored imports (and move theirs
    /// before them), which don't count toward the queue's limits.
    #[test]
    fn test_queue_priorities() {
        // (A tree of a higher priority's imports go before a lower one's,
        // among people's requests and among restored imports, which still go
        // after people's requests; the same priority's in order.)
        let imports = TryImports::default();
        imports.state.lock().unwrap().priorities =
            [("phabricator".to_string(), 10)].into_iter().collect();
        let order = || {
            let state = imports.state.lock().unwrap();
            state
                .queue
                .iter()
                .map(|job| format!("{}:{}", job.tree, job.rev))
                .collect::<Vec<_>>()
        };
        let revs = |revs: &[&str]| revs.iter().map(|rev| rev.to_string()).collect::<Vec<_>>();
        imports
            .enqueue_jobs(
                "firefox-try",
                &revs(&["aaaaaaaaaaaa", "bbbbbbbbbbbb"]),
                false,
            )
            .unwrap();
        imports
            .enqueue_jobs("phabricator", &revs(&["github/1", "github/2"]), false)
            .unwrap();
        imports
            .enqueue("firefox-try", &revs(&["cccccccccccc"]))
            .unwrap();
        imports
            .enqueue("phabricator", &revs(&["github/3"]))
            .unwrap();
        imports
            .enqueue("firefox-try", &revs(&["dddddddddddd"]))
            .unwrap();
        assert_eq!(
            order(),
            vec![
                "phabricator:github/3",
                "firefox-try:cccccccccccc",
                "firefox-try:dddddddddddd",
                "phabricator:github/1",
                "phabricator:github/2",
                "firefox-try:aaaaaaaaaaaa",
                "firefox-try:bbbbbbbbbbbb",
            ]
        );
    }

    #[test]
    fn test_queue_order() {
        let imports = TryImports::default();
        let order = || {
            let state = imports.state.lock().unwrap();
            state
                .queue
                .iter()
                .map(|job| job.rev.clone())
                .collect::<Vec<_>>()
        };
        let revs = |revs: &[&str]| revs.iter().map(|rev| rev.to_string()).collect::<Vec<_>>();
        assert_eq!(
            imports.enqueue_jobs("wubspecs", &revs(&["dom/1", "dom/2", "dom/3"]), false),
            Ok(3)
        );
        assert_eq!(imports.enqueue("wubspecs", &revs(&["html/4"])), Ok(1));
        assert_eq!(order(), ["html/4", "dom/1", "dom/2", "dom/3"]);
        // (A request for a restored one moves it; it was waiting already.)
        assert_eq!(
            imports.enqueue("wubspecs", &revs(&["dom/3", "html/5"])),
            Ok(1)
        );
        assert_eq!(order(), ["html/4", "dom/3", "html/5", "dom/1", "dom/2"]);
        // How many are ahead, into its history.
        let history_of = |tree: &str| tree.to_string();
        {
            let state = imports.state.lock().unwrap();
            assert_eq!(
                queued_ahead(&state, &job("wubspecs", "dom/1"), &history_of),
                Some(3)
            );
            assert_eq!(
                queued_ahead(&state, &job("wubspecs", "html/4"), &history_of),
                Some(0)
            );
            assert_eq!(
                queued_ahead(&state, &job("wubspecs", "html/9"), &history_of),
                None
            );
        }
        // The restored ones don't count toward the limits.
        let many: Vec<String> = (0..MAX_QUEUED_PULL_REQUESTS - 3)
            .map(|i| format!("w3c/{}", i))
            .collect();
        assert_eq!(
            imports.enqueue("wubspecs", &many),
            Ok(MAX_QUEUED_PULL_REQUESTS - 3)
        );
        assert!(imports.enqueue("wubspecs", &revs(&["w3c/a"])).is_err());
        assert_eq!(order().last().map(String::as_str), Some("dom/2"));
    }

    #[test]
    fn test_push_urls() {
        assert_eq!(push_url_path("abcdef012345"), "try/hg/abcdef012345");
        assert_eq!(push_url_path("dom/1512"), "try/dom/1512");
        assert_eq!(
            stack_push("try/hg/ABCDEF012345"),
            Some("abcdef012345".to_string())
        );
        assert_eq!(stack_push("try/dom/1512"), Some("dom/1512".to_string()));
        assert_eq!(stack_push("try/abcdef012345"), None);
        assert_eq!(stack_push("try/dom/01512"), None);
        assert_eq!(stack_push("try/hg/1512"), None);
        assert_eq!(stack_push("explore/bug/123"), None);

        // (A git push's, by its whole revision.)
        let rev = "be487b4d6cb585aab1a8fd7b6667ecaf36ca7951";
        assert_eq!(
            push_url_path(&format!("git/{}", rev)),
            format!("try/git/{}", rev)
        );
        assert_eq!(
            stack_push(&format!("try/git/{}", rev.to_ascii_uppercase())),
            Some(format!("git/{}", rev))
        );
        assert_eq!(stack_push("try/git/be487b4d6cb5"), None);
        assert_eq!(
            push_label(&format!("git/{}", rev)),
            ("try push", "be487b4d6cb5".to_string())
        );
        assert_eq!(
            push_label("abcdef0123456789"),
            ("try push", "abcdef012345".to_string())
        );
        assert_eq!(push_label("github/7"), ("pull request", "#7".to_string()));
    }

    #[test]
    fn test_normalize_push() {
        assert_eq!(
            normalize_push("ABCDEF012345"),
            Some("abcdef012345".to_string())
        );
        assert_eq!(
            normalize_push("csswg-drafts/1234"),
            Some("csswg-drafts/1234".to_string())
        );
        assert!(is_pull_request("csswg-drafts/1234"));
        assert!(!is_pull_request("abcdef012345"));
        // (A git push, by its whole revision, which isn't a pull request.)
        let rev = "be487b4d6cb585aab1a8fd7b6667ecaf36ca7951";
        let git = format!("git/{}", rev);
        assert_eq!(
            normalize_push(&format!("git/{}", rev.to_ascii_uppercase())),
            Some(git.clone())
        );
        assert!(is_git_push(&git) && !is_pull_request(&git) && !is_spec_pull_request(&git));
        for bad in [
            "git/1",
            "git/be487b4d6cb5",
            "git/../be487b4d6cb585aab1a8fd7b6667ecaf36ca79",
            "dom/0",
            "dom/1a",
            "dom/",
            "/12",
            "../12",
            "dom/../12",
            "hg/12",
            ".git/1",
            "dom/1/2",
            "dom/1234567890",
        ] {
            assert_eq!(normalize_push(bad), None, "{}", bad);
        }
    }

    #[test]
    fn test_normalize_rev() {
        assert_eq!(
            normalize_rev("ABCDEF012345"),
            Some("abcdef012345".to_string())
        );
        assert_eq!(normalize_rev(&"a".repeat(40)), Some("a".repeat(40)));
        assert_eq!(normalize_rev("abcdef01234"), None);
        assert_eq!(normalize_rev(&"a".repeat(41)), None);
        assert_eq!(normalize_rev("abcdef01234g"), None);
        assert_eq!(normalize_rev("../../etc/pw"), None);
    }

    #[test]
    fn test_importing_tree() {
        use std::os::unix::fs::PermissionsExt;
        // Trees a and b share a history, which b imports try pushes into (it
        // has a hook), and c has another, with no hook.
        let root = std::env::temp_dir().join(format!("try-import-trees-{}", std::process::id()));
        let repo = root.join("config");
        fs::create_dir_all(repo.join("b")).unwrap();
        let hook = repo.join("b").join("import-try");
        fs::write(&hook, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        let tree = |name: &str, history: &str| {
            serde_json::json!({
                "priority": 1, "on_error": "halt", "cache": "nothing",
                "index_path": root.join(name).to_string_lossy(),
                "files_path": "/files", "objdir_path": "/objdir",
                "codesearch_path": "/livegrep.idx", "codesearch_port": 8081,
                "history_path": root.join(history).to_string_lossy(),
            })
        };
        let config = serde_json::json!({
            "mozsearch_path": "/mozsearch",
            "config_repo": repo.to_string_lossy(),
            "trees": {
                "a": tree("a", "shared-history"),
                "b": tree("b", "shared-history"),
                "c": tree("c", "c-history"),
            },
        });
        let config_path = root.join("config.json");
        fs::write(&config_path, config.to_string()).unwrap();
        let cfg = crate::file_format::config::load(
            config_path.to_str().unwrap(),
            false,
            None,
            None,
            None,
        );
        assert_eq!(importing_tree(&cfg, "a"), Some("b".to_string()));
        assert_eq!(importing_tree(&cfg, "b"), None);
        assert_eq!(importing_tree(&cfg, "c"), None);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_parse_semantic_failure() {
        // (A tree's import without semantic analysis.)
        assert_eq!(parse_semantic_failure("Performing import step\nok\n"), None);
        // (A Python script's exception, after the traces of the step's echo
        // and of later commands.)
        let log = "+ echo 'Performing semantic::rebase step for x'\n\
                   Performing semantic::rebase step for x\n\
                   Performing semantic::build-analysis step for x : 2026\n\
                   + python3 select_tus.py\n\
                   Traceback (most recent call last):\n  \
                   File \"select_tus.py\", line 36, in <module>\n\
                   FileNotFoundError: [Errno 2] No such file or directory: 'cc.json'\n\
                   + echo 'WARNING: failed.'\n\
                   WARNING: failed.\n";
        assert_eq!(
            parse_semantic_failure(log),
            Some(SemanticFailure {
                step: "build-analysis".to_string(),
                error: Some(
                    "FileNotFoundError: [Errno 2] No such file or directory: 'cc.json'".to_string()
                ),
                conflicts: vec![],
                conflicting_commit: None,
                all_landed: false,
            })
        );
        // (A rebase's conflicts, with the hook's own message.)
        let log = "Performing semantic::rebase step for x\n\
                   Performing three-way merge...\n\
                   Applied patch to 'a.h' with conflicts.\n\
                   Applied patch to 'b.cpp' cleanly.\n\
                   error: c.py: patch does not apply\n\
                   ERROR: The push's changes conflict.\n";
        assert_eq!(
            parse_semantic_failure(log),
            Some(SemanticFailure {
                step: "rebase".to_string(),
                error: Some("The push's changes conflict.".to_string()),
                conflicts: vec!["a.h".to_string(), "c.py".to_string()],
                conflicting_commit: None,
                all_landed: false,
            })
        );
        // (A rebase leaving out landed commits, conflicting in another, and
        // one finding that all of them landed.)
        let log = "Performing semantic::rebase step for x\n\
                   Landed: aaa as bbb (the same changes)\n\
                   Landed: ccc as ddd (its Differential Revision)\n\
                   Applied patch to 'a.h' with conflicts.\n\
                   Conflicting commit: eee Bug 1 - Do a thing\n\
                   ERROR: The push's changes conflict.\n";
        let failure = parse_semantic_failure(log).unwrap();
        assert_eq!(failure.conflicts, vec!["a.h".to_string()]);
        assert_eq!(
            failure.conflicting_commit.as_deref(),
            Some("eee Bug 1 - Do a thing")
        );
        assert!(!failure.all_landed);
        let landed = parse_landed(log);
        assert_eq!(
            landed
                .iter()
                .map(|l| (l.rev.as_str(), l.landed.as_str(), l.same_changes))
                .collect::<Vec<_>>(),
            vec![("aaa", "bbb", true), ("ccc", "ddd", false)]
        );
        let log = "Performing semantic::rebase step for x\n\
                   Landed: aaa as bbb (the same changes)\n\
                   All of the push's commits have landed.\n\
                   ERROR: The push's changes conflict.\n";
        assert!(parse_semantic_failure(log).unwrap().all_landed);
        // (A rebase failing before the import's history step (of the push as
        // it is, so without a semantic analysis), whose lines aren't its.)
        let log = "Performing semantic::rebase step for x\n\
                   Took t/head.js at aaa's version: its changes conflict, but the C++ build doesn't read it.\n\
                   Applied patch to 'a.h' with conflicts.\n\
                   Conflicting file: a.h\n\
                   Conflicting commit: aaa Bug 1 - Do a thing\n\
                   ERROR: Its stack's changes conflict.\n\
                   Performing try-import::history step for x\n\
                   error: b.cpp: patch does not apply\n\
                   ERROR: Something else.\n";
        let failure = parse_semantic_failure(log).unwrap();
        assert_eq!(failure.step, "rebase");
        assert_eq!(
            failure.error.as_deref(),
            Some("Its stack's changes conflict.")
        );
        assert_eq!(failure.conflicts, vec!["a.h".to_string()]);
    }

    #[test]
    fn test_step_follower() {
        let dir = std::env::temp_dir().join(format!("try-import-steps-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("import.log");
        fs::write(&path, "the history phase's lines\n").unwrap();
        let mut follower = StepFollower {
            offset: fs::metadata(&path).unwrap().len(),
            ..StepFollower::default()
        };
        let append = |text: &str| {
            let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(text.as_bytes()).unwrap();
        };
        // (Its last line, until a step starts.)
        append("+ set -x\nsomething\n");
        assert_eq!(follower.update(&path), "something");
        append(
            "+ echo 'Performing semantic::build-analysis step for 0123 : now'\nPerforming semantic::build-analysis step for 0123 : now\n",
        );
        assert_eq!(follower.update(&path), "semantic::build-analysis");
        // (Its progress, not a compiler's errors, nor a line not yet whole.)
        append(
            "Progress: 120 of 3300 translation units compiled (0 failed)\n1 error generated.\nProg",
        );
        assert_eq!(
            follower.update(&path),
            "semantic::build-analysis: 120 of 3300 translation units compiled (0 failed)"
        );
        append("ress: 240 of 3300 translation units compiled (1 failed)\n");
        assert_eq!(
            follower.update(&path),
            "semantic::build-analysis: 240 of 3300 translation units compiled (1 failed)"
        );
        // (A step without "for", ex: the scripts', and progress is its own.)
        append("Performing try-analyze-web::js step : now\n");
        assert_eq!(follower.update(&path), "try-analyze-web::js");
        // ("Performing" lines which aren't steps' don't count.)
        append("Performing a search\n");
        assert_eq!(follower.update(&path), "try-analyze-web::js");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_last_lines() {
        let path = std::env::temp_dir().join(format!("try-import-log-{}", std::process::id()));
        fs::write(&path, "one\n\ntwo\nthree\n\n").unwrap();
        assert_eq!(last_lines(&path, 1), "three");
        assert_eq!(last_lines(&path, 2), "two\nthree");
        assert_eq!(last_lines(&path, 9), "one\ntwo\nthree");
        let _ = fs::remove_file(&path);
    }
}
