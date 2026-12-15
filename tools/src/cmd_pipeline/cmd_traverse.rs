use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use async_trait::async_trait;
use bitflags::bitflags;
use clap::Args;
use serde_json::{Value, json};
use tracing::trace;
use ustr::{Ustr, ustr};

use super::{
    diagram_mapping::DiagramMapping,
    interface::{OverloadInfo, OverloadKind, PipelineCommand, PipelineValues, SymbolMetaFlags},
    symbol_graph::{
        DerivedSymbolInfo, NamedSymbolGraph, SymbolBadge, SymbolGraphCollection,
        SymbolGraphEdgeSet, SymbolGraphNodeId, SymbolGraphNodeSet,
    },
};

use crate::{
    abstract_server::{AbstractServer, ErrorDetails, ErrorLayer, Result, ServerError},
    cmd_pipeline::symbol_graph::{EdgeDetail, EdgeKind, semantic_kind_is_callable},
    dataflow::summary::Category,
    file_format::{
        analysis::{BindingOwnerLang, BindingSlotKind, OntologySlotKind, PathSearchResult},
        crossref::Callee,
        ontology_mapping::{label_to_badge_info, pointer_kind_to_badge_info},
    },
};

/// A call diagram with its lambdas drawn by how they're called (crossref's
/// `classify_lambdas`, by ontology-mapping.toml's "callable:sync" and
/// "callable:async" labels on what calls them): one called synchronously
/// ("lambda:sync", ex: a `QM_TRY`'s cleanup, or what dom/quota's
/// `CollectWhile` is passed) is folded into the function making it (its
/// meta's `lambdaCreator`, added to the diagram if it isn't there), which
/// takes its edges, as it's part of what that function does; one called
/// later ("lambda:async", ex: a runnable's) keeps its node, with a "later"
/// badge and a `Later` edge from its creator, and none from what calls it
/// (ex: `RunnableFunction::Run`); and one it's unknown when it's called keeps
/// its node and edges, with a "called when?" badge.  None if the diagram has
/// no classified lambdas; else the graph, and what each folded lambda is
/// folded into.
async fn fold_lambdas(
    graph: &NamedSymbolGraph,
    node_set: &mut SymbolGraphNodeSet,
    edge_set: &mut SymbolGraphEdgeSet,
    server: &(dyn AbstractServer + Send + Sync),
) -> Result<
    Option<(
        NamedSymbolGraph,
        HashMap<SymbolGraphNodeId, SymbolGraphNodeId>,
    )>,
> {
    let nodes = graph.list_nodes();
    let mut folded: HashMap<SymbolGraphNodeId, SymbolGraphNodeId> = HashMap::new();
    let mut later: HashMap<SymbolGraphNodeId, SymbolGraphNodeId> = HashMap::new();
    for id in &nodes {
        let info = node_set.get(id);
        if !info.is_lambda() {
            continue;
        }
        let (sync, called_later) = (
            info.has_label("lambda:sync"),
            info.has_label("lambda:async"),
        );
        let creator = info
            .get_structured()
            .and_then(|meta| meta.extra.get("lambdaCreator"))
            .and_then(|creator| creator.as_str())
            .map(ustr);
        let depth = info.depth;
        let (Some(creator), true) = (creator, sync || called_later) else {
            node_set.get_mut(id).badges.push(SymbolBadge {
                pri: 0,
                label: ustr("called when?"),
                source_jump: None,
            });
            continue;
        };
        let (creator_id, _) = node_set.ensure_symbol(&creator, server, depth).await?;
        if sync {
            folded.insert(id.clone(), creator_id);
        } else {
            node_set.get_mut(id).badges.push(SymbolBadge {
                pri: 0,
                label: ustr("later"),
                source_jump: None,
            });
            later.insert(id.clone(), creator_id);
        }
    }
    if folded.is_empty() && later.is_empty() {
        return Ok(None);
    }
    // (A lambda's node: its own, or its creator's, if it's folded, or
    // theirs, for a lambda in a lambda.)
    let rep = |id: &SymbolGraphNodeId| {
        let mut id = id.clone();
        for _ in 0..16 {
            match folded.get(&id) {
                Some(creator) => id = creator.clone(),
                None => break,
            }
        }
        id
    };
    let mut out = NamedSymbolGraph::new(graph.name.clone());
    out.graph_attrs = graph.graph_attrs.clone();
    for id in &nodes {
        if !folded.contains_key(id) {
            out.ensure_node(id.clone());
        }
    }
    for (from, to, edge_id) in graph.list_edges() {
        // (Not into a folded lambda: its creator's making it, or its
        // callers' calls of it; nor into a lambda called later but from its
        // creator.)
        if folded.contains_key(&to) {
            continue;
        }
        if let Some(creator) = later.get(&to)
            && rep(&from) != rep(creator)
        {
            continue;
        }
        let (from, to) = (rep(&from), rep(&to));
        if from == to {
            continue;
        }
        let info = edge_set.get(&edge_id);
        let (kind, data) = (info.kind.clone(), info.data.clone());
        edge_set.ensure_edge_in_graph(from, to, kind, data, &mut out);
    }
    for (lambda, creator) in &later {
        let creator = rep(creator);
        edge_set.ensure_edge_in_graph(
            creator.clone(),
            lambda.clone(),
            EdgeKind::Later,
            vec![],
            &mut out,
        );
        edge_set.set_edge_kind(&creator, lambda, EdgeKind::Later);
    }
    let rep_map = folded.keys().map(|id| (id.clone(), rep(id))).collect();
    Ok(Some((out, rep_map)))
}

/// The calls a calls diagram leaves out, by diagram-mapping.toml's groups
/// (see `diagram_mapping`): infrastructure and generic data manipulation (ex:
/// assertions, `Result`'s methods, nsCOMPtr's operators, strings' methods),
/// unless `show-calls:` shows their group, or the diagram is of one (a root
/// is in it, ex: calls-from `nsTSubstring::Append` shows strings' methods).
/// It records which nodes call each group's functions, for the diagram's
/// legend (see `to_json`) and its nodes (ex: badges, which it doesn't have
/// yet).
struct LeftOutCalls {
    mapping: std::sync::Arc<DiagramMapping>,
    /// Whether each group's calls are shown.
    shown: Vec<bool>,
    /// The symbols' groups, once they're known (so that a symbol's group is
    /// the same once the traversal's dropped its data).
    groups_of: HashMap<Ustr, Option<usize>>,
    /// For each group, the functions of it that are called (and their
    /// pretty names), and the nodes calling them.
    calls: Vec<(BTreeMap<Ustr, Ustr>, HashSet<SymbolGraphNodeId>)>,
}

impl LeftOutCalls {
    fn new(mapping: std::sync::Arc<DiagramMapping>, show_calls: Option<&str>) -> Self {
        let shown = mapping.shown_groups(show_calls);
        let calls = vec![Default::default(); mapping.groups.len()];
        LeftOutCalls {
            mapping,
            shown,
            groups_of: HashMap::new(),
            calls,
        }
    }

    /// A symbol's group, by its pretty name alone (see
    /// `DiagramMapping::group_of_name`), if it has one, before its crossref
    /// data's looked up.
    fn group_of_name(&mut self, sym: Ustr, pretty: Ustr) -> Option<usize> {
        if let Some(group) = self.groups_of.get(&sym) {
            return *group;
        }
        let group = self.mapping.group_of_name(&pretty)?;
        self.groups_of.insert(sym, Some(group));
        Some(group)
    }

    /// A symbol's group, by its crossref data (see
    /// `DiagramMapping::group_of_symbol`): its definitions' paths, and
    /// whether it's a getter by its dataflow summary and calls nothing (its
    /// callees are the fields it reads, if any).
    fn group_of(&mut self, info: &DerivedSymbolInfo) -> Option<usize> {
        if let Some(group) = self.groups_of.get(&info.symbol) {
            return *group;
        }
        let paths: Vec<&str> = info
            .get_definitions()
            .into_iter()
            .flatten()
            .map(|def| def.path.as_str())
            .collect();
        let getter = info.crossref_info.as_ref().is_some_and(|ci| {
            ci.dataflow
                .as_ref()
                .is_some_and(|summary| summary.category == Category::Getter)
                && ci.callees.as_ref().is_none_or(|callees| {
                    callees
                        .iter()
                        .all(|callee| !semantic_kind_is_callable(&callee.kind))
                })
        });
        let group = self
            .mapping
            .group_of_symbol(&info.get_pretty(), &paths, getter);
        self.groups_of.insert(info.symbol, group);
        group
    }

    /// Shows the groups the roots are in (the diagram's of them).
    fn show_roots_groups(&mut self, roots: &[&DerivedSymbolInfo]) {
        for info in roots {
            if let Some(group) = self.group_of(info) {
                self.shown[group] = true;
            }
        }
    }

    /// Records the call of a group's function, and whether it's left out.
    fn leaves_out(
        &mut self,
        group: usize,
        caller: &SymbolGraphNodeId,
        callee: Ustr,
        pretty: Ustr,
    ) -> bool {
        let (callees, callers) = &mut self.calls[group];
        callees.insert(callee, pretty);
        callers.insert(caller.clone());
        !self.shown[group]
    }

    /// The groups whose functions are called, for the diagram's legend (see
    /// static/js/search.js's `addLegend`): each's key, name, why, whether
    /// it's shown, how many of its functions are called, the first of their
    /// pretty names, and the nodes calling them (by their symbols, and those
    /// of folded lambdas by their creators'; see `fold_lambdas`).
    fn to_json(
        &self,
        node_set: &SymbolGraphNodeSet,
        rep: Option<&HashMap<SymbolGraphNodeId, SymbolGraphNodeId>>,
    ) -> Value {
        const MAX_PRETTIES: usize = 16;
        let mut groups = vec![];
        for (i, (callees, callers)) in self.calls.iter().enumerate() {
            if callees.is_empty() {
                continue;
            }
            let group = &self.mapping.groups[i];
            let mut pretties: Vec<Ustr> = callees.values().copied().collect();
            pretties.sort();
            pretties.dedup();
            let mut caller_syms: Vec<Ustr> = callers
                .iter()
                .map(|id| {
                    let id = rep.and_then(|rep| rep.get(id)).unwrap_or(id);
                    node_set.get(id).symbol
                })
                .collect();
            caller_syms.sort();
            caller_syms.dedup();
            groups.push(json!({
                "group": group.group,
                "name": group.name,
                "why": group.why,
                "shown": self.shown[i],
                "count": pretties.len(),
                "callees": pretties.iter().take(MAX_PRETTIES).collect::<Vec<_>>(),
                "callers": caller_syms,
            }));
        }
        json!({
            // (No "label", so that the control panel leaves it out.)
            "name": "*left-out*",
            "groups": groups,
        })
    }
}

/// Processes piped-in crossref symbol data, recursively traversing the given
/// edges, building up a graph that also holds onto the crossref data for all
/// traversed symbols.
#[derive(Debug, Args)]
pub struct Traverse {
    /// The edge to traverse, currently one of: "uses", "callees", "class",
    /// "inheritance".
    #[clap(long, short, value_parser, default_value = "callees")]
    edge: String,

    /// Maximum traversal depth.  This used to have no limit because traversal
    /// will also be constrained by the applicable node-limit and our breadth
    /// first processing, but depth is now also used to limit the paths-between
    /// maximum path length, so we need to cap it to something that avoids worst
    /// case scenarios.  Honestly, 16 might be too high but should only result
    /// in pathological runtime rather than pathological memory usage.
    ///
    /// The default depth is set to 0 so it can vary if paths-between is enabled
    /// although we use a default depth of 8 for both right now, but it might
    /// make sense to crank paths-between back up to 10.
    #[clap(long, short, value_parser = clap::value_parser!(u32).range(0..=16), default_value = "0")]
    max_depth: u32,

    /// When enabled, the traversal will be performed with the higher
    /// paths-between-node-limit in effect, then the roots of the initial
    /// traversal will be used as pair-wise inputs to the all_simple_paths
    /// petgraph algorithm to derive a new graph which will be constrained to
    /// the normal "node-limit".
    #[clap(long, value_parser)]
    paths_between: bool,

    /// If specified, we will not drop symbol data beyond what is required for
    /// jumpref processing once a symbol has been processed.
    #[clap(long, value_parser)]
    retain_all_symbol_data: bool,

    /// Maximum number of nodes in a resulting graph.  When paths are involved,
    /// we may opt to add the entirety of the path that puts the graph over the
    /// node limit rather than omitting it.
    #[clap(long, value_parser = clap::value_parser!(u32).range(16..=1024), default_value = "384")]
    pub node_limit: u32,
    /// Maximum number of nodes in a graph being built to be processed by
    /// paths-between.
    #[clap(long, value_parser = clap::value_parser!(u32).range(16..=16384), default_value = "8192")]
    pub paths_between_node_limit: u32,
    /// Maximum number of paths to consider for paths-between.  This value has
    /// not been tested but is based on figuring 16 roots is a reasonable number
    /// of roots, and then we could allow growing that by 4.  No clue how this
    /// relates to actual performance.
    #[clap(long, value_parser = clap::value_parser!(u32).range(16..=1024), default_value = "256")]
    pub paths_limit: u32,

    /// When traversing a symbol's uses, include at most this many of its
    /// callers (the distinct callable contexts of its uses); see
    /// `OverloadKind::UsesCallers`.
    ///
    /// Note: we use a default of 0 because we differentiate the default based on
    /// whether paths-between is in use, but will use any value specified here.
    /// We don't impose a limit because our other node limits apply sufficiently well.
    #[clap(long, value_parser, default_value = "0")]
    pub caller_limit: u32,

    /// Include the uses in test files (by their path kind; see
    /// per-file-info.toml's `pathkind.test`) and in test frameworks' (see
    /// diagram-mapping.toml's `[tests]`), which uses traversals leave out
    /// otherwise, but of test code (`DiagramMapping::is_test_xref`): tests'
    /// calls (ex: gtests', mochitests') clutter diagrams of how the code calls
    /// itself.
    #[clap(long)]
    pub include_tests: bool,

    /// Also follow JS callers by their names (see `js_name_callers`), across
    /// the JS analyses (ex: from scip-typescript's
    /// `nsContextMenu#takeScreenshot`, to the context menu's command
    /// listener's `gContextMenu.takeScreenshot()`, in browser-context.js,
    /// which only js-analyze analyzes), as cross-language edges: so that a
    /// uses traversal goes up to the UI elements whose handlers call it (see
    /// ui_js.toml).
    #[clap(long)]
    pub js_names: bool,

