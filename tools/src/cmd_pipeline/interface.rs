use async_trait::async_trait;
use bitflags::bitflags;
use clap::{Args, ValueEnum};
use serde::{Serialize, Serializer, ser::SerializeStruct};
use serde_json::{Value, to_string_pretty};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Debug,
};
use tracing::{Instrument, trace, trace_span};
use ustr::{Ustr, UstrMap, ustr};

pub use crate::abstract_server::{AbstractServer, Result};
use crate::{
    abstract_server::{FileMatches, TextMatches, TextPattern},
    file_format::{
        crossref::CrossrefData,
        jumpref::{JumprefData, convert_crossref_value_to_sym_info_rep},
        recency::Recency,
    },
    hyperblame::token_history::TokenHistory,
    tree_sitter_support::preprocessor::joined_condition,
    url_encode_path::url_encode_path,
};

use super::highlight::highlight_row;
use super::recency_html::blot_cell;
use super::symbol_graph::{SymbolGraphCollection, SymbolGraphNodeSet};
use crate::query_limits::{QueryLimits, Tier};

#[derive(Clone, Debug, PartialEq, ValueEnum)]
pub enum RecordType {
    Source,
    Target,
    Structured,
}

impl RecordType {
    pub fn name(&self) -> &'static str {
        match self {
            RecordType::Source => "source",
            RecordType::Target => "target",
            RecordType::Structured => "structured",
        }
    }
}

#[derive(Debug, Args)]
pub struct SymbolicQueryOpts {
    /// Exact symbol match
    #[clap(short, value_parser)]
    pub symbol: Option<String>,

    /// Prefix symbol match
    #[clap(long, value_parser)]
    pub symbol_prefix: Option<String>,

    /// Exact identifier match
    #[clap(short, value_parser)]
    pub identifier: Option<String>,

    /// Prefix identifier match
    #[clap(long, value_parser)]
    pub identifier_prefix: Option<String>,
}

#[derive(Serialize)]
pub struct BatchGroups {
    pub groups: Vec<BatchGroupItem>,
}

#[derive(Serialize)]
pub struct BatchGroupItem {
    pub name: String,
    pub value: PipelineValues,
}

/// Hierarchical table whose rows may be optionally associated with symbols.
pub struct SymbolTreeTable {
    pub node_set: SymbolGraphNodeSet,
    pub platforms: Vec<String>,
    pub rows: Vec<SymbolTreeTableNode>,

    /// Symbols to put into SYM_INFO, in addition to node_set.
    pub extra_syms: HashMap<String, JumprefData>,
}

#[derive(Serialize)]
pub struct SymbolTreeTableList {
    pub tables: Vec<SymbolTreeTable>,
    #[serde(rename = "className")]
    pub class_name: Option<String>,
}

impl SymbolTreeTableList {
    pub fn unioned_node_sets_as_jumprefs(&self) -> BTreeMap<Ustr, JumprefData> {
        let mut jumprefs = BTreeMap::new();
        for table in &self.tables {
            for sym_info in table.node_set.symbol_crossref_infos.iter() {
                let info = sym_info.crossref_info.clone();
                jumprefs.insert(
                    sym_info.symbol,
                    convert_crossref_value_to_sym_info_rep(info, &sym_info.symbol, None),
                );
            }
            for (sym, info) in &table.extra_syms {
                jumprefs.insert(ustr(sym.as_str()), info.clone());
            }
        }

        jumprefs
    }
}

#[derive(Serialize)]
pub struct TextWithSymbol {
    // Text to go within the `span` tag; this will be escaped.
    pub text: String,
    // The `data-symbols` attribute of the `span`.
    pub symbols: String,
}

#[derive(Serialize)]
pub struct BasicLink {
    // Text to go within the `a` tag; this will be escaped.
    pub text: String,
    // This is not intended to be a fully valid href yet; the containing enum
    // helps contextualize what the base of the URL should be.  This will be
    // URL encoded to prevent escaping from attributes but not subject to text
    // escaping.
    pub link: String,
}

/// Very basic markup initially being introduced for SymbolTreeTable cells with
/// the expectation this will serialize into a much more terse JSON rep than the
/// structure might imply.
///
/// It's an explicit goal here to avoid generating HTML in our pipeline because:
/// - This simplifies thinking/worrying about escaping.
/// - It's significantly more pleasant to review prettified JSON snapshots of
///   this rather than the resulting HTML, but this should still provide us with
///   sufficient fidelity for review purposes in most cases, minimizing the
///   number of HTML snapshots we need.
/// - The decoupling could potentially be useful for people writing editor
///   plugins or maybe trying an alternate presentation on searchfox results,
///   etc.  This is not remotely a primary goal, but it does feel like a
///   benefit.  (For example, an editor plugin would probably like that the
///   SourceLink is tree-relative rather than a full absolute URL that has to
///   transformed, etc.)
#[derive(Serialize)]
pub enum BasicMarkup {
    Heading(String),
    // This is just text, it doesn't need to go in a tag at all.  It will get
    // escaped.
    Text(String),
    ItalicText(String),
    Newline,
    // This is text that should link to a query endpoint.  For now we just point
    // it at the "default" config, but one might imagine that we might propagate
    // the current config in use through to any subsequent links.  We might also
    // mark these links up with extra metadata so that we can transform them on
    // the client side so that a user's preferred config can perform an
    // override.
    QueryLink(BasicLink),
    SourceLink(BasicLink),
    // These are a variant of Heading and Text where the text has data-symbols.
    SymbolHeading(TextWithSymbol),
    SymbolText(TextWithSymbol),
}

#[derive(Serialize)]
pub struct SymbolTreeTableAlignmentAndSize {
    pub alignment: String,
    pub size: String,
}

impl SymbolTreeTableAlignmentAndSize {
    pub fn new(alignment: String, size: String) -> Self {
        Self { alignment, size }
    }
}

#[derive(Serialize)]
pub struct SymbolTreeTableNode {
    pub name: String,
    pub symbols: String,
    #[serde(rename = "isBaseClass")]
    pub is_base_class: bool,
    #[serde(rename = "alignmentAndSize")]
    pub alignment_and_size: Vec<SymbolTreeTableAlignmentAndSize>,
    pub items: Vec<SymbolTreeTableItem>,
}

impl SymbolTreeTableNode {
    pub fn new(
        name: String,
        symbols: String,
        is_base_class: bool,
        alignment_and_size: Vec<SymbolTreeTableAlignmentAndSize>,
    ) -> Self {
        Self {
            name,
            symbols,
            is_base_class,
            alignment_and_size,
            items: vec![],
        }
    }
}

#[derive(Serialize)]
pub enum SymbolTreeTableItem {
    Field(SymbolTreeTableField),
    Hole(Vec<Option<String>>),
    EndPadding(Vec<Option<String>>),
    Warning(String),
}

#[derive(Serialize)]
pub struct SymbolTreeTableField {
    pub name: String,
    pub symbols: String,
    pub types: Vec<SymbolTreeTableFieldType>,
    pub lines: Vec<String>,
    #[serde(rename = "offsetAndSize")]
    pub offset_and_size: Vec<Option<SymbolTreeTableFieldOffsetAndSize>>,
}

impl SymbolTreeTableField {
    pub fn new(name: String, symbols: String) -> Self {
        Self {
            name,
            symbols,
            types: vec![],
            lines: vec![],
            offset_and_size: vec![],
        }
    }
}

#[derive(Serialize)]
pub struct SymbolTreeTableFieldType {
    pub name: String,
    pub symbols: String,
}

impl SymbolTreeTableFieldType {
    pub fn new(name: String, symbols: String) -> Self {
        Self { name, symbols }
    }
}

#[derive(Serialize)]
pub struct SymbolTreeTableFieldOffsetAndSize {
    pub offset: String,
    pub size: String,
}

impl SymbolTreeTableFieldOffsetAndSize {
    pub fn new(offset: String, size: String) -> Self {
        Self { offset, size }
    }
}

impl Default for SymbolTreeTable {
    fn default() -> Self {
        Self::new()
    }
}

impl SymbolTreeTable {
    pub fn new() -> Self {
        Self {
            node_set: SymbolGraphNodeSet::new(),
            platforms: vec![],
            rows: vec![],
            extra_syms: HashMap::new(),
        }
    }
}

/// Custom serializer so that the node_set information can be expressed on the
/// serialization of the nodes as a stringified symbol that can be looked up
/// rather than an integer identifier.  This makes the test snapshots more
/// useful and stable as well as letting any symbol lookup table be
/// transparently unioned with other similar maps.
impl Serialize for SymbolTreeTable {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut stt = serializer.serialize_struct("SymbolTreeTable", 2)?;
        stt.serialize_field(
            "jumprefs",
            &self.node_set.symbols_meta_to_jumpref_json_nomut(),
        )?;
        stt.serialize_field("platforms", &self.platforms)?;
        stt.serialize_field("rows", &self.rows)?;
        stt.end()
    }
}

/// The input and output of each pipeline segment
#[derive(Serialize)]
pub enum PipelineValues {
    IdentifierList(IdentifierList),
    SymbolList(SymbolList),
    SymbolCrossrefInfoList(SymbolCrossrefInfoList),
    SymbolGraphCollection(SymbolGraphCollection),
    JsonValue(JsonValue),
    JsonValueList(JsonValueList),
    JsonRecords(JsonRecords),
    FileMatches(FileMatches),
    TextMatches(TextMatches),
    HtmlExcerpts(HtmlExcerpts),
    FlattenedResultsBundle(FlattenedResultsBundle),
    GraphInput(GraphInput),
    GraphResultsBundle(GraphResultsBundle),
    TextFile(TextFile),
    BatchGroups(BatchGroups),
    SymbolTreeTableList(SymbolTreeTableList),
    /// A history grep's page (see `hyperblame::history_grep`).
    HistoryGrep(crate::hyperblame::history_grep::HistoryGrep),
    TokenHistory(TokenHistoryValue),
    TokenNames(TokenNamesValue),
    Void,
}

/// The tokens of the history's journals matching a query (see
/// `cmd_token_names`), as the `token-names:` view.
#[derive(Serialize)]
pub struct TokenNamesValue {
    pub query: String,
    pub how: crate::file_format::token_names::NameMatch,
    pub names: Vec<String>,
    /// Whether there were more than the limit.
    pub more: bool,
    /// Whether the tree has no token-name index (ex: no history).
    pub unsupported: bool,
}

/// What a token's history says about its removals (see `cmd_token_history`),
/// for compile-results to note, or as the `token-history:` view.
#[derive(Serialize)]
pub struct TokenHistoryValue {
    /// The token asked about.
    pub token: String,
    /// Its history, if it has one.
    pub history: Option<TokenHistory>,
    /// Whether the tree's server has no histories (ex: the tree has the
    /// classic line blame).
    pub unsupported: bool,
}

/// A list of (searchfox) identifiers.
#[derive(Serialize)]
pub struct IdentifierList {
    pub identifiers: Vec<Ustr>,
}

