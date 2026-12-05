//! The "wut" diagram (`wut:` queries, a prototype): what sends a family of
//! events (ex: an observer topic, and the others the files sending it send,
//! as network:link-status-changed's network:networkid-changed and
//! network:link-type-changed, which each platform's network link service
//! sends), on which platforms, and what receives them, for static/js/wut.js
//! to lay out and draw in the browser (with graph-clusters.js's clusters:
//! each platform's senders in a box of their own, which opens to show how
//! they get there, and each event in its own color, as a subway line, the
//! same in every platform's box).
//!
//! It's a graph of the senders' callers (a uses traversal of the events, as
//! `calls-to:`'s) and of the receivers' callees (a callees traversal, as
//! `calls-from:`'s), in the mozsearch-interactive format, whose first graph
//! has a `wut` object: the events (in the family's order, for their colors),
//! the files sending them, the nodes of each traversal (`senders`, from the
//! uses traversal, and `receivers`), and the nodes' platform families, by
//! their definitions' files (see `AbstractServer::path_platforms`; none for
//! files with no platform data), or a lambda's by its creator's.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use async_trait::async_trait;
use clap::{Args, Parser, ValueEnum};
use serde_json::{Value, json};
use tokio_stream::StreamExt;
use ustr::{Ustr, ustr};

use super::{
    cmd_graph::{Graph, GraphCommand},
    cmd_traverse::{Traverse, TraverseCommand},
    interface::{
        GraphInput, PipelineCommand, PipelineValues, SymbolCrossrefInfo, SymbolCrossrefInfoList,
        SymbolMetaFlags, SymbolQuality, SymbolRelation,
    },
};
use crate::{
    abstract_server::{AbstractServer, ErrorDetails, ErrorLayer, Result, ServerError},
    file_format::{
        analysis::{BindingOwnerLang, BindingSlotKind},
        crossref::CrossrefData,
        repo_data_ingestion::ALL_PLATFORMS,
    },
};

/// The most files sending the queried events whose analysis is read for the
/// others they send.
const MAX_SENDER_FILES: usize = 24;

/// How a wut diagram groups the senders (see wut.js).
#[derive(Clone, Copy, Debug, PartialEq, ValueEnum)]
pub enum WutLanes {
    /// By the platforms their files are (ex: an observer topic's, sent by
    /// each platform's network link service).
    Platform,
    /// By their subsystems (ex: blob URLs', mostly every platform's or
    /// desktop's JS).
    Subsystem,
}

/// A diagram of a family of events' senders and receivers (see the
/// module's comment), from the events' crossref data (ex: an observer topic's,
/// by its name, as `calls-to:`'s).
#[derive(Debug, Args)]
pub struct Wut {
    /// How many calls deep the senders' callers go (the uses traversal's
    /// depth, from the events).
    #[clap(long, value_parser = clap::value_parser!(u32).range(1..=8), default_value = "4")]
    pub depth: u32,

    /// How many calls deep the receivers' callees go (the callees
    /// traversal's depth, from the events: 1 for only the receivers).
    #[clap(long, value_parser = clap::value_parser!(u32).range(1..=4), default_value = "1")]
    pub receiver_depth: u32,

    /// The most events in the family, the queried ones' included.
    #[clap(long, value_parser = clap::value_parser!(u32).range(1..=12), default_value = "8")]
    pub max_events: u32,

    /// Only the queried events, without the others their files send.
    #[clap(long, value_parser)]
    pub no_family: bool,

    /// Include test code's sends, receives and calls (see
    /// `Traverse::include_tests`).
    #[clap(long, value_parser)]
    pub include_tests: bool,

    /// How the senders are grouped.
    #[clap(long, value_enum, default_value = "platform")]
    pub lanes: WutLanes,
}

/// An event symbol's kind, its prefix (ex: "OBSTOPIC", an observer topic's),
/// for its family, which is of its kind (ex: no observer topics in a blob
/// URL's).
fn event_kind(sym: &str) -> &str {
    sym.split_once('_').map_or(sym, |(kind, _)| kind)
}