    /// Traverse field member uses when the depth has this value or less.
    #[clap(long, value_parser = clap::value_parser!(i32).range(-1..=16), default_value = "-1")]
    pub traverse_field_member_uses: i32,

    /// If we see "field-member-uses" with this many hits, do not process any
    /// of the uses.
    #[clap(long, value_parser, default_value = "24")]
    pub skip_field_member_uses_at_count: u32,

    /// Pretty names of nodes to leave out, separated by commas (see
    /// `split_ignore_nodes`).
    #[clap(long, value_parser)]
    pub ignore_nodes: Option<String>,

    /// The groups of calls that calls diagrams leave out (diagram-mapping.toml's;
    /// see `LeftOutCalls`) to show, separated by commas, or "all"
    /// (`show-calls:` terms).
    #[clap(long, value_parser)]
    pub show_calls: Option<String>,

    /// For `--paths-between` over uses: only follow callers that are
    /// methods of classes on a path between the sources' and targets'
    /// classes in crossref's call roll-ups (see `file_format::rollup`), or
    /// that aren't methods, so the traversal needn't look up callers that
    /// can't lead to a source.  (Roll-ups keep only classes' biggest edges,
    /// so a path through a class's weak edges can be missed.)
    #[clap(long)]
    pub rollup_guide: bool,

    /// The linked trees (see `TreeConfigPaths::linked_trees`) whose symbols
    /// the traversal may reach, separated by commas (`tree:` terms), or all
    /// of them if none: ex: `tree:wubspecs` on wubspecs' spec algorithms'
    /// diagrams, for only the specs, without firefox-disco's implementations
    /// of their algorithms (their citations; see `Callee::implements`), or
    /// whichever other trees cite them.  (The traversal's own tree's symbols
    /// are always in.)
    #[clap(long, value_parser)]
    pub trees: Option<String>,

    /// The linked trees whose symbols the traversal leaves out, separated by
    /// commas (`-tree:` terms; see `trees`).
    #[clap(long, value_parser)]
    pub exclude_trees: Option<String>,

    /// A test (an environment's root, ex: an xpcshell test, or a mochitest
    /// page; `test:` terms) whose JS environments' code the diagram is about
    /// (see `js_environments::scope`): the uses in the files of other
    /// environments (other tests', their head files') aren't callers, nor are
    /// the symbols they define callees, as they can't share a global with it
    /// (ex: the other tests' calls of their harness's `ok`), but the uses in
    /// its environments' files are, test files or not, and those in files in
    /// no environment (ex: modules, product code) are as without it.  And a
    /// calls-from traversal goes down from a hook (see
    /// `AnalysisStructured::hooks`) to the test's definitions of it.
    #[clap(long, value_parser)]
    pub test: Option<String>,
}

impl Traverse {
    /// Whether the traversal may reach the symbols of the tree whose hits
    /// these are, if they're a linked tree's (see `trees` and
    /// `exclude_trees`).
    fn allows_tree(&self, tree: Option<Ustr>) -> bool {
        let Some(tree) = tree else {
            return true;
        };
        let listed = |list: &Option<String>| {
            list.as_deref()
                .is_some_and(|list| list.split(',').any(|name| name.trim() == tree.as_str()))
        };
        (self.trees.is_none() || listed(&self.trees)) && !listed(&self.exclude_trees)
    }
}

/// The classes on paths from `sources`' to `targets'` (by their call
/// roll-ups' edges, up to `depth` long), and the sources and targets.
async fn rollup_guided_classes(
    server: &(dyn AbstractServer + Send + Sync),
    sources: &[Ustr],
    targets: &[Ustr],
    depth: u32,
) -> Result<HashSet<Ustr>> {
    // (Breadth-first from each side, along callers' or callees' classes.)
    let mut reached: [HashSet<Ustr>; 2] = [HashSet::new(), HashSet::new()];
    for (side, starts) in [sources, targets].into_iter().enumerate() {
        let mut frontier: Vec<Ustr> = starts.to_vec();
        reached[side].extend(starts.iter().copied());
        for _ in 0..depth {
            let mut next = vec![];
            for class in &frontier {
                let Some(data) = server.crossref_lookup(class).await? else {
                    continue;
                };
                let mut neighbors: Vec<Ustr> = vec![];
                if let Some(rollup) = &data.call_rollup {
                    let edges = if side == 0 { &rollup.out } else { &rollup.into };
                    neighbors.extend(edges.iter().map(|edge| edge.sym));
                }
                // (Calls of a class's methods can be of its supers' and
                // subclasses' (virtual) methods, which traversals follow.)
                if let Some(meta) = &data.meta {
                    neighbors.extend(meta.supers.iter().map(|s| s.sym));
                    neighbors.extend(meta.subclass_syms.iter().copied());
                }
                for neighbor in neighbors {
                    if reached[side].insert(neighbor) {
                        next.push(neighbor);
                    }
                }
            }
            if next.is_empty() {
                break;
            }
            frontier = next;
        }
    }
    let mut allowed: HashSet<Ustr> = reached[0].intersection(&reached[1]).copied().collect();
    allowed.extend(sources.iter().copied());
    allowed.extend(targets.iter().copied());
    Ok(allowed)
}

/// The class a symbol is (for classes) or is a method of, by its structured
/// record.
fn class_of_info(info: &DerivedSymbolInfo) -> Option<Ustr> {
    let meta = info.get_structured()?;
    if meta.kind == "method" {
        meta.parent_sym
    } else if is_class_kind(&meta.kind) {
        Some(meta.sym)
    } else {
        None
    }
}

pub(crate) fn is_class_kind(kind: &str) -> bool {
    matches!(kind, "class" | "struct" | "union" | "interface")
}

#[derive(Debug)]
pub struct TraverseCommand {
    pub args: Traverse,
}

bitflags! {
    #[derive(Clone, Copy)]
    pub struct Traversals: u32 {
        const Super    = 0b00000001;
        const Subclass = 0b00000010;
    }
}

/// ### Theory of Operation
///
/// The crossref database can be thought of as a massive graph.  Each entry in
/// the crossref database is a symbol and also a node.  The crossref entry
/// contains references to other symbol nodes (particularly via the "meta"
/// structured information) as well as code location nodes which also provide
/// symbol nodes by way of their "contextsym".  (In the future we will likely
/// also infer additional graph relationships by looking at function call
/// arguments.)  There are other systems (ex: Kythe) which explicitly
/// represent their data in a graph database/triple-store, but a fundamental
/// searchfox design decision is to use a de-normalized representation and this
/// seems to be holding up for both performance and human comprehension
/// purposes.
///
/// This command is focused on efficiently deriving an interesting, useful, and
/// comprehensible sub-graph of that massive graph.  Although the current state
/// of implementation operates by starting from a set of nodes and enumerating
/// and considering graph edges dynamically, we could imagine that in the future
/// we might use some combination of pre-computation which could involve bulk /
/// batch processing.
///
/// ### Specific traversals
///
/// We potentially traverse all of the following crossref paths:
/// - "calls"
/// - "meta/fields":
/// - "meta/ontologySlots":
/// - "meta/overrides":
/// - "meta/overriddenBy":
/// - "meta/hooks": (upwards only)
/// - "meta/slotOwner":
/// - "uses":
///
#[async_trait]
impl PipelineCommand for TraverseCommand {
    /// By its graphs' node limits, each node's crossref data.  (Rough; see
    /// `memory_budget`.)
    fn estimate(&self, _server: &(dyn AbstractServer + Send + Sync)) -> u64 {
        use crate::memory_budget::mib;
        mib(64)
            + self.args.node_limit as u64 * mib(1) / 16
            + self.args.paths_between_node_limit as u64 * mib(1) / 32
    }

