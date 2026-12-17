use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use async_trait::async_trait;
use clap::Args;
use regex::Regex;
use ustr::{Ustr, UstrMap, UstrSet, ustr};

use super::cmd_traverse::is_class_kind;
use super::facets::MaybeFacetRoot;
use super::interface::{
    FlattenedKindGroupResults, FlattenedLineSpan, FlattenedPathKindGroupResults,
    FlattenedResultsBundle, FlattenedResultsByFile, OverloadKind, OverviewNode, OverviewRelation,
    PipelineJunctionCommand, PipelineValues, PresentationKind, ResultFacetKind, ResultRelation,
    ResultsOverview, SymbolCrossrefInfo, SymbolQuality, SymbolRelation, file_key,
};

use crate::file_format::recency::Recency;
use crate::hyperblame::token_history::MIN_REMOVED;
use crate::{
    abstract_server::{
        AbstractServer, ErrorDetails, ErrorLayer, FileMatch, Result, ServerError,
        TextMatchesByFile, TextPattern,
    },
    file_format::analysis::{AnalysisStructured, PathSearchResult},
};

/// Process file, crossref, and fulltext search results into a classic
/// mozsearch mixed results representation consisting of groups of results
/// clustered by "path kind" (normal, test, generated, third party), and then
/// by key/kind precedence (files, IDL, defs, override stuff, super/subclass
/// stuff, assignments, uses, declarations, text matches), noting that
/// precedences will likely change.
///
/// The limits are applied in that order (with the path kinds in the order of
/// the tree's per-file-info.toml: core code, third-party, tests, generated),
/// and then by path, so the results kept are core code's first, like
/// `/search/`'s (router.py's `sort_compiled`), and the later commands (ex:
/// augment-results) only do the work for the results that are shown.  The
/// limits hit are listed in the results.
#[derive(Debug, Args)]
pub struct CompileResults {
    /// Maximum number of file results (file name matches) to list, truncating
    /// at the limit.  These also count toward `line_limit`, like `/search/`'s.
    #[clap(short, long, value_parser, default_value = "4000")]
    file_limit: usize,

    /// Maximum number of result lines to limit, truncating at the limit.
    /// Context lines don't impact this limit.  (`/search/`'s is 4000 too.)
    #[clap(short, long, value_parser, default_value = "4000")]
    line_limit: usize,
}

/// Core result processing logic / helper data-structures most analogous to the
/// router.py `SearchResult` class but with the inputs and outputs retaining a
/// bit more semantic linkage the whole way.
///
/// ### Python SearchResult Relation
///
/// We retain this extra information in order to enable:
/// - Interactive faceting of results related to override sets.  In particular,
///   the ability to rapidly toggle on/off cousin overrides that may not be of
///   interest.
/// - Automatic collapsing of sections that may be useful to have present for
///   completeness but which we believe are likely to not be something the user
///   wants to see.
/// - Better indication of when and where overload situations were hit and so
///   we can generate links that will show the user what was elided by either
///   expanding limits and/or showing the specific elided subset.
///
/// In particular, the python SearchResult has a concept of "qualified" results
/// which is a means of retaining the binding between symbols and the (pretty)
/// identifier that mapped to the symbol in identifier lookup.  SearchResult
/// then uses that information to tuple the "kind" over the pretty identifier.
/// (It's also the case that, historically, pre-structured-analysis landing,
/// things like overrides would destructively be aliased to the same pretty
/// identifier.  We no longer to this; see `CrossrefExpandCommand` for more.)
///
/// For our rust `SearchResults`, we inherently know the "pretty" identifier
/// associated with a symbol from its "meta" `crossref_info` contents.  We also
/// track how we learned about the symbol from a root symbol via its
/// `SymbolRelation`.  Note that for presentation purposes we will continue to
/// do all grouping based on the "pretty" identifier for now, although some day
/// we probably will need to address the existence of overloads better, but
/// right now overload coalescing is an important feature for cross-platform
/// merging where we expect, for example, 32-bit ARM to have different
/// signatures for things, etc.
///
/// ### Overview
///
/// Conceptually we build a [path kind, (kind, identifier), path] ordered
/// hierarchy where the values are line hits and where we flatten the hierarchy
/// by walking it in order.  In router.py, the "qkind" which tupled the kind and
/// identifier relied on an OrderedDict and the sequence in which symbols were
/// added.  The path kind had an explicit order and extraction was done in that
/// order.  paths were sorted and extracted in that order.
#[derive(Default)]
pub struct SearchResults {
    /// Cache mapping observed symbols to their pretty identifiers.  This
    /// depends on us seeing root symbols of relations before their related
    /// symbols, but that's explicitly how things are ordered.
    pub sym_to_pretty: UstrMap<Ustr>,
    /// We retain the meta information for any symbols we include our results
    /// for the benefit of the UI for future use.  We may also end up expanding
    /// the set of symbols-with-meta here as we address the class hierarchy, if
    /// that doesn't end up in a separate output structure.
    pub sym_to_meta: UstrMap<AnalysisStructured>,
    pub path_kind_groups: UstrMap<PathKindGroup>,
    /// The tokens (byte ranges, as `FlattenedLineSpan::hits`) of the semantic
    /// results on each line, by `{path}:{line}`, which make fulltext matches
    /// inside them redundant.  (A result without a token covers its line.)
    pub path_line_tokens: HashMap<String, Vec<(u32, u32)>>,
    /// The `{path}:{line}`s of fulltext hits, which are a line's hit at most.
    pub text_lines: HashSet<String>,
    /// The fulltext search's pattern, if there was one.
    pub text_pattern: Option<TextPattern>,
    /// The limits the inputs hit (ex: livegrep's on matches).
    pub limits_hit: BTreeSet<String>,
    /// The text matches' paths, lines, whole texts and captures, for a tally
    /// (see `Tally`).
    pub captured: Vec<(Ustr, u32, String, Vec<Option<String>>)>,
    /// The methods of the queried ones' override hierarchy, as they were
    /// ingested, for the results' overview (see `ResultsOverview`).
    pub overview_nodes: Vec<OverviewNode>,
    /// The uses of the methods the queried ones override (with their groups'
    /// descriptors, and the methods' symbols), which are possible virtual
    /// calls of the queried ones but those in the hierarchy's methods (see
    /// `compile`), which the rest of it tells.
    pub pending_virtual_uses: Vec<(QualKindDescriptor, Ustr, PathSearchResult)>,
}

/// How many distinct values a tally lists.
const MAX_TALLY_ROWS: usize = 1000;
/// How many matches each tally row gives the places of.
const TALLY_PLACES: usize = 3;

