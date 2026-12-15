//! How specs extend other specs ("monkey patches", asuth, 2026-12-15): what
//! they add to other specs' interfaces and dictionaries (their members for
//! them, ex: the Push API's `onpush`, for the Service Workers spec's
//! `ServiceWorkerGlobalScope`; exact, from the specs' IDL definitions, see
//! `webidl_specs::IdlIndex`), and their paragraphs patching or hooking into
//! other specs' algorithms, by their idioms:
//! - patch instructions: "Insert/Add/Modify/Patch ... step(s) ... [another
//!   spec's algorithm]" (ex: fenced-frame's "Add a step before step 23 of
//!   [=create navigation params by fetching=] that says:"), and "In the
//!   [algorithm] algorithm: ...";
//! - hooks: "When/Whenever/Upon/After ... [another spec's steps] run/are
//!   invoked/... , [their own steps]" (ex: web-locks' "Whenever the
//!   [=unloading document cleanup steps=] run with a [=/document=],
//!   [=terminate remaining locks and requests=] with its [=/agent=]."), whose
//!   other spec's steps come before the clause's comma, and their own after;
//! - hooks into an agent's termination (web-locks' "When an [=/agent=]
//!   terminates, ..."), which for a worker is when its event loop is
//!   destroyed: hooks into HTML's "run a worker" and "terminate a worker"
//!   (asuth, 2026-12-15: "It's okay for this to be a very specialized thing
//!   for agents, but it's important for workers in particular").
//!
//! spec-analyze finds each file's candidate paragraphs as it analyzes it
//! (`candidates`, by their text and their links, from its records), and once
//! every spec's definitions are known, which of them are of other specs'
//! algorithms (`resolve`), and writes them (`--extensions-out`), with the
//! members (`member_extensions`), for build-spec-excerpts, which gives the
//! extended specs' files their cards (see format_rendered's notes and
//! spec-extensions.js).  The 2026-12-15 survey (the notes' wubspecs-design.md,
//! "Monkey patches"): 95 interfaces and dictionaries with other specs'
//! members, 140 patch instructions in 22 specs, 26 hook sentences.

use std::collections::{HashMap, HashSet};

use lazy_static::lazy_static;
use regex::Regex;
use serde::{Deserialize, Serialize};

use super::webidl_specs::IdlIndex;
use crate::file_format::analysis::AnalysisKind;
use crate::semantic_analyzer::Record;

lazy_static! {
    /// A patch instruction's start (in a paragraph's text).
    static ref PATCH: Regex = Regex::new(
        r"(?i)^(Insert|Add|Append|Prepend|Replace|Modify|Change|Amend|Patch|Update|Extend|Augment)\b[^.]{0,200}?\b(steps?|algorithm|substeps?)\b"
    )
    .unwrap();
    /// "In the [algorithm] algorithm:", "After step 3 of ...".
    static ref PATCH_AT: Regex = Regex::new(
        r"(?i)^(In|At|After|Before|Between)\s+(step|the [^,]{0,80}? (algorithm|steps))\b"
    )
    .unwrap();
    /// A hook's clause.
    static ref HOOK: Regex = Regex::new(
        r"(?i)^(When|Whenever|Upon|Each time|Every time|After|Before)\b[^,.:;]{0,120}?\b(run|runs|are run|is run|is invoked|are invoked|is called|terminates|is terminated|is created|is destroyed|is unloaded|is discarded|is closed|is fired|is dispatched|completes|is completed|is about to|is performed|are performed)\b"
    )
    .unwrap();
    /// Where a patch goes in its algorithm (ex: "after step 3").
    static ref STEP: Regex = Regex::new(
        r"(?i)\b(after|before|at|between)\s+(?:the\s+)?(?:current\s+)?(steps?\s+[0-9][0-9.]*(?:\s+and\s+[0-9][0-9.]*)?)"
    )
    .unwrap();
    /// A line opening a block which isn't prose: a step, a list item, a
    /// note, an example, an issue, a code block.
    static ref NOT_PROSE: Regex = Regex::new(
        r#"(?i)^\s*(<div class="?(note|example|issue)|<p class="?(note|example|issue)|note:|issue:|advisement:|<pre|<xmp|<dt|<dd|<table|<tr|<td)"#
    )
    .unwrap();
    static ref TAG: Regex = Regex::new(r"<[^>]*>").unwrap();
    /// Bikeshed's autolinks, as their texts.
    static ref AUTOLINK: Regex = Regex::new(
        r"\[=([^=\]|]+?)(?:\|([^=\]]+))?=\]|\{\{([^}|]+?)(?:\|([^}]+))?\}\}|<\{([^}]+)\}>|\[\$([^$\]|]+?)(?:\|([^$\]]+))?\$\]|\[\[([^\]]+)\]\]"
    )
    .unwrap();
    /// A list item's or step's marker.
    static ref MARKER: Regex = Regex::new(r"^\s*(?:[0-9]+\.|\*|-|<li>)\s*").unwrap();
    /// A hook's action which is steps of its own, without a link: ex:
    /// video-rvfc's "When the [=update the rendering=] algorithm is invoked,
    /// run this new step:".
    static ref RUN_STEPS: Regex = Regex::new(
        r"(?i)\brun (?:the following|these|this|this new|the following new)\s+(?:new\s+)?(?:steps?|substeps?)\b"
    )
    .unwrap();
    /// A hook into an agent's termination, which for workers is when their
    /// event loops are destroyed (asuth, 2026-12-15: "important for workers
    /// in particular"): ex: web-locks' "When an [=/agent=] terminates, ...",
    /// webdriver-bidi's "Whenever a [=worker event loop=] |event loop| is
    /// destroyed, ...".  (Not a user agent's.)
    static ref AGENT_TERMINATES: Regex = Regex::new(
        r"(?i)^(?:When|Whenever|Upon|Once|Each time|Every time|After)\s+(?:an?|the|any|each|its)\s+(?:(?:dedicated|shared)\s+)?(?:agent|worker(?:'s)?(?:\s+event loop)?)\b[^,.:;]{0,80}?\b(?:terminates|is terminated|gets terminated|is destroyed|is shut down|shuts down)\b"
    )
    .unwrap();
    /// A line starting a list (of a hook's steps, after its paragraph's
    /// colon).
    static ref LIST_START: Regex =
        Regex::new(r"^\s*(?:[0-9]+\.\s|\*\s|-\s|<ol\b|<ul\b|<li\b)").unwrap();
}

