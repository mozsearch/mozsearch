//! Configurable tree-sitter-based analysis of data formats (see
//! data-semantics.md in the notes): mappings (TOML, in
//! `languages/semantic_mappings/`) say which files a grammar parses and which
//! of their nodes are definitions and uses of which symbols, with tree-sitter
//! queries or data paths, and Liquid templates, and `semantic-analyze` turns
//! their matches into analysis records.
//!
//! A mapping has:
//! - `grammar`: the grammar which parses the files (ex: "fluent", "yaml",
//!   "mozcpp", "rust", or "typescript", which also parses JS), and `paths`,
//!   globs of the files it applies to (ex: "**/*.ftl"), except for
//!   `exclude_paths`, and if `contains` has any strings, only files which
//!   contain one of them (so that, ex, a mapping for C++'s uses of prefs only
//!   parses the files mentioning `Preferences::`);
//! - `when`: conditions on the document's data which must all hold for the
//!   mapping to apply to a file (ex: Glean metrics files' `$schema`);
//! - `scopes`: queries capturing an enclosing node as `@scope` and its name as
//!   `@name` (ex: a Fluent message), with templates for its symbol and pretty
//!   name, which are the context of the records inside it (and which the
//!   templates of the scopes and rules inside it can use);
//! - `rules`: queries capturing the node of a definition or use as `@id`
//!   (other captures are template variables too), with templates for its
//!   symbol and pretty name, and its syntax kind (the source records' pretty
//!   prefix, ex: "message"), and optionally its target records' `kind`, if
//!   not the role's (ex: "doc-def").  A definition can have a `nesting`
//!   capture, whose node's lines are the definition's nesting range (for
//!   sticky headers).  With a `regex`, a rule's records are at its matches in
//!   the `@id` node's text (ex: a comment's), at their `id` groups (or the
//!   whole matches, if it has none), whose named groups are template
//!   variables too; matches without the `id` group have no records.  A rule
//!   can be for constants (see `Role::Constant`), and a use can `resolve`
//!   to a definition or a constant in any file (see `Resolve`).
//! - `data`: rules for data paths (for grammars with a data view, which is
//!   YAML's maps, sequences, and scalars), whose records are at the keys or the
//!   scalar values of the entries the paths match.  A path's segments are a
//!   key, `*` (any key of a map), `[]` (any item of a sequence), or `**` (any
//!   number of levels), separated by `/` (ex: `[]/name` is each top-level
//!   item's `name`), and a key or `*` can require its value to be a map with
//!   a key and scalar value (ex: `run[using=mozharness]/script`).  A rule can
//!   leave out entries by their keys or values (`except_keys`,
//!   `except_values`), and with `each` (a
//!   template whose output's words are `item`s), have records for each of
//!   several symbols.  Besides definitions and uses, a data rule can be for
//!   keys (source records only, with the `key` syntax, and with a nesting
//!   range for a value spanning lines), and its definitions can have
//!   structured records with binding slots (by symbol, or by the pretty name
//!   of a symbol, for crossref to resolve, ex: a C++ getter generated from a
//!   pref).  A data rule for definitions can be a `scope`: its definitions'
//!   symbols and pretty names are the context of the records inside the
//!   entries it matches (the innermost scope's; ex: a taskcluster task's, for
//!   the toolchains it fetches), and with `inherits`, its scopes use symbols,
//!   with themselves as the context (ex: a task's `task-defaults`), if the
//!   data path `when` matches anything in the document.  With `uses_scope`,
//!   a data rule's definitions use their scope's symbol, with themselves as
//!   the context (ex: a toolchain alias, its task).
//! - `file_scope`: the context of the records outside of any data scope (ex:
//!   a taskcluster kind, for its files), which the file defines with
//!   `define` (ex: the kind's kind.yml).  With several mappings, the first
//!   one's (and the scopes of all of them apply to the records of all of
//!   them).
//!
//! The target records in data scopes (or in a file scope) also have
//! `ctxtra`: the keys from their scope's entry to their own (ex: `fetches`
//! and `toolchain`), which say where they are in it without being symbols.
//!
//! Query rules' templates see each capture's text by name, `scope.<name>` for
//! the innermost enclosing scope of each name (with its `name`, `sym`, and
//! `pretty`), `context` for the innermost enclosing scope, and `outer` for the
//! outermost one (ex: the message whose attribute's pattern a variable is in).
//! The scope a record names (ex: a message's own identifier) doesn't enclose
//! it.  Data rules' templates see `value` (the key's or scalar's value),
//! `text` (its source text, ex: with quotes), `key` (the entry's key), `keys`
//! (the keys from the document's root to the entry), and the file's `path`,
//! `dir_path` (its directory's path), and `dir` (its directory's name).
//! Besides Liquid's filters, templates have `at_escape`, `camel_case`,
//! `pascal_case`, `snake_case`, and `regex_expansions` (see
//! `templating::liquid_exts`).

use std::collections::HashMap;
use std::ops::Range;

use globset::{Glob, GlobSet, GlobSetBuilder};
use include_dir::{Dir, include_dir};
use serde::Deserialize;
use serde_json::json;
use tree_sitter::StreamingIterator;

use crate::file_format::analysis::parse_location;
use crate::file_format::analysis::{
    AnalysisKind, AnalysisSource, AnalysisTarget, BindingImplKind, BindingOwnerLang,
    BindingSlotKind, BindingSlotLang, LineRange, Location, SourceRange, SourceTag, TargetTag,
    WithLocation,
};
use crate::file_format::analysis_manglings::mangle_file;
use crate::templating::liquid_exts::{
    AtEscapeFilterParser, CamelCaseFilterParser, PascalCaseFilterParser,
    RegexExpansionsFilterParser, SnakeCaseFilterParser,
};

mod js_values;
mod markup;

static MAPPINGS_DIR: Dir = include_dir!("$CARGO_MANIFEST_DIR/languages/semantic_mappings");

#[derive(Debug, Deserialize)]
pub struct Mapping {
    pub grammar: String,
    pub paths: Vec<String>,
    #[serde(default)]
    pub exclude_paths: Vec<String>,
    #[serde(default)]
    pub contains: Vec<String>,
    #[serde(default)]
    pub when: Vec<Condition>,
    #[serde(default)]
    pub scopes: Vec<ScopeRule>,
    #[serde(default)]
    pub rules: Vec<QueryRule>,
    #[serde(default)]
    pub data: Vec<DataRule>,
    #[serde(default)]
    pub file_scope: Option<FileScopeRule>,
    /// For the `markup` grammar (HTML, XHTML, XUL, ...; see
    /// `markup_records`), rules for its elements' attributes; or for another
    /// grammar's, those of the markup in the nodes its `markup_query`
    /// captures as `@markup` (ex: JS template strings, custom elements'
    /// markup), in their contexts.
    #[serde(default)]
    pub elements: Vec<ElementRule>,
    #[serde(default)]
    pub markup_query: Option<String>,
    /// For the `markup` grammar, its documents' kind, if they're UI (ex:
    /// "ui"): each document's file's symbol (`FILE_<path>`) has a structured
    /// record of it (whose pretty name is its path), so that what opens it,
    /// its `send` slots (ex: ui_js.toml's `gSubDialog.open(URL)`'s use of its
    /// URL, which replace-aliases.py makes its file's, by the URL map), makes
    /// the UI elements in it reachable (see cmd_traverse's `ui_container`).
    #[serde(default)]
    pub document_kind: Option<String>,
}

/// A rule for markup elements' attributes named `attr` (of the elements
/// named `tags`, if any): records at their values, whose templates see the
/// `value`, the element's `tag`, and its `id` (if any).  With `scope`, a
/// definition is the context of the records of its element's other
/// attributes and of the elements inside it (the innermost's; ex: an
/// element's id, `UI_<id>`, for its `data-l10n-id`'s use of its Fluent
/// message, and its menu items' ids).
#[derive(Debug, Deserialize)]
pub struct ElementRule {
    pub attr: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub role: Role,
    pub sym: String,
    pub pretty: String,
    #[serde(default)]
    pub syntax_kind: String,
    #[serde(default)]
    pub slot: Option<BindingSlotKind>,
    #[serde(default)]
    pub scope: bool,
    /// For definitions, their structured records' kind and implementation
    /// kind (ex: "ui", for UI elements, which diagrams go through as they're
    /// callable; see `semantic_kind_is_callable`).
    #[serde(default)]
    pub structured: Option<StructuredRule>,
}

/// A document's own scope (see `Mapping::file_scope`).
#[derive(Debug, Deserialize)]
pub struct FileScopeRule {
    pub sym: String,
    pub pretty: String,
    #[serde(default)]
    pub define: bool,
}

/// A symbol which a data scope uses (see `DataRule::inherits`), if the data
/// path `when` matches anything in the document.
#[derive(Debug, Deserialize)]
pub struct InheritRule {
    pub when: String,
    pub sym: String,
    pub pretty: String,
}

/// A data path to a scalar whose value starts with `prefix`.
#[derive(Debug, Deserialize)]
pub struct Condition {
    pub path: String,
    pub prefix: String,
}

#[derive(Debug, Deserialize)]
pub struct ScopeRule {
    pub name: String,
    pub query: String,
    pub sym: String,
    pub pretty: String,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Def,
    Use,
    /// A key of data, with source records only.
    Key,
    /// A constant's definition, whose `sym` is its name and whose `pretty`
    /// is its value, which uses can resolve through (see
    /// `Resolve::Constant`), without records of its own.
    Constant,
    /// A claim of the code in its `@scope` capture's range for a context
    /// (its `sym` and `pretty`), which the records of the file's other
    /// analyses there have, instead of theirs (the innermost claim's; see
    /// `merge_records`), ex: a `case "context-take-screenshot":`'s
    /// statements, in a menu's command listener's `switch` on its event's
    /// target's id, for the menu item they handle, so that its calls are the
    /// menu item's, `UI_context-take-screenshot`'s, rather than the
    /// listener's (which handles all of the menu's items).
    Claim,
}

#[derive(Debug, Deserialize)]
pub struct QueryRule {
    pub role: Role,
    pub query: String,
    pub sym: String,
    pub pretty: String,
    /// (Constants have none.)
    #[serde(default)]
    pub syntax_kind: String,
    #[serde(default)]
    pub nesting: Option<String>,
    /// The target records' kind, if not the role's (ex: "doc-def").
    #[serde(default)]
    pub kind: Option<AnalysisKind>,
    #[serde(default)]
    pub regex: Option<String>,
    #[serde(default)]
    pub resolve: Option<Resolve>,
    /// For uses, the binding slot of the symbol which their contexts fill
    /// (ex: "send", for notifications of observer topics; see
    /// `AnalysisTarget::slot`).
    #[serde(default)]
    pub slot: Option<BindingSlotKind>,
    /// For definitions, their structured records' kind and implementation
    /// kind, without bindings (ex: a taskcluster target tasks method's, which
    /// diagrams go through as they're callable; see
    /// `semantic_kind_is_callable`).
    #[serde(default)]
    pub structured: Option<StructuredRule>,
    /// For a use (of C++, the `mozcpp` grammar) whose `@id` can be a
    /// parameter of the function it's in (ex: an observer service call's
    /// `aTopic`, in `nsAndroidNetworkLinkService::NotifyObservers(const char*
    /// aTopic, const char* aData)`), or a lambda's capture of one (ex:
    /// `nsNotifyAddrListener::NotifyObservers`'s, which notifies on the main
    /// thread): the file's calls of the function by its name, with no more
    /// arguments than it has parameters, are uses of the rule's at that
    /// parameter's argument, a literal's or, resolving through constants, a
    /// constant's (see `forwarded_parameter`), or, if the argument is the
    /// calling function's own parameter, its calls' (and so on).  (Calls in
    /// other files, which would take the function's symbol, aren't.)
    #[serde(default)]
    pub forward_parameters: bool,
    /// For a use (of JS, the `typescript` grammar), the slot of the uses
    /// (of the mapping's rules) whose values its `@value` capture must carry,
    /// in the file (see `js_values`): the innermost call around one's `@id`,
    /// or what holds its value, ex: "send", for a blob URL's use as an
    /// image's `src` (`img.src = url`), of a URL `const url =
    /// URL.createObjectURL(blob)` made.  (Matches whose `@value` doesn't
    /// carry one have no records.)
    #[serde(default)]
    pub flows_from: Option<BindingSlotKind>,
    /// For a claim, where its context is: the symbol and pretty name of the
    /// file's other analysis's (ex: the clang plugin's) use at its `capture`
    /// capture's node whose symbol matches `sym`, a regex, rather than its
    /// templates' (ex: a `case CacheOpArgs::TCacheMatchArgs:`'s label's
    /// enumerator, `E_<T_mozilla::dom::cache::CacheOpArgs::Type>_TCacheMatchArgs`,
    /// an IPDL union's variant's; see ipdl_unions_cpp.toml), which
    /// `merge_records` finds; without one, it has no claim.
    #[serde(default)]
    pub context_from: Option<ContextFrom>,
    /// For a claim, which code its `@scope` capture's node claims (see
    /// `ClaimRegion`), its node's own by default.
    #[serde(default)]
    pub claim_region: ClaimRegion,
}

/// Which code a claim's `@scope` node claims (of C++, the `mozcpp` grammar's
/// nodes; see `claim_regions`).
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ClaimRegion {
    /// The node's.
    #[default]
    Scope,
    /// A `case`'s (its node a `case_statement`): its statements', or, for a
    /// `case` without any, falling through to the next, the next one's, ex:
    /// `case A: case B: f();`'s `f();` is both A's and B's (its claims, of the
    /// same range, are one, whose records have both contexts; see
    /// `merge_records`).
    Case,
    /// Where its node (an expression) is true: the code an `if`'s condition
    /// implying it runs (its consequence), or which runs if the condition is
    /// false when that implies it (its `else`, and the rest of the `if`'s
    /// block if its consequence leaves it, ex: `if (x.type() != U::TFoo) {
    /// return; }`'s, for `x.type() == U::TFoo`), or after an assertion of it
    /// (ex: `MOZ_ASSERT`, `NS_ENSURE_TRUE`), through parentheses, `!`, `&&`
    /// (true if it's true) and `||` (false if it's false), and macros which
    /// pass their argument on (ex: `NS_WARN_IF`, `MOZ_UNLIKELY`).  For an
    /// `||` (or a false `&&`) of several such, each one's claim is of the
    /// same code, which is all of theirs (ex: `if (x.type() == U::TA ||
    /// x.type() == U::TB) {`).
    WhereTrue,
    /// Where its node is false (ex: `x.type() != U::TFoo`'s, for the variant
    /// `TFoo`); see `WhereTrue`.
    WhereFalse,
}

/// Where a claim's context is (see `QueryRule::context_from`).
#[derive(Clone, Debug, Deserialize)]
pub struct ContextFrom {
    pub capture: String,
    pub sym: String,
}

/// How a use names something in any file, which `Resolvables` finds once all
/// of the files are analyzed.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Resolve {
    /// The definition (with the use rule's `sym` as the prefix of its
    /// symbol) whose pretty name shares the most leading words with the use's
    /// text (ignoring case, and punctuation around words), if just one does
    /// (ex: "Atomics.wait for more details." names "Atomics.wait,
    /// Atomics.waitAsync, and Atomics.notify"), at those words.
    DefPrefix,
    /// The constant (of the use's grammar) that the use's text names (by its
    /// last component, ex: "ON_UPDATE" for "UIState.ON_UPDATE"): the file's
    /// own, or else the tree's, if all of the tree's constants of that name
    /// have the same value.  The rule's templates see its `value`.
    Constant,
    /// The taskcluster task (with the use rule's `sym` as the prefix of its
    /// symbol, ex: `TASK_`) whose label the use's text is, if just one's is:
    /// a task `<kind>::<name>`'s label is `<kind>-<name>`, or for one of a
    /// `tasks-from` file's (not its kind's kind.yml), also
    /// `<kind>-<file>-<name>`, its file's name without `.yml` (as
    /// gecko_taskgraph's source-test transforms name them; ex:
    /// "source-test-file-metadata-bugzilla-components").  Ex: the task labels
    /// a target tasks method returns.
    TaskLabel,
}

/// Which scalar of a matched entry a data rule's records are at.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DataSubject {
    #[default]
    Key,
    Value,
}

#[derive(Debug, Deserialize)]
pub struct DataRule {
    pub path: String,
    #[serde(default)]
    pub at: DataSubject,
    pub role: Role,
    pub sym: String,
    pub pretty: String,
    /// The source records' pretty prefix, if any.
    #[serde(default)]
    pub syntax_kind: String,
    /// The target records' kind, if not the role's (ex: "glean").
    #[serde(default)]
    pub kind: Option<AnalysisKind>,
    /// Whether keys whose values span lines have nesting ranges.
    #[serde(default)]
    pub nesting: bool,
    #[serde(default)]
    pub structured: Option<StructuredRule>,
    /// Keys of entries the rule leaves out (ex: "task-defaults"), and values
    /// of its subjects (ex: keyed-by "default"s).
    #[serde(default)]
    pub except_keys: Vec<String>,
    #[serde(default)]
    pub except_values: Vec<String>,
    /// A template whose output's (whitespace-separated) words each get the
    /// rule's records, with the word as `item`.
    #[serde(default)]
    pub each: Option<String>,
    /// Whether its definitions are the context of the records inside the
    /// entries it matches.
    #[serde(default)]
    pub scope: bool,
    #[serde(default)]
    pub inherits: Vec<InheritRule>,
    /// Whether its definitions use their scope's symbol (with themselves as
    /// the context), ex: a toolchain alias, the task it's an alias of, so
    /// that diagrams go through the alias to the task.
    #[serde(default)]
    pub uses_scope: bool,
}

#[derive(Debug, Deserialize)]
pub struct StructuredRule {
    pub kind: String,
    pub impl_kind: String,
    #[serde(default)]
    pub bindings: Vec<BindingRule>,
}

/// A binding slot, to `sym` or to the symbol whose pretty name is `pretty`
/// (templates; a slot whose template renders empty is left out).
#[derive(Debug, Deserialize)]
pub struct BindingRule {
    pub slot_kind: BindingSlotKind,
    pub slot_lang: BindingSlotLang,
    pub owner_lang: BindingOwnerLang,
    #[serde(default)]
    pub impl_kind: Option<BindingImplKind>,
    #[serde(default)]
    pub sym: Option<String>,
    #[serde(default)]
    pub pretty: Option<String>,
}

/// The language of a mapping's grammar.  (The `markup` grammar's mappings
/// have element rules, which aren't tree-sitter's; see `markup_records`.  Its
/// language is a placeholder, for queries it doesn't have.)
fn grammar_language(grammar: &str) -> Result<tree_sitter::Language, String> {
    match grammar {
        "markup" => Ok(tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()),
        "fluent" => Ok(tree_sitter_fluent::LANGUAGE.into()),
        "yaml" => Ok(tree_sitter_yaml::LANGUAGE.into()),
        "mozcpp" => Ok(tree_sitter_mozcpp::LANGUAGE.into()),
        "rust" => Ok(tree_sitter_rust::LANGUAGE.into()),
        "typescript" => Ok(tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()),
        "python" => Ok(tree_sitter_python::LANGUAGE.into()),
        _ => Err(format!("Unknown grammar {}", grammar)),
    }
}

struct CompiledScope {
    name: String,
    query: tree_sitter::Query,
    sym: liquid::Template,
    pretty: liquid::Template,
}

struct CompiledRule {
    role: Role,
    query: tree_sitter::Query,
    // (Shared with uses resolving through constants, which render them once
    // they know the constants' values.)
    sym: std::sync::Arc<liquid::Template>,
    pretty: std::sync::Arc<liquid::Template>,
    syntax_kind: String,
    /// Its syntax kind's template, if it's one (ex: "{{ id }} =").
    syntax_kind_template: Option<liquid::Template>,
    nesting: Option<String>,
    kind: Option<AnalysisKind>,
    regex: Option<regex::Regex>,
    /// How its uses resolve, and the prefix of the symbols they resolve to.
    resolve: Option<(Resolve, String)>,
    slot: Option<BindingSlotKind>,
    /// Its definitions' structured records' kind and implementation kind.
    structured: Option<(String, String)>,
    /// See `QueryRule::forward_parameters`.
    forward_parameters: bool,
    /// See `QueryRule::flows_from`.
    flows_from: Option<BindingSlotKind>,
    /// Whether its templates use the event listener its hits are in (JS's;
    /// see `js_values::listener_of`).
    listener: bool,
    /// Whether its templates use its `@element` capture's element's id (JS's;
    /// see `js_values::element_id_of`), without which it has no records.
    element_id: bool,
    /// See `QueryRule::context_from`.
    context_from: Option<ContextFrom>,
    /// See `QueryRule::claim_region`.
    claim_region: ClaimRegion,
}