#[derive(Serialize)]
pub struct SymbolWithContext {
    pub symbol: Ustr,
    pub quality: SymbolQuality,
    pub from_identifier: Option<Ustr>,
}

/// A list of (searchfox) symbols.
#[derive(Serialize)]
pub struct SymbolList {
    pub symbols: Vec<SymbolWithContext>,
}

/// Metadata about how we got to this symbol from the root query.  Intended to
/// help in clustering and/or results ordering.
#[derive(Clone, Serialize)]
pub enum SymbolRelation {
    /// The symbol was directly queried for.
    Queried,
    /// This symbol is an override of the payload symbol (and was added via that
    /// symbol by following the "overriddenBy" downward edges).  The u32 is the
    /// distance.
    OverrideOf(Ustr, u32),
    /// This symbol was overridden by the payload symbol (and was added via that
    /// symbol by following the "overrides" upward edges).  The u32 is the
    /// distance.
    OverriddenBy(Ustr, u32),
    /// This symbol is in the same root override set of the payload symbol (and
    /// was added by following that symbol's "overrides" upward edges and then
    /// "overriddenBy" downward edges), but is a cousin rather than an ancestor
    /// or descendant in the graph.  The u32 is the number of steps to get to
    /// the common ancestor.
    CousinOverrideOf(Ustr, u32),
    /// This symbol is a subclass of the payload symbol (and was added via that
    /// symbol by following the "subclasses" downward edges).  The u32 is the
    /// distance.
    SubclassOf(Ustr, u32),
    /// This symbol is a superclass of the payload symbol (and was added via
    /// that symbol by following the "supers" upward edges).  The u32 is the
    /// distance.
    SuperclassOf(Ustr, u32),
    /// This symbol is a cousin class of the payload symbol (and was added via
    /// that symbol by following the "supers" upward edges and then "subclasses"
    /// downward edges) with a distance indicating the number of steps to get to
    /// the common ancestor.
    CousinClassOf(Ustr, u32),
}

/// Metadata about how likely we think it is that the user was actually looking
/// for this symbol; primarily intended to capture whether or not we got to this
/// symbol by prefix search on an identifier and how much was guessed so that we
/// can scale any speculative effort appropriately, especially during
/// incremental search.
#[derive(Clone, PartialEq, Eq, Serialize)]
pub enum SymbolQuality {
    /// The symbol was explicitly specified and not the result of identifier
    /// lookup.
    ExplicitSymbol,
    /// The identifier was explicitly specified without prefix search enabled.
    ExplicitIdentifier,
    /// We did identifier search and the identifier was an exact match, but this
    /// was done in a context where we prefix search is also performed and
    /// expected.  The difference from `ExplicitIdentifier` here is that it can
    /// make sense to be more limited in automatically expanding the scope of
    /// results.
    ExactIdentifier,
    /// We did identifier search and the prefix matched; the values are how many
    /// characters matched and how many additional characters are in the
    /// identifier beyond the match point.  The latter number should always be
    /// at least 1, as 0 would make this `ExactIdentifier`.
    IdentifierPrefix(u32, u32),
}

impl SymbolQuality {
    /// Compute a quality rank where lower values are higher quality / closer to
    /// what the user typed.
    pub fn numeric_rank(&self) -> u32 {
        match self {
            SymbolQuality::ExplicitSymbol => 0,
            SymbolQuality::ExplicitIdentifier => 1,
            SymbolQuality::ExactIdentifier => 2,
            SymbolQuality::IdentifierPrefix(_matched, extra) => 2 + extra,
        }
    }
}

impl PartialOrd for SymbolQuality {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SymbolQuality {
    fn cmp(&self, other: &Self) -> Ordering {
        let self_rank = self.numeric_rank();
        let other_rank = other.numeric_rank();
        self_rank.cmp(&other_rank)
    }
}

#[derive(Clone, Debug, Serialize)]
pub enum OverloadKind {
    /// There's just too many overrides!  This would happen for
    /// nsISupports::AddRef for example.
    Overrides,
    /// There's just too many subclasses!  This would happen for nsISupports for
    /// example.
    Subclasses,
    /// There's just too many callers!  This happens for mozilla::Runnable::Run
    /// for example when following the "uses" edges in traverse (and no other
    /// heuristics prevent considering the symbol when travelling up the
    /// override edge from the subclass), or for `abort` in mfbt/Assertions.h's
    /// macros.  A symbol's callers are the distinct callable contexts of its
    /// uses, and only the first `local_limit` of them are included; `exist` is
    /// how many contexts its uses have (callable or not).
    UsesCallers,
    FieldMemberUses,
    NodeLimit,
    DepthLimitOnFieldPointer,
    DepthLimitOnBindingSlot,
    DepthLimitOnOntologySlot,
    DepthLimitOnSubclass,
    DepthLimitOnSuper,
    DepthLimitOnOverrides,
    DepthLimitOnOverriddenBy,
    DepthLimitOnCallees,
    DepthLimitOnUses,
    DepthLimitOnFieldMemberUses,
}

/// Information about overloads encountered when processing some aspect of a
/// symbol.  We've had a history of being unclear when limits are hit, so the
/// goal here is to be able to explicitly convey when we're hitting limits and
/// ideally to make it possible for the UI to generate links that can help the
/// user take an informed action to re-run with the limit bypassed.  (Our
/// concern is not so much abuse as much as it is about helping provide
/// consistently fast results as a user types a query and that the user opts in
/// to multi-second results rather than stumbling upon them.)
///
/// This is not currently intended to be used for `compile-results`, but could
/// perhaps be adapted for that.
#[derive(Clone, Debug, Serialize)]
pub struct OverloadInfo {
    pub kind: OverloadKind,
    /// The symbol, if any, this overload is associated with beyond the owner
    /// of this record.  That is, if this overload is hanging off a symbol's
    /// data structure (ex: SymbolCrossrefInfo), this field will be None unless
    /// we are characterizing and edge to another symbol.  But if this overload
    /// is hanging off a generic container, we may include a symbol name for
    /// additional context.  It's possible we might report the same overload in
    /// both places, even!  Overloads are intended as a diagnostic and for
    /// human comprehension to know the results have been truncated; we don't
    /// have to have a perfectly efficient data structure.
    pub sym: Option<String>,
    pub pretty: Option<String>,
    /// How many results do we think exist?
    pub exist: u32,
    /// How many results did we include before giving up?  This can be zero or
    /// otherwise less than the `limit`.
    pub included: u32,
    /// If this was a limit on this specific piece of data, what was the limit?
    /// 0 means there was no local limit hit (not that there was no limit).
    pub local_limit: u32,
    /// If this was a limit across multiple pieces of data, what was the limit?
    /// 0 means there was no global limit hit (not that there was no limit).
    pub global_limit: u32,
}

bitflags! {
    /// Experimental/hacky set of flags to enable a single pipeline to hold a
    /// heterogeneous mixture of symbols and where these flags are what makes
    /// the difference.  There is no unifying concept for the flags; it's fine
    /// to pile random semantics into this.
    ///
    /// Being introduced explicitly for calls-between-{source,target} with the
    /// fuse-crossrefs junction merging normal crossref-lookup outputs at the
    /// junction and setting these flags.  This works with the existing
    /// search-identifiers/crossref-lookup sequence flow, and especially if we
    /// added more filtering to the resulting pipeline, but arguably the search/
    /// lookup could be a single op which could allow "crossref-lookup" to
    /// be run repeatedly in sequence with each step adding new infos with new
    /// flags.
    #[derive(Clone, Copy, Default, Serialize)]
    pub struct SymbolMetaFlags: u32 {
        /// Mark a symbol as an interesting point for calls to start in a
        /// calls-between diagram.
        const Source = 0b00000001;
        /// Mark a symbol as an interesting point for calls to end up in a calls
        /// between diagram.
        const Target = 0b00000010;
    }
}
/// A symbol and its cross-reference information.
#[derive(Serialize)]
pub struct SymbolCrossrefInfo {
    pub symbol: Ustr,
    pub crossref_info: CrossrefData,
    pub relation: SymbolRelation,
    pub quality: SymbolQuality,
    /// Any overloads encountered when processing this symbol.
    pub overloads_hit: Vec<OverloadInfo>,
    #[serde(rename = "type", skip_serializing_if = "SymbolMetaFlags::is_empty")]
    pub flags: SymbolMetaFlags,
    /// Its pretty name if it has no structured record (`meta`) and its
    /// symbol isn't a name, from its jumpref (see `fallback_pretty`): ex: an
    /// implicit constructor's, which its uses' records name but no record
    /// defines, or a macro's.  (Not in the pipeline's JSON, which has the
    /// jumpref.)
    #[serde(skip)]
    pub fallback_pretty: Option<Ustr>,
}

impl SymbolCrossrefInfo {
    /// Return the pretty identifier for this symbol from its "meta" "pretty"
    /// field, else its `fallback_pretty`, falling back to the symbol name if
    /// we don't have a pretty name (ex: `Uses (_ZN23nsICloneableInputStreamC1Ev)`
    /// as a query's results' heading, for nsICloneableInputStream's implicit
    /// constructor, or `Uses (M_535b75830d291d76)`, for MOZ_CRASH, before
    /// `fallback_pretty`).
    pub fn get_pretty(&self) -> Ustr {
        if let Some(s) = self.crossref_info.meta.as_ref().map(|meta| meta.pretty) {
            s
        } else if let Some(s) = self.fallback_pretty {
            s
        } else {
            self.symbol
        }
    }

