//! A tree's WebIDL symbols' spec definitions, by WebIDL identity: WebIDL's
//! definitions (interfaces, mixins, namespaces, dictionaries, enums,
//! typedefs, callbacks) share one namespace, so a WebIDL member (ex: Gecko's
//! `FileSystemFileHandle.getFile`, webidl-analyze's
//! `WEBIDL_FileSystemFileHandle_getFile`) is the specs' definition of the
//! same member of the same definition (the File System Standard's
//! `<dfn method for=FileSystemFileHandle>getFile()</dfn>`), as the specs'
//! own cross-references (Bikeshed's `{{FileSystemFileHandle/getFile()}}`)
//! name it (decision 13, as asuth revised it on 2026-12-15).
//!
//! The specs' definitions are an `IdlIndex` of their analysis' structured
//! records (their kinds, what they're for, and names) and their IDL blocks'
//! `includes` statements, which a spec tree's spec-analyze writes
//! (`--idl-out`) for the trees citing its specs (`--spec-index`).
//!
//! Rules, in order (see `Matcher::match_symbol`):
//! - The definitions with the symbol's identity: its definition's, or its
//!   member's of its definition (a definition for several, ex: Bikeshed's
//!   `for="DOMMatrixReadOnly, DOMMatrix"`, is each's).
//! - Else, a member of an interface which the specs define on a mixin it
//!   includes (by the tree's `includes` or the specs'), or of a mixin which
//!   they define on an interface including it.
//! - Else, a constructor without a definition of its own (ex: HTML's
//!   `[HTMLConstructor]`s): its interface's definition.
//! - Of several definitions in different specs, those of the current level
//!   of their series (whose shortname is the series'), and not of specs
//!   which another of the candidates' succeeds.
//!
//! One definition left is the symbol's spec definition; several (ex: a
//! method's overloads, defined each with its own id, or a member that two
//! specs define, ex: `MouseEvent.clientX` in CSSOM View and Pointer Events)
//! are candidates, for a search.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use lazy_static::lazy_static;
use regex::Regex;
use serde::{Deserialize, Serialize};

use super::SpecsConfig;
use crate::semantic_analyzer::Record;

lazy_static! {
    /// A block of WebIDL in a spec's source: Bikeshed's and ReSpec's `<pre
    /// class=idl>` (or `<xmp>`), and Wattsi's `<pre><code class=idl>`.
    static ref IDL_BLOCK: Regex = Regex::new(
        r#"(?is)<(pre|xmp|code)\b[^>]*\bclass\s*=\s*["']?[^"'>]*\bidl\b[^>]*>(.*?)</(?:pre|xmp|code)>"#
    )
    .unwrap();
    /// A tag, in an IDL block (ex: Wattsi's `<span data-x>`s).
    static ref TAG: Regex = Regex::new(r"<[^>]*>").unwrap();
    /// A WebIDL comment.
    static ref COMMENT: Regex = Regex::new(r"(?s)//[^\n]*|/\*.*?\*/").unwrap();
    /// A WebIDL `includes` statement: the interface, and the mixin.
    static ref INCLUDES: Regex = Regex::new(r"\b([A-Za-z_]\w*)\s+includes\s+([A-Za-z_]\w*)\s*;").unwrap();
    /// An identifier in a definition's text.
    static ref IDENT: Regex = Regex::new(r"[A-Za-z_][A-Za-z0-9_-]*").unwrap();
}

/// A spec's IDL definition: its symbol, its spec's shortname, its structured
/// record's kind, what it's for (if it's a member), and its name.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct IdlDefinition {
    pub sym: String,
    pub spec: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty", rename = "for")]
    pub fors: Vec<String>,
    pub name: String,
}

/// The specs' IDL definitions and `includes` statements (interface, mixin).
#[derive(Debug, Default, Deserialize, Serialize)]
pub struct IdlIndex {
    pub definitions: Vec<IdlDefinition>,
    pub includes: Vec<(String, String)>,
}