impl CompiledRule {
    /// Its syntax kind, for a hit with the template variables `globals`.
    fn syntax_kind(&self, globals: &liquid::Object) -> Result<String, String> {
        match &self.syntax_kind_template {
            Some(template) => template.render(globals).map_err(|e| e.to_string()),
            None => Ok(self.syntax_kind.clone()),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum SegmentKind {
    Key(String),
    AnyKey,
    Item,
    AnyDepth,
}

/// A data path's segment, with the key and scalar value which the value of an
/// entry it matches must have, if any (`key[name=value]`).
#[derive(Debug, PartialEq, Eq)]
struct Segment {
    kind: SegmentKind,
    predicate: Option<(String, String)>,
}

fn parse_data_path(path: &str) -> Vec<Segment> {
    path.split('/')
        .map(|segment| {
            let (name, predicate) = match segment.strip_suffix(']').and_then(|s| s.split_once('['))
            {
                Some((name, predicate)) if !predicate.is_empty() => (
                    name,
                    predicate
                        .split_once('=')
                        .map(|(key, value)| (key.to_string(), value.to_string())),
                ),
                _ => (segment, None),
            };
            let kind = match name {
                "*" => SegmentKind::AnyKey,
                "[]" => SegmentKind::Item,
                "**" => SegmentKind::AnyDepth,
                key => SegmentKind::Key(key.to_string()),
            };
            Segment { kind, predicate }
        })
        .collect()
}

struct CompiledBinding {
    slot_kind: BindingSlotKind,
    slot_lang: BindingSlotLang,
    owner_lang: BindingOwnerLang,
    impl_kind: Option<BindingImplKind>,
    sym: Option<liquid::Template>,
    pretty: Option<liquid::Template>,
}

struct CompiledStructured {
    kind: String,
    impl_kind: String,
    bindings: Vec<CompiledBinding>,
}

struct CompiledDataRule {
    path: Vec<Segment>,
    at: DataSubject,
    role: Role,
    sym: liquid::Template,
    pretty: liquid::Template,
    syntax_kind: String,
    kind: Option<AnalysisKind>,
    nesting: bool,
    structured: Option<CompiledStructured>,
    except_keys: Vec<String>,
    except_values: Vec<String>,
    each: Option<liquid::Template>,
    scope: bool,
    inherits: Vec<(Vec<Segment>, liquid::Template, liquid::Template)>,
    uses_scope: bool,
}

/// An element rule ready to analyze markup with (see `ElementRule`).
struct CompiledElementRule {
    attr: String,
    tags: Vec<String>,
    role: Role,
    sym: liquid::Template,
    pretty: liquid::Template,
    syntax_kind: liquid::Template,
    slot: Option<BindingSlotKind>,
    scope: bool,
    structured: Option<(String, String)>,
}

/// A mapping ready to analyze files with.
pub struct CompiledMapping {
    pub name: String,
    grammar: String,
    paths: GlobSet,
    exclude_paths: GlobSet,
    contains: Vec<String>,
    language: tree_sitter::Language,
    when: Vec<(Vec<Segment>, String)>,
    scopes: Vec<CompiledScope>,
    rules: Vec<CompiledRule>,
    data: Vec<CompiledDataRule>,
    elements: Vec<CompiledElementRule>,
    markup_query: Option<tree_sitter::Query>,
    document_kind: Option<String>,
    /// The file scope's symbol and pretty name, and whether the file defines
    /// it.
    file_scope: Option<(liquid::Template, liquid::Template, bool)>,
}

impl CompiledMapping {
    pub fn new(name: &str, mapping: &Mapping) -> Result<CompiledMapping, String> {
        let language = grammar_language(&mapping.grammar)?;
        let liquid = liquid::ParserBuilder::with_stdlib()
            .filter(AtEscapeFilterParser)
            .filter(CamelCaseFilterParser)
            .filter(PascalCaseFilterParser)
            .filter(SnakeCaseFilterParser)
            .filter(RegexExpansionsFilterParser)
            .build()
            .map_err(|e| e.to_string())?;
        let template = |source: &str| {
            liquid
                .parse(source)
                .map_err(|e| format!("{}: template {:?}: {}", name, source, e))
        };
        let query = |source: &str| {
            tree_sitter::Query::new(&language, source)
                .map_err(|e| format!("{}: query {:?}: {}", name, source, e.message))
        };
        let globs = |globs: &[String]| {
            let mut set = GlobSetBuilder::new();
            for glob in globs {
                set.add(Glob::new(glob).map_err(|e| e.to_string())?);
            }
            set.build().map_err(|e| e.to_string())
        };
        if !mapping.data.is_empty() || !mapping.when.is_empty() {
            data_view_kind(&mapping.grammar)
                .ok_or_else(|| format!("{}: {} has no data view", name, mapping.grammar))?;
        }
        Ok(CompiledMapping {
            name: name.to_string(),
            grammar: mapping.grammar.clone(),
            paths: globs(&mapping.paths)?,
            exclude_paths: globs(&mapping.exclude_paths)?,
            contains: mapping.contains.clone(),
            when: mapping
                .when
                .iter()
                .map(|condition| (parse_data_path(&condition.path), condition.prefix.clone()))
                .collect(),
            scopes: mapping
                .scopes
                .iter()
                .map(|scope| {
                    Ok(CompiledScope {
                        name: scope.name.clone(),
                        query: query(&scope.query)?,
                        sym: template(&scope.sym)?,
                        pretty: template(&scope.pretty)?,
                    })
                })
                .collect::<Result<_, String>>()?,
            rules: mapping
                .rules
                .iter()
                .map(|rule| {
                    let sym = template(&rule.sym)?;
                    let resolve = match rule.resolve {
                        Some(resolve @ (Resolve::DefPrefix | Resolve::TaskLabel))
                            if rule.role == Role::Use =>
                        {
                            let prefix = sym
                                .render(&liquid::Object::new())
                                .map_err(|e| e.to_string())?;
                            Some((resolve, prefix))
                        }
                        Some(Resolve::Constant) if rule.role == Role::Use => {
                            Some((Resolve::Constant, String::new()))
                        }
                        Some(_) => return Err(format!("{}: only uses resolve", name)),
                        None => None,
                    };
                    if rule.flows_from.is_some()
                        && (rule.role != Role::Use || mapping.grammar != "typescript")
                    {
                        return Err(format!("{}: only JS uses flow from others", name));
                    }
                    if rule.claim_region != ClaimRegion::Scope && rule.role != Role::Claim {
                        return Err(format!("{}: only claims have claim regions", name));
                    }
                    if let Some(from) = &rule.context_from {
                        if rule.role != Role::Claim {
                            return Err(format!("{}: only claims have contexts from", name));
                        }
                        regex::Regex::new(&from.sym)
                            .map_err(|e| format!("{}: context_from's sym: {}", name, e))?;
                    }
                    let is_template = |source: &str| source.contains("{{") || source.contains("{%");
                    Ok(CompiledRule {
                        role: rule.role,
                        query: query(&rule.query)?,
                        sym: std::sync::Arc::new(sym),
                        pretty: std::sync::Arc::new(template(&rule.pretty)?),
                        syntax_kind: rule.syntax_kind.clone(),
                        syntax_kind_template: match is_template(&rule.syntax_kind) {
                            true => Some(template(&rule.syntax_kind)?),
                            false => None,
                        },
                        flows_from: rule.flows_from,
                        listener: mapping.grammar == "typescript"
                            && [&rule.sym, &rule.pretty, &rule.syntax_kind]
                                .iter()
                                .any(|source| source.contains("listener")),
                        element_id: mapping.grammar == "typescript"
                            && [&rule.sym, &rule.pretty, &rule.syntax_kind]
                                .iter()
                                .any(|source| source.contains("element_id")),
                        nesting: rule.nesting.clone(),
                        kind: rule.kind,
                        regex: rule
                            .regex
                            .as_deref()
                            .map(regex::Regex::new)
                            .transpose()
                            .map_err(|e| format!("{}: regex: {}", name, e))?,
                        resolve,
                        slot: rule.slot,
                        context_from: rule.context_from.clone(),
                        claim_region: rule.claim_region,
                        forward_parameters: rule.forward_parameters,
                        structured: match &rule.structured {
                            Some(structured)
                                if rule.role == Role::Def && structured.bindings.is_empty() =>
                            {
                                Some((structured.kind.clone(), structured.impl_kind.clone()))
                            }
                            Some(_) => {
                                return Err(format!(
                                    "{}: only definitions' query rules are structured, without bindings",
                                    name
                                ));
                            }
                            None => None,
                        },
                    })
                })
                .collect::<Result<_, String>>()?,
            data: mapping
                .data
                .iter()
                .map(|rule| {
                    let structured = match &rule.structured {
                        Some(structured) => Some(CompiledStructured {
                            kind: structured.kind.clone(),
                            impl_kind: structured.impl_kind.clone(),
                            bindings: structured
                                .bindings
                                .iter()
                                .map(|binding| {
                                    Ok(CompiledBinding {
                                        slot_kind: binding.slot_kind,
                                        slot_lang: binding.slot_lang,
                                        owner_lang: binding.owner_lang,
                                        impl_kind: binding.impl_kind,
                                        sym: binding.sym.as_deref().map(template).transpose()?,
                                        pretty: binding
                                            .pretty
                                            .as_deref()
                                            .map(template)
                                            .transpose()?,
                                    })
                                })
                                .collect::<Result<_, String>>()?,
                        }),
                        None => None,
                    };
                    if matches!(rule.role, Role::Constant | Role::Claim) {
                        return Err(format!("{}: data rules can't be constants or claims", name));
                    }
                    if (rule.scope || !rule.inherits.is_empty()) && rule.role != Role::Def {
                        return Err(format!("{}: only definitions can be scopes", name));
                    }
                    if rule.uses_scope && rule.role != Role::Def {
                        return Err(format!("{}: only definitions can use their scopes", name));
                    }
                    Ok(CompiledDataRule {
                        path: parse_data_path(&rule.path),
                        at: rule.at,
                        role: rule.role,
                        sym: template(&rule.sym)?,
                        pretty: template(&rule.pretty)?,
                        syntax_kind: rule.syntax_kind.clone(),
                        kind: rule.kind,
                        nesting: rule.nesting,
                        structured,
                        except_keys: rule.except_keys.clone(),
                        except_values: rule.except_values.clone(),
                        each: rule.each.as_deref().map(template).transpose()?,
                        scope: rule.scope || !rule.inherits.is_empty(),
                        inherits: rule
                            .inherits
                            .iter()
                            .map(|inherit| {
                                Ok((
                                    parse_data_path(&inherit.when),
                                    template(&inherit.sym)?,
                                    template(&inherit.pretty)?,
                                ))
                            })
                            .collect::<Result<_, String>>()?,
                        uses_scope: rule.uses_scope,
                    })
                })
                .collect::<Result<_, String>>()?,
            file_scope: match &mapping.file_scope {
                Some(scope) => Some((
                    template(&scope.sym)?,
                    template(&scope.pretty)?,
                    scope.define,
                )),
                None => None,
            },
            elements: mapping
                .elements
                .iter()
                .map(|rule| {
                    if mapping.grammar != "markup" && mapping.markup_query.is_none() {
                        return Err(format!(
                            "{}: only markup (or a markup query's) has element rules",
                            name
                        ));
                    }
                    if !matches!(rule.role, Role::Def | Role::Use) {
                        return Err(format!("{}: element rules are definitions or uses", name));
                    }
                    Ok(CompiledElementRule {
                        attr: rule.attr.to_ascii_lowercase(),
                        tags: rule.tags.clone(),
                        role: rule.role,
                        sym: template(&rule.sym)?,
                        pretty: template(&rule.pretty)?,
                        syntax_kind: template(&rule.syntax_kind)?,
                        slot: rule.slot,
                        scope: rule.scope,
                        structured: rule
                            .structured
                            .as_ref()
                            .map(|structured| (structured.kind.clone(), structured.impl_kind.clone())),
                    })
                })
                .collect::<Result<_, String>>()?,
            markup_query: mapping.markup_query.as_deref().map(query).transpose()?,
            document_kind: mapping.document_kind.clone(),
            language,
        })
    }

    /// Whether the mapping applies to the file at `path` (relative to the
    /// tree's root), if its `when` conditions hold for the file.
    pub fn applies_to(&self, path: &str) -> bool {
        self.paths.is_match(path) && !self.exclude_paths.is_match(path)
    }

    /// Whether the mapping applies to a file with `source` (see `contains`).
    pub fn applies_to_source(&self, source: &str) -> bool {
        self.contains.is_empty() || self.contains.iter().any(|s| source.contains(s.as_str()))
    }

    /// The prefixes of the symbols of the definitions which its uses resolve
    /// to (see `Resolve`).
    pub fn resolving_prefixes(&self) -> Vec<String> {
        self.rules
            .iter()
            .filter_map(|rule| Some(rule.resolve.as_ref()?.1.clone()))
            .collect()
    }
}

/// The mappings in `languages/semantic_mappings/`, by file name.
pub fn builtin_mappings() -> Result<Vec<CompiledMapping>, String> {
    let mut mappings = vec![];
    let mut files: Vec<_> = MAPPINGS_DIR.files().collect();
    files.sort_by_key(|file| file.path());
    for file in files {
        let name = file.path().to_string_lossy().into_owned();
        let text = file
            .contents_utf8()
            .ok_or_else(|| format!("{} isn't UTF-8", name))?;
        let mapping: Mapping = toml::from_str(text).map_err(|e| format!("{}: {}", name, e))?;
        mappings.push(CompiledMapping::new(&name, &mapping)?);
    }
    Ok(mappings)
}

// ## Data views

#[derive(Clone, Copy)]
enum DataViewKind {
    Yaml,
}

fn data_view_kind(grammar: &str) -> Option<DataViewKind> {
    match grammar {
        "yaml" => Some(DataViewKind::Yaml),
        _ => None,
    }
}

/// A scalar of a document's data, with its node and its value (ex: without
/// its quotes).
struct Scalar<'t> {
    node: tree_sitter::Node<'t>,
    value: String,
}

/// A document's data, from its syntax tree.
enum Data<'t> {
    Map(Vec<Entry<'t>>),
    Seq(Vec<Entry<'t>>),
    Scalar(Scalar<'t>),
    /// Null, aliases, and keys which aren't scalars.
    Other,
}

/// An entry of a map (with a key) or a sequence (without).
struct Entry<'t> {
    key: Option<Scalar<'t>>,
    value: Data<'t>,
    value_node: Option<tree_sitter::Node<'t>>,
}

impl<'t> Data<'t> {
    fn entries(&self) -> &[Entry<'t>] {
        match self {
            Data::Map(entries) | Data::Seq(entries) => entries,
            _ => &[],
        }
    }
}

/// YAML which Mozilla's build preprocesses: a value that's a substitution
/// (`@NAME@`, ex: in StaticPrefList.yaml) isn't valid YAML, so it becomes a
/// quoted string of the same length, `"NAME"`.  (A plain scalar can't start
/// with `@`, so this only changes YAML that isn't valid otherwise.)
pub(crate) fn preprocess_yaml(source: &str) -> Option<String> {
    lazy_static::lazy_static! {
        static ref SUBSTITUTION: regex::Regex =
            regex::Regex::new(r"(?m)((?:^|:|-)[ ]+)@([A-Za-z_][A-Za-z0-9_]*)@([ ]*(?:#.*)?)$")
                .unwrap();
    }
    if !SUBSTITUTION.is_match(source) {
        return None;
    }
    Some(SUBSTITUTION.replace_all(source, "$1\"$2\"$3").into_owned())
}

/// A YAML scalar's value: plain scalars' lines folded, quoted scalars' quotes
/// and escapes removed.
fn yaml_scalar_value(node: &tree_sitter::Node, text: &str) -> String {
    match node.kind() {
        "single_quote_scalar" => text
            .strip_prefix('\'')
            .and_then(|t| t.strip_suffix('\''))
            .unwrap_or(text)
            .replace("''", "'"),
        "double_quote_scalar" => {
            let inner = text
                .strip_prefix('"')
                .and_then(|t| t.strip_suffix('"'))
                .unwrap_or(text);
            let mut value = String::new();
            let mut chars = inner.chars();
            while let Some(c) = chars.next() {
                if c != '\\' {
                    value.push(c);
                    continue;
                }
                match chars.next() {
                    Some('n') => value.push('\n'),
                    Some('t') => value.push('\t'),
                    Some('0') => value.push('\0'),
                    Some(other) => value.push(other),
                    None => {}
                }
            }
            value
        }
        "plain_scalar" => text.lines().map(str::trim).collect::<Vec<_>>().join(" "),
        _ => text.to_string(),
    }
}

/// The data of a tree-sitter-yaml node (for a stream, its first document's).
fn yaml_data<'t>(node: tree_sitter::Node<'t>, source: &str) -> Data<'t> {
    let content = |node: tree_sitter::Node<'t>| {
        let mut cursor = node.walk();
        node.named_children(&mut cursor)
            .find(|child| !matches!(child.kind(), "anchor" | "tag" | "comment"))
    };
    let entry = |key: Option<tree_sitter::Node<'t>>, value: Option<tree_sitter::Node<'t>>| {
        let key = key.and_then(|key| match yaml_data(key, source) {
            Data::Scalar(scalar) => Some(scalar),
            _ => None,
        });
        Entry {
            key,
            value: value
                .map(|value| yaml_data(value, source))
                .unwrap_or(Data::Other),
            value_node: value,
        }
    };
    match node.kind() {
        "stream" => {
            let mut cursor = node.walk();
            let document = node
                .named_children(&mut cursor)
                .find(|child| child.kind() == "document" || child.kind() == "ERROR");
            document.map_or(Data::Other, |document| yaml_data(document, source))
        }
        "document" | "block_node" | "flow_node" => {
            content(node).map_or(Data::Other, |content| yaml_data(content, source))
        }
        "block_mapping" | "flow_mapping" => {
            let mut cursor = node.walk();
            Data::Map(
                node.named_children(&mut cursor)
                    .filter_map(|child| match child.kind() {
                        "block_mapping_pair" | "flow_pair" => Some(entry(
                            child.child_by_field_name("key"),
                            child.child_by_field_name("value"),
                        )),
                        // (A flow mapping's key without a value.)
                        "flow_node" => Some(entry(Some(child), None)),
                        _ => None,
                    })
                    .collect(),
            )
        }
        "block_sequence" | "flow_sequence" => {
            let mut cursor = node.walk();
            Data::Seq(
                node.named_children(&mut cursor)
                    .filter_map(|child| match child.kind() {
                        "block_sequence_item" => Some(entry(None, content(child))),
                        "flow_node" => Some(entry(None, Some(child))),
                        "flow_pair" => Some(Entry {
                            key: None,
                            value: Data::Map(vec![entry(
                                child.child_by_field_name("key"),
                                child.child_by_field_name("value"),
                            )]),
                            value_node: Some(child),
                        }),
                        _ => None,
                    })
                    .collect(),
            )
        }
        "plain_scalar" | "single_quote_scalar" | "double_quote_scalar" | "block_scalar" => {
            Data::Scalar(Scalar {
                node,
                value: yaml_scalar_value(&node, &source[node.start_byte()..node.end_byte()]),
            })
        }
        // (Error recovery: the pairs which parsed, and keys whose values
        // didn't.)
        "ERROR" => {
            let mut cursor = node.walk();
            let children: Vec<_> = node.children(&mut cursor).collect();
            let mut entries = vec![];
            for (i, child) in children.iter().enumerate() {
                match child.kind() {
                    "block_mapping_pair" | "flow_pair" => entries.push(entry(
                        child.child_by_field_name("key"),
                        child.child_by_field_name("value"),
                    )),
                    "flow_node" if children.get(i + 1).is_some_and(|next| next.kind() == ":") => {
                        entries.push(entry(Some(*child), None))
                    }
                    "block_node" | "block_mapping" | "ERROR" => {
                        if let Data::Map(more) = yaml_data(*child, source) {
                            entries.extend(more);
                        }
                    }
                    _ => {}
                }
            }
            Data::Map(entries)
        }
        _ => Data::Other,
    }
}

/// An entry which a data path matched, with the keys from the root to it.
struct DataMatch<'d, 't> {
    keys: Vec<String>,
    entry: &'d Entry<'t>,
}

fn match_data_path<'d, 't>(
    data: &'d Data<'t>,
    path: &[Segment],
    keys: &mut Vec<String>,
    out: &mut Vec<DataMatch<'d, 't>>,
) {
    let Some((first, rest)) = path.split_first() else {
        return;
    };
    let is_map = matches!(data, Data::Map(_));
    let any_depth = first.kind == SegmentKind::AnyDepth;
    for entry in data.entries() {
        let accepted = match &first.kind {
            SegmentKind::Key(key) => is_map && entry.key.as_ref().is_some_and(|k| k.value == *key),
            SegmentKind::AnyKey => is_map && entry.key.is_some(),
            SegmentKind::Item => !is_map,
            SegmentKind::AnyDepth => true,
        };
        let satisfies = |(key, value): &(String, String)| {
            entry.value.entries().iter().any(|child| {
                child.key.as_ref().is_some_and(|k| k.value == *key)
                    && matches!(&child.value, Data::Scalar(scalar) if scalar.value == *value)
            })
        };
        if !accepted || first.predicate.as_ref().is_some_and(|p| !satisfies(p)) {
            continue;
        }
        let pushed = entry.key.as_ref().map(|key| keys.push(key.value.clone()));
        if any_depth {
            // (One more level; zero levels are below.)
            match_data_path(&entry.value, path, keys, out);
        } else if rest.is_empty() {
            out.push(DataMatch {
                keys: keys.clone(),
                entry,
            });
        } else {
            match_data_path(&entry.value, rest, keys, out);
        }
        if pushed.is_some() {
            keys.pop();
        }
    }
    if any_depth {
        match_data_path(data, rest, keys, out);
    }
}

fn conditions_hold(conditions: &[(Vec<Segment>, String)], data: &Data) -> bool {
    conditions.iter().all(|(path, prefix)| {
        let mut matches = vec![];
        match_data_path(data, path, &mut vec![], &mut matches);
        matches.iter().any(|m| match &m.entry.value {
            Data::Scalar(scalar) => scalar.value.starts_with(prefix.as_str()),
            _ => false,
        })
    })
}

// ## Records

/// An enclosing scope in a file.
struct ScopeInstance {
    start_byte: usize,
    end_byte: usize,
    /// The id of the node of its name, so that the record which names it isn't
    /// in it.
    name_node: usize,
    kind: String,
    name: String,
    sym: String,
    pretty: String,
}

fn capture_index(query: &tree_sitter::Query, name: &str) -> Option<u32> {
    query
        .capture_names()
        .iter()
        .position(|capture| *capture == name)
        .map(|i| i as u32)
}

fn node_text<'s>(node: &tree_sitter::Node, source: &'s str) -> &'s str {
    &source[node.start_byte()..node.end_byte()]
}

thread_local! {
    /// The file being analyzed's template variables (see `FileVars`), which
    /// all of its rules' templates see.
    static FILE_VARS: std::cell::RefCell<Vec<(String, String)>> =
        const { std::cell::RefCell::new(vec![]) };
}

/// What the templates of a file's rules know of it, besides its source: its
/// `path`, and for a script of a document (see `js_environments::rules::
/// DocumentRule`), the `document` (its page's path), if it's of one
/// document (else it's empty), ex: browser/base/content/sanitizeDialog.js's,
/// browser/base/content/sanitize_v2.xhtml.
#[derive(Clone, Debug, Default)]
pub struct FileVars {
    pub document: Option<String>,
}

/// The template variables for the scopes in `enclosing` (outermost first),
/// plus `captures`.
fn template_globals(enclosing: &[&ScopeInstance], captures: &[(String, String)]) -> liquid::Object {
    let mut scope = liquid::Object::new();
    let mut context = liquid::Object::new();
    let mut outer = None;
    for instance in enclosing {
        let object = liquid::object!({
            "name": instance.name,
            "sym": instance.sym,
            "pretty": instance.pretty,
        });
        scope.insert(
            instance.kind.clone().into(),
            liquid::model::Value::Object(object.clone()),
        );
        outer.get_or_insert_with(|| object.clone());
        context = object;
    }
    let mut globals = liquid::object!({
        "scope": scope,
        "context": context,
        "outer": outer.unwrap_or_default(),
    });
    FILE_VARS.with(|vars| {
        for (name, text) in vars.borrow().iter() {
            globals.insert(
                name.clone().into(),
                liquid::model::Value::scalar(text.clone()),
            );
        }
    });
    for (name, text) in captures {
        globals.insert(
            name.clone().into(),
            liquid::model::Value::scalar(text.clone()),
        );
    }
    globals
}

/// The offsets of the starts of `source`'s lines.
fn line_starts_of(source: &str) -> Vec<usize> {
    let mut starts = vec![0];
    starts.extend(source.match_indices('\n').map(|(i, _)| i + 1));
    starts
}

/// The location of the bytes `range` of `source` (whose lines start at
/// `line_starts`), which are on one line (or else the first line's).
fn byte_location(source: &str, line_starts: &[usize], range: Range<usize>) -> Location {
    let line = line_starts.partition_point(|&start| start <= range.start) - 1;
    let end = source[range.clone()]
        .find('\n')
        .map_or(range.end, |i| range.start + i);
    Location {
        lineno: line as u32 + 1,
        col_start: (range.start - line_starts[line]) as u32,
        col_end: (end - line_starts[line]) as u32,
    }
}

fn location(node: &tree_sitter::Node) -> Location {
    let start = node.start_position();
    let end = node.end_position();
    Location {
        lineno: start.row as u32 + 1,
        col_start: start.column as u32,
        // (A record's node is on one line; if it isn't, its first line's.)
        col_end: if end.row == start.row {
            end.column as u32
        } else {
            start.column as u32
        },
    }
}

/// The (1-based) last line with any of `node`'s text, other than comments
/// (which a YAML block can end with, even when they're outdented).
fn last_line(node: &tree_sitter::Node) -> u32 {
    let mut node = *node;
    // (Scalars' children, if any, aren't all of their text, ex: a block
    // scalar's only child is its `|`.)
    while !node.kind().ends_with("_scalar") {
        let mut cursor = node.walk();
        let last = node
            .named_children(&mut cursor)
            .filter(|child| child.kind() != "comment")
            .last();
        match last {
            Some(child) => node = child,
            None => break,
        }
    }
    let start = node.start_position();
    let end = node.end_position();
    if end.column == 0 && end.row > start.row {
        end.row as u32
    } else {
        end.row as u32 + 1
    }
}

/// An analysis record for a file, in the order they're written.
pub enum Record {
    Source(WithLocation<AnalysisSource<String>>),
    Target(WithLocation<AnalysisTarget<String>>),
    Structured(Location, serde_json::Value),
    /// A claim of a range for a context (see `Role::Claim`), which
    /// `merge_records` applies, and which isn't written.
    Claim(Claim),
}

/// A claim of a range (from its start's line and column to its end's) for a
/// context, its pretty name and symbol (see `Role::Claim`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    pub start: (u32, u32),
    pub end: (u32, u32),
    pub context: String,
    pub contextsym: String,
    /// Where its context is instead, if it's another analysis's use (see
    /// `QueryRule::context_from`): the use's line and columns' range, and
    /// its symbol's regex.
    pub from: Option<((u32, u32, u32), String)>,
    /// Its other contexts' symbols, those of other claims of the same range
    /// (see `merge_records`).
    pub also: Vec<String>,
}

