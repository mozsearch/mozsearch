use std::collections::{HashSet, VecDeque};

use async_trait::async_trait;
use clap::Args;
use ustr::Ustr;

use super::interface::{
    OverloadInfo, OverloadKind, PipelineCommand, PipelineValues, SymbolCrossrefInfo,
    SymbolCrossrefInfoList, SymbolMetaFlags, SymbolRelation, fallback_pretty,
};
use super::transforms::path_case;
use crate::cmd_pipeline::platforms::PlatformFilter;
use crate::file_format::analysis::SearchResult;
use crate::tree_sitter_support::preprocessor::PpAssumptions;

use crate::abstract_server::{AbstractServer, ErrorDetails, ErrorLayer, Result, ServerError};

/// Given a set of symbol crossref data, expand the set via relevant semantic
/// relationships like override set membership.  This is fundamentally entwined
/// with what information we want to present in search results and how we want
/// to present it.
#[derive(Debug, Args)]
pub struct CrossrefExpand {
    #[clap(long, value_parser, default_value = "100")]
    pub subclass_local_limit: u32,
    #[clap(long, value_parser, default_value = "400")]
    pub subclass_global_limit: u32,

    #[clap(long, value_parser, default_value = "100")]
    pub override_local_limit: u32,
    #[clap(long, value_parser, default_value = "400")]
    pub override_global_limit: u32,

    /// Keep only the results in files whose paths match a regexp (the query
    /// language's `path:` and `pathre:`, as the files and text it searches),
    /// once the symbols are expanded (the symbols stay, with their meta).
    #[clap(long, value_parser)]
    pub pathre: Option<String>,

    /// Leave out the results in files whose paths match a regexp (`-path:`).
    #[clap(long, value_parser)]
    pub not_pathre: Option<String>,

    /// Match the paths' case (`case:sensitive`); they ignore it otherwise, as
    /// a query's file search does.
    #[clap(long, value_parser)]
    pub case_sensitive: bool,

    /// Keep only the results' lines compiled with these macros defined
    /// (comma-separated; the query language's `ifdef:`), by their
    /// preprocessor conditionals (see `PpAssumptions`).
    #[clap(long, value_parser)]
    pub ifdef: Option<String>,

    /// Keep only the results' lines compiled with these macros undefined
    /// (`ifndef:`; ex: `DEBUG`, for what a release build compiles).
    #[clap(long, value_parser)]
    pub ifndef: Option<String>,

    /// Keep only results in files these platforms' builds analyze or package
    /// (comma-separated families, ex: `android`; the query language's
    /// `platform:`), or which aren't platform-specific (see `PlatformFilter`).
    #[clap(long, value_parser)]
    pub platform: Option<String>,

    /// Keep only results in files only these platforms' builds analyze or
    /// package (`platform-only:`, ex: `android,ios`).
    #[clap(long, value_parser)]
    pub platform_only: Option<String>,
}

impl CrossrefExpand {
    /// Which results' paths to keep, by `pathre` and `not_pathre`, if either
    /// says (see `CrossrefData::retain_paths`).
    fn path_filter(&self) -> Result<Option<Box<dyn Fn(&str) -> bool + Send + Sync>>> {
        let compile = |pattern: &Option<String>| -> Result<Option<regex::Regex>> {
            match pattern.as_deref().filter(|pattern| !pattern.is_empty()) {
                Some(pattern) => {
                    regex::Regex::new(&path_case(pattern.to_string(), self.case_sensitive))
                        .map(Some)
                        .map_err(|err| {
                            ServerError::StickyProblem(ErrorDetails {
                                layer: ErrorLayer::BadInput,
                                message: format!("Bad path pattern {:?}: {}", pattern, err),
                            })
                        })
                }
                None => Ok(None),
            }
        };
        let (pathre, not_pathre) = (compile(&self.pathre)?, compile(&self.not_pathre)?);
        if pathre.is_none() && not_pathre.is_none() {
            return Ok(None);
        }
        Ok(Some(Box::new(move |path: &str| {
            pathre.as_ref().is_none_or(|re| re.is_match(path))
                && !not_pathre.as_ref().is_some_and(|re| re.is_match(path))
        })))
    }
}

