use crate::file_format::config::{Config, GitData, TreeConfig};
use crate::html_escape::escape_html;
use crate::{git_ops, links, pull_requests};

use serde_json::{Map, Value, json, to_string};
use std::borrow::Cow;
use std::str::Split;

/// A commit message's link (ex: its `Differential Revision: ` line's), if it's
/// a web link (not ex: a `javascript:` URL), which the blame popup links to.
fn web_link(link: &str) -> Option<String> {
    let link = link.trim();
    let lower = link.to_ascii_lowercase();
    (lower.starts_with("https://") || lower.starts_with("http://")).then(|| link.to_string())
}

fn find_phab_rev(iter: Split<char>) -> Option<String> {
    const PREFIX: &str = "Differential Revision: ";

    for line in iter {
        if let Some(stripped) = line.strip_prefix(PREFIX) {
            return web_link(stripped);
        }
    }

    None
}

fn find_pr(iter: Split<char>) -> Option<String> {
    const PREFIX: &str = "Pull request: ";

    for line in iter {
        if let Some(stripped) = line.strip_prefix(PREFIX) {
            return web_link(stripped);
        }
    }

    None
}

enum CommitHeaderResultKind {
    HeaderOnly,
    HeaderRemainder,
    HeaderPatch,
}

fn commit_header_impl(
    commit: &git2::Commit,
    kind: CommitHeaderResultKind,
) -> Result<(String, Option<String>, Option<String>, Option<String>), &'static str> {
    fn entity_replace(s: &str) -> String {
        s.replace("&", "&amp;").replace("<", "&lt;")
    }

    let msg = commit.message().map_err(|_| "Invalid message")?;
    let mut iter = msg.split('\n');
    let header = iter.next().unwrap();
    let phab_rev = match kind {
        CommitHeaderResultKind::HeaderPatch => find_phab_rev(iter.clone()),
        _ => None,
    };
    let pr = match kind {
        CommitHeaderResultKind::HeaderPatch => find_pr(iter.clone()),
        _ => None,
    };
    let remainder = match kind {
        CommitHeaderResultKind::HeaderRemainder => {
            let raw = iter.collect::<Vec<_>>().join("\n");
            Some(entity_replace(&raw))
        }
        _ => None,
    };
    let header = links::linkify_commit_header(&entity_replace(header));
    Ok((header, remainder, phab_rev, pr))
}

pub fn commit_header(commit: &git2::Commit) -> Result<String, &'static str> {
    commit_header_impl(commit, CommitHeaderResultKind::HeaderOnly).map(|x| x.0)
}

pub fn commit_header_remainder(commit: &git2::Commit) -> Result<(String, String), &'static str> {
    commit_header_impl(commit, CommitHeaderResultKind::HeaderRemainder).map(|x| (x.0, x.1.unwrap()))
}

pub fn commit_header_patch(
    commit: &git2::Commit,
) -> Result<(String, Option<String>, Option<String>), &'static str> {
    commit_header_impl(commit, CommitHeaderResultKind::HeaderPatch).map(|x| (x.0, x.2, x.3))
}

pub fn get_commit_info(cfg: &Config, tree_name: &str, revs: &str) -> Result<String, &'static str> {
    let tree_config = cfg.trees.get(tree_name).ok_or("Invalid tree")?;
    let git = tree_config.get_git()?;
    let mut infos = vec![];
    for rev in revs.split(',') {
        let rev = &git_ops::canonical_rev(&git.repo, rev)?;
        let commit_obj = git.repo.revparse_single(rev).map_err(|_| "Bad revision")?;
        let commit = commit_obj.as_commit().ok_or("Bad revision")?;
        infos.push(commit_info_json(tree_config, git, commit)?);
    }

    Ok(to_string(&json!(infos)).unwrap())
}

/// What the blame popup shows about a commit: its header (with the author and
/// date), and links to its parent (if it has only one), its full diff, and its
/// Phabricator revision or pull request, and the issues that closes (for a
/// forest's commits; see `pull_requests::commit_links`).
pub fn commit_info_json(
    tree_config: &TreeConfig,
    git: &GitData,
    commit: &git2::Commit,
) -> Result<Value, &'static str> {
    {
        let (msg, phab_rev, pr) = commit_header_patch(commit)?;

        let t = git_ops::git_time_to_chrono(commit.time());
        let t = t.to_rfc2822();

        let sig = commit.author();
        let (name, email) = git
            .mailmap
            .lookup(sig.name().unwrap(), sig.email().unwrap());

        // (The author's name and email are the tree's, ex: its .mailmap's.)
        let msg = format!(
            "{}\n<br><i>{} &lt;{}&gt;, {}</i>",
            msg,
            escape_html(&name),
            escape_html(&email),
            t
        );

        let mut obj = Map::new();

        obj.insert("header".to_owned(), json!(msg));
        // External tools can query HEAD to learn which revision was indexed;
        // the blame UI itself only needs the parent.
        obj.insert("rev".to_owned(), json!(commit.id().to_string()));

        let parents = commit.parent_ids().collect::<Vec<_>>();
        if parents.len() == 1 {
            obj.insert("parent".to_owned(), json!(parents[0].to_string()));
        }

        obj.insert("date".to_owned(), json!(t));

        if let (Some(hg_path), Some(hg_id)) = (&tree_config.paths.hg_root, git.hg_rev(commit.id()))
        {
            obj.insert(
                "fulldiff".to_owned(),
                json!(format!("{}/rev/{}", hg_path, hg_id)),
            );
        };

        if let Some(rev) = phab_rev {
            obj.insert("phab".to_owned(), json!(rev));
        }
        if let Some(pr_link) = pr {
            obj.insert("pr".to_owned(), json!(pr_link));
        }
        // A forest's commit's pull request (unless its message's "Pull
        // request:" line says), and the issues it closes.
        let message = String::from_utf8_lossy(commit.message_bytes());
        if let Some(links) = pull_requests::commit_links(&message, || git.pull_requests()) {
            if let Some(pr_link) = links.pull_request
                && !obj.contains_key("pr")
            {
                obj.insert("pr".to_owned(), json!(pr_link));
            }
            if !links.issues.is_empty() {
                obj.insert("issues".to_owned(), json!(links.issues));
            }
        }

        Ok(json!(obj))
    }
}

/// (Legacy) Line-centric blame data.  Token-centric reps are defined in
/// `timeline_annotated.rs` and use serde_json for serialization, but combined
/// with serde_with/serde_as using BorrowCow so that we can benefit from the
/// Cow cleverness here on decoding.
#[derive(Debug)]
pub struct LineData<'a> {
    pub rev: Cow<'a, str>,
    pub path: Cow<'a, str>,
    pub lineno: Cow<'a, str>,
}

impl<'a> LineData<'a> {
    pub fn deserialize(line: &'a str) -> Self {
        let mut pieces = line.splitn(4, ':');
        let rev = pieces.next().unwrap();
        let path = pieces.next().unwrap();
        let lineno = pieces.next().unwrap();
        LineData {
            rev: Cow::Borrowed(rev),
            path: Cow::Borrowed(path),
            lineno: Cow::Borrowed(lineno),
        }
    }

    pub fn path_unchanged() -> Cow<'a, str> {
        Cow::Owned(String::from("%"))
    }

    pub fn is_path_unchanged(&self) -> bool {
        self.path == "%"
    }

    pub fn serialize(&self) -> String {
        // The trailing colon delimits an empty "author" field
        // that was never used.
        format!("{}:{}:{}:", self.rev, self.path, self.lineno)
    }
}