/// The algorithms of a worker's agent's termination (see `AGENT_TERMINATES`),
/// by their names, preferably HTML's, which hooks into it hook into, and
/// where (their cards' and diagrams' `step`): "run a worker", whose event
/// loop's destruction ends its agent (as the worker closes, or is
/// terminated), and "terminate a worker".
const WORKER_TERMINATION: &[(&str, &str)] = &[
    (
        "run a worker",
        "when its event loop is destroyed (its agent terminates)",
    ),
    ("terminate a worker", "when the worker's agent terminates"),
];

/// A paragraph which may extend another spec (see `candidates`): its spec,
/// file, lines, text, where its text starts, the positions of its first
/// comma (a hook's clause's end) and colon (a patch instruction's end), but
/// those in markup (see `first_in_text`), whether its action is steps of its
/// own without a link (see `RUN_STEPS`; or a list of steps after its colon),
/// whether it hooks into an agent's termination (see `AGENT_TERMINATES`),
/// and its links' targets, in order.
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub spec: String,
    pub path: String,
    pub line: u32,
    pub text: String,
    pub patch: bool,
    pub start: (u32, u32),
    pub comma: Option<(u32, u32)>,
    pub colon: Option<(u32, u32)>,
    pub runs_steps: bool,
    pub agent_terminates: bool,
    pub links: Vec<(u32, u32, String)>,
}

/// Where the first of `chars` in lines `first..end` is, but those in tags and
/// autolinks (ex: a URL's colon), as (line, column), 1-based lines; and
/// where the text starts (its first character outside them that isn't
/// whitespace or a list item's marker).
fn first_in_text(
    lines: &[&str],
    first: usize,
    end: usize,
    chars: &[char],
) -> (Option<(u32, u32)>, Option<(u32, u32)>) {
    let mut found = None;
    let mut start = None;
    let mut depth_tag = false;
    let mut autolink: Option<&str> = None;
    for (i, line) in lines.iter().enumerate().take(end).skip(first) {
        let bytes = line.as_bytes();
        let mut at = 0;
        while at < bytes.len() {
            let rest = &line[at..];
            if let Some(close) = autolink {
                if rest.starts_with(close) {
                    at += close.len();
                    autolink = None;
                } else {
                    at += rest.chars().next().map_or(1, char::len_utf8);
                }
                continue;
            }
            if depth_tag {
                if rest.starts_with('>') {
                    depth_tag = false;
                }
                at += rest.chars().next().map_or(1, char::len_utf8);
                continue;
            }
            for (open, close) in [
                ("[=", "=]"),
                ("{{", "}}"),
                ("[$", "$]"),
                ("<{", "}>"),
                ("[[", "]]"),
            ] {
                if rest.starts_with(open) {
                    autolink = Some(close);
                    break;
                }
            }
            if autolink.is_some() {
                start.get_or_insert((i as u32 + 1, at as u32));
                at += 2;
                continue;
            }
            let c = rest.chars().next().unwrap();
            if c == '<' {
                depth_tag = true;
                at += 1;
                continue;
            }
            if start.is_none() && !c.is_whitespace() {
                // (Not a list item's marker.)
                let marker = MARKER
                    .find(rest)
                    .filter(|m| m.start() == 0)
                    .map_or(0, |m| m.end());
                if marker > 0 {
                    at += marker;
                    continue;
                }
                start = Some((i as u32 + 1, at as u32));
            }
            if found.is_none() && chars.contains(&c) {
                let next = rest[c.len_utf8()..].chars().next();
                if next.is_none_or(|n| n.is_whitespace() || n == '<') {
                    found = Some((i as u32 + 1, at as u32));
                }
            }
            at += c.len_utf8();
        }
    }
    (found, start)
}

/// How a spec extends another's definition.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ExtensionKind {
    /// Members of an interface or dictionary (`members`).
    Members,
    /// A patch instruction.
    Patch,
    /// A hook.
    Hook,
}

/// A spec's extension of a definition (`target`, in `target_path`): how,
/// by which spec, where (its file and line, for its excerpt), its text (of
/// a patch or hook, its paragraph's; of members, none), where in the
/// algorithm a patch goes (`step`), and the members' symbols and names.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Extension {
    pub target: String,
    pub target_path: String,
    pub kind: ExtensionKind,
    pub spec: String,
    pub path: String,
    pub line: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<(String, String)>,
    /// For a hook, the links to its own spec's steps after its clause, which
    /// run when its target does (their lines, columns and symbols; see
    /// `hook_edges`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<(u32, u32, String)>,
}