/// The distinct values a text search's matches' capture groups captured (the
/// query language's `tally:`), most common first: for a constant's
/// definitions, the values it's defined as, or for `Pref\("([^"]+)"`, the
/// prefs used.  A pattern without groups tallies its whole matches.
#[derive(serde::Serialize)]
pub struct Tally {
    /// The tallied groups' names (or numbers), or "match".
    pub columns: Vec<String>,
    pub rows: Vec<TallyRow>,
    /// How many matches there were, and how many distinct values.
    pub matches: usize,
    pub distinct: usize,
    /// Whether the search stopped at a limit, so these are of the matches
    /// found.
    pub incomplete: bool,
}

#[derive(serde::Serialize)]
pub struct TallyRow {
    /// The groups' texts (null for a group which didn't take part).
    pub values: Vec<Option<String>>,
    pub count: usize,
    /// How many files have it.
    pub files: usize,
    /// The first few matches' places: (path, line).
    pub places: Vec<(Ustr, u32)>,
}

impl Tally {
    /// Tally `captured` (see `SearchResults::captured`) by the groups
    /// `which` says (see `TextPattern::tally`), named by `names`.
    pub fn new(
        which: &str,
        names: &[Option<String>],
        captured: &[(Ustr, u32, String, Vec<Option<String>>)],
        incomplete: bool,
    ) -> Result<Tally> {
        let label = |i: usize| match &names[i] {
            Some(name) => name.clone(),
            None => (i + 1).to_string(),
        };
        let groups: Option<Vec<usize>> = match which {
            _ if names.is_empty() => None,
            "" | "all" => Some((0..names.len()).collect()),
            n if n.parse::<usize>().is_ok_and(|n| n >= 1 && n <= names.len()) => {
                Some(vec![n.parse::<usize>().unwrap() - 1])
            }
            name => match names.iter().position(|n| n.as_deref() == Some(name)) {
                Some(i) => Some(vec![i]),
                None => {
                    return Err(ServerError::StickyProblem(ErrorDetails {
                        layer: ErrorLayer::BadInput,
                        message: format!("No capture group {:?} to tally", name),
                    }));
                }
            },
        };
        let columns = match &groups {
            Some(groups) => groups.iter().map(|&i| label(i)).collect(),
            None => vec!["match".to_string()],
        };
        let mut rows: BTreeMap<Vec<Option<String>>, (usize, BTreeSet<Ustr>, Vec<(Ustr, u32)>)> =
            BTreeMap::new();
        for (path, line, whole, captures) in captured {
            let values = match &groups {
                Some(groups) => groups
                    .iter()
                    .map(|&i| captures.get(i).cloned().flatten())
                    .collect(),
                None => vec![Some(whole.clone())],
            };
            let row = rows.entry(values).or_default();
            row.0 += 1;
            row.1.insert(*path);
            if row.2.len() < TALLY_PLACES {
                row.2.push((*path, *line));
            }
        }
        let distinct = rows.len();
        let mut rows: Vec<TallyRow> = rows
            .into_iter()
            .map(|(values, (count, files, places))| TallyRow {
                values,
                count,
                files: files.len(),
                places,
            })
            .collect();
        rows.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.values.cmp(&b.values)));
        rows.truncate(MAX_TALLY_ROWS);
        Ok(Tally {
            columns,
            rows,
            matches: captured.len(),
            distinct,
            incomplete,
        })
    }
}

#[derive(Default)]
pub struct PathKindGroup {
    pub file_names: Vec<Ustr>,
    pub qual_kind_groups: BTreeMap<QualKindDescriptor, QualKindGroup>,
}

/// Results for a specific kind (definition/use/etc.) for a specific pretty
/// identifier, of symbols of a relation to the queried ones (see
/// `ResultRelation`; or none, ex: textual occurrences), in the order of
/// their relations (see `order`), then of their kinds.
#[derive(Clone, PartialEq, Eq)]
pub struct QualKindDescriptor {
    pub relation: Option<ResultRelation>,
    pub kind: PresentationKind,
    pub quality: SymbolQuality,
    pub pretty: Ustr,
}

impl QualKindDescriptor {
    /// Its relation's place among the results: the queried symbols' first,
    /// then the possible virtual calls of them, their overrides' (their
    /// implementations, if they have no definitions of their own), and the
    /// methods they override, then the results without relations (ex:
    /// textual occurrences), and the cousins' last, as there can be hundreds
    /// of them, whose results shouldn't take others' places under the limits.
    fn order(&self) -> u8 {
        match self.relation {
            Some(ResultRelation::Queried) => 0,
            Some(ResultRelation::VirtualUses) => 1,
            Some(ResultRelation::Overrides) => 2,
            Some(ResultRelation::Overridden) => 3,
            None => 4,
            Some(ResultRelation::Cousins) => 5,
        }
    }
}

impl Ord for QualKindDescriptor {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.order(), &self.kind, &self.quality, &self.pretty).cmp(&(
            other.order(),
            &other.kind,
            &other.quality,
            &other.pretty,
        ))
    }
}