/// The ranges a claim's `@scope` node claims (see `ClaimRegion`).
fn claim_regions(
    node: tree_sitter::Node,
    region: ClaimRegion,
    source: &str,
) -> Vec<(tree_sitter::Point, tree_sitter::Point)> {
    let range = |node: tree_sitter::Node| (node.start_position(), node.end_position());
    match region {
        ClaimRegion::Scope => vec![range(node)],
        ClaimRegion::Case => {
            // (A `case` without statements falls through to the next one's.)
            let mut case = node;
            while case.kind() == "case_statement" && !case_has_statements(case) {
                match case.next_named_sibling() {
                    Some(next) if next.kind() == "case_statement" => case = next,
                    _ => return vec![],
                }
            }
            vec![range(case)]
        }
        ClaimRegion::WhereTrue => where_true(node, true, source),
        ClaimRegion::WhereFalse => where_true(node, false, source),
    }
}

/// Whether a `case_statement` has statements (more than its `case`, value and
/// colon, and comments).
fn case_has_statements(case: tree_sitter::Node) -> bool {
    let value = case.child_by_field_name("value").map(|value| value.id());
    let mut cursor = case.walk();
    case.named_children(&mut cursor)
        .any(|child| Some(child.id()) != value && child.kind() != "comment")
}

/// The macros whose condition argument assertions are (the rest of their
/// statement's block is where it's true), and those passing their argument on.
const ASSERTING_MACROS: &[&str] = &[
    "MOZ_ASSERT",
    "MOZ_RELEASE_ASSERT",
    "MOZ_DIAGNOSTIC_ASSERT",
    "NS_ENSURE_TRUE",
    "NS_ENSURE_TRUE_VOID",
    // (`QM_TRY(OkIf(...))`, which returns if it's false; see `PASSING_MACROS`.)
    "QM_TRY",
];
const NEGATED_ASSERTING_MACROS: &[&str] = &["NS_ENSURE_FALSE", "NS_ENSURE_FALSE_VOID"];
const PASSING_MACROS: &[&str] = &["NS_WARN_IF", "MOZ_LIKELY", "MOZ_UNLIKELY", "OkIf"];

/// Where an expression `node` has the value `want` (see
/// `ClaimRegion::WhereTrue`): the code its enclosing `if`, or assertion, says
/// it does, by the operators and macros between them.
fn where_true(
    node: tree_sitter::Node,
    want: bool,
    source: &str,
) -> Vec<(tree_sitter::Point, tree_sitter::Point)> {
    let mut node = node;
    let mut want = want;
    let operator = |node: tree_sitter::Node| {
        node.child_by_field_name("operator")
            .map(|op| op.kind().to_string())
            .unwrap_or_default()
    };
    loop {
        let Some(parent) = node.parent() else {
            return vec![];
        };
        match parent.kind() {
            "parenthesized_expression" => {}
            "unary_expression" if matches!(operator(parent).as_str(), "!" | "not") => {
                want = !want;
            }
            // (`a && b` true is both true, `a || b` false both false.)
            "binary_expression" => {
                let other = [
                    parent.child_by_field_name("left"),
                    parent.child_by_field_name("right"),
                ]
                .into_iter()
                .flatten()
                .find(|operand| operand.id() != node.id());
                match (operator(parent).as_str(), want) {
                    ("&&" | "and", true) | ("||" | "or", false) => {}
                    // (Several tests of a type, ex: `x.type() == U::TA ||
                    // x.type() == U::TB`, each claim the same code, the
                    // `||`'s, which is all of theirs; but not with other
                    // conditions, ex: `x.type() == U::TA || aForce`.)
                    ("||" | "or", true) | ("&&" | "and", false)
                        if other.is_some_and(|other| type_tests(other, source)) => {}
                    _ => return vec![],
                }
            }
            "argument_list" => {
                let Some(call) = parent
                    .parent()
                    .filter(|call| call.kind() == "call_expression")
                else {
                    return vec![];
                };
                let name = call
                    .child_by_field_name("function")
                    .filter(|function| function.kind() == "identifier")
                    .map(|function| node_text(&function, source).to_string())
                    .unwrap_or_default();
                // (Its first argument.)
                if parent.named_child(0).map(|first| first.id()) != Some(node.id()) {
                    return vec![];
                }
                if PASSING_MACROS.contains(&name.as_str()) {
                    node = call;
                    continue;
                }
                let asserts = match name.as_str() {
                    name if ASSERTING_MACROS.contains(&name) => want,
                    name if NEGATED_ASSERTING_MACROS.contains(&name) => !want,
                    _ => return vec![],
                };
                // (The rest of the assertion's statement's block.)
                return match call.parent() {
                    Some(statement) if asserts && statement.kind() == "expression_statement" => {
                        rest_of_block(statement).into_iter().collect()
                    }
                    _ => vec![],
                };
            }
            // (A conditional expression's branch, ex: `x.type() == U::TFoo ?
            // x.get_Foo().count() : 1`'s.)
            "conditional_expression"
                if parent.child_by_field_name("condition").map(|c| c.id()) == Some(node.id()) =>
            {
                let branch = parent.child_by_field_name(match want {
                    true => "consequence",
                    false => "alternative",
                });
                return branch
                    .map(|branch| vec![(branch.start_position(), branch.end_position())])
                    .unwrap_or_default();
            }
            "condition_clause" => {
                let Some(statement) = parent.parent().filter(|s| s.kind() == "if_statement") else {
                    return vec![];
                };
                let consequence = statement.child_by_field_name("consequence");
                if want {
                    return consequence
                        .map(|c| vec![(c.start_position(), c.end_position())])
                        .unwrap_or_default();
                }
                // (Its `else`, and if its consequence leaves its block, the
                // rest of it.)
                let mut regions = vec![];
                if let Some(alternative) = statement.child_by_field_name("alternative") {
                    let body = match alternative.kind() {
                        "else_clause" => alternative.named_child(0).unwrap_or(alternative),
                        _ => alternative,
                    };
                    regions.push((body.start_position(), body.end_position()));
                }
                if consequence.is_some_and(|c| exits(c, source)) {
                    regions.extend(rest_of_block(statement));
                }
                return regions;
            }
            _ => return vec![],
        }
        node = parent;
    }
}

/// Whether a statement leaves its block: a `return`, `break`, `continue`,
/// `goto` or `throw`, a `MOZ_CRASH`, or a block ending with one.
fn exits(statement: tree_sitter::Node, source: &str) -> bool {
    match statement.kind() {
        "return_statement" | "break_statement" | "continue_statement" | "goto_statement"
        | "throw_statement" => true,
        "compound_statement" => {
            let mut cursor = statement.walk();
            statement
                .named_children(&mut cursor)
                .filter(|child| child.kind() != "comment")
                .last()
                .is_some_and(|last| exits(last, source))
        }
        "expression_statement" => statement
            .named_child(0)
            .filter(|call| call.kind() == "call_expression")
            .and_then(|call| call.child_by_field_name("function"))
            .is_some_and(|function| {
                matches!(
                    node_text(&function, source),
                    "MOZ_CRASH" | "MOZ_CRASH_UNSAFE" | "MOZ_CRASH_UNSAFE_PRINTF"
                )
            }),
        _ => false,
    }
}

/// Whether an expression is only tests of a `type()` (`x.type() == U::TA`,
/// `x.type() != U::TB`, either way round), joined by `&&`s and `||`s (see
/// `where_true`).
fn type_tests(node: tree_sitter::Node, source: &str) -> bool {
    match node.kind() {
        "parenthesized_expression" => node
            .named_child(0)
            .is_some_and(|inner| type_tests(inner, source)),
        "binary_expression" => {
            let op = node
                .child_by_field_name("operator")
                .map(|op| op.kind())
                .unwrap_or_default();
            let (Some(left), Some(right)) = (
                node.child_by_field_name("left"),
                node.child_by_field_name("right"),
            ) else {
                return false;
            };
            match op {
                "&&" | "and" | "||" | "or" => type_tests(left, source) && type_tests(right, source),
                "==" | "!=" => [left, right].iter().any(|side| {
                    side.kind() == "call_expression"
                        && side
                            .child_by_field_name("function")
                            .filter(|f| f.kind() == "field_expression")
                            .and_then(|f| f.child_by_field_name("field"))
                            .is_some_and(|field| node_text(&field, source) == "type")
                }),
                _ => false,
            }
        }
        _ => false,
    }
}

/// The rest of a statement's block after it (to its end, a `}` or a
/// `case`'s), if it's in one.
fn rest_of_block(statement: tree_sitter::Node) -> Option<(tree_sitter::Point, tree_sitter::Point)> {
    let block = statement.parent()?;
    if !matches!(block.kind(), "compound_statement" | "case_statement") {
        return None;
    }
    Some((statement.end_position(), block.end_position()))
}

impl Claim {
    fn contains(&self, loc: &Location) -> bool {
        self.start <= (loc.lineno, loc.col_start) && (loc.lineno, loc.col_end) <= self.end
    }

    fn size(&self) -> (u32, u32) {
        (
            self.end.0 - self.start.0,
            match self.end.0 == self.start.0 {
                true => self.end.1.saturating_sub(self.start.1),
                false => u32::MAX,
            },
        )
    }
}

impl Record {
    fn loc(&self) -> Location {
        match self {
            Record::Source(source) => source.loc,
            Record::Target(target) => target.loc,
            Record::Structured(loc, _) => *loc,
            Record::Claim(claim) => Location {
                lineno: claim.start.0,
                col_start: claim.start.1,
                col_end: claim.start.1,
            },
        }
    }

    /// Its JSON line (empty for a claim, which isn't written).
    pub fn to_json(&self) -> String {
        match self {
            Record::Source(source) => serde_json::to_string(source).unwrap(),
            Record::Target(target) => serde_json::to_string(target).unwrap(),
            Record::Structured(_, value) => serde_json::to_string(value).unwrap(),
            Record::Claim(_) => String::new(),
        }
    }
}

pub(crate) fn source_record(
    loc: Location,
    syntax: &str,
    pretty: String,
    sym: String,
    nesting_range: SourceRange,
) -> Record {
    Record::Source(WithLocation {
        loc,
        data: AnalysisSource {
            source: SourceTag::Source,
            syntax: vec![syntax.to_string()],
            pretty,
            sym: vec![sym],
            no_crossref: false,
            nesting_range,
            type_pretty: None,
            type_sym: None,
            arg_ranges: vec![],
            expansion_info: None,
            confidence: None,
        },
    })
}

pub(crate) fn target_record(
    loc: Location,
    kind: AnalysisKind,
    pretty: String,
    sym: String,
    context: String,
    contextsym: String,
) -> Record {
    Record::Target(WithLocation {
        loc,
        data: AnalysisTarget {
            target: TargetTag::Target,
            kind,
            pretty,
            sym,
            context,
            contextsym,
            peek_range: LineRange::default(),
            arg_ranges: vec![],
            slot: None,
            ctxtra: vec![],
            also_contextsyms: vec![],
            nameless: false,
        },
    })
}

/// A rule's source (and, unless it's for keys, target) records.
#[allow(clippy::too_many_arguments)]
fn rule_records(
    records: &mut Vec<Record>,
    role: Role,
    loc: Location,
    syntax_kind: &str,
    kind: Option<AnalysisKind>,
    pretty: String,
    sym: String,
    nesting_range: SourceRange,
    context: (String, String),
    slot: Option<BindingSlotKind>,
) {
    let syntax = match role {
        Role::Def => "def",
        Role::Use => "use",
        Role::Key => "key",
        Role::Constant | Role::Claim => return,
    };
    let source_pretty = if syntax_kind.is_empty() {
        pretty.clone()
    } else {
        format!("{} {}", syntax_kind, pretty)
    };
    records.push(source_record(
        loc,
        syntax,
        source_pretty,
        sym.clone(),
        nesting_range,
    ));
    let kind = match (role, kind) {
        (Role::Key | Role::Constant | Role::Claim, _) => return,
        (_, Some(kind)) => kind,
        (Role::Def, None) => AnalysisKind::Def,
        (Role::Use, None) => AnalysisKind::Use,
    };
    let mut target = target_record(loc, kind, pretty, sym, context.0, context.1);
    if let Record::Target(target) = &mut target {
        target.data.slot = slot;
    }
    records.push(target);
}

/// A use which names something in any file (see `Resolve`).
pub struct UnresolvedUse {
    resolve: Resolve,
    /// For `DefPrefix`, the prefix of the symbols of the definitions it can
    /// name.
    prefix: String,
    /// What names the definition or constant, at `loc` (on one line).
    text: String,
    loc: Location,
    syntax_kind: String,
    kind: Option<AnalysisKind>,
    slot: Option<BindingSlotKind>,
    context: (String, String),
    /// For `Constant`, the grammar (whose constants it can name), and the
    /// rule's templates, and their variables, but for the constant's value.
    grammar: String,
    templates: Option<(
        std::sync::Arc<liquid::Template>,
        std::sync::Arc<liquid::Template>,
        liquid::Object,
    )>,
}

impl UnresolvedUse {
    /// What names the definition or constant.
    pub fn text(&self) -> &str {
        &self.text
    }
}

/// A constant's definition (see `Role::Constant`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Constant {
    pub grammar: String,
    pub name: String,
    pub value: String,
}

/// A file's analysis: its records, its constants, and the uses which name
/// things in any file.
pub struct Analysis {
    pub records: Vec<Record>,
    pub constants: Vec<Constant>,
    pub unresolved: Vec<UnresolvedUse>,
}

/// The words of `text`, with their bytes, without the punctuation around
/// them, lowercased, for comparing names.
fn name_words(text: &str) -> Vec<(Range<usize>, String)> {
    let punctuation = |c: char| ".,;:!?\"'`()[]{}<>".contains(c);
    let mut words = vec![];
    let mut pos = 0;
    for word in text.split_whitespace() {
        let start = pos + text[pos..].find(word).unwrap_or(0);
        pos = start + word.len();
        let trimmed = word.trim_matches(punctuation);
        if trimmed.is_empty() {
            continue;
        }
        let start = start + word.find(trimmed).unwrap_or(0);
        words.push((start..start + trimmed.len(), trimmed.to_lowercase()));
    }
    words
}

/// The labels of the definition with `pretty` in the file at `path`, if it's
/// a taskcluster task's (`<kind>::<name>`, in its kind's directory; see
/// `Resolve::TaskLabel`).
fn task_labels(path: &str, pretty: &str) -> Vec<String> {
    let Some((kind, name)) = pretty.split_once("::") else {
        return vec![];
    };
    let Some((dir, file)) = path.rsplit_once('/') else {
        return vec![];
    };
    if !dir.ends_with(&format!("/kinds/{}", kind)) || name.contains("::") {
        return vec![];
    }
    let mut labels = vec![format!("{}-{}", kind, name)];
    if let Some(stem) = file.strip_suffix(".yml").filter(|stem| *stem != "kind") {
        labels.push(format!("{}-{}-{}", kind, stem, name));
    }
    labels
}

/// What a file's analysis adds to `Resolvables`: the definitions uses can
/// name (their pretty names and symbols), and its constants (their grammars,
/// names and values).  (A tree's are saved with its index, for its try
/// pushes' semantic analyses, which analyze only their files; see
/// semantic-analyze's --save-resolvables.)
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub struct ResolvableParts {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub defs: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub constants: Vec<(String, String, String)>,
}

impl ResolvableParts {
    pub fn is_empty(&self) -> bool {
        self.defs.is_empty() && self.constants.is_empty()
    }
}

/// What uses in any file can name (see `Resolve`), from all of the files'
/// analyses, for resolving the uses once all of the files are analyzed.
#[derive(Default)]
pub struct Resolvables {
    /// The prefixes of the symbols of the definitions uses can name.
    prefixes: Vec<String>,
    /// Those definitions' pretty names (as words) and symbols.
    defs: Vec<(Vec<String>, String, String)>,
    /// Constants by their grammars and names, with their files and values.
    constants: std::collections::HashMap<(String, String), Vec<(String, String)>>,
    /// The definitions' labels, if they're tasks' (see `Resolve::TaskLabel`),
    /// with their pretty names and symbols.
    labels: std::collections::HashMap<String, Vec<(String, String)>>,
}

impl Resolvables {
    pub fn new(mappings: &[CompiledMapping]) -> Resolvables {
        Resolvables {
            prefixes: mappings
                .iter()
                .flat_map(|m| m.resolving_prefixes())
                .collect(),
            ..Default::default()
        }
    }

    /// Learn of what the analysis of the file at `path` defines.
    pub fn add(&mut self, path: &str, analysis: &Analysis) {
        let parts = self.parts(analysis);
        self.add_parts(path, &parts);
    }

    /// What a file's analysis adds (see `add`).
    pub fn parts(&self, analysis: &Analysis) -> ResolvableParts {
        let defs = analysis
            .records
            .iter()
            .filter_map(|record| match record {
                Record::Target(target)
                    if matches!(target.data.kind, AnalysisKind::Def | AnalysisKind::DocDef)
                        && self
                            .prefixes
                            .iter()
                            .any(|p| target.data.sym.starts_with(p.as_str())) =>
                {
                    Some((target.data.pretty.clone(), target.data.sym.clone()))
                }
                _ => None,
            })
            .collect();
        let constants = analysis
            .constants
            .iter()
            .map(|c| (c.grammar.clone(), c.name.clone(), c.value.clone()))
            .collect();
        ResolvableParts { defs, constants }
    }

    /// Learn of what the file at `path` defines, by its `parts`.
    pub fn add_parts(&mut self, path: &str, parts: &ResolvableParts) {
        for (pretty, sym) in &parts.defs {
            self.add_def(pretty, sym);
            for label in task_labels(path, pretty) {
                let defs = self.labels.entry(label).or_default();
                if !defs.iter().any(|(_, def_sym)| def_sym == sym) {
                    defs.push((pretty.clone(), sym.clone()));
                }
            }
        }
        for (grammar, name, value) in &parts.constants {
            self.constants
                .entry((grammar.clone(), name.clone()))
                .or_default()
                .push((path.to_string(), value.clone()));
        }
    }

    pub fn add_def(&mut self, pretty: &str, sym: &str) {
        let words = name_words(pretty).into_iter().map(|(_, w)| w).collect();
        self.defs.push((words, pretty.to_string(), sym.to_string()));
    }

    /// The value of the constant of `grammar` named `name`, for a use in the
    /// file at `path`.
    fn constant(&self, grammar: &str, name: &str, path: &str) -> Option<&str> {
        let constants = self
            .constants
            .get(&(grammar.to_string(), name.to_string()))?;
        if let Some((_, value)) = constants.iter().find(|(file, _)| file == path) {
            return Some(value);
        }
        let value = &constants.first()?.1;
        constants
            .iter()
            .all(|(_, other)| other == value)
            .then_some(value.as_str())
    }

    /// The records of the `unresolved` uses of the file at `path` which name
    /// something.
    pub fn resolve(&self, path: &str, unresolved: &[UnresolvedUse]) -> Result<Vec<Record>, String> {
        let mut records = vec![];
        for using in unresolved {
            let (loc, pretty, sym) = match using.resolve {
                Resolve::DefPrefix => {
                    let words = name_words(&using.text);
                    // (The definitions sharing the most leading words.)
                    let mut best: Vec<usize> = vec![];
                    let mut best_count = 0;
                    for (i, (def_words, _, sym)) in self.defs.iter().enumerate() {
                        if !sym.starts_with(&using.prefix) {
                            continue;
                        }
                        let count = words
                            .iter()
                            .zip(def_words)
                            .take_while(|((_, a), b)| a == *b)
                            .count();
                        if count > best_count {
                            best = vec![i];
                            best_count = count;
                        } else if count == best_count && count > 0 && self.defs[best[0]].2 != *sym {
                            best.push(i);
                        }
                    }
                    let [def] = best[..] else {
                        continue;
                    };
                    let (start, end) = (words[0].0.start, words[best_count - 1].0.end);
                    let loc = Location {
                        lineno: using.loc.lineno,
                        col_start: using.loc.col_start + start as u32,
                        col_end: using.loc.col_start + end as u32,
                    };
                    let (_, pretty, sym) = &self.defs[def];
                    (loc, pretty.clone(), sym.clone())
                }
                Resolve::TaskLabel => {
                    let found: Vec<&(String, String)> = self
                        .labels
                        .get(using.text.trim())
                        .into_iter()
                        .flatten()
                        .filter(|(_, sym)| sym.starts_with(&using.prefix))
                        .collect();
                    let [(pretty, sym)] = found[..] else {
                        continue;
                    };
                    (using.loc, pretty.clone(), sym.clone())
                }
                Resolve::Constant => {
                    let name = using
                        .text
                        .rsplit(['.', ':', '>'])
                        .next()
                        .unwrap_or_default()
                        .trim();
                    let Some(value) = self.constant(&using.grammar, name, path) else {
                        continue;
                    };
                    let Some((sym, pretty, globals)) = &using.templates else {
                        continue;
                    };
                    let mut globals = globals.clone();
                    globals.insert(
                        "value".into(),
                        liquid::model::Value::scalar(value.to_string()),
                    );
                    let sym = sym.render(&globals).map_err(|e| e.to_string())?;
                    let pretty = pretty.render(&globals).map_err(|e| e.to_string())?;
                    (using.loc, pretty, sym)
                }
            };
            rule_records(
                &mut records,
                Role::Use,
                loc,
                &using.syntax_kind,
                using.kind,
                pretty,
                sym,
                SourceRange::default(),
                using.context.clone(),
                using.slot,
            );
        }
        Ok(records)
    }
}