    #[allow(clippy::match_like_matches_macro)]
    async fn execute(
        &self,
        server: &(dyn AbstractServer + Send + Sync),
        input: PipelineValues,
    ) -> Result<PipelineValues> {
        const DEFAULT_MAX_DEPTH_FROM_TO: u32 = 8;
        const DEFAULT_MAX_DEPTH_BETWEEN: u32 = 8;
        const DEFAULT_CALLER_LIMIT_FROM_TO: u32 = 16;
        const DEFAULT_CALLER_LIMIT_BETWEEN: u32 = 96;

        let default_max_depth = if self.args.paths_between {
            DEFAULT_MAX_DEPTH_BETWEEN
        } else {
            DEFAULT_MAX_DEPTH_FROM_TO
        };

        let default_caller_limit = if self.args.paths_between {
            DEFAULT_CALLER_LIMIT_BETWEEN
        } else {
            DEFAULT_CALLER_LIMIT_FROM_TO
        };

        let max_depth = match self.args.max_depth {
            0 => default_max_depth,
            x => x,
        };
        let cil = match input {
            PipelineValues::SymbolCrossrefInfoList(cil) => cil,
            _ => {
                return Err(ServerError::StickyProblem(ErrorDetails {
                    layer: ErrorLayer::ConfigLayer,
                    message: "traverse needs a CrossrefInfoList".to_string(),
                }));
            }
        };

        let mut sym_node_set = SymbolGraphNodeSet::new();
        let mut sym_edge_set = SymbolGraphEdgeSet::new();
        let mut graph = NamedSymbolGraph::new("only".to_string());

        // (The test's environments, if it has any; see `Traverse::test`.)
        let env_scope = match &self.args.test {
            Some(test) => server.js_environment_scope(test).await?,
            None => None,
        };

        // A to-do list of nodes we have not yet traversed.
        let mut to_traverse = VecDeque::new();
        // Nodes that have been scheduled to be traversed or ruled out.  A node
        // in this set should not be added to `to_traverse`.
        let mut considered = HashSet::new();
        // Root set for paths-between use.
        let mut source_set = vec![];
        let mut target_set = vec![];

        let mut source_syms = vec![];
        let mut target_syms = vec![];

        let mut overloads_hit = vec![];

        let all_traversals_valid = Traversals::Super | Traversals::Subclass;

        // Propagate the starting symbols into the graph and queue them up for
        // traversal.
        for info in cil.symbol_crossref_infos {
            let is_source = info.flags.is_empty() || info.flags.contains(SymbolMetaFlags::Source);
            let is_target = info.flags.is_empty() || info.flags.contains(SymbolMetaFlags::Target);

            if is_target {
                to_traverse.push_back((info.symbol, info.get_pretty(), 0, all_traversals_valid));
            }
            considered.insert(info.symbol);

            let (sym_node_id, _info) = sym_node_set.add_symbol(DerivedSymbolInfo::new(
                info.symbol,
                Some(info.crossref_info),
                0,
            ));
            // Explicitly put the node in the graph so if we don't find any
            // edges, we still display the node.  This is important for things
            // like "class-diagram" where showing nothing is very confusing.
            graph.ensure_node(sym_node_id.clone());

            // TODO: do something to limit the size of the root-set.  The
            // combinatorial explosion for something like nsGlobalWindowInner is
            // just too silly.  This can added as an overload.
            if is_source {
                source_set.push(sym_node_id.clone());
                source_syms.push(info.symbol.clone());
            }
            if is_target {
                target_set.push(sym_node_id);
                target_syms.push(info.symbol.clone());
            }
        }

        let node_limit = if self.args.paths_between {
            self.args.paths_between_node_limit
        } else {
            self.args.node_limit
        };

        let caller_limit = match self.args.caller_limit {
            0 => default_caller_limit,
            x => x,
        };

        // (The classes worth following callers in, for `--rollup-guide`.)
        let guided_classes = if self.args.rollup_guide && self.args.paths_between {
            let classes = |set: &Vec<SymbolGraphNodeId>| -> Vec<Ustr> {
                let mut classes: Vec<Ustr> = set
                    .iter()
                    .filter_map(|id| class_of_info(sym_node_set.get(id)))
                    .collect();
                classes.sort();
                classes.dedup();
                classes
            };
            let sources = classes(&source_set);
            let targets = classes(&target_set);
            if sources.is_empty() || targets.is_empty() {
                None
            } else {
                Some(rollup_guided_classes(server, &sources, &targets, max_depth).await?)
            }
        } else {
            None
        };

        let stop_at_class_label = match self.args.edge.as_str() {
            "callees" => Some("calls-diagram:stop"),
            "class" => Some("class-diagram:stop"),
            "uses" => Some("uses-diagram:stop"),
            _ => None,
        };

        let traverse_callees = match self.args.edge.as_str() {
            "callees" => true,
            _ => false,
        };
        let traverse_fields = match self.args.edge.as_str() {
            "class" => true,
            _ => false,
        };
        // Being able to see the field-member-uses is potentially invaluable,
        // but this really needs additional hueristics to be usable, so only
        // turn this on if explicitly specified for now.
        //
        // TODO: Improve heuristics to allow use of field-member-uses.
        //
        // The general issues:
        // - The fan-out is potentially graph-ruining.  Using an example of
        //   `BlobImpl`, we really do want to show `Blob`
        let traverse_field_member_uses = match self.args.edge.as_str() {
            "class" => self.args.traverse_field_member_uses,
            _ => -1,
        };
        let traverse_overridden_by = match self.args.edge.as_str() {
            "inheritance" => true,
            // For callees, if we have traversed to a specific method, we do
            // care about any further overrides.
            "callees" => true,
            _ => false,
        };
        let traverse_overrides = match self.args.edge.as_str() {
            "inheritance" => true,
            "uses" => true,
            // We intentionally do not traverse upwards here for the callees
            // case; only downwards in the "overridden_by" case above.
            _ => false,
        };
        // A test's function a harness calls by its name, a hook's definition
        // (see `AnalysisStructured::hooks`), is called where the hook is used:
        // upwards in the "uses" case, as overrides are.  But not downwards
        // from a hook, which has no list of its definitions: a calls-from
        // diagram stops at it, rather than going into every test.
        let traverse_hooks = self.args.edge == "uses";
        let traverse_subclasses = match self.args.edge.as_str() {
            "class" => true,
            "inheritance" => true,
            _ => false,
        };
        let traverse_superclasses = match self.args.edge.as_str() {
            "class" => true,
            "inheritance" => true,
            _ => false,
        };
        let traverse_uses = match self.args.edge.as_str() {
            "uses" => true,
            _ => false,
        };

        let ignore_node_set: HashSet<String> = match &self.args.ignore_nodes {
            Some(s) => split_ignore_nodes(s).into_iter().collect(),
            _ => HashSet::new(),
        };

        // (What test code is, beyond test files: see `include_tests`.)
        let tests_mapping = server.diagram_mapping();
        let is_test_code = |xref: &crate::file_format::crossref::CrossrefData| match &tests_mapping
        {
            Some(mapping) => mapping.is_test_xref(xref),
            None => xref.is_test_code(),
        };
        let is_test_path = |path_kind: &str, path: &str| match &tests_mapping {
            Some(mapping) => mapping.is_test_path(path_kind, path),
            None => path_kind == "test",
        };

        // The calls a calls diagram leaves out, but those of the groups its
        // roots are in (see `LeftOutCalls`).
        let mut left_out = match traverse_callees {
            true => server.diagram_mapping().map(|mapping| {
                let mut left_out = LeftOutCalls::new(mapping, self.args.show_calls.as_deref());
                let roots: Vec<&DerivedSymbolInfo> = source_set
                    .iter()
                    .chain(target_set.iter())
                    .map(|id| sym_node_set.get(id))
                    .collect();
                left_out.show_roots_groups(&roots);
                left_out
            }),
            false => None,
        };

        // General operation:
        // - We pull a node to be traversed off the queue.  This ends up breadth
        //   first.
        // - We check if we already have the crossref info for the symbol and
        //   look it up if not.  There's an asymmetry here between the initial
        //   set of symbols we're traversing from which we already have cached
        //   values for and the new edges we discover, but it's not a concern.
        // - We traverse the list of edges.
        // (How many of the queue's first items' symbols were prefetched: once
        // they're processed, the items they queued, the next depth's, are, at
        // once; see `AbstractServer::prefetch_crossref`.)
        let mut prefetched = 0;
        loop {
            if prefetched == 0 {
                let room =
                    (node_limit as usize).saturating_sub(sym_node_set.symbol_crossref_infos.len());
                let syms: Vec<Ustr> = to_traverse
                    .iter()
                    .take(room)
                    .map(|(sym, ..)| *sym)
                    .collect();
                server.prefetch_crossref(&syms).await;
                prefetched = to_traverse.len();
            }
            let Some((sym, pretty, depth, cur_traversals)) = to_traverse.pop_front() else {
                break;
            };
            prefetched -= 1;
            if sym_node_set.symbol_crossref_infos.len() as u32 >= node_limit {
                trace!(sym = %sym, depth, "stopping because of node limit");
                overloads_hit.push(OverloadInfo {
                    kind: OverloadKind::NodeLimit,
                    sym: Some(sym.to_string()),
                    pretty: Some(pretty.to_string()),
                    exist: 0,
                    included: node_limit,
                    local_limit: 0,
                    global_limit: node_limit,
                });
                to_traverse.clear();
                break;
            };

            trace!(sym = %sym, depth, "processing");
            let next_depth = depth + 1;
            // Note that we will regularly end up dropping our `sym_info` borrow
            // as we issue other calls to `ensure_symbol`.  In those cases, we
            // can efficiently re-acquire a reference to our sym_info through
            // `sym_node_set.get` or `sym_node_set.get_mut`.  Because we
            // regularly go async, using `Rc` isn't a great alternative because
            // it's not Send so we would need to step up to `Arc` and we don't
            // really need that.
            let (sym_id, sym_info) = sym_node_set.ensure_symbol(&sym, server, depth).await?;

            if let Some(stop_at_label) = &stop_at_class_label
                && let Some(labels) = sym_info.get_structured().map(|meta| &meta.labels).clone()
            {
                let mut skip_symbol = false;
                for label in labels {
                    if label.as_str() == *stop_at_label {
                        // Don't process the fields if we see a stop.  This is something
                        // manually specified in ontology-mapping.toml currently.
                        skip_symbol = true;
                    }
                }
                // only skip if this isn't the requested symbol (depth == 0)
                if depth > 0 && skip_symbol {
                    if !self.args.retain_all_symbol_data {
                        sym_info.reduce_memory_usage_by_dropping_non_jumpref_info();
                    }
                    continue;
                }
            }

            // ## Clone the slotOwner now before engaging in additional borrows.
            let slot_owner = sym_info
                .get_structured()
                .and_then(|meta| meta.slot_owner.as_ref())
                .cloned();

            if traverse_fields {
                // Traverse the fields out of this class
                // Note that depth won't stop us from showing a class's fields,
                // just whether we process the target symbol!
                if let Some(fields) = sym_info.get_structured().map(|meta| &meta.fields).cloned() {
                    for field in fields {
                        let mut show_field = !field.labels.is_empty();
                        // Attempt to mark the fields with the subsystem of the field's target class
                        // so that we can group fields by which subsystem they're related to.
                        // Because we propagate subsystems from IDL definitions through to their
                        // bindings, this should also end up working for generated bindings.
                        let mut effective_subsystem = None;

                        let mut targets = vec![];
                        for ptr_info in &field.pointer_info {
                            show_field = true;
                            let (target_id, target_info) = sym_node_set
                                .ensure_symbol(&ptr_info.sym, server, next_depth)
                                .await?;

                            let target_pretty =
                                match target_info.get_structured().map(|meta| meta.pretty) {
                                    Some(pretty) => pretty,
                                    _ => ustr(""),
                                };
                            if ignore_node_set.contains(&*target_pretty) {
                                continue;
                            }

                            // In cases where we have multiple pointer_infos for a field, we
                            // arbitrarily picking the first one for now.
                            // XXX For maps, we probably should be favoring the value over the key,
                            // which would suggest we should pick the last va
                            if effective_subsystem.is_none() {
                                effective_subsystem = target_info.get_subsystem();
                            }

                            // XXX consider moving the mapping here to the ontology file
                            // or something that's not source code.
                            let (pri, edge_kind, use_badge, use_class) =
                                pointer_kind_to_badge_info(&ptr_info.kind);
                            targets.push((
                                target_id,
                                pri,
                                edge_kind,
                                use_badge,
                                vec![EdgeDetail::HoverClass(use_class.to_string())],
                            ));

                            if !considered.insert(ptr_info.sym) {
                                continue;
                            }
                            if next_depth >= max_depth {
                                overloads_hit.push(OverloadInfo {
                                    kind: OverloadKind::DepthLimitOnFieldPointer,
                                    sym: Some(ptr_info.sym.to_string()),
                                    pretty: Some(target_pretty.to_string()),
                                    exist: next_depth,
                                    included: depth + 1,
                                    local_limit: 0,
                                    global_limit: max_depth,
                                });
                                continue;
                            }
                            trace!(sym = ptr_info.sym.as_str(), "scheduling pointee sym");
                            to_traverse.push_back((
                                ptr_info.sym,
                                target_pretty,
                                next_depth,
                                all_traversals_valid,
                            ));
                        }

                        if !show_field {
                            continue;
                        }
                        let (field_id, field_info) = sym_node_set
                            .ensure_symbol(&field.sym, server, next_depth)
                            .await?;
                        field_info.effective_subsystem = effective_subsystem;
                        for label in &field.labels {
                            // XXX like above, consider moving the emoji label mapping here to
                            // the ontology file or elsewhere.
                            let Some((pri, shorter_label)) = label_to_badge_info(&label) else {
                                continue;
                            };
                            field_info.badges.push(SymbolBadge {
                                pri,
                                label: ustr(shorter_label),
                                source_jump: None,
                            });
                        }
                        for (tgt_id, pri, edge_kind, ptr_badge, edge_details) in targets {
                            field_info.badges.push(SymbolBadge {
                                pri,
                                label: ustr(ptr_badge),
                                source_jump: None,
                            });
                            sym_edge_set.ensure_edge_in_graph(
                                field_id.clone(),
                                tgt_id,
                                edge_kind,
                                edge_details,
                                &mut graph,
                            );
                        }
                    }
                }
            }

            if depth as i32 <= traverse_field_member_uses {
                // Find the places where this type is used as a field member.
                //
                // A hack/simplification we do here is just add the class and leave
                // it up to the traversal of the class to generate the field edge
                // for us.  We don't need to worry about weirdness with the depth
                // threshold here because our logic above will always process the
                // class's fields; the field traversal is not a separate step with
                // its own depth addition.
                let sym_info = sym_node_set.get(&sym_id);
                let member_uses = sym_info
                    .crossref_info
                    .as_ref()
                    .and_then(|ci| ci.field_member_uses.clone())
                    .unwrap_or_default();

                if member_uses.len() as u32 >= self.args.skip_field_member_uses_at_count {
                    overloads_hit.push(OverloadInfo {
                        kind: OverloadKind::FieldMemberUses,
                        sym: Some(sym.to_string()),
                        pretty: Some(pretty.to_string()),
                        exist: member_uses.len() as u32,
                        included: 0,
                        local_limit: self.args.skip_field_member_uses_at_count,
                        global_limit: 0,
                    });
                } else if next_depth >= max_depth {
                    overloads_hit.push(OverloadInfo {
                        kind: OverloadKind::DepthLimitOnFieldMemberUses,
                        sym: Some(sym.to_string()),
                        pretty: Some(pretty.to_string()),
                        exist: next_depth,
                        included: depth + 1,
                        local_limit: 0,
                        global_limit: max_depth,
                    });
                } else {
                    for target in member_uses {
                        let (_target_id, target_info) = sym_node_set
                            .ensure_symbol(&target.sym, server, next_depth)
                            .await?;

                        let target_pretty =
                            match target_info.get_structured().map(|meta| meta.pretty) {
                                Some(pretty) => pretty,
                                _ => ustr(""),
                            };
                        if ignore_node_set.contains(&*target_pretty) {
                            continue;
                        }

                        // we already considered depth in the outer condition
                        if !considered.insert(target_info.symbol) {
                            continue;
                        }
                        trace!(sym = target.sym.as_str(), "scheduling field-member-use");
                        to_traverse.push_back((
                            target_info.symbol,
                            target_pretty,
                            next_depth,
                            all_traversals_valid,
                        ));
                    }
                }
            }

            // An IPDL union's variant's enumerator (its `Type`'s `T<variant>`,
            // ex: `CacheOpArgs::TCacheMatchArgs`), the context of the calls in
            // the code handling the variant (see ipdl_unions_cpp.toml), in a
            // uses traversal: what makes the union from the variant, its
            // variant's `constructor` slots (ex: `CacheOpArgs(CacheMatchArgs&&)`,
            // which Cache::Match calls), from their callers, rather than its
            // own uses (the union's generated code, and the tests' labels);
            // and between them, the messages whose parameters carry the union
            // (ex: PCache::PCacheOp's and PCacheStorage::PCacheOp's
            // `CacheOpArgs aOpArgs`; its uses in IPDL files' contexts), as
            // leaves, since their other senders send its other variants.
            if self.args.edge == "uses"
                && let Some(owner) = slot_owner.as_ref().filter(|owner| {
                    owner.props.owner_lang == BindingOwnerLang::Idl
                        && owner.props.slot_kind == BindingSlotKind::Const
                        && owner.sym.starts_with("IPDL_")
                })
            {
                let (_, variant_info) = sym_node_set
                    .ensure_symbol(&owner.sym, server, next_depth)
                    .await?;
                let constructors = variant_info.get_binding_slot_syms(BindingSlotKind::Constructor);
                let union = variant_info
                    .get_structured()
                    .and_then(|meta| meta.parent_sym);
                // (The messages carrying the union: those whose parameters
                // are of its type, or of a struct's or union's type it's in,
                // through up to MAX_UNION_CONTAINERS of them, ex:
                // BufferDescriptor's, a field of SurfaceDescriptorBuffer, a
                // variant of SurfaceDescriptor, which PTexture's carry; by the
                // types' uses in IPDL files, whose contexts are messages'
                // parameters, `IPC_<message>__<param>`, or structs' fields
                // and unions' variants, whose parents are their containers.
                // Each with its chain of containers, the shortest.)
                let mut carriers: Vec<(Vec<Ustr>, Ustr)> = vec![];
                let mut visited: HashSet<Ustr> = HashSet::new();
                let mut queue: VecDeque<(Ustr, Vec<Ustr>)> =
                    union.into_iter().map(|union| (union, vec![])).collect();
                while let Some((ty, chain)) = queue.pop_front() {
                    if !visited.insert(ty) {
                        continue;
                    }
                    let (_, ty_info) = sym_node_set.ensure_symbol(&ty, server, next_depth).await?;
                    let mut contexts: Vec<Ustr> = vec![];
                    for hits in ty_info
                        .crossref_info
                        .as_ref()
                        .and_then(|ci| ci.uses.as_ref())
                        .into_iter()
                        .flatten()
                        .filter(|hits| {
                            hits.path.ends_with(".ipdl") || hits.path.ends_with(".ipdlh")
                        })
                    {
                        for line in &hits.lines {
                            if !contexts.contains(&line.contextsym) {
                                contexts.push(line.contextsym);
                            }
                        }
                    }
                    for context in contexts {
                        if let Some((message, _)) = context
                            .strip_prefix("IPC_")
                            .and_then(|rest| rest.rsplit_once("__"))
                        {
                            let message = ustr(&format!("IPC_{}", message));
                            if carriers.len() < MAX_UNION_MESSAGES
                                && !carriers.iter().any(|(_, other)| *other == message)
                            {
                                carriers.push((chain.clone(), message));
                            }
                            continue;
                        }
                        if !context.starts_with("IPDL_") || chain.len() >= MAX_UNION_CONTAINERS {
                            continue;
                        }
                        let (_, member_info) = sym_node_set
                            .ensure_symbol(&context, server, next_depth)
                            .await?;
                        if let Some(container) = member_info
                            .get_structured()
                            .and_then(|meta| meta.parent_sym)
                            .filter(|parent| {
                                parent.starts_with("IPDL_") && !visited.contains(parent)
                            })
                        {
                            let mut chain = chain.clone();
                            chain.push(container);
                            queue.push_back((container, chain));
                        }
                    }
                }
                // (The messages' edges to the enumerator, the chains' edges,
                // and the first hops, which the constructors' edges go to.)
                let mut first_hops: Vec<SymbolGraphNodeId> = vec![];
                for (chain, message) in &carriers {
                    let mut ids = vec![];
                    for sym in chain.iter().chain(std::iter::once(message)) {
                        let (id, info) =
                            sym_node_set.ensure_symbol(sym, server, next_depth).await?;
                        let pretty = info
                            .get_structured()
                            .map(|meta| meta.pretty)
                            .unwrap_or_else(|| ustr(""));
                        if ignore_node_set.contains(&*pretty) {
                            ids.clear();
                            break;
                        }
                        considered.insert(*sym);
                        ids.push(id);
                    }
                    let Some(message_id) = ids.last().cloned() else {
                        continue;
                    };
                    sym_edge_set.ensure_edge_in_graph(
                        message_id,
                        sym_id.clone(),
                        EdgeKind::IPC,
                        vec![],
                        &mut graph,
                    );
                    for pair in ids.windows(2) {
                        sym_edge_set.ensure_edge_in_graph(
                            pair[0].clone(),
                            pair[1].clone(),
                            EdgeKind::Default,
                            vec![],
                            &mut graph,
                        );
                    }
                    if !first_hops.contains(&ids[0]) {
                        first_hops.push(ids[0].clone());
                    }
                }
                for constructor in constructors {
                    let (constructor_id, constructor_info) = sym_node_set
                        .ensure_symbol(&constructor, server, next_depth)
                        .await?;
                    let constructor_pretty = constructor_info
                        .get_structured()
                        .map(|meta| meta.pretty)
                        .unwrap_or_else(|| ustr(""));
                    if ignore_node_set.contains(&*constructor_pretty) {
                        continue;
                    }
                    match first_hops.is_empty() {
                        true => sym_edge_set.ensure_edge_in_graph(
                            constructor_id,
                            sym_id.clone(),
                            EdgeKind::IPC,
                            vec![],
                            &mut graph,
                        ),
                        false => {
                            for hop in &first_hops {
                                sym_edge_set.ensure_edge_in_graph(
                                    constructor_id.clone(),
                                    hop.clone(),
                                    EdgeKind::Default,
                                    vec![],
                                    &mut graph,
                                );
                            }
                        }
                    }
                    if considered.insert(constructor) && next_depth < max_depth {
                        to_traverse.push_back((
                            constructor,
                            constructor_pretty,
                            next_depth,
                            all_traversals_valid,
                        ));
                    }
                }
                continue;
            }

            // Check whether to traverse a parent binding slot relationship.
            if let Some(slot_owner) = slot_owner {
                // There are a few possibilities with a binding slot.  It can be
                // a binding type that is:
                //
                // IDL-Based:
                //
                // 1. An IPC `Recv` where the "uses" of this method will only be
                //    plumbing that is distracting and should be elided in favor
                //    of showing all `Send` calls instead.
                // 2. An XPIDL-like method implementation that can be called
                //    through either a cross-language glue layer like XPConnect
                //    which requires processing the slots or directly as the
                //    implementation does not have to go through a glue layer
                //    but can be called directly.  In this case, we do want to
                //    process uses directly.
                // 3. Support logic like an `EnablingPref` or `EnablingFunc` and
                //    any use of the symbol is terminal and should not be
                //    (erroneously) treated as somehow triggering the WebIDL
                //    functions which it is enabling for.
                //
                // Cross-language bindings like JNI-wrappers:
                //
                // There's a major divergence here between IDL bindings and cross-language
                // bindings like JNI wrappers.  For IDL, the owner slot is the IDL symbol
                // symbol, but for cross-language wrappers, the owner slot is the
                // implementing language.  (That way, if there are multiple language
                // bindings, they all have a parent of the implementing method, and
                // the implementing method has a list of all of the other-language bindings
                // that reference it.)
                let (should_traverse, skip_remainder, traverse_slot, outbound_edge, edge_kind) =
                    match (slot_owner.props.owner_lang, slot_owner.props.slot_kind) {
                        // Enabling funcs and constants don't count as interesting
                        // uses in either direction; they are support.
                        (
                            _,
                            BindingSlotKind::EnablingPref
                            | BindingSlotKind::EnablingFunc
                            | BindingSlotKind::Const,
                        ) => (false, false, None, false, EdgeKind::Default),
                        // For callees, draw an outbound IPC edge to the "recv" slot via the IDL symbol
                        (_, BindingSlotKind::Send) => (
                            self.args.edge == "callees",
                            true,
                            Some(BindingSlotKind::Recv),
                            true,
                            EdgeKind::IPC,
                        ),
                        // For uses, draw an inbound IPC edge from the "send" slot via the IDL symbol
                        (_, BindingSlotKind::Recv) => (
                            self.args.edge == "uses",
                            true,
                            Some(BindingSlotKind::Send),
                            false,
                            EdgeKind::IPC,
                        ),
                        // For IDL bindings, we want an upward (inbound) edge from the IDL symbol
                        (BindingOwnerLang::Idl, _) => {
                            (true, false, None, false, EdgeKind::Implementation)
                        }
                        (BindingOwnerLang::Glean, _) => {
                            (true, false, None, false, EdgeKind::Implementation)
                        }
                        // Cross-language binding class relationships are weird because
                        // the bindings inside are bidirectional, so let's ignore them.
                        (_, BindingSlotKind::Class) => {
                            (false, false, None, false, EdgeKind::Default)
                        }
                        // This leaves us with cross-language bindings where the slot owner is always the
                        // implementation symbol so slotOwner is always aligned with "callees"; the "uses"
                        // edges hammen when processing bindingSlots.
                        (_, _) => (
                            self.args.edge == "callees",
                            true,
                            None,
                            true,
                            EdgeKind::CrossLanguage,
                        ),
                    };
                if should_traverse {
                    let (owner_id, owner_info) = sym_node_set
                        .ensure_symbol(&slot_owner.sym, server, next_depth)
                        .await?;

                    let owner_pretty = match owner_info.get_structured().map(|meta| meta.pretty) {
                        Some(pretty) => pretty,
                        _ => ustr(""),
                    };

                    // Handle the case where we need to traverse a slot: each of
                    // its symbols (ex: a message's `Send` methods' overloads,
                    // and their symbols on each platform).
                    if let Some(other_slot) = traverse_slot {
                        for other_sym in owner_info.get_binding_slot_syms(other_slot) {
                            let (other_id, other_info) = sym_node_set
                                .ensure_symbol(&other_sym, server, next_depth)
                                .await?;

                            let other_pretty =
                                match other_info.get_structured().map(|meta| meta.pretty) {
                                    Some(pretty) => pretty,
                                    _ => ustr(""),
                                };
                            if ignore_node_set.contains(&*other_pretty) {
                                continue;
                            }

                            if outbound_edge {
                                sym_edge_set.ensure_edge_in_graph(
                                    sym_id.clone(),
                                    other_id,
                                    edge_kind.clone(),
                                    vec![],
                                    &mut graph,
                                );
                            } else {
                                sym_edge_set.ensure_edge_in_graph(
                                    other_id,
                                    sym_id.clone(),
                                    edge_kind.clone(),
                                    vec![],
                                    &mut graph,
                                );
                            }
                            if !considered.insert(other_info.symbol) {
                                continue;
                            }
                            if next_depth >= max_depth {
                                overloads_hit.push(OverloadInfo {
                                    kind: OverloadKind::DepthLimitOnBindingSlot,
                                    sym: Some(other_info.symbol.to_string()),
                                    pretty: Some(other_pretty.to_string()),
                                    exist: next_depth,
                                    included: depth + 1,
                                    local_limit: 0,
                                    global_limit: max_depth,
                                });
                                continue;
                            }
                            trace!(
                                sym = other_info.symbol.as_str(),
                                "scheduling traversed binding slot sym"
                            );
                            to_traverse.push_back((
                                other_info.symbol,
                                other_pretty,
                                next_depth,
                                all_traversals_valid,
                            ));
                        }
                        continue;
                    }
                    if !ignore_node_set.contains(&*owner_pretty) {
                        'block: {
                            if outbound_edge {
                                sym_edge_set.ensure_edge_in_graph(
                                    sym_id.clone(),
                                    owner_id,
                                    edge_kind,
                                    vec![],
                                    &mut graph,
                                );
                            } else {
                                sym_edge_set.ensure_edge_in_graph(
                                    owner_id,
                                    sym_id.clone(),
                                    edge_kind,
                                    vec![],
                                    &mut graph,
                                );
                            }
                            if !considered.insert(owner_info.symbol) {
                                break 'block;
                            }
                            if next_depth >= max_depth {
                                overloads_hit.push(OverloadInfo {
                                    kind: OverloadKind::DepthLimitOnBindingSlot,
                                    sym: Some(owner_info.symbol.to_string()),
                                    pretty: Some(owner_pretty.to_string()),
                                    exist: next_depth,
                                    included: depth + 1,
                                    local_limit: 0,
                                    global_limit: max_depth,
                                });
                                break 'block;
                            }
                            trace!(
                                sym = owner_info.symbol.as_str(),
                                "scheduling owner binding slot sym"
                            );
                            to_traverse.push_back((
                                owner_info.symbol,
                                owner_pretty,
                                next_depth,
                                all_traversals_valid,
                            ));
                        }
                    }

                    if skip_remainder {
                        // XXX we should potentially be using reduce_memory_usage_by_dropping_non_jumpref_info
                        continue;
                    }
                }
            }

            // Process this symbol's binding slots.  As noted at the `slot_owner` traversal, there's
            // a major different between IDL bindings and cross-language bindings like Java/Kotlin
            // JNI.  There are also some traversals that are pointless for us to consider right now
            // like for XPIDL where in theory XPConnect allows calls between C++ and JS but we don't
            // have the necessary analysis data to handle that.
            let sym_info = sym_node_set.get(&sym_id);
            if let Some(slots) = sym_info
                .get_structured()
                .map(|meta| &meta.binding_slots)
                .cloned()
            {
                // (Test code's slots, ex: a test's functions notifying an
                // observer topic, unless the symbol is test code itself, as
                // for its uses' callers; see `Traverse::include_tests`.  A
                // slot's symbol is test code if its definitions are, or if
                // it uses the symbol only in test files, ex: a test's
                // anonymous function, which has no definition records.)
                let skip_tests = !self.args.include_tests
                    && !sym_info
                        .crossref_info
                        .as_ref()
                        .is_some_and(|ci| is_test_code(ci));
                let mut test_contexts: HashSet<Ustr> = HashSet::new();
                let mut other_contexts: HashSet<Ustr> = HashSet::new();
                if skip_tests {
                    let uses = sym_info
                        .crossref_info
                        .as_ref()
                        .and_then(|ci| ci.uses.as_ref());
                    for hits in uses.into_iter().flatten() {
                        let contexts = match is_test_path(&hits.path_kind, &hits.path) {
                            true => &mut test_contexts,
                            false => &mut other_contexts,
                        };
                        contexts.extend(hits.lines.iter().map(|line| line.contextsym));
                    }
                }
                // (A UI element's callers are what activates it, its send
                // slots, ex: a key sending the command it names, rather than
                // its uses' contexts, ex: where its handler is registered;
                // and its callees are its handlers' calls, which their code's
                // claims make its own, rather than its slots; see
                // ui_js.toml.  And so are a UI document's, its file's symbol's,
                // its openers and its listeners' calls; see ui_documents.toml.)
                let is_ui_element = sym_info.symbol.starts_with("UI_")
                    || sym_info
                        .get_structured()
                        .is_some_and(|meta| meta.kind == "ui");
                let ui_symbol = sym_info.symbol;
                let mut skip_after_slots = is_ui_element && self.args.edge == "uses";
                // (An event's receivers the diagram has, for its calls in
                // their cases; see `case_callees`.)
                let mut receivers: HashSet<Ustr> = HashSet::new();
                for slot in &slots {
                    if is_ui_element
                        && (self.args.edge != "uses"
                            || slot.props.slot_kind != BindingSlotKind::Send)
                    {
                        continue;
                    }
                    let (should_traverse, skip_other_edges, outbound_edge, edge_kind) =
                        match (slot.props.owner_lang, slot.props.slot_kind) {
                            // Don't bother with IDL bindings; all the relevant traversals involve a
                            // slotOwner at this time.
                            (BindingOwnerLang::Idl, _) => (false, false, false, EdgeKind::Default),
                            (BindingOwnerLang::Glean, _) => {
                                (false, false, false, EdgeKind::Default)
                            }
                            // An event's (ex: an observer topic's) callees are its receivers,
                            // and its uses are its senders, rather than its uses' contexts,
                            // so that a diagram goes from the functions sending it, through
                            // it, to the methods receiving it (and to those using its value,
                            // ex: a blob URL's, as an image's `src`).
                            (
                                BindingOwnerLang::Event,
                                BindingSlotKind::Recv | BindingSlotKind::Use,
                            ) => (self.args.edge == "callees", true, true, EdgeKind::IPC),
                            (BindingOwnerLang::Event, BindingSlotKind::Send) => {
                                (self.args.edge == "uses", true, false, EdgeKind::IPC)
                            }
                            (BindingOwnerLang::Event, _) => {
                                (false, false, false, EdgeKind::Default)
                            }
                            // Cross-language binding class relationships are weird because
                            // the bindings inside are bidirectional, so let's ignore them.
                            (_, BindingSlotKind::Class) => (false, false, false, EdgeKind::Default),
                            // For cross-language wrappers the implementing language is the slotOwner
                            // so the binding slots are edges to the binding.  That is, the slotOwner
                            // constitutes a "uses" edge and the slots constitute a "callees" edge.
                            (_, _) => (
                                self.args.edge == "uses",
                                true,
                                false,
                                EdgeKind::CrossLanguage,
                            ),
                        };
                    if !should_traverse {
                        continue;
                    }
                    // Skipping is conditional on the decision to traverse.
                    if skip_other_edges {
                        skip_after_slots = true;
                    }
                    let (rel_id, rel_info) = sym_node_set
                        .ensure_symbol(&slot.sym, server, next_depth)
                        .await?;

                    let rel_pretty = match rel_info.get_structured().map(|meta| meta.pretty) {
                        Some(pretty) => pretty,
                        _ => ustr(""),
                    };
                    if ignore_node_set.contains(&*rel_pretty) {
                        continue;
                    }
                    if skip_tests
                        && (rel_info
                            .crossref_info
                            .as_ref()
                            .is_some_and(|ci| is_test_code(ci))
                            || (test_contexts.contains(&slot.sym)
                                && !other_contexts.contains(&slot.sym)))
                    {
                        continue;
                    }

                    if outbound_edge {
                        if slot.props.slot_kind == BindingSlotKind::Recv {
                            receivers.insert(slot.sym);
                        }
                        sym_edge_set.ensure_edge_in_graph(
                            sym_id.clone(),
                            rel_id,
                            edge_kind,
                            vec![],
                            &mut graph,
                        );
                    } else {
                        sym_edge_set.ensure_edge_in_graph(
                            rel_id,
                            sym_id.clone(),
                            edge_kind,
                            vec![],
                            &mut graph,
                        );
                    }
                    if !considered.insert(slot.sym) {
                        continue;
                    }
                    if next_depth >= max_depth {
                        overloads_hit.push(OverloadInfo {
                            kind: OverloadKind::DepthLimitOnBindingSlot,
                            sym: Some(slot.sym.to_string()),
                            pretty: Some(rel_pretty.to_string()),
                            exist: next_depth,
                            included: depth + 1,
                            local_limit: 0,
                            global_limit: max_depth,
                        });
                        continue;
                    }
                    trace!(sym = slot.sym.as_str(), "scheduling bind slot sym");
                    to_traverse.push_back((slot.sym, rel_pretty, next_depth, all_traversals_valid));
                }
                // (A UI element is reachable from the popup-like element it's
                // in, ex: a panel, whose openers send it; see `ui_container`.)
                if is_ui_element
                    && self.args.edge == "uses"
                    && let Some(container) = ui_container(server, ui_symbol).await
                {
                    let (rel_id, rel_info) = sym_node_set
                        .ensure_symbol(&container, server, next_depth)
                        .await?;
                    let rel_pretty = rel_info
                        .get_structured()
                        .map(|meta| meta.pretty)
                        .unwrap_or_else(|| ustr(""));
                    sym_edge_set.ensure_edge_in_graph(
                        rel_id,
                        sym_id.clone(),
                        EdgeKind::Aggregation,
                        vec![],
                        &mut graph,
                    );
                    if considered.insert(container) && next_depth < max_depth {
                        to_traverse.push_back((
                            container,
                            rel_pretty,
                            next_depth,
                            all_traversals_valid,
                        ));
                    }
                }
                // (An event's calls in its receivers' cases are theirs, ex:
                // ScreenshotsComponentChild::handleEvent's `case
                // "Screenshots:Download": this.requestDownloadScreenshot(...)`,
                // whose use's context is the event (see the claims' case
                // regions), rather than its own callees, which are its
                // receivers.  And they're at the receivers' depth, as their
                // handling of it, so that a diagram of only its receivers,
                // ex: a wut diagram's, has them too.)
                if self.args.edge == "callees" && !receivers.is_empty() {
                    let sym_info = sym_node_set.get(&sym_id);
                    let uses: Vec<(Ustr, u32, Ustr)> = sym_info
                        .crossref_info
                        .as_ref()
                        .and_then(|ci| ci.uses.as_ref())
                        .into_iter()
                        .flatten()
                        .flat_map(|hits| {
                            hits.lines
                                .iter()
                                .map(move |line| (hits.path, line.lineno, line.contextsym))
                        })
                        .collect();
                    let callees = sym_info
                        .crossref_info
                        .as_ref()
                        .and_then(|ci| ci.callees.clone())
                        .unwrap_or_default();
                    for (receiver, callee, jump) in case_callees(&uses, &receivers, &callees) {
                        let (callee_id, callee_info) = sym_node_set
                            .ensure_symbol(&callee, server, next_depth)
                            .await?;
                        if !callee_info.is_callable() || callee_info.has_label("calls-diagram:skip")
                        {
                            continue;
                        }
                        let callee_pretty = callee_info
                            .get_structured()
                            .map(|meta| meta.pretty)
                            .unwrap_or_else(|| ustr(""));
                        if ignore_node_set.contains(&*callee_pretty) {
                            continue;
                        }
                        let (receiver_id, _) = sym_node_set
                            .ensure_symbol(&receiver, server, next_depth)
                            .await?;
                        sym_edge_set.ensure_edge_in_graph(
                            receiver_id,
                            callee_id,
                            EdgeKind::Default,
                            vec![EdgeDetail::Jump(jump)],
                            &mut graph,
                        );
                        if considered.insert(callee) && next_depth < max_depth {
                            to_traverse.push_back((
                                callee,
                                callee_pretty,
                                next_depth,
                                all_traversals_valid,
                            ));
                        }
                    }
                }
                if skip_after_slots {
                    // XXX we should potentially be using reduce_memory_usage_by_dropping_non_jumpref_info
                    continue;
                }
            }

            // A root's events it receives, ex:
            // ScreenshotsComponentChild::handleEvent's `case`s' DOM events,
            // which a `switch` multiplexes: those of its crossref's
            // `idl_syms` (the owners of the JS binding slots it fills) and its
            // record's "receives" (see crossref.rs's) whose recv slots it is.
            // In a callees traversal, the events, as leaves (their calls in
            // its cases are theirs, which their own diagrams have); in a uses
            // traversal, what calls it, the events, from their senders.  Only
            // a root's, so that a diagram through such a function (ex: the
            // callers of a call in its code which isn't in a `case`) doesn't
            // fan out to all of its events.
            if depth == 0 && matches!(self.args.edge.as_str(), "callees" | "uses") {
                let sym_info = sym_node_set.get(&sym_id);
                let mut candidates: Vec<Ustr> = sym_info
                    .crossref_info
                    .as_ref()
                    .and_then(|ci| ci.idl_syms.clone())
                    .unwrap_or_default();
                candidates.extend(
                    sym_info
                        .get_structured()
                        .and_then(|meta| meta.extra.get("receives"))
                        .and_then(|events| events.as_array())
                        .into_iter()
                        .flatten()
                        .filter_map(|event| event.as_str())
                        .map(ustr),
                );
                let mut seen = HashSet::new();
                candidates.retain(|event| seen.insert(*event));
                for event in candidates {
                    let (event_id, event_info) = sym_node_set
                        .ensure_symbol(&event, server, next_depth)
                        .await?;
                    let receives = event_info.get_structured().is_some_and(|meta| {
                        meta.kind == "event"
                            && meta.binding_slots.iter().any(|slot| {
                                slot.sym == sym
                                    && slot.props.owner_lang == BindingOwnerLang::Event
                                    && slot.props.slot_kind == BindingSlotKind::Recv
                            })
                    });
                    let event_pretty = event_info
                        .get_structured()
                        .map(|meta| meta.pretty)
                        .unwrap_or_else(|| ustr(""));
                    if !receives || ignore_node_set.contains(&*event_pretty) {
                        continue;
                    }
                    if self.args.edge == "callees" {
                        sym_edge_set.ensure_edge_in_graph(
                            sym_id.clone(),
                            event_id,
                            EdgeKind::IPC,
                            vec![],
                            &mut graph,
                        );
                        considered.insert(event);
                        continue;
                    }
                    sym_edge_set.ensure_edge_in_graph(
                        event_id,
                        sym_id.clone(),
                        EdgeKind::IPC,
                        vec![],
                        &mut graph,
                    );
                    if considered.insert(event) && next_depth < max_depth {
                        to_traverse.push_back((
                            event,
                            event_pretty,
                            next_depth,
                            all_traversals_valid,
                        ));
                    }
                }
            }

            // Check whether we have any ontology shortcuts to handle.
            let sym_info = sym_node_set.get(&sym_id);
            if let Some(slots) = sym_info
                .get_structured()
                .map(|meta| &meta.ontology_slots)
                .cloned()
            {
                let mut keep_going = true;
                for slot in &slots {
                    let (should_traverse, upwards) = match slot.slot_kind {
                        OntologySlotKind::RunnableConstructor => (self.args.edge == "uses", true),
                        OntologySlotKind::RunnableMethod => (self.args.edge == "callees", false),
                    };
                    if !should_traverse {
                        continue;
                    }
                    for rel_sym in &slot.syms {
                        let (rel_id, rel_info) = sym_node_set
                            .ensure_symbol(&rel_sym, server, next_depth)
                            .await?;

                        let rel_pretty = match rel_info.get_structured().map(|meta| meta.pretty) {
                            Some(pretty) => pretty,
                            _ => ustr(""),
                        };
                        if ignore_node_set.contains(&*rel_pretty) {
                            continue;
                        }

                        if upwards {
                            sym_edge_set.ensure_edge_in_graph(
                                rel_id,
                                sym_id.clone(),
                                EdgeKind::Default,
                                vec![],
                                &mut graph,
                            );
                        } else {
                            sym_edge_set.ensure_edge_in_graph(
                                sym_id.clone(),
                                rel_id,
                                EdgeKind::Default,
                                vec![],
                                &mut graph,
                            );
                        }
                        if !considered.insert(*rel_sym) {
                            continue;
                        }
                        if next_depth >= max_depth {
                            overloads_hit.push(OverloadInfo {
                                kind: OverloadKind::DepthLimitOnOntologySlot,
                                sym: Some(rel_sym.to_string()),
                                pretty: Some(rel_pretty.to_string()),
                                exist: next_depth,
                                included: depth + 1,
                                local_limit: 0,
                                global_limit: max_depth,
                            });
                            continue;
                        }
                        trace!(sym = rel_sym.as_str(), "scheduling ontology sym");
                        to_traverse.push_back((
                            *rel_sym,
                            rel_pretty,
                            next_depth,
                            all_traversals_valid,
                        ));
                    }
                    // For the case of runnables the override hierarchy is arguably a
                    // distraction from the fundamental control flow going on.
                    //
                    // TODO: Evaluate whether avoiding walking up the override edges is helpful
                    // as implemented here.
                    keep_going = false;
                }
                if !keep_going {
                    continue;
                }
            }

            if traverse_subclasses && cur_traversals.contains(Traversals::Subclass) {
                let sym_info = sym_node_set.get(&sym_id);
                let overrides = sym_info
                    .get_structured()
                    .map(|meta| meta.subclass_syms.clone())
                    .unwrap_or_default();

                for target in overrides {
                    let (target_id, target_info) = sym_node_set
                        .ensure_symbol(&target, server, next_depth)
                        .await?;

                    let target_pretty = match target_info.get_structured().map(|meta| meta.pretty) {
                        Some(pretty) => pretty,
                        _ => ustr(""),
                    };
                    if ignore_node_set.contains(&*target_pretty) {
                        continue;
                    }

                    sym_edge_set.ensure_edge_in_graph(
                        sym_id.clone(),
                        target_id,
                        EdgeKind::Inheritance,
                        vec![],
                        &mut graph,
                    );
                    if !considered.insert(target_info.symbol) {
                        continue;
                    }
                    if next_depth >= max_depth {
                        overloads_hit.push(OverloadInfo {
                            kind: OverloadKind::DepthLimitOnSubclass,
                            sym: Some(target_info.symbol.to_string()),
                            pretty: Some(target_pretty.to_string()),
                            exist: next_depth,
                            included: depth + 1,
                            local_limit: 0,
                            global_limit: max_depth,
                        });
                        continue;
                    }
                    trace!(sym = target.as_str(), "scheduling subclass");
                    // If we're going in the subclass direction continue only going in the subclass
                    // direction; don't change direction and perform superclass traversals.
                    // XXX we should potentially be tying this into "considered" somehow.
                    to_traverse.push_back((
                        target_info.symbol,
                        target_pretty,
                        next_depth,
                        Traversals::Subclass,
                    ));
                }
            }

            if traverse_superclasses && cur_traversals.contains(Traversals::Super) {
                let sym_info = sym_node_set.get(&sym_id);
                let overrides = sym_info
                    .get_structured()
                    .map(|meta| meta.supers.clone())
                    .unwrap_or_default();

                'target: for target in overrides {
                    let (target_id, target_info) = sym_node_set
                        .ensure_symbol(&target.sym, server, next_depth)
                        .await?;

                    let target_pretty = match target_info.get_structured().map(|meta| meta.pretty) {
                        Some(pretty) => pretty,
                        _ => ustr(""),
                    };
                    if ignore_node_set.contains(&*target_pretty) {
                        continue;
                    }

                    if let Some(labels) = target_info.get_structured().map(|meta| &meta.labels) {
                        for &label in labels {
                            let Some(badge_label) =
                                label.strip_prefix("class-diagram:elide-and-badge:")
                            else {
                                continue;
                            };
                            let sym_info = sym_node_set.get_mut(&sym_id);
                            sym_info.badges.push(SymbolBadge {
                                pri: 50,
                                label: ustr(badge_label),
                                source_jump: None,
                            });
                            continue 'target;
                        }
                    }

                    sym_edge_set.ensure_edge_in_graph(
                        target_id,
                        sym_id.clone(),
                        EdgeKind::Inheritance,
                        vec![],
                        &mut graph,
                    );

                    if !considered.insert(target_info.symbol) {
                        continue;
                    }
                    if next_depth >= max_depth {
                        overloads_hit.push(OverloadInfo {
                            kind: OverloadKind::DepthLimitOnSuper,
                            sym: Some(target_info.symbol.to_string()),
                            pretty: Some(target_pretty.to_string()),
                            exist: next_depth,
                            included: depth + 1,
                            local_limit: 0,
                            global_limit: max_depth,
                        });
                        continue;
                    }
                    trace!(sym = target.sym.as_str(), "scheduling super");
                    // If we're going in the superclass direction, continue only going in the
                    // superclass direction; don't allow going back down subclasses!
                    // XXX we should potentially be tying this into "considered" somehow
                    to_traverse.push_back((
                        target_info.symbol,
                        target_pretty,
                        next_depth,
                        Traversals::Super,
                    ));
                }
            }