impl PartialOrd for QualKindDescriptor {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

pub struct QualKindGroup {
    pub path_facet: MaybeFacetRoot,
    pub path_hits: BTreeMap<Ustr, FlattenedResultsByFile>,
}

impl QualKindGroup {
    pub fn new() -> Self {
        QualKindGroup {
            path_facet: MaybeFacetRoot::new(ResultFacetKind::PathByPath),
            path_hits: BTreeMap::new(),
        }
    }
}

/// How many lines a kind of a symbol's crossref has.
fn line_count(hits: &Option<Vec<PathSearchResult>>) -> u32 {
    hits.iter()
        .flatten()
        .map(|path_hits| path_hits.lines.len() as u32)
        .sum()
}

impl SearchResults {
    /// For each symbol we:
    /// - Figure out what identifier this symbol should be filed under based on
    ///   the `SymbolRelation`, and what "kinds" are applicable for line
    ///   result inclusion.  This helps us determine the `QualKind` to use.
    ///   - Some kinds of relations, like subclass/superclass relationships are
    ///     not intended to have any of their crossref "kinds" used for line
    ///     results, but instead for context which is still a TODO and maybe
    ///     be handled by a different command or a sidecar data structure as
    ///     part of this command.
    /// - Figure out the quality of this identifier based on the `SymbolQuality`
    ///   (which should be the same for all members of the same QualKind).
    /// - Proces the relevant kinds for each symbol, processing each path and
    ///   its associated hits.  Different paths can/will map to different
    ///   pathkinds and this will result in different faceting sets, etc. so the
    ///   processing here
    ///
    pub fn ingest_symbol(&mut self, info: SymbolCrossrefInfo) -> Result<()> {
        // There are other ways we could get this mapping like always baking the
        // "pretty" into the SymbolRelation or having our crossref infos be in a
        // map, but that complicates ownership issues massively.
        self.sym_to_pretty.insert(info.symbol, info.get_pretty());

        // How it relates to the queried symbols, as a node of the overview
        // (see `ResultsOverview`), and as its results' (and under whose name
        // they are), but a class's relatives', which aren't the queried
        // class's results (the overview links to them).
        let (overview_relation, results_relation) = match &info.relation {
            SymbolRelation::Queried => (
                OverviewRelation::Queried,
                Some((info.symbol, ResultRelation::Queried)),
            ),
            SymbolRelation::OverriddenBy(sym, _) => (
                OverviewRelation::Ancestor,
                Some((*sym, ResultRelation::Overridden)),
            ),
            SymbolRelation::OverrideOf(sym, _) => (
                OverviewRelation::Descendant,
                Some((*sym, ResultRelation::Overrides)),
            ),
            SymbolRelation::CousinOverrideOf(sym, _) => (
                OverviewRelation::Cousin,
                Some((*sym, ResultRelation::Cousins)),
            ),
            SymbolRelation::SuperclassOf(_, _) => (OverviewRelation::Ancestor, None),
            SymbolRelation::SubclassOf(_, _) => (OverviewRelation::Descendant, None),
            SymbolRelation::CousinClassOf(_, _) => (OverviewRelation::Cousin, None),
        };

        let crossref = &info.crossref_info;
        let class = match results_relation {
            Some(_) => crossref
                .meta
                .as_ref()
                .is_some_and(|meta| is_class_kind(&meta.kind)),
            None => true,
        };
        // (How many override it, or subclass it, if too many for
        // `crossref-expand` to follow, ex: `nsISupports::AddRef`, whose uses
        // could be calls of any of them, so they aren't possible virtual calls
        // of a queried method in any useful sense; or more than what was left
        // of its limit for all of them.)
        let limit_hit = |global: bool| {
            info.overloads_hit
                .iter()
                .find(|overload| {
                    let kind = match overload.kind {
                        OverloadKind::Overrides => !class,
                        OverloadKind::Subclasses => class,
                        _ => false,
                    };
                    kind && match global {
                        true => overload.global_limit > 0,
                        false => overload.local_limit > 0,
                    }
                })
                .map(|overload| overload.exist)
        };
        let too_many = limit_hit(false);
        self.overview_nodes.push(OverviewNode {
            sym: info.symbol,
            pretty: info.get_pretty(),
            relation: overview_relation,
            class,
            parents: crossref
                .meta
                .iter()
                .flat_map(|meta| match class {
                    true => meta.supers.iter().map(|s| s.sym).collect::<Vec<_>>(),
                    false => meta.overrides.iter().map(|o| o.sym).collect(),
                })
                .collect(),
            definitions: line_count(&crossref.definitions),
            declarations: line_count(&crossref.declarations),
            uses: line_count(&crossref.uses),
            super_calls: 0,
            too_many,
            over_budget: limit_hit(true),
        });
        let Some((root_sym, relation)) = results_relation else {
            return Ok(());
        };

        let root_pretty = *self.sym_to_pretty.get(&root_sym).ok_or_else(|| {
            ServerError::StickyProblem(ErrorDetails {
                layer: ErrorLayer::RuntimeInvariantViolation,
                message: format!("no pretty available for root_sym {}", root_sym),
            })
        })?;

        // The symbol's digest is its definitions' (and the like), but its uses
        // and assignments (and documentation's records, which are elsewhere) get
        // their contexts' (see `cmd_augment_results`).
        let recency = info.crossref_info.recency;
        let pretty = info.get_pretty();
        let recency_label = info
            .crossref_info
            .recency_from
            .as_ref()
            .map(|from| from.describe(&pretty));
        let mut ingest = |kind, path_containers: Option<Vec<PathSearchResult>>| {
            let (own_recency, own_label) = match kind {
                PresentationKind::Uses
                | PresentationKind::Assignments
                | PresentationKind::DocDefinitions
                | PresentationKind::DocUses => (None, None),
                _ => (recency, recency_label.clone()),
            };
            // (The queried symbols', their overrides' and their cousins'
            // results are under the queried one's name, and the methods they
            // override under their own, as their uses could be calls of the
            // queried ones; but not those of a method overridden by too many.)
            let (relation, pretty) = match relation {
                ResultRelation::Overridden if kind == PresentationKind::Uses => {
                    if too_many.is_some() {
                        return;
                    }
                    (ResultRelation::VirtualUses, pretty)
                }
                ResultRelation::Overridden => (ResultRelation::Overridden, pretty),
                relation => (relation, root_pretty),
            };
            let descriptor = QualKindDescriptor {
                relation: Some(relation),
                kind: kind,
                quality: info.quality.clone(),
                pretty,
            };

            // (The possible virtual calls once the hierarchy's methods are
            // known; see `compile`.)
            if relation == ResultRelation::VirtualUses {
                for path_container in path_containers.into_iter().flatten() {
                    self.pending_virtual_uses.push((
                        descriptor.clone(),
                        info.symbol,
                        path_container,
                    ));
                }
                return;
            }
            if let Some(path_containers) = path_containers {
                for path_container in path_containers {
                    self.ingest_path_hits(
                        descriptor.clone(),
                        path_container,
                        own_recency,
                        own_label.clone(),
                        info.symbol,
                    );
                }
            }
        };
        ingest(PresentationKind::IDL, info.crossref_info.idl);
        ingest(PresentationKind::IDLPartial, info.crossref_info.idl_partial);
        ingest(
            PresentationKind::Definitions,
            info.crossref_info.definitions,
        );
        ingest(
            PresentationKind::DocDefinitions,
            info.crossref_info.doc_defs,
        );
        ingest(
            PresentationKind::Declarations,
            info.crossref_info.declarations,
        );
        ingest(PresentationKind::Glean, info.crossref_info.glean);
        ingest(PresentationKind::Aliases, info.crossref_info.aliases);
        ingest(
            PresentationKind::Assignments,
            info.crossref_info.assignments,
        );
        ingest(PresentationKind::DocUses, info.crossref_info.doc_uses);
        ingest(PresentationKind::Uses, info.crossref_info.uses);
        ingest(
            PresentationKind::ForwardDeclarations,
            info.crossref_info.forwards,
        );

        if let Some(meta) = info.crossref_info.meta {
            self.sym_to_meta.insert(info.symbol, meta);
        }

        Ok(())
    }