/// The kinds of IDL definitions' structured records (see `dfn_kind`).
const DEFINITION_KINDS: &[&str] = &["class", "enum", "typedef", "callback"];
const MEMBER_KINDS: &[&str] = &["method", "field", "const"];

impl IdlIndex {
    pub fn load(path: &Path) -> Result<IdlIndex, String> {
        let text =
            std::fs::read_to_string(path).map_err(|e| format!("{}: {}", path.display(), e))?;
        serde_json::from_str(&text).map_err(|e| format!("{}: {}", path.display(), e))
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let text = serde_json::to_string(self).map_err(|e| e.to_string())?;
        std::fs::write(path, text).map_err(|e| format!("{}: {}", path.display(), e))
    }

    /// Add the IDL definitions of a spec's (with `shortname`) analysis'
    /// records: their structured records' kinds, and their pretty names'
    /// ("<shortname> <for>/<text>", with what they're for comma-separated in
    /// Wattsi's, or their `for` list, for Bikeshed's definitions for several)
    /// identities.
    pub fn add_records(&mut self, shortname: &str, records: &[Record]) {
        let mut seen: HashSet<String> = self.definitions.iter().map(|d| d.sym.clone()).collect();
        for record in records {
            let Record::Structured(_, value) = record else {
                continue;
            };
            if value["implKind"] != "spec" || value["supplement"] == true {
                continue;
            }
            let (Some(sym), Some(kind), Some(pretty)) = (
                value["sym"].as_str(),
                value["kind"].as_str(),
                value["pretty"].as_str(),
            ) else {
                continue;
            };
            if !sym.starts_with("SPEC_") || seen.contains(sym) {
                continue;
            }
            let Some(rest) = pretty
                .strip_prefix(shortname)
                .and_then(|rest| rest.strip_prefix(' '))
            else {
                continue;
            };
            let definition = if DEFINITION_KINDS.contains(&kind) {
                IdlDefinition {
                    sym: sym.to_string(),
                    spec: shortname.to_string(),
                    kind: kind.to_string(),
                    fors: vec![],
                    name: rest.trim().to_string(),
                }
            } else if MEMBER_KINDS.contains(&kind) {
                let Some((first_for, text)) = rest.split_once('/') else {
                    continue;
                };
                // (Not an internal slot, ex: HTML's [[CryptographicNonce]].)
                if text.starts_with("[[") {
                    continue;
                }
                let fors: Vec<String> = match value["for"].as_array() {
                    Some(fors) => fors
                        .iter()
                        .filter_map(|f| Some(f.as_str()?.trim().to_string()))
                        .collect(),
                    None => first_for.split(',').map(|f| f.trim().to_string()).collect(),
                };
                let name = member_name(kind, text, &fors);
                if name.is_empty() {
                    continue;
                }
                IdlDefinition {
                    sym: sym.to_string(),
                    spec: shortname.to_string(),
                    kind: kind.to_string(),
                    fors,
                    name,
                }
            } else {
                continue;
            };
            seen.insert(definition.sym.clone());
            self.definitions.push(definition);
        }
    }

    /// Add the `includes` statements of a spec's source's IDL blocks.
    pub fn add_includes(&mut self, source: &str) {
        for pair in idl_includes(source) {
            if !self.includes.contains(&pair) {
                self.includes.push(pair);
            }
        }
    }
}

/// The `includes` statements of a spec's source's IDL blocks, as (interface,
/// mixin).
pub fn idl_includes(source: &str) -> Vec<(String, String)> {
    let mut out = vec![];
    for block in IDL_BLOCK.captures_iter(source) {
        let text = TAG.replace_all(&block[2], "");
        let text = COMMENT.replace_all(&text, "");
        for m in INCLUDES.captures_iter(&text) {
            out.push((m[1].to_string(), m[2].to_string()));
        }
    }
    out
}