    pub fn get_method_symbols(&self) -> Option<Vec<Ustr>> {
        if let Some(arr) = self.crossref_info.meta.as_ref().map(|meta| &meta.methods) {
            if arr.is_empty() {
                return None;
            }
            Some(arr.iter().map(|v| v.sym).collect())
        } else {
            None
        }
    }
}

/// Whether a symbol is a C or C++ one which isn't a name (see the clang
/// plugin's `getMangledName` and its macros' symbols): a mangled one
/// (`_Z...`); a macro's (`M_` and its definition's location's hash); a local
/// variable's (`V_...`), a `main` function's (`MF_...`) or a lambda's
/// (`L_...`), by their locations; or an anonymous type's, typedef's or
/// namespace's (`T_`, `TA_` or `NS_` and its location's hash).  Unlike other
/// languages' symbols, which are their names or nearly (ex: JS's `#name`),
/// or other C++ symbols, which have their qualified names (ex:
/// `T_mozilla::dom::Element`).
pub fn is_unnamed_cpp_symbol(symbol: &str) -> bool {
    let location_hash =
        |rest: &str| rest.len() == 16 && rest.bytes().all(|b| b.is_ascii_hexdigit());
    ["_Z", "M_", "V_", "MF_", "L_"]
        .iter()
        .any(|prefix| symbol.starts_with(prefix))
        || ["T_", "TA_", "NS_"]
            .iter()
            .any(|prefix| symbol.strip_prefix(prefix).is_some_and(location_hash))
}

/// A symbol's pretty name for its `SymbolCrossrefInfo::fallback_pretty`, if
/// its crossref data (`info`) has no structured record and it isn't a name
/// (see `is_unnamed_cpp_symbol`): its jumpref's, which crossref names by its
/// records (see `JumprefData::pretty`), unless that's empty or the symbol
/// itself.
pub async fn fallback_pretty(
    server: &(dyn AbstractServer + Send + Sync),
    symbol: &str,
    info: &CrossrefData,
) -> Result<Option<Ustr>> {
    if info.meta.is_some() || !is_unnamed_cpp_symbol(symbol) {
        return Ok(None);
    }
    Ok(server
        .jumpref_lookup(symbol)
        .await?
        .map(|jumpref| jumpref.pretty)
        .filter(|pretty| !pretty.is_empty() && pretty.as_str() != symbol))
}

/// A list of `SymbolCrossrefInfo`s plus a list of any unknown symbols provided
/// to the input.
#[derive(Serialize)]
pub struct SymbolCrossrefInfoList {
    pub symbol_crossref_infos: Vec<SymbolCrossrefInfo>,
    pub unknown_symbols: Vec<Ustr>,
}

/// router.py-style mozsearch compiled results that has top-level path-kind
/// (normal/test/generated) result clusters, where each cluster has file names /
/// paths and line hits grouped by symbol-with-kind and by file name/path
/// beneath that.
///
/// Line results can contain raw source text or HTML-rendered excerpts if
/// augmented by the `show-html` command.
#[derive(Serialize)]
pub struct FlattenedResultsBundle {
    pub path_kind_results: Vec<FlattenedPathKindGroupResults>,
    pub content_type: String,
    /// The limits the results hit (ex: "result count limit"), so that there
    /// may be more results (see `cmd_compile_results`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub limits_hit: Vec<String>,
    /// The fulltext search's pattern, if there was one, whose matches the
    /// excerpts mark (see `ingest_html_lines`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_pattern: Option<TextPattern>,
    /// The history digests of the files of the file name matches (see
    /// `file_format::recency::FileRecency`), by path.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub file_recency: BTreeMap<Ustr, Recency>,
    /// What the history says about the removals of the token searched for,
    /// if they removed more of its instances than the results have (see
    /// `cmd_compile_results`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_history: Option<TokenHistory>,
    /// The text search's captured values, tallied, if it asked for that
    /// (see `cmd_compile_results::Tally`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tally: Option<super::cmd_compile_results::Tally>,
    /// The groups' relations which the results leave out at first (see
    /// `ResultRelation`), if they have several.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub relation_excluded: Vec<ResultRelation>,
    /// The queried methods' override hierarchy and the queried classes'
    /// inheritance hierarchy, if the results have more of them than those.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overview: Option<ResultsOverview>,
    /// What the results of a `leftovers:` query are (see `cmd_leftovers`):
    /// where a name is left as of a revision, and how many of its instances
    /// there are then.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leftovers: Option<super::cmd_leftovers::LeftoversNote>,
}

impl FlattenedResultsBundle {
    /// All of the line spans.
    pub fn line_spans(&self) -> impl Iterator<Item = &FlattenedLineSpan> {
        self.path_kind_results.iter().flat_map(|path_kind_group| {
            path_kind_group.kind_groups.iter().flat_map(|kind_group| {
                kind_group
                    .by_file
                    .iter()
                    .flat_map(|file| file.line_spans.iter())
            })
        })
    }

    pub fn line_spans_mut(&mut self) -> impl Iterator<Item = &mut FlattenedLineSpan> {
        self.path_kind_results
            .iter_mut()
            .flat_map(|path_kind_group| {
                path_kind_group
                    .kind_groups
                    .iter_mut()
                    .flat_map(|kind_group| {
                        kind_group
                            .by_file
                            .iter_mut()
                            .flat_map(|file| file.line_spans.iter_mut())
                    })
            })
    }

    pub fn compute_path_line_sets(&self, before: u32, after: u32) -> UstrMap<HashSet<u32>> {
        let mut path_line_sets = UstrMap::default();
        for path_kind_group in &self.path_kind_results {
            path_kind_group.accumulate_path_line_sets(&mut path_line_sets, before, after);
        }
        path_line_sets
    }

    /// Make the line spans' contents the rows of their lines (and context),
    /// with their hits and the fulltext search's other matches marked (see
    /// `highlight`).
    pub fn ingest_html_lines(
        &mut self,
        path_line_contents: &UstrMap<HashMap<u32, String>>,
        before: u32,
        after: u32,
    ) {
        self.content_type = "text/html".to_string();
        let pattern = self.text_pattern.as_ref().and_then(TextPattern::regex);
        for path_kind_group in &mut self.path_kind_results {
            path_kind_group.ingest_html_lines(path_line_contents, before, after, pattern.as_ref());
        }
    }

    /// For HTML pages of the results (see query_results/line_span.liquid), put
    /// the "// found in CONTEXT #if CONDITION" of each of the line spans whose
    /// contents are HTML rows (see `ingest_html_lines`) at the end of its key
    /// line's code, like `/search/`, rather than under the rows, and clear its
    /// context and conditionals.
    pub fn inline_contexts(&mut self) {
        if self.content_type != "text/html" {
            return;
        }
        for path_kind_group in &mut self.path_kind_results {
            for kind_group in &mut path_kind_group.kind_groups {
                for file in &mut kind_group.by_file {
                    for span in &mut file.line_spans {
                        span.inline_context();
                    }
                }
            }
        }
    }

    /// For HTML pages of the results whose digests are known (see
    /// `file_format::recency`), give each row (see `ingest_html_lines`) a cell
    /// before its line number with the blot of its result's digest, if it's
    /// the result's key line, or nothing.
    pub fn add_recency_cells(&mut self) {
        if self.content_type != "text/html" || !self.line_spans().any(|span| span.recency.is_some())
        {
            return;
        }
        const ROW: &str = r#"<div role="row" id="line-"#;
        const LINE_NUMBER: &str = r#"<a role="cell" class="query-line-number""#;
        for span in self.line_spans_mut() {
            let mut cells = String::with_capacity(span.contents.len() + 256);
            let mut rest = span.contents.as_str();
            while let Some(row) = rest.find(ROW) {
                let after = &rest[row + ROW.len()..];
                let line: Option<u32> = after.split('"').next().and_then(|n| n.parse().ok());
                let Some(cell) = after.find(LINE_NUMBER) else {
                    break;
                };
                let at = row + ROW.len() + cell;
                cells.push_str(&rest[..at]);
                let key = line == Some(span.key_line);
                cells.push_str(&blot_cell(
                    span.recency.as_ref().filter(|_| key),
                    span.recency_label.as_deref(),
                ));
                rest = &rest[at..];
            }
            cells.push_str(rest);
            span.contents = cells;
        }
    }

    /// For HTML pages of the results, make the line numbers of the rows (see
    /// `ingest_html_lines`) links to their lines in the files, like
    /// `/search/`'s, rather than the source listings' line numbers (which
    /// code-highlighter.js would select, as if the page were the file).  In a
    /// try push's context (`rev`, the head of its rebased stack), they're the
    /// head's lines.  The lines of a spec tree's files with rendered views
    /// (`rendered`, of a file's tree and path, its lines' URLs' template, with
    /// "{}" for the line; see `format::rendered_line_template`), ex: a spec's
    /// source, are their blocks in their rendered views, where the file's
    /// heading still goes to the source listing.
    pub fn link_line_numbers(
        &mut self,
        tree: &str,
        rev: Option<&str>,
        rendered: &dyn Fn(&str, &str) -> Option<String>,
    ) {
        if self.content_type != "text/html" {
            return;
        }
        for path_kind_group in &mut self.path_kind_results {
            for kind_group in &mut path_kind_group.kind_groups {
                for file in &mut kind_group.by_file {
                    let file_tree = file.tree.as_deref().unwrap_or(tree);
                    // (A file of another revision's, its lines there.)
                    let rev = file.rev.as_deref().or(rev);
                    let href = match rev.filter(|_| file.tree.is_none()) {
                        Some(rev) => {
                            format!("/{}/rev/{}/{}", file_tree, rev, url_encode_path(&file.file))
                        }
                        None => format!("/{}/source/{}", file_tree, url_encode_path(&file.file)),
                    };
                    let rendered_href = match rev.filter(|_| file.tree.is_none()) {
                        Some(_) => None,
                        None => rendered(file_tree, &file.file),
                    };
                    for span in &mut file.line_spans {
                        span.contents = linked_rows(&span.contents, &|line| match &rendered_href {
                            Some(template) => {
                                rendered_line_link(&template.replace("{}", line), line)
                            }
                            None => format!(
                                r#"<a role="cell" class="query-line-number" href="{}#{}">{}</a>"#,
                                href, line, line
                            ),
                        });
                    }
                }
            }
        }
    }