/// Crosseref expansion exists to help us:
/// 1. Provide relevant context to symbol results, like class hierarchies.
/// 2. Let us unify results that could be said to be conceptually equivalent but
///    which logistically involve distinct symbols.
///
/// Before the introduction of "structured" records, we unified results by
/// leveraging the ability to associate multiple symbols with a single
/// identifier.  Clever langage-specific analyses could do things like tie the
/// JS symbol and C++ getter and setter symbols to the identifier for an IDL
/// file, or associate all C++ overrides with every layer of their C++ class
/// ancestry.  This was generally amazing with the one downside that if you
/// searched for a specific sub-class's override by identifier that in turn was
/// overridden by its own sub-classes, you would also get its cousins' overrides
/// with no way in the UI to ignore the cousins.  One would have to arrive at
/// a symbol search that listed the unified list of symbols as would be produced
/// by the "search" context menu option and remove the symbols that were not of
/// interest.
///
/// Post-structured refactoring, an intentional decision has been made to have
/// mozsearch understand the semantic relationships explicitly so that analyses
/// don't have to do hacky things which destroy information and potentially
/// require other layers to have to undo or work-around cleverness, especially
/// since it doesn't scale across multiple langauge analyzers trying to be
/// clever in their own ways.  (These changes also allow for other meaningful
/// optimizations like replacing the jumps/searches ANALYSIS_DATA table with
/// crossref data and massively eliminating data duplication.)
///
/// Currently we still exist in a hybrid scenario, where overrides must be
/// manually traversed but IPC/IDL edges currently still involve the identifiers
/// lookup mechanism unifying things.  Our initial focus in this implementation
/// will be on the override set because this is where we've regressed some use
/// cases and we have tentative plans for faceting and diagramming.
#[derive(Debug)]
pub struct CrossrefExpandCommand {
    pub args: CrossrefExpand,
}

struct LimitGroup {
    kind: OverloadKind,
    local_limit: u32,
    // Hitting the global limit is a multi-step process, so we have to keep a
    // running tally.
    global_count: u32,
    global_limit: u32,
}