/// The longest paragraph text kept.
const MAX_TEXT: usize = 300;

/// A paragraph's text: its autolinks' texts, without its tags and markers.
fn plain(text: &str) -> String {
    let text = AUTOLINK.replace_all(text, |c: &regex::Captures| {
        let groups = [2, 1, 4, 3, 5, 7, 6, 8];
        groups
            .iter()
            .find_map(|&g| c.get(g))
            .map(|m| {
                let t = m.as_str();
                // (A "for/term" autolink's text is its term.)
                t.rsplit('/').next().unwrap_or(t).to_string()
            })
            .unwrap_or_default()
    });
    let text = TAG.replace_all(&text, "");
    let text = text
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'");
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    MARKER.replace(&text, "").into_owned()
}

/// The paragraphs of a spec's file (`source`, at `path`, with its analysis's
/// `records`) whose text is a patch instruction's or a hook's, with their
/// links (its records' uses of specs' symbols).  Paragraphs are runs of
/// lines between blank lines (or lines opening `<p>` and `<li>` elements),
/// but not notes, examples, issues, code or tables.
pub fn candidates(spec: &str, path: &str, source: &str, records: &[Record]) -> Vec<Candidate> {
    let mut uses: HashMap<u32, Vec<(u32, String)>> = HashMap::new();
    for record in records {
        if let Record::Target(target) = record
            && target.data.kind == AnalysisKind::Use
            && target.data.sym.starts_with("SPEC_")
        {
            uses.entry(target.loc.lineno)
                .or_default()
                .push((target.loc.col_start, target.data.sym.clone()));
        }
    }
    let lines: Vec<&str> = source.lines().collect();
    let mut blocks: Vec<(usize, usize)> = vec![];
    let mut start: Option<usize> = None;
    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        let opens = trimmed.starts_with("<p") || trimmed.starts_with("<li");
        if line.trim().is_empty() || (opens && start.is_some()) {
            if let Some(s) = start.take() {
                blocks.push((s, i));
            }
            if line.trim().is_empty() {
                continue;
            }
        }
        if start.is_none() {
            start = Some(i);
        }
    }
    if let Some(s) = start {
        blocks.push((s, lines.len()));
    }
    let mut out = vec![];
    for (k, &(first, end)) in blocks.iter().enumerate() {
        if NOT_PROSE.is_match(lines[first]) {
            continue;
        }
        let raw = lines[first..end].join("\n");
        let text = plain(&raw);
        let patch = PATCH.is_match(&text) || PATCH_AT.is_match(&text);
        let agent_terminates = !patch && AGENT_TERMINATES.is_match(&text);
        if !patch && !agent_terminates && !HOOK.is_match(&text) {
            continue;
        }
        // (A hook whose paragraph ends with a colon and is followed by a list
        // acts by those steps: ex: webdriver-bidi's "Whenever a [=worker
        // event loop=] |event loop| is destroyed, ...:".)
        let steps_follow = text.ends_with(':')
            && blocks
                .get(k + 1)
                .is_some_and(|&(next, _)| LIST_START.is_match(lines[next]));
        let mut links = vec![];
        let (comma, start) = first_in_text(&lines, first, end, &[',']);
        let (colon, _) = first_in_text(&lines, first, end, &[':']);
        for i in first..end {
            let lineno = i as u32 + 1;
            let mut on_line = uses.get(&lineno).cloned().unwrap_or_default();
            on_line.sort();
            links.extend(on_line.into_iter().map(|(col, sym)| (lineno, col, sym)));
        }
        if links.is_empty() {
            continue;
        }
        let mut text = text;
        if text.len() > MAX_TEXT {
            let mut cut = MAX_TEXT;
            while !text.is_char_boundary(cut) {
                cut -= 1;
            }
            text.truncate(cut);
            text.push('…');
        }
        // (Whether its action, after the clause, runs steps of its own.)
        let runs_steps = steps_follow
            || text
                .split_once(", ")
                .is_some_and(|(_, action)| RUN_STEPS.is_match(action));
        out.push(Candidate {
            spec: spec.to_string(),
            path: path.to_string(),
            line: first as u32 + 1,
            text,
            patch,
            start: start.unwrap_or((first as u32 + 1, 0)),
            comma,
            colon,
            runs_steps,
            agent_terminates,
            links,
        });
    }
    out
}

/// What resolving candidates needs to know of the specs' definitions: each
/// symbol's structured record's kind, pretty name, and whether it has steps,
/// and where it's defined.
#[derive(Default)]
pub struct Definitions {
    pub meta: HashMap<String, (String, String, bool)>,
    pub files: HashMap<String, String>,
    pub lines: HashMap<String, u32>,
}

impl Definitions {
    /// Add a spec's file's records.
    pub fn add(&mut self, path: &str, records: &[Record]) {
        for record in records {
            match record {
                Record::Structured(_, value) => {
                    let (Some(sym), Some(kind)) = (value["sym"].as_str(), value["kind"].as_str())
                    else {
                        continue;
                    };
                    self.meta.entry(sym.to_string()).or_insert((
                        kind.to_string(),
                        value["pretty"].as_str().unwrap_or_default().to_string(),
                        value["algorithm"] == true,
                    ));
                }
                Record::Target(target) if target.data.kind == AnalysisKind::Def => {
                    if !self.files.contains_key(&target.data.sym) {
                        self.files.insert(target.data.sym.clone(), path.to_string());
                        self.lines
                            .insert(target.data.sym.clone(), target.loc.lineno);
                    }
                }
                _ => {}
            }
        }
    }