    /// For HTML pages of the results, the lines of a spec tree's files which
    /// the index has excerpts of (`excerpts`, of a file's tree and path and
    /// its lines: for each, the URL of the line in its rendered view, its
    /// block's first line, and the block's HTML, if it has it; see
    /// `format::spec_excerpts`) show their rendered blocks, the line numbers
    /// linking to the lines in the views, and their hits' texts highlighted
    /// where the blocks have them (see `mark_texts`), with their source lines
    /// under them, collapsed (whose line numbers link to the source listing).
    /// A file's spans in a block it shows already say so.  (Not in a try
    /// push's context, `rev`, whose files the excerpts aren't of.)  Before
    /// `link_line_numbers`, which links the others' line numbers.
    pub fn add_rendered_excerpts(
        &mut self,
        tree: &str,
        rev: Option<&str>,
        excerpts: &dyn Fn(&str, &str, &[u32]) -> Vec<Option<crate::format::SpecExcerpt>>,
    ) {
        if self.content_type != "text/html" {
            return;
        }
        for path_kind_group in &mut self.path_kind_results {
            for kind_group in &mut path_kind_group.kind_groups {
                for file in &mut kind_group.by_file {
                    if (rev.is_some() || file.rev.is_some()) && file.tree.is_none() {
                        continue;
                    }
                    let file_tree = file.tree.as_deref().unwrap_or(tree);
                    let lines: Vec<u32> =
                        file.line_spans.iter().map(|span| span.key_line).collect();
                    let found = excerpts(file_tree, &file.file, &lines);
                    let source = format!("/{}/source/{}", file_tree, url_encode_path(&file.file));
                    let mut shown = HashSet::new();
                    for (span, found) in file.line_spans.iter_mut().zip(found) {
                        let Some(crate::format::SpecExcerpt {
                            url,
                            first,
                            html,
                            context,
                        }) = found
                        else {
                            continue;
                        };
                        if span.contents.is_empty() {
                            continue;
                        }
                        let line = span.key_line.to_string();
                        let link = rendered_line_link(&url, &line);
                        // (Where it is, its section and its algorithm's
                        // step, above it, as a source line's "found in".)
                        let block = match shown.insert(first) {
                            true => format!(
                                r#"<div role="cell" class="rd-excerpt-block rendered-doc rendered-spec">{}{}</div>"#,
                                context.map_or(String::new(), |context| format!(
                                    r#"<div class="rd-excerpt-context result-context">// found in {}</div>"#,
                                    context
                                )),
                                // (By where its spans' text is in its
                                // source, or else by the hits' texts.)
                                mark_hit_positions(&html, span.key_line, &span_hit_columns(span))
                                    .unwrap_or_else(|| mark_texts(&html, &span_hit_texts(span)))
                            ),
                            false => r#"<div role="cell" class="rd-excerpt-note">In the rendered block above.</div>"#
                                .to_string(),
                        };
                        let rows = linked_rows(&span.contents, &|line| {
                            format!(
                                r#"<a role="cell" class="query-line-number" href="{}#{}">{}</a>"#,
                                source, line, line
                            )
                        });
                        span.contents = format!(
                            r#"<div role="row" class="rd-excerpt">{}{}</div><details class="rd-excerpt-source"><summary>Its source</summary>{}</details>"#,
                            link, block, rows
                        );
                    }
                }
            }
        }
    }
}

/// A row's line number cell's prefix (see `ingest_html_lines`), before its
/// line number and `"></div>`.
const LINE_NUMBER: &str = r#"<div role="cell" class="line-number" data-line-number=""#;

/// `contents`' rows (see `ingest_html_lines`) with their line numbers' cells
/// `link`'s HTML of their line numbers.
fn linked_rows(contents: &str, link: &dyn Fn(&str) -> String) -> String {
    let mut linked = String::with_capacity(contents.len() + 256);
    let mut rest = contents;
    while let Some(start) = rest.find(LINE_NUMBER) {
        let after = &rest[start + LINE_NUMBER.len()..];
        let digits = after.find(|c: char| !c.is_ascii_digit()).unwrap_or(0);
        let Some(tail) = after[digits..].strip_prefix(r#""></div>"#) else {
            linked.push_str(&rest[..start + LINE_NUMBER.len()]);
            rest = after;
            continue;
        };
        linked.push_str(&rest[..start]);
        linked.push_str(&link(&after[..digits]));
        rest = tail;
    }
    linked.push_str(rest);
    linked
}

/// A line number's link to its line in a rendered view.
fn rendered_line_link(url: &str, line: &str) -> String {
    format!(
        r#"<a role="cell" class="query-line-number query-line-rendered" href="{}" title="Line {} of the source, in the rendered view">{}</a>"#,
        url, line, line
    )
}

/// The texts of a span's hits and the search's other matches, as its rows
/// mark them (see `highlight::highlight_row`: on its key line, and a
/// multi-line match's later lines).
fn span_hit_texts(span: &FlattenedLineSpan) -> Vec<String> {
    static MARK: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"<mark class="query-(?:hit|match)[^"]*">([^<]*)</mark>"#).unwrap()
    });
    let mut texts: Vec<String> = MARK
        .captures_iter(&span.contents)
        .map(|captures| {
            captures[1]
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&quot;", "\"")
                .replace("&#39;", "'")
                .replace("&amp;", "&")
                .trim()
                .to_string()
        })
        .filter(|hit| hit.chars().count() >= 2)
        .collect();
    texts.sort();
    texts.dedup();
    texts
}

/// The text of a span's key line (see `ingest_html_lines`'s rows): its row's
/// code without its tags, before its "found in" context.
fn key_line_text(span: &FlattenedLineSpan) -> Option<String> {
    let marker = format!(r#"{}{}"></div>"#, LINE_NUMBER, span.key_line);
    let row = &span.contents[span.contents.find(&marker)? + marker.len()..];
    let row = &row[row.find("<code")?..];
    let row = &row[row.find('>')? + 1..];
    let end = [
        row.find(r#"<span class="result-context">"#),
        row.find("</code>"),
    ]
    .into_iter()
    .flatten()
    .min()
    .unwrap_or(row.len());
    Some(crate::cmd_pipeline::highlight::html_text(&row[..end]))
}

/// A span's hits' columns in its key line (`FlattenedLineSpan::hits`, byte
/// ranges without its leading whitespace), in UTF-16 code units from its
/// start, as rendered docs' spans say where their text is in their source
/// lines (`data-c`; see `rendered_docs::Writer::text`).
fn span_hit_columns(span: &FlattenedLineSpan) -> Vec<(usize, usize)> {
    let Some(text) = key_line_text(span) else {
        return vec![];
    };
    let indent = text.len() - text.trim_start().len();
    let utf16 = |s: &str| s.encode_utf16().count();
    span.hits
        .iter()
        .filter_map(|&(start, end)| {
            let (start, end) = (indent + start as usize, indent + end as usize);
            (start < end
                && end <= text.len()
                && text.is_char_boundary(start)
                && text.is_char_boundary(end))
            .then(|| (utf16(&text[..start]), utf16(&text[..end])))
        })
        .collect()
}

/// `html` (a rendered block) with the text of its spans from its source's
/// line `line` which the hits' columns (`hits`; see `span_hit_columns`)
/// cover marked (`rd-excerpt-hit`), by where the spans say their text is
/// (`data-l`, `data-c`, and `data-n` if its length there isn't its text's):
/// the part of a span's text a hit covers, or all of it if its text isn't
/// its source's (ex: Bikeshed's `{{FileSystemFileHandle/getFile()}}`, whose
/// rendered text, `getFile()`, the hit's text doesn't find; asuth,
/// 2026-12-15).  None if it marks nothing.
fn mark_hit_positions(html: &str, line: u32, hits: &[(usize, usize)]) -> Option<String> {
    static SPAN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r#"<span data-l="(\d+)" data-c="(\d+)"(?: data-n="(\d+)")?>([^<]*)</span>"#,
        )
        .unwrap()
    });
    if hits.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(html.len() + 64);
    let mut last = 0;
    let mut marked = false;
    for captures in SPAN.captures_iter(html) {
        let whole = captures.get(0).unwrap();
        if captures[1].parse::<u32>().ok() != Some(line) {
            continue;
        }
        let Ok(col) = captures[2].parse::<usize>() else {
            continue;
        };
        let text = crate::cmd_pipeline::highlight::html_text(&captures[4]);
        let verbatim = captures.get(3).is_none();
        let len = match captures.get(3) {
            Some(n) => n.as_str().parse::<usize>().unwrap_or(0),
            None => text.encode_utf16().count(),
        };
        let Some(&(start, end)) = hits
            .iter()
            .find(|&&(start, end)| start < col + len && col < end)
        else {
            continue;
        };
        // (The covered part of the text, by its UTF-16 offsets, if the text is
        // its source's; else all of it.)
        let (from, to) = match verbatim {
            true => (start.saturating_sub(col), (end - col).min(len)),
            false => (0, text.encode_utf16().count()),
        };
        let mut offset = 0;
        let (mut before, mut inside, mut after) = (String::new(), String::new(), String::new());
        for c in text.chars() {
            match offset {
                o if o < from => before.push(c),
                o if o < to => inside.push(c),
                _ => after.push(c),
            }
            offset += c.len_utf16();
        }
        out.push_str(&html[last..whole.start()]);
        out.push_str(&format!(
            r#"<span data-l="{}" data-c="{}"{}>{}<mark class="rd-excerpt-hit">{}</mark>{}</span>"#,
            &captures[1],
            &captures[2],
            captures
                .get(3)
                .map_or(String::new(), |n| format!(r#" data-n="{}""#, n.as_str())),
            crate::rendered_docs::escape(&before),
            crate::rendered_docs::escape(&inside),
            crate::rendered_docs::escape(&after),
        ));
        last = whole.end();
        marked = true;
    }
    if !marked {
        return None;
    }
    out.push_str(&html[last..]);
    Some(out)
}

/// `html` with the occurrences of `texts` (ignoring ASCII case) in its text
/// marked (`rd-excerpt-hit`), those within an element's text (not across
/// elements' tags).
fn mark_texts(html: &str, texts: &[String]) -> String {
    if texts.is_empty() {
        return html.to_string();
    }
    // (As the HTML has them, escaped.)
    let needles: Vec<String> = texts
        .iter()
        .map(|text| {
            text.replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
                .to_ascii_lowercase()
        })
        .collect();
    let mut out = String::with_capacity(html.len() + 64);
    let mut rest = html;
    while !rest.is_empty() {
        // (A tag, as it is, to its `>` outside its attributes' quoted values,
        // which can have `>`s.)
        if rest.starts_with('<') {
            let mut quote = None;
            let end = rest
                .char_indices()
                .find(|&(_, c)| match quote {
                    Some(q) => {
                        if c == q {
                            quote = None;
                        }
                        false
                    }
                    None if c == '"' || c == '\'' => {
                        quote = Some(c);
                        false
                    }
                    None => c == '>',
                })
                .map_or(rest.len(), |(i, _)| i + 1);
            out.push_str(&rest[..end]);
            rest = &rest[end..];
            continue;
        }
        let end = rest.find('<').unwrap_or(rest.len());
        let text = &rest[..end];
        let lower = text.to_ascii_lowercase();
        let mut at = 0;
        while at < text.len() {
            let found = needles
                .iter()
                .filter_map(|needle| {
                    lower[at..]
                        .find(needle.as_str())
                        .map(|i| (at + i, needle.len()))
                })
                .min();
            let Some((start, len)) = found else {
                break;
            };
            out.push_str(&text[at..start]);
            out.push_str(r#"<mark class="rd-excerpt-hit">"#);
            out.push_str(&text[start..start + len]);
            out.push_str("</mark>");
            at = start + len;
        }
        out.push_str(&text[at..]);
        rest = &rest[end..];
    }
    out
}

#[derive(Serialize)]
pub struct FlattenedPathKindGroupResults {
    pub path_kind: Ustr,
    pub file_names: Vec<Ustr>,
    pub kind_groups: Vec<FlattenedKindGroupResults>,
}

impl FlattenedPathKindGroupResults {
    pub fn accumulate_path_line_sets(
        &self,
        path_line_sets: &mut UstrMap<HashSet<u32>>,
        before: u32,
        after: u32,
    ) {
        for kind_group in &self.kind_groups {
            kind_group.accumulate_path_line_sets(path_line_sets, before, after);
        }
    }

    pub fn ingest_html_lines(
        &mut self,
        path_line_contents: &UstrMap<HashMap<u32, String>>,
        before: u32,
        after: u32,
        pattern: Option<&regex::Regex>,
    ) {
        for kind_group in &mut self.kind_groups {
            kind_group.ingest_html_lines(path_line_contents, before, after, pattern);
        }
    }
}

#[derive(Serialize)]
pub enum ResultFacetKind {
    /// We're faceting based on the relationship of symbols to the root symbol.
    SymbolByRelation,
    /// We're faceting based on the path of the definition for the symbol.
    PathByPath,
    /// We're faceting paths by their path kind (ex: "test"), whose groups are
    /// named by the kind.
    PathByKind,
    /// We're faceting paths by their subsystem (ex: "Firefox/Sidebar"), whose
    /// groups are "Product/" and "Product/Component".
    PathBySubsystem,
    /// We're faceting paths by their file type (ex: "C/C++"), whose groups
    /// are "Type:" and "Type:.extension"; see `facets::file_type`.
    PathByType,
    /// We're faceting paths by the platform families whose builds analyzed or
    /// packaged them, if only some did (ex: "android+ios"), else "any"; see
    /// `ConcisePerFileInfo::platforms`.
    PathByPlatform,
}

/// A context-sensitive facet for results.  Facets are only created when
/// multiple usefully sized groups would exist for the facet.  If there would
/// only be a single group, or there would be N groups for N results, then the
/// facet would not be useful and will not be emitted.
#[derive(Serialize)]
pub struct ResultFacetRoot {
    /// Terse human-readable explanation of the facet for UI display.
    pub label: String,
    pub kind: ResultFacetKind,
    pub groups: Vec<ResultFacetGroup>,
}

/// Hierarchical faceting group that gets nested inside a `ResultFacetRoot`.
#[derive(Serialize)]
pub struct ResultFacetGroup {
    /// Terse human-readable explanation of the facet for UI display.
    pub label: String,
    pub values: Vec<Ustr>,
    pub nested_groups: Vec<ResultFacetGroup>,
    /// The number of hits for this group, inclusive of nested groups.  This
    /// value should be equal to the sum of all of the nested_groups' counts if
    /// there are any nested groups.
    pub count: u32,
}

#[derive(Clone, PartialEq, PartialOrd, Eq, Ord, Serialize)]
pub enum PresentationKind {
    // We don't give "Files" a kind because they don't look like path hit-lists.
    IDL,
    IDLPartial,
    Definitions,
    // Documentation of the symbol, just after its definitions, and references
    // to it from documentation (or to its documentation), just before its uses;
    // see `AnalysisKind::DocDef`.
    DocDefinitions,
    Declarations,
    // Glean metrics' definitions, and type aliases (ex: typedefs), in
    // router.py's order.
    Glean,
    Aliases,
    Assignments,
    DocUses,
    Uses,
    // Forward declarations (ex: `class Foo;`) are the least interesting
    // semantic results, so they're after the others (and the first of them to
    // go at the limits), and collapsed on the page, but still ahead of the
    // textual occurrences, which their tokens keep their lines out of.
    ForwardDeclarations,
    // We do give textual occurrences a kind because they are path hit-lists.
    TextualOccurrences,
    // A `leftovers:` query's results, by their tokens' classes (see
    // `cmd_leftovers`): in code, comments, strings, and plain text.
    LeftoverCode,
    LeftoverComments,
    LeftoverStrings,
    LeftoverText,
}

#[derive(Serialize)]
pub struct FlattenedKindGroupResults {
    pub kind: PresentationKind,
    pub pretty: Ustr,
    /// How its symbols relate to the queried ones, if the results have
    /// several relations (see `ResultRelation`); its lines' "relation" facet.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relation: Option<ResultRelation>,
    pub facets: Vec<ResultFacetRoot>,
    pub by_file: Vec<FlattenedResultsByFile>,
}

/// How a group of results' symbols relate to the queried ones, by their
/// methods' override hierarchy (see `cmd_crossref_expand`), in the results'
/// order (see `cmd_compile_results::QualKindDescriptor`): the queried
/// symbols themselves; the uses of the methods they override, which could be
/// calls of theirs (virtual ones; but not of a method overridden by too many
/// to follow, ex: `nsISupports::AddRef`, whose uses aren't in the results);
/// those methods themselves (their definitions and declarations, and their
/// uses in the hierarchy's methods, which are calls of them from their
/// overrides, super calls); the methods overriding them; and their cousins
/// (the other overrides of the methods they override, and those's
/// overrides).  The results show only
/// the first two at first; see `FlattenedResultsBundle::relation_excluded`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ResultRelation {
    #[serde(rename = "self")]
    Queried,
    VirtualUses,
    Overridden,
    Overrides,
    Cousins,
}

impl ResultRelation {
    /// Its facet value's name.
    pub fn name(self) -> &'static str {
        match self {
            ResultRelation::Queried => "Itself",
            ResultRelation::VirtualUses => "Possible virtual calls",
            ResultRelation::Overridden => "What it overrides",
            ResultRelation::Overrides => "Its overrides",
            ResultRelation::Cousins => "Cousin overrides",
        }
    }

    /// Its facet value's tooltip.
    pub fn title(self) -> &'static str {
        match self {
            ResultRelation::Queried => "The queried symbols' own results",
            ResultRelation::VirtualUses => {
                "The uses of the methods it overrides, which could be calls of it (virtual ones)"
            }
            ResultRelation::Overridden => {
                "The definitions and declarations of the methods it overrides, and the calls of them from their overrides (super calls)"
            }
            ResultRelation::Overrides => "The methods overriding it, and their results",
            ResultRelation::Cousins => {
                "The other overrides of the methods it overrides (and theirs), and their results"
            }
        }
    }

    /// Its facet value (as serialized).
    pub fn key(self) -> &'static str {
        match self {
            ResultRelation::Queried => "self",
            ResultRelation::VirtualUses => "virtual-uses",
            ResultRelation::Overridden => "overridden",
            ResultRelation::Overrides => "overrides",
            ResultRelation::Cousins => "cousins",
        }
    }
}