    /// `recency` is the hits' digest, if they're the symbol's own (ex: its
    /// definitions rather than its uses), and `recency_label` whose history it
    /// is; `sym` is the symbol whose results they are.
    fn ingest_path_hits(
        &mut self,
        descriptor: QualKindDescriptor,
        path_container: PathSearchResult,
        recency: Option<Recency>,
        recency_label: Option<String>,
        sym: Ustr,
    ) {
        let path_kind_group = self
            .path_kind_groups
            .entry(path_container.path_kind)
            .or_default();
        let qual_kind_group = path_kind_group
            .qual_kind_groups
            .entry(descriptor)
            .or_insert_with(QualKindGroup::new);

        // ### path faceting
        let path_sans_filename = match path_container.path.rfind('/') {
            Some(offset) => ustr(&path_container.path[0..offset + 1]),
            None => ustr(""),
        };
        let mut path_pieces: Vec<Ustr> =
            path_sans_filename.split_inclusive('/').map(ustr).collect();
        // drop the filename portion.
        if !path_pieces.is_empty() {
            path_pieces.truncate(path_pieces.len() - 1);
        }
        qual_kind_group
            .path_facet
            .place_item(path_pieces, path_sans_filename);

        // ### line results
        // (By the file's key, since a linked tree's file can have the path of
        // one of the tree's.)
        let key = file_key(path_container.tree, path_container.path);
        let file_results =
            qual_kind_group
                .path_hits
                .entry(key)
                .or_insert_with(|| FlattenedResultsByFile {
                    file: path_container.path,
                    line_spans: vec![],
                    tree: path_container.tree,
                    rev: None,
                });
        for search_result in path_container.lines {
            // The tokens only make fulltext matches inside them redundant;
            // semantic results don't suppress each other (results on the same
            // line of the same kind and symbol are merged in `compile`).
            let (start, end) = search_result.bounds;
            let token = (start < end).then_some((start, end));
            self.path_line_tokens
                .entry(format!("{}:{}", key, search_result.lineno))
                .or_default()
                .push(token.unwrap_or((0, u32::MAX)));
            let pp = search_result.pp_stack();
            let ctxtra = search_result.ctxtra_stack();
            file_results.line_spans.push(FlattenedLineSpan {
                key_line: search_result.lineno,
                line_range: if search_result.peek_range.is_empty() {
                    (search_result.lineno, search_result.lineno)
                } else {
                    (
                        search_result.peek_range.start_lineno,
                        search_result.peek_range.end_lineno,
                    )
                },
                contents: search_result.line,
                context: search_result.context,
                contextsym: search_result.contextsym,
                hits: token.into_iter().collect(),
                repeated: false,
                recency,
                recency_label: recency.and(recency_label.clone()),
                pp: Some(pp),
                ctxtra,
                locks: vec![],
                facets: None,
                more_hits: vec![],
                captures: vec![],
                syms: vec![sym],
            });
        }
    }

    pub fn ingest_file_match_hits(&mut self, file_matches: Vec<FileMatch>) {
        for file_match in file_matches {
            let path_kind_group = self
                .path_kind_groups
                .entry(file_match.concise.path_kind)
                .or_default();
            path_kind_group.file_names.push(file_match.path);
        }
    }