    /// Whether a symbol is of steps others can patch or hook into: an
    /// algorithm, a method's or another IDL member's with steps, or a
    /// definition named "... steps" or "... hook(s)" (ex: HTML's "unloading
    /// document cleanup steps").
    fn is_steps(&self, sym: &str) -> bool {
        let Some((kind, pretty, algorithm)) = self.meta.get(sym) else {
            return false;
        };
        matches!(kind.as_str(), "specAlgorithm" | "specAbstractOp")
            || *algorithm
            || pretty.ends_with(" steps")
            || pretty.ends_with(" hook")
            || pretty.ends_with(" hooks")
    }

    /// The steps named `name` (their pretty names', after their specs'),
    /// HTML's, or else the first of another spec's, by symbol.
    fn named_steps(&self, name: &str) -> Option<String> {
        let suffix = format!(" {}", name);
        let mut found: Vec<&String> = self
            .meta
            .iter()
            .filter(|(sym, (_, pretty, _))| pretty.ends_with(&suffix) && self.is_steps(sym))
            .filter(|(sym, (_, pretty, _))| {
                // (Its spec's shortname, then the name.)
                let spec = &pretty[..pretty.len() - suffix.len()];
                sym.starts_with(&spec_prefix(spec))
            })
            .map(|(sym, _)| sym)
            .collect();
        found.sort_by_key(|sym| (!sym.starts_with(&spec_prefix("html")), sym.to_string()));
        found.first().map(|sym| sym.to_string())
    }
}

/// The prefix of a spec's symbols (`SPEC_<shortname>_`).
fn spec_prefix(spec: &str) -> String {
    super::spec_symbol(spec, "")
}

/// The extensions among the candidates, by the definitions: a patch
/// instruction's target is its first link to another spec's steps before its
/// colon (not in the steps it adds); a hook's, its first before its clause's
/// comma, if its action after it is its own spec's steps (a link to them, or
/// "run the following steps").  Not a link which is the paragraph's first
/// word (ex: observable's "[=AbortSignal/add|Add=] the following abort
/// algorithm to ...", which runs DOM's "add", rather than patching it).
pub fn resolve(candidates: &[Candidate], definitions: &Definitions) -> Vec<Extension> {
    let mut out = vec![];
    // (The algorithms of a worker's agent's termination, if the specs have
    // them.)
    let worker_termination: Vec<(String, &str)> = WORKER_TERMINATION
        .iter()
        .filter_map(|(name, step)| Some((definitions.named_steps(name)?, *step)))
        .collect();
    for c in candidates {
        let own = spec_prefix(&c.spec);
        let other_steps = |link: &&(u32, u32, String)| {
            !link.2.starts_with(&own) && definitions.is_steps(&link.2) && (link.0, link.1) > c.start
        };
        // A hook into an agent's termination hooks into the algorithms of a
        // worker's (but its own spec's).
        // (A hook's own steps after its clause, which it runs.)
        let actions = |comma: (u32, u32)| -> Vec<(u32, u32, String)> {
            c.links
                .iter()
                .filter(|link| {
                    (link.0, link.1) > comma
                        && link.2.starts_with(&own)
                        && definitions.is_steps(&link.2)
                })
                .cloned()
                .collect()
        };
        if c.agent_terminates {
            let Some(comma) = c.comma else {
                continue;
            };
            let actions = actions(comma);
            if !c.runs_steps && actions.is_empty() {
                continue;
            }
            for (target, step) in &worker_termination {
                let Some(target_path) = definitions.files.get(target) else {
                    continue;
                };
                if target.starts_with(&own) {
                    continue;
                }
                out.push(Extension {
                    target: target.clone(),
                    target_path: target_path.clone(),
                    kind: ExtensionKind::Hook,
                    spec: c.spec.clone(),
                    path: c.path.clone(),
                    line: c.line,
                    text: c.text.clone(),
                    step: Some(step.to_string()),
                    members: vec![],
                    actions: actions.clone(),
                });
            }
            continue;
        }
        let mut hook_actions = vec![];
        let target = if c.patch {
            let before =
                |link: &&(u32, u32, String)| c.colon.is_none_or(|colon| (link.0, link.1) < colon);
            c.links.iter().filter(before).find(other_steps)
        } else {
            let Some(comma) = c.comma else {
                continue;
            };
            let before = |link: &&(u32, u32, String)| (link.0, link.1) < comma;
            let target = c.links.iter().filter(before).find(other_steps);
            hook_actions = actions(comma);
            let acts = c.runs_steps || !hook_actions.is_empty();
            target.filter(|_| acts)
        };
        let Some((_, _, target)) = target else {
            continue;
        };
        let Some(target_path) = definitions.files.get(target) else {
            continue;
        };
        out.push(Extension {
            target: target.clone(),
            target_path: target_path.clone(),
            kind: if c.patch {
                ExtensionKind::Patch
            } else {
                ExtensionKind::Hook
            },
            spec: c.spec.clone(),
            path: c.path.clone(),
            line: c.line,
            text: c.text.clone(),
            step: c
                .patch
                .then(|| STEP.captures(&c.text))
                .flatten()
                .map(|m| format!("{} {}", m[1].to_lowercase(), m[2].trim_end_matches('.'))),
            members: vec![],
            actions: hook_actions,
        });
    }
    out
}