/// A member definition's name, from its text: the identifier before its
/// arguments, or its last (a dfn's text can have its type, ex: Bikeshed's
/// "sequence<object> getKeyframes()"); a constructor's, "constructor" (its
/// text is "constructor(init)", or, in older specs, its interface's name).
fn member_name(kind: &str, text: &str, fors: &[String]) -> String {
    let before = text.split('(').next().unwrap_or(text);
    let name = IDENT
        .find_iter(before)
        .last()
        .map_or_else(|| before.trim().to_string(), |m| m.as_str().to_string());
    if kind == "method" && (name == "constructor" || fors.iter().any(|f| *f == name)) {
        return "constructor".to_string();
    }
    name
}

/// What a WebIDL symbol (by its structured record's kind and pretty name)
/// is: a definition, or a method or a field (an attribute, a constant, a
/// dictionary member) of one.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Coarse {
    Definition,
    Method,
    Field,
}

fn coarse_kind(kind: &str) -> Option<Coarse> {
    match kind {
        "class" | "enum" | "typedef" | "callback" => Some(Coarse::Definition),
        "method" => Some(Coarse::Method),
        "field" | "const" => Some(Coarse::Field),
        _ => None,
    }
}

/// A WebIDL symbol's spec definitions.
#[derive(Clone, Debug, PartialEq)]
pub enum SpecMatch {
    /// The one definition.
    Definition(String),
    /// Several, for a search.
    Candidates(Vec<String>),
}

/// How a symbol's definitions were found (see the module's rules).
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, PartialOrd, Ord)]
pub enum Via {
    Identity,
    Includes,
    ConstructorInterface,
}

/// The symbol's binding slot kind for its spec definition (see
/// `BindingSlotKind`): its definition's ("interface", "const" for an enum),
/// a method's, a dictionary member's ("member"), a constant's or an
/// attribute's.
pub fn slot_kind(kind: &str, pretty: &str, definition_kind: &str) -> &'static str {
    match (kind, definition_kind) {
        ("method", _) => "method",
        (_, "const") => "const",
        ("const", _) if !pretty.contains("::") && !pretty.contains('.') => "const",
        ("class", _) => "interface",
        _ if pretty.contains('.') && !pretty.contains("::") => "member",
        ("field", _) => "attribute",
        _ => "interface",
    }
}

/// The specs' IDL definitions by identity, with what's needed for the rules.
pub struct Matcher<'a> {
    index: &'a IdlIndex,
    by_sym: HashMap<&'a str, usize>,
    by_key: HashMap<(Option<&'a str>, &'a str, Coarse), Vec<usize>>,
    spec_includes: HashMap<&'a str, Vec<&'a str>>,
    spec_included_by: HashMap<&'a str, Vec<&'a str>>,
    series: HashMap<String, String>,
    successors: HashMap<String, Vec<String>>,
}