    /// Fulltext hits (after the semantic results, whose tokens make matches
    /// inside them redundant), with all of their lines' matches of `pattern`
    /// (livegrep only gives the first).  A line whose matches are all inside
    /// the line's semantic results' tokens isn't a hit; otherwise its hits are
    /// the other matches (ex: for "Foo", the string in `Food("Foo")`, a use of
    /// `Food`).
    pub fn ingest_fulltext_hits(
        &mut self,
        matches_by_file: Vec<TextMatchesByFile>,
        pattern: Option<&Regex>,
    ) {
        let descriptor = QualKindDescriptor {
            relation: None,
            kind: PresentationKind::TextualOccurrences,
            // The quality doesn't matter; there's only one class of text matches.
            quality: SymbolQuality::ExplicitSymbol,
            pretty: ustr(""),
        };

        for file_match in matches_by_file {
            let path = file_match.file;
            let path_kind_group = self
                .path_kind_groups
                .entry(file_match.path_kind)
                .or_default();
            let qual_kind_group = path_kind_group
                .qual_kind_groups
                .entry(descriptor.clone())
                .or_insert_with(QualKindGroup::new);

            // ### line results
            let file_results =
                qual_kind_group
                    .path_hits
                    .entry(path)
                    .or_insert_with(|| FlattenedResultsByFile {
                        file: path,
                        line_spans: vec![],
                        tree: None,
                        rev: None,
                    });
            for text_match in file_match.matches {
                let path_line = format!("{}:{}", path, text_match.line_num);
                if !self.text_lines.insert(path_line.clone()) {
                    continue;
                }
                let line = &text_match.line_str;
                // (Each match on the line: where it is on the line, and what
                // its groups captured; the fuller engine's own, or the
                // pattern's on the line, since livegrep only gives the
                // first.)
                let mut matches: Vec<((usize, usize), Vec<Option<String>>)> =
                    if !text_match.hits.is_empty() {
                        text_match
                            .hits
                            .iter()
                            .map(|hit| {
                                let end = match hit.end_line == hit.start_line {
                                    true => hit.end as usize,
                                    false => line.len(),
                                };
                                ((hit.start as usize, end), hit.captures.clone())
                            })
                            .collect()
                    } else {
                        pattern
                            .map(|re| {
                                let groups = re.captures_len() > 1;
                                re.captures_iter(line)
                                    .filter_map(|captures| {
                                        let found = captures.get(0)?;
                                        if found.is_empty() {
                                            return None;
                                        }
                                        let texts = match groups {
                                            true => (1..captures.len())
                                                .map(|i| {
                                                    captures.get(i).map(|m| m.as_str().to_string())
                                                })
                                                .collect(),
                                            false => vec![],
                                        };
                                        Some(((found.start(), found.end()), texts))
                                    })
                                    .collect()
                            })
                            .unwrap_or_default()
                    };
                if matches.is_empty() {
                    let bounds = &text_match.bounds;
                    matches.push((
                        (
                            bounds.start.max(0) as usize,
                            bounds.end_exclusive.max(0) as usize,
                        ),
                        vec![],
                    ));
                }
                // (For a tally, every match, inside semantic results' tokens
                // or not.)
                if self
                    .text_pattern
                    .as_ref()
                    .is_some_and(|p| p.tally.is_some())
                {
                    for (i, ((start, end), texts)) in matches.iter().enumerate() {
                        let mut whole = line.get(*start..*end).unwrap_or_default().to_string();
                        if let Some(hit) = text_match.hits.get(i)
                            && hit.end_line > hit.start_line
                        {
                            for line_num in hit.start_line + 1..=hit.end_line {
                                let index = (line_num - text_match.line_num - 1) as usize;
                                let text = text_match.more_lines.get(index).map_or("", |t| t);
                                whole.push('\n');
                                whole.push_str(match line_num == hit.end_line {
                                    true => text.get(..hit.end as usize).unwrap_or(text),
                                    false => text,
                                });
                            }
                        }
                        self.captured
                            .push((path, text_match.line_num, whole, texts.clone()));
                    }
                }
                // (As the semantic results' tokens, without the indentation.)
                let indent = line.len() - line.trim_start().len();
                let tokens = self.path_line_tokens.get(&path_line);
                let (hits, captures): (Vec<(u32, u32)>, Vec<Vec<Option<String>>>) = matches
                    .into_iter()
                    .map(|((start, end), texts)| {
                        (
                            (
                                start.saturating_sub(indent) as u32,
                                end.saturating_sub(indent) as u32,
                            ),
                            texts,
                        )
                    })
                    .filter(|&((start, end), _)| {
                        start < end
                            && !tokens.is_some_and(|tokens| {
                                tokens.iter().any(|&(token_start, token_end)| {
                                    token_start <= start && end <= token_end
                                })
                            })
                    })
                    .unzip();
                if tokens.is_some() && hits.is_empty() {
                    continue;
                }
                // (A multi-line match's parts on its later lines.)
                let mut more_hits = vec![];
                for hit in &text_match.hits {
                    for line_num in hit.start_line + 1..=hit.end_line {
                        let Some(text) = text_match
                            .more_lines
                            .get((line_num - text_match.line_num - 1) as usize)
                        else {
                            continue;
                        };
                        let indent = text.len() - text.trim_start().len();
                        let end = match line_num == hit.end_line {
                            true => hit.end as usize,
                            false => text.len(),
                        };
                        if end > indent {
                            more_hits.push((line_num, 0, (end - indent) as u32));
                        }
                    }
                }
                let last_line = text_match.line_num + text_match.more_lines.len() as u32;
                let captures = match captures.iter().all(Vec::is_empty) {
                    true => vec![],
                    false => captures,
                };
                file_results.line_spans.push(FlattenedLineSpan {
                    key_line: text_match.line_num,
                    line_range: (text_match.line_num, last_line),
                    contents: line.trim().to_string(),
                    context: ustr(""),
                    contextsym: ustr(""),
                    hits,
                    repeated: tokens.is_some(),
                    recency: None,
                    recency_label: None,
                    pp: None,
                    ctxtra: vec![],
                    locks: vec![],
                    facets: None,
                    more_hits,
                    captures,
                    syms: vec![],
                });
            }
            // The suppressions could mean we don't actually need this path hit,
            // in which case we need to remove the file results.
            //
            // TODO: We should potentially back out the qual_kind_group and
            // path_kind_group here or have the `compile` step notice that the
            // path_hits is empty and so on.
            if file_results.line_spans.is_empty() {
                qual_kind_group.path_hits.remove(&path);
            } else {
                // ### path faceting (now that we know we're keeping the hits)
                let path_sans_filename = match path.rfind('/') {
                    Some(offset) => ustr(&path[0..offset + 1]),
                    None => ustr(""),
                };
                let mut path_pieces: Vec<Ustr> =
                    path_sans_filename.split_inclusive('/').map(ustr).collect();
                // drop the filename portion.  (A file at the top has no pieces.)
                path_pieces.truncate(path_pieces.len().saturating_sub(1));
                qual_kind_group
                    .path_facet
                    .place_item(path_pieces, path_sans_filename);
            }
        }
    }