#[derive(Debug)]
pub struct WutCommand {
    pub args: Wut,
}

/// The symbols of an event's send slots, or None if it isn't an event.
fn send_slots(info: &CrossrefData) -> Option<HashSet<Ustr>> {
    let slots = &info.meta.as_ref()?.binding_slots;
    let is_event = slots
        .iter()
        .any(|slot| slot.props.owner_lang == BindingOwnerLang::Event);
    is_event.then(|| {
        slots
            .iter()
            .filter(|slot| {
                slot.props.owner_lang == BindingOwnerLang::Event
                    && slot.props.slot_kind == BindingSlotKind::Send
            })
            .map(|slot| slot.sym)
            .collect()
    })
}

/// The files of an event's uses in its senders (its send slots' symbols),
/// but those `skip` leaves out (by their path kinds and paths).
fn sender_files(info: &CrossrefData, skip: &dyn Fn(&str, &str) -> bool) -> BTreeSet<Ustr> {
    let senders = send_slots(info).unwrap_or_default();
    info.uses
        .iter()
        .flatten()
        .filter(|hits| !skip(&hits.path_kind, &hits.path))
        .filter(|hits| {
            hits.lines
                .iter()
                .any(|line| senders.contains(&line.contextsym))
        })
        .map(|hits| hits.path)
        .collect()
}