            if traverse_overrides {
                let sym_info = sym_node_set.get(&sym_id);
                let overrides = sym_info
                    .get_structured()
                    .map(|meta| meta.overrides.clone())
                    .unwrap_or_default();

                for target in overrides {
                    let (target_id, target_info) = sym_node_set
                        .ensure_symbol(&target.sym, server, next_depth)
                        .await?;

                    let target_pretty = match target_info.get_structured().map(|meta| meta.pretty) {
                        Some(pretty) => pretty,
                        _ => ustr(""),
                    };
                    if ignore_node_set.contains(&*target_pretty) {
                        continue;
                    }
                    // (Not up to IPDL's generated virtual `Recv` methods,
                    // whose uses are its generated dispatch: a `Recv`
                    // method's IPC edges from its `Send` methods are its
                    // control flow.  But up to those with the IPC slots, of
                    // the protocols whose actors IPDL still calls virtually;
                    // see ipdl-analyze.)
                    if self.args.edge == "uses"
                        && target_info.is_ipdl_generated()
                        && target_info
                            .get_structured()
                            .is_some_and(|meta| meta.slot_owner.is_none())
                    {
                        continue;
                    }

                    if !considered.insert(target_info.symbol) {
                        continue;
                    }
                    // As a quasi-hack, only add this edge if we didn't
                    // already queue the class for consideration to avoid
                    // getting this edge twice thanks to the reciprocal
                    // relationship we will see when considering it.
                    //
                    // This is only necessary because this is a case
                    // where we are doing bi-directional traversal
                    // because overrides are an equivalence class from
                    // our perspective (right now, before actually
                    // checking the definition of equivalence class. ;)
                    sym_edge_set.ensure_edge_in_graph(
                        target_id,
                        sym_id.clone(),
                        EdgeKind::Inheritance,
                        vec![],
                        &mut graph,
                    );
                    if next_depth >= max_depth {
                        overloads_hit.push(OverloadInfo {
                            kind: OverloadKind::DepthLimitOnOverrides,
                            sym: Some(target_info.symbol.to_string()),
                            pretty: Some(target_pretty.to_string()),
                            exist: next_depth,
                            included: depth + 1,
                            local_limit: 0,
                            global_limit: max_depth,
                        });
                        continue;
                    }
                    trace!(sym = target.sym.as_str(), "scheduling overrides");
                    to_traverse.push_back((
                        target_info.symbol,
                        target_pretty,
                        next_depth,
                        all_traversals_valid,
                    ));
                }
            }