/// The override hierarchy of the queried methods, and the inheritance
/// hierarchy of the queried classes (see `FlattenedResultsBundle::overview`):
/// the methods and classes `crossref-expand` found, how they relate to the
/// queried ones, which of the others each overrides or inherits from, and how
/// many results of each kind each has, for an overview of what the results
/// are of, and of what they leave out at first (a method's), or don't have (a
/// class's, as a class's relatives' results aren't the queried one's).
#[derive(Serialize)]
pub struct ResultsOverview {
    pub nodes: Vec<OverviewNode>,
}

/// How an overview's method or class relates to the queried ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum OverviewRelation {
    /// One of the queried symbols.
    #[serde(rename = "self")]
    Queried,
    /// A method they override (`SymbolRelation::OverriddenBy`, whose results
    /// are `ResultRelation::Overridden`'s and `VirtualUses`'), or a
    /// superclass (`SuperclassOf`); and theirs.
    #[serde(rename = "ancestor")]
    Ancestor,
    /// One of their overrides (`OverrideOf`, `ResultRelation::Overrides`), or
    /// subclasses (`SubclassOf`); and theirs.
    #[serde(rename = "descendant")]
    Descendant,
    /// Another override of an ancestor (`CousinOverrideOf`,
    /// `ResultRelation::Cousins`), or another subclass of one
    /// (`CousinClassOf`); and theirs.
    #[serde(rename = "cousin")]
    Cousin,
}

#[derive(Serialize)]
pub struct OverviewNode {
    pub sym: Ustr,
    pub pretty: Ustr,
    pub relation: OverviewRelation,
    /// Whether it's a class (of a queried class's hierarchy) rather than a
    /// method.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub class: bool,
    /// The other nodes it overrides (a method), or its superclasses among
    /// them (a class).
    pub parents: Vec<Ustr>,
    /// Its definitions', declarations' and uses' lines, and how many of its
    /// uses are in the hierarchy's methods (calls from its overrides; see
    /// `ResultRelation`).
    pub definitions: u32,
    pub declarations: u32,
    pub uses: u32,
    pub super_calls: u32,
    /// How many methods override it (or classes subclass it), if too many
    /// for the results to have them (`crossref-expand`'s local limit; see
    /// `OverloadKind::Overrides` and `Subclasses`); a method's uses then
    /// aren't in the results, as they could be calls of any of them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub too_many: Option<u32>,
    /// How many override it (or subclass it), if `crossref-expand` didn't
    /// follow them for its limit on all of the symbols it follows (whose uses
    /// are still in the results, as they could be calls of the queried ones
    /// as much as without).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub over_budget: Option<u32>,
}

impl FlattenedKindGroupResults {
    pub fn accumulate_path_line_sets(
        &self,
        path_line_sets: &mut UstrMap<HashSet<u32>>,
        before: u32,
        after: u32,
    ) {
        for by_file in &self.by_file {
            by_file.accumulate_path_line_sets(path_line_sets, before, after);
        }
    }

    pub fn ingest_html_lines(
        &mut self,
        path_line_contents: &UstrMap<HashMap<u32, String>>,
        before: u32,
        after: u32,
        pattern: Option<&regex::Regex>,
    ) {
        for by_file in &mut self.by_file {
            by_file.ingest_html_lines(path_line_contents, before, after, pattern);
        }
    }
}

#[derive(Serialize)]
pub struct FlattenedResultsByFile {
    pub file: Ustr,
    pub line_spans: Vec<FlattenedLineSpan>,
    /// The tree whose file it is, if it's a linked tree's (see
    /// `CrossrefData::add_linked`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tree: Option<Ustr>,
    /// The revision whose file it is, if its lines aren't the indexed
    /// revision's (ex: a `leftovers:` query's; see `cmd_leftovers`), which
    /// its heading and line numbers link to (see `link_line_numbers`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rev: Option<Ustr>,
}

/// The key of a file's lines (in `compute_path_line_sets`, and for
/// `fetch_html_lines`): its path, or a linked tree's file's tree and path,
/// separated by a NUL (see `split_file_key`).
pub fn file_key(tree: Option<Ustr>, path: Ustr) -> Ustr {
    match tree {
        Some(tree) => ustr(&format!("{}\0{}", tree, path)),
        None => path,
    }
}

/// A file key's tree, if it's a linked tree's file, and path.
pub fn split_file_key(key: &str) -> (Option<&str>, &str) {
    match key.split_once('\0') {
        Some((tree, path)) => (Some(tree), path),
        None => (None, key),
    }
}

impl FlattenedResultsByFile {
    pub fn key(&self) -> Ustr {
        file_key(self.tree, self.file)
    }

    pub fn accumulate_path_line_sets(
        &self,
        path_line_sets: &mut UstrMap<HashSet<u32>>,
        before: u32,
        after: u32,
    ) {
        let line_set = path_line_sets.entry(self.key()).or_default();
        for span in &self.line_spans {
            let range = span.expand_range_in_isolation(before, after);
            for line in range.0..=range.1 {
                line_set.insert(line);
            }
        }
    }