/// The nodes of a mozsearch-interactive graph (its first's).
fn graph_nodes(input: &GraphInput) -> Vec<Ustr> {
    input.graphs[0]["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|node| node.as_str().or_else(|| node["sym"].as_str()))
        .map(ustr)
        .collect()
}

/// `b` merged into `a`: its first graph's nodes and edges (but those `a`
/// has), its symbols, overloads, and roots (the `*syms*` options item's
/// sources and targets).
fn merge_graph_inputs(a: &mut GraphInput, b: GraphInput) {
    let mut nodes: Vec<Value> = a.graphs[0]["nodes"].as_array().cloned().unwrap_or_default();
    let have: HashSet<String> = nodes.iter().map(|node| node.to_string()).collect();
    for node in b.graphs[0]["nodes"].as_array().into_iter().flatten() {
        if !have.contains(&node.to_string()) {
            nodes.push(node.clone());
        }
    }
    let mut edges: Vec<Value> = a.graphs[0]["edges"].as_array().cloned().unwrap_or_default();
    let ends = |edge: &Value| (edge["from"].to_string(), edge["to"].to_string());
    let have: HashSet<(String, String)> = edges.iter().map(ends).collect();
    for edge in b.graphs[0]["edges"].as_array().into_iter().flatten() {
        if !have.contains(&ends(edge)) {
            edges.push(edge.clone());
        }
    }
    a.graphs[0]["nodes"] = json!(nodes);
    a.graphs[0]["edges"] = json!(edges);
    a.symbols.extend(b.symbols);
    a.overloads_hit.extend(b.overloads_hit);
    let roots = |options: &Value| -> Option<(Vec<Value>, Vec<Value>)> {
        let item = options
            .as_array()?
            .iter()
            .flat_map(|section| section["items"].as_array().into_iter().flatten())
            .find(|item| item["name"] == "*syms*")?;
        Some((
            item["sources"].as_array().cloned().unwrap_or_default(),
            item["targets"].as_array().cloned().unwrap_or_default(),
        ))
    };
    if let Some((sources, targets)) = roots(&b.options) {
        for section in a.options.as_array_mut().into_iter().flatten() {
            for item in section["items"].as_array_mut().into_iter().flatten() {
                if item["name"] == "*syms*" {
                    for (key, extra) in [("sources", &sources), ("targets", &targets)] {
                        let mut list = item[key].as_array().cloned().unwrap_or_default();
                        for sym in extra {
                            if !list.contains(sym) {
                                list.push(sym.clone());
                            }
                        }
                        item[key] = json!(list);
                    }
                }
            }
        }
    }
}

fn problem(message: String) -> ServerError {
    ServerError::StickyProblem(ErrorDetails {
        layer: ErrorLayer::BadInput,
        message,
    })
}

#[derive(Parser)]
struct TraverseArgs {
    #[command(flatten)]
    traverse: Traverse,
}

#[derive(Parser)]
struct GraphArgs {
    #[command(flatten)]
    graph: Graph,
}

#[async_trait]
impl PipelineCommand for WutCommand {
    async fn execute(
        &self,
        server: &(dyn AbstractServer + Send + Sync),
        input: PipelineValues,
    ) -> Result<PipelineValues> {
        let cil = match input {
            PipelineValues::SymbolCrossrefInfoList(cil) => cil,
            _ => return Err(problem("wut needs a CrossrefInfoList".to_string())),
        };
        let mapping = server.diagram_mapping();
        let include_tests = self.args.include_tests;
        let skip = move |path_kind: &str, path: &str| {
            !include_tests
                && match &mapping {
                    Some(mapping) => mapping.is_test_path(path_kind, path),
                    None => path_kind == "test",
                }
        };

        // The queried events, and the files sending them.
        let mut events: Vec<SymbolCrossrefInfo> = cil
            .symbol_crossref_infos
            .into_iter()
            .filter(|info| send_slots(&info.crossref_info).is_some())
            .collect();
        if events.is_empty() {
            return Err(problem(
                "wut: diagrams are of events, ex: an observer topic (`wut:'network:link-status-changed'`)"
                    .to_string(),
            ));
        }
        let mut files: BTreeSet<Ustr> = BTreeSet::new();
        for event in &events {
            files.extend(sender_files(&event.crossref_info, &skip));
        }

        // The other events of their kinds at least two of those files send
        // (by their analysis records' send slots), most sent first.
        if !self.args.no_family && (events.len() as u32) < self.args.max_events {
            let queried: HashSet<Ustr> = events.iter().map(|event| event.symbol).collect();
            let kinds: HashSet<String> = events
                .iter()
                .map(|event| event_kind(&event.symbol).to_string())
                .collect();
            let mut sent_by: HashMap<Ustr, BTreeSet<Ustr>> = HashMap::new();
            for path in files.iter().take(MAX_SENDER_FILES) {
                let Ok(mut records) = server.fetch_raw_analysis(path).await else {
                    continue;
                };
                while let Some(record) = records.next().await {
                    if record["target"].is_null() || record["slot"] != "send" {
                        continue;
                    }
                    if let Some(sym) = record["sym"].as_str()
                        && !queried.contains(&ustr(sym))
                        && kinds.contains(event_kind(sym))
                    {
                        sent_by.entry(ustr(sym)).or_default().insert(*path);
                    }
                }
            }
            let mut family: Vec<(Ustr, usize)> = sent_by
                .into_iter()
                .map(|(sym, paths)| (sym, paths.len()))
                .filter(|(_, count)| *count >= 2)
                .collect();
            family.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            for (sym, _) in family {
                if events.len() as u32 >= self.args.max_events {
                    break;
                }
                let Some(info) = server.crossref_lookup(&sym).await? else {
                    continue;
                };
                if send_slots(&info).is_none() {
                    continue;
                }
                events.push(SymbolCrossrefInfo {
                    symbol: sym,
                    crossref_info: info,
                    relation: SymbolRelation::Queried,
                    quality: SymbolQuality::ExplicitSymbol,
                    overloads_hit: vec![],
                    flags: SymbolMetaFlags::default(),
                    fallback_pretty: None,
                });
            }
        }
        let mut all_files: BTreeSet<Ustr> = BTreeSet::new();
        for event in &events {
            all_files.extend(sender_files(&event.crossref_info, &skip));
        }

        // The senders' callers and the receivers' callees.
        let traverse = |edge: &str, depth: u32| -> Result<TraverseCommand> {
            let depth = depth.to_string();
            let mut args = vec!["traverse", "--edge", edge, "--max-depth", &depth];
            if include_tests {
                args.push("--include-tests");
            }
            let parsed = TraverseArgs::try_parse_from(args)
                .map_err(|err| problem(format!("wut's traversal: {}", err)))?;
            Ok(TraverseCommand {
                args: parsed.traverse,
            })
        };
        let graph = || -> Result<GraphCommand> {
            let parsed = GraphArgs::try_parse_from(["graph", "--format", "mozsearch-interactive"])
                .map_err(|err| problem(format!("wut's graph: {}", err)))?;
            Ok(GraphCommand { args: parsed.graph })
        };
        let roots = || {
            PipelineValues::SymbolCrossrefInfoList(SymbolCrossrefInfoList {
                symbol_crossref_infos: events
                    .iter()
                    .map(|event| SymbolCrossrefInfo {
                        symbol: event.symbol,
                        crossref_info: event.crossref_info.clone(),
                        relation: SymbolRelation::Queried,
                        quality: event.quality.clone(),
                        overloads_hit: vec![],
                        flags: event.flags,
                        fallback_pretty: event.fallback_pretty,
                    })
                    .collect(),
                unknown_symbols: vec![],
            })
        };
        let render = |values: PipelineValues| async move {
            match graph()?.execute(server, values).await? {
                PipelineValues::GraphInput(input) => Ok(input),
                _ => Err(problem("wut's graph wasn't interactive".to_string())),
            }
        };
        let senders = traverse("uses", self.args.depth)?
            .execute(server, roots())
            .await?;
        let mut output = render(senders).await?;
        let receivers = traverse("callees", self.args.receiver_depth)?
            .execute(server, roots())
            .await?;
        let receivers = render(receivers).await?;
        let event_syms: HashSet<Ustr> = events.iter().map(|event| event.symbol).collect();
        let sender_nodes: Vec<Ustr> = graph_nodes(&output)
            .into_iter()
            .filter(|sym| !event_syms.contains(sym))
            .collect();
        let receiver_nodes: Vec<Ustr> = graph_nodes(&receivers)
            .into_iter()
            .filter(|sym| !event_syms.contains(sym))
            .collect();
        merge_graph_inputs(&mut output, receivers);

        // The nodes' platform families: those of all of their definitions'
        // files (but tests'), or declarations', or their jumprefs' (ex: one
        // method symbol of two platforms' implementations of a class, as
        // netwerk/system/linux/'s and mac/'s nsNetworkLinkService's), every
        // family's if one of them is every family's, and none if none of
        // them has platform data.
        let mut platforms: BTreeMap<Ustr, Vec<Ustr>> = BTreeMap::new();
        let mut file_platforms: HashMap<String, Vec<Ustr>> = HashMap::new();
        // (And the subsystems of those with no structured record, ex:
        // js-analyze's symbols, by their first such file's.)
        let mut subsystems: BTreeMap<Ustr, Ustr> = BTreeMap::new();
        for sym in graph_nodes(&output) {
            // (A lambda has no definitions or declarations, but its uses, so
            // its platforms are those of the function making it, its
            // `lambdaCreator`, or of that one's, for a lambda in a lambda.)
            let mut paths: BTreeSet<String> = BTreeSet::new();
            let mut current = sym;
            for _ in 0..8 {
                let Some(info) = server.crossref_lookup(&current).await? else {
                    break;
                };
                for hits in [&info.definitions, &info.declarations] {
                    if paths.is_empty() {
                        paths.extend(
                            hits.iter()
                                .flatten()
                                .filter(|hits| !skip(&hits.path_kind, &hits.path))
                                .map(|hits| hits.path.to_string()),
                        );
                    }
                }
                let creator = info
                    .meta
                    .as_ref()
                    .and_then(|meta| meta.extra.get("lambdaCreator"))
                    .and_then(Value::as_str);
                match creator {
                    Some(creator) if paths.is_empty() => current = ustr(creator),
                    _ => break,
                }
            }
            if paths.is_empty()
                && let Some(jump) = output.symbols.get(&sym).and_then(|jumpref| {
                    jumpref
                        .jumps
                        .definition
                        .as_ref()
                        .or(jumpref.jumps.declaration.as_ref())
                })
            {
                paths.insert(
                    jump.rsplit_once('#')
                        .map_or(jump.as_str(), |(path, _)| path)
                        .to_string(),
                );
            }
            let has_subsystem = output
                .symbols
                .get(&sym)
                .and_then(|jumpref| jumpref.meta.as_ref())
                .is_some_and(|meta| meta.subsystem.is_some());
            if !has_subsystem
                && let Some(subsystem) = paths
                    .iter()
                    .next()
                    .and_then(|path| server.file_facet_info(path))
                    .and_then(|(_, subsystem)| subsystem)
            {
                subsystems.insert(sym, subsystem);
            }
            let mut families: BTreeSet<Ustr> = BTreeSet::new();
            for path in paths {
                let of_file = file_platforms
                    .entry(path.clone())
                    .or_insert_with(|| server.path_platforms(&path));
                families.extend(of_file.iter().copied());
            }
            if families.contains(&ustr(ALL_PLATFORMS)) {
                platforms.insert(sym, vec![ustr(ALL_PLATFORMS)]);
            } else if !families.is_empty() {
                platforms.insert(sym, families.into_iter().collect());
            }
        }
        let events_json: Vec<Value> = events
            .iter()
            .map(|event| {
                json!({
                    "sym": event.symbol,
                    "pretty": event.get_pretty(),
                    "files": sender_files(&event.crossref_info, &skip),
                })
            })
            .collect();
        // (Its controls, the panel's, for its own terms (see query_core.toml's
        // `wut-depth:` and the others), rather than the traversals', but for
        // the data items, ex: the roots, `*syms*`.)
        let data_items: Vec<Value> = output
            .options
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|section| section["items"].as_array().cloned().unwrap_or_default())
            .filter(|item| {
                item["name"]
                    .as_str()
                    .is_some_and(|name| name.starts_with('*'))
            })
            .collect();
        let mut items = data_items;
        items.extend([
            json!({
                "name": "wut-depth", "label": "Senders' callers' depth",
                "value": self.args.depth, "default": 4, "range": [1, 8],
            }),
            json!({
                "name": "wut-receiver-depth", "label": "Receivers' callees' depth",
                "value": self.args.receiver_depth, "default": 1, "range": [1, 4],
            }),
            json!({
                "name": "wut-max-events", "label": "Most events",
                "value": self.args.max_events, "default": 8, "range": [1, 12],
            }),
            json!({
                "name": "wut-family", "label": "Other events their files send", "type": "bool",
                "value": !self.args.no_family, "default": true,
            }),
            json!({
                "name": "include-tests", "label": "Test files' calls", "type": "bool",
                "value": include_tests, "default": false,
            }),
            json!({
                "name": "wut-lanes", "label": "Senders' boxes",
                "value": match self.args.lanes {
                    WutLanes::Platform => "platform",
                    WutLanes::Subsystem => "subsystem",
                },
                "default": "platform",
                "choices": [
                    { "value": "platform", "label": "by platform" },
                    { "value": "subsystem", "label": "by subsystem" },
                ],
            }),
        ]);
        output.options = json!([{ "section": "Wut", "items": items }]);
        output.graphs[0]["wut"] = json!({
            "events": events_json,
            "files": all_files,
            "senders": sender_nodes,
            "receivers": receiver_nodes,
            "platforms": platforms,
            "subsystems": subsystems,
            "lanes": match self.args.lanes {
                WutLanes::Platform => "platform",
                WutLanes::Subsystem => "subsystem",
            },
        });
        Ok(PipelineValues::GraphInput(output))
    }
}