            if traverse_hooks {
                let sym_info = sym_node_set.get(&sym_id);
                let hooks = sym_info
                    .get_structured()
                    .map(|meta| meta.hooks.clone())
                    .unwrap_or_default();

                for hook in hooks {
                    let (target_id, target_info) = sym_node_set
                        .ensure_symbol(&hook, server, next_depth)
                        .await?;
                    let target_pretty = match target_info.get_structured().map(|meta| meta.pretty) {
                        Some(pretty) => pretty,
                        _ => ustr(""),
                    };
                    if ignore_node_set.contains(&*target_pretty) {
                        continue;
                    }
                    if !considered.insert(target_info.symbol) {
                        continue;
                    }
                    // (The hook's uses call its definition.)
                    sym_edge_set.ensure_edge_in_graph(
                        target_id,
                        sym_id.clone(),
                        EdgeKind::Implementation,
                        vec![],
                        &mut graph,
                    );
                    if next_depth >= max_depth {
                        continue;
                    }
                    trace!(sym = hook.as_str(), "scheduling hook");
                    to_traverse.push_back((
                        target_info.symbol,
                        target_pretty,
                        next_depth,
                        all_traversals_valid,
                    ));
                }
            }

            if traverse_overridden_by {
                let sym_info = sym_node_set.get(&sym_id);
                let overridden_by = sym_info
                    .get_structured()
                    .map(|meta| meta.overridden_by_syms.clone())
                    .unwrap_or_default();

                for target in overridden_by {
                    let (target_id, target_info) = sym_node_set
                        .ensure_symbol(&target, server, next_depth)
                        .await?;

                    let target_pretty = match target_info.get_structured().map(|meta| meta.pretty) {
                        Some(pretty) => pretty,
                        _ => ustr(""),
                    };
                    if ignore_node_set.contains(&*target_pretty) {
                        continue;
                    }

                    if !considered.insert(target_info.symbol) {
                        continue;
                    }
                    // Same rationale on avoiding a duplicate edge.
                    sym_edge_set.ensure_edge_in_graph(
                        sym_id.clone(),
                        target_id,
                        EdgeKind::Inheritance,
                        vec![],
                        &mut graph,
                    );
                    if next_depth >= max_depth {
                        overloads_hit.push(OverloadInfo {
                            kind: OverloadKind::DepthLimitOnOverriddenBy,
                            sym: Some(target_info.symbol.to_string()),
                            pretty: Some(target_pretty.to_string()),
                            exist: next_depth,
                            included: depth + 1,
                            local_limit: 0,
                            global_limit: max_depth,
                        });
                        continue;
                    }
                    trace!(sym = target.as_str(), "scheduling overridenBy");
                    to_traverse.push_back((
                        target_info.symbol,
                        target_pretty,
                        next_depth,
                        all_traversals_valid,
                    ));
                }
            }