impl<'a> Matcher<'a> {
    pub fn new(index: &'a IdlIndex, config: &SpecsConfig) -> Matcher<'a> {
        let mut by_key: HashMap<(Option<&str>, &str, Coarse), Vec<usize>> = HashMap::new();
        for (i, d) in index.definitions.iter().enumerate() {
            let Some(coarse) = coarse_kind(&d.kind) else {
                continue;
            };
            if d.fors.is_empty() {
                by_key.entry((None, &d.name, coarse)).or_default().push(i);
            }
            for f in &d.fors {
                by_key
                    .entry((Some(f), &d.name, coarse))
                    .or_default()
                    .push(i);
            }
        }
        let mut spec_includes: HashMap<&str, Vec<&str>> = HashMap::new();
        let mut spec_included_by: HashMap<&str, Vec<&str>> = HashMap::new();
        for (interface, mixin) in &index.includes {
            spec_includes.entry(interface).or_default().push(mixin);
            spec_included_by.entry(mixin).or_default().push(interface);
        }
        let by_name: HashMap<&str, &str> = config
            .specs
            .iter()
            .map(|s| (s.name.as_str(), s.shortname()))
            .collect();
        let series = config
            .specs
            .iter()
            .map(|s| (s.shortname().to_string(), s.series().to_string()))
            .collect();
        let successors = config
            .specs
            .iter()
            .map(|s| {
                (
                    s.shortname().to_string(),
                    s.successors
                        .iter()
                        .map(|n| by_name.get(n.as_str()).copied().unwrap_or(n).to_string())
                        .collect(),
                )
            })
            .collect();
        let by_sym = index
            .definitions
            .iter()
            .enumerate()
            .map(|(i, d)| (d.sym.as_str(), i))
            .collect();
        Matcher {
            index,
            by_sym,
            by_key,
            spec_includes,
            spec_included_by,
            series,
            successors,
        }
    }

    /// Whether the specs have IDL definitions.
    pub fn is_empty(&self) -> bool {
        self.index.definitions.is_empty()
    }

    /// The structured record kind of a spec definition, if it's one.
    pub fn kind_of(&self, sym: &str) -> Option<&str> {
        self.by_sym
            .get(sym)
            .map(|&i| self.index.definitions[i].kind.as_str())
    }

    fn lookup(&self, dfor: Option<&str>, name: &str, coarse: Coarse) -> Vec<usize> {
        self.by_key
            .get(&(dfor, name, coarse))
            .cloned()
            .unwrap_or_default()
    }

    /// The spec definitions of a WebIDL symbol, by its structured record's
    /// kind and pretty name ("Definition", "Definition::member", or a
    /// dictionary's "Dictionary.member", as webidl-analyze's), with the
    /// tree's `includes` (`tree_includes`: the mixins of each interface).
    pub fn match_symbol(
        &self,
        kind: &str,
        pretty: &str,
        tree_includes: &HashMap<String, Vec<String>>,
    ) -> Option<(SpecMatch, Via)> {
        let coarse = coarse_kind(kind)?;
        let (dfor, name) = match pretty.split_once("::").or_else(|| pretty.split_once('.')) {
            Some((d, m)) => (Some(d), m),
            None => (None, pretty),
        };
        // (A definition, ex: an enum, which webidl-analyze's kind is "const"
        // for.)
        let coarse = if dfor.is_none() {
            Coarse::Definition
        } else {
            coarse
        };
        let mut found = self.lookup(dfor, name, coarse);
        let mut via = Via::Identity;
        if found.is_empty()
            && let Some(dfor) = dfor
        {
            let tree_included_by: Vec<&str> = tree_includes
                .iter()
                .filter(|(_, mixins)| mixins.iter().any(|m| m == dfor))
                .map(|(interface, _)| interface.as_str())
                .collect();
            let empty = vec![];
            let others: [Vec<&str>; 4] = [
                tree_includes
                    .get(dfor)
                    .map(|m| m.iter().map(String::as_str).collect())
                    .unwrap_or_default(),
                self.spec_includes.get(dfor).unwrap_or(&empty).clone(),
                self.spec_included_by.get(dfor).unwrap_or(&empty).clone(),
                tree_included_by,
            ];
            for group in others {
                for other in group {
                    for i in self.lookup(Some(other), name, coarse) {
                        if !found.contains(&i) {
                            found.push(i);
                        }
                    }
                }
                if !found.is_empty() {
                    via = Via::Includes;
                    break;
                }
            }
            if found.is_empty() && name == "constructor" {
                found = self.lookup(None, dfor, Coarse::Definition);
                via = Via::ConstructorInterface;
            }
        }
        if found.is_empty() {
            return None;
        }
        let found = self.prefer(found);
        let syms: Vec<String> = found
            .iter()
            .map(|&i| self.index.definitions[i].sym.clone())
            .collect();
        Some(match syms.as_slice() {
            [sym] => (SpecMatch::Definition(sym.clone()), via),
            _ => (SpecMatch::Candidates(syms), via),
        })
    }

    /// Of definitions in several specs, those not in a spec which another
    /// one's succeeds, and of each series', those of its current level (whose
    /// shortname is the series').
    fn prefer(&self, found: Vec<usize>) -> Vec<usize> {
        let specs: HashSet<&str> = found
            .iter()
            .map(|&i| self.index.definitions[i].spec.as_str())
            .collect();
        if specs.len() < 2 {
            return found;
        }
        let kept: Vec<usize> = found
            .iter()
            .copied()
            .filter(|&i| {
                let spec = &self.index.definitions[i].spec;
                !self
                    .successors
                    .get(spec)
                    .is_some_and(|succ| succ.iter().any(|s| specs.contains(s.as_str())))
            })
            .collect();
        let kept = if kept.is_empty() { found } else { kept };
        let series_of = |i: usize| {
            let spec = &self.index.definitions[i].spec;
            self.series
                .get(spec)
                .cloned()
                .unwrap_or_else(|| spec.clone())
        };
        let mut out = vec![];
        let all_series: Vec<String> = {
            let mut s: Vec<String> = kept.iter().map(|&i| series_of(i)).collect();
            s.sort();
            s.dedup();
            s
        };
        for series in all_series {
            let in_series: Vec<usize> = kept
                .iter()
                .copied()
                .filter(|&i| series_of(i) == series)
                .collect();
            let current: Vec<usize> = in_series
                .iter()
                .copied()
                .filter(|&i| self.index.definitions[i].spec == series)
                .collect();
            out.extend(if current.is_empty() {
                in_series
            } else {
                current
            });
        }
        out.sort();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_format::analysis::Location;
    use serde_json::json;

    fn record(value: serde_json::Value) -> Record {
        Record::Structured(Location::default(), value)
    }

    fn structured(sym: &str, kind: &str, pretty: &str) -> Record {
        record(json!({"sym": sym, "kind": kind, "pretty": pretty, "implKind": "spec"}))
    }

    /// The identities of the specs' definitions: definitions; members, by
    /// their names (with types, arguments, constructors), and all of what
    /// they're for (Wattsi's comma-separated, Bikeshed's `for` list); not
    /// internal slots, other kinds, or other specs' records.
    #[test]
    fn test_add_records() {
        let mut index = IdlIndex::default();
        index.add_records(
            "fs",
            &[
                structured("SPEC_fs_fsfh", "class", "fs FileSystemFileHandle"),
                structured("SPEC_fs_getfile", "method", "fs FileSystemFileHandle/getFile()"),
                structured(
                    "SPEC_fs_kf",
                    "method",
                    "fs KeyframeEffect/sequence<object> getKeyframes()",
                ),
                structured("SPEC_fs_ctor", "method", "fs FileSystemObserver/constructor(callback)"),
                structured("SPEC_fs_old_ctor", "method", "fs Old/Old(init)"),
                structured("SPEC_fs_rv", "method", "fs HTMLObjectElement,HTMLInputElement/reportValidity()"),
                record(json!({"sym": "SPEC_fs_m44", "kind": "field", "pretty": "fs DOMMatrixReadOnly/m44", "implKind": "spec", "for": ["DOMMatrixReadOnly", "DOMMatrix"]})),
                structured("SPEC_fs_slot", "field", "fs HTMLElement/[[Slot]]"),
                structured("SPEC_fs_concept", "specDfn", "fs file"),
                structured("SPEC_other_x", "class", "other X"),
                record(json!({"sym": "SPEC_fs_fsfh", "supplement": true, "docs": []})),
            ],
        );
        let ids: Vec<(String, Vec<String>, String)> = index
            .definitions
            .iter()
            .map(|d| (d.sym.clone(), d.fors.clone(), d.name.clone()))
            .collect();
        let s = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            ids,
            vec![
                (
                    "SPEC_fs_fsfh".to_string(),
                    vec![],
                    "FileSystemFileHandle".to_string()
                ),
                (
                    "SPEC_fs_getfile".to_string(),
                    s(&["FileSystemFileHandle"]),
                    "getFile".to_string()
                ),
                (
                    "SPEC_fs_kf".to_string(),
                    s(&["KeyframeEffect"]),
                    "getKeyframes".to_string()
                ),
                (
                    "SPEC_fs_ctor".to_string(),
                    s(&["FileSystemObserver"]),
                    "constructor".to_string()
                ),
                (
                    "SPEC_fs_old_ctor".to_string(),
                    s(&["Old"]),
                    "constructor".to_string()
                ),
                (
                    "SPEC_fs_rv".to_string(),
                    s(&["HTMLObjectElement", "HTMLInputElement"]),
                    "reportValidity".to_string()
                ),
                (
                    "SPEC_fs_m44".to_string(),
                    s(&["DOMMatrixReadOnly", "DOMMatrix"]),
                    "m44".to_string()
                ),
            ]
        );
    }

    /// The `includes` statements of IDL blocks, Wattsi's with their tags,
    /// not prose's or comments'.
    #[test]
    fn test_add_includes() {
        let mut index = IdlIndex::default();
        index.add_includes(
            r#"<p>Window includes Prose; isn't IDL.</p>
<pre class=idl>
Navigator includes NavigatorStorage;
// Navigator includes Commented;
</pre>
<pre><code class="idl"><span data-x="">Window</span> includes <span>WindowOrWorkerGlobalScope</span>;</code></pre>
<xmp class="idl extract">WorkerNavigator includes NavigatorStorage;</xmp>"#,
        );
        assert_eq!(
            index.includes,
            vec![
                ("Navigator".to_string(), "NavigatorStorage".to_string()),
                (
                    "Window".to_string(),
                    "WindowOrWorkerGlobalScope".to_string()
                ),
                (
                    "WorkerNavigator".to_string(),
                    "NavigatorStorage".to_string()
                ),
            ]
        );
    }

    fn config() -> SpecsConfig {
        toml::from_str(
            r#"
            [[spec]]
            name = "fs"
            [[spec]]
            name = "css-view-transitions-1"
            shortname = "css-view-transitions"
            series = "css-view-transitions"
            [[spec]]
            name = "css-view-transitions-2"
            series = "css-view-transitions"
            [[spec]]
            name = "old"
            successors = ["fs"]
            [[spec]]
            name = "cssom-view"
            [[spec]]
            name = "pointerevents"
            [[spec]]
            name = "html"
            [[spec]]
            name = "netinfo"
            "#,
        )
        .unwrap()
    }

    fn def(sym: &str, spec: &str, kind: &str, fors: &[&str], name: &str) -> IdlDefinition {
        IdlDefinition {
            sym: sym.to_string(),
            spec: spec.to_string(),
            kind: kind.to_string(),
            fors: fors.iter().map(|f| f.to_string()).collect(),
            name: name.to_string(),
        }
    }

    /// The rules: identity (and definitions for several), includes (the
    /// tree's and the specs'), constructors' interfaces, the series'
    /// current levels and successors, and candidates.
    #[test]
    fn test_match_symbol() {
        let index = IdlIndex {
            definitions: vec![
                def(
                    "SPEC_fs_getfile",
                    "fs",
                    "method",
                    &["FileSystemFileHandle"],
                    "getFile",
                ),
                def("SPEC_fs_fsfh", "fs", "class", &[], "FileSystemFileHandle"),
                def(
                    "SPEC_fs_opts",
                    "fs",
                    "class",
                    &[],
                    "FileSystemCreateWritableOptions",
                ),
                def(
                    "SPEC_fs_keep",
                    "fs",
                    "field",
                    &["FileSystemCreateWritableOptions"],
                    "keepExistingData",
                ),
                def("SPEC_fs_mode", "fs", "enum", &[], "FileSystemHandleKind"),
                def(
                    "SPEC_fs_m44",
                    "fs",
                    "field",
                    &["DOMMatrixReadOnly", "DOMMatrix"],
                    "m44",
                ),
                def(
                    "SPEC_old_getfile",
                    "old",
                    "method",
                    &["FileSystemFileHandle"],
                    "getFile",
                ),
                def(
                    "SPEC_cvt_ready",
                    "css-view-transitions",
                    "field",
                    &["ViewTransition"],
                    "ready",
                ),
                def(
                    "SPEC_cvt2_ready",
                    "css-view-transitions-2",
                    "field",
                    &["ViewTransition"],
                    "ready",
                ),
                def(
                    "SPEC_cssom_clientx",
                    "cssom-view",
                    "field",
                    &["MouseEvent"],
                    "clientX",
                ),
                def(
                    "SPEC_pe_clientx",
                    "pointerevents",
                    "field",
                    &["MouseEvent"],
                    "clientX",
                ),
                def(
                    "SPEC_html_stroke",
                    "html",
                    "method",
                    &["CanvasDrawPath"],
                    "stroke",
                ),
                def(
                    "SPEC_html_stroke_path",
                    "html",
                    "method",
                    &["CanvasDrawPath"],
                    "stroke",
                ),
                def("SPEC_html_div", "html", "class", &[], "HTMLDivElement"),
                def(
                    "SPEC_netinfo_conn",
                    "netinfo",
                    "field",
                    &["NavigatorNetworkInformation"],
                    "connection",
                ),
                def(
                    "SPEC_html_offset",
                    "html",
                    "field",
                    &["HTMLElement"],
                    "offsetTop",
                ),
            ],
            includes: vec![(
                "Navigator".to_string(),
                "NavigatorNetworkInformation".to_string(),
            )],
        };
        let config = config();
        let matcher = Matcher::new(&index, &config);
        let tree_includes: HashMap<String, Vec<String>> = [(
            "HTMLElement".to_string(),
            vec!["ElementOffsetAttributes".to_string()],
        )]
        .into();
        let m = |kind: &str, pretty: &str| matcher.match_symbol(kind, pretty, &tree_includes);
        let one = |sym: &str, via: Via| Some((SpecMatch::Definition(sym.to_string()), via));
        // (Superseding: "old" is succeeded by "fs".)
        assert_eq!(
            m("method", "FileSystemFileHandle::getFile"),
            one("SPEC_fs_getfile", Via::Identity)
        );
        assert_eq!(
            m("class", "FileSystemFileHandle"),
            one("SPEC_fs_fsfh", Via::Identity)
        );
        assert_eq!(
            m("class", "FileSystemCreateWritableOptions"),
            one("SPEC_fs_opts", Via::Identity)
        );
        assert_eq!(
            m("field", "FileSystemCreateWritableOptions.keepExistingData"),
            one("SPEC_fs_keep", Via::Identity)
        );
        assert_eq!(
            m("const", "FileSystemHandleKind"),
            one("SPEC_fs_mode", Via::Identity)
        );
        assert_eq!(
            m("field", "DOMMatrix::m44"),
            one("SPEC_fs_m44", Via::Identity)
        );
        assert_eq!(
            m("field", "ViewTransition::ready"),
            one("SPEC_cvt_ready", Via::Identity)
        );
        assert_eq!(
            m("field", "Navigator::connection"),
            one("SPEC_netinfo_conn", Via::Includes)
        );
        assert_eq!(
            m("field", "ElementOffsetAttributes::offsetTop"),
            one("SPEC_html_offset", Via::Includes)
        );
        assert_eq!(
            m("method", "HTMLDivElement::constructor"),
            one("SPEC_html_div", Via::ConstructorInterface)
        );
        assert_eq!(
            m("field", "MouseEvent::clientX"),
            Some((
                SpecMatch::Candidates(vec![
                    "SPEC_cssom_clientx".to_string(),
                    "SPEC_pe_clientx".to_string()
                ]),
                Via::Identity
            ))
        );
        assert_eq!(
            m("method", "CanvasDrawPath::stroke"),
            Some((
                SpecMatch::Candidates(vec![
                    "SPEC_html_stroke".to_string(),
                    "SPEC_html_stroke_path".to_string()
                ]),
                Via::Identity
            ))
        );
        assert_eq!(m("method", "Window::getInterface"), None);
        assert_eq!(m("class", "MozThing"), None);
    }

    #[test]
    fn test_slot_kind() {
        assert_eq!(slot_kind("method", "A::b", "method"), "method");
        assert_eq!(slot_kind("class", "A", "class"), "interface");
        assert_eq!(slot_kind("const", "AnEnum", "enum"), "const");
        assert_eq!(slot_kind("field", "Node::ELEMENT_NODE", "const"), "const");
        assert_eq!(slot_kind("field", "Node::nodeType", "field"), "attribute");
        assert_eq!(slot_kind("field", "Dict.member", "field"), "member");
    }
}