#[async_trait]
impl PipelineCommand for CrossrefExpandCommand {
    async fn execute(
        &self,
        server: &(dyn AbstractServer + Send + Sync),
        input: PipelineValues,
    ) -> Result<PipelineValues> {
        let source_crossrefs = match input {
            PipelineValues::SymbolCrossrefInfoList(scil) => scil,
            _ => {
                return Err(ServerError::StickyProblem(ErrorDetails {
                    layer: ErrorLayer::ConfigLayer,
                    message: "crossref-expand needs a CrossrefInfoList".to_string(),
                }));
            }
        };

        // Our approach here is derived from that of `traverse` because of the
        // inherent conceptual overlap and the implementation necessity to
        // ensure we only process a given symbol at most once.  Things are
        // simpler here, though, because we're just dealing with set membership
        // here, not edges (which can be erroneously elided if naively
        // supressing vertices without being aware of the tupling).
        //
        // That said, when our input set involves multiple symbols that exist
        // within the same connected groups but have different identifiers, we
        // will likely run into problems with the single `SymbolRelation` we use
        // to label each symbol.  We do take care to list distances in the enum,
        // but even a min() heuristic is potentially going to look weird.

        let mut to_traverse = VecDeque::new();
        let mut considered = HashSet::new();

        for info in source_crossrefs.symbol_crossref_infos {
            considered.insert(info.symbol);
            to_traverse.push_back((
                info.symbol,
                info.relation.clone(),
                info.quality.clone(),
                Some(info),
            ));
        }

        let mut expanded = vec![];

        // Running tallies for our limits.
        let mut override_limits = LimitGroup {
            kind: OverloadKind::Overrides,
            local_limit: self.args.override_local_limit,
            global_count: 0,
            global_limit: self.args.override_global_limit,
        };
        let mut subclass_limits = LimitGroup {
            kind: OverloadKind::Subclasses,
            local_limit: self.args.subclass_local_limit,
            global_count: 0,
            global_limit: self.args.subclass_global_limit,
        };

        let mut unknown_symbols = vec![];
        while let Some((symbol, relation, quality, maybe_info)) = to_traverse.pop_front() {
            let mut info = match maybe_info {
                Some(existing) => existing,
                None => {
                    let Some(fresh_info) = server.crossref_lookup(&symbol).await? else {
                        unknown_symbols.push(symbol);
                        continue;
                    };
                    let fallback = fallback_pretty(server, &symbol, &fresh_info).await?;
                    SymbolCrossrefInfo {
                        symbol,
                        crossref_info: fresh_info,
                        relation: relation.clone(),
                        quality,
                        overloads_hit: vec![],
                        flags: SymbolMetaFlags::default(),
                        fallback_pretty: fallback,
                    }
                }
            };

            // Given an optional iterator to symbols, if present, process it.
            // `use_relation` specifies the resulting relationship that should
            // be associated with the extracted symbol.
            // `use_limits` is the `LimitGroup` to adjust and apply.
            let mut proc_ptr =
                |syms: Option<&mut dyn ExactSizeIterator<Item = Ustr>>,
                 use_relation: SymbolRelation,
                 use_limits: Option<&mut LimitGroup>| {
                    if let Some(syms) = syms {
                        if let Some(limits) = use_limits {
                            if limits.local_limit > 0 && syms.len() as u32 > limits.local_limit {
                                info.overloads_hit.push(OverloadInfo {
                                    kind: limits.kind.clone(),
                                    // We're explicitly hanging off a symbol, so we don't need to
                                    // encode any other symbol here.
                                    sym: None,
                                    pretty: None,
                                    exist: syms.len() as u32,
                                    included: 0,
                                    local_limit: limits.local_limit,
                                    global_limit: 0,
                                });
                                return;
                            }
                            if limits.global_limit > 0
                                && limits.global_count + syms.len() as u32 > limits.global_limit
                            {
                                info.overloads_hit.push(OverloadInfo {
                                    kind: limits.kind.clone(),
                                    // We're explicitly hanging off a symbol, so we don't need to
                                    // encode any other symbol here.
                                    sym: None,
                                    pretty: None,
                                    exist: syms.len() as u32,
                                    included: 0,
                                    local_limit: 0,
                                    global_limit: limits.global_limit,
                                });
                                return;
                            }
                            limits.global_count += syms.len() as u32;
                        }
                        for usym in syms {
                            if considered.insert(usym) {
                                to_traverse.push_back((
                                    usym,
                                    use_relation.clone(),
                                    info.quality.clone(),
                                    None,
                                ));
                            }
                        }
                    }
                };

            // Build up our traversal lists based on the relation for the node
            // we're processing.  Our general approach is:
            // - `Queried` nodes are the roots of our search and all edges are
            //   possible.
            // - As we move down into descendant nodes we only continue to move
            //   in this direction because upward movement would be
            //   backtracking.
            // - As we move upward into ancestor nodes, there are new downward
            //   edges to consider, and we do consider these and label them
            //   cousins.  We rely on `considered` to avoid creating loops.
            // - We apply local and global (within this command) limits to avoid
            //   performing traversals of edge sets that are too large.  This is
            //   primarily about not trying to show all the subclasses of
            //   nsISupports or all the overrides of nsISupports::AddRef
            //   automatically without the user explicitly indicating that's
            //   what they want.

            let meta = info.crossref_info.meta.as_ref();

            let mut overridden_by = meta.map(|meta| meta.overridden_by_syms.iter().copied());
            let overridden_by = overridden_by
                .as_mut()
                .map(|i| i as &mut dyn ExactSizeIterator<Item = Ustr>);

            let mut overrides = meta.map(|meta| meta.overrides.iter().map(|o| o.sym));
            let overrides = overrides
                .as_mut()
                .map(|i| i as &mut dyn ExactSizeIterator<Item = Ustr>);

            let mut subclasses = meta.map(|meta| meta.subclass_syms.iter().copied());
            let subclasses = subclasses
                .as_mut()
                .map(|i| i as &mut dyn ExactSizeIterator<Item = Ustr>);

            let mut supers = meta.map(|meta| meta.supers.iter().map(|s| s.sym));
            let supers = supers
                .as_mut()
                .map(|i| i as &mut dyn ExactSizeIterator<Item = Ustr>);

            match &relation {
                SymbolRelation::Queried => {
                    proc_ptr(
                        overridden_by,
                        SymbolRelation::OverrideOf(symbol, 1),
                        Some(&mut override_limits),
                    );
                    proc_ptr(overrides, SymbolRelation::OverriddenBy(symbol, 1), None);
                    proc_ptr(
                        subclasses,
                        SymbolRelation::SubclassOf(symbol, 1),
                        Some(&mut subclass_limits),
                    );
                    proc_ptr(supers, SymbolRelation::SuperclassOf(symbol, 1), None);
                }
                SymbolRelation::OverriddenBy(root_sym, dist) => {
                    proc_ptr(
                        overrides,
                        SymbolRelation::OverriddenBy(*root_sym, dist + 1),
                        None,
                    );
                    proc_ptr(
                        overridden_by,
                        SymbolRelation::CousinOverrideOf(*root_sym, dist + 1),
                        Some(&mut override_limits),
                    );
                }
                SymbolRelation::OverrideOf(root_sym, dist) => {
                    proc_ptr(
                        overridden_by,
                        SymbolRelation::OverrideOf(*root_sym, dist + 1),
                        Some(&mut override_limits),
                    );
                }
                SymbolRelation::CousinOverrideOf(root_sym, dist) => {
                    proc_ptr(
                        overridden_by,
                        SymbolRelation::CousinOverrideOf(*root_sym, dist + 1),
                        Some(&mut override_limits),
                    );
                }
                SymbolRelation::SubclassOf(root_sym, dist) => {
                    proc_ptr(
                        subclasses,
                        SymbolRelation::SubclassOf(*root_sym, dist + 1),
                        Some(&mut subclass_limits),
                    );
                }
                SymbolRelation::SuperclassOf(root_sym, dist) => {
                    proc_ptr(
                        supers,
                        SymbolRelation::SuperclassOf(*root_sym, dist + 1),
                        None,
                    );
                    proc_ptr(
                        subclasses,
                        SymbolRelation::CousinClassOf(*root_sym, dist + 1),
                        Some(&mut subclass_limits),
                    );
                }
                SymbolRelation::CousinClassOf(root_sym, dist) => {
                    proc_ptr(
                        subclasses,
                        SymbolRelation::CousinClassOf(*root_sym, dist + 1),
                        Some(&mut subclass_limits),
                    );
                }
            }

            expanded.push(info);
        }

        // (The results in the paths asked for, of every symbol the expansion
        // found, ex: the overrides in them.)
        if let Some(keep) = self.args.path_filter()? {
            for info in &mut expanded {
                info.crossref_info.retain_paths(&keep);
            }
        }
        // (And those in the files of the platforms asked for.)
        if let Some(filter) = PlatformFilter::from_args(
            self.args.platform.as_deref(),
            self.args.platform_only.as_deref(),
        ) {
            for info in &mut expanded {
                info.crossref_info
                    .retain_paths(&|path| filter.keeps(&server.path_platforms(path)));
            }
        }
        // (And their lines compiled under the macros' assumptions: not in
        // branches that can't be, nor inside macros' expansions each of which
        // has a macro defined in such a branch (see `SearchResult::ppx`).)
        if let Some(assumptions) =
            PpAssumptions::from_lists(self.args.ifdef.as_deref(), self.args.ifndef.as_deref())
        {
            let expansions = server.pp_expansions().await?;
            let compiled = |line: &SearchResult| {
                !assumptions.excludes(&line.pp_stack())
                    && !expansions
                        .get(line.ppx.as_str())
                        .is_some_and(|conditions| assumptions.excludes_expansions(conditions))
            };
            for info in &mut expanded {
                // (A macro's uses, of a definition in such a branch, can't be
                // either, ex: MOZ_ASSERT's in `#ifdef DEBUG`, with
                // `ifndef:DEBUG`, rather than its other definition's.)
                if info.symbol.starts_with("M_")
                    && let Some(definitions) = &info.crossref_info.definitions
                    && !definitions.is_empty()
                    && definitions
                        .iter()
                        .flat_map(|result| result.lines.iter())
                        .all(|line| !compiled(line))
                {
                    info.crossref_info.retain_lines(&|_| false);
                    continue;
                }
                info.crossref_info.retain_lines(&compiled);
            }
        }

        Ok(PipelineValues::SymbolCrossrefInfoList(
            SymbolCrossrefInfoList {
                symbol_crossref_infos: expanded,
                unknown_symbols,
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::CrossrefExpand;
    use crate::file_format::analysis::PathSearchResult;
    use crate::file_format::crossref::CrossrefData;
    use clap::Parser;
    use ustr::ustr;

    #[derive(Parser)]
    struct Command {
        #[clap(flatten)]
        args: CrossrefExpand,
    }

    fn args(args: &[&str]) -> CrossrefExpand {
        Command::parse_from(std::iter::once("crossref-expand").chain(args.iter().copied())).args
    }

    /// `--pathre` and `--not-pathre` keep the results in the paths asked for
    /// (ignoring case), of every kind, and leave out the kinds left without
    /// any.
    #[test]
    fn test_path_filter() {
        let result = |path: &str| PathSearchResult {
            path: ustr(path),
            path_kind: ustr("normal"),
            lines: vec![],
            tree: None,
        };
        let mut data = CrossrefData {
            uses: Some(vec![
                result("dom/fs/A.cpp"),
                result("dom/ipc/B.cpp"),
                result("Dom/FS/test/C.cpp"),
            ]),
            definitions: Some(vec![result("dom/ipc/B.cpp")]),
            ..Default::default()
        };
        let keep = args(&["--pathre", "dom/fs", "--not-pathre", "test"])
            .path_filter()
            .unwrap()
            .unwrap();
        data.retain_paths(&keep);
        let paths = data
            .uses
            .iter()
            .flatten()
            .map(|result| result.path.to_string())
            .collect::<Vec<_>>();
        assert_eq!(paths, vec!["dom/fs/A.cpp"]);
        assert!(data.definitions.is_none());
        // (Without paths, there's no filter; a bad one is the input's problem.)
        assert!(args(&[]).path_filter().unwrap().is_none());
        assert!(args(&["--pathre", "("]).path_filter().is_err());
    }
}