    pub fn ingest_html_lines(
        &mut self,
        path_line_contents: &UstrMap<HashMap<u32, String>>,
        before: u32,
        after: u32,
        pattern: Option<&regex::Regex>,
    ) {
        if let Some(file_contents) = path_line_contents.get(&self.key()) {
            let mut highest_line: u32 = 0;
            // Each span stops before the next starts, so a span the next one
            // starts on the same line as (ex: several results on one line) is
            // left without lines, and would only be its "// found in", so it
            // goes (once it's emptied; rows are never empty).
            for i_span in 0..self.line_spans.len() {
                let (mut this_start, mut this_end) =
                    self.line_spans[i_span].expand_range_in_isolation(before, after);
                // adjust to avoid overlapping the prior span.
                if this_start <= highest_line {
                    this_start = highest_line + 1;
                }
                // avoid bumping into the next span if there is one
                if i_span < self.line_spans.len() - 1 {
                    let next_start = self.line_spans[i_span + 1].line_range.0;
                    if this_end >= next_start {
                        this_end = next_start - 1;
                    }
                }

                let span = &mut self.line_spans[i_span];
                let mut lines = vec![];
                for line in this_start..=this_end {
                    if let Some(content) = file_contents.get(&line) {
                        lines.push(if line == span.key_line {
                            highlight_row(content, &span.hits, &span.contents, pattern)
                        } else {
                            // (A multi-line match's later lines' parts.)
                            let hits: Vec<(u32, u32)> = span
                                .more_hits
                                .iter()
                                .filter(|(hit_line, _, _)| *hit_line == line)
                                .map(|&(_, start, end)| (start, end))
                                .collect();
                            highlight_row(content, &hits, "", pattern)
                        });
                    }
                }
                if lines.is_empty() {
                    span.contents.clear();
                    continue;
                }
                // this_end was aspirational; we may have run out of lines,
                // so use the length.
                span.line_range = (this_start, this_start + (lines.len() - 1) as u32);
                span.contents = lines.join("\n");

                highest_line = this_end;
            }
            self.line_spans.retain(|span| !span.contents.is_empty());
        }
    }
}

/// Represents a range of lines in a file.
#[derive(Serialize)]
pub struct FlattenedLineSpan {
    /// Canonical line number for this span of lines; the one that should be
    /// highlighted and the key term should be found in. 1-based line numbers.
    pub key_line: u32,
    /// The range of lines the core content results should include; when there's
    /// a block comment preceding something or if the statement/expression spans
    /// multiple lines, this could potentially be larger than just the key_line.
    pub line_range: (u32, u32),
    /// When the FlattenedResultsBundle has a `content_type` of "text/plain"
    /// this is expected to just be the single line of plaintext included in the
    /// `crossref` database.  When the type is "text/html" this is expected to
    /// be the formatted HTML output mutated into place by `ingest_html_lines`
    /// as provided by `cmd_augment_results.rs` and in that case before/after
    /// lines of context may be provided here but not incorporated into the
    /// `line_range` above.
    pub contents: String,
    // context and contextsym are normalized to empty upstream of here instead
    // of being `Option<String>` so we just maintain that for now.
    pub context: Ustr,
    pub contextsym: Ustr,
    /// The hits' byte ranges in the key line without its leading whitespace
    /// (like crossref's lines, and the "text/plain" contents): semantic
    /// results' tokens, and the fulltext search's matches that no semantic
    /// result on the line covers (see `cmd_compile_results`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hits: Vec<(u32, u32)>,
    /// Whether this is a textual occurrence on a line that semantic results
    /// already show (for its matches outside their tokens), which the page
    /// only shows if asked to.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub repeated: bool,
    /// How recently, and how much, the result's code changed (see
    /// `file_format::recency`): its symbol's, for definitions and the like,
    /// and its context's, for uses and textual occurrences.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recency: Option<Recency>,
    /// Whose history `recency` is (ex: "History of Foo::Bar\nfrom history
    /// context Foo in foo.cpp"; see `RecencyFrom::describe`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recency_label: Option<String>,
    /// For semantic results, the preprocessor conditionals' branches the key
    /// line is in, outermost first (see `SearchResult::pp`), which only
    /// C-family languages have; None for textual occurrences, whose aren't
    /// known.
    #[serde(skip_serializing_if = "pp_is_empty")]
    pub pp: Option<Vec<String>>,
    /// For semantic results, where the result is in its context beyond the
    /// context symbol (see `SearchResult::ctxtra`), ex: `["fetches",
    /// "toolchain"]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ctxtra: Vec<String>,
    /// The mutexes held at the key line, outer ones first, by their names
    /// (ex: "Worker::mMutex"; see `AbstractServer::lock_regions`), for C++
    /// files of trees with dataflow summaries.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub locks: Vec<String>,
    /// For HTML pages with facets of lines ("Last changed" and
    /// "Preprocessor"), the result's values of them, as facets.js's JSON
    /// (see `results_file_facets` in pipeline-server.rs), which
    /// query_results/line_span.liquid gives it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub facets: Option<String>,
    /// For multi-line text matches (see `full_grep`), their parts on the
    /// span's later lines: (line, start, end), byte ranges in the line
    /// without its leading whitespace (like `hits`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub more_hits: Vec<(u32, u32, u32)>,
    /// For text matches of a pattern with capture groups, what each match
    /// (each of `hits`, in order) captured: a text per group (None if it
    /// didn't take part), as `TextPattern::capture_names` names them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub captures: Vec<Vec<Option<String>>>,
    /// The symbols whose results it is, if the results have several
    /// relations to the queried symbols (see `ResultRelation`), for showing
    /// or leaving out each one's (ex: a cousin's; see facets.js's members).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub syms: Vec<Ustr>,
}

fn pp_is_empty(pp: &Option<Vec<String>>) -> bool {
    pp.as_ref().is_none_or(Vec::is_empty)
}

/// How many characters of a result's preprocessor condition its key line
/// shows (see `FlattenedLineSpan::inline_context`).
const MAX_SHOWN_CONDITION: usize = 100;

