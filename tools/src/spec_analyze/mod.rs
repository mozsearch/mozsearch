//! The analysis of web specs' sources (`spec-analyze`): the terms they
//! define and their references to them (and to other specs' terms), as
//! analysis records of `SPEC_<shortname>_<anchor>` symbols, where the anchor
//! is the term's id in the rendered spec, so that a URL to the rendered spec
//! names the symbol.
//!
//! The specs are a tree's `specs.toml`'s (see `SpecsConfig`), and each is
//! analyzed according to its format:
//! - `wattsi`: the HTML Standard's `source`, whose cross-references we
//!   resolve as Wattsi does (see `wattsi`);
//! - `ecmarkup`: ECMA-262's (and TC39's other specs') `spec.html`, which we
//!   link as ecmarkup does (see `ecmarkup`);
//! - `bikeshed`: Bikeshed's `.bs` sources, whose definitions and references
//!   Bikeshed itself finds, with their positions (`bikeshed index`, see
//!   `bikeshed`);
//! - `respec`: ReSpec's `index.html`s (ex: W3C's WebRTC), whose ids we give
//!   as ReSpec does in the browser (see `respec`).
//!
//! Records' contexts are the spec's sections and algorithms (as the spec
//! tokenizer's, see `spec_tokenizer::html_contexts`), and within an
//! algorithm's steps, the step's number (ex: "navigate step 12.6").  An
//! algorithm without a definition of its own is what its intro names (ex: a
//! method's steps after "The <code data-x="...">foo()</code> method steps
//! are:", see `intro_context`), or else its section's (ex: "Data state step
//! 2"), and non-normative blocks in algorithms (notes, examples; see
//! `spec_tokenizer::non_normative_ranges`) are their sections', so their
//! references aren't the algorithms' calls (see `section_step_context`).
//!
//! Definitions also get structured records (see `spec_structured`), with
//! kinds from their types (see `dfn_kind`), their parents (by what they're
//! `for`, see `ForResolver`), and their anchors' URLs in the rendered spec.
//! Algorithms' kinds are callable (`specAlgorithm`, and `specAbstractOp` for
//! ecmarkup's abstract operations), so the references in their steps are
//! calls, for diagrams and traversals across specs.

pub mod algorithm_vars;
pub mod bcd;
pub mod bikeshed;
pub mod citations;
pub mod ecmarkup;
pub mod extensions;
pub mod markup;
pub mod respec;
pub mod stale;
pub mod wattsi;
pub mod webidl_defs;
pub mod webidl_specs;
pub mod xref;

use std::ops::Range;
use std::path::{Path, PathBuf};

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::json;

use crate::file_format::analysis::{AnalysisKind, Location, SourceRange};
use crate::semantic_analyzer::{Record, source_record, target_record};