/// The records of a mapping's query rules, its constants, and its uses which
/// name things in any file.
fn query_records(
    mapping: &CompiledMapping,
    root: tree_sitter::Node,
    source: &str,
    analysis: &mut Analysis,
) -> Result<(), String> {
    // ## Scopes, outermost first.
    struct RawScope<'m> {
        start_byte: usize,
        end_byte: usize,
        name_node: usize,
        scope: &'m CompiledScope,
        name: String,
        captures: Vec<(String, String)>,
    }
    let mut raw_scopes: Vec<RawScope> = vec![];
    for scope in &mapping.scopes {
        let (Some(scope_capture), Some(name_capture)) = (
            capture_index(&scope.query, "scope"),
            capture_index(&scope.query, "name"),
        ) else {
            return Err(format!(
                "{}: scope {} needs @scope and @name",
                mapping.name, scope.name
            ));
        };
        let mut cursor = tree_sitter::QueryCursor::new();
        let mut matches = cursor.matches(&scope.query, root, source.as_bytes());
        while let Some(m) = matches.next() {
            let scope_node = m.captures().iter().find(|c| c.index == scope_capture);
            let name_node = m.captures().iter().find(|c| c.index == name_capture);
            if let (Some(scope_node), Some(name_node)) = (scope_node, name_node) {
                let captures = m
                    .captures()
                    .iter()
                    .map(|c| {
                        (
                            scope.query.capture_names()[c.index as usize].to_string(),
                            node_text(&c.node, source).to_string(),
                        )
                    })
                    .collect();
                raw_scopes.push(RawScope {
                    start_byte: scope_node.node.start_byte(),
                    end_byte: scope_node.node.end_byte(),
                    name_node: name_node.node.id(),
                    scope,
                    name: node_text(&name_node.node, source).to_string(),
                    captures,
                });
            }
        }
    }
    raw_scopes.sort_by_key(|raw| (raw.start_byte, std::cmp::Reverse(raw.end_byte)));
    let mut scopes: Vec<ScopeInstance> = vec![];
    for RawScope {
        start_byte,
        end_byte,
        name_node,
        scope,
        name,
        captures,
    } in raw_scopes
    {
        let enclosing: Vec<&ScopeInstance> = scopes
            .iter()
            .filter(|s| s.start_byte <= start_byte && end_byte <= s.end_byte)
            .collect();
        let globals = template_globals(&enclosing, &captures);
        let sym = scope.sym.render(&globals).map_err(|e| e.to_string())?;
        let pretty = scope.pretty.render(&globals).map_err(|e| e.to_string())?;
        scopes.push(ScopeInstance {
            start_byte,
            end_byte,
            name_node,
            kind: scope.name.clone(),
            name,
            sym,
            pretty,
        });
    }

    // ## Records.
    let mut line_starts = None;
    // (The file's functions whose parameters rules' uses are, by their names:
    // the parameter's index, the function's number of parameters, and the
    // rule's index; see `QueryRule::forward_parameters`.)
    let mut forwarders: HashMap<String, Vec<(usize, usize, usize)>> = HashMap::new();
    // (The values of uses filling each slot, for the rules whose uses' values
    // must be theirs, which come after the others; see
    // `QueryRule::flows_from`.)
    let mut origins: HashMap<BindingSlotKind, Vec<tree_sitter::Node>> = HashMap::new();
    let mut flows: HashMap<BindingSlotKind, js_values::ValueFlow> = HashMap::new();
    let mut order: Vec<usize> = (0..mapping.rules.len()).collect();
    order.sort_by_key(|&i| mapping.rules[i].flows_from.is_some());
    for rule_index in order {
        let rule = &mapping.rules[rule_index];
        // (A claim's `@scope` is its `@id`, if it has none.)
        let scope_capture = capture_index(&rule.query, "scope");
        let id_capture = match rule.role {
            Role::Claim => capture_index(&rule.query, "id").or(scope_capture),
            _ => capture_index(&rule.query, "id"),
        };
        let Some(id_capture) = id_capture else {
            return Err(format!(
                "{}: a rule needs @id: {:?}",
                mapping.name, rule.syntax_kind
            ));
        };
        if rule.role == Role::Claim && scope_capture.is_none() {
            return Err(format!("{}: a claim needs @scope", mapping.name));
        }
        let element_capture = capture_index(&rule.query, "element");
        let value_capture = match rule.flows_from {
            Some(slot) => {
                let Some(index) = capture_index(&rule.query, "value") else {
                    return Err(format!(
                        "{}: a rule flowing from others needs @value: {:?}",
                        mapping.name, rule.syntax_kind
                    ));
                };
                if !flows.contains_key(&slot) {
                    let of_slot = origins.get(&slot).map(Vec::as_slice).unwrap_or_default();
                    flows.insert(slot, js_values::ValueFlow::new(root, source, of_slot));
                }
                Some((index, &flows[&slot]))
            }
            None => None,
        };
        let nesting_capture = rule
            .nesting
            .as_deref()
            .and_then(|name| capture_index(&rule.query, name));
        let mut cursor = tree_sitter::QueryCursor::new();
        let mut matches = cursor.matches(&rule.query, root, source.as_bytes());
        while let Some(m) = matches.next() {
            let Some(id) = m.captures().iter().find(|c| c.index == id_capture) else {
                continue;
            };
            let id = id.node;
            if let Some((index, flow)) = value_capture
                && !m
                    .captures()
                    .iter()
                    .find(|c| c.index == index)
                    .is_some_and(|value| flow.carries(value.node))
            {
                continue;
            }
            if let Some(slot) = rule.slot
                && mapping.grammar == "typescript"
            {
                // (The innermost call around it, ex: `URL.createObjectURL(blob)`,
                // around `createObjectURL`.)
                let mut value = id;
                let mut current = Some(id);
                while let Some(node) = current {
                    if matches!(node.kind(), "call_expression" | "new_expression") {
                        value = node;
                        break;
                    }
                    current = node.parent();
                }
                origins.entry(slot).or_default().push(value);
            }
            if rule.forward_parameters
                && let Some((function, index, count)) = forwarded_parameter(id, source)
            {
                let entry = forwarders.entry(function).or_default();
                if !entry.contains(&(index, count, rule_index)) {
                    entry.push((index, count, rule_index));
                }
                continue;
            }
            let enclosing: Vec<&ScopeInstance> = scopes
                .iter()
                .filter(|s| {
                    s.start_byte <= id.start_byte()
                        && id.end_byte() <= s.end_byte
                        && s.name_node != id.id()
                })
                .collect();
            let mut captures: Vec<(String, String)> = m
                .captures()
                .iter()
                .map(|c| {
                    (
                        rule.query.capture_names()[c.index as usize].to_string(),
                        node_text(&c.node, source).to_string(),
                    )
                })
                .collect();
            // (The event listener it's in, if any: its event's name and its
            // target, as `listener` and `listener_target`, or empty.)
            if rule.listener {
                let (event, target) = js_values::listener_of(id, source).unwrap_or_default();
                captures.push(("listener".to_string(), event.to_string()));
                captures.push(("listener_target".to_string(), target.to_string()));
            }
            // (The id of the element its `@element` capture is, if any, as
            // `element_id` (see `js_values::element_id_of`), or none.)
            if rule.element_id {
                let element = element_capture
                    .and_then(|index| m.captures().iter().find(|c| c.index == index))
                    .and_then(|c| js_values::element_id_of(c.node, root, source));
                let Some(element) = element else {
                    continue;
                };
                captures.push(("element_id".to_string(), element));
            }
            let context = enclosing
                .last()
                .map(|s| (s.pretty.clone(), s.sym.clone()))
                .unwrap_or_default();
            // The rule's hits (their locations, texts, and template
            // variables): the node, or, with a regex, its matches in the
            // node (with their groups too).
            type Hit = (Location, String, Vec<(String, String)>);
            let mut hits: Vec<Hit> = vec![];
            match &rule.regex {
                None => hits.push((location(&id), node_text(&id, source).to_string(), captures)),
                Some(regex) => {
                    let node_start = id.start_byte();
                    let line_starts = line_starts.get_or_insert_with(|| line_starts_of(source));
                    let has_id_group = regex.capture_names().flatten().any(|name| name == "id");
                    for regex_match in regex.captures_iter(node_text(&id, source)) {
                        // (Matches without the `id` group, if the regex has
                        // one, are what the rule leaves out, ex: definitions,
                        // for uses.)
                        let at = match regex_match.name("id") {
                            Some(at) => at,
                            None if has_id_group => continue,
                            None => regex_match.get(0).unwrap(),
                        };
                        let mut captures = captures.clone();
                        for name in regex.capture_names().flatten() {
                            if let Some(group) = regex_match.name(name) {
                                captures.push((name.to_string(), group.as_str().to_string()));
                            }
                        }
                        let loc = byte_location(
                            source,
                            line_starts,
                            node_start + at.start()..node_start + at.end(),
                        );
                        hits.push((loc, at.as_str().to_string(), captures));
                    }
                }
            }
            for (loc, text, captures) in hits {
                let globals = template_globals(&enclosing, &captures);
                let syntax_kind = rule.syntax_kind(&globals)?;
                if let Some((resolve, prefix)) = &rule.resolve {
                    analysis.unresolved.push(UnresolvedUse {
                        resolve: *resolve,
                        prefix: prefix.clone(),
                        text,
                        loc,
                        syntax_kind,
                        kind: rule.kind,
                        slot: rule.slot,
                        context: context.clone(),
                        grammar: mapping.grammar.clone(),
                        templates: (*resolve == Resolve::Constant)
                            .then(|| (rule.sym.clone(), rule.pretty.clone(), globals)),
                    });
                    continue;
                }
                let sym = rule.sym.render(&globals).map_err(|e| e.to_string())?;
                let pretty = rule.pretty.render(&globals).map_err(|e| e.to_string())?;
                if rule.role == Role::Claim {
                    let scope = scope_capture
                        .and_then(|index| m.captures().iter().find(|c| c.index == index));
                    if let Some(scope) = scope
                        && !sym.is_empty()
                    {
                        // (Its context from another analysis's use at a
                        // capture, if it says; see `merge_records`.)
                        let from = rule.context_from.as_ref().and_then(|from| {
                            let index = capture_index(&rule.query, &from.capture)?;
                            let node = m.captures().iter().find(|c| c.index == index)?.node;
                            let (start, end) = (node.start_position(), node.end_position());
                            (start.row == end.row).then(|| {
                                (
                                    (start.row as u32 + 1, start.column as u32, end.column as u32),
                                    from.sym.clone(),
                                )
                            })
                        });
                        if rule.context_from.is_none() || from.is_some() {
                            for (start, end) in claim_regions(scope.node, rule.claim_region, source)
                            {
                                analysis.records.push(Record::Claim(Claim {
                                    start: (start.row as u32 + 1, start.column as u32),
                                    end: (end.row as u32 + 1, end.column as u32),
                                    context: pretty.clone(),
                                    contextsym: sym.clone(),
                                    from: from.clone(),
                                    also: vec![],
                                }));
                            }
                        }
                    }
                    continue;
                }
                if rule.role == Role::Constant {
                    analysis.constants.push(Constant {
                        grammar: mapping.grammar.clone(),
                        name: sym,
                        value: pretty,
                    });
                    continue;
                }
                // (From the definition's line, since the nesting node can
                // start with a line break, ex: a Fluent attribute's.)
                let nesting_range = nesting_capture
                    .filter(|_| rule.regex.is_none())
                    .and_then(|index| m.captures().iter().find(|c| c.index == index))
                    .map(|c| {
                        let end = c.node.end_position();
                        SourceRange {
                            start_lineno: loc.lineno,
                            start_col: loc.col_start,
                            end_lineno: end.row as u32 + 1,
                            end_col: end.column as u32,
                        }
                    })
                    // (Only for definitions spanning lines.)
                    .filter(|range| range.end_lineno > range.start_lineno)
                    .unwrap_or_default();
                if let Some((kind, impl_kind)) = &rule.structured {
                    analysis.records.push(Record::Structured(
                        loc,
                        json!({
                            "loc": loc,
                            "structured": 1,
                            "pretty": pretty,
                            "sym": sym,
                            "kind": kind,
                            "implKind": impl_kind,
                            "bindingSlots": [],
                        }),
                    ));
                }
                rule_records(
                    &mut analysis.records,
                    rule.role,
                    loc,
                    &syntax_kind,
                    rule.kind,
                    pretty,
                    sym,
                    nesting_range,
                    context.clone(),
                    rule.slot,
                );
            }
        }
    }

    // ## Markup in the nodes the markup query captures (ex: JS template
    // strings), in the contexts of the scopes around them.
    if let Some(markup_query) = &mapping.markup_query
        && let Some(markup_capture) = capture_index(markup_query, "markup")
    {
        let mut cursor = tree_sitter::QueryCursor::new();
        let mut matches = cursor.matches(markup_query, root, source.as_bytes());
        while let Some(m) = matches.next() {
            for capture in m.captures().iter().filter(|c| c.index == markup_capture) {
                let node = capture.node;
                let outer = scopes
                    .iter()
                    .filter(|s| s.start_byte <= node.start_byte() && node.end_byte() <= s.end_byte)
                    .last()
                    .map(|s| (s.sym.clone(), s.pretty.clone()));
                markup::markup_records_in(mapping, source, node.byte_range(), outer, analysis)?;
            }
        }
    }

    // ## The file's calls of the functions forwarding rules' uses.
    if forwarders.is_empty() {
        return Ok(());
    }
    let mut calls = vec![];
    let mut cursor = root.walk();
    'walk: loop {
        let node = cursor.node();
        if node.kind() == "call_expression" {
            calls.push(node);
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                break 'walk;
            }
        }
    }
    // (Each call's function's name and arguments.)
    let calls: Vec<(String, Vec<tree_sitter::Node>)> = calls
        .into_iter()
        .filter_map(|call| {
            let name = call
                .child_by_field_name("function")
                .and_then(|f| called_name(f, source))?;
            let arguments = call.child_by_field_name("arguments")?;
            let mut arg_cursor = arguments.walk();
            let args = arguments
                .named_children(&mut arg_cursor)
                .filter(|arg| arg.kind() != "comment")
                .collect();
            Some((name, args))
        })
        .collect();
    // A function which passes a forwarding function its own parameter (or a
    // lambda's capture of it) forwards it too, ex: a test's
    // `RunSingleTest(..., const char* aTopic, ...)`, calling
    // `NotifyOfNetworkEvent(aTopic, aData)`, which calls the observer
    // service's `NotifyObservers(nullptr, aTopic, aData)`.  (Until no more
    // do: each round adds some, of the file's finitely many.)
    loop {
        let mut more = false;
        for (name, args) in &calls {
            let Some(uses) = forwarders.get(name).cloned() else {
                continue;
            };
            for (index, count, rule_index) in uses {
                if args.len() > count {
                    continue;
                }
                let Some(&arg) = args.get(index) else {
                    continue;
                };
                if let Some(forwarded) = forwarded_parameter(arg, source) {
                    let (function, index, count) = forwarded;
                    let entry = forwarders.entry(function).or_default();
                    if !entry.contains(&(index, count, rule_index)) {
                        entry.push((index, count, rule_index));
                        more = true;
                    }
                }
            }
        }
        if !more {
            break;
        }
    }
    for (name, args) in &calls {
        let Some(uses) = forwarders.get(name) else {
            continue;
        };
        for &(index, count, rule_index) in uses {
            let rule = &mapping.rules[rule_index];
            if args.len() > count {
                continue;
            }
            let Some(arg) = args.get(index) else {
                continue;
            };
            // (A parameter the call passes on is its function's to forward;
            // see above.)
            if forwarded_parameter(*arg, source).is_some() {
                continue;
            }
            let enclosing: Vec<&ScopeInstance> = scopes
                .iter()
                .filter(|s| s.start_byte <= arg.start_byte() && arg.end_byte() <= s.end_byte)
                .collect();
            let context = enclosing
                .last()
                .map(|s| (s.pretty.clone(), s.sym.clone()))
                .unwrap_or_default();
            let literal = match arg.kind() {
                "string_literal" => Some(*arg),
                "user_defined_literal" => {
                    let mut c = arg.walk();
                    arg.named_children(&mut c)
                        .find(|n| n.kind() == "string_literal")
                }
                _ => None,
            };
            if let Some(literal) = literal {
                let mut c = literal.walk();
                let contents: Vec<tree_sitter::Node> = literal
                    .named_children(&mut c)
                    .filter(|n| n.kind() == "string_content")
                    .collect();
                let [content] = contents[..] else {
                    continue;
                };
                let text = node_text(&content, source).to_string();
                let captures = vec![
                    ("id".to_string(), text.clone()),
                    ("value".to_string(), text),
                ];
                let globals = template_globals(&enclosing, &captures);
                let sym = rule.sym.render(&globals).map_err(|e| e.to_string())?;
                let pretty = rule.pretty.render(&globals).map_err(|e| e.to_string())?;
                rule_records(
                    &mut analysis.records,
                    rule.role,
                    location(&content),
                    &rule.syntax_kind(&globals)?,
                    rule.kind,
                    pretty,
                    sym,
                    SourceRange::default(),
                    context,
                    rule.slot,
                );
            } else if matches!(arg.kind(), "identifier" | "qualified_identifier")
                && let Some((resolve @ Resolve::Constant, prefix)) = &rule.resolve
            {
                let globals = template_globals(&enclosing, &[]);
                analysis.unresolved.push(UnresolvedUse {
                    resolve: *resolve,
                    prefix: prefix.clone(),
                    text: node_text(arg, source).to_string(),
                    loc: location(arg),
                    syntax_kind: rule.syntax_kind(&globals)?,
                    kind: rule.kind,
                    slot: rule.slot,
                    context,
                    grammar: mapping.grammar.clone(),
                    templates: Some((rule.sym.clone(), rule.pretty.clone(), globals)),
                });
            }
        }
    }
    Ok(())
}

/// The last component of a C++ name (ex: "NotifyObservers" for
/// "nsAndroidNetworkLinkService::NotifyObservers").
fn last_name_component(name: &str) -> String {
    name.rsplit("::").next().unwrap_or(name).trim().to_string()
}

/// The name a C++ call's function node calls, by its last component: an
/// identifier's, a member's (`self->NotifyObservers`), or a qualified name's.
fn called_name(function: tree_sitter::Node, source: &str) -> Option<String> {
    match function.kind() {
        "identifier" | "qualified_identifier" => {
            Some(last_name_component(node_text(&function, source)))
        }
        "field_expression" => function
            .child_by_field_name("field")
            .map(|field| node_text(&field, source).to_string()),
        _ => None,
    }
}

/// The C++ declarator's name inside `node` (a parameter's or a function's):
/// through pointer, reference and array declarators, to the identifier (or
/// the function declarator, if `function`).
fn inner_declarator(mut node: tree_sitter::Node, function: bool) -> Option<tree_sitter::Node> {
    loop {
        match node.kind() {
            "function_declarator" if function => return Some(node),
            "identifier" if !function => return Some(node),
            "pointer_declarator"
            | "reference_declarator"
            | "array_declarator"
            | "parenthesized_declarator"
            | "attributed_declarator" => {
                node = match node.child_by_field_name("declarator") {
                    Some(inner) => inner,
                    None => {
                        let mut cursor = node.walk();
                        let inner = node.named_children(&mut cursor).last()?;
                        inner
                    }
                };
            }
            _ => return None,
        }
    }
}

/// The names of a C++ parameter list's parameters (`None` for an unnamed
/// one), in order.
fn parameter_names(parameters: tree_sitter::Node, source: &str) -> Vec<Option<String>> {
    let mut cursor = parameters.walk();
    parameters
        .named_children(&mut cursor)
        .filter(|param| param.kind().ends_with("parameter_declaration"))
        .map(|param| {
            param
                .child_by_field_name("declarator")
                .and_then(|d| inner_declarator(d, false))
                .map(|ident| node_text(&ident, source).to_string())
        })
        .collect()
}

/// The name in the scope around a C++ lambda of `name`, which its body uses:
/// the same name, if it captures it (by name, `[aTopic]` or `[&aTopic]`, or
/// by default, `[=]` or `[&]`), or an initializer's variable (ex: `aTopic`,
/// for `topic` in `[topic = aTopic]`, `[topic(aTopic)]` or `[topic{aTopic}]`);
/// or None if it's the lambda's own parameter, or it doesn't capture it, or
/// it captures something else as it (ex: `[topic = GetTopic()]`).
fn captured_name(lambda: tree_sitter::Node, name: &str, source: &str) -> Option<String> {
    if let Some(parameters) = lambda
        .child_by_field_name("declarator")
        .and_then(|d| d.child_by_field_name("parameters"))
        && parameter_names(parameters, source)
            .iter()
            .any(|p| p.as_deref() == Some(name))
    {
        return None;
    }
    let captures = lambda.child_by_field_name("captures")?;
    let mut cursor = captures.walk();
    let mut by_default = false;
    for capture in captures.named_children(&mut cursor) {
        match capture.kind() {
            "identifier" if node_text(&capture, source) == name => return Some(name.to_string()),
            "lambda_capture_initializer"
                if capture
                    .child_by_field_name("left")
                    .is_some_and(|left| node_text(&left, source) == name) =>
            {
                let mut right = capture.child_by_field_name("right")?;
                if matches!(right.kind(), "argument_list" | "initializer_list") {
                    let mut c = right.walk();
                    let values: Vec<tree_sitter::Node> = right.named_children(&mut c).collect();
                    let [value] = values[..] else {
                        return None;
                    };
                    right = value;
                }
                return (right.kind() == "identifier")
                    .then(|| node_text(&right, source).to_string());
            }
            "lambda_default_capture" => by_default = true,
            _ => {}
        }
    }
    by_default.then(|| name.to_string())
}

/// If `node` (an identifier) is a parameter of the C++ function definition
/// it's in, or, in a lambda in it, which the lambda captures (see
/// `captured_name`): the function's name (its last component), the
/// parameter's index, and the function's number of parameters (see
/// `QueryRule::forward_parameters`).
fn forwarded_parameter(node: tree_sitter::Node, source: &str) -> Option<(String, usize, usize)> {
    if node.kind() != "identifier" {
        return None;
    }
    let mut name = node_text(&node, source).to_string();
    let mut parent = node.parent();
    while let Some(p) = parent {
        match p.kind() {
            "lambda_expression" => {
                name = captured_name(p, &name, source)?;
                parent = p.parent();
            }
            "function_definition" => {
                let declarator = inner_declarator(p.child_by_field_name("declarator")?, true)?;
                let function = last_name_component(node_text(
                    &declarator.child_by_field_name("declarator")?,
                    source,
                ));
                let params = parameter_names(declarator.child_by_field_name("parameters")?, source);
                let index = params
                    .iter()
                    .position(|p| p.as_deref() == Some(name.as_str()))?;
                return Some((function, index, params.len()));
            }
            _ => parent = p.parent(),
        }
    }
    None
}

/// The records of a mapping's data rules, for the file at `path`.
/// A file's data rules' records, with the keys of the entries they're at
/// (from the document's root) and whether they're at the keys (rather than the
/// values), and its scopes, for their contexts (see `assign_data_contexts`).
#[derive(Default)]
struct DataRecords {
    records: Vec<(Record, Vec<String>, bool)>,
    scopes: Vec<DataScope>,
    /// The definitions which use their scopes (see `DataRule::uses_scope`):
    /// their keys, location, symbol, and pretty name.
    scope_users: Vec<(Vec<String>, Location, String, String)>,
    /// The file scope's symbol and pretty name, and whether the file defines
    /// it.
    file_scope: Option<(String, String, bool)>,
}

/// An entry which is a scope (see `DataRule::scope`).
struct DataScope {
    keys: Vec<String>,
    sym: String,
    pretty: String,
    loc: Location,
    /// The symbols it uses (see `DataRule::inherits`), and their pretty names.
    inherits: Vec<(String, String)>,
}

/// The records of a file's data rules (see `data_records`), with their
/// contexts: target records' contexts are their innermost scope's (see
/// `DataRule::scope`), or else the file scope's, with `ctxtra`, the keys from
/// that scope's entry to their own (but for records at keys, their own key),
/// and the scopes' uses of the symbols they inherit (with themselves as the
/// context), and the uses of their scopes by the definitions which use them.
fn assign_data_contexts(data_records: DataRecords, records: &mut Vec<Record>) {
    let DataRecords {
        records: data,
        scopes,
        scope_users,
        file_scope,
    } = data_records;
    // The innermost scope of an entry at `keys`.  (A scope's own entry isn't
    // in it.)
    let scope_of = |keys: &[String]| {
        scopes
            .iter()
            .filter(|scope| scope.keys.len() < keys.len() && keys.starts_with(&scope.keys))
            .max_by_key(|scope| scope.keys.len())
    };
    if let Some((sym, pretty, true)) = &file_scope {
        records.push(target_record(
            Location {
                lineno: 1,
                col_start: 0,
                col_end: 0,
            },
            AnalysisKind::Def,
            pretty.clone(),
            sym.clone(),
            String::new(),
            String::new(),
        ));
    }
    for (mut record, keys, at_key) in data {
        if let Record::Target(target) = &mut record
            && target.data.context.is_empty()
        {
            let context = match (scope_of(&keys), &file_scope) {
                (Some(scope), _) => {
                    Some((scope.pretty.clone(), scope.sym.clone(), scope.keys.len()))
                }
                (None, Some((sym, pretty, _))) => Some((pretty.clone(), sym.clone(), 0)),
                (None, None) => None,
            };
            if let Some((pretty, sym, depth)) = context {
                target.data.context = pretty;
                target.data.contextsym = sym;
                let end = keys.len() - at_key as usize;
                target.data.ctxtra = keys[depth.min(end)..end].to_vec();
            }
        }
        records.push(record);
    }
    for scope in &scopes {
        for (sym, pretty) in &scope.inherits {
            records.push(target_record(
                scope.loc,
                AnalysisKind::Use,
                pretty.clone(),
                sym.clone(),
                scope.pretty.clone(),
                scope.sym.clone(),
            ));
        }
    }
    for (keys, loc, sym, pretty) in &scope_users {
        if let Some(scope) = scope_of(keys) {
            records.push(target_record(
                *loc,
                AnalysisKind::Use,
                scope.pretty.clone(),
                scope.sym.clone(),
                pretty.clone(),
                sym.clone(),
            ));
        }
    }
}