/// The hooks' edges (asuth, 2026-12-15: "it would also be good to get the
/// hooks drawn as edges in diagrams"): from each hook's target to the steps
/// it runs (its `actions`), which are its target's callees, as a call in the
/// target's steps is (the actions' links get the targets as their other
/// contexts, `alsocontextsyms`; see `add_hook_contexts`), and the targets'
/// `hookedBy` (see `hook_supplements`), which makes them control flow (ex:
/// HTML's "unloading document cleanup steps", a definition rather than an
/// algorithm) and their edges hooks, in diagrams.  Returns the edges by the
/// hooks' files (each action link's line, column and symbol, and its
/// target), and each target's file and actions.
#[allow(clippy::type_complexity)]
pub fn hook_edges(
    extensions: &[Extension],
) -> (
    std::collections::BTreeMap<String, Vec<(u32, u32, String, String)>>,
    std::collections::BTreeMap<String, (String, Vec<String>)>,
) {
    let mut by_file: std::collections::BTreeMap<String, Vec<(u32, u32, String, String)>> =
        Default::default();
    let mut targets: std::collections::BTreeMap<String, (String, Vec<String>)> = Default::default();
    for e in extensions.iter().filter(|e| e.kind == ExtensionKind::Hook) {
        for (line, col, action) in &e.actions {
            let edge = (*line, *col, action.clone(), e.target.clone());
            let edges = by_file.entry(e.path.clone()).or_default();
            if !edges.contains(&edge) {
                edges.push(edge);
            }
            let (_, actions) = targets
                .entry(e.target.clone())
                .or_insert_with(|| (e.target_path.clone(), vec![]));
            if !actions.contains(action) {
                actions.push(action.clone());
            }
        }
    }
    (by_file, targets)
}