            if traverse_callees {
                // (Its group, while it has its callees, which it won't once
                // they're taken, if it's first called after: ex: an override
                // the traversal reached through the method it overrides.)
                if let Some(left_out) = &mut left_out {
                    left_out.group_of(sym_node_set.get(&sym_id));
                }
                let sym_info = sym_node_set.get_mut(&sym_id);
                let callees = match (
                    self.args.retain_all_symbol_data,
                    sym_info
                        .crossref_info
                        .as_mut()
                        .and_then(|ci| ci.callees.as_mut()),
                ) {
                    (true, Some(v)) => v.clone(),
                    (false, Some(v)) => core::mem::take(v),
                    _ => vec![],
                };

                // Callees are synthetically derived from crossref and is a
                // flat list of { kind, pretty, sym }.  This differs from
                // most other edges which are path hit-lists.
                for target in callees {
                    // (Infrastructure, left out by its name before its crossref
                    // data's looked up; see `LeftOutCalls`.)
                    let mut grouped = false;
                    if let Some(left_out) = &mut left_out
                        && let Some(pretty) = target.pretty
                        && semantic_kind_is_callable(&target.kind)
                        && let Some(group) = left_out.group_of_name(target.sym, pretty)
                    {
                        grouped = true;
                        if left_out.leaves_out(group, &sym_id, target.sym, pretty) {
                            continue;
                        }
                    }
                    let mut edge_info = vec![];
                    // The jump is precomputed by the crossref process when
                    // deriving the "callees" kindmap entry.
                    edge_info.push(EdgeDetail::Jump(target.jump.clone()));
                    // (A linked tree's callee's jump is to its files.)
                    if let Some(tree) = target.tree {
                        edge_info.push(EdgeDetail::Tree(tree.to_string()));
                    }

                    // (A linked tree's callee is its symbol.)
                    let (target_id, target_info) = sym_node_set
                        .ensure_symbol_from(&target.sym, target.tree, server, next_depth)
                        .await?;

                    let target_pretty = match target_info.get_structured().map(|meta| meta.pretty) {
                        Some(pretty) => pretty,
                        _ => ustr(""),
                    };
                    if ignore_node_set.contains(&*target_pretty) {
                        continue;
                    }
                    // (Plumbing labeled to be left out of calls diagrams.)
                    if target_info.has_label("calls-diagram:skip") {
                        continue;
                    }

                    // (An IPDL union's variant's enumerator, which the function
                    // switches on or tests, ex: HttpChannelParent::Init's `case
                    // HttpChannelCreationArgs::THttpChannelOpenArgs:`: the
                    // variant, with the calls in the function's own cases of
                    // it (see `case_callees`; ex: DoAsyncOpen), rather than
                    // those in all of its cases, anywhere; at the function's
                    // callees' depth, as its own code; and none for a function
                    // with no cases of it, ex: an assertion's comparison.  See
                    // ipdl_unions_cpp.toml.)
                    if target_info.is_ipdl_variant_enumerator() {
                        let target_sym = target_info.symbol;
                        let uses: Vec<(Ustr, u32, Ustr)> = target_info
                            .crossref_info
                            .as_ref()
                            .and_then(|ci| ci.uses.as_ref())
                            .into_iter()
                            .flatten()
                            .flat_map(|hits| {
                                hits.lines
                                    .iter()
                                    .map(move |line| (hits.path, line.lineno, line.contextsym))
                            })
                            .collect();
                        let variant_callees = target_info
                            .crossref_info
                            .as_ref()
                            .and_then(|ci| ci.callees.clone())
                            .unwrap_or_default();
                        let receivers: HashSet<Ustr> = [sym].into_iter().collect();
                        let calls = case_callees(&uses, &receivers, &variant_callees);
                        if calls.is_empty() {
                            continue;
                        }
                        sym_edge_set.ensure_edge_in_graph(
                            sym_id.clone(),
                            target_id.clone(),
                            EdgeKind::Default,
                            edge_info,
                            &mut graph,
                        );
                        considered.insert(target_sym);
                        for (_, callee, jump) in calls {
                            let (callee_id, callee_info) = sym_node_set
                                .ensure_symbol(&callee, server, next_depth)
                                .await?;
                            let callee_pretty = callee_info
                                .get_structured()
                                .map(|meta| meta.pretty)
                                .unwrap_or_else(|| ustr(""));
                            if !callee_info.is_callable()
                                || callee_info.has_label("calls-diagram:skip")
                                || ignore_node_set.contains(&*callee_pretty)
                            {
                                continue;
                            }
                            sym_edge_set.ensure_edge_in_graph(
                                target_id.clone(),
                                callee_id,
                                EdgeKind::Default,
                                vec![EdgeDetail::Jump(jump)],
                                &mut graph,
                            );
                            if considered.insert(callee) && next_depth < max_depth {
                                to_traverse.push_back((
                                    callee,
                                    callee_pretty,
                                    next_depth,
                                    all_traversals_valid,
                                ));
                            }
                        }
                        continue;
                    }
                    if !target_info.is_callable() {
                        continue;
                    }
                    // (Not another JS environment's; see `Traverse::test`.)
                    if let Some(scope) = &env_scope
                        && target_info
                            .get_definitions()
                            .is_some_and(|defs| !defs.iter().any(|def| scope.allows(&def.path)))
                    {
                        continue;
                    }
                    // (Or by its definitions' paths, or as a getter.)
                    if !grouped
                        && let Some(left_out) = &mut left_out
                        && let Some(group) = left_out.group_of(target_info)
                        && left_out.leaves_out(group, &sym_id, target_info.symbol, target_pretty)
                    {
                        continue;
                    }
                    // (A citation of a callable symbol, ex: a Gecko function's
                    // citation of the web spec algorithm it implements, is an
                    // implementation of it; see `Callee::implements`.)
                    // (And a hook into it runs steps; see `Callee::hook`.)
                    let edge_kind = if target.implements {
                        EdgeKind::Implementation
                    } else if target.hook {
                        EdgeKind::Hook
                    } else {
                        EdgeKind::Default
                    };
                    sym_edge_set.ensure_edge_in_graph(
                        sym_id.clone(),
                        target_id,
                        edge_kind,
                        edge_info,
                        &mut graph,
                    );
                    if !considered.insert(target_info.symbol) {
                        continue;
                    }
                    // (A lambda that what it's passed to calls right away,
                    // which the diagram folds into the function making it
                    // (see `fold_lambdas`), is part of what that function
                    // does: its calls are at the function's depth, ex:
                    // QueryCache's calls in the lambdas it passes to
                    // CollectWhile, at depth 1.)
                    let folded_lambda = target_info.has_label("lambda:sync")
                        && target_info
                            .get_structured()
                            .and_then(|meta| meta.extra.get("lambdaCreator"))
                            .and_then(|creator| creator.as_str())
                            == Some(sym.as_str());
                    let target_depth = if folded_lambda { depth } else { next_depth };
                    if target_depth >= max_depth {
                        overloads_hit.push(OverloadInfo {
                            kind: OverloadKind::DepthLimitOnCallees,
                            sym: Some(target_info.symbol.to_string()),
                            pretty: Some(target_pretty.to_string()),
                            exist: next_depth,
                            included: depth + 1,
                            local_limit: 0,
                            global_limit: max_depth,
                        });
                        continue;
                    }
                    trace!(sym = target.sym.as_str(), "scheduling callees");
                    to_traverse.push_back((
                        target_info.symbol,
                        target_pretty,
                        target_depth,
                        all_traversals_valid,
                    ));
                }

                // A hook's definitions in the test's environments, its
                // definers' (their contexts; see `AnalysisStructured::hooks`),
                // which are its callees there.  (Without a test, it has none:
                // a calls-from diagram doesn't go down into every test.)
                let sym_info = sym_node_set.get(&sym_id);
                let hook_definers: Vec<(Ustr, String)> = match &env_scope {
                    Some(scope) if sym_info.get_structured().is_some_and(|m| m.kind == "hook") => {
                        sym_info
                            .get_definitions()
                            .into_iter()
                            .flatten()
                            .filter(|def| scope.contains(&def.path))
                            .flat_map(|def| {
                                def.lines
                                    .iter()
                                    .filter(|line| !line.contextsym.is_empty())
                                    .map(|line| {
                                        (line.contextsym, format!("{}#{}", def.path, line.lineno))
                                    })
                            })
                            .collect()
                    }
                    _ => vec![],
                };
                for (definer, jump) in hook_definers {
                    let (target_id, target_info) = sym_node_set
                        .ensure_symbol(&definer, server, next_depth)
                        .await?;
                    let target_pretty = match target_info.get_structured().map(|meta| meta.pretty) {
                        Some(pretty) => pretty,
                        _ => ustr(""),
                    };
                    sym_edge_set.ensure_edge_in_graph(
                        sym_id.clone(),
                        target_id,
                        EdgeKind::Implementation,
                        vec![EdgeDetail::Jump(jump)],
                        &mut graph,
                    );
                    if !considered.insert(target_info.symbol) || next_depth >= max_depth {
                        continue;
                    }
                    trace!(sym = definer.as_str(), "scheduling hook definer");
                    to_traverse.push_back((
                        target_info.symbol,
                        target_pretty,
                        next_depth,
                        all_traversals_valid,
                    ));
                }
            }