impl FlattenedLineSpan {
    /// See `FlattenedResultsBundle::inline_contexts`.  The key line's row looks
    /// like `<div role="row" id="line-N" ...>...<code role="cell"
    /// class="source-line">TEXT\n</code>\n</div>`.  The context's symbol is a
    /// token, as the excerpts' are, whose SYM_INFO the page has (see
    /// pipeline-server's `results_sym_info`), for the context menu (ex: going
    /// to its definition), rather than a link to a search for it.
    fn inline_context(&mut self) {
        let pp = self.pp.as_deref().unwrap_or_default();
        if self.context.is_empty() && pp.is_empty() && self.locks.is_empty() {
            return;
        }
        let Some(row) = self
            .contents
            .find(&format!(r#"id="line-{}""#, self.key_line))
        else {
            return;
        };
        let Some(code_end) = self.contents[row..].find("</code>").map(|i| row + i) else {
            return;
        };
        // (Before the line's newline, which would put it on the next line.)
        let at = code_end - usize::from(self.contents[..code_end].ends_with('\n'));
        let escape = |text: &str| {
            text.replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('"', "&quot;")
        };
        let mut annotation = String::from(r#" <span class="result-context">//"#);
        if !self.context.is_empty() {
            let context = escape(&self.context);
            let inside = if self.contextsym.is_empty() {
                context
            } else {
                format!(
                    r#"<span data-symbols="{}">{}</span>"#,
                    escape(&self.contextsym),
                    context
                )
            };
            annotation.push_str(&format!(" found in <code>{}</code>", inside));
            // (And where in it, ex: "› fetches › toolchain".)
            if !self.ctxtra.is_empty() {
                annotation.push_str(&format!(
                    r#" <span class="result-ctxtra">› {}</span>"#,
                    self.ctxtra
                        .iter()
                        .map(|key| format!("<code>{}</code>", escape(key)))
                        .collect::<Vec<_>>()
                        .join(" › ")
                ));
            }
        }
        // (Long conditions are cut, with all of them in the title.)
        if !pp.is_empty() {
            let condition = joined_condition(pp);
            let shown = match condition.char_indices().nth(MAX_SHOWN_CONDITION) {
                Some((cut, _)) => format!("{}…", &condition[..cut]),
                None => condition.clone(),
            };
            annotation.push_str(&format!(
                r#" <span class="result-pp" title="{}">#if <code>{}</code></span>"#,
                escape(&format!("#if {}", condition)),
                escape(&shown)
            ));
        }
        // (The mutexes held there, as `#if` contexts are.)
        if !self.locks.is_empty() {
            annotation.push_str(&format!(
                r#" <span class="result-locks">holding {}</span>"#,
                self.locks
                    .iter()
                    .map(|name| format!("<code>{}</code>", escape(name)))
                    .collect::<Vec<_>>()
                    .join(" › ")
            ));
        }
        annotation.push_str("</span>");
        self.contents.insert_str(at, &annotation);
        self.context = ustr("");
        self.contextsym = ustr("");
        self.pp = None;
        self.ctxtra.clear();
        self.locks.clear();
    }

    /// Expand the range by before/after, ensuring we don't go below line 1 for
    /// the start, and ignoring the fact that we potentially will expand into
    /// adjacent spans.
    pub fn expand_range_in_isolation(&self, before: u32, after: u32) -> (u32, u32) {
        let start = std::cmp::max(1, self.line_range.0 as i64 - before as i64) as u32;
        let end = self.line_range.1 + after;
        (start, end)
    }
}

/// Rendered graphs and associated metadata.
#[derive(Serialize)]
pub struct GraphInput {
    pub graphs: Value,
    pub overloads_hit: Vec<OverloadInfo>,
    pub symbols: BTreeMap<Ustr, JumprefData>,
    pub options: Value,
}

/// Rendered graphs and associated metadata.
#[derive(Serialize)]
pub struct GraphResultsBundle {
    pub graphs: Vec<RenderedGraph>,
    pub overloads_hit: Vec<OverloadInfo>,
    pub symbols: BTreeMap<Ustr, JumprefData>,
    pub options: Value,
}

#[derive(Serialize)]
pub struct RenderedGraph {
    pub graph: String,
    pub extra: Value,
}

/// JSON records are raw analysis records from a single file (for now)
#[derive(Serialize)]
pub struct JsonRecordsByFile {
    pub file: String,
    pub records: Vec<Value>,
}

impl JsonRecordsByFile {
    /// Return the set of lines covered by the records in this structure.
    ///
    /// A HashSet is returned for ease of consumption even though it would
    /// almost certainly be more efficient to return a vec that the caller
    /// caller can consume in concert with a parallel traversal of (ex) the
    /// generated HTML for the given file.
    pub fn line_set(&self) -> HashSet<u32> {
        let mut line_set = HashSet::new();
        for value in &self.records {
            if let Some(loc) = value["loc"].as_str() {
                let lno = loc.split(":").next().unwrap_or("0").parse().unwrap_or(0);
                line_set.insert(lno);
            }
        }

        line_set
    }
}

/// A single JSON value, usually expected to be from a search query.
///
/// It might make sense to add a type-indicating value or origin of the JSON,
/// but for now this will only be from the query.
#[derive(Serialize)]
pub struct JsonValue {
    pub value: Value,
}

/// Multiple JSON values, as wrapped into a JsonValue.  While any values stored
/// here can obviously just be placed into a JSON array instead, the intent is
/// to avoid confusing aggregation for transport like we're doing here versus
/// what an endpoint that's not aggregating would return.
///
/// This does mean that the JSON serialization of this struct will look a little
/// awkward, but this will make it easier if we start labeling the JsonValue
/// values with their source/etc.
#[derive(Serialize)]
pub struct JsonValueList {
    pub values: Vec<JsonValue>,
}

/// JSON Analysis Records grouped by (source) file.
#[derive(Serialize)]
pub struct JsonRecords {
    pub by_file: Vec<JsonRecordsByFile>,
}

#[derive(Serialize)]
pub struct HtmlExcerptsByFile {
    pub file: String,
    pub excerpts: Vec<String>,
}

#[derive(Serialize)]
pub struct HtmlExcerpts {
    pub by_file: Vec<HtmlExcerptsByFile>,
}

#[derive(Serialize)]
pub struct TextFile {
    pub mime_type: String,
    pub contents: String,
    /// Whether it says of problems which may go away if tried again (ex: a
    /// server which didn't answer), so that it isn't cached.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub transient: bool,
    /// For a view's HTML with items to facet (its `.facet-items
    /// [data-facets]`, see facets.js; ex: a crash report's threads, see
    /// `crash_stack::thread_facets`): the facets (`facets`, of
    /// `facets::FacetView`s) and what the items are (`noun`, `nouns`), which
    /// the query page's navigation panel has.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub facets: Option<serde_json::Value>,
}

/// A command that takes a single input and produces a single output.  At the
/// start of the pipeline, the input may be ignored / expected to be void.
#[async_trait]
pub trait PipelineCommand: Debug {
    async fn execute(
        &self,
        server: &(dyn AbstractServer + Send + Sync),
        input: PipelineValues,
    ) -> Result<PipelineValues>;

    /// How many bytes of memory it's expected to take, roughly, from what
    /// it's asked for (without lookups which would cost much themselves),
    /// for the pipeline-server's budget (see `memory_budget`): nothing much,
    /// unless it says otherwise.
    fn estimate(&self, _server: &(dyn AbstractServer + Send + Sync)) -> u64 {
        0
    }

    /// Take the request's limits, of its tier, before it runs (see
    /// `query_limits`), if it's one that checks them (commands default to
    /// none, and to running unlimited, as searchfox-tool's do), and say
    /// whether it is: an expensive command, whose query is charged for its
    /// time (see `admission::Charge`).
    fn set_limits(&mut self, _limits: &QueryLimits, _tier: Tier) -> bool {
        false
    }
}

/// A command that takes multiple inputs and produces a single output.
/// XXX speculative while implementing parallel processing.
#[async_trait]
pub trait PipelineJunctionCommand: Debug {
    async fn execute(
        &self,
        server: &(dyn AbstractServer + Send + Sync),
        input: Vec<(String, PipelineValues)>,
    ) -> Result<PipelineValues>;
}

/// Multiple-use linear pipeline sequence.
pub struct ServerPipeline {
    pub server_kind: String,
    pub server: Box<dyn AbstractServer + Send + Sync>,
    pub commands: Vec<Box<dyn PipelineCommand + Send + Sync>>,
}

/// A linear pipeline sequence that potentially runs in parallel with other
/// named pipelines in a `ParallelPipelines` node which can be one in a sequence
/// of `ParallelPipelines` in a `ServerpipelineGraph`.  Inputs and outputs are
/// consumed from and added to a global dictionary.
pub struct NamedPipeline {
    /// Previous pipeline's output to consume.
    pub input_name: Option<String>,
    pub output_name: String,
    pub commands: Vec<Box<dyn PipelineCommand + Send + Sync>>,
}

impl NamedPipeline {
    pub async fn run(
        self,
        server: Box<dyn AbstractServer + Send + Sync>,
        mut cur_values: PipelineValues,
        traced: bool,
    ) -> Result<PipelineValues> {
        for cmd in &self.commands {
            let span = trace_span!("run_named_pipeline_step", cmd = ?cmd);

            match cmd
                .execute(server.as_ref(), cur_values)
                .instrument(span.clone())
                .await
            {
                Ok(next_values) => {
                    cur_values = next_values;
                }
                Err(err) => {
                    trace!(err = ?err);
                    return Err(err);
                }
            }

            let _span_guard = span.entered();
            if traced {
                let value_str = to_string_pretty(&cur_values).unwrap();
                trace!(output_json = %value_str);
            }
        }

        Ok(cur_values)
    }
}

/// Consumes one or more inputs from the `NamedPipeline`s that ran prior to it
/// in the same `ParallelPipelines` node or possibly an earlier
/// `ParallelPipelines` node, producting a new output.  Inputs and outputs are
/// consumed from and added to a global dictionary.
pub struct JunctionInvocation {
    pub input_names: Vec<String>,
    pub output_name: String,
    pub command: Box<dyn PipelineJunctionCommand + Send + Sync>,
}

impl JunctionInvocation {
    pub async fn run(
        self,
        server: Box<dyn AbstractServer + Send + Sync>,
        input_values: Vec<(String, PipelineValues)>,
        traced: bool,
    ) -> Result<PipelineValues> {
        let span = trace_span!("run junction step", junction = ?self.command);

        let result = match self
            .command
            .execute(server.as_ref(), input_values)
            .instrument(span.clone())
            .await
        {
            Ok(res) => res,
            Err(err) => {
                trace!(err = ?err);
                return Err(err);
            }
        };

        let _span_guard = span.entered();
        if traced {
            let value_str = to_string_pretty(&result).unwrap();
            trace!(output_json = %value_str);
        }

        Ok(result)
    }
}

pub struct ParallelPipelines {
    pub pipelines: Vec<NamedPipeline>,
    pub junctions: Vec<JunctionInvocation>,
}

/// Single-use pipeline graph.  Calling `run` consumes the graph for lifetime
/// simplicity because multiple parallel tasks are run and the borrows end up
/// awkward.  Also, we always expect the graphs to be built dynamically for each
/// use so we don't actually want to be able to reuse graphs at this time.
pub struct ServerPipelineGraph {
    pub server: Box<dyn AbstractServer + Send + Sync>,
    pub pipelines: Vec<ParallelPipelines>,
}

impl ServerPipeline {
    pub async fn run(&self, traced: bool) -> Result<PipelineValues> {
        let mut cur_values = PipelineValues::Void;

        for cmd in &self.commands {
            let span = trace_span!("run_pipeline_step", cmd = ?cmd);

            match cmd
                .execute(self.server.as_ref(), cur_values)
                .instrument(span.clone())
                .await
            {
                Ok(next_values) => {
                    cur_values = next_values;
                }
                Err(err) => {
                    trace!(err = ?err);
                    return Err(err);
                }
            }

            let _span_guard = span.entered();
            if traced {
                let value_str = to_string_pretty(&cur_values).unwrap();
                trace!(output_json = %value_str);
            }
        }

        Ok(cur_values)
    }
}

impl ServerPipelineGraph {
    /// How many bytes of memory it's expected to take (see
    /// `PipelineCommand::estimate`): the most of its phases', which run one
    /// after another, each the sum of its pipelines' (which run at once),
    /// each the most of its commands' (which run one after another).
    pub fn estimate(&self) -> u64 {
        self.pipelines
            .iter()
            .map(|phase| {
                phase
                    .pipelines
                    .iter()
                    .map(|pipeline| {
                        pipeline
                            .commands
                            .iter()
                            .map(|command| command.estimate(self.server.as_ref()))
                            .max()
                            .unwrap_or(0)
                    })
                    .sum::<u64>()
            })
            .max()
            .unwrap_or(0)
    }

    /// Give its commands the request's limits (see
    /// `PipelineCommand::set_limits`): whether any of them is an expensive
    /// one.
    pub fn set_limits(&mut self, limits: &QueryLimits, tier: Tier) -> bool {
        let mut expensive = false;
        for phase in &mut self.pipelines {
            for pipeline in &mut phase.pipelines {
                for command in &mut pipeline.commands {
                    expensive |= command.set_limits(limits, tier);
                }
            }
        }
        expensive
    }

    pub async fn run(self, traced: bool) -> Result<PipelineValues> {
        let mut named_values: BTreeMap<String, PipelineValues> = BTreeMap::new();

        for pipeline in self.pipelines {
            // ## kick off all the named pipelines in parallel
            let mut pipeline_tasks = vec![];
            for named_pipeline in pipeline.pipelines {
                let output = named_pipeline.output_name.clone();
                let input = match &named_pipeline.input_name {
                    Some(name) => {
                        // TODO: There could be cases like for compile-results
                        // where we would want a second pipeline to be able to
                        // consume the same input.
                        match named_values.remove(name) {
                            Some(val) => val,
                            None => PipelineValues::Void,
                        }
                    }
                    None => PipelineValues::Void,
                };
                let span = trace_span!("pipeline_task", input_name=?named_pipeline.input_name, output_name=?named_pipeline.output_name).or_current();
                pipeline_tasks.push((
                    output,
                    tokio::spawn(
                        named_pipeline
                            .run(self.server.clonify(), input, traced)
                            .instrument(span),
                    ),
                ));
            }

            // ## join the pipelines in sequence
            for (output, handle) in pipeline_tasks {
                let value = handle.await??;
                named_values.insert(output, value);
            }

            // ## kick off junctions in parallel
            let mut junction_tasks = vec![];
            for junction in pipeline.junctions {
                let output = junction.output_name.clone();
                let mut input_values = vec![];
                for name in &junction.input_names {
                    input_values.push((
                        name.clone(),
                        match named_values.remove(name) {
                            Some(val) => val,
                            None => PipelineValues::Void,
                        },
                    ));
                }

                let span = trace_span!("junction_task", input_names=?junction.input_names, output_name=?junction.output_name).or_current();
                junction_tasks.push((
                    output,
                    tokio::spawn(
                        junction
                            .run(self.server.clonify(), input_values, traced)
                            .instrument(span),
                    ),
                ));
            }

            for (output, handle) in junction_tasks {
                let value = handle.await??;
                named_values.insert(output, value);
            }
        }

        Ok(match named_values.remove("result") {
            Some(val) => val,
            None => PipelineValues::Void,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The C and C++ symbols which aren't names, whose headings take their
    /// jumprefs' pretty names (see `fallback_pretty`), and those which are.
    #[test]
    fn test_is_unnamed_cpp_symbol() {
        for sym in [
            "_ZN23nsICloneableInputStreamC1Ev",
            "M_535b75830d291d76",
            "V_bdf4c32139c79980_0",
            "MF_a79a77f5abe8cfda",
            "L_a79a77f5abe8cfda",
            "T_a79a77f5abe8cfda",
            "TA_a79a77f5abe8cfda",
            "NS_a79a77f5abe8cfda",
        ] {
            assert!(is_unnamed_cpp_symbol(sym), "{}", sym);
        }
        for sym in [
            "T_mozilla::dom::Element",
            "TA_nsresult",
            "NS_mozilla::dom",
            "F_<T_JSErrorReport>_exnType",
            "E_<T_mozilla::dom::CallerType>_System",
            "XPIDL_nsICloneableInputStream",
            "#name",
            "MOZ_CRASH",
            // (A named type's which looks like a hash, but for its length.)
            "T_abcdef",
        ] {
            assert!(!is_unnamed_cpp_symbol(sym), "{}", sym);
        }
    }

    /// Rendered excerpts' helpers: rows' line numbers linked, and hits' texts
    /// marked in the excerpts' text (not their tags, nor across them).
    #[test]
    fn test_excerpt_helpers() {
        let rows = r#"<div role="row"><div role="cell" class="line-number" data-line-number="12"></div><code>a</code></div>"#;
        assert_eq!(
            linked_rows(rows, &|line| format!("<a>{}</a>", line)),
            r#"<div role="row"><a>12</a><code>a</code></div>"#
        );
        let html = r#"<p>To <a href="/x#resolve">resolve a module specifier</a>, <b>Resolve</b> it &amp; more.</p>"#;
        assert_eq!(
            mark_texts(html, &["resolve".to_string(), "it & more".to_string()]),
            r#"<p>To <a href="/x#resolve"><mark class="rd-excerpt-hit">resolve</mark> a module specifier</a>, <b><mark class="rd-excerpt-hit">Resolve</mark></b> <mark class="rd-excerpt-hit">it &amp; more</mark>.</p>"#
        );
        assert_eq!(mark_texts(html, &[]), html);
        // (A `>` in an attribute's value is the tag's, not text.)
        let html = r#"<abbr title="a > resolve">resolve</abbr>"#;
        assert_eq!(
            mark_texts(html, &["resolve".to_string()]),
            r#"<abbr title="a > resolve"><mark class="rd-excerpt-hit">resolve</mark></abbr>"#
        );
    }

    /// Rendered excerpts' hits marked by where the rendered spans' text is in
    /// the key line (asuth, 2026-12-15: a search for getFile() marked none of
    /// the Bikeshed autolinks to it, whose source text is
    /// `{{FileSystemFileHandle/getFile()}}`).
    #[test]
    fn test_mark_hit_positions() {
        let span = FlattenedLineSpan {
            key_line: 776,
            line_range: (776, 776),
            contents: concat!(
                r#"<div role="row" id="line-776" class="source-line-with-number">"#,
                r#"<div role="cell" class="line-number" data-line-number="776"></div>"#,
                r#"<code role="cell" class="source-line">  Calling "#,
                r#"<mark class="query-hit">{{FileSystemFileHandle/getFile()}}</mark>"#,
                r#" may disclose “its” contents.</code></div>"#
            )
            .to_string(),
            context: ustr(""),
            contextsym: ustr(""),
            hits: vec![(8, 42)],
            repeated: false,
            recency: None,
            recency_label: None,
            pp: None,
            ctxtra: vec![],
            locks: vec![],
            facets: None,
            more_hits: vec![],
            captures: vec![],
            syms: vec![],
        };
        assert_eq!(
            key_line_text(&span).as_deref(),
            Some("  Calling {{FileSystemFileHandle/getFile()}} may disclose “its” contents.")
        );
        // (Past the indent, in UTF-16 code units.)
        assert_eq!(span_hit_columns(&span), vec![(10, 44)]);

        // The autolink's text, all of it (`data-n`: its source's length isn't
        // its text's); the text before it, only where the hit covers it; and
        // another line's span not at all.
        let html = concat!(
            r#"<p><span data-l="776" data-c="2">Calling </span><code class="sp-idl"><a href="https://fs.spec.whatwg.org/#dom-filesystemfilehandle-getfile">"#,
            r#"<span data-l="776" data-c="10" data-n="34">getFile()</span></a></code>"#,
            r#"<span data-l="776" data-c="44"> may disclose</span> <span data-l="777" data-c="10">getFile()</span></p>"#
        );
        assert_eq!(
            mark_hit_positions(html, 776, &span_hit_columns(&span)).unwrap(),
            concat!(
                r#"<p><span data-l="776" data-c="2">Calling </span><code class="sp-idl"><a href="https://fs.spec.whatwg.org/#dom-filesystemfilehandle-getfile">"#,
                r#"<span data-l="776" data-c="10" data-n="34"><mark class="rd-excerpt-hit">getFile()</mark></span></a></code>"#,
                r#"<span data-l="776" data-c="44"> may disclose</span> <span data-l="777" data-c="10">getFile()</span></p>"#
            )
        );
        // Verbatim text, the part the hit covers, past a non-BMP character.
        let html = r#"<span data-l="3" data-c="0">a 😀 b &amp; c</span>"#;
        assert_eq!(
            mark_hit_positions(html, 3, &[(5, 10)]).unwrap(),
            r#"<span data-l="3" data-c="0">a 😀 <mark class="rd-excerpt-hit">b &amp; c</mark></span>"#
        );
        // Nothing to mark: none (and the excerpt falls back to the hits' texts).
        assert_eq!(mark_hit_positions(html, 4, &[(5, 10)]), None);
        assert_eq!(mark_hit_positions(html, 3, &[(20, 30)]), None);
        assert_eq!(mark_hit_positions(html, 3, &[]), None);
    }

    #[test]
    fn test_inline_context() {
        let row = |n: u32, text: &str| {
            format!(
                "<div role=\"row\" id=\"line-{}\" class=\"source-line-with-number\">\n  <div role=\"cell\" class=\"line-number\" data-line-number=\"{}\"></div>\n  <code role=\"cell\" class=\"source-line\">{}\n</code>\n</div>\n",
                n, n, text
            )
        };
        let mut span = FlattenedLineSpan {
            key_line: 8,
            line_range: (7, 9),
            contents: [row(7, "// a"), row(8, "void f();"), row(9, "}")].join("\n"),
            context: ustr("Foo<T>"),
            contextsym: ustr("#f"),
            hits: vec![],
            repeated: false,
            recency: None,
            recency_label: None,
            pp: None,
            ctxtra: vec![],
            locks: vec![],
            facets: None,
            more_hits: vec![],
            captures: vec![],
            syms: vec![],
        };
        span.inline_context();
        // On the key line, before its newline, with an escaped context and
        // an encoded symbol.
        assert!(span.contents.contains(
            "void f(); <span class=\"result-context\">// found in <code><span data-symbols=\"#f\">Foo&lt;T></span></code></span>\n</code>"
        ));
        assert_eq!(span.contents.matches("result-context").count(), 1);
        assert!(span.context.is_empty() && span.contextsym.is_empty());

        // Where in its context, after the context.
        let mut span = FlattenedLineSpan {
            key_line: 8,
            line_range: (8, 8),
            contents: row(8, "      - linux64-rust-analyzer"),
            context: ustr("searchfox::linux64-searchfox/debug"),
            contextsym: ustr(""),
            hits: vec![],
            repeated: false,
            recency: None,
            recency_label: None,
            pp: None,
            ctxtra: vec!["fetches".to_string(), "toolchain".to_string()],
            locks: vec![],
            facets: None,
            more_hits: vec![],
            captures: vec![],
            syms: vec![],
        };
        span.inline_context();
        assert!(span.contents.contains(
            "// found in <code>searchfox::linux64-searchfox/debug</code> <span class=\"result-ctxtra\">› <code>fetches</code> › <code>toolchain</code></span></span>"
        ));
        assert!(span.ctxtra.is_empty());

        // Without a context (ex: a textual occurrence), nothing changes.
        let mut span = FlattenedLineSpan {
            key_line: 8,
            line_range: (8, 8),
            contents: row(8, "text"),
            context: ustr(""),
            contextsym: ustr(""),
            hits: vec![],
            repeated: false,
            recency: None,
            recency_label: None,
            pp: None,
            ctxtra: vec![],
            locks: vec![],
            facets: None,
            more_hits: vec![],
            captures: vec![],
            syms: vec![],
        };
        span.inline_context();
        assert_eq!(span.contents, row(8, "text"));

        // The conditionals, with or without a context, escaped, and cut if
        // they're long.
        let mut span = FlattenedLineSpan {
            key_line: 8,
            line_range: (8, 8),
            contents: row(8, "f();"),
            context: ustr("g"),
            contextsym: ustr(""),
            hits: vec![],
            repeated: false,
            recency: None,
            recency_label: None,
            pp: Some(vec![
                "defined(XP_WIN)".to_string(),
                "A < 2 || B".to_string(),
            ]),
            ctxtra: vec![],
            locks: vec![],
            facets: None,
            more_hits: vec![],
            captures: vec![],
            syms: vec![],
        };
        span.inline_context();
        assert!(span.contents.contains(
            "f(); <span class=\"result-context\">// found in <code>g</code> <span class=\"result-pp\" title=\"#if defined(XP_WIN) &amp;&amp; (A &lt; 2 || B)\">#if <code>defined(XP_WIN) &amp;&amp; (A &lt; 2 || B)</code></span></span>\n</code>"
        ));
        assert_eq!(span.pp, None);
        let long = "A".repeat(150);
        span.contents = row(8, "f();");
        span.pp = Some(vec![long.clone()]);
        span.inline_context();
        assert!(span.contents.contains(&format!(
            "f(); <span class=\"result-context\">// <span class=\"result-pp\" title=\"#if {}\">#if <code>{}…</code></span></span>",
            long,
            &long[..100]
        )));
    }

    #[test]
    fn test_ingest_html_lines_drops_empty_spans() {
        let span = |key_line: u32, line_range: (u32, u32)| FlattenedLineSpan {
            key_line,
            line_range,
            contents: String::new(),
            context: ustr("C"),
            contextsym: ustr("#C"),
            hits: vec![],
            repeated: false,
            recency: None,
            recency_label: None,
            pp: None,
            ctxtra: vec![],
            locks: vec![],
            facets: None,
            more_hits: vec![],
            captures: vec![],
            syms: vec![],
        };
        let mut by_file = FlattenedResultsByFile {
            file: ustr("a.h"),
            // A definition's lines 3-6 (which stop before the next span), two
            // results starting on line 5, and one on line 9.
            line_spans: vec![
                span(3, (3, 6)),
                span(5, (5, 5)),
                span(5, (5, 8)),
                span(9, (9, 9)),
            ],
            tree: None,
            rev: None,
        };
        let mut path_line_contents = UstrMap::default();
        path_line_contents.insert(
            by_file.file,
            (1..=10).map(|n| (n, format!("row {}", n))).collect(),
        );
        by_file.ingest_html_lines(&path_line_contents, 0, 0, None);
        let spans: Vec<(u32, (u32, u32), &str)> = by_file
            .line_spans
            .iter()
            .map(|span| (span.key_line, span.line_range, span.contents.as_str()))
            .collect();
        assert_eq!(
            spans,
            vec![
                (3, (3, 4), "row 3\nrow 4"),
                (5, (5, 8), "row 5\nrow 6\nrow 7\nrow 8"),
                (9, (9, 9), "row 9")
            ]
        );
    }
}