/// A tree's specs (ex: the wubspecs tree's `specs.toml`, which also
/// configures its forest; see `spec_forest::ForestConfig`).
#[derive(Debug, Default, Deserialize)]
pub struct SpecsConfig {
    #[serde(default, rename = "spec")]
    pub specs: Vec<SpecEntry>,
    /// The directory of the `specs.toml`, which specs' `index`es are
    /// relative to.
    #[serde(skip)]
    pub dir: PathBuf,
    /// The specs' URLs (their `rendered`, `aliases` and `old_urls`, without
    /// their schemes), and the specs (by their index) whose they are and
    /// whether they're old: for `url_target`, built when it's first used
    /// (so the specs mustn't change after).  (Matching each of a rendered
    /// spec's links against every spec's URLs took most of the HTML
    /// Standard's page's rendering with wubspecs' specs.)
    #[serde(skip)]
    url_index: std::sync::OnceLock<HashMap<String, Vec<(usize, bool)>>>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum SpecFormat {
    Wattsi,
    Ecmarkup,
    Bikeshed,
    Respec,
}

impl SpecFormat {
    /// Its name, as specs.toml's `format`s say it.
    pub fn name(self) -> &'static str {
        match self {
            SpecFormat::Wattsi => "wattsi",
            SpecFormat::Ecmarkup => "ecmarkup",
            SpecFormat::Bikeshed => "bikeshed",
            SpecFormat::Respec => "respec",
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct SpecEntry {
    /// The spec's directory in the forest.
    pub name: String,
    /// The spec's shortname, for its symbols (default: its name), as in the
    /// browser-specs index (ex: "ecmascript" for ECMA-262).
    #[serde(default)]
    pub shortname: Option<String>,
    /// The spec's directory in the tree (default: its name).
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub format: Option<SpecFormat>,
    /// The spec's source, in its directory (default: `source` for Wattsi,
    /// `spec.html` for ecmarkup, `index.bs` for Bikeshed, and `index.html`
    /// for ReSpec).
    #[serde(default)]
    pub source: Option<String>,
    /// For Bikeshed, the spec's index (`bikeshed index --json`'s output) to
    /// use rather than running Bikeshed, relative to the `specs.toml` (ex:
    /// for the test tree, which doesn't have Bikeshed).
    #[serde(default)]
    pub index: Option<String>,
    /// For Bikeshed, with an `index`, the spec's rendering (`bikeshed index
    /// --html`'s output, see `rendered_specs::bikeshed`), relative to the
    /// `specs.toml`.
    #[serde(default)]
    pub output: Option<String>,
    /// The rendered spec's URL, which its anchors are fragments of, and which
    /// other specs' references to it start with (ex:
    /// "https://dom.spec.whatwg.org/").
    #[serde(default)]
    pub rendered: Option<String>,
    /// Other URLs of the rendered spec, which references to it can start
    /// with, ex: its series' unversioned URL for the current level of a CSS
    /// spec ("https://drafts.csswg.org/css-grid/" for css-grid-2).
    #[serde(default)]
    pub aliases: Vec<String>,
    /// The shortname of the spec's series, if it's not its shortname (ex:
    /// "css-sizing" for css-sizing-4, whose series' current specification,
    /// css-sizing-3, has the series' shortname), as in the browser-specs
    /// index.
    #[serde(default)]
    pub series: Option<String>,
    /// The shortnames of the specs which have its content now (ex: "html" for
    /// sanitizer-api), as the browser-specs index's `obsoletedBy`.
    #[serde(default)]
    pub successors: Vec<String>,
    /// Outdated URLs which code still cites for the spec's anchors: its own
    /// old ones (ex: "https://drafts.fxtf.org/filter-effects-1/", an old host's)
    /// or those of the obsolete specs it superseded (ex: the W3C's HTML5
    /// drafts' for the HTML Standard), which a tree's config gives (see
    /// scripts/browser-specs-to-toml.py's overrides).  Citations by them are of
    /// the spec's anchors, but say that they're by outdated URLs (see
    /// `citations`), rather than seeming to be up-to-date references.
    #[serde(default)]
    pub old_urls: Vec<String>,
}

impl SpecEntry {
    pub fn shortname(&self) -> &str {
        self.shortname.as_deref().unwrap_or(&self.name)
    }

    /// The style of its publisher's own specs, which its rendered view has
    /// by default (see mozsearch.css's `data-sp-style`): the WHATWG's (the
    /// HTML Standard's, Wattsi's, and Bikeshed's specs' on
    /// `*.spec.whatwg.org`), TC39's (ecmarkup's), or else the W3C's (ReSpec's,
    /// and the W3C's, the CSSWG's, the WICG's and others' Bikeshed specs').
    pub fn style(&self) -> &'static str {
        let host = self
            .rendered
            .as_deref()
            .and_then(|url| url.split_once("://"))
            .and_then(|(_, rest)| rest.split('/').next());
        match self.format {
            Some(SpecFormat::Wattsi) => "whatwg",
            Some(SpecFormat::Ecmarkup) => "tc39",
            Some(SpecFormat::Bikeshed) if host.is_some_and(|host| host.ends_with(".spec.whatwg.org")) => {
                "whatwg"
            }
            _ => "w3c",
        }
    }

    /// The attributes of its rendered view's article saying its style (see
    /// `style`) and its format, which mozsearch.css's rules for its style
    /// follow (ex: a ReSpec spec's notes' labels, which its sources don't
    /// have).
    pub fn style_attributes(&self) -> String {
        format!(
            r#" data-sp-style="{}" data-sp-format="{}""#,
            self.style(),
            self.format.map_or("", SpecFormat::name)
        )
    }

    pub fn series(&self) -> &str {
        self.series.as_deref().unwrap_or(self.shortname())
    }

    pub fn dir(&self) -> &str {
        self.path.as_deref().unwrap_or(&self.name)
    }

    /// The path of the spec's source in the tree, if its format has one.
    pub fn source_path(&self) -> Option<String> {
        let source = match (self.format?, &self.source) {
            (_, Some(source)) => source.as_str(),
            (SpecFormat::Wattsi, None) => "source",
            (SpecFormat::Ecmarkup, None) => "spec.html",
            (SpecFormat::Bikeshed, None) => "index.bs",
            (SpecFormat::Respec, None) => "index.html",
        };
        Some(match self.dir() {
            "" => source.to_string(),
            dir => format!("{}/{}", dir, source),
        })
    }
}

impl SpecsConfig {
    pub fn load(path: &Path) -> Result<SpecsConfig, String> {
        let text =
            std::fs::read_to_string(path).map_err(|e| format!("{}: {}", path.display(), e))?;
        let mut config: SpecsConfig =
            toml::from_str(&text).map_err(|e| format!("{}: {}", path.display(), e))?;
        config.dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
        Ok(config)
    }

    /// The URL of an anchor in the rendered spec with `shortname`, if it's
    /// configured.
    pub fn rendered_url(&self, shortname: &str, anchor: &str) -> Option<String> {
        let spec = self
            .specs
            .iter()
            .find(|spec| spec.shortname() == shortname)?;
        Some(format!("{}#{}", spec.rendered.as_deref()?, anchor))
    }

    /// The spec and anchor of one of the specs' `SPEC_` symbols (of the spec
    /// with the longest shortname whose symbols' prefix it has, since
    /// shortnames' underscores aren't escaped).
    pub fn symbol_spec(&self, sym: &str) -> Option<(&SpecEntry, String)> {
        self.specs
            .iter()
            .filter_map(|spec| Some((spec, spec_anchor(spec.shortname(), sym)?)))
            .max_by_key(|(spec, _)| spec.shortname().len())
    }

    /// The specs (by their shortnames) whose anchors a citation of an anchor
    /// `spec` doesn't define is of, if one of them defines it, in order (see
    /// `citations::citation_records`): the other specs of its series, its
    /// series' current specification first (ex: css-sizing for css-sizing-4,
    /// and then css-sizing-4 for css-sizing), and then its successors.
    pub fn fallbacks<'a>(&'a self, spec: &'a SpecEntry) -> Vec<&'a str> {
        let series = spec.series();
        let mut fallbacks: Vec<&str> = self
            .specs
            .iter()
            .filter(|other| other.series() == series && other.shortname() != spec.shortname())
            .map(SpecEntry::shortname)
            .collect();
        fallbacks.sort_by_key(|shortname| *shortname != series);
        fallbacks.extend(spec.successors.iter().map(String::as_str));
        let mut seen = std::collections::HashSet::new();
        fallbacks.retain(|shortname| seen.insert(*shortname));
        fallbacks
    }

    /// The symbol a URL to one of the specs names, if it's to one of them
    /// (with a fragment).
    pub fn url_symbol(&self, url: &str) -> Option<String> {
        let (spec, anchor) = self.url_spec(url)?;
        Some(spec_symbol(spec.shortname(), &anchor))
    }

    /// The spec a URL is to, and its anchor, if it's to one of them (with a
    /// fragment).
    pub fn url_spec(&self, url: &str) -> Option<(&SpecEntry, String)> {
        self.url_target(url, false)
            .map(|(spec, anchor, _)| (spec, anchor))
    }