            if traverse_uses {
                let sym_info = sym_node_set.get_mut(&sym_id);
                let uses = match (
                    self.args.retain_all_symbol_data,
                    sym_info
                        .crossref_info
                        .as_mut()
                        .and_then(|ci| ci.uses.as_mut()),
                ) {
                    (true, Some(v)) => v.clone(),
                    (false, Some(v)) => core::mem::take(v),
                    _ => vec![],
                };
                // (A js-analyze name's own symbol, `#name`, is every `.name`
                // in the tree, so its uses are its callers only if the tree
                // defines it once (ex: `#onSaveJson`, `#fontAdded`), not
                // otherwise (ex: a minified file's method `name`, a blob
                // URL's sender, whose "callers" were every function using any
                // of `#name`'s 10,411 definitions); see `is_js_analyze_name`.)
                let defined_once = sym_info
                    .crossref_info
                    .as_ref()
                    .and_then(|ci| ci.definitions.as_ref())
                    .is_some_and(|defs| {
                        defs.iter().map(|hits| hits.lines.len()).sum::<usize>() == 1
                    });
                let uses = match is_js_analyze_name(&sym_info.symbol) && !defined_once {
                    true => vec![],
                    false => uses,
                };
                // A callable symbol's citations (ex: a web spec's algorithm's,
                // by the Gecko functions implementing it, in a linked tree)
                // are implementations of it (see `Callee::implements`).
                let implementations: Vec<PathSearchResult> = if sym_info.is_implementable() {
                    sym_info
                        .crossref_info
                        .as_ref()
                        .and_then(|ci| ci.doc_uses.clone())
                        .unwrap_or_default()
                } else {
                    vec![]
                };
                // Test files' uses, unless the symbol is test code itself (see
                // `Traverse::include_tests`).
                let skip_tests = !self.args.include_tests
                    && !sym_info
                        .crossref_info
                        .as_ref()
                        .is_some_and(|ci| is_test_code(ci));
                // we just took the uses, but drop the callees too.
                if !self.args.retain_all_symbol_data {
                    sym_info.reduce_memory_usage_by_dropping_non_jumpref_info();
                }

                // The symbol's callers: the distinct contexts of its uses (by
                // their contextsyms, and their trees for linked trees' hits),
                // in the order of their first uses, with where they use it.
                // (Uses without contexts, ex: at a file's top level, have
                // none.)  Many uses by few callers (ex: a web spec algorithm's
                // in the one file of its spec) are fine; many callers aren't.
                type CallerKey = (Ustr, Option<Ustr>, bool);
                let mut callers: Vec<(CallerKey, Vec<EdgeDetail>)> = vec![];
                let mut caller_indices: HashMap<CallerKey, usize> = HashMap::new();
                // (And with `--js-names`, its callers by name, which have
                // cross-language edges, but those calling it otherwise too.)
                let mut named_callers: HashSet<Ustr> = HashSet::new();
                if self.args.js_names {
                    let def_paths: Vec<Ustr> = sym_info
                        .crossref_info
                        .as_ref()
                        .and_then(|ci| ci.definitions.as_ref())
                        .into_iter()
                        .flatten()
                        .map(|hits| hits.path)
                        .collect();
                    let js_sym = sym_info.get_structured().and_then(|meta| meta.js_sym);
                    for (caller, jumps) in
                        js_name_callers(server, sym_info.symbol, js_sym, &def_paths).await
                    {
                        let key = (caller, None, false);
                        let index = *caller_indices.entry(key).or_insert_with(|| {
                            named_callers.insert(caller);
                            callers.push((key, vec![]));
                            callers.len() - 1
                        });
                        callers[index]
                            .1
                            .extend(jumps.into_iter().map(EdgeDetail::Jump));
                    }
                }
                let uses = uses
                    .into_iter()
                    .map(|hits| (hits, false))
                    .chain(implementations.into_iter().map(|hits| (hits, true)));
                for (path_hits, implements) in uses {
                    // (A test's environments' files' uses are callers, test
                    // files or not, and other environments' files' aren't;
                    // see `Traverse::test`.)
                    match &env_scope {
                        Some(scope) if scope.contains(&path_hits.path) => {}
                        Some(scope) if !scope.allows(&path_hits.path) => continue,
                        _ if skip_tests && is_test_path(&path_hits.path_kind, &path_hits.path) => {
                            continue;
                        }
                        _ => {}
                    }
                    // (Nor those of the linked trees it leaves out.)
                    if !self.args.allows_tree(path_hits.tree) {
                        continue;
                    }
                    // (A hit's callers are its context, and its other
                    // contexts, ex: an IPDL union's variants' shared `case`s';
                    // see `SearchResult::also_contextsyms`.)
                    let hits = path_hits.lines.iter().flat_map(|hit| {
                        std::iter::once((hit, hit.contextsym))
                            .chain(hit.also_contexts().map(move |sym| (hit, sym)))
                    });
                    for (hit, contextsym) in hits {
                        if contextsym.is_empty() {
                            continue;
                        }
                        let key = (contextsym, path_hits.tree, implements);
                        let index = *caller_indices.entry(key).or_insert_with(|| {
                            // (A linked tree's hits' contexts are its symbols.)
                            let details = match path_hits.tree {
                                Some(tree) => vec![EdgeDetail::Tree(tree.to_string())],
                                None => vec![],
                            };
                            callers.push((key, details));
                            callers.len() - 1
                        });
                        callers[index].1.push(EdgeDetail::Jump(format!(
                            "{}#{}",
                            path_hits.path, hit.lineno
                        )));
                    }
                }

                // Include the callable callers, up to the caller limit, looking
                // them up in order (up to the lookup limit, for symbols used in
                // many contexts which mostly aren't callable, ex: a web spec
                // algorithm's in sections of many specs); the rest are left
                // out (see `OverloadKind::UsesCallers`).
                let lookup_limit = caller_limit.saturating_mul(8).max(128);
                // (The first callers' entries, at once: as many as can be
                // included.)
                let first: Vec<Ustr> = callers
                    .iter()
                    .filter(|((_, tree, _), _)| tree.is_none())
                    .take(caller_limit as usize)
                    .map(|((sym, _, _), _)| *sym)
                    .collect();
                server.prefetch_crossref(&first).await;
                let mut included = 0;
                let mut left_out = false;
                for (lookups, ((caller_sym, caller_tree, implements), details)) in
                    callers.iter().enumerate()
                {
                    if lookups as u32 >= lookup_limit {
                        left_out = true;
                        break;
                    }
                    let (source_id, source_info) = sym_node_set
                        .ensure_symbol_from(caller_sym, *caller_tree, server, next_depth)
                        .await?;

                    let source_pretty = match source_info.get_structured().map(|meta| meta.pretty) {
                        Some(pretty) => pretty,
                        _ => ustr(""),
                    };
                    // (With `--js-names`, js-analyze's methods, which have no
                    // structured records, are callable; see `js_name_callers`.)
                    let js_method = self.args.js_names && is_js_analyze_method(caller_sym);
                    // (And an IPDL union's variant's enumerator, the context
                    // of its cases' calls; see ipdl_unions_cpp.toml.)
                    if ignore_node_set.contains(&*source_pretty)
                        || !(source_info.is_callable()
                            || js_method
                            || source_info.is_ipdl_variant_enumerator())
                    {
                        continue;
                    }
                    // (Plumbing: callers labeled to be left out of uses
                    // diagrams (ex: mozilla::detail::RunnableFunction::Run,
                    // whose callee, a runnable's lambda, has a direct edge
                    // from where it's made), and IPDL's generated dispatch,
                    // as `Recv` methods' IPC edges from their `Send` methods
                    // are their control flow.)
                    if source_info.has_label("uses-diagram:skip") || source_info.is_ipdl_dispatch()
                    {
                        continue;
                    }
                    // (Test code calling it from outside test files, ex: a
                    // gtest made by googletest's macros wherever it is; see
                    // `include_tests`.)
                    if skip_tests
                        && source_info
                            .crossref_info
                            .as_ref()
                            .is_some_and(&is_test_code)
                    {
                        continue;
                    }
                    if let Some(allowed) = &guided_classes
                        && source_info
                            .get_structured()
                            .is_some_and(|meta| meta.kind == "method")
                        && class_of_info(source_info).is_some_and(|class| !allowed.contains(&class))
                    {
                        continue;
                    }
                    if included >= caller_limit {
                        left_out = true;
                        break;
                    }
                    included += 1;
                    sym_edge_set.ensure_edge_in_graph(
                        source_id,
                        sym_id.clone(),
                        if *implements {
                            EdgeKind::Implementation
                        } else if source_info.is_hooked_by(&sym) {
                            EdgeKind::Hook
                        } else if named_callers.contains(caller_sym) {
                            EdgeKind::CrossLanguage
                        } else {
                            EdgeKind::Default
                        },
                        details.clone(),
                        &mut graph,
                    );
                    // Only traverse the edge once.  (But not with `considered`
                    // before adding the edge, which would hide cycles.)
                    if !considered.insert(source_info.symbol) {
                        continue;
                    }
                    if next_depth >= max_depth {
                        overloads_hit.push(OverloadInfo {
                            kind: OverloadKind::DepthLimitOnUses,
                            sym: Some(source_info.symbol.to_string()),
                            pretty: Some(source_pretty.to_string()),
                            exist: next_depth,
                            included: depth + 1,
                            local_limit: 0,
                            global_limit: max_depth,
                        });
                        continue;
                    }
                    trace!(sym = caller_sym.as_str(), "scheduling uses");
                    to_traverse.push_back((
                        source_info.symbol,
                        source_pretty,
                        next_depth,
                        all_traversals_valid,
                    ));
                }
                if left_out {
                    overloads_hit.push(OverloadInfo {
                        kind: OverloadKind::UsesCallers,
                        sym: Some(sym.to_string()),
                        pretty: Some(pretty.to_string()),
                        exist: callers.len() as u32,
                        included,
                        local_limit: caller_limit,
                        global_limit: 0,
                    });
                }
            } else if !self.args.retain_all_symbol_data {
                let sym_info = sym_node_set.get_mut(&sym_id);
                sym_info.reduce_memory_usage_by_dropping_non_jumpref_info();
            }
        }

        let mut traverse_options = vec![];
        traverse_options.push(json!({
            "name": "*syms*",
            // Do not put "label", so that the frontend will ignore this,
            // when showing the control panel.
            "sources": json!(source_syms),
            "targets": json!(target_syms),
        }));
        traverse_options.push(json!({
            "name": "depth",
            "label": "Depth",
            "value": max_depth,
            "default": default_max_depth,
            "range": [0, 16],
        }));
        if self.args.paths_between {
            traverse_options.push(json!({
                "name": "paths-between-node-limit",
                "label": "Node limit",
                "value": self.args.paths_between_node_limit,
                "default": 8192,
                "range": [16, 16384],
            }));
        } else {
            traverse_options.push(json!({
                "name": "node-limit",
                "label": "Node limit",
                "value": self.args.node_limit,
                "default": 384,
                "range": [16, 1024],
            }));
        }
        traverse_options.push(json!({
            // NOTE:
            //   * The name is mapped by query_core.toml
            //   * Range is not enforced on the server side.
            //     The following range is only for the UI purpose
            "name": "caller-limit",
            "label": "Caller limit",
            "value": caller_limit,
            "default": default_caller_limit,
            "range": [0, 16384],
        }));
        traverse_options.push(json!({
            "name": "include-tests",
            "label": "Test files' calls",
            "value": self.args.include_tests,
            "default": false,
            "type": "bool",
        }));
        if self.args.edge.as_str() == "class" {
            traverse_options.push(json!({
                "name": "fmus-through-depth",
                "label": "Field member uses",
                "value": self.args.traverse_field_member_uses,
                "default": -1,
                "range": [-1, 16],
            }));
        }
        traverse_options.push(json!({
            "name": "ignore-nodes",
            "label": "Ignore nodes",
            "value": match &self.args.ignore_nodes {
                Some(s) => s.clone(),
                _ => "".to_string(),
            },
            "default": "",
            "type": "string",
            "placeholder": "Comma-separated pretty names (\\, for a comma in one)",
        }));
        if left_out.is_some() {
            traverse_options.push(json!({
                "name": "show-calls",
                "label": "Left-out calls shown",
                "value": self.args.show_calls.clone().unwrap_or_default(),
                "default": "",
                "type": "string",
                "placeholder": "Groups (ex: strings), comma-separated, or all",
            }));
        }

        // ## Lambdas, by how they're called (see `fold_lambdas`).
        let (mut graph, source_set, target_set, rep) =
            match fold_lambdas(&graph, &mut sym_node_set, &mut sym_edge_set, server).await? {
                Some((folded, rep)) => {
                    let map = |set: &Vec<SymbolGraphNodeId>| -> Vec<SymbolGraphNodeId> {
                        let mut mapped: Vec<SymbolGraphNodeId> = vec![];
                        for id in set {
                            let id = rep.get(id).cloned().unwrap_or_else(|| id.clone());
                            if !mapped.contains(&id) {
                                mapped.push(id);
                            }
                        }
                        mapped
                    };
                    (folded, map(&source_set), map(&target_set), Some(rep))
                }
                None => (graph, source_set, target_set, None),
            };

        // (What the diagram left out, for its legend.)
        if let Some(left_out) = &left_out {
            traverse_options.push(left_out.to_json(&sym_node_set, rep.as_ref()));
        }
        let options = json!([
            {
                "section": "Traverse",
                "items": traverse_options,
            }
        ]);

        // ## Paths Between
        let graph_coll = if self.args.paths_between {
            // In this case, we don't want our original node set because we
            // expect it to have an order of magnitude more data than we want
            // in the result set.  So we build a new node set and graph.
            let mut paths_node_set = SymbolGraphNodeSet::new();
            let mut paths_edge_set = SymbolGraphEdgeSet::new();
            let mut paths_graph = NamedSymbolGraph::new("paths".to_string());

            trace!("performing path propagation");
            sym_node_set.propagate_paths(
                &mut graph,
                &source_set,
                &target_set,
                &sym_edge_set,
                // We've relaxed our paths-between node limit and would like to keep it that way,
                // but we definitely need to limit the resulting size of the graph, so we still need
                // to have a node limit, so we use the non-paths-between node limit (which can be
                // raised) for that.
                self.args.node_limit,
                // There's no point considering paths longer than the max depth.
                max_depth,
                &mut paths_graph,
                &mut paths_node_set,
                &mut paths_edge_set,
            );
            if paths_node_set.symbol_crossref_infos.len() as u32 >= self.args.node_limit {
                overloads_hit.push(OverloadInfo {
                    kind: OverloadKind::NodeLimit,
                    sym: None,
                    pretty: None,
                    // We don't know how many there might have been as we did a soft limit
                    // stop while propagating, so say 0 for exist but how many
                    // we included.
                    exist: 0,
                    included: paths_node_set.symbol_crossref_infos.len() as u32,
                    local_limit: 0,
                    global_limit: self.args.node_limit,
                });
            }

            SymbolGraphCollection {
                node_set: paths_node_set,
                edge_set: paths_edge_set,
                graphs: vec![paths_graph],
                overloads_hit,
                options,
                hierarchical_graphs: vec![],
            }
        } else {
            SymbolGraphCollection {
                node_set: sym_node_set,
                edge_set: sym_edge_set,
                graphs: vec![graph],
                overloads_hit,
                options,
                hierarchical_graphs: vec![],
            }
        };

        Ok(PipelineValues::SymbolGraphCollection(graph_coll))
    }
}

/// The pretty names of the `ignore-nodes` option, which separates them with
/// commas, where `\,` is a comma in a name (ex: a C++ template's,
/// `Pair<A\, B>`, or a web spec's term for several interfaces) and `\\` a
/// backslash.
fn split_ignore_nodes(list: &str) -> Vec<String> {
    let mut names = vec![];
    let mut name = String::new();
    let mut chars = list.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => name.extend(chars.next()),
            ',' => names.push(std::mem::take(&mut name)),
            c => name.push(c),
        }
    }
    names.push(name);
    names.retain(|name| !name.is_empty());
    names
}

#[test]
fn test_split_ignore_nodes() {
    assert_eq!(split_ignore_nodes("a::B,c"), vec!["a::B", "c"]);
    assert_eq!(
        split_ignore_nodes("html navigate,Pair<A\\, B>::First,a\\\\b,"),
        vec!["html navigate", "Pair<A, B>::First", "a\\b"]
    );
}