    /// The results, limited to `file_limit` file name matches and `line_limit`
    /// lines in all, keeping those of the path kinds in `path_kind_order`
    /// first (and then any others by name), then by kind, then by path.
    pub fn compile(
        mut self,
        file_limit: usize,
        line_limit: usize,
        path_kind_order: &[Ustr],
    ) -> FlattenedResultsBundle {
        // The uses of the methods the queried ones override: possible virtual
        // calls of them, but those in the hierarchy's methods (the queried
        // ones, their overrides, the methods between, and their cousins),
        // which are calls of the methods they override from their overrides,
        // ex: `DOMEventTargetHelper::DisconnectFromOwner();` in an override
        // of it (super calls, non-virtual; an unqualified call there would be
        // a recursion), which are of what they override.  (Not other
        // qualified calls, ex: `Base::Method();` in another of a subclass's
        // methods, which the analysis doesn't tell from virtual ones.)
        let hierarchy: UstrSet = self.overview_nodes.iter().map(|node| node.sym).collect();
        let mut super_calls: UstrMap<u32> = UstrMap::default();
        for (descriptor, base, path_hits) in std::mem::take(&mut self.pending_virtual_uses) {
            let PathSearchResult {
                path,
                path_kind,
                lines,
                tree,
            } = path_hits;
            let (inside, outside): (Vec<_>, Vec<_>) = lines
                .into_iter()
                .partition(|line| hierarchy.contains(&line.contextsym));
            *super_calls.entry(base).or_default() += inside.len() as u32;
            for (relation, lines) in [
                (ResultRelation::Overridden, inside),
                (ResultRelation::VirtualUses, outside),
            ] {
                if !lines.is_empty() {
                    self.ingest_path_hits(
                        QualKindDescriptor {
                            relation: Some(relation),
                            ..descriptor.clone()
                        },
                        PathSearchResult {
                            path,
                            path_kind,
                            lines,
                            tree,
                        },
                        None,
                        None,
                        base,
                    );
                }
            }
        }
        for node in &mut self.overview_nodes {
            node.super_calls = super_calls.get(&node.sym).copied().unwrap_or(0);
        }

        let mut path_kind_groups: Vec<(Ustr, PathKindGroup)> =
            self.path_kind_groups.into_iter().collect();
        path_kind_groups.sort_by_key(|(path_kind, _)| {
            let order = path_kind_order.iter().position(|kind| kind == path_kind);
            (
                order.unwrap_or(path_kind_order.len()),
                path_kind.to_string(),
            )
        });
        let mut limits_hit = self.limits_hit;
        let (mut files, mut lines) = (0, 0);

        // The groups' relations, if they have several (ex: a method's own
        // results and those of the methods it overrides); which are left out
        // at first: the methods it overrides' definitions, its overrides'
        // and its cousins' (and an interface's method's overrides too, its
        // implementations, as the analysis has pure virtual methods'
        // declarations as definitions, without saying they're pure); but
        // none, if that would leave none.
        let relations: BTreeSet<ResultRelation> = path_kind_groups
            .iter()
            .flat_map(|(_, group)| group.qual_kind_groups.keys())
            .filter_map(|descriptor| descriptor.relation)
            .collect();
        let several = relations.len() > 1;
        let mut relation_excluded: Vec<ResultRelation> = relations
            .iter()
            .copied()
            .filter(|relation| {
                !matches!(
                    relation,
                    ResultRelation::Queried | ResultRelation::VirtualUses
                )
            })
            .collect();
        if !several || relation_excluded.len() == relations.len() {
            relation_excluded.clear();
        }
        // (The methods' and classes' hierarchies, and which of each other
        // they override or inherit from, if there's more than the queried
        // symbols, or more than the results followed.)
        let overview = self
            .overview_nodes
            .iter()
            .any(|node| {
                node.relation != OverviewRelation::Queried
                    || node.too_many.is_some()
                    || node.over_budget.is_some()
            })
            .then(|| {
                let mut seen = UstrSet::default();
                let mut nodes: Vec<OverviewNode> = self
                    .overview_nodes
                    .into_iter()
                    .filter(|node| seen.insert(node.sym))
                    .collect();
                for node in &mut nodes {
                    node.parents.retain(|sym| seen.contains(sym));
                }
                ResultsOverview { nodes }
            });

        let mut path_kind_results = vec![];
        for (path_kind, pk_group) in path_kind_groups {
            let mut file_names = pk_group.file_names;
            let room = file_limit
                .saturating_sub(files)
                .min(line_limit.saturating_sub(lines));
            if file_names.len() > room {
                file_names.truncate(room);
                limits_hit.insert(if files + room >= file_limit {
                    format!("file limit ({} files)", file_limit)
                } else {
                    format!("result count limit ({} results)", line_limit)
                });
            }
            files += file_names.len();
            lines += file_names.len();

            let mut kind_groups = vec![];
            for (descriptor, qk_group) in pk_group.qual_kind_groups {
                let mut facets = vec![];

                if let Some(facet) = qk_group.path_facet.compile() {
                    facets.push(facet);
                }

                let mut by_file: Vec<FlattenedResultsByFile> = vec![];
                for mut results in qk_group.path_hits.into_values() {
                    // Several results can be the same line (ex: several
                    // structured records of a declaration), which is one
                    // result, with the union of their ranges.
                    results
                        .line_spans
                        .sort_by_key(|x| (x.key_line, x.line_range));
                    results.line_spans.dedup_by(|later, earlier| {
                        if later.key_line != earlier.key_line {
                            return false;
                        }
                        earlier.line_range = (
                            earlier.line_range.0.min(later.line_range.0),
                            earlier.line_range.1.max(later.line_range.1),
                        );
                        earlier.hits.append(&mut later.hits);
                        earlier.hits.sort_unstable();
                        earlier.hits.dedup();
                        earlier.recency = earlier.recency.or(later.recency);
                        earlier.syms.append(&mut later.syms);
                        true
                    });
                    // (Whose symbols they are matters only for showing or
                    // leaving out each related symbol's results; see
                    // `FlattenedLineSpan::syms`.)
                    for span in &mut results.line_spans {
                        match several {
                            true => {
                                span.syms.sort_unstable();
                                span.syms.dedup();
                            }
                            false => span.syms.clear(),
                        }
                    }
                    // The path_hits within each file are not guaranteed to be
                    // sorted, so we sort them now.
                    results.line_spans.sort_by_key(|x| x.line_range);
                    let room = line_limit.saturating_sub(lines);
                    if results.line_spans.len() > room {
                        results.line_spans.truncate(room);
                        limits_hit.insert(format!("result count limit ({} results)", line_limit));
                    }
                    lines += results.line_spans.len();
                    if !results.line_spans.is_empty() {
                        by_file.push(results);
                    }
                }

                if !by_file.is_empty() {
                    kind_groups.push(FlattenedKindGroupResults {
                        kind: descriptor.kind,
                        pretty: descriptor.pretty,
                        relation: descriptor.relation.filter(|_| several),
                        facets,
                        by_file,
                    });
                }
            }

            if !file_names.is_empty() || !kind_groups.is_empty() {
                path_kind_results.push(FlattenedPathKindGroupResults {
                    path_kind,
                    file_names,
                    kind_groups,
                });
            }
        }

        FlattenedResultsBundle {
            path_kind_results,
            content_type: "text/plain".to_string(),
            limits_hit: limits_hit.into_iter().collect(),
            text_pattern: self.text_pattern,
            file_recency: BTreeMap::new(),
            token_history: None,
            tally: None,
            relation_excluded,
            overview,
            leftovers: None,
        }
    }
}

#[derive(Debug)]
pub struct CompileResultsCommand {
    pub args: CompileResults,
}

#[async_trait]
impl PipelineJunctionCommand for CompileResultsCommand {
    async fn execute(
        &self,
        server: &(dyn AbstractServer + Send + Sync),
        input: Vec<(String, PipelineValues)>,
    ) -> Result<PipelineValues> {
        let mut results = SearchResults::default();

        // We currently don't care about the name of the input because we only
        // match by type, but one could imagine a scenario in which they serve
        // as labels we want to propagate.  Text matches go last, since the
        // semantic results' tokens make matches inside them redundant.
        let mut text_inputs = vec![];
        let mut token_history = None;
        for (_, pipe_value) in input {
            match pipe_value {
                PipelineValues::FileMatches(fm) => {
                    if fm.limit_hit {
                        results
                            .limits_hit
                            .insert("file search hit limit".to_string());
                    }
                    results.ingest_file_match_hits(fm.file_matches);
                }
                PipelineValues::SymbolCrossrefInfoList(scil) => {
                    for info in scil.symbol_crossref_infos {
                        results.ingest_symbol(info)?;
                    }
                }
                PipelineValues::TextMatches(tm) => text_inputs.push(tm),
                PipelineValues::TokenHistory(th) => token_history = th.history,
                _ => {
                    return Err(ServerError::StickyProblem(ErrorDetails {
                        layer: ErrorLayer::ConfigLayer,
                        message: "compile-results got something weird".to_string(),
                    }));
                }
            }
        }

        for tm in text_inputs {
            if tm.limit_hit {
                results
                    .limits_hit
                    .insert("fulltext search hit limit".to_string());
            }
            if tm.timed_out {
                results
                    .limits_hit
                    .insert("fulltext search timeout".to_string());
            }
            let pattern = tm.pattern.as_ref().and_then(TextPattern::regex);
            if results.text_pattern.is_none() {
                results.text_pattern = tm.pattern;
            }
            results.ingest_fulltext_hits(tm.by_file, pattern.as_ref());
        }

        // The tree's path kinds' order (see per-file-info.toml), or router.py's.
        let mut path_kind_order: Vec<Ustr> = server
            .path_kinds()
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        if path_kind_order.is_empty() {
            path_kind_order = ["normal", "third_party", "test", "generated"]
                .into_iter()
                .map(ustr)
                .collect();
        }
        // (The tally, of all the matches, before the limits.)
        let tally = match &results.text_pattern {
            Some(TextPattern {
                tally: Some(which),
                capture_names,
                ..
            }) => Some(Tally::new(
                which,
                capture_names,
                &results.captured,
                !results.limits_hit.is_empty(),
            )?),
            _ => None,
        };
        let mut results_bundle =
            results.compile(self.args.file_limit, self.args.line_limit, &path_kind_order);
        results_bundle.tally = tally;

        // The history of the token searched for, if its last removals removed
        // more of its instances than the results have (see
        // `hyperblame::token_history`): ex: a class since renamed, whose
        // search finds the mentions left in comments.
        if let Some(history) = token_history
            && history.removed >= MIN_REMOVED
            && results_bundle.limits_hit.is_empty()
        {
            let results = results_bundle.line_spans().count()
                + results_bundle
                    .path_kind_results
                    .iter()
                    .map(|group| group.file_names.len())
                    .sum::<usize>();
            if history.removed as usize > results {
                results_bundle.token_history = Some(history);
            }
        }

        Ok(PipelineValues::FlattenedResultsBundle(results_bundle))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abstract_server::{TextBounds, TextMatchInFile};
    use crate::file_format::analysis::{LineRange, SearchResult};

    fn text_hits(path: &str, path_kind: &str, lines: u32) -> TextMatchesByFile {
        TextMatchesByFile {
            file: ustr(path),
            path_kind: ustr(path_kind),
            matches: (1..=lines)
                .map(|line_num| TextMatchInFile {
                    line_num,
                    bounds: TextBounds {
                        start: 0,
                        end_exclusive: 1,
                    },
                    line_str: format!("line {}", line_num),
                    hits: vec![],
                    more_lines: vec![],
                })
                .collect(),
        }
    }

    #[test]
    fn test_compile_limits() {
        let mut results = SearchResults::default();
        results.ingest_fulltext_hits(
            vec![
                text_hits("tests/a.js", "test", 2),
                text_hits("b.cpp", "normal", 5),
                text_hits("__GENERATED__/g.h", "generated", 1),
                text_hits("third_party/t.c", "third_party", 2),
            ],
            None,
        );
        let order: Vec<Ustr> = ["normal", "third_party", "test", "generated"]
            .into_iter()
            .map(ustr)
            .collect();
        let bundle = results.compile(10, 6, &order);
        // Core code's 5 lines, then 1 of third-party's 2, and none of the
        // tests' or generated code's.
        let kept: Vec<(&str, usize)> = bundle
            .path_kind_results
            .iter()
            .map(|pk| {
                let lines = pk.kind_groups.iter().flat_map(|kg| &kg.by_file);
                (
                    pk.path_kind.as_str(),
                    lines.map(|f| f.line_spans.len()).sum(),
                )
            })
            .collect();
        assert_eq!(kept, vec![("normal", 5), ("third_party", 1)]);
        assert_eq!(bundle.limits_hit, vec!["result count limit (6 results)"]);

        // Under the limits, everything is kept in that order.
        let mut results = SearchResults::default();
        results.ingest_fulltext_hits(
            vec![
                text_hits("tests/a.js", "test", 2),
                text_hits("b.cpp", "normal", 1),
            ],
            None,
        );
        let bundle = results.compile(10, 10, &order);
        let kinds: Vec<&str> = bundle
            .path_kind_results
            .iter()
            .map(|pk| pk.path_kind.as_str())
            .collect();
        assert_eq!(kinds, vec!["normal", "test"]);
        assert!(bundle.limits_hit.is_empty());
    }

    #[test]
    fn test_compile_merges_same_lines() {
        let line = |lineno: u32, peek: (u32, u32)| SearchResult {
            lineno,
            bounds: (0, 1),
            line: format!("line {}", lineno),
            context: ustr("C"),
            contextsym: ustr("#C"),
            peek_range: LineRange {
                start_lineno: peek.0,
                end_lineno: peek.1,
            },
            pp: Ustr::default(),
            ctxtra: Ustr::default(),
            ppx: Ustr::default(),
            also_contextsyms: Ustr::default(),
        };
        let mut results = SearchResults::default();
        // A declaration's several records on line 7 (ex: one with a peek
        // range, one without), and another result on line 9.
        results.ingest_path_hits(
            QualKindDescriptor {
                relation: Some(ResultRelation::Queried),
                kind: PresentationKind::Declarations,
                quality: SymbolQuality::ExplicitSymbol,
                pretty: ustr("C"),
            },
            PathSearchResult {
                path: ustr("a.h"),
                path_kind: ustr("normal"),
                lines: vec![
                    line(9, (0, 0)),
                    line(7, (7, 12)),
                    line(7, (0, 0)),
                    line(7, (6, 8)),
                ],
                tree: None,
            },
            None,
            None,
            ustr("_ZN1C"),
        );
        let bundle = results.compile(10, 10, &[ustr("normal")]);
        let spans: Vec<(u32, (u32, u32))> = bundle.path_kind_results[0].kind_groups[0].by_file[0]
            .line_spans
            .iter()
            .map(|span| (span.key_line, span.line_range))
            .collect();
        assert_eq!(spans, vec![(7, (6, 12)), (9, (9, 9))]);
    }

    #[test]
    fn test_fulltext_hits_outside_tokens() {
        let mut results = SearchResults::default();
        // A use of `Food` on line 3 (its token is bytes 0-4 of the line
        // without its indentation, as crossref has it), and the `Foo` method's
        // definition on line 5.
        let line = |lineno: u32, bounds: (u32, u32), text: &str| SearchResult {
            lineno,
            bounds,
            line: text.to_string(),
            context: ustr(""),
            contextsym: ustr(""),
            peek_range: LineRange {
                start_lineno: 0,
                end_lineno: 0,
            },
            pp: Ustr::default(),
            ctxtra: Ustr::default(),
            ppx: Ustr::default(),
            also_contextsyms: Ustr::default(),
        };
        for (sym, pretty, kind, lines) in [
            (
                "_Z4Food",
                "Food",
                PresentationKind::Uses,
                vec![line(3, (0, 4), "Food(\"Foo\");")],
            ),
            (
                "_Z3Foo",
                "Foo",
                PresentationKind::Definitions,
                vec![line(5, (5, 8), "void Foo() {")],
            ),
        ] {
            results.ingest_path_hits(
                QualKindDescriptor {
                    relation: Some(ResultRelation::Queried),
                    kind,
                    quality: SymbolQuality::ExplicitSymbol,
                    pretty: ustr(pretty),
                },
                PathSearchResult {
                    path: ustr("a.cpp"),
                    path_kind: ustr("normal"),
                    lines,
                    tree: None,
                },
                None,
                None,
                ustr(sym),
            );
        }
        let text_match = |line_num: u32, line_str: &str| {
            let start = line_str.to_lowercase().find("foo").unwrap() as i32;
            TextMatchInFile {
                line_num,
                bounds: TextBounds {
                    start,
                    end_exclusive: start + 3,
                },
                line_str: line_str.to_string(),
                hits: vec![],
                more_lines: vec![],
            }
        };
        let pattern = Regex::new("(?i)foo").unwrap();
        results.ingest_fulltext_hits(
            vec![TextMatchesByFile {
                file: ustr("a.cpp"),
                path_kind: ustr("normal"),
                matches: vec![
                    text_match(3, "  Food(\"Foo\");"),
                    text_match(5, "void Foo() {"),
                    text_match(7, "  // foo"),
                ],
            }],
            Some(&pattern),
        );
        let bundle = results.compile(10, 10, &[ustr("normal")]);
        let text = bundle.path_kind_results[0]
            .kind_groups
            .iter()
            .find(|group| group.kind == PresentationKind::TextualOccurrences)
            .unwrap();
        let hits: Vec<_> = text.by_file[0]
            .line_spans
            .iter()
            .map(|span| {
                (
                    span.key_line,
                    span.contents.as_str(),
                    span.hits.as_slice(),
                    span.repeated,
                )
            })
            .collect();
        // Line 3's string is a hit (its `Foo` in `Food` isn't), on a line the
        // use already shows, line 5's only match is the definition's token,
        // and line 7 has no semantic results.
        assert_eq!(
            hits,
            vec![
                (3, "Food(\"Foo\");", &[(6, 9)][..], true),
                (7, "// foo", &[(3, 6)][..], false)
            ]
        );
    }

    #[test]
    fn test_tally() {
        let names = vec![Some("kind".to_string()), None];
        let captured = vec![
            (
                ustr("a.cpp"),
                1,
                "meet(Couch&".to_string(),
                vec![Some("Couch".to_string()), None],
            ),
            (
                ustr("a.cpp"),
                5,
                "meet(Human&".to_string(),
                vec![Some("Human".to_string()), None],
            ),
            (
                ustr("b.cpp"),
                2,
                "meet(Couch&".to_string(),
                vec![Some("Couch".to_string()), Some("x".to_string())],
            ),
        ];
        let tally = Tally::new("kind", &names, &captured, false).unwrap();
        assert_eq!(tally.columns, vec!["kind"]);
        assert_eq!((tally.matches, tally.distinct), (3, 2));
        assert_eq!(tally.rows[0].values, vec![Some("Couch".to_string())]);
        assert_eq!((tally.rows[0].count, tally.rows[0].files), (2, 2));
        let tally = Tally::new("all", &names, &captured, true).unwrap();
        assert_eq!(tally.columns, vec!["kind", "2"]);
        assert_eq!(tally.distinct, 3);
        assert_eq!(
            Tally::new("2", &names, &captured, false).unwrap().columns,
            vec!["2"]
        );
        assert!(Tally::new("nope", &names, &captured, false).is_err());
        // (Without groups, the whole matches.)
        let tally = Tally::new("all", &[], &captured, false).unwrap();
        assert_eq!(tally.columns, vec!["match"]);
        assert_eq!(tally.rows[0].values, vec![Some("meet(Couch&".to_string())]);

        // (The query page's table, and its refusal box.)
        let render = |results: serde_json::Value, too_expensive: serde_json::Value| {
            let null = liquid::model::Value::Nil;
            let globals = liquid::object!({
                "results": liquid::model::to_value(&results).unwrap(),
                "query": "q",
                "interpretation": null.clone(),
                "dwim": null.clone(),
                "preset": "default",
                "preset_terms": "",
                "preset_description": "",
                "tree": "tests",
                "search_tree": "tests",
                "search_url": "/tests/search",
                "query_search": true,
                "search_rev": "",
                "search_push": "",
                "try_push": "",
                "try_base": "",
                "logs": null.clone(),
                "debug": false,
                "SYM_INFO_STR": "{}",
                "file_facets": null,
                "too_expensive": liquid::model::to_value(&too_expensive).unwrap(),
                "corrections": liquid::model::Value::Array(vec![]),
            });
            crate::templating::builder::build_and_parse_query_results()
                .render(&globals)
                .unwrap()
        };
        let tally = Tally::new("kind", &names, &captured, true).unwrap();
        let page = render(
            serde_json::json!({ "FlattenedResultsBundle": {
                "path_kind_results": [],
                "content_type": "text/plain",
                "tally": tally,
            }}),
            serde_json::Value::Null,
        );
        assert!(page.contains("2 distinct values in"), "{}", page);
        assert!(page.contains("<td><code>Couch</code></td>"));
        assert!(page.contains(r#"href="/tests/source/a.cpp#1""#));
        assert!(page.contains("the search stopped at a limit"));
        assert!(!page.contains("query-too-expensive"));
        let refused = crate::query_limits::TooExpensive {
            what: "re-history".to_string(),
            exceeded: vec![],
            details: vec!["it considered Foo".to_string()],
            hints: vec!["add path:".to_string()],
            tier: crate::query_limits::Tier::Browser,
            signed_in_allows: true,
        };
        let page = render(serde_json::json!([]), refused.to_json());
        assert!(page.contains(r#"class="query-too-expensive""#));
        assert!(page.contains("<li>it considered Foo</li>"));
        assert!(page.contains("<li>add path:</li>"));
        assert!(page.contains("Signed in, your limits would allow it."));
    }
}