/// A hooking spec's file's analysis (its lines, `existing`) with its hooks'
/// action links' uses (by their lines, columns and symbols) having their
/// targets as other contexts (`alsocontextsyms`), so that their targets call
/// them (see crossref's callees).  Returns the lines, and how many uses
/// changed.
pub fn add_hook_contexts(existing: &str, edges: &[(u32, u32, String, String)]) -> (String, usize) {
    let mut changed = 0;
    let mut out = String::with_capacity(existing.len() + edges.len() * 64);
    for line in existing.lines() {
        let amended = (line.contains("\"target\"") && line.contains("\"use\""))
            .then(|| serde_json::from_str::<serde_json::Value>(line).ok())
            .flatten()
            .and_then(|mut value| {
                let loc = crate::file_format::analysis::parse_location(value["loc"].as_str()?);
                let sym = value["sym"].as_str()?.to_string();
                let contextsym = value["contextsym"].as_str().unwrap_or_default().to_string();
                let mut also: Vec<String> = value["alsocontextsyms"]
                    .as_array()
                    .map(|syms| {
                        syms.iter()
                            .filter_map(|s| s.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                let before = also.len();
                for (_, _, _, target) in edges.iter().filter(|(l, c, action, _)| {
                    *l == loc.lineno && *c == loc.col_start && *action == sym
                }) {
                    if *target != contextsym && *target != sym && !also.contains(target) {
                        also.push(target.clone());
                    }
                }
                if also.len() == before {
                    return None;
                }
                value["alsocontextsyms"] = serde_json::json!(also);
                serde_json::to_string(&value).ok()
            });
        match amended {
            Some(json) => {
                changed += 1;
                out.push_str(&json);
            }
            None => out.push_str(line),
        }
        out.push('\n');
    }
    (out, changed)
}

/// The supplement records of the hooks' targets (see `hook_edges`), by their
/// files: their `hookedBy`, the steps hooking into them.
pub fn hook_supplements(
    targets: &std::collections::BTreeMap<String, (String, Vec<String>)>,
    definitions: &Definitions,
) -> Vec<(String, Vec<Record>)> {
    use crate::file_format::analysis::Location;
    let mut by_file: std::collections::BTreeMap<String, Vec<Record>> = Default::default();
    for (target, (path, actions)) in targets {
        let loc = Location {
            lineno: definitions.lines.get(target).copied().unwrap_or(1),
            col_start: 0,
            col_end: 0,
        };
        by_file
            .entry(path.clone())
            .or_default()
            .push(Record::Structured(
                loc,
                serde_json::json!({
                    "loc": loc,
                    "structured": 1,
                    "supplement": true,
                    "sym": target,
                    "hookedBy": actions,
                }),
            ));
    }
    by_file.into_iter().collect()
}

/// The interfaces' and dictionaries' members which other specs define (see
/// `IdlIndex`), by the definition they're members of and the spec, with the
/// first member's location (for its excerpt).
pub fn member_extensions(index: &IdlIndex, definitions: &Definitions) -> Vec<Extension> {
    // (The definitions of interfaces and dictionaries, by their names.)
    let mut homes: HashMap<&str, Vec<(&str, &str)>> = HashMap::new();
    for d in &index.definitions {
        if d.kind == "class" && d.fors.is_empty() {
            homes.entry(&d.name).or_default().push((&d.sym, &d.spec));
        }
    }
    // (By the definition's symbol and the members' spec, in their order.)
    let mut groups: Vec<((String, String), Vec<(String, String)>)> = vec![];
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for d in &index.definitions {
        if d.fors.is_empty() {
            continue;
        }
        for f in &d.fors {
            for (home_sym, home_spec) in homes.get(f.as_str()).into_iter().flatten() {
                if *home_spec == d.spec || !seen.insert((home_sym.to_string(), d.sym.clone())) {
                    continue;
                }
                let key = (home_sym.to_string(), d.spec.clone());
                match groups.iter_mut().find(|(k, _)| *k == key) {
                    Some((_, members)) => members.push((d.sym.clone(), d.name.clone())),
                    None => groups.push((key, vec![(d.sym.clone(), d.name.clone())])),
                }
            }
        }
    }
    let mut out = vec![];
    for ((target, spec), members) in groups {
        let (Some(target_path), Some(path)) = (
            definitions.files.get(&target),
            definitions.files.get(&members[0].0),
        ) else {
            continue;
        };
        let line = definitions.lines.get(&members[0].0).copied().unwrap_or(1);
        out.push(Extension {
            target,
            target_path: target_path.clone(),
            kind: ExtensionKind::Members,
            spec,
            path: path.clone(),
            line,
            text: String::new(),
            step: None,
            members,
            actions: vec![],
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_format::analysis::Location;
    use crate::semantic_analyzer::target_record;
    use serde_json::json;

    fn target(kind: AnalysisKind, line: u32, col: u32, sym: &str) -> Record {
        let loc = Location {
            lineno: line,
            col_start: col,
            col_end: col + 3,
        };
        target_record(
            loc,
            kind,
            sym.to_string(),
            sym.to_string(),
            String::new(),
            String::new(),
        )
    }

    fn use_at(line: u32, col: u32, sym: &str) -> Record {
        target(AnalysisKind::Use, line, col, sym)
    }

    fn structured(sym: &str, kind: &str, pretty: &str, algorithm: bool) -> Record {
        Record::Structured(
            Location::default(),
            json!({"sym": sym, "kind": kind, "pretty": pretty, "algorithm": algorithm}),
        )
    }

    fn def(line: u32, sym: &str) -> Record {
        target(AnalysisKind::Def, line, 0, sym)
    }

    /// web-locks' hook, a fenced-frame patch, and paragraphs which aren't
    /// either (a hook using another spec's steps as its action; a note; a
    /// paragraph without links).
    #[test]
    fn test_candidates_and_resolve() {
        let source = "\
Locks are released when documents unload.

Whenever the [=unloading document cleanup steps=] run with a [=/document=], [=terminate remaining locks and requests=] with its [=/agent=].

When {{toJSON()}} is called, run [=default toJSON steps=].

Add a step before step 23 of [=create navigation params by fetching=] that says:

Note: Whenever the [=unloading document cleanup steps=] run, nothing else happens.

When nothing links, nothing happens.
";
        let records = vec![
            use_at(3, 13, "SPEC_html_unloading@2Ddocument@2Dcleanup@2Dsteps"),
            use_at(3, 60, "SPEC_dom_concept@2Ddocument"),
            use_at(3, 76, "SPEC_web@2Dlocks_terminate"),
            use_at(5, 5, "SPEC_web@2Dlocks_tojson"),
            use_at(5, 32, "SPEC_webidl_default@2Dtojson@2Dsteps"),
            use_at(
                7,
                29,
                "SPEC_html_create@2Dnavigation@2Dparams@2Dby@2Dfetching",
            ),
            use_at(9, 19, "SPEC_html_unloading@2Ddocument@2Dcleanup@2Dsteps"),
        ];
        let found = candidates("web-locks", "web-locks/index.bs", source, &records);
        let lines: Vec<u32> = found.iter().map(|c| c.line).collect();
        assert_eq!(lines, vec![3, 5, 7]);
        assert_eq!(
            found[0].text,
            "Whenever the unloading document cleanup steps run with a document, terminate remaining locks and requests with its agent."
        );

        let mut definitions = Definitions::default();
        definitions.add(
            "html/source",
            &[
                structured(
                    "SPEC_html_unloading@2Ddocument@2Dcleanup@2Dsteps",
                    "specDfn",
                    "html unloading document cleanup steps",
                    false,
                ),
                structured(
                    "SPEC_html_create@2Dnavigation@2Dparams@2Dby@2Dfetching",
                    "specAlgorithm",
                    "html create navigation params by fetching",
                    false,
                ),
                def(100, "SPEC_html_unloading@2Ddocument@2Dcleanup@2Dsteps"),
                def(
                    200,
                    "SPEC_html_create@2Dnavigation@2Dparams@2Dby@2Dfetching",
                ),
            ],
        );
        definitions.add(
            "web-locks/index.bs",
            &[
                structured(
                    "SPEC_web@2Dlocks_terminate",
                    "specAlgorithm",
                    "web-locks terminate",
                    false,
                ),
                structured(
                    "SPEC_web@2Dlocks_tojson",
                    "method",
                    "web-locks Lock/toJSON()",
                    true,
                ),
            ],
        );
        definitions.add(
            "webidl/index.bs",
            &[structured(
                "SPEC_webidl_default@2Dtojson@2Dsteps",
                "specAlgorithm",
                "webidl default toJSON steps",
                false,
            )],
        );
        let extensions = resolve(&found, &definitions);
        let summary: Vec<(String, ExtensionKind, Option<String>, String)> = extensions
            .iter()
            .map(|e| {
                (
                    e.target.clone(),
                    e.kind.clone(),
                    e.step.clone(),
                    e.target_path.clone(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                (
                    "SPEC_html_unloading@2Ddocument@2Dcleanup@2Dsteps".to_string(),
                    ExtensionKind::Hook,
                    None,
                    "html/source".to_string()
                ),
                (
                    "SPEC_html_create@2Dnavigation@2Dparams@2Dby@2Dfetching".to_string(),
                    ExtensionKind::Patch,
                    Some("before step 23".to_string()),
                    "html/source".to_string()
                ),
            ]
        );
        // (The hook's action, its own steps' link after its clause.)
        assert_eq!(
            extensions[0].actions,
            vec![(3, 76, "SPEC_web@2Dlocks_terminate".to_string())]
        );
        assert!(extensions[1].actions.is_empty());
    }

    /// The hooks' edges: their action links' uses get their targets as other
    /// contexts (but not a use elsewhere, nor twice), and the targets their
    /// `hookedBy`.
    #[test]
    fn test_hook_edges() {
        let hook = |target: &str, line: u32, actions: Vec<(u32, u32, String)>| Extension {
            target: target.to_string(),
            target_path: "html/source".to_string(),
            kind: ExtensionKind::Hook,
            spec: "web-locks".to_string(),
            path: "web-locks/index.bs".to_string(),
            line,
            text: String::new(),
            step: None,
            members: vec![],
            actions,
        };
        let terminate = "SPEC_web@2Dlocks_terminate".to_string();
        let extensions = vec![
            hook("SPEC_html_cleanup", 3, vec![(3, 76, terminate.clone())]),
            hook(
                "SPEC_html_run@2Da@2Dworker",
                5,
                vec![(5, 31, terminate.clone())],
            ),
            hook(
                "SPEC_html_terminate@2Da@2Dworker",
                5,
                vec![(5, 31, terminate.clone())],
            ),
            // (A hook acting by steps without a link has no edge.)
            hook("SPEC_html_rendering", 7, vec![]),
        ];
        let (by_file, targets) = hook_edges(&extensions);
        assert_eq!(by_file.len(), 1);
        let edges = &by_file["web-locks/index.bs"];
        assert_eq!(edges.len(), 3);
        assert_eq!(
            targets.keys().cloned().collect::<Vec<_>>(),
            vec![
                "SPEC_html_cleanup".to_string(),
                "SPEC_html_run@2Da@2Dworker".to_string(),
                "SPEC_html_terminate@2Da@2Dworker".to_string(),
            ]
        );

        let existing = format!(
            "{}\n{}\n{}\n",
            r#"{"loc":"00003:76-118","target":1,"kind":"use","pretty":"terminate","sym":"SPEC_web@2Dlocks_terminate","context":"Termination","contextsym":"SPEC_web@2Dlocks_termination"}"#,
            r#"{"loc":"00005:31-73","target":1,"kind":"use","pretty":"terminate","sym":"SPEC_web@2Dlocks_terminate"}"#,
            r#"{"loc":"00009:4-46","target":1,"kind":"use","pretty":"terminate","sym":"SPEC_web@2Dlocks_terminate"}"#,
        );
        let (amended, changed) = add_hook_contexts(&existing, edges);
        assert_eq!(changed, 2);
        let values: Vec<serde_json::Value> = amended
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(values[0]["alsocontextsyms"], json!(["SPEC_html_cleanup"]));
        assert_eq!(values[0]["contextsym"], "SPEC_web@2Dlocks_termination");
        assert_eq!(
            values[1]["alsocontextsyms"],
            json!([
                "SPEC_html_run@2Da@2Dworker",
                "SPEC_html_terminate@2Da@2Dworker"
            ])
        );
        assert!(values[2].get("alsocontextsyms").is_none());
        let (again, changed) = add_hook_contexts(&amended, edges);
        assert_eq!((again.as_str(), changed), (amended.as_str(), 0));

        let mut definitions = Definitions::default();
        definitions.add("html/source", &[def(100, "SPEC_html_cleanup")]);
        let supplements = hook_supplements(&targets, &definitions);
        assert_eq!(supplements.len(), 1);
        let (path, records) = &supplements[0];
        assert_eq!(path, "html/source");
        let Record::Structured(loc, value) = &records[0] else {
            panic!("not a structured record");
        };
        assert_eq!(loc.lineno, 100);
        assert_eq!(value["supplement"], true);
        assert_eq!(value["hookedBy"], json!([terminate]));
    }

    /// Hooks into an agent's termination: web-locks' (acting by its own
    /// algorithm's link) and webdriver-bidi's (by the list of steps after its
    /// colon) hook into HTML's worker termination algorithms (not another
    /// spec's of the same names), and a user agent's termination isn't one.
    #[test]
    fn test_agent_terminates() {
        let source = "\
When an [=/agent=] terminates, [=terminate remaining locks and requests=] with the agent.

Whenever a [=worker event loop=] |event loop| is destroyed, either because the
worker comes to the end of its lifecycle, or prematurely via the [=terminate a
worker=] algorithm:

1. Let |realm| be its realm.

When the user agent terminates, [=terminate remaining locks and requests=] with every agent.
";
        let records = vec![
            use_at(1, 8, "SPEC_ecmascript_sec@2Dagents"),
            use_at(1, 31, "SPEC_spec@2Da_terminate"),
            use_at(3, 11, "SPEC_html_worker@2Devent@2Dloop"),
            use_at(4, 63, "SPEC_html_terminate@2Da@2Dworker"),
            use_at(9, 28, "SPEC_spec@2Da_terminate"),
        ];
        let found = candidates("spec-a", "spec-a/index.bs", source, &records);
        let summary: Vec<(u32, bool, bool)> = found
            .iter()
            .map(|c| (c.line, c.agent_terminates, c.runs_steps))
            .collect();
        assert_eq!(
            summary,
            vec![(1, true, false), (3, true, true), (9, false, false)]
        );

        let mut definitions = Definitions::default();
        definitions.add(
            "html/source",
            &[
                structured(
                    "SPEC_html_run@2Da@2Dworker",
                    "specAlgorithm",
                    "html run a worker",
                    false,
                ),
                structured(
                    "SPEC_html_terminate@2Da@2Dworker",
                    "specAlgorithm",
                    "html terminate a worker",
                    false,
                ),
                structured(
                    "SPEC_html_worker@2Devent@2Dloop",
                    "specDfn",
                    "html worker event loop",
                    false,
                ),
                def(10, "SPEC_html_run@2Da@2Dworker"),
                def(20, "SPEC_html_terminate@2Da@2Dworker"),
            ],
        );
        definitions.add(
            "other/index.bs",
            &[
                structured(
                    "SPEC_other_run@2Da@2Dworker",
                    "specAlgorithm",
                    "other run a worker",
                    false,
                ),
                def(5, "SPEC_other_run@2Da@2Dworker"),
            ],
        );
        definitions.add(
            "spec-a/index.bs",
            &[structured(
                "SPEC_spec@2Da_terminate",
                "specAlgorithm",
                "spec-a terminate remaining locks and requests",
                false,
            )],
        );
        let extensions = resolve(&found, &definitions);
        let summary: Vec<(u32, &str, Option<&str>)> = extensions
            .iter()
            .map(|e| (e.line, e.target.as_str(), e.step.as_deref()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (
                    1,
                    "SPEC_html_run@2Da@2Dworker",
                    Some("when its event loop is destroyed (its agent terminates)")
                ),
                (
                    1,
                    "SPEC_html_terminate@2Da@2Dworker",
                    Some("when the worker's agent terminates")
                ),
                (
                    3,
                    "SPEC_html_run@2Da@2Dworker",
                    Some("when its event loop is destroyed (its agent terminates)")
                ),
                (
                    3,
                    "SPEC_html_terminate@2Da@2Dworker",
                    Some("when the worker's agent terminates")
                ),
            ]
        );
        assert!(extensions.iter().all(|e| e.kind == ExtensionKind::Hook));
    }

    /// Other specs' members, by the definition and spec (not the definition's
    /// own spec's).
    #[test]
    fn test_member_extensions() {
        use super::super::webidl_specs::IdlDefinition;
        let d = |sym: &str, spec: &str, kind: &str, fors: &[&str], name: &str| IdlDefinition {
            sym: sym.to_string(),
            spec: spec.to_string(),
            kind: kind.to_string(),
            fors: fors.iter().map(|f| f.to_string()).collect(),
            name: name.to_string(),
        };
        let index = IdlIndex {
            definitions: vec![
                d(
                    "SPEC_sw_swgs",
                    "service-workers",
                    "class",
                    &[],
                    "ServiceWorkerGlobalScope",
                ),
                d(
                    "SPEC_sw_oninstall",
                    "service-workers",
                    "field",
                    &["ServiceWorkerGlobalScope"],
                    "oninstall",
                ),
                d(
                    "SPEC_push_onpush",
                    "push-api",
                    "field",
                    &["ServiceWorkerGlobalScope"],
                    "onpush",
                ),
                d(
                    "SPEC_push_onchange",
                    "push-api",
                    "field",
                    &["ServiceWorkerGlobalScope"],
                    "onpushsubscriptionchange",
                ),
                d(
                    "SPEC_notif_onclick",
                    "notifications",
                    "field",
                    &["ServiceWorkerGlobalScope"],
                    "onnotificationclick",
                ),
            ],
            includes: vec![],
        };
        let mut definitions = Definitions::default();
        definitions.add("service-workers/index.bs", &[def(10, "SPEC_sw_swgs")]);
        definitions.add(
            "push-api/index.html",
            &[def(40, "SPEC_push_onpush"), def(41, "SPEC_push_onchange")],
        );
        definitions.add(
            "notifications/notifications.bs",
            &[def(7, "SPEC_notif_onclick")],
        );
        let extensions = member_extensions(&index, &definitions);
        let summary: Vec<(String, String, u32, Vec<String>)> = extensions
            .iter()
            .map(|e| {
                (
                    e.spec.clone(),
                    e.path.clone(),
                    e.line,
                    e.members.iter().map(|(_, name)| name.clone()).collect(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                (
                    "push-api".to_string(),
                    "push-api/index.html".to_string(),
                    40,
                    vec!["onpush".to_string(), "onpushsubscriptionchange".to_string()]
                ),
                (
                    "notifications".to_string(),
                    "notifications/notifications.bs".to_string(),
                    7,
                    vec!["onnotificationclick".to_string()]
                ),
            ]
        );
        assert!(
            extensions
                .iter()
                .all(|e| e.target == "SPEC_sw_swgs" && e.kind == ExtensionKind::Members)
        );
    }
}