fn data_records(
    mapping: &CompiledMapping,
    data: &Data,
    path: &str,
    source: &str,
    out: &mut DataRecords,
) -> Result<(), String> {
    let render = |template: &liquid::Template, globals: &liquid::Object| {
        template.render(globals).map_err(|e| e.to_string())
    };
    let (dir_path, _) = path.rsplit_once('/').unwrap_or(("", path));
    let dir = dir_path.rsplit('/').next().unwrap_or_default();
    if let Some((sym, pretty, define)) = &mapping.file_scope {
        let globals = liquid::object!({
            "path": path,
            "dir_path": dir_path,
            "dir": dir,
        });
        match &mut out.file_scope {
            None => {
                out.file_scope = Some((render(sym, &globals)?, render(pretty, &globals)?, *define))
            }
            Some((_, _, defined)) => *defined |= *define,
        }
    }
    for rule in &mapping.data {
        let mut matches = vec![];
        match_data_path(data, &rule.path, &mut vec![], &mut matches);
        for DataMatch { keys, entry } in matches {
            let key = entry
                .key
                .as_ref()
                .map(|key| key.value.clone())
                .unwrap_or_default();
            if rule.except_keys.contains(&key) {
                continue;
            }
            let subject = match rule.at {
                DataSubject::Key => entry.key.as_ref(),
                DataSubject::Value => match &entry.value {
                    Data::Scalar(scalar) => Some(scalar),
                    _ => None,
                },
            };
            let Some(subject) = subject else {
                continue;
            };
            if rule.except_values.contains(&subject.value) {
                continue;
            }
            let mut globals = liquid::object!({
                "value": subject.value,
                "text": node_text(&subject.node, source),
                "key": key,
                "keys": keys,
                "path": path,
                "dir_path": dir_path,
                "dir": dir,
            });
            let items: Vec<Option<String>> = match &rule.each {
                Some(each) => render(each, &globals)?
                    .split_whitespace()
                    .map(|item| Some(item.to_string()))
                    .collect(),
                None => vec![None],
            };
            let loc = location(&subject.node);
            // (Through the last line of the value, so that the line after it
            // ends the sticky header.)
            let nesting_range = match entry.value_node {
                Some(value) if rule.nesting && last_line(&value) > loc.lineno => SourceRange {
                    start_lineno: loc.lineno,
                    start_col: loc.col_start,
                    end_lineno: last_line(&value) + 1,
                    end_col: 0,
                },
                _ => SourceRange::default(),
            };
            for item in items {
                if let Some(item) = item {
                    globals.insert("item".into(), liquid::model::Value::scalar(item));
                }
                let sym = render(&rule.sym, &globals)?;
                let pretty = render(&rule.pretty, &globals)?;
                if let Some(structured) = &rule.structured {
                    let mut slots = vec![];
                    for binding in &structured.bindings {
                        let mut slot = json!({
                            "slotKind": binding.slot_kind,
                            "slotLang": binding.slot_lang,
                            "ownerLang": binding.owner_lang,
                        });
                        let (field, template) = match (&binding.sym, &binding.pretty) {
                            (Some(sym), _) => ("sym", sym),
                            (None, Some(pretty)) => ("pretty", pretty),
                            (None, None) => continue,
                        };
                        let value = render(template, &globals)?;
                        if value.is_empty() {
                            continue;
                        }
                        slot[field] = json!(value);
                        if let Some(impl_kind) = binding.impl_kind {
                            slot["implKind"] = json!(impl_kind);
                        }
                        slots.push(slot);
                    }
                    out.records.push((
                        Record::Structured(
                            loc,
                            json!({
                                "loc": loc,
                                "structured": 1,
                                "pretty": pretty,
                                "sym": sym,
                                "kind": structured.kind,
                                "implKind": structured.impl_kind,
                                "bindingSlots": slots,
                            }),
                        ),
                        keys.clone(),
                        rule.at == DataSubject::Key,
                    ));
                }
                if rule.scope {
                    let mut inherits = vec![];
                    for (when, inherit_sym, inherit_pretty) in &rule.inherits {
                        let mut found = vec![];
                        match_data_path(data, when, &mut vec![], &mut found);
                        if !found.is_empty() {
                            inherits.push((
                                render(inherit_sym, &globals)?,
                                render(inherit_pretty, &globals)?,
                            ));
                        }
                    }
                    out.scopes.push(DataScope {
                        keys: keys.clone(),
                        sym: sym.clone(),
                        pretty: pretty.clone(),
                        loc,
                        inherits,
                    });
                }
                if rule.uses_scope {
                    out.scope_users
                        .push((keys.clone(), loc, sym.clone(), pretty.clone()));
                }
                let mut rule_out = vec![];
                rule_records(
                    &mut rule_out,
                    rule.role,
                    loc,
                    &rule.syntax_kind,
                    rule.kind,
                    pretty,
                    sym,
                    nesting_range.clone(),
                    (String::new(), String::new()),
                    None,
                );
                out.records.extend(
                    rule_out
                        .into_iter()
                        .map(|record| (record, keys.clone(), rule.at == DataSubject::Key)),
                );
            }
        }
    }
    Ok(())
}

/// The analysis lines of a file which already has analysis (ex: a C++ file's
/// from the clang plugin), with `records` added: the existing lines stay as
/// they are, and the records which aren't already there are added (but for
/// the file's definition, if the analysis has one).  Added targets without
/// contexts get the context of the existing target on their line which
/// starts nearest before them, or else first after them (ex: a C++ function's
/// call of `Preferences::GetBool`, for the use of the pref it names).
/// Write a file's analysis records to ANALYSIS_ROOT/<path>, or add them to
/// the analysis there (see `merge_records`).
pub fn write_records(analysis_root: &std::path::Path, path: &str, records: Vec<Record>) {
    write_records_to(analysis_root, analysis_root, path, records)
}

/// `write_records`, but merging `records` with `analysis_root`'s analysis of
/// the file, if any, into `out_root`'s (ex: a try push's analysis, which only
/// the files with records to add are copied from; see build-try-delta's
/// `cite_specs`).
pub fn write_records_to(
    analysis_root: &std::path::Path,
    out_root: &std::path::Path,
    path: &str,
    records: Vec<Record>,
) {
    use std::io::Write;
    let out_path = out_root.join(path);
    let lines = match std::fs::read_to_string(analysis_root.join(path)) {
        Ok(existing) => merge_records(&existing, records),
        Err(_) => merge_records("", records),
    };
    if let Some(dir) = out_path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let mut out = std::io::BufWriter::new(std::fs::File::create(&out_path).unwrap());
    for line in &lines {
        writeln!(out, "{}", line).unwrap();
    }
}

pub fn merge_records(existing: &str, mut records: Vec<Record>) -> Vec<String> {
    // (The claims of ranges for contexts, which the existing target records
    // and the new ones in them have, the innermost's; see `Role::Claim`.  A
    // claim whose context is another analysis's use gets the use's symbol and
    // pretty name, and without one, isn't; see `QueryRule::context_from`.)
    // (By line, since a file can have many claims to resolve, ex: every
    // `case` of its `switch`es.)
    let mut uses: HashMap<u32, Vec<(Location, String, String)>> = HashMap::new();
    if records
        .iter()
        .any(|record| matches!(record, Record::Claim(Claim { from: Some(_), .. })))
    {
        for (loc, sym, pretty) in existing
            .lines()
            .filter(|line| line.contains("\"target\"") && line.contains("\"use\""))
            .filter_map(|line| {
                let value: serde_json::Value = serde_json::from_str(line).ok()?;
                Some((
                    parse_location(value["loc"].as_str()?),
                    value["sym"].as_str()?.to_string(),
                    value["pretty"].as_str().unwrap_or_default().to_string(),
                ))
            })
        {
            uses.entry(loc.lineno).or_default().push((loc, sym, pretty));
        }
    }
    let claims: Vec<Claim> = records
        .iter()
        .filter_map(|record| match record {
            Record::Claim(claim) => match &claim.from {
                None => Some(claim.clone()),
                Some(((lineno, col_start, col_end), sym)) => {
                    let sym = regex::Regex::new(sym).ok()?;
                    let (_, contextsym, context) =
                        uses.get(lineno)?.iter().find(|(loc, use_sym, _)| {
                            *col_start <= loc.col_start
                                && loc.col_end <= *col_end
                                && sym.is_match(use_sym)
                        })?;
                    Some(Claim {
                        context: context.clone(),
                        contextsym: contextsym.clone(),
                        ..claim.clone()
                    })
                }
            },
            _ => None,
        })
        .collect();
    // (Claims of the same range are one, with their contexts in their
    // order, ex: a fallthrough's `case`s'; see `ClaimRegion::Case`.)
    let mut merged: Vec<Claim> = vec![];
    for claim in claims {
        match merged
            .iter_mut()
            .find(|other| (other.start, other.end) == (claim.start, claim.end))
        {
            Some(other) => {
                if other.contextsym != claim.contextsym && !other.also.contains(&claim.contextsym) {
                    other.also.push(claim.contextsym);
                }
            }
            None => merged.push(claim),
        }
    }
    let claims = merged;
    let claim_of = |loc: &Location| {
        claims
            .iter()
            .filter(|claim| claim.contains(loc))
            .min_by_key(|claim| claim.size())
    };
    let mut lines: Vec<String> = existing
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            if claims.is_empty() || !line.contains("\"target\"") {
                return line.to_string();
            }
            let Ok(mut value) = serde_json::from_str::<serde_json::Value>(line) else {
                return line.to_string();
            };
            let claim = value["loc"]
                .as_str()
                .map(parse_location)
                .filter(|loc| !loc.is_file_target())
                .and_then(|loc| claim_of(&loc));
            // (But not the claimed symbols' own records.  A claim with
            // several contexts gives the others as `alsocontextsyms`; see
            // `AnalysisTarget::also_contextsyms`.)
            match claim {
                Some(claim)
                    if value.get("target").is_some()
                        && value["sym"].as_str().is_some_and(|sym| {
                            sym != claim.contextsym && !claim.also.iter().any(|also| also == sym)
                        }) =>
                {
                    value["context"] = json!(claim.context);
                    value["contextsym"] = json!(claim.contextsym);
                    if !claim.also.is_empty() {
                        value["alsocontextsyms"] = json!(claim.also);
                    }
                    serde_json::to_string(&value).unwrap_or_else(|_| line.to_string())
                }
                _ => line.to_string(),
            }
        })
        .collect();
    let mut seen: std::collections::HashSet<String> = lines.iter().cloned().collect();
    let mut has_file_def = false;
    let mut contexts: std::collections::HashMap<u32, Vec<(u32, String, String)>> =
        Default::default();
    // (The file's definitions' symbols by their pretty names, for contexts
    // with no symbols, ex: js-analyze's, whose context "DeleteProfileCard.init"
    // is the definition with that pretty name's, "DeleteProfileCard#init", or
    // the innermost one's its name starts with, ex:
    // "ProfileAvatarSelector.handleFileUpload.blobURL", in an assignment's
    // value, `this.blobURL = ...`; none for a name two definitions have.)
    let mut defs: std::collections::HashMap<String, Option<String>> = Default::default();
    // (And for records with no contexts on their lines, the definitions with
    // nesting ranges, by their lines: the innermost one around a record's
    // line is its context, ex: a method's, for a line in it whose records
    // have no contexts, as `previewImg.src = blobURL`'s, of an object of a
    // DOM type, or a lit template's attribute's.)
    let mut nests: Vec<(u32, u32, (u32, u32))> = vec![];
    let mut def_targets: std::collections::HashMap<(u32, u32), Vec<(String, String)>> =
        Default::default();
    for line in &lines {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        // (Functions' and members', not namespaces', types' or macros'.)
        let not_function = |kind: &str| {
            matches!(
                kind,
                "namespace" | "type" | "class" | "struct" | "union" | "enum" | "module" | "macro"
            )
        };
        if value.get("source").is_some()
            && let (Some(loc), Some(range)) =
                (value["loc"].as_str(), value["nestingRange"].as_str())
            && value["syntax"].as_str().is_some_and(|syntax| {
                syntax.split(',').any(|kind| kind == "def") && !syntax.split(',').any(not_function)
            })
        {
            let loc = parse_location(loc);
            let lines_of = range.split_once('-').and_then(|(start, end)| {
                let start = start.split_once(':')?.0.parse::<u32>().ok()?;
                let end = end.split_once(':')?.0.parse::<u32>().ok()?;
                Some((start, end))
            });
            if let Some((start, end)) = lines_of {
                nests.push((start, end, (loc.lineno, loc.col_start)));
            }
        }
        let (Some(_), Some(loc)) = (value.get("target"), value["loc"].as_str()) else {
            continue;
        };
        let loc = parse_location(loc);
        if value["kind"] == "def"
            && let (Some(pretty), Some(sym)) = (value["pretty"].as_str(), value["sym"].as_str())
            && !sym.is_empty()
        {
            def_targets
                .entry((loc.lineno, loc.col_start))
                .or_default()
                .push((pretty.to_string(), sym.to_string()));
        }
        if loc.is_file_target()
            && value["sym"]
                .as_str()
                .is_some_and(|s| s.starts_with("FILE_"))
        {
            has_file_def = true;
        }
        if value["kind"] == "def"
            && let (Some(pretty), Some(sym)) = (value["pretty"].as_str(), value["sym"].as_str())
            && !sym.is_empty()
        {
            defs.entry(pretty.to_string())
                .and_modify(|only| {
                    if only.as_deref() != Some(sym) {
                        *only = None;
                    }
                })
                .or_insert_with(|| Some(sym.to_string()));
        }
        let context = value["context"].as_str().unwrap_or_default();
        if !context.is_empty() {
            contexts.entry(loc.lineno).or_default().push((
                loc.col_start,
                context.to_string(),
                value["contextsym"].as_str().unwrap_or_default().to_string(),
            ));
        }
    }
    // (A context with no symbol's, by the file's definitions' pretty names;
    // see `defs`.)
    let resolve_context = |context: &str| -> String {
        let mut name = context;
        loop {
            match defs.get(name) {
                Some(Some(sym)) => break sym.clone(),
                Some(None) => break String::new(),
                None => {}
            }
            match name.rsplit_once('.') {
                Some((outer, _)) => name = outer,
                None => break String::new(),
            }
        }
    };
    // The existing records with contexts but no context symbols (ex:
    // js-analyze's, whose context "gIdentityHandler.clearSiteData" is the
    // file's definition `gIdentityHandler#clearSiteData`) have their
    // definitions' symbols, so that their contexts call what they use.
    for line in lines.iter_mut() {
        if !line.contains("\"context\"") || !line.contains("\"target\"") {
            continue;
        }
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let context = value["context"].as_str().unwrap_or_default();
        if context.is_empty()
            || value["contextsym"]
                .as_str()
                .is_some_and(|sym| !sym.is_empty())
        {
            continue;
        }
        let contextsym = resolve_context(context);
        if contextsym.is_empty() || value["sym"].as_str() == Some(contextsym.as_str()) {
            continue;
        }
        value["contextsym"] = json!(contextsym);
        if let Ok(json) = serde_json::to_string(&value) {
            *line = json;
        }
    }
    for record in &mut records {
        if let Record::Claim(_) = record {
            continue;
        }
        if let Record::Target(target) = record {
            if target.loc.is_file_target() && has_file_def {
                continue;
            }
            if let Some(claim) = claim_of(&target.loc)
                && target.data.sym != claim.contextsym
                && !claim.also.contains(&target.data.sym)
            {
                target.data.context = claim.context.clone();
                target.data.contextsym = claim.contextsym.clone();
                target.data.also_contextsyms = claim.also.clone();
            }
            if target.data.context.is_empty()
                && let Some(candidates) = contexts.get(&target.loc.lineno)
            {
                let col = target.loc.col_start;
                let nearest = candidates
                    .iter()
                    .filter(|c| c.0 <= col)
                    .max_by_key(|c| c.0)
                    .or_else(|| candidates.iter().min_by_key(|c| c.0));
                if let Some((_, context, contextsym)) = nearest {
                    target.data.context = context.clone();
                    target.data.contextsym = match contextsym.is_empty() {
                        true => resolve_context(context),
                        false => contextsym.clone(),
                    };
                    // (Not its own symbol, ex: a UI element's `case`, on a
                    // line its handler claims; see `Role::Claim`.)
                    if target.data.contextsym == target.data.sym {
                        target.data.context.clear();
                        target.data.contextsym.clear();
                    }
                }
            }
            if target.data.context.is_empty()
                && !target.loc.is_file_target()
                && let Some((_, _, at)) = nests
                    .iter()
                    .filter(|(start, end, _)| *start <= target.loc.lineno && target.loc.lineno <= *end)
                    .min_by_key(|(start, end, _)| end - start)
                // (Its definition's, or, of several at its place, a class's
                // member's, ex: js-analyze's `DeleteProfileCard#render`
                // rather than its `#render`.)
                && let Some((pretty, sym)) = def_targets.get(at).and_then(|targets| {
                    targets
                        .iter()
                        .find(|(_, sym)| sym.split_once('#').is_some_and(|(class, _)| !class.is_empty()))
                        .or_else(|| targets.first())
                })
            {
                target.data.context = pretty.clone();
                target.data.contextsym = sym.clone();
            }
        }
        let json = record.to_json();
        if seen.insert(json.clone()) {
            lines.push(json);
        }
    }
    lines
}

/// The trees of `source`: its tree, and, if `continue_after_errors` and error
/// recovery ended the tree before the end of the text (ex: tree-sitter-yaml's,
/// at some invalid quoted strings), the trees of the rest, each from the line
/// after the previous tree's end.
pub(crate) fn parse_all(
    parser: &mut tree_sitter::Parser,
    source: &str,
    continue_after_errors: bool,
) -> Option<Vec<tree_sitter::Tree>> {
    let point = |byte: usize| {
        let before = &source[..byte];
        let row = before.matches('\n').count();
        let column = byte - before.rfind('\n').map_or(0, |i| i + 1);
        tree_sitter::Point { row, column }
    };
    let mut trees = vec![parser.parse(source, None)?];
    if !continue_after_errors {
        return Some(trees);
    }
    loop {
        let end = trees.last()?.root_node().end_byte();
        let Some(start) = source[end..].find('\n').map(|i| end + i + 1) else {
            break;
        };
        if source[start..].trim().is_empty() {
            break;
        }
        let range = tree_sitter::Range {
            start_byte: start,
            end_byte: source.len(),
            start_point: point(start),
            end_point: point(source.len()),
        };
        parser.set_included_ranges(&[range]).ok()?;
        let tree = parser.parse(source, None);
        parser.set_included_ranges(&[]).ok()?;
        match tree {
            Some(tree) if tree.root_node().end_byte() > start => trees.push(tree),
            _ => break,
        }
    }
    Some(trees)
}

/// Analyze the file at `path` (with `source` contents) with the `mappings`
/// which apply to it: its file definition, and the definitions, uses, and
/// keys the mappings' rules find, but for uses which name things in any file
/// (see `analyze_resolving`).
pub fn analyze(
    mappings: &[&CompiledMapping],
    path: &str,
    source: &str,
) -> Result<Vec<Record>, String> {
    Ok(analyze_resolving(mappings, path, source)?.records)
}

/// `analyze`, with the file's constants and its uses which name things in any
/// file, for `Resolvables` once all of the files are analyzed.
pub fn analyze_resolving(
    mappings: &[&CompiledMapping],
    path: &str,
    source: &str,
) -> Result<Analysis, String> {
    analyze_resolving_with(mappings, path, source, &FileVars::default())
}

/// `analyze_resolving`, with what the rules' templates know of the file (see
/// `FileVars`).
pub fn analyze_resolving_with(
    mappings: &[&CompiledMapping],
    path: &str,
    source: &str,
    vars: &FileVars,
) -> Result<Analysis, String> {
    // (`document` is empty for a file in no one document.)
    let list = vec![
        ("path".to_string(), path.to_string()),
        (
            "document".to_string(),
            vars.document.clone().unwrap_or_default(),
        ),
    ];
    FILE_VARS.with(|v| *v.borrow_mut() = list);
    let result = analyze_file(mappings, path, source);
    FILE_VARS.with(|v| v.borrow_mut().clear());
    result
}

fn analyze_file(
    mappings: &[&CompiledMapping],
    path: &str,
    source: &str,
) -> Result<Analysis, String> {
    let mut analysis = Analysis {
        records: vec![file_def_record(path)],
        constants: vec![],
        unresolved: vec![],
    };
    let mut parser = tree_sitter::Parser::new();
    // (Mappings with the same grammar share its parse.)
    let mut grammars: Vec<&str> = vec![];
    for mapping in mappings {
        if !grammars.contains(&mapping.grammar.as_str()) {
            grammars.push(&mapping.grammar);
        }
    }
    for grammar in grammars {
        let grammar_mappings: Vec<&&CompiledMapping> =
            mappings.iter().filter(|m| m.grammar == grammar).collect();
        if grammar == "markup" {
            for mapping in grammar_mappings {
                markup::markup_records(mapping, source, &mut analysis)?;
                if let Some(kind) = &mapping.document_kind {
                    let loc = Location {
                        lineno: 1,
                        col_start: 0,
                        col_end: 0,
                    };
                    analysis.records.push(Record::Structured(
                        loc,
                        json!({
                            "loc": loc,
                            "structured": 1,
                            "pretty": path,
                            "sym": format!("FILE_{}", mangle_file(path)),
                            "kind": kind,
                            "implKind": kind,
                            "bindingSlots": [],
                        }),
                    ));
                }
            }
            continue;
        }
        let view = data_view_kind(grammar);
        let preprocessed = match view {
            Some(DataViewKind::Yaml) => preprocess_yaml(source),
            None => None,
        };
        let source = preprocessed.as_deref().unwrap_or(source);
        parser
            .set_language(&grammar_mappings[0].language)
            .map_err(|e| e.to_string())?;
        let trees = parse_all(&mut parser, source, view.is_some())
            .ok_or_else(|| format!("Couldn't parse {}", path))?;
        let roots: Vec<tree_sitter::Node> = trees.iter().map(|tree| tree.root_node()).collect();
        let data = match view {
            Some(DataViewKind::Yaml) => {
                let mut datas = roots.iter().map(|root| yaml_data(*root, source));
                let first = datas.next().unwrap_or(Data::Other);
                // (The rest of a document after errors is more of its map.)
                match first {
                    Data::Map(mut entries) => {
                        for more in datas {
                            if let Data::Map(more) = more {
                                entries.extend(more);
                            }
                        }
                        Data::Map(entries)
                    }
                    first => first,
                }
            }
            None => Data::Other,
        };
        // (Data scopes apply to the records of all of the grammar's mappings.)
        let mut file_data_records = DataRecords::default();
        for mapping in grammar_mappings {
            if !conditions_hold(&mapping.when, &data) {
                continue;
            }
            for root in &roots {
                query_records(mapping, *root, source, &mut analysis)?;
            }
            data_records(mapping, &data, path, source, &mut file_data_records)?;
        }
        assign_data_contexts(file_data_records, &mut analysis.records);
    }
    sort_records(&mut analysis.records);
    Ok(analysis)
}

/// The definition of the file at `path`.
pub fn file_def_record(path: &str) -> Record {
    target_record(
        Location {
            lineno: 1,
            col_start: 0,
            col_end: 0,
        },
        AnalysisKind::Def,
        path.to_string(),
        format!("FILE_{}", mangle_file(path)),
        String::new(),
        String::new(),
    )
}