    /// The spec a citation's URL is to, and its anchor, as `url_spec`, but
    /// also by the specs' `old_urls`, and whether it's by one of those.
    pub fn url_citation(&self, url: &str) -> Option<(&SpecEntry, String, bool)> {
        self.url_target(url, true)
    }

    fn url_target(&self, url: &str, old: bool) -> Option<(&SpecEntry, String, bool)> {
        let (page, anchor) = url.split_once('#')?;
        if anchor.is_empty() {
            return None;
        }
        let without_scheme = |url: &str| -> String {
            url.trim_start_matches("http:")
                .trim_start_matches("https:")
                .to_string()
        };
        let page = without_scheme(page);
        let index = self.url_index.get_or_init(|| {
            let mut index: HashMap<String, Vec<(usize, bool)>> = HashMap::new();
            for (i, spec) in self.specs.iter().enumerate() {
                for url in spec.rendered.iter().chain(&spec.aliases) {
                    index
                        .entry(without_scheme(url))
                        .or_default()
                        .push((i, false));
                }
                for url in &spec.old_urls {
                    index
                        .entry(without_scheme(url))
                        .or_default()
                        .push((i, true));
                }
            }
            index
        });
        // The specs' URLs which the page's URL starts with (or which are it
        // with a slash), the longest (since specs can be under others, ex:
        // CSP Embedded Enforcement under CSP), and of those, a current URL
        // rather than an old one, and of those, the last spec's.
        let slashed = format!("{}/", page);
        let prefixes = page
            .char_indices()
            .map(|(at, _)| &page[..at])
            .chain([page.as_str(), slashed.as_str()]);
        let (_, current, spec) = prefixes
            .filter_map(|prefix| Some((prefix.len(), index.get(prefix)?)))
            .flat_map(|(len, specs)| {
                specs
                    .iter()
                    .map(move |&(spec, outdated)| (len, spec, outdated))
            })
            .filter(|&(_, _, outdated)| old || !outdated)
            .map(|(len, spec, outdated)| (len, !outdated, spec))
            .max()?;
        Some((&self.specs[spec], percent_decode(anchor), !current))
    }
}

/// `text` with its `%XX` escapes decoded (when they're UTF-8).
fn percent_decode(text: &str) -> String {
    if !text.contains('%') {
        return text.to_string();
    }
    let bytes = text.as_bytes();
    let mut out = vec![];
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes
            .get(i + 1..i + 3)
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match (bytes[i], hex) {
            (b'%', Some(byte)) => {
                out.push(byte);
                i += 3;
            }
            (byte, _) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_string())
}

/// The symbol of an anchor in a spec: `SPEC_<shortname>_<anchor>`, with
/// every byte but ASCII letters, digits, `_`, and `/` escaped as `@XX` (as
/// for `FILE_` symbols, see `mangle_file`, but for every byte of non-ASCII
/// characters).
pub fn spec_symbol(shortname: &str, anchor: &str) -> String {
    let mut out = String::from("SPEC_");
    escape_into(shortname, &mut out);
    out.push('_');
    escape_into(anchor, &mut out);
    out
}

/// The anchor of a symbol of the spec with `shortname` (see `spec_symbol`),
/// if it's one of the spec's.
pub fn spec_anchor(shortname: &str, sym: &str) -> Option<String> {
    let mut prefix = String::from("SPEC_");
    escape_into(shortname, &mut prefix);
    prefix.push('_');
    let escaped = sym.strip_prefix(&prefix)?;
    let bytes = escaped.as_bytes();
    let mut out = vec![];
    let mut i = 0;
    while i < bytes.len() {
        let hex = (bytes[i] == b'@')
            .then(|| escaped.get(i + 1..i + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match hex {
            Some(byte) => {
                out.push(byte);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn escape_into(text: &str, out: &mut String) {
    for &b in text.as_bytes() {
        if b.is_ascii_alphanumeric() || b == b'_' || b == b'/' {
            out.push(b as char);
        } else {
            out.push_str(&format!("@{:02X}", b));
        }
    }
}

/// A context name from `spec_tokenizer`, without its escapes (see
/// `config_tokenizer::escape_name`).
pub(crate) use crate::tree_sitter_support::config_tokenizer::unescape_name as unescape_context_name;

/// The structured record kind of a definition of a type (Bikeshed's and
/// Wattsi's dfn types, ex: "interface"): for IDL, the kinds of Gecko's WebIDL
/// (see scripts/webidl-analyze.py), so that specs' interfaces are classes and
/// their operations methods, and otherwise spec kinds (see docs/analysis.md).
pub fn dfn_kind(dfn_type: &str) -> &'static str {
    match dfn_type {
        "interface" | "namespace" | "dictionary" | "exception" => "class",
        "method" | "constructor" | "stringifier" | "serializer" | "iterator" => "method",
        "attribute" | "dict-member" => "field",
        "const" => "const",
        "enum" => "enum",
        "enum-value" => "enumConstant",
        "typedef" => "typedef",
        "callback" => "callback",
        "argument" => "parameter",
        "event" => "event",
        "abstract-op" => "specAbstractOp",
        "element" => "element",
        "element-attr" => "elementAttr",
        "attr-value" => "elementAttrValue",
        "element-state" => "elementState",
        "property" => "cssProperty",
        "descriptor" => "cssDescriptor",
        "value" => "cssValue",
        "type" => "cssType",
        "at-rule" => "cssAtRule",
        "function" => "cssFunction",
        "selector" => "cssSelector",
        "grammar" => "specGrammar",
        "scheme" => "urlScheme",
        "http-header" => "httpHeader",
        "permission" => "permission",
        "cddl-module" => "cddlModule",
        "cddl-type" => "cddlType",
        "cddl-key" => "cddlKey",
        "cddl-parameter" => "cddlParameter",
        "cddl-value" => "cddlValue",
        _ => "specDfn",
    }
}

/// The kinds of the parents of definitions of a kind (what they're `for`),
/// in order of preference, if they're particular (else any).
fn parent_kinds(kind: &str) -> &'static [&'static str] {
    match kind {
        "method" | "field" | "const" => &["class"],
        "enumConstant" => &["enum"],
        "parameter" => &["method", "callback"],
        "elementAttr" | "elementState" => &["element"],
        "elementAttrValue" => &["elementAttr"],
        "cssDescriptor" => &["cssAtRule"],
        "specDfn" | "specAlgorithm" | "specAbstractOp" => &["specDfn", "specAlgorithm"],
        _ => &[],
    }
}

/// A spec's definitions by their linking texts (and `for/text`), for finding
/// the parents of definitions by what they're `for` (ex: an IDL method's
/// interface, an attribute value's attribute, or a concept's concept).
#[derive(Default)]
pub struct ForResolver {
    /// (symbol, kind), by linking text.
    by_text: HashMap<String, Vec<(String, &'static str)>>,
}

impl ForResolver {
    /// Add a definition, with its linking texts, and what it's for.
    pub fn add(&mut self, sym: &str, kind: &'static str, texts: &[String], fors: &[String]) {
        for text in texts {
            let mut keys = vec![text.clone()];
            keys.extend(fors.iter().map(|f| format!("{}/{}", f, text)));
            for key in keys {
                let entry = self.by_text.entry(key).or_default();
                if !entry.iter().any(|(s, _)| s == sym) {
                    entry.push((sym.to_string(), kind));
                }
            }
        }
    }

    /// The symbol of the parent of a definition of `kind` which is for
    /// `dfn_for`, if there's one.
    pub fn parent(&self, dfn_for: &str, kind: &str) -> Option<&str> {
        let candidates = self
            .by_text
            .get(dfn_for)
            .or_else(|| self.by_text.get(&dfn_for.to_lowercase()))?;
        let preferred = parent_kinds(kind);
        preferred
            .iter()
            .find_map(|want| candidates.iter().find(|(_, k)| k == want))
            .or_else(|| preferred.is_empty().then(|| candidates.first()).flatten())
            .map(|(sym, _)| sym.as_str())
    }
}

/// A definition's structured record: its kind, pretty name, parent, and
/// anchor's URL in the rendered spec (`rendered`), with the `spec` implKind.
#[allow(clippy::too_many_arguments)]
pub fn spec_structured(
    records: &mut Vec<Record>,
    loc: Location,
    pretty: &str,
    sym: &str,
    kind: &str,
    parentsym: Option<&str>,
    rendered: Option<&str>,
) {
    let mut value = json!({
        "loc": loc,
        "structured": 1,
        "pretty": pretty,
        "sym": sym,
        "kind": kind,
        "implKind": "spec",
    });
    if let Some(parentsym) = parentsym {
        value["parentsym"] = json!(parentsym);
    }
    if let Some(rendered) = rendered {
        value["rendered"] = json!(rendered);
    }
    records.push(Record::Structured(loc, value));
}

/// The kinds of the IDL definitions a section can be of (see
/// `add_section_definitions`): an interface's (or namespace's, or
/// dictionary's), a method's, an attribute's (or dictionary member's), and a
/// constant's (see `dfn_kind`).
const SECTION_DEFINITION_KINDS: &[&str] = &["class", "method", "field", "const"];

/// At most how many IDL definitions a section's `defines` lists; a section
/// with more (ex: one with an interface's whole IDL block, whose members it
/// defines) isn't of any of them.
const MAX_SECTION_DEFINITIONS: usize = 8;

/// Give the sections (`specSection` structured records) of a file's records
/// the IDL definitions in their own text, before the next section's heading
/// (any section's: not their subsections'), as `defines`, if they have 1 to
/// `MAX_SECTION_DEFINITIONS`, ex: the File System Standard's "The getFile()
/// method" (`#api-filesystemfilehandle-getfile`) the method's definition
/// (`#dom-filesystemfilehandle-getfile`), in its "The getFile() method steps
/// are:".  BCD's spec URLs are sometimes of such sections, ex: of
/// `FileSystemFileHandle.getFile`'s, which are then of the definition of the
/// WebIDL member's kind they define (see `bcd::webidl_supplements`).
pub fn add_section_definitions(records: &mut [Record]) {
    // (The structured records' locations, symbols and kinds, in the text's
    // order.)
    let mut defs: Vec<(Location, usize, String, String)> = records
        .iter()
        .enumerate()
        .filter_map(|(index, record)| match record {
            Record::Structured(loc, value) if value["implKind"] == "spec" => Some((
                *loc,
                index,
                value["sym"].as_str()?.to_string(),
                value["kind"].as_str()?.to_string(),
            )),
            _ => None,
        })
        .collect();
    defs.sort();
    let mut section: Option<(usize, Vec<String>)> = None;
    let mut found: Vec<(usize, Vec<String>)> = vec![];
    for (_, index, sym, kind) in defs {
        if kind == "specSection" {
            found.extend(section.replace((index, vec![])));
        } else if let Some((_, syms)) = section.as_mut()
            && SECTION_DEFINITION_KINDS.contains(&kind.as_str())
            && !syms.contains(&sym)
        {
            syms.push(sym);
        }
    }
    found.extend(section);
    for (index, syms) in found {
        if syms.is_empty() || syms.len() > MAX_SECTION_DEFINITIONS {
            continue;
        }
        if let Record::Structured(_, value) = &mut records[index] {
            value["defines"] = json!(syms);
        }
    }
}

/// The definition among a section's `defines` (see `add_section_definitions`)
/// which is the only one of `kind`, by their kinds (`kind_of`).
pub fn section_definition<'a>(
    defines: &'a [String],
    kind: &str,
    kind_of: &dyn Fn(&str) -> Option<String>,
) -> Option<&'a String> {
    let mut of_kind = defines
        .iter()
        .filter(|sym| kind_of(sym).as_deref() == Some(kind));
    match (of_kind.next(), of_kind.next()) {
        (Some(sym), None) => Some(sym),
        _ => None,
    }
}

/// The start of each line of a source, for records' locations.
pub struct Lines {
    starts: Vec<usize>,
    len: usize,
}

impl Lines {
    /// The byte offset of a 1-based line and 1-based column in characters
    /// (ex: Bikeshed's positions), if `src` has it.
    pub fn char_position(&self, src: &str, line: usize, col: usize) -> Option<usize> {
        let start = *self.starts.get(line.checked_sub(1)?)?;
        let end = self.starts.get(line).map_or(self.len, |&next| next);
        let text = &src[start..end];
        let col = col.checked_sub(1)?;
        text.char_indices()
            .nth(col)
            .map(|(at, _)| start + at)
            .or_else(|| (col == text.chars().count()).then_some(end))
    }

    pub fn new(src: &str) -> Lines {
        let mut starts = vec![0];
        starts.extend(src.match_indices('\n').map(|(i, _)| i + 1));
        Lines {
            starts,
            len: src.len(),
        }
    }

    /// The location of `range`, which ends at the end of its first line if
    /// it spans lines.
    pub fn location(&self, range: &Range<usize>) -> Location {
        let line = self.starts.partition_point(|&start| start <= range.start) - 1;
        let line_end = self.starts.get(line + 1).map_or(self.len, |&next| next - 1);
        Location {
            lineno: line as u32 + 1,
            col_start: (range.start - self.starts[line]) as u32,
            col_end: (range.end.min(line_end).max(range.start) - self.starts[line]) as u32,
        }
    }

    /// The byte range of a location (on one line, at least one byte).
    pub fn range(&self, loc: &Location) -> Option<Range<usize>> {
        let start = *self.starts.get((loc.lineno as usize).checked_sub(1)?)?;
        let end = start + loc.col_end.max(loc.col_start + 1) as usize;
        Some(start + loc.col_start as usize..end.min(self.len))
    }
}

/// A spec's source with the files it includes (ex: ecmarkup's
/// `<emu-import>`s, Bikeshed's `<pre class=include>`s) inlined, as the spec's
/// build tool inlines them, as one text, and where each of its spans came
/// from.  (A file included more than once is one file, whose positions are
/// its first inclusion's.)
pub struct Combined {
    pub text: String,
    /// The files, by their paths in the tree, with their sources and lines.
    files: Vec<(String, String, Lines)>,
    /// (start in `text`, end in `text`, file, start in the file).
    spans: Vec<(usize, usize, usize, usize)>,
    /// Where each inclusion of a file is in `text` (with the files it
    /// includes), in order.
    regions: Vec<(usize, Range<usize>)>,
}

/// A file's includes (given its path and source): each one's range, which the
/// included file replaces, and the included file's path in the tree.
pub type FindIncludes<'a> = &'a dyn Fn(&str, &str) -> Vec<(Range<usize>, String)>;

/// `path`, with `..` and `.` components resolved.
pub fn normalize_path(path: &str) -> String {
    let mut parts: Vec<&str> = vec![];
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

impl Combined {
    /// The source at `main` (a path in the tree, which `read` reads) with
    /// its includes, if it can be read.
    pub fn build(
        main: &str,
        read: &dyn Fn(&str) -> Option<String>,
        includes: FindIncludes,
    ) -> Option<Combined> {
        let mut combined = Combined {
            text: String::new(),
            files: vec![],
            spans: vec![],
            regions: vec![],
        };
        combined.inline(main, read, includes, 0)?;
        Some(combined)
    }

    fn inline(
        &mut self,
        path: &str,
        read: &dyn Fn(&str) -> Option<String>,
        includes: FindIncludes,
        depth: u32,
    ) -> Option<()> {
        let file = match self.file(path) {
            Some(file) => file,
            None => {
                let source = read(path)?;
                let lines = Lines::new(&source);
                self.files.push((path.to_string(), source, lines));
                self.files.len() - 1
            }
        };
        let source = self.files[file].1.clone();
        let region_start = self.text.len();
        let mut at = 0;
        for (range, target) in includes(path, &source) {
            self.copy(&source, at..range.start, file);
            // (A missing include, or one too deep, stays as it is.)
            if depth > 16 || self.inline(&target, read, includes, depth + 1).is_none() {
                self.copy(&source, range.clone(), file);
            }
            at = range.end;
        }
        self.copy(&source, at..source.len(), file);
        self.regions.push((file, region_start..self.text.len()));
        Some(())
    }

    /// Where a file's first inclusion is in `text` (with the files it
    /// includes).
    pub fn region(&self, file: usize) -> Option<Range<usize>> {
        self.regions
            .iter()
            .filter(|(f, _)| *f == file)
            .min_by_key(|(_, range)| range.start)
            .map(|(_, range)| range.clone())
    }

    /// The regions of the files' inclusions in `text` (see `region`).
    pub fn regions(&self) -> &[(usize, Range<usize>)] {
        &self.regions
    }

    fn copy(&mut self, source: &str, range: Range<usize>, file: usize) {
        if range.is_empty() {
            return;
        }
        let start = self.text.len();
        self.text.push_str(&source[range.clone()]);
        self.spans.push((start, self.text.len(), file, range.start));
    }

    /// The files' paths, by their numbers (the main source's first).
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.files.iter().map(|(path, _, _)| path.as_str())
    }

    /// The number of the file at `path`, if it's one of them.
    pub fn file(&self, path: &str) -> Option<usize> {
        self.files.iter().position(|(p, _, _)| p == path)
    }

    /// Where a position in a file (a 1-based line and 1-based column in
    /// characters, ex: Bikeshed's) is in `text`.
    pub fn offset(&self, file: usize, line: usize, col: usize) -> Option<usize> {
        let (_, source, lines) = self.files.get(file)?;
        let local = lines.char_position(source, line, col)?;
        self.spans
            .iter()
            .find(|&&(start, end, f, file_start)| {
                f == file && file_start <= local && local < file_start + (end - start)
            })
            .map(|&(start, _, _, file_start)| start + (local - file_start))
    }

    /// A file's source, by its number.
    pub fn source(&self, file: usize) -> &str {
        &self.files[file].1
    }

    /// Where a range of `text` is in a file, if it's all in one span of it.
    pub fn file_range(&self, file: usize, range: &Range<usize>) -> Option<Range<usize>> {
        let i = self
            .spans
            .partition_point(|&(start, _, _, _)| start <= range.start);
        let &(start, end, f, file_start) = self.spans.get(i.checked_sub(1)?)?;
        (f == file && range.end <= end)
            .then(|| file_start + (range.start - start)..file_start + (range.end - start))
    }

    /// The bytes of a file that a range of `text` has, from the first to the
    /// last (ex: a page's of the main file), if it has any.
    pub fn file_bounds(&self, file: usize, range: &Range<usize>) -> Option<Range<usize>> {
        let mut bounds: Option<Range<usize>> = None;
        for &(start, end, f, file_start) in &self.spans {
            if f != file || end <= range.start || start >= range.end {
                continue;
            }
            let local = file_start + (range.start.max(start) - start)
                ..file_start + (range.end.min(end) - start);
            bounds = Some(match bounds {
                Some(b) => b.start.min(local.start)..b.end.max(local.end),
                None => local,
            });
        }
        bounds
    }

    /// Where a byte of a file is in `text`, if it's there.
    pub fn text_offset(&self, file: usize, offset: usize) -> Option<usize> {
        self.spans
            .iter()
            .find(|&&(start, end, f, file_start)| {
                f == file && file_start <= offset && offset < file_start + (end - start)
            })
            .map(|&(start, _, _, file_start)| start + (offset - file_start))
    }

    /// The file and location of a range of `text` (up to the end of its
    /// span, if it spans files).
    pub fn place(&self, range: &Range<usize>) -> Option<(usize, Location)> {
        let i = self
            .spans
            .partition_point(|&(start, _, _, _)| start <= range.start);
        let &(start, end, file, file_start) = self.spans.get(i.checked_sub(1)?)?;
        if range.start >= end {
            return None;
        }
        let local = file_start + (range.start - start)..file_start + (range.end.min(end) - start);
        Some((file, self.files[file].2.location(&local)))
    }
}

/// What a record is in: its context's name and symbol.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InContext {
    pub name: String,
    pub sym: String,
}

lazy_static! {
    /// The start of a list (HTML's, or a Markdown list item).
    static ref LIST_START: regex::Regex =
        regex::Regex::new(r"(?m)<(?:ol|ul|dl)\b|^[ \t]*(?:\d+\.|[*+-])[ \t]").unwrap();
    static ref MARKUP: regex::Regex = regex::Regex::new(r"<[^>]*>").unwrap();
}

/// The intro of an algorithm at `range` of `src`: its text before its first
/// list (without its own start tag, ex: `<div algorithm>`), or if it starts
/// with its list, the paragraph right before it (back to a `<p>` or a blank
/// line); if it opens steps: it ends with ":", or mentions steps (ex: "The
/// <code data-x="dom-document-hasStorageAccess">hasStorageAccess()</code>
/// method steps are:"); or else its own first paragraph, if that ends with
/// ":" (and a note follows it), or defines an algorithm of one sentence ("To
/// <dfn>x</dfn> ...", without steps).
pub(crate) fn algorithm_intro(src: &str, range: &Range<usize>) -> Option<Range<usize>> {
    let text = &src[range.clone()];
    let own_tag = if text.starts_with('<') {
        text.find('>').map_or(0, |end| end + 1)
    } else {
        0
    };
    let words = |range: &Range<usize>| {
        let text = MARKUP.replace_all(&src[range.clone()], "");
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    let list = LIST_START
        .find(&text[own_tag..])
        .map_or(text.len(), |m| own_tag + m.start());
    let mut intro = range.start + own_tag..range.start + list;
    let own = !words(&intro).is_empty();
    if !own {
        let from = src.floor_char_boundary(range.start.saturating_sub(1000));
        // (Without the whitespace before the algorithm, ex: Markdown's blank
        // line after its intro.)
        let before = src[from..range.start].trim_end();
        let start = [
            before.rfind("<p>"),
            before.rfind("<p "),
            before.rfind("\n\n"),
        ]
        .into_iter()
        .flatten()
        .max()?;
        intro = from + start..from + before.len();
    }
    let all = words(&intro);
    if all.ends_with(':') || all.contains("steps") {
        return Some(intro);
    }
    if !own {
        return None;
    }
    // (Or its first paragraph, if it ends with ":" (ex: Fetch's "To
    // HTTP-network-or-cache fetch, given ...:", before a note), or, of an
    // algorithm without steps, if it's one defining it, ex: "To
    // <dfn>terminate</dfn> <var>controller</var> (a fetch controller), set
    // ...".)
    // (Or a predicate's, with variables before its definition, ex: "A
    // <a>header list</a> <var>list</var> <dfn>contains</dfn> a <a>header
    // name</a> <var>name</var> if ...".)
    let first = first_paragraph(src, &intro);
    let first_words = words(&first);
    let first_text = &src[first.clone()];
    let sentence = list == text.len()
        && first_text.find("<dfn").is_some_and(|dfn| {
            let before = &first_text[..dfn];
            first_words.starts_with("To ")
                || ((first_words.starts_with("A ") || first_words.starts_with("An "))
                    && (before.contains("<var") || before.contains('|')))
        });
    (first_words.ends_with(':') || sentence).then_some(first)
}

/// The first paragraph of `src[range]`: up to a blank line, or another `<p>`.
fn first_paragraph(src: &str, range: &Range<usize>) -> Range<usize> {
    let text = &src[range.clone()];
    let start = text.len() - text.trim_start().len();
    // (After its own start tag.)
    let body = if text[start..].starts_with("<p") {
        text[start..].find('>').map_or(start, |e| start + e + 1)
    } else {
        start
    };
    let end = [
        text[body..].find("\n\n"),
        text[body..].find("<p>"),
        text[body..].find("<p "),
    ]
    .into_iter()
    .flatten()
    .min()
    .map_or(text.len(), |e| body + e);
    range.start + start..range.start + text[..end].trim_end().len()
}

/// The context of an algorithm at `range` of `src` which defines nothing
/// itself (ex: HTML's `<div algorithm>` after "The <code
/// data-x="dom-document-hasStorageAccess">hasStorageAccess()</code> method
/// steps are:", or "The insertion steps for the HTML Standard ... are
/// defined as the following:"): the first of the definitions and references
/// (positions, symbols, and pretty names) in its intro (see
/// `algorithm_intro`), named by its pretty name without its spec's name and
/// what it's for.
pub(crate) fn intro_context<'a>(
    src: &str,
    range: &Range<usize>,
    refs: impl Iterator<Item = (usize, &'a str, &'a str)>,
) -> Option<InContext> {
    let intro = algorithm_intro(src, range)?;
    let (_, sym, pretty) = refs
        .filter(|(pos, sym, _)| intro.contains(pos) && !sym.is_empty())
        .min_by_key(|(pos, _, _)| *pos)?;
    let name = pretty.split_once(' ').map_or(pretty, |(_, name)| name);
    let name = name.rsplit('/').next().unwrap_or(name);
    Some(InContext {
        name: name.to_string(),
        sym: sym.to_string(),
    })
}

/// The context of a position in an algorithm without a symbol (see
/// `intro_context`), or in a non-normative block (see
/// `spec_tokenizer::non_normative_ranges`): its section's, whose references
/// aren't calls (sections aren't callable), with the algorithm's step, if
/// any (ex: "Data state step 2").
pub(crate) fn section_step_context(section: InContext, step: &str) -> InContext {
    if step.is_empty() {
        section
    } else {
        InContext {
            name: format!("{} step {}", section.name, step),
            sym: section.sym,
        }
    }
}

/// A definition's or reference's records: a source record, whose pretty
/// name is prefixed with what the symbol is (ex: "dfn html navigate"), and a
/// target record.
pub fn spec_records(
    records: &mut Vec<Record>,
    loc: Location,
    def: bool,
    what: &str,
    pretty: &str,
    sym: &str,
    context: &InContext,
) {
    let (syntax, kind) = if def {
        ("def", AnalysisKind::Def)
    } else {
        ("use", AnalysisKind::Use)
    };
    records.push(source_record(
        loc,
        syntax,
        format!("{} {}", what, pretty),
        sym.to_string(),
        SourceRange::default(),
    ));
    records.push(target_record(
        loc,
        kind,
        pretty.to_string(),
        sym.to_string(),
        context.name.clone(),
        context.sym.clone(),
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_spec_symbol() {
        assert_eq!(spec_symbol("html", "navigate"), "SPEC_html_navigate");
        assert_eq!(
            spec_symbol("service-workers", "dfn-job's queue"),
            "SPEC_service@2Dworkers_dfn@2Djob@27s@20queue"
        );
        assert_eq!(spec_symbol("html", "é"), "SPEC_html_@C3@A9");
        for (shortname, anchor) in [
            ("html", "navigate"),
            ("service-workers", "dfn-job's queue"),
            ("html", "é"),
        ] {
            assert_eq!(
                spec_anchor(shortname, &spec_symbol(shortname, anchor)).as_deref(),
                Some(anchor)
            );
        }
        assert_eq!(spec_anchor("dom", "SPEC_html_navigate"), None);
    }

    /// Sections' IDL definitions in their own text (asuth, 2026-12-15: the
    /// File System Standard's "The getFile() method" section is BCD's URL of
    /// `FileSystemFileHandle.getFile`, whose definition is in it).
    #[test]
    fn test_add_section_definitions() {
        let loc = |lineno: u32| Location {
            lineno,
            col_start: 0,
            col_end: 1,
        };
        let mut records = vec![];
        let structured = |records: &mut Vec<Record>, line: u32, sym: &str, kind: &str| {
            spec_structured(records, loc(line), sym, sym, kind, None, None)
        };
        // (Out of order: structured records are added by kind, ex: Bikeshed's
        // definitions' before its headings'.)
        structured(&mut records, 4, "SPEC_fs_dom@2Dfsfh", "class");
        structured(&mut records, 12, "SPEC_fs_dom@2Dfsfh@2Dgetfile", "method");
        structured(&mut records, 13, "SPEC_fs_file", "specDfn");
        structured(
            &mut records,
            22,
            "SPEC_fs_dom@2Dfsfh@2Dcreatewritable",
            "method",
        );
        structured(&mut records, 23, "SPEC_fs_dom@2Dfsfh@2Dmove", "method");
        structured(&mut records, 1, "SPEC_fs_api@2Dfsfh", "specSection");
        structured(
            &mut records,
            10,
            "SPEC_fs_api@2Dfsfh@2Dgetfile",
            "specSection",
        );
        structured(
            &mut records,
            20,
            "SPEC_fs_api@2Dfsfh@2Dothers",
            "specSection",
        );
        structured(&mut records, 30, "SPEC_fs_api@2Dprose", "specSection");
        structured(&mut records, 31, "SPEC_fs_concept", "specDfn");
        add_section_definitions(&mut records);
        let defines = |sym: &str| {
            records.iter().find_map(|record| match record {
                Record::Structured(_, value) if value["sym"] == sym => {
                    Some(value.get("defines").cloned())
                }
                _ => None,
            })
        };
        // (Its own, not its subsections'.)
        assert_eq!(
            defines("SPEC_fs_api@2Dfsfh"),
            Some(Some(json!(["SPEC_fs_dom@2Dfsfh"])))
        );
        // (Not a concept's definition.)
        assert_eq!(
            defines("SPEC_fs_api@2Dfsfh@2Dgetfile"),
            Some(Some(json!(["SPEC_fs_dom@2Dfsfh@2Dgetfile"])))
        );
        assert_eq!(
            defines("SPEC_fs_api@2Dfsfh@2Dothers"),
            Some(Some(json!([
                "SPEC_fs_dom@2Dfsfh@2Dcreatewritable",
                "SPEC_fs_dom@2Dfsfh@2Dmove"
            ])))
        );
        assert_eq!(defines("SPEC_fs_api@2Dprose"), Some(None));

        // The one of a kind.
        let kinds: HashMap<&str, &str> = [("a", "method"), ("b", "method"), ("c", "field")].into();
        let kind_of = |sym: &str| kinds.get(sym).map(|kind| kind.to_string());
        let defines = ["a".to_string(), "c".to_string()];
        assert_eq!(
            section_definition(&defines, "method", &kind_of).map(String::as_str),
            Some("a")
        );
        assert_eq!(
            section_definition(&defines, "field", &kind_of).map(String::as_str),
            Some("c")
        );
        assert_eq!(section_definition(&defines, "class", &kind_of), None);
        let defines = ["a".to_string(), "b".to_string()];
        assert_eq!(section_definition(&defines, "method", &kind_of), None);
    }

    #[test]
    fn test_url_symbol() {
        let config: SpecsConfig = toml::from_str(
            r#"
            [[spec]]
            name = "html"
            rendered = "https://html.spec.whatwg.org/"
            old_urls = ["https://dev.w3.org/html5/spec/"]
            [[spec]]
            name = "dom"
            rendered = "https://dom.spec.whatwg.org/"
            [[spec]]
            name = "ecma262"
            shortname = "ecmascript"
            rendered = "https://tc39.es/ecma262/"
            [[spec]]
            name = "css-grid-2"
            shortname = "css-grid"
            rendered = "https://drafts.csswg.org/css-grid-2/"
            aliases = ["https://drafts.csswg.org/css-grid/"]
            [[spec]]
            name = "css-grid-3"
            rendered = "https://drafts.csswg.org/css-grid-3/"
            [[spec]]
            name = "csp"
            rendered = "https://w3c.github.io/webappsec-csp/"
            [[spec]]
            name = "csp-embedded-enforcement"
            rendered = "https://w3c.github.io/webappsec-csp/embedded/"
            "#,
        )
        .unwrap();
        let sym = |url| config.url_symbol(url);
        assert_eq!(
            sym("https://dom.spec.whatwg.org/#concept-node").as_deref(),
            Some("SPEC_dom_concept@2Dnode")
        );
        assert_eq!(
            sym("https://html.spec.whatwg.org/multipage/browsing-the-web.html#navigate").as_deref(),
            Some("SPEC_html_navigate")
        );
        assert_eq!(
            sym("http://tc39.es/ecma262/#sec-tostring").as_deref(),
            Some("SPEC_ecmascript_sec@2Dtostring")
        );
        assert_eq!(
            sym("https://tc39.es/ecma262#sec-%25array%25").as_deref(),
            Some("SPEC_ecmascript_sec@2D@25array@25")
        );
        assert_eq!(
            sym("https://drafts.csswg.org/css-grid/#grid-container").as_deref(),
            Some("SPEC_css@2Dgrid_grid@2Dcontainer")
        );
        assert_eq!(
            sym("https://drafts.csswg.org/css-grid-3/#masonry").as_deref(),
            Some("SPEC_css@2Dgrid@2D3_masonry")
        );
        assert_eq!(
            sym("https://w3c.github.io/webappsec-csp/embedded/#csp-attribute").as_deref(),
            Some("SPEC_csp@2Dembedded@2Denforcement_csp@2Dattribute")
        );
        assert_eq!(
            sym("https://w3c.github.io/webappsec-csp/#policy").as_deref(),
            Some("SPEC_csp_policy")
        );
        assert_eq!(sym("https://dom.spec.whatwg.org/"), None);
        assert_eq!(sym("https://url.spec.whatwg.org/#concept-url"), None);
        // (Old URLs are only citations', which say they're outdated.)
        assert_eq!(sym("http://dev.w3.org/html5/spec/#navigate"), None);
        let citation = |url| {
            config
                .url_citation(url)
                .map(|(spec, anchor, outdated)| (spec.shortname().to_string(), anchor, outdated))
        };
        assert_eq!(
            citation("http://dev.w3.org/html5/spec/Overview.html#navigate"),
            Some(("html".to_string(), "navigate".to_string(), true))
        );
        assert_eq!(
            citation("https://html.spec.whatwg.org/#navigate"),
            Some(("html".to_string(), "navigate".to_string(), false))
        );
    }

    #[test]
    fn test_fallbacks() {
        let config: SpecsConfig = toml::from_str(
            r#"
            [[spec]]
            name = "css-sizing-4"
            series = "css-sizing"
            [[spec]]
            name = "css-sizing-3"
            shortname = "css-sizing"
            [[spec]]
            name = "css-sizing-5"
            series = "css-sizing"
            [[spec]]
            name = "sanitizer-api"
            successors = ["html"]
            [[spec]]
            name = "html"
            "#,
        )
        .unwrap();
        let fallbacks = |name: &str| {
            let spec = config.specs.iter().find(|s| s.name == name).unwrap();
            config.fallbacks(spec)
        };
        // (The series' current specification first.)
        assert_eq!(
            fallbacks("css-sizing-4"),
            vec!["css-sizing", "css-sizing-5"]
        );
        assert_eq!(
            fallbacks("css-sizing-3"),
            vec!["css-sizing-4", "css-sizing-5"]
        );
        assert_eq!(fallbacks("sanitizer-api"), vec!["html"]);
        assert_eq!(fallbacks("html"), Vec::<&str>::new());
    }
}