/// The popup-like UI element a UI element is in (its definition's context's,
/// or that one's, and so on), whose tag is a panel's, a menu popup's, a
/// panel view's, a popup's, a dialog's or a tooltip's (ex: `#identity-popup`,
/// the panel `#identity-popup-clear-sitedata-button` is in), if any: what
/// opens it makes the element reachable (see ui_js.toml's popups' openers);
/// or else its document, if it's a UI element which something opens (its
/// file's symbol, whose `send` slots are its openers, ex: a dialog's,
/// `gSubDialog.open(URL)`'s; see ui_markup.toml's `document_kind` and
/// ui_documents.toml).
async fn ui_container(server: &(dyn AbstractServer + Send + Sync), sym: Ustr) -> Option<Ustr> {
    let def_line = |info: &crate::file_format::crossref::CrossrefData| {
        info.definitions.iter().flatten().find_map(|hits| {
            hits.lines
                .first()
                .map(|line| (line.contextsym, line.line.clone(), hits.path))
        })
    };
    let mut current = sym;
    for _ in 0..8 {
        let info = server.crossref_lookup(&current).await.ok()??;
        let (parent, _, path) = def_line(&info)?;
        if !parent.starts_with("UI_") {
            let document = ustr(&format!(
                "FILE_{}",
                crate::file_format::analysis_manglings::mangle_file(&path)
            ));
            if document == sym {
                return None;
            }
            let opened = server
                .crossref_lookup(&document)
                .await
                .ok()
                .flatten()
                .and_then(|info| info.meta)
                .is_some_and(|meta| {
                    meta.kind == "ui"
                        && meta
                            .binding_slots
                            .iter()
                            .any(|slot| slot.props.slot_kind == BindingSlotKind::Send)
                });
            return opened.then_some(document);
        }
        let parent_info = server.crossref_lookup(&parent).await.ok()??;
        let (_, line, _) = def_line(&parent_info)?;
        let tag: String = line
            .split_once('<')
            .map(|(_, rest)| rest)
            .unwrap_or_default()
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '-' || *c == ':')
            .collect();
        let tag = tag.strip_prefix("html:").unwrap_or(&tag);
        if matches!(
            tag,
            "panel" | "menupopup" | "panelview" | "popup" | "dialog" | "tooltip"
        ) {
            return Some(parent);
        }
        current = parent;
    }
    None
}

/// How many structs and unions an IPDL union can be in (through one
/// another) on the way to the messages carrying it, and how many of those
/// messages, for the callers of its variants' enumerators (see the uses
/// traversal's).
const MAX_UNION_CONTAINERS: usize = 3;
const MAX_UNION_MESSAGES: usize = 8;

/// An event's calls in its receivers' cases (see the traversal's), as each's
/// receiver, callee and jump: its callees (crossref's, whose uses' contexts
/// are the event, ex: `case "Screenshots:Download":
/// this.requestDownloadScreenshot(...)`'s), each by the receiver whose use of
/// the event (its `case`'s, or its test's, `uses`: path, line and context) is
/// the last of the event's uses before the call in the call's file; none for
/// a call whose last use before it isn't a receiver's (ex: a receiver the
/// diagram left out, as test code, or another function's after the
/// receiver's, as an IPDL union's variant's `case`s in two functions of a
/// file are; see ipdl_unions_cpp.toml).
fn case_callees(
    uses: &[(Ustr, u32, Ustr)],
    receivers: &HashSet<Ustr>,
    callees: &[Callee],
) -> Vec<(Ustr, Ustr, String)> {
    let mut found = vec![];
    for callee in callees {
        let Some((path, lines)) = callee.jump.rsplit_once('#') else {
            continue;
        };
        let Some(line) = lines.split(',').filter_map(|l| l.parse::<u32>().ok()).min() else {
            continue;
        };
        let receiver = uses
            .iter()
            .filter(|(p, l, _)| p.as_str() == path && *l < line)
            .max_by_key(|(_, l, _)| *l)
            .map(|(_, _, context)| *context)
            .filter(|context| receivers.contains(context));
        if let Some(receiver) = receiver {
            found.push((receiver, callee.sym, callee.jump.clone()));
        }
    }
    found
}

/// Whether a symbol is js-analyze's bare name's (`#name`: every `.name`'s,
/// in any file), not a function's.
fn is_js_analyze_name(sym: &str) -> bool {
    sym.len() > 1 && sym.starts_with('#') && !sym.contains('/')
}

/// Whether a symbol is js-analyze's method's (`Owner#name`, ex:
/// `gIdentityHandler#clearSiteData`), which has no structured record.
fn is_js_analyze_method(sym: &str) -> bool {
    sym.split_once('#').is_some_and(|(owner, name)| {
        !owner.is_empty() && !name.is_empty() && !sym.contains('/') && !sym.starts_with("UI_")
    })
}

/// The receiver of a JS call's (or property's) use, by its line's text before
/// its bounds: its last component (ex: "gContextMenu", of
/// `gContextMenu.takeScreenshot()`; "ScreenshotsUtils", of
/// `lazy.ScreenshotsUtils.notify(...)`; "this").
fn js_receiver(line: &str, start: usize) -> Option<&str> {
    let before = line.get(..start)?.trim_end();
    let before = before
        .strip_suffix("?.")
        .or_else(|| before.strip_suffix('.'))?;
    let begin = before
        .rfind(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$' || c == '#'))
        .map_or(0, |at| at + 1);
    let name = &before[begin..];
    (!name.is_empty()).then_some(name)
}

/// Whether a JS receiver's name names an owner (a class or object), as
/// Gecko's code names instances: ignoring case and the prefixes `g`, `ns`,
/// `m`, `_` and `#` (ex: "gContextMenu" names `nsContextMenu`), or starting
/// with its name, if it's 6 characters or more (ex: "gTrustPanelHandler"
/// names `TrustPanel`).
fn js_receiver_names(receiver: &str, owner: &str) -> bool {
    let normal = |name: &str| -> String {
        let mut name = name.trim_start_matches(['_', '#']).to_string();
        for prefix in ["ns", "g", "m"] {
            if name.len() > prefix.len() + 2
                && name.starts_with(prefix)
                && name[prefix.len()..].starts_with(|c: char| c.is_ascii_uppercase())
            {
                name = name[prefix.len()..].to_string();
                break;
            }
        }
        name.to_ascii_lowercase()
    };
    let (receiver, owner) = (normal(receiver), normal(owner));
    // (Or an owner's instance's name starting with it, ex:
    // "gTrustPanelHandler", a `TrustPanel`.)
    (receiver.len() >= 4 && receiver == owner) || (owner.len() >= 6 && receiver.starts_with(&owner))
}

/// A JS symbol's callers by name (see `Traverse::js_names`): the contexts of
/// the uses of its name's js-analyze symbol (`#name`) whose receivers name its
/// owner (see `js_receiver_names`), or, in the files defining it (and no
/// other definition of its name), are `this` (ex: `this.clearSiteData(event)`,
/// for js-analyze's `gIdentityHandler#clearSiteData`), with where they use
/// it.  For a
/// scip-typescript symbol, its name is its structured record's `js_sym` and
/// its owner is its symbol's last component's (ex: "ScreenshotsUtils", of
/// `.../ScreenshotsUtils.takeScreenshot().`); for a js-analyze symbol
/// `Owner#name`, its own.
async fn js_name_callers(
    server: &(dyn AbstractServer + Send + Sync),
    sym: Ustr,
    js_sym: Option<Ustr>,
    def_paths: &[Ustr],
) -> Vec<(Ustr, Vec<String>)> {
    let (name_sym, owner) = if sym.starts_with("S_js_") {
        let Some(js_sym) = js_sym.filter(|js| js.starts_with('#')) else {
            return vec![];
        };
        // (".../ScreenshotsUtils.takeScreenshot()." or ".../nsContextMenu#takeScreenshot().")
        let last = sym.trim_end_matches('.').trim_end_matches("()");
        let owner = last
            .rsplit('/')
            .next()
            .and_then(|tail| tail.rsplit_once(['.', '#']))
            .map(|(owner, _)| owner.rsplit(['.', '#']).next().unwrap_or(owner).to_string());
        (js_sym, owner.unwrap_or_default())
    } else if let Some((owner, name)) = sym.split_once('#')
        && !owner.is_empty()
        && !name.is_empty()
        && !sym.contains('/')
    {
        (ustr(&format!("#{}", name)), owner.to_string())
    } else {
        return vec![];
    };
    if owner.is_empty() || name_sym == sym {
        return vec![];
    }
    let Ok(Some(info)) = server.crossref_lookup(&name_sym).await else {
        return vec![];
    };
    // (A `this.name(...)` is its own only in a file defining one `name`.)
    let defines_once = |path: Ustr| {
        info.definitions
            .iter()
            .flatten()
            .filter(|hits| hits.path == path)
            .map(|hits| hits.lines.len())
            .sum::<usize>()
            == 1
    };
    // (A file defining the name itself calls its own, not this one, ex: pdf.js's
    // viewer.mjs's `this.downloadManager.download()`, of its own
    // BaseDownloadManager, not viewer-geckoview.mjs's.)
    let defining: HashSet<Ustr> = info
        .definitions
        .iter()
        .flatten()
        .map(|hits| hits.path)
        .collect();
    let mut callers: Vec<(Ustr, Vec<String>)> = vec![];
    for hits in info.uses.iter().flatten() {
        if !def_paths.contains(&hits.path) && defining.contains(&hits.path) {
            continue;
        }
        for line in &hits.lines {
            if line.contextsym.is_empty() || line.contextsym == sym {
                continue;
            }
            let Some(receiver) = js_receiver(&line.line, line.bounds.0 as usize) else {
                continue;
            };
            let named = js_receiver_names(receiver, &owner)
                || (receiver == "this"
                    && def_paths.contains(&hits.path)
                    && defines_once(hits.path));
            if !named {
                continue;
            }
            let jump = format!("{}#{}", hits.path, line.lineno);
            match callers
                .iter_mut()
                .find(|(caller, _)| *caller == line.contextsym)
            {
                Some((_, jumps)) => jumps.push(jump),
                None => callers.push((line.contextsym, vec![jump])),
            }
        }
    }
    callers
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use ustr::ustr;

    use crate::file_format::crossref::Callee;

    #[test]
    fn test_case_callees() {
        // ScreenshotsComponentChild::handleEvent's `case
        // "Screenshots:Download":` (line 147, its use of the event) and its
        // `this.requestDownloadScreenshot(event.detail.region);` (148, whose
        // context is the event): the receiver's call.  Another file's call,
        // whose receiver's use is after it, and one whose receiver the
        // diagram left out, have none.
        let path = ustr("browser/actors/ScreenshotsComponentChild.sys.mjs");
        let other = ustr("browser/actors/Other.sys.mjs");
        let receiver = ustr("S_js_typescript_ScreenshotsComponentChild#handleEvent().");
        let test = ustr("S_js_typescript_test#handleEvent().");
        let uses = [
            (path, 147, receiver),
            (
                ustr("browser/components/screenshots/Overlay.sys.mjs"),
                1394,
                ustr("send"),
            ),
            (other, 30, receiver),
            (ustr("test.js"), 5, test),
        ];
        let callee = |sym: &str, jump: &str| Callee {
            jump: jump.to_string(),
            kind: ustr("method"),
            pretty: None,
            sym: ustr(sym),
            tree: None,
            implements: false,
            hook: false,
        };
        let callees = [
            callee("requestDownloadScreenshot", &format!("{}#148", path)),
            callee("early", &format!("{}#10", other)),
            callee("tested", "test.js#6"),
        ];
        let receivers: HashSet<_> = [receiver].into_iter().collect();
        assert_eq!(
            super::case_callees(&uses, &receivers, &callees),
            vec![(
                receiver,
                ustr("requestDownloadScreenshot"),
                format!("{}#148", path)
            )]
        );
    }

    #[test]
    fn test_js_receiver_names() {
        // A JS use's receiver, and whether it names an owner, as Gecko names
        // instances (ex: `gContextMenu`, an `nsContextMenu`).
        assert_eq!(
            super::js_receiver("gContextMenu.takeScreenshot();", 13),
            Some("gContextMenu")
        );
        assert_eq!(
            super::js_receiver("lazy.ScreenshotsUtils.notify(window, \"Shortcut\");", 22),
            Some("ScreenshotsUtils")
        );
        assert_eq!(
            super::js_receiver("this.clearSiteData(event);", 5),
            Some("this")
        );
        assert_eq!(super::js_receiver("clearSiteData(event);", 0), None);
        assert!(super::js_receiver_names("gContextMenu", "nsContextMenu"));
        assert!(super::js_receiver_names(
            "SiteDataManager",
            "SiteDataManager"
        ));
        assert!(!super::js_receiver_names("gBrowser", "nsContextMenu"));
        assert!(!super::js_receiver_names("map", "Map"));
        assert!(super::js_receiver_names("gTrustPanelHandler", "TrustPanel"));
        assert!(!super::js_receiver_names("gPanelHandler", "TrustPanel"));
        assert!(super::is_js_analyze_method(
            "gIdentityHandler#clearSiteData"
        ));
        assert!(!super::is_js_analyze_method("#clearSiteData"));
        assert!(!super::is_js_analyze_method("UI_cmd#x"));
        assert!(super::is_js_analyze_name("#name"));
        assert!(!super::is_js_analyze_name("MenuItem#root"));
        assert!(!super::is_js_analyze_name("#web/lib/wasm/proxy-wrapper.ts"));
    }

    use clap::Parser;

    #[derive(Parser)]
    struct Wrapper {
        #[clap(flatten)]
        traverse: super::Traverse,
    }

    /// The linked trees a traversal may reach (see `Traverse::trees`).
    #[test]
    fn test_allows_tree() {
        let parse = |args: &[&str]| {
            Wrapper::parse_from(std::iter::once("traverse").chain(args.iter().copied())).traverse
        };
        let tree = |name: &str| Some(ustr::ustr(name));
        let all = parse(&[]);
        assert!(all.allows_tree(None) && all.allows_tree(tree("firefox-disco")));
        let specs = parse(&["--trees", "wubspecs,webkit"]);
        assert!(specs.allows_tree(None) && specs.allows_tree(tree("webkit")));
        assert!(!specs.allows_tree(tree("firefox-disco")));
        let not = parse(&["--exclude-trees", "firefox-disco"]);
        assert!(!not.allows_tree(tree("firefox-disco")) && not.allows_tree(tree("webkit")));
    }
}