/// Sort a file's records by their locations.
pub fn sort_records(records: &mut [Record]) {
    // (Stable, so a location's records stay in the order they're made: the
    // structured record, the source, and then the target.)
    records.sort_by_key(|record| {
        let loc = record.loc();
        (loc.lineno, loc.col_start)
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mapping(name: &str, toml: &str) -> CompiledMapping {
        CompiledMapping::new(name, &toml::from_str(toml).unwrap()).unwrap()
    }

    #[test]
    fn test_taskcluster_contexts() {
        let mappings = builtin_mappings().unwrap();
        let path = "taskcluster/kinds/searchfox/kind.yml";
        let applying: Vec<&CompiledMapping> =
            mappings.iter().filter(|m| m.applies_to(path)).collect();
        let source = "\
task-defaults:
    worker-type: b-linux
tasks:
    linux64-searchfox/debug:
        worker-type:
            by-platform:
                linux64.*: b-linux-large
        fetches:
            toolchain:
                - linux64-rust-analyzer
";
        let records = analyze(&applying, path, source).unwrap();
        let targets: Vec<String> = records
            .iter()
            .filter_map(|r| match r {
                Record::Target(t) if !t.data.sym.starts_with("FILE_") => Some(format!(
                    "{} {:?} {} in {} [{}]",
                    t.loc.lineno,
                    t.data.kind,
                    t.data.pretty,
                    t.data.contextsym,
                    t.data.ctxtra.join(" > ")
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            targets,
            vec![
                "1 Def searchfox in  []",
                "1 Def searchfox::task-defaults in TCKIND_searchfox []",
                "2 Use b-linux in TASKDEFAULTS_searchfox [worker-type]",
                "4 Def searchfox::linux64-searchfox/debug in TCKIND_searchfox [tasks]",
                "4 Use searchfox::task-defaults in TASK_searchfox/linux64-searchfox/debug []",
                "7 Use b-linux-large in TASK_searchfox/linux64-searchfox/debug [worker-type > by-platform > linux64.*]",
                "10 Use toolchain::linux64-rust-analyzer in TASK_searchfox/linux64-searchfox/debug [fetches > toolchain]",
            ],
            "{:#?}",
            targets
        );
        // (The task and the task-defaults are callable, for diagrams.)
        let structured: Vec<String> = records
            .iter()
            .filter_map(|r| match r {
                Record::Structured(_, value) => Some(format!("{} {}", value["sym"], value["kind"])),
                _ => None,
            })
            .collect();
        assert_eq!(
            structured,
            vec![
                r#""TASKDEFAULTS_searchfox" "task""#,
                r#""TASK_searchfox/linux64-searchfox/debug" "task""#,
            ]
        );
    }

    #[test]
    fn test_taskcluster_aliases() {
        let mappings = builtin_mappings().unwrap();
        let path = "taskcluster/kinds/toolchain/clang.yml";
        let applying: Vec<&CompiledMapping> =
            mappings.iter().filter(|m| m.applies_to(path)).collect();
        let source = "\
linux64-clang-19:
    run:
        toolchain-alias:
            by-project:
                toolchains: linux64-clang-toolchains
                default: linux64-clang
";
        let records = analyze(&applying, path, source).unwrap();
        let targets: Vec<String> = records
            .iter()
            .filter_map(|r| match r {
                Record::Target(t) if t.data.sym.starts_with("TASK_") => Some(format!(
                    "{} {:?} {} in {}",
                    t.loc.lineno, t.data.kind, t.data.pretty, t.data.contextsym
                )),
                _ => None,
            })
            .collect();
        // (The aliases use their task, for diagrams.)
        assert_eq!(
            targets,
            vec![
                "1 Def toolchain::linux64-clang-19 in TCKIND_toolchain",
                "5 Def toolchain::linux64-clang-toolchains in TASK_toolchain/linux64-clang-19",
                "5 Use toolchain::linux64-clang-19 in TASK_toolchain/linux64-clang-toolchains",
                "6 Def toolchain::linux64-clang in TASK_toolchain/linux64-clang-19",
                "6 Use toolchain::linux64-clang-19 in TASK_toolchain/linux64-clang",
            ],
            "{:#?}",
            targets
        );
    }

    #[test]
    fn test_fluent_mapping() {
        let mappings = builtin_mappings().unwrap();
        let fluent = mappings.iter().find(|m| m.applies_to("a/b.ftl")).unwrap();
        let source =
            "-brand = Firefox\nmsg = { -brand } { $n }\n    .title = { other.label } { $n }\n";
        let records = analyze(&[fluent], "a/b.ftl", source).unwrap();
        let targets: Vec<(String, String, String)> = records
            .iter()
            .filter_map(|r| match r {
                Record::Target(t) => Some((
                    format!("{:?}", t.data.kind),
                    t.data.sym.clone(),
                    t.data.contextsym.clone(),
                )),
                _ => None,
            })
            .collect();
        let target = |kind: &str, sym: &str, contextsym: &str| {
            (kind.to_string(), sym.to_string(), contextsym.to_string())
        };
        assert_eq!(
            targets,
            vec![
                target("Def", "FILE_a/b@2Eftl", ""),
                target("Def", "FTL_-brand", ""),
                target("Def", "FTL_msg", ""),
                target("Use", "FTL_-brand", "FTL_msg"),
                target("Use", "FTL_msg$n", "FTL_msg"),
                target("Def", "FTL_msg.title", "FTL_msg"),
                target("Use", "FTL_other", "FTL_msg.title"),
                target("Use", "FTL_other.label", "FTL_msg.title"),
                // (A variable in an attribute is its message's.)
                target("Use", "FTL_msg$n", "FTL_msg.title"),
            ]
        );
        // Multi-line definitions have nesting ranges for sticky headers, from
        // their names' lines.
        let nesting: Vec<String> = records
            .iter()
            .filter_map(|r| match r {
                Record::Source(s) if !s.data.nesting_range.is_empty() => {
                    Some(format!("{} {:?}", s.data.sym[0], s.data.nesting_range))
                }
                _ => None,
            })
            .collect();
        assert_eq!(nesting.len(), 1, "{:?}", nesting);
        assert!(nesting[0].starts_with("FTL_msg "), "{:?}", nesting);
    }

    /// The JSON of records, without the file's definition.
    fn json(records: &[Record]) -> Vec<String> {
        records.iter().skip(1).map(Record::to_json).collect()
    }

    #[test]
    fn test_data_paths() {
        let keys = mapping(
            "keys",
            r#"
grammar = "yaml"
paths = ["**/*.yaml"]
[[data]]
path = "**/*"
role = "key"
sym = "K_{{ text | at_escape }}"
pretty = "{{ text }}"
nesting = true
"#,
        );
        let source = "a:\n  b: 1\n  'c d':\n    - e: 2\n    - [f, {g: 3}]\nh: x\n";
        let records = analyze(&[&keys], "x.yaml", source).unwrap();
        assert_eq!(
            json(&records),
            [
                r#"{"loc":"00001:0-1","source":1,"syntax":"key","pretty":"a","sym":"K_a","nestingRange":"1:0-6:0"}"#,
                r#"{"loc":"00002:2-3","source":1,"syntax":"key","pretty":"b","sym":"K_b"}"#,
                r#"{"loc":"00003:2-7","source":1,"syntax":"key","pretty":"'c d'","sym":"K_@27c@20d@27","nestingRange":"3:2-6:0"}"#,
                r#"{"loc":"00004:6-7","source":1,"syntax":"key","pretty":"e","sym":"K_e"}"#,
                r#"{"loc":"00005:11-12","source":1,"syntax":"key","pretty":"g","sym":"K_g"}"#,
                r#"{"loc":"00006:0-1","source":1,"syntax":"key","pretty":"h","sym":"K_h"}"#,
            ]
        );

        // Values, structured records with binding slots (by pretty name, or by
        // symbol, unless their templates are empty), and Mozilla's
        // preprocessor substitutions (without which the first item's value
        // isn't valid).
        let prefs = mapping(
            "prefs",
            r#"
grammar = "yaml"
paths = ["**/*.yaml"]
[[data]]
path = "[]/name"
at = "value"
role = "def"
sym = "P_{{ value | at_escape }}"
pretty = "{{ value }}"
syntax_kind = "Pref"
[data.structured]
kind = "prefs"
impl_kind = "Test"
[[data.structured.bindings]]
slot_kind = "getter"
slot_lang = "cpp"
owner_lang = "prefs"
pretty = "ns::{{ value | snake_case }}"
[[data.structured.bindings]]
slot_kind = "getter"
slot_lang = "js"
owner_lang = "prefs"
impl_kind = "binding"
sym = "{% if value contains 'js' %}JS#{{ value | camel_case }}{% endif %}"
"#,
        );
        let source = "- name: a.b-c\n  value: @IS_NIGHTLY@\n- name: \"js.d_e\"\n";
        let records = analyze(&[&prefs], "x.yaml", source).unwrap();
        assert_eq!(
            json(&records),
            [
                r#"{"loc":"00001:8-13","structured":1,"pretty":"a.b-c","sym":"P_a@2Eb@2Dc","kind":"prefs","implKind":"Test","bindingSlots":[{"slotKind":"getter","slotLang":"cpp","ownerLang":"prefs","pretty":"ns::a_b_c"}]}"#,
                r#"{"loc":"00001:8-13","source":1,"syntax":"def","pretty":"Pref a.b-c","sym":"P_a@2Eb@2Dc"}"#,
                r#"{"loc":"00001:8-13","target":1,"kind":"def","pretty":"a.b-c","sym":"P_a@2Eb@2Dc"}"#,
                r#"{"loc":"00003:8-16","structured":1,"pretty":"js.d_e","sym":"P_js@2Ed_e","kind":"prefs","implKind":"Test","bindingSlots":[{"slotKind":"getter","slotLang":"cpp","ownerLang":"prefs","pretty":"ns::js_d_e"},{"slotKind":"getter","slotLang":"js","ownerLang":"prefs","sym":"JS#jsDE","implKind":"binding"}]}"#,
                r#"{"loc":"00003:8-16","source":1,"syntax":"def","pretty":"Pref js.d_e","sym":"P_js@2Ed_e"}"#,
                r#"{"loc":"00003:8-16","target":1,"kind":"def","pretty":"js.d_e","sym":"P_js@2Ed_e"}"#,
            ]
        );
        // (Several mappings' records together.)
        let records = analyze(&[&prefs, &keys], "x.yaml", source).unwrap();
        assert_eq!(records.len(), 1 + 6 + 3);
    }

    #[test]
    fn test_data_conditions() {
        let metrics = mapping(
            "metrics",
            r#"
grammar = "yaml"
paths = ["**/*.yaml"]
[[when]]
path = "$schema"
prefix = "moz://test/"
[[data]]
path = "*/*"
role = "def"
sym = "M_{{ keys[0] | snake_case }}::{{ key }}"
pretty = "{{ keys[0] }}.{{ key }}"
kind = "glean"
"#,
        );
        let source = "$schema: moz://test/1\n$tags: [a]\ncat.x:\n  one: {}\n  two:\n    type: y\n";
        let targets: Vec<String> = analyze(&[&metrics], "x.yaml", source)
            .unwrap()
            .iter()
            .filter_map(|r| match r {
                Record::Target(t) => Some(format!("{:?} {}", t.data.kind, t.data.sym)),
                _ => None,
            })
            .collect();
        assert_eq!(
            targets,
            [
                "Def FILE_x@2Eyaml",
                "Glean M_cat_x::one",
                "Glean M_cat_x::two"
            ]
        );
        let source = source.replace("moz://test/1", "other");
        assert_eq!(analyze(&[&metrics], "x.yaml", &source).unwrap().len(), 1);
    }

    #[test]
    fn test_data_rule_options() {
        // Predicates, `except_keys`, `each`, and the file's path.
        let tasks = mapping(
            "tasks",
            r#"
grammar = "yaml"
paths = ["**/*.yml"]
[[data]]
path = "*"
role = "def"
except_keys = ["task-defaults"]
sym = "T_{{ dir }}/{{ value }}"
pretty = "{{ dir }}/{{ value }}"
[[data]]
path = "**/run[using=script]/script"
at = "value"
role = "use"
sym = "FILE_{{ dir_path | at_escape }}/{{ value | at_escape }}"
pretty = "{{ dir_path }}/{{ value }}"
[[data]]
path = "**/workers/*"
role = "def"
each = "{{ value | regex_expansions }}"
sym = "W_{{ item }}"
pretty = "{{ item }}"
"#,
        );
        let source = "task-defaults:\n  x: 1\na:\n  run:\n    using: script\n    script: a.sh\nb:\n  run:\n    using: other\n    script: b.sh\n  workers:\n    w(|-big): {}\n";
        let targets: Vec<String> = analyze(&[&tasks], "k/build/t.yml", source)
            .unwrap()
            .iter()
            .filter_map(|r| match r {
                Record::Target(t) => Some(format!("{} {}", t.loc.lineno, t.data.sym)),
                _ => None,
            })
            .collect();
        assert_eq!(
            targets,
            [
                "1 FILE_k/build/t@2Eyml",
                "3 T_build/a",
                "6 FILE_k/build/a@2Esh",
                "7 T_build/b",
                "12 W_w",
                "12 W_w-big"
            ]
        );
    }

    /// The (kind, sym) of `source`'s targets with the builtin mappings for
    /// `path`, but for the file's definition.
    fn builtin_targets(path: &str, source: &str) -> Vec<(String, String)> {
        let mappings = builtin_mappings().unwrap();
        let applying: Vec<&CompiledMapping> = mappings
            .iter()
            .filter(|m| m.applies_to(path) && m.applies_to_source(source))
            .collect();
        analyze(&applying, path, source)
            .unwrap()
            .iter()
            .skip(1)
            .filter_map(|r| match r {
                Record::Target(t) => Some((format!("{:?}", t.data.kind), t.data.sym.clone())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn test_pref_mappings() {
        let target = |kind: &str, sym: &str| (kind.to_string(), sym.to_string());
        // Prefs files, despite their preprocessor directives and substitutions.
        assert_eq!(
            builtin_targets(
                "a/all.js",
                "#ifdef XP_WIN\npref(\"a.b\", true);\n#endif\nsticky_pref(\"c.d-e\", @X@);\nuser_pref(\"a.b\", false);\nfoo.pref(\"no\", 1);\n"
            ),
            [
                target("Def", "PREFS_a@2Eb"),
                target("Def", "PREFS_c@2Ed@2De"),
                target("Use", "PREFS_a@2Eb"),
            ]
        );
        // C++'s Preferences calls, with literals or `_ns` ones.
        assert_eq!(
            builtin_targets(
                "a/b.cpp",
                "void f() {\n  Preferences::GetBool(\"a.b\", false);\n  mozilla::Preferences::SetCString(\"c.d\"_ns, x);\n  Preferences::RegisterCallback(Cb, \"e.f\"_ns);\n  Other::GetBool(\"no\");\n}\n"
            ),
            [
                target("Use", "PREFS_a@2Eb"),
                target("Use", "PREFS_c@2Ed"),
                target("Use", "PREFS_e@2Ef"),
            ]
        );
        assert_eq!(
            builtin_targets(
                "a/b.rs",
                "fn f() -> bool { static_prefs::pref!(\"a.b\") }\n"
            ),
            [target("Use", "PREFS_a@2Eb")]
        );
        // (Files without the mappings' strings aren't theirs.)
        let mappings = builtin_mappings().unwrap();
        assert!(
            !mappings
                .iter()
                .any(|m| m.applies_to("a/b.cpp") && m.applies_to_source("int x;"))
        );
    }

    #[test]
    fn test_merge_records() {
        let existing = concat!(
            r#"{"loc":"00001:0","target":1,"kind":"def","pretty":"a.cpp","sym":"FILE_a@2Ecpp"}"#,
            "\n",
            r#"{"loc":"00002:2-13","target":1,"kind":"use","pretty":"mozilla::Preferences::GetBool","sym":"_ZGetBool","context":"f","contextsym":"_Zf"}"#,
            "\n",
        );
        let source = "void f() {\n  Preferences::GetBool(\"a.b\", false);\n}\n";
        let mappings = builtin_mappings().unwrap();
        let applying: Vec<&CompiledMapping> = mappings
            .iter()
            .filter(|m| m.applies_to("a.cpp") && m.applies_to_source(source))
            .collect();
        let records = analyze(&applying, "a.cpp", source).unwrap();
        let merged = merge_records(existing, records);
        // (The existing lines, and the pref's source and target, in the
        // context of the call's.)
        assert_eq!(merged.len(), 4, "{:?}", merged);
        assert!(merged[3].contains(r#""sym":"PREFS_a@2Eb","context":"f","contextsym":"_Zf""#));
        // Merging again changes nothing.
        let again = merge_records(
            &merged.join("\n"),
            analyze(&applying, "a.cpp", source).unwrap(),
        );
        assert_eq!(again, merged);
    }

    #[test]
    fn test_merge_records_js_analyze_contexts() {
        // js-analyze's records' contexts have no symbols, but name the
        // file's definitions (ex: a class's method's qualified one), or what's
        // in them (ex: an assignment's value's, `this.url = ...`'s, whose
        // context is "A.init.url"), whose symbols they are, unless two
        // definitions have the name.
        let def = |line: u32, pretty: &str, sym: &str| {
            format!(
                r##"{{"loc":"{}:2-6","target":1,"kind":"def","pretty":"{}","sym":"{}","context":"A"}}"##,
                line, pretty, sym
            )
        };
        let use_ = |line: u32, context: &str| {
            format!(
                r##"{{"loc":"{}:4-7","target":1,"kind":"use","pretty":"URL","sym":"#URL","context":"{}"}}"##,
                line, context
            )
        };
        let existing = [
            def(1, "A", "#A"),
            def(2, "init", "#init"),
            def(2, "A.init", "A#init"),
            use_(3, "A.init"),
            use_(4, "A.init.url"),
            def(6, "A.go", "A#go"),
            def(7, "A.go", "A#go2"),
            use_(8, "A.go"),
            use_(9, "A.go.url"),
        ]
        .join("\n");
        let source = concat!(
            "class A {\n",
            "  async init() {\n",
            "    let url = URL.createObjectURL(blob);\n",
            "    this.url = URL.createObjectURL(blob);\n",
            "  }\n",
            "  go() {}\n",
            "  go() {\n",
            "    URL.revokeObjectURL(url);\n",
            "    this.url = URL.createObjectURL(blob);\n",
            "  }\n",
            "}\n",
        );
        let mappings = builtin_mappings().unwrap();
        let applying: Vec<&CompiledMapping> = mappings
            .iter()
            .filter(|m| m.applies_to("a.mjs") && m.applies_to_source(source))
            .collect();
        let merged = merge_records(&existing, analyze(&applying, "a.mjs", source).unwrap());
        let contextsym = |line: &str| -> String {
            let record = merged
                .iter()
                .find(|record| {
                    record.contains("BLOBURL_blob")
                        && record.contains(r#""target":1"#)
                        && record.contains(&format!(r#""loc":"{}"#, line))
                })
                .unwrap();
            let value: serde_json::Value = serde_json::from_str(record).unwrap();
            value["contextsym"].as_str().unwrap_or_default().to_string()
        };
        assert_eq!(contextsym("00003"), "A#init");
        assert_eq!(contextsym("00004"), "A#init");
        assert_eq!(contextsym("00008"), "");
        assert_eq!(contextsym("00009"), "");
        // And the existing records' contexts have those symbols too (so that
        // their contexts call what they use), but ambiguous names'.
        let existing_contextsym = |line: u32| -> String {
            let record = merged
                .iter()
                .find(|record| {
                    record.contains(r##""sym":"#URL""##)
                        && record.contains(&format!(r#""loc":"{}:"#, line))
                })
                .unwrap();
            let value: serde_json::Value = serde_json::from_str(record).unwrap();
            value["contextsym"].as_str().unwrap_or_default().to_string()
        };
        assert_eq!(existing_contextsym(3), "A#init");
        assert_eq!(existing_contextsym(4), "A#init");
        assert_eq!(existing_contextsym(8), "");
        assert_eq!(existing_contextsym(9), "");
    }

    #[test]
    fn test_yaml_errors() {
        // Keys and pairs which parse around an error are still entries.
        let keys = mapping(
            "keys",
            r#"
grammar = "yaml"
paths = ["**/*.yaml"]
[[data]]
path = "**/*"
role = "key"
sym = "{{ value }}"
pretty = "{{ value }}"
"#,
        );
        let source = "key:\n    a: 1\n    b: 'x\\'y'\n    c: 2\n";
        let syms: Vec<String> = analyze(&[&keys], "x.yaml", source)
            .unwrap()
            .iter()
            .filter_map(|r| match r {
                Record::Source(s) => Some(s.data.sym[0].clone()),
                _ => None,
            })
            .collect();
        // (Including the ones after the tree that error recovery ended.)
        for key in ["key", "a", "c"] {
            assert!(syms.contains(&key.to_string()), "{:?}", syms);
        }
    }

    /// A target tasks method's task labels use their tasks (a kind.yml's, and
    /// a source-test `tasks-from` file's, named with its file's name), in the
    /// method's context, which a cron job uses as its `target-tasks-method`,
    /// and their `run-on-projects` and the cron job's use the projects, which
    /// attributes.py defines.
    #[test]
    fn test_taskcluster_target_tasks() {
        let mappings = builtin_mappings().unwrap();
        let files = [
            (
                "taskcluster/kinds/searchfox/kind.yml",
                "\
tasks:
    linux64-searchfox/opt:
        run-on-projects: [mozilla-central]
",
            ),
            (
                "taskcluster/kinds/source-test/file-metadata.yml",
                "\
bugzilla-components:
    run-on-projects:
        by-project:
            try: []
            default: [trunk]
",
            ),
            (
                "taskcluster/gecko_taskgraph/target_tasks.py",
                r#"
@register_target_task("searchfox_index")
def target_tasks_searchfox(full_task_graph, parameters, graph_config):
    """Select tasks required for indexing Firefox for Searchfox"""
    print(f"{parameters['project']}")
    return [
        "searchfox-linux64-searchfox/opt",
        "source-test-file-metadata-bugzilla-components",
        "searchfox-linux64-searchfox/gone",
    ]
"#,
            ),
            (
                ".cron.yml",
                "\
jobs:
    - name: nightly-desktop
      job:
          type: decision-task
          target-tasks-method: nightly_desktop
    - name: searchfox-index
      job:
          type: decision-task
          target-tasks-method: searchfox_index
      run-on-projects: [mozilla-central]
",
            ),
            (
                "taskcluster/gecko_taskgraph/util/attributes.py",
                r#"
INTEGRATION_PROJECTS = {
    "autoland",
}
TRUNK_PROJECTS = INTEGRATION_PROJECTS | {"mozilla-central"}
PROJECT_RELEASE_BRANCHES: dict[str, bool] = {
    "mozilla-beta": True,
}
RUN_ON_PROJECT_ALIASES = {
    "trunk": lambda params: params["project"] in TRUNK_PROJECTS,
}
"#,
            ),
        ];
        let mut resolvables = Resolvables::new(&mappings);
        let mut analyses = vec![];
        for (path, source) in files {
            let applying: Vec<&CompiledMapping> =
                mappings.iter().filter(|m| m.applies_to(path)).collect();
            assert!(!applying.is_empty(), "{}", path);
            let analysis = analyze_resolving(&applying, path, source).unwrap();
            resolvables.add(path, &analysis);
            analyses.push((path, analysis));
        }
        let mut targets: Vec<String> = vec![];
        for (path, analysis) in &analyses {
            let resolved = resolvables.resolve(path, &analysis.unresolved).unwrap();
            for record in analysis.records.iter().chain(&resolved) {
                match record {
                    Record::Target(t) if !t.data.sym.starts_with("FILE_") => targets.push(format!(
                        "{} {}:{} {:?} {} in {}",
                        path,
                        t.loc.lineno,
                        t.loc.col_start,
                        t.data.kind,
                        t.data.sym,
                        t.data.contextsym
                    )),
                    Record::Structured(_, value)
                        if value["implKind"] == "taskcluster" && !path.contains("kinds/") =>
                    {
                        targets.push(format!(
                            "{} structured {} {}",
                            path, value["sym"], value["kind"]
                        ))
                    }
                    _ => {}
                }
            }
        }
        let has = |line: &str| targets.iter().any(|target| target == line);
        for line in [
            // (The method, and its labels' tasks, in its context; not the
            // label of a task which isn't there, nor other strings.)
            "taskcluster/gecko_taskgraph/target_tasks.py structured \"TCTARGETS_searchfox_index\" \"function\"",
            "taskcluster/gecko_taskgraph/target_tasks.py 2:23 Def TCTARGETS_searchfox_index in ",
            "taskcluster/gecko_taskgraph/target_tasks.py 7:9 Use TASK_searchfox/linux64-searchfox/opt in TCTARGETS_searchfox_index",
            "taskcluster/gecko_taskgraph/target_tasks.py 8:9 Use TASK_source-test/bugzilla-components in TCTARGETS_searchfox_index",
            // (The cron jobs, using their methods, and the projects.)
            ".cron.yml structured \"TCCRON_searchfox-index\" \"task\"",
            ".cron.yml 6:12 Def TCCRON_searchfox-index in ",
            ".cron.yml 9:31 Use TCTARGETS_searchfox_index in TCCRON_searchfox-index",
            ".cron.yml 5:31 Use TCTARGETS_nightly_desktop in TCCRON_nightly-desktop",
            ".cron.yml 10:24 Use TCPROJECT_mozilla-central in TCCRON_searchfox-index",
            // (The tasks' projects, keyed-by too.)
            "taskcluster/kinds/searchfox/kind.yml 3:26 Use TCPROJECT_mozilla-central in TASK_searchfox/linux64-searchfox/opt",
            "taskcluster/kinds/source-test/file-metadata.yml 5:22 Use TCPROJECT_trunk in TASK_source-test/bugzilla-components",
            // (The projects' and aliases' definitions.)
            "taskcluster/gecko_taskgraph/util/attributes.py 3:5 Def TCPROJECT_autoland in ",
            "taskcluster/gecko_taskgraph/util/attributes.py 5:42 Def TCPROJECT_mozilla-central in ",
            "taskcluster/gecko_taskgraph/util/attributes.py 7:5 Def TCPROJECT_mozilla-beta in ",
            "taskcluster/gecko_taskgraph/util/attributes.py 10:5 Def TCPROJECT_trunk in ",
        ] {
            assert!(has(line), "{}\n{:#?}", line, targets);
        }
        assert!(
            !targets
                .iter()
                .any(|target| target.contains("gone") || target.contains("project'")),
            "{:#?}",
            targets
        );
        assert!(
            !targets.iter().any(
                |target| target.contains("target_tasks.py") && target.contains("Use TCPROJECT")
            ),
            "{:#?}",
            targets
        );
    }

    #[test]
    fn test_smdoc_mappings() {
        let mappings = builtin_mappings().unwrap();
        let smdoc = mappings
            .iter()
            .find(|m| m.name == "smdoc_cpp.toml")
            .unwrap();
        assert!(smdoc.applies_to("js/src/vm/A.cpp"));
        let source = concat!(
            "// [SMDOC] Atomics.wait, Atomics.waitAsync, and Atomics.notify\n",
            "//\n",
            "// Details.\n",
            "\n",
            "/*\n",
            " * [SMDOC] \"JIT Register-Set (Live)\":\n",
            " */\n",
            "\n",
            "// See [SMDOC] Atomics.wait for details, \"[SMDOC] JIT Register-Set\", and\n",
            "// the [SMDOC] for Debug.\n",
            "int x;  // As in [SMDOC] JIT Register-Set (Live).\n",
            "int y;  // Not [SMDOC] Atomics.\n",
        );
        let analysis = analyze_resolving(&[smdoc], "js/src/vm/A.cpp", source).unwrap();
        let targets = |records: &[Record]| -> Vec<String> {
            records
                .iter()
                .filter_map(|record| match record {
                    Record::Target(t) if !t.loc.is_file_target() => Some(format!(
                        "{}:{}-{} {} {}",
                        t.loc.lineno,
                        t.loc.col_start,
                        t.loc.col_end,
                        t.data.kind.to_ustr(),
                        t.data.sym
                    )),
                    _ => None,
                })
                .collect()
        };
        // Definitions are at their titles, without their quotes and trailing
        // punctuation.
        assert_eq!(
            targets(&analysis.records),
            [
                "1:11-62 doc-def SMDOC_Atomics@2Ewait@2C@20Atomics@2EwaitAsync@2C@20and@20Atomics@2Enotify",
                "6:12-35 doc-def SMDOC_JIT@20Register@2DSet@20@28Live@29",
            ]
        );
        // Citations name the definitions sharing the most leading (whole)
        // words, at those words, if just one does.
        assert_eq!(analysis.unresolved.len(), 5);
        let mut resolvables = Resolvables::new(&mappings);
        resolvables.add("js/src/vm/A.cpp", &analysis);
        let resolve = |resolvables: &Resolvables| {
            resolvables
                .resolve("js/src/vm/A.cpp", &analysis.unresolved)
                .unwrap()
        };
        assert_eq!(
            targets(&resolve(&resolvables)),
            [
                "9:15-27 doc-use SMDOC_Atomics@2Ewait@2C@20Atomics@2EwaitAsync@2C@20and@20Atomics@2Enotify",
                "9:50-66 doc-use SMDOC_JIT@20Register@2DSet@20@28Live@29",
                "11:25-47 doc-use SMDOC_JIT@20Register@2DSet@20@28Live@29",
            ]
        );
        // (But not when several share as many.)
        resolvables.add_def("Atomics.wait in workers", "SMDOC_x");
        assert_eq!(targets(&resolve(&resolvables)).len(), 2);
    }

    /// A function of a file which notifies observers of the topic it's given
    /// (or registers an observer of it) makes the file's calls of it uses of
    /// their topics, as nsAndroidNetworkLinkService.cpp's
    /// `nsAndroidNetworkLinkService::NotifyObservers(aTopic, aData)` and its
    /// `On*` methods' calls of it (in lambdas, through `self->`): but not the
    /// observer service's own calls, with more arguments than it has
    /// parameters, nor calls of functions of other files.
    #[test]
    fn test_observer_topic_forwarders() {
        let mappings = builtin_mappings().unwrap();
        let mapping = mappings
            .iter()
            .find(|m| m.name == "observer_topics_cpp.toml")
            .unwrap();
        let source = concat!(
            "#define NS_LINK_TOPIC \"network:link-status-changed\"\n",
            "void Service::OnLinkUp() {\n",
            "  RefPtr<Service> self = this;\n",
            "  NS_DispatchToMainThread(NS_NewRunnableFunction(\"OnLinkUp\", [self]() {\n",
            "    self->NotifyObservers(NS_LINK_TOPIC, \"up\");\n",
            "  }));\n",
            "}\n",
            "void Service::OnOther() { NotifyObservers(\"other-topic\", nullptr); }\n",
            "void Service::NotifyObservers(const char* aTopic, const char* aData) {\n",
            "  nsCOMPtr<nsIObserverService> obs = services::GetObserverService();\n",
            "  obs->NotifyObservers(nullptr, aTopic, nullptr);\n",
            "}\n",
            "void Other::Register(const nsACString& aTopic) { obs->AddObserver(this, aTopic, false); }\n",
            "void Other::Start() { Register(\"observed-topic\"); Unrelated(\"not-a-topic\"); }\n",
        );
        let analysis = analyze_resolving(&[mapping], "a.cpp", source).unwrap();
        let resolvables = {
            let mut resolvables = Resolvables::new(&mappings);
            resolvables.add("a.cpp", &analysis);
            resolvables
        };
        let mut records: Vec<&Record> = analysis.records.iter().collect();
        let resolved = resolvables.resolve("a.cpp", &analysis.unresolved).unwrap();
        records.extend(&resolved);
        let mut uses: Vec<(u32, String)> = records
            .iter()
            .filter_map(|record| match record {
                Record::Target(t) if !t.loc.is_file_target() => Some((
                    t.loc.lineno,
                    format!(
                        "{} {}{}",
                        t.loc.lineno,
                        t.data.sym,
                        match t.data.slot {
                            Some(slot) => format!(" {:?}", slot),
                            None => String::new(),
                        }
                    ),
                )),
                _ => None,
            })
            .collect();
        uses.sort();
        assert_eq!(
            uses.into_iter().map(|(_, u)| u).collect::<Vec<_>>(),
            [
                "5 OBSTOPIC_network@3Alink@2Dstatus@2Dchanged Send",
                "8 OBSTOPIC_other@2Dtopic Send",
                "14 OBSTOPIC_observed@2Dtopic",
            ]
        );
    }

    /// A file's resolved target records with a builtin mapping, as "LINE SYM"
    /// (and " SLOT" if it fills one), by line.
    fn single_file_uses(mapping_name: &str, path: &str, source: &str) -> Vec<String> {
        let mappings = builtin_mappings().unwrap();
        let mapping = mappings.iter().find(|m| m.name == mapping_name).unwrap();
        let analysis = analyze_resolving(&[mapping], path, source).unwrap();
        let mut resolvables = Resolvables::new(&mappings);
        resolvables.add(path, &analysis);
        let resolved = resolvables.resolve(path, &analysis.unresolved).unwrap();
        let mut uses: Vec<(u32, String)> = analysis
            .records
            .iter()
            .chain(&resolved)
            .filter_map(|record| match record {
                Record::Target(t) if !t.loc.is_file_target() => Some((
                    t.loc.lineno,
                    format!(
                        "{} {}{}",
                        t.loc.lineno,
                        t.data.sym,
                        match t.data.slot {
                            Some(slot) => format!(" {:?}", slot),
                            None => String::new(),
                        }
                    ),
                )),
                _ => None,
            })
            .collect();
        uses.sort();
        uses.into_iter().map(|(_, use_)| use_).collect()
    }

    #[test]
    fn test_observer_topic_forwarders_through_lambdas_and_callers() {
        let source = concat!(
            "#define LINK_TOPIC \"network:link-status-changed\"\n",
            "#define ID_TOPIC \"network:networkid-changed\"\n",
            // As netwerk/system/win32/nsNotifyAddrListener.cpp's, notifying
            // on the main thread.
            "nsresult Listener::NotifyObservers(const char* aTopic, const char* aData) {\n",
            "  auto runnable = [self = RefPtr<Listener>(this), aTopic, aData] {\n",
            "    nsCOMPtr<nsIObserverService> observerService = services::GetObserverService();\n",
            "    if (observerService) {\n",
            "      observerService->NotifyObservers(static_cast<nsINetworkLinkService*>(self.get()),\n",
            "                                       aTopic, NS_ConvertASCIItoUTF16(aData).get());\n",
            "    }\n",
            "  };\n",
            "  return NS_DispatchToMainThread(NS_NewRunnableFunction(\"Notify\", runnable));\n",
            "}\n",
            "void Listener::OnChange() { NotifyObservers(LINK_TOPIC, \"changed\"); }\n",
            "void Listener::OnId() { NotifyObservers(ID_TOPIC, nullptr); }\n",
            // An initializer's capture, and a default one.
            "void Listener::Init(const char* aTopic) {\n",
            "  Run([topic = aTopic]() { obs->AddObserver(sObserver, topic, false); });\n",
            "}\n",
            "void Listener::Start() { Init(\"init-topic\"); }\n",
            "void Listener::Watch(const char* aTopic) {\n",
            "  Run([&] { obs->AddObserver(sObserver, aTopic, false); });\n",
            "}\n",
            "void Listener::Begin() { Watch(\"default-capture-topic\"); }\n",
            // Not a lambda's own parameter, nor an initializer of something
            // else.
            "void Listener::Own(const char* aTopic) {\n",
            "  Run([](const char* aTopic) { obs->AddObserver(sObserver, aTopic, false); });\n",
            "}\n",
            "void Listener::Other(const char* aTopic) {\n",
            "  Run([topic = Lookup(aTopic)]() { obs->AddObserver(sObserver, topic, false); });\n",
            "}\n",
            "void Listener::Neither() { Own(\"own-topic\"); Other(\"other-topic\"); }\n",
            // As netwerk/wifi/gtest/TestWifiMonitor.cpp's helpers, two levels
            // from the observer service.
            "class Fixture {\n",
            "  void NotifyOfNetworkEvent(const char* aTopic, const char16_t* aData) {\n",
            "    EXPECT_TRUE(NS_SUCCEEDED(mObs->NotifyObservers(nullptr, aTopic, aData)));\n",
            "  }\n",
            "  void RunSingleTest(bool aRequestPolling, const char* aTopic, const char16_t* aData) {\n",
            "    NotifyOfNetworkEvent(aTopic, aData);\n",
            "  }\n",
            "  void CheckMessages() { RunSingleTest(true, LINK_TOPIC, u\"up\"); }\n",
            "};\n",
        );
        assert_eq!(
            single_file_uses("observer_topics_cpp.toml", "a.cpp", source),
            [
                "13 OBSTOPIC_network@3Alink@2Dstatus@2Dchanged Send",
                "14 OBSTOPIC_network@3Anetworkid@2Dchanged Send",
                "18 OBSTOPIC_init@2Dtopic",
                "22 OBSTOPIC_default@2Dcapture@2Dtopic",
                "37 OBSTOPIC_network@3Alink@2Dstatus@2Dchanged Send",
            ]
        );
    }

    #[test]
    fn test_blob_urls() {
        // `URL.createObjectURL` makes a blob URL and `URL.revokeObjectURL`
        // revokes one, as any object's `URL` (ex: a content window's) has
        // them, but not functions of those names.
        let source = concat!(
            "let url = URL.createObjectURL(blob);\n",
            "URL.revokeObjectURL(url);\n",
            "img.src = this.contentWindow.URL.createObjectURL(blob);\n",
            "win.URL.revokeObjectURL(img.src);\n",
            "createObjectURL(blob);\n",
            "this.createObjectURL(blob);\n",
            "lazy.MyURLs.revokeObjectURL(url);\n",
        );
        assert_eq!(
            single_file_uses("blob_urls_js.toml", "a.sys.mjs", source),
            [
                "1 BLOBURL_blob Send",
                "2 BLOBURL_blob Recv",
                "3 BLOBURL_blob Send",
                "3 BLOBURL_blob Use",
                "4 BLOBURL_blob Recv",
            ]
        );
    }

    /// The source records' pretty names of a file's blob URL uses (see
    /// blob_urls_js.toml), by their lines.
    fn blob_url_hows(source: &str) -> Vec<String> {
        let mappings = builtin_mappings().unwrap();
        let mapping = mappings
            .iter()
            .find(|m| m.name == "blob_urls_js.toml")
            .unwrap();
        let analysis = analyze_resolving(&[mapping], "a.mjs", source).unwrap();
        analysis
            .records
            .iter()
            .filter_map(|record| match record {
                Record::Source(s) if s.data.sym == ["BLOBURL_blob"] => {
                    Some(format!("{} {}", s.loc.lineno, s.data.pretty))
                }
                _ => None,
            })
            .collect()
    }

    /// A file's target records by a mapping: "line sym [slot] <context>".
    fn mapping_targets(mapping_name: &str, path: &str, source: &str) -> Vec<String> {
        let mappings = builtin_mappings().unwrap();
        let mapping = mappings.iter().find(|m| m.name == mapping_name).unwrap();
        let analysis = analyze_resolving(&[mapping], path, source).unwrap();
        analysis
            .records
            .iter()
            .filter_map(|record| match record {
                Record::Target(t) if !t.loc.is_file_target() => Some(format!(
                    "{} {}{} <{}>",
                    t.loc.lineno,
                    t.data.sym,
                    match t.data.slot {
                        Some(slot) => format!(" {:?}", slot),
                        None => String::new(),
                    },
                    t.data.contextsym
                )),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn test_ui_markup() {
        // An element's id defines a UI element, the context of its other
        // attributes' records and of its descendants'; its data-l10n-id uses
        // its Fluent message; its command sends the command; its key uses the
        // key.  (Not preprocessed values, nor elements' after their ends.)
        let source = concat!(
            "<popupset id=\"mainPopupSet\">\n",
            "  <menupopup id=\"contentAreaContextMenu\">\n",
            "    <menuitem id=\"context-take-screenshot\"\n",
            "              data-l10n-id=\"main-context-menu-take-screenshot\"/>\n",
            "    <menuitem data-l10n-id=\"no-id\" command=\"Browser:Screenshot\" key=\"key_screenshot\"/>\n",
            "  </menupopup>\n",
            "  <key id=\"key_screenshot\" command=\"Browser:Screenshot\"/>\n",
            "  <button id=\"#expand __ID__\"/>\n",
            "</popupset>\n",
            "<command id=\"Browser:Screenshot\"/>\n",
        );
        assert_eq!(
            mapping_targets("ui_markup.toml", "ui/menu.xhtml", source),
            [
                "1 UI_mainPopupSet <>",
                "2 UI_contentAreaContextMenu <UI_mainPopupSet>",
                "3 UI_context-take-screenshot <UI_contentAreaContextMenu>",
                "4 FTL_main-context-menu-take-screenshot <UI_context-take-screenshot>",
                "5 FTL_no-id <UI_contentAreaContextMenu>",
                "5 UI_Browser:Screenshot Send <UI_contentAreaContextMenu>",
                "5 UI_key_screenshot Use <UI_contentAreaContextMenu>",
                "7 UI_key_screenshot <UI_mainPopupSet>",
                "7 UI_Browser:Screenshot Send <UI_key_screenshot>",
                "10 UI_Browser:Screenshot <>",
            ]
        );
    }

    #[test]
    fn test_ipdl_union_claims() {
        // dom/cache's Manager::ExecuteCacheOp's and netwerk's URI params'
        // handling of IPDL unions' variants: whose code is the variants', by
        // their enumerators (the clang plugin's uses at their tests): an
        // `if`'s block (with an `&&`, but not its `else`); `case`s, with and
        // without braces, and a fallthrough (both variants'); an `||` of two
        // variants' tests (both's), but not one with another condition; the
        // rest of the block after a guard leaving it (but not after one which
        // doesn't), and after an assertion; and not a `default`.  The tests'
        // own uses keep their functions.  And a `switch` on a copy of the type,
        // a conditional expression's branch, and the rest of a block after a
        // `QM_TRY(OkIf(...))`.
        let lines = [
            "void Manager::ExecuteCacheOp(const CacheOpArgs& aOpArgs) {",
            "  if (CacheOpArgs::TCacheDeleteArgs == aOpArgs.type()) {",
            "    Delete(aOpArgs.get_CacheDeleteArgs());",
            "  }",
            "  switch (aOpArgs.type()) {",
            "    case CacheOpArgs::TCacheMatchArgs:",
            "      Match(aOpArgs.get_CacheMatchArgs());",
            "      break;",
            "    case CacheOpArgs::TCacheKeysArgs: {",
            "      Keys();",
            "      break;",
            "    }",
            "    case CacheOpArgs::TStorageHasArgs:",
            "    case CacheOpArgs::TStorageOpenArgs:",
            "      Storage();",
            "      break;",
            "    default:",
            "      Crash();",
            "  }",
            "  if (aOpArgs.type() == CacheOpArgs::TCacheMatchAllArgs && mReady) {",
            "    MatchAll();",
            "  } else {",
            "    NotMatchAll();",
            "  }",
            "  if (aOpArgs.type() == CacheOpArgs::TStorageKeysArgs || aOpArgs.type() == CacheOpArgs::TStorageDeleteArgs) {",
            "    StorageKeysOrDelete();",
            "  }",
            "  if (aOpArgs.type() == CacheOpArgs::TCachePutAllArgs || mForce) {",
            "    Forced();",
            "  }",
            "  Shared();",
            "}",
            "bool Parse(const URIParams& aParams) {",
            "  if (aParams.type() != URIParams::TSimpleURIParams) {",
            "    return false;",
            "  }",
            "  Simple();",
            "  return true;",
            "}",
            "bool Read(const URIParams& aParams) {",
            "  if (NS_WARN_IF(aParams.type() != URIParams::TStandardURLParams)) {",
            "    Warn();",
            "  }",
            "  Standard();",
            "  return true;",
            "}",
            "void Assert(const URIParams& aParams) {",
            "  Before();",
            "  MOZ_ASSERT(aParams.type() == URIParams::TJARURIParams);",
            "  After();",
            "}",
            "void Local(const CursorRequestParams& aParams) {",
            "  const auto type = aParams.type();",
            "  switch (type) {",
            "    case CursorRequestParams::TContinueParams:",
            "      Continue();",
            "  }",
            "  Count(aParams.type() == CursorRequestParams::TAdvanceParams ? Advance() : 1);",
            "  QM_TRY(OkIf(aParams.type() == CursorRequestParams::TContinueParams));",
            "  Tried();",
            "}",
        ];
        let source = lines.join("\n") + "\n";
        let mappings = builtin_mappings().unwrap();
        let mapping = mappings
            .iter()
            .find(|m| m.name == "ipdl_unions_cpp.toml")
            .unwrap();
        let analysis = analyze_resolving(&[mapping], "dom/cache/Manager.cpp", &source).unwrap();
        let cache = |name: &str| format!("E_<T_mozilla::dom::cache::CacheOpArgs::Type>_{}", name);
        let uri = |name: &str| format!("E_<T_mozilla::ipc::URIParams::Type>_{}", name);
        let cursor = |name: &str| {
            format!(
                "E_<T_mozilla::dom::indexedDB::CursorRequestParams::Type>_{}",
                name
            )
        };
        // (Each line's function, by its first line.)
        let function = |lineno: usize| match lineno {
            1..=32 => "ExecuteCacheOp",
            33..=39 => "Parse",
            40..=46 => "Read",
            47..=51 => "Assert",
            _ => "Local",
        };
        // (A use's record, at its text's first column on its line.)
        let use_at = |lineno: usize, text: &str, sym: &str| {
            let col = lines[lineno - 1].find(text).unwrap();
            format!(
                "{{\"loc\":\"{}:{}-{}\",\"target\":1,\"kind\":\"use\",\"pretty\":\"{}\",\"sym\":\"{}\",\"context\":\"{}\",\"contextsym\":\"{}\"}}\n",
                lineno,
                col,
                col + text.len(),
                sym,
                sym,
                function(lineno),
                function(lineno)
            )
        };
        let existing: String = [
            use_at(2, "TCacheDeleteArgs", &cache("TCacheDeleteArgs")),
            use_at(3, "Delete", "Delete"),
            use_at(6, "TCacheMatchArgs", &cache("TCacheMatchArgs")),
            use_at(7, "Match", "Match"),
            use_at(9, "TCacheKeysArgs", &cache("TCacheKeysArgs")),
            use_at(10, "Keys", "Keys"),
            use_at(13, "TStorageHasArgs", &cache("TStorageHasArgs")),
            use_at(14, "TStorageOpenArgs", &cache("TStorageOpenArgs")),
            use_at(15, "Storage", "Storage"),
            use_at(18, "Crash", "Crash"),
            use_at(20, "TCacheMatchAllArgs", &cache("TCacheMatchAllArgs")),
            use_at(21, "MatchAll", "MatchAll"),
            use_at(23, "NotMatchAll", "NotMatchAll"),
            use_at(25, "TStorageKeysArgs", &cache("TStorageKeysArgs")),
            use_at(25, "TStorageDeleteArgs", &cache("TStorageDeleteArgs")),
            use_at(26, "StorageKeysOrDelete", "StorageKeysOrDelete"),
            use_at(28, "TCachePutAllArgs", &cache("TCachePutAllArgs")),
            use_at(29, "Forced", "Forced"),
            use_at(31, "Shared", "Shared"),
            use_at(34, "TSimpleURIParams", &uri("TSimpleURIParams")),
            use_at(37, "Simple", "Simple"),
            use_at(41, "TStandardURLParams", &uri("TStandardURLParams")),
            use_at(42, "Warn", "Warn"),
            use_at(44, "Standard", "Standard"),
            use_at(48, "Before", "Before"),
            use_at(49, "TJARURIParams", &uri("TJARURIParams")),
            use_at(50, "After", "After"),
            use_at(55, "TContinueParams", &cursor("TContinueParams")),
            use_at(56, "Continue", "Continue"),
            use_at(58, "Count", "Count"),
            use_at(58, "TAdvanceParams", &cursor("TAdvanceParams")),
            use_at(58, "Advance(", "Advance"),
            use_at(59, "TContinueParams", &cursor("TContinueParams")),
            use_at(60, "Tried", "Tried"),
        ]
        .concat();
        let merged = merge_records(&existing, analysis.records);
        let short = |sym: &str| sym.rsplit('_').next().unwrap_or(sym).to_string();
        let contexts: Vec<String> = merged
            .iter()
            .filter_map(|line| {
                let value: serde_json::Value = serde_json::from_str(line).ok()?;
                value.get("target")?;
                let sym = value["sym"].as_str()?;
                let mut contexts = vec![value["contextsym"].as_str()?.to_string()];
                for also in value["alsocontextsyms"].as_array().into_iter().flatten() {
                    contexts.push(also.as_str()?.to_string());
                }
                Some(format!(
                    "{} {} <{}>",
                    value["loc"].as_str()?.split(':').next()?,
                    match sym.starts_with("E_") {
                        true => short(sym),
                        false => sym.to_string(),
                    },
                    contexts
                        .iter()
                        .map(|context| match context.starts_with("E_") {
                            true => short(context),
                            false => context.clone(),
                        })
                        .collect::<Vec<_>>()
                        .join(" ")
                ))
            })
            .collect();
        assert_eq!(
            contexts,
            [
                "2 TCacheDeleteArgs <ExecuteCacheOp>",
                "3 Delete <TCacheDeleteArgs>",
                "6 TCacheMatchArgs <ExecuteCacheOp>",
                "7 Match <TCacheMatchArgs>",
                "9 TCacheKeysArgs <ExecuteCacheOp>",
                "10 Keys <TCacheKeysArgs>",
                "13 TStorageHasArgs <ExecuteCacheOp>",
                "14 TStorageOpenArgs <ExecuteCacheOp>",
                "15 Storage <TStorageHasArgs TStorageOpenArgs>",
                "18 Crash <ExecuteCacheOp>",
                "20 TCacheMatchAllArgs <ExecuteCacheOp>",
                "21 MatchAll <TCacheMatchAllArgs>",
                "23 NotMatchAll <ExecuteCacheOp>",
                "25 TStorageKeysArgs <ExecuteCacheOp>",
                "25 TStorageDeleteArgs <ExecuteCacheOp>",
                "26 StorageKeysOrDelete <TStorageKeysArgs TStorageDeleteArgs>",
                "28 TCachePutAllArgs <ExecuteCacheOp>",
                "29 Forced <ExecuteCacheOp>",
                "31 Shared <ExecuteCacheOp>",
                "34 TSimpleURIParams <Parse>",
                "37 Simple <TSimpleURIParams>",
                "41 TStandardURLParams <Read>",
                "42 Warn <Read>",
                "44 Standard <Read>",
                "48 Before <Assert>",
                "49 TJARURIParams <Assert>",
                "50 After <TJARURIParams>",
                "55 TContinueParams <Local>",
                "56 Continue <TContinueParams>",
                "58 Count <Local>",
                "58 TAdvanceParams <Local>",
                "58 Advance <TAdvanceParams>",
                "59 TContinueParams <Local>",
                "60 Tried <TContinueParams>",
            ]
        );
    }

    #[test]
    fn test_ui_js_claims() {
        // The code handling a UI element's commands is its own: a case's,
        // in a switch on an id; a command map's function; an object's
        // handler for its id; a listener of an element an id gets (through a
        // lazy getter); and getting one by its id uses it.
        let source = concat!(
            "contextMenu.addEventListener(\"command\", event => {\n",
            "  switch (event.target.id) {\n",
            "    case \"context-take-screenshot\":\n",
            "      gContextMenu.takeScreenshot();\n",
            "      break;\n",
            "  }\n",
            "});\n",
            "const COMMANDS = {\n",
            "  \"identity-popup-clear-sitedata-button\": event => { this.clearSiteData(event); },\n",
            "};\n",
            "CustomizableUI.createWidget({ id: \"screenshot-button\", l10nId: \"screenshot-toolbar\",\n",
            "  onCommand(aEvent) { ScreenshotsUtils.notify(aEvent.view, \"Toolbar\"); } });\n",
            "class Panel {\n",
            "  get _button() { delete this._button; return (this._button = document.getElementById(\"trust-clear\")); }\n",
            "  init() { this._button.addEventListener(\"click\", () => this.#clear()); showItem(\"trust-clear\", true); }\n",
            "}\n",
        );
        let mappings = builtin_mappings().unwrap();
        let mapping = mappings.iter().find(|m| m.name == "ui_js.toml").unwrap();
        let analysis = analyze_resolving(&[mapping], "ui/menu.js", source).unwrap();
        let claims: Vec<String> = analysis
            .records
            .iter()
            .filter_map(|record| match record {
                Record::Claim(claim) => Some(format!(
                    "{}:{}-{}:{} {}",
                    claim.start.0, claim.start.1, claim.end.0, claim.end.1, claim.contextsym
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            claims,
            [
                "3:4-5:12 UI_context-take-screenshot",
                "9:42-9:81 UI_identity-popup-clear-sitedata-button",
                "12:2-12:72 UI_screenshot-button",
                "15:50-15:69 UI_trust-clear",
            ]
        );
        assert_eq!(
            mapping_targets("ui_js.toml", "ui/menu.js", source),
            [
                "3 UI_context-take-screenshot Recv <>",
                "9 UI_identity-popup-clear-sitedata-button Recv <>",
                "11 UI_screenshot-button Recv <>",
                "11 UI_screenshot-button <>",
                "11 FTL_screenshot-toolbar <UI_screenshot-button>",
                "14 UI_trust-clear Use <>",
                "15 UI_trust-clear Recv <>",
                "15 UI_trust-clear Use <>",
            ]
        );
        // And the JS analysis's records in the claims have the UI elements as
        // their contexts, instead of theirs (but those outside them).
        let existing = concat!(
            "{\"loc\":\"4:19-4:33\",\"target\":1,\"kind\":\"use\",\"pretty\":\"gContextMenu.takeScreenshot\",\"sym\":\"gContextMenu#takeScreenshot\",\"context\":\"\"}\n",
            "{\"loc\":\"9:62-9:75\",\"target\":1,\"kind\":\"use\",\"pretty\":\"clearSiteData\",\"sym\":\"#clearSiteData\",\"context\":\"COMMANDS\",\"contextsym\":\"\"}\n",
            "{\"loc\":\"15:61-15:67\",\"target\":1,\"kind\":\"use\",\"pretty\":\"#clear\",\"sym\":\"Panel##clear\",\"context\":\"Panel.init\",\"contextsym\":\"Panel#init\"}\n",
            "{\"loc\":\"15:28-15:43\",\"target\":1,\"kind\":\"use\",\"pretty\":\"addEventListener\",\"sym\":\"#addEventListener\",\"context\":\"Panel.init\",\"contextsym\":\"Panel#init\"}\n",
        );
        let merged = merge_records(existing, analysis.records);
        let contexts: Vec<String> = merged
            .iter()
            .filter_map(|line| {
                let value: serde_json::Value = serde_json::from_str(line).ok()?;
                let sym = value["sym"].as_str()?;
                (!sym.starts_with("UI_")
                    && !sym.starts_with("FTL_")
                    && !sym.starts_with("FILE_")
                    && value.get("target").is_some())
                .then(|| {
                    format!(
                        "{} <{}>",
                        sym,
                        value["contextsym"].as_str().unwrap_or_default()
                    )
                })
            })
            .collect();
        assert_eq!(
            contexts,
            [
                "gContextMenu#takeScreenshot <UI_context-take-screenshot>",
                "#clearSiteData <UI_identity-popup-clear-sitedata-button>",
                "Panel##clear <UI_trust-clear>",
                "#addEventListener <Panel#init>",
            ]
        );
    }

    #[test]
    fn test_js_messages() {
        // Actor messages and custom DOM events: sends, receiving cases (whose
        // statements the events claim), but not the browser's own events, ex:
        // "click", nor switches on other things.
        let source = concat!(
            "class Child {\n",
            "  handleEvent(event) {\n",
            "    switch (event.type) {\n",
            "      case \"Test:Download\":\n",
            "        this.sendAsyncMessage(\"Test:DownloadSnapshot\", {});\n",
            "        break;\n",
            "      case \"click\":\n",
            "        break;\n",
            "    }\n",
            "  }\n",
            "  receiveMessage(message) {\n",
            "    switch (message.name) {\n",
            "      case \"Test:DownloadSnapshot\":\n",
            "        return download();\n",
            "    }\n",
            "    switch (message.kind) {\n",
            "      case \"Test:NotAMessage\":\n",
            "        break;\n",
            "    }\n",
            "  }\n",
            "}\n",
            "window.dispatchEvent(new window.CustomEvent(\"Test:Download\", {}));\n",
            "el.addEventListener(\"Test:Download\", () => go());\n",
            "el.dispatchEvent(new Event(\"click\"));\n",
        );
        assert_eq!(
            single_file_uses("js_messages.toml", "ui/actors.mjs", source),
            [
                "4 DOMEVENT_Test:Download Recv",
                "5 ACTORMSG_Test:DownloadSnapshot Send",
                "13 ACTORMSG_Test:DownloadSnapshot Recv",
                "22 DOMEVENT_Test:Download Send",
                "23 DOMEVENT_Test:Download Recv",
            ]
        );
    }

    #[test]
    fn test_ui_documents() {
        // A call of an `open...` function with a chrome document's URL sends
        // its URL (which replace-aliases makes its file's), but not another
        // URL's, nor another function's; a document's script's dialog button
        // and load listeners are the document's code (claims), and not a
        // script's in no document, nor an element's load listener.
        let source = concat!(
            "function openSettings() {\n",
            "  gSubDialog.open(\"chrome://browser/content/settings.xhtml\", { features: \"resizable=no\" });\n",
            "  window.openDialog(\"chrome://global/content/a.xul\", \"_blank\");\n",
            "  gSubDialog.open(\"chrome://global/content/icon.png\");\n",
            "  fetch(\"chrome://browser/content/settings.xhtml\");\n",
            "}\n",
            "document.addEventListener(\"dialogaccept\", () => {\n",
            "  clearAll();\n",
            "});\n",
            "window.addEventListener(\"load\", () => init());\n",
            "img.addEventListener(\"load\", () => URL.revokeObjectURL(url));\n",
        );
        assert_eq!(
            single_file_uses("ui_documents.toml", "ui/settings.js", source),
            [
                "2 URL_chrome@3A//browser/content/settings@2Exhtml Send",
                "3 URL_chrome@3A//global/content/a@2Exul Send",
            ]
        );
        let mappings = builtin_mappings().unwrap();
        let mapping = mappings
            .iter()
            .find(|m| m.name == "ui_documents.toml")
            .unwrap();
        let claims = |vars: &FileVars| -> Vec<String> {
            analyze_resolving_with(&[mapping], "ui/settings-dialog.js", source, vars)
                .unwrap()
                .records
                .iter()
                .filter_map(|record| match record {
                    Record::Claim(claim) => Some(format!(
                        "{}:{}-{}:{} {} {}",
                        claim.start.0,
                        claim.start.1,
                        claim.end.0,
                        claim.end.1,
                        claim.contextsym,
                        claim.context
                    )),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(
            claims(&FileVars {
                document: Some("ui/settings-dialog.xhtml".to_string()),
            }),
            [
                "7:42-9:1 FILE_ui/settings@2Ddialog@2Exhtml ui/settings-dialog.xhtml",
                "10:32-10:44 FILE_ui/settings@2Ddialog@2Exhtml ui/settings-dialog.xhtml",
            ]
        );
        assert!(claims(&FileVars::default()).is_empty());
        // And a markup document is a UI element, its file's symbol.
        let markup = mappings
            .iter()
            .find(|m| m.name == "ui_markup.toml")
            .unwrap();
        let analysis = analyze_resolving(
            &[markup],
            "ui/settings-dialog.xhtml",
            "<window id=\"w\"/>\n",
        )
        .unwrap();
        let documents: Vec<String> = analysis
            .records
            .iter()
            .filter_map(|record| match record {
                Record::Structured(loc, value) => {
                    Some(format!("{} {} {}", loc.lineno, value["sym"], value["kind"]))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            documents,
            [
                "1 \"FILE_ui/settings@2Ddialog@2Exhtml\" \"ui\"",
                "1 \"UI_w\" \"ui\"",
            ]
        );
    }

    #[test]
    fn test_ui_tests() {
        // Tests' clicks of UI elements (by their ids, through variables, or
        // by their selectors) send them, in the tests' functions (a named
        // function expression's, or the file's anonymous tasks'), which are
        // functions; but not an element no id gets.
        let source = concat!(
            "add_task(async function test_open() {\n",
            "  let button = document.getElementById(\"open-settings\");\n",
            "  EventUtils.synthesizeMouseAtCenter(button, {});\n",
            "  document.getElementById(\"clear-cookies\").click();\n",
            "  await BrowserTestUtils.synthesizeMouseAtCenter(\"#open-settings\", {}, browser);\n",
            "  EventUtils.sendMouseEvent({ type: \"click\" }, button);\n",
            "  el.click();\n",
            "});\n",
            "add_task(async () => {\n",
            "  document.getElementById(\"clear-cookies\").doCommand();\n",
            "});\n",
        );
        let named = "TESTFN_ui/dialog/test/browser_settings@2Ejs/test_open";
        let anonymous = "TESTFN_ui/dialog/test/browser_settings@2Ejs/add_task";
        assert_eq!(
            mapping_targets(
                "ui_tests.toml",
                "ui/dialog/test/browser_settings.js",
                source
            ),
            [
                format!("1 {} <>", named),
                format!("3 UI_open-settings Send <{}>", named),
                format!("4 UI_clear-cookies Send <{}>", named),
                format!("5 UI_open-settings Send <{}>", named),
                format!("6 UI_open-settings Send <{}>", named),
                format!("9 {} <>", anonymous),
                format!("10 UI_clear-cookies Send <{}>", anonymous),
            ]
        );
    }

    #[test]
    fn test_blob_url_uses() {
        // A blob URL's uses, of what holds one the file makes: a variable, in
        // its function (but not another function's of the same name); a
        // member of `this`, in its class's other methods; a parameter of the
        // file's function it's passed to; a call of the file's function
        // returning one; a container's `get`; and expressions made of one.
        let source = concat!(
            "function show(img, blob) {\n",
            "  const url = URL.createObjectURL(blob);\n",
            "  img.src = url;\n",
            "  img.addEventListener(\"load\", () => URL.revokeObjectURL(url), { once: true });\n",
            "}\n",
            "function other(img, url) {\n",
            "  img.src = url;\n",
            "}\n",
            "class Card {\n",
            "  update(file) {\n",
            "    this.#avatarURL = URL.createObjectURL(file);\n",
            "  }\n",
            "  render() {\n",
            "    this.avatar.setAttribute(\"src\", this.#avatarURL);\n",
            "    return html`<img class=\"avatar\" src=${this.#avatarURL}>`;\n",
            "  }\n",
            "  teardown() {\n",
            "    URL.revokeObjectURL(this.#avatarURL);\n",
            "  }\n",
            "}\n",
            "function makeIcon(bytes) {\n",
            "  return URL.createObjectURL(new Blob([bytes]));\n",
            "}\n",
            "async function useIcon(el, bytes, cache) {\n",
            "  el.style.setProperty(\"--icon\", `url(${makeIcon(bytes)})`);\n",
            "  cache.set(\"icon\", makeIcon(bytes));\n",
            "  const response = await fetch(cache.get(\"icon\"));\n",
            "  setIcon(el, makeIcon(bytes));\n",
            "  el.src = \"chrome://global/skin/icons/info.svg\";\n",
            "}\n",
            "function setIcon(el, iconURL) {\n",
            "  el.style.backgroundImage = `url(\"${iconURL}\")`;\n",
            "  el.onerror = function () {\n",
            "    URL.revokeObjectURL(iconURL);\n",
            "  };\n",
            "}\n",
            "async function save(blob) {\n",
            "  let url = URL.createObjectURL(blob);\n",
            "  await Downloads.createDownload({ source: { url }, target: \"/tmp/x\" });\n",
            "  openLinkIn(url + \"#filename=x.pdf\", \"tab\", {});\n",
            "  this.sendAsyncMessage(\"Saved\", { url, size: 1 });\n",
            "  return { url };\n",
            "}\n",
        );
        assert_eq!(
            blob_url_hows(source),
            [
                "2 new blob URL",
                "3 img.src = blob URL",
                "4 img's load listener revokes blob URL",
                "11 new blob URL",
                "14 this.avatar.src attribute = blob URL",
                "15 html src= blob URL",
                "18 revokes blob URL",
                "22 return blob URL",
                "22 new blob URL",
                "25 style --icon = blob URL",
                "27 fetch blob URL",
                "32 style.backgroundImage = blob URL",
                "34 el's error listener revokes blob URL",
                "38 new blob URL",
                "39 createDownload blob URL",
                "40 openLinkIn blob URL",
                "41 sendAsyncMessage blob URL",
            ]
        );
    }

    #[test]
    fn test_observer_topic_sync_observers() {
        // services/common/observers.sys.mjs's `Observers`, which Sync has as
        // `Svc.Obs`, takes the topic first.
        let source = concat!(
            "const TOPIC_LOGIN = \"fxaccounts:onlogin\";\n",
            "const kSyncTopic = \"weave:service:sync:start\";\n",
            "Svc.Obs.add(\"network:link-status-changed\", this);\n",
            "Svc.Obs.notify(\"network:link-status-changed\", null, \"down\");\n",
            "lazy.Svc.Obs.remove(TOPIC_LOGIN, this);\n",
            "Observers.notify(\"fxaccounts:onverified\");\n",
            "lazy.Observers.add(TOPIC_LOGIN, this.onLogin, this);\n",
            "lazy.Weave.Svc.Obs.notify(kSyncTopic);\n",
            // Not variables, nor others' `add` and `notify`.
            "Svc.Obs.add(topic, this);\n",
            "myObservers.notify(\"not-a-topic\");\n",
            "this.listeners.add(\"not-a-topic\");\n",
            "Obs.notify(\"not-a-topic\");\n",
        );
        assert_eq!(
            single_file_uses("observer_topics_js.toml", "a.sys.mjs", source),
            [
                "3 OBSTOPIC_network@3Alink@2Dstatus@2Dchanged",
                "4 OBSTOPIC_network@3Alink@2Dstatus@2Dchanged Send",
                "5 OBSTOPIC_fxaccounts@3Aonlogin",
                "6 OBSTOPIC_fxaccounts@3Aonverified Send",
                "7 OBSTOPIC_fxaccounts@3Aonlogin",
                "8 OBSTOPIC_weave@3Aservice@3Async@3Astart Send",
            ]
        );
    }

    #[test]
    fn test_observer_topic_mappings() {
        let mappings = builtin_mappings().unwrap();
        let mapping = |name: &str| mappings.iter().find(|m| m.name == name).unwrap();
        let cpp_source = concat!(
            "#define NS_TEST_TOPIC \"test-topic\"\n",
            "static const char kOther[] = \"other-topic\";\n",
            "void F() {\n",
            "  obs->NotifyObservers(nullptr, \"lit-topic\", nullptr);\n",
            "  obs->AddObserver(this, NS_TEST_TOPIC, false);\n",
            "  obs->RemoveObserver(this, kElsewhere);\n",
            "  self->NotifyObservers(NS_TEST_TOPIC, \"data\");\n",
            "  Preferences::RemoveObserver(this, \"a.pref\");\n",
            "  obs->AddObserver(this, aTopic, false);\n",
            "}\n",
            "NS_IMETHODIMP C::Observe(nsISupports*, const char* aTopic, const char16_t*) {\n",
            "  if (!strcmp(aTopic, \"lit-topic\")) {}\n",
            "  if (!strcmp(aTopic, kOther)) {}\n",
            "  return NS_OK;\n",
            "}\n",
        );
        let header_source = "static constexpr auto kElsewhere = \"elsewhere\"_ns;\n";
        let js_source = concat!(
            "const TOPIC = \"js-const\";\n",
            "const lazy = {};\n",
            "ChromeUtils.defineESModuleGetters(lazy, { MODULE_TOPIC: \"resource://x.sys.mjs\" });\n",
            "Services.obs.notifyObservers(null, \"js-topic\");\n",
            "Services.obs.addObserver(this, TOPIC);\n",
            "Services.prefs.addObserver(\"a.pref\", this);\n",
            "Services.obs.removeObserver(this, lazy.MODULE_TOPIC);\n",
            "var o = {\n",
            "  observe(subject, topic, data) {\n",
            "    if (topic == \"js-topic\") {}\n",
            "    switch (topic) {\n",
            "      case TOPIC:\n",
            "      case \"case-topic\":\n",
            "        break;\n",
            "    }\n",
            "  },\n",
            "};\n",
        );
        let cpp =
            analyze_resolving(&[mapping("observer_topics_cpp.toml")], "a.cpp", cpp_source).unwrap();
        let header =
            analyze_resolving(&[mapping("observer_topics_cpp.toml")], "b.h", header_source)
                .unwrap();
        let js =
            analyze_resolving(&[mapping("observer_topics_js.toml")], "c.mjs", js_source).unwrap();
        let mut resolvables = Resolvables::new(&mappings);
        for (path, analysis) in [("a.cpp", &cpp), ("b.h", &header), ("c.mjs", &js)] {
            resolvables.add(path, analysis);
        }
        let uses = |path: &str, analysis: &Analysis| -> Vec<String> {
            let mut records: Vec<&Record> = analysis.records.iter().collect();
            let resolved = resolvables.resolve(path, &analysis.unresolved).unwrap();
            records.extend(&resolved);
            let mut uses: Vec<(u32, String)> = records
                .iter()
                .filter_map(|record| match record {
                    Record::Target(t) if !t.loc.is_file_target() => Some((
                        t.loc.lineno,
                        format!(
                            "{} {}{}",
                            t.loc.lineno,
                            t.data.sym,
                            match t.data.slot {
                                Some(slot) => format!(" {:?}", slot),
                                None => String::new(),
                            }
                        ),
                    )),
                    _ => None,
                })
                .collect();
            uses.sort();
            uses.into_iter().map(|(_, use_)| use_).collect()
        };
        // Literals, the file's constants, and the tree's (but not the
        // observer service's methods' namesakes, prefs, or variables), with
        // the slots notifications and observers' comparisons fill.
        assert_eq!(
            uses("a.cpp", &cpp),
            [
                "4 OBSTOPIC_lit@2Dtopic Send",
                "5 OBSTOPIC_test@2Dtopic",
                "6 OBSTOPIC_elsewhere",
                "12 OBSTOPIC_lit@2Dtopic Recv",
                "13 OBSTOPIC_other@2Dtopic Recv",
            ]
        );
        // (Not modules' URLs, or prefs.)
        assert_eq!(
            uses("c.mjs", &js),
            [
                "4 OBSTOPIC_js@2Dtopic Send",
                "5 OBSTOPIC_js@2Dconst",
                "10 OBSTOPIC_js@2Dtopic Recv",
                "12 OBSTOPIC_js@2Dconst Recv",
                "13 OBSTOPIC_case@2Dtopic Recv",
            ]
        );
        // XPIDL files' C++ blocks have constants too.
        let idl = analyze_resolving(
            &[mapping("observer_topics_idl.toml")],
            "e.idl",
            "interface nsIX : nsISupports {};\n%{C++\n#define NS_X_TOPIC   \"x-topic\"\n#define NS_X_CID {0}\n%}\n",
        )
        .unwrap();
        assert_eq!(
            idl.constants,
            [Constant {
                grammar: "mozcpp".to_string(),
                name: "NS_X_TOPIC".to_string(),
                value: "x-topic".to_string(),
            }]
        );
        // Constants of the same name with different values in other files
        // don't resolve.
        let mut ambiguous = Resolvables::new(&mappings);
        ambiguous.add("a.cpp", &cpp);
        ambiguous.add("b.h", &header);
        ambiguous.add(
            "d.h",
            &analyze_resolving(
                &[mapping("observer_topics_cpp.toml")],
                "d.h",
                "#define kElsewhere \"different\"\n",
            )
            .unwrap(),
        );
        let resolved = ambiguous.resolve("a.cpp", &cpp.unresolved).unwrap();
        assert!(!resolved.iter().any(|record| matches!(record,
            Record::Target(t) if t.data.sym.contains("elsewhere") || t.data.sym.contains("different"))));
    }

    #[test]
    fn test_preprocess_yaml() {
        assert_eq!(
            preprocess_yaml("a: @X_Y@\n- @Z@ # z\nb: '@W@'\n").as_deref(),
            Some("a: \"X_Y\"\n- \"Z\" # z\nb: '@W@'\n")
        );
        assert_eq!(preprocess_yaml("a: x@Y@\n"), None);
    }
}
