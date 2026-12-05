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

/// How a wut diagram's events are split (see wut.js).
#[derive(Clone, Copy, Debug, PartialEq, ValueEnum)]
pub enum WutSplit {
    /// A station for each event.
    None,
    /// A station for each of an event's owners: the classes (or else the
    /// files) of its senders and receivers (see `owner_of`), so that each
    /// owner's are a diagram of their own, ex: blob URLs', which, unlike an
    /// observer topic's broadcasts, the code making them mostly revokes, in
    /// the same class or file (and an owner making some but revoking none
    /// stands out).
    Owner,
}

/// The owner of a sender or receiver `sym` of an event, whose use of it is
/// in `path` (see `WutSplit::Owner`): its class (a lambda's creator's), by
/// its structured record's parent (but a namespace), or js-analyze's
/// `Class#method` symbol's, in that file, or else the file; as a key, and
/// its name.
async fn owner_of(
    server: &(dyn AbstractServer + Send + Sync),
    sym: Ustr,
    path: Ustr,
) -> Result<(String, String)> {
    let mut current = sym;
    let mut class: Option<String> = None;
    for _ in 0..8 {
        let info = server.crossref_lookup(&current).await?;
        let meta = info.as_ref().and_then(|info| info.meta.as_ref());
        if let Some(creator) = meta
            .and_then(|meta| meta.extra.get("lambdaCreator"))
            .and_then(Value::as_str)
        {
            current = ustr(creator);
            continue;
        }
        let closure =
            |parent: &str| parent.len() == 18 && parent[2..].bytes().all(|b| b.is_ascii_hexdigit());
        if let Some(parent) = meta.and_then(|meta| meta.parent_sym)
            && !parent.starts_with("NS_")
            && !closure(&parent)
        {
            class = match parent.strip_prefix("T_") {
                Some(name) => Some(name.to_string()),
                None => server
                    .crossref_lookup(&parent)
                    .await?
                    .and_then(|info| info.meta)
                    .map(|meta| meta.pretty.to_string()),
            };
        } else if let Some((name, _)) = current.split_once('#')
            && !name.is_empty()
            && !current.starts_with("S_")
        {
            class = Some(name.to_string());
        }
        break;
    }
    let file = path.rsplit('/').next().unwrap_or(&path).to_string();
    Ok(match class {
        Some(class) => (
            format!("{}#{}", path, class),
            class.rsplit("::").next().unwrap_or(&class).to_string(),
        ),
        None => (path.to_string(), file),
    })
}

/// The events each node is on the way to (through `senders`) or from
/// (through `receivers`), by their indices in `events`, from a
/// mozsearch-interactive graph's `edges` (see `WutCommand::execute`).
fn carried_events(
    edges: &Value,
    events: &[Ustr],
    senders: &HashSet<Ustr>,
    receivers: &HashSet<Ustr>,
) -> BTreeMap<Ustr, BTreeSet<usize>> {
    let mut callers: HashMap<Ustr, Vec<Ustr>> = HashMap::new();
    let mut callees: HashMap<Ustr, Vec<Ustr>> = HashMap::new();
    for edge in edges.as_array().into_iter().flatten() {
        let (Some(from), Some(to)) = (edge["from"].as_str(), edge["to"].as_str()) else {
            continue;
        };
        callers.entry(ustr(to)).or_default().push(ustr(from));
        callees.entry(ustr(from)).or_default().push(ustr(to));
    }
    let mut carries: BTreeMap<Ustr, BTreeSet<usize>> = BTreeMap::new();
    for (i, event) in events.iter().enumerate() {
        carries.entry(*event).or_default().insert(i);
        for (next, side) in [(&callers, senders), (&callees, receivers)] {
            let mut queue = vec![*event];
            while let Some(current) = queue.pop() {
                for other in next.get(&current).into_iter().flatten() {
                    if side.contains(other) && carries.entry(*other).or_default().insert(i) {
                        queue.push(*other);
                    }
                }
            }
        }
    }
    carries
}

/// A source record of a value (a local's, argument's, field's or
/// property's, by its syntax), or of an event's use: its line, columns and
/// symbol (the first of its symbols).
struct SourceValue {
    lno: u32,
    start: u32,
    end: u32,
    sym: Ustr,
    value: bool,
}

impl SourceValue {
    fn of(record: &Value) -> Option<Self> {
        record.get("source")?;
        let (lno, cols) = record["loc"].as_str()?.split_once(':')?;
        let (start, end) = cols.split_once('-')?;
        let sym = record["sym"].as_str()?.split(',').next()?;
        let syntax = record["syntax"].as_str().unwrap_or_default();
        let value = syntax.split(',').any(|kind| {
            matches!(
                kind,
                "field" | "var" | "variable" | "local" | "arg" | "prop" | "param"
            )
        });
        Some(SourceValue {
            lno: lno.parse().ok()?,
            start: start.parse().ok()?,
            end: end.parse().ok()?,
            sym: ustr(sym),
            value,
        })
    }
}

/// Where the value of a use of `event` on line `lno` (crossref's `line` and
/// `bounds`, which are its trimmed text's) is, to follow (see wut.js's
/// trace links): a sent (made) value's, forward from the variable or field
/// it's assigned to (the line's last value before it, with an `=` between,
/// ex: `this.#lastAvatarURL = URL.createObjectURL(file)`'s
/// `#lastAvatarURL`), or a received (revoked) one's, backward from the first
/// value after it (ex: `URL.revokeObjectURL(this.#lastAvatarURL)`'s); by the
/// event's own source record's columns, on the line.
fn value_place(
    values: &[SourceValue],
    event: Ustr,
    lno: u32,
    line: &str,
    bounds: (u32, u32),
    received: bool,
) -> Option<(Ustr, &'static str)> {
    let on_line: Vec<&SourceValue> = values.iter().filter(|value| value.lno == lno).collect();
    let use_ = on_line.iter().find(|value| value.sym == event)?;
    let indent = use_.start.checked_sub(bounds.0)?;
    if received {
        return on_line
            .iter()
            .filter(|value| value.value && value.start >= use_.end)
            .min_by_key(|value| value.start)
            .map(|value| (value.sym, "backward"));
    }
    // (The nearest value before it with an `=` between, not the call's own
    // object, ex: `URL.`.)
    let mut before: Vec<&&SourceValue> = on_line
        .iter()
        .filter(|value| value.value && value.end <= use_.start)
        .collect();
    before.sort_by_key(|value| std::cmp::Reverse(value.end));
    before
        .into_iter()
        .find(|value| {
            let between = line
                .get((value.end - indent) as usize..(use_.start - indent) as usize)
                .unwrap_or_default();
            between.contains('=') && !between.contains("==") && !between.contains("=>")
        })
        .map(|value| (value.sym, "forward"))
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

    /// How the events are split.
    #[clap(long, value_enum, default_value = "none")]
    pub split: WutSplit,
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

        // The nodes' uses of the events (for their context menus' "Go to use
        // of ..." items; see wut.js's `nodeJumps`), and whether their
        // contexts fill the events' send slots, and recv slots (ex: both,
        // `SelectableProfile#getAvatarURL`, which revokes its last blob URL
        // and makes another).
        struct EventUse {
            event: usize,
            sym: Ustr,
            path: Ustr,
            lno: u32,
            line: String,
            bounds: (u32, u32),
            sends: bool,
            receives: bool,
        }
        let in_graph: HashSet<Ustr> = graph_nodes(&output).into_iter().collect();
        let mut uses: Vec<EventUse> = vec![];
        for (i, event) in events.iter().enumerate() {
            let mut slots: HashMap<Ustr, (bool, bool)> = HashMap::new();
            for slot in event
                .crossref_info
                .meta
                .iter()
                .flat_map(|meta| &meta.binding_slots)
                .filter(|slot| slot.props.owner_lang == BindingOwnerLang::Event)
            {
                let kinds = slots.entry(slot.sym).or_default();
                match slot.props.slot_kind {
                    BindingSlotKind::Send => kinds.0 = true,
                    BindingSlotKind::Recv => kinds.1 = true,
                    _ => {}
                }
            }
            for hits in event.crossref_info.uses.iter().flatten() {
                if skip(&hits.path_kind, &hits.path) {
                    continue;
                }
                for line in &hits.lines {
                    if line.contextsym.is_empty() || !in_graph.contains(&line.contextsym) {
                        continue;
                    }
                    let (sends, receives) =
                        slots.get(&line.contextsym).copied().unwrap_or_default();
                    uses.push(EventUse {
                        event: i,
                        sym: line.contextsym,
                        path: hits.path,
                        lno: line.lineno,
                        line: line.line.clone(),
                        bounds: line.bounds,
                        sends,
                        receives,
                    });
                }
            }
        }

        // (With `--split owner`, a station for each event's owners; see
        // `WutSplit::Owner`.)
        let mut split_json: Option<Vec<Value>> = None;
        if self.args.split == WutSplit::Owner {
            let mut class_owners: HashMap<Ustr, (String, String)> = HashMap::new();
            for use_ in &uses {
                if !class_owners.contains_key(&use_.sym) {
                    class_owners.insert(use_.sym, owner_of(server, use_.sym, use_.path).await?);
                }
            }
            // (A file's classes are its owners if they make and revoke (send
            // and receive) the event, ex: contentSearchHandoffUI.mjs's two
            // controllers; see below for those which don't.)
            let mut paired: HashMap<(usize, Ustr, String), (bool, bool)> = HashMap::new();
            for use_ in &uses {
                let flags = paired
                    .entry((use_.event, use_.path, class_owners[&use_.sym].0.clone()))
                    .or_default();
                flags.0 |= use_.sends;
                flags.1 |= use_.receives;
            }
            let mut classes_of: HashMap<(usize, Ustr), usize> = HashMap::new();
            let mut unpaired: HashSet<(usize, Ustr, String)> = HashSet::new();
            for ((event, path, class), (sends, receives)) in &paired {
                *classes_of.entry((*event, *path)).or_default() += 1;
                if !(*sends && *receives) {
                    unpaired.insert((*event, *path, class.clone()));
                }
            }
            // (A file's classes which don't pair up are the file, with those
            // of its functions in no class, ex: ConfigSearchEngine.sys.mjs's
            // IconHandler and ConfigSearchEngine; but those which do stay
            // owners of their own, ex: blob/thumbnail.sys.mjs's Thumbnail, a
            // class of a file whose function makes a blob URL it doesn't
            // revoke.)
            let mut owners: HashMap<(usize, Ustr), (String, String)> = HashMap::new();
            for use_ in &uses {
                owners.entry((use_.event, use_.sym)).or_insert_with(|| {
                    let class = &class_owners[&use_.sym];
                    if classes_of[&(use_.event, use_.path)] > 1
                        && unpaired.contains(&(use_.event, use_.path, class.0.clone()))
                    {
                        let file = use_.path.rsplit('/').next().unwrap_or(&use_.path);
                        (use_.path.to_string(), file.to_string())
                    } else {
                        class.clone()
                    }
                });
            }
            // (Each split: its event, owner's key and name, file, and its
            // senders and receivers.)
            let mut splits: Vec<(usize, String, String, Ustr, BTreeSet<Ustr>, BTreeSet<Ustr>)> =
                vec![];
            let mut split_of: HashMap<(usize, String), usize> = HashMap::new();
            for use_ in &uses {
                let (key, name) = owners[&(use_.event, use_.sym)].clone();
                let j = *split_of
                    .entry((use_.event, key.clone()))
                    .or_insert_with(|| {
                        splits.push((
                            use_.event,
                            key,
                            name,
                            use_.path,
                            BTreeSet::new(),
                            BTreeSet::new(),
                        ));
                        splits.len() - 1
                    });
                if use_.sends || !use_.receives {
                    splits[j].4.insert(use_.sym);
                }
                if use_.receives {
                    splits[j].5.insert(use_.sym);
                }
            }
            let split_sym = |j: usize| -> Ustr {
                ustr(&format!("{}~{}", events[splits[j].0].symbol, splits[j].1))
            };
            let event_index: HashMap<Ustr, usize> = events
                .iter()
                .enumerate()
                .map(|(i, event)| (event.symbol, i))
                .collect();
            let jumps_of = |sym: Ustr, event: usize| -> Vec<String> {
                uses.iter()
                    .filter(|use_| use_.sym == sym && use_.event == event)
                    .map(|use_| format!("{}#{}", use_.path, use_.lno))
                    .collect()
            };
            let split_for = |sym: Ustr, event: usize| -> Option<usize> {
                let (key, _) = owners.get(&(event, sym))?;
                split_of.get(&(event, key.clone())).copied()
            };
            for edge in output.graphs[0]["edges"]
                .as_array_mut()
                .into_iter()
                .flatten()
            {
                let from = ustr(edge["from"].as_str().unwrap_or_default());
                let to = ustr(edge["to"].as_str().unwrap_or_default());
                if let Some(&i) = event_index.get(&to)
                    && let Some(j) = split_for(from, i)
                {
                    edge["to"] = json!(split_sym(j));
                    edge["jumps"] = json!(jumps_of(from, i));
                } else if let Some(&i) = event_index.get(&from)
                    && let Some(j) = split_for(to, i)
                {
                    edge["from"] = json!(split_sym(j));
                    edge["jumps"] = json!(jumps_of(to, i));
                }
            }
            let mut nodes: Vec<Value> = output.graphs[0]["nodes"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|node| {
                    !node
                        .as_str()
                        .is_some_and(|sym| event_index.contains_key(&ustr(sym)))
                })
                .collect();
            let mut json_splits = vec![];
            for (j, (event, key, name, path, senders, receivers)) in splits.iter().enumerate() {
                let sym = split_sym(j);
                nodes.push(json!(sym));
                let first = uses
                    .iter()
                    .find(|use_| use_.event == *event && owners[&(use_.event, use_.sym)].0 == *key)
                    .map(|use_| format!("{}#{}", use_.path, use_.lno));
                let pretty = events[*event].get_pretty();
                if let Ok(jumpref) = serde_json::from_value(json!({
                    "sym": sym,
                    "pretty": format!("{} · {}", pretty, name),
                    "jumps": { "def": first },
                })) {
                    output.symbols.insert(sym, jumpref);
                }
                json_splits.push(json!({
                    "sym": sym,
                    "pretty": pretty,
                    "parent": events[*event].symbol,
                    "owner": name,
                    "path": path,
                    "files": [path],
                    "senders": senders.len(),
                    "receivers": receivers.len(),
                }));
            }
            output.graphs[0]["nodes"] = json!(nodes);
            split_json = Some(json_splits);
        }
        // (And where each use's value is, for following it in its code (see
        // `value_place`): from the files' analyses' source records.)
        let mut file_values: HashMap<Ustr, Vec<SourceValue>> = HashMap::new();
        for use_ in &uses {
            if file_values.contains_key(&use_.path) {
                continue;
            }
            let mut values = vec![];
            if let Ok(mut records) = server.fetch_raw_analysis(&use_.path).await {
                while let Some(record) = records.next().await {
                    if let Some(value) = SourceValue::of(&record) {
                        values.push(value);
                    }
                }
            }
            file_values.insert(use_.path, values);
        }
        let mut uses_json: BTreeMap<Ustr, Vec<Value>> = BTreeMap::new();
        for use_ in &uses {
            let event_sym = events[use_.event].symbol;
            let follow = value_place(
                &file_values[&use_.path],
                event_sym,
                use_.lno,
                &use_.line,
                use_.bounds,
                use_.receives && !use_.sends,
            )
            .map(|(sym, direction)| json!({ "sym": sym, "direction": direction }));
            uses_json.entry(use_.sym).or_default().push(json!({
                "follow": follow,
                "event": events[use_.event].get_pretty(),
                "slot": match (use_.sends, use_.receives) {
                    (true, true) => "both",
                    (false, true) => "recv",
                    (true, false) => "send",
                    (false, false) => "use",
                },
                "path": use_.path,
                "lno": use_.lno,
                "line": use_.line,
                "bounds": [use_.bounds.0, use_.bounds.1],
            }));
        }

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
        let events_json: Vec<Value> = match split_json {
            Some(splits) => splits,
            None => events
                .iter()
                .map(|event| {
                    json!({
                        "sym": event.symbol,
                        "pretty": event.get_pretty(),
                        "files": sender_files(&event.crossref_info, &skip),
                    })
                })
                .collect(),
        };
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
                "name": "wut-split", "label": "Stations",
                "value": match self.args.split {
                    WutSplit::None => "none",
                    WutSplit::Owner => "owner",
                },
                "default": "none",
                "choices": [
                    { "value": "none", "label": "one for each event" },
                    { "value": "owner", "label": "one for each owner (class or file)" },
                ],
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
        // (Which events each node is on the way to, or from: a sender's, those
        // its calls through senders lead to; a receiver's, those whose calls
        // through receivers lead to it; for the diagram's "Events" facet, see
        // facets.rs's `graph_facets`, as wut.js's `computeCarries`.)
        let event_syms: Vec<Ustr> = events_json
            .iter()
            .filter_map(|event| event["sym"].as_str().map(ustr))
            .collect();
        let carries = carried_events(
            &output.graphs[0]["edges"],
            &event_syms,
            &sender_nodes.iter().copied().collect(),
            &receiver_nodes.iter().copied().collect(),
        );
        output.graphs[0]["wut"] = json!({
            "carries": carries,
            "events": events_json,
            "files": all_files,
            "senders": sender_nodes,
            "receivers": receiver_nodes,
            "platforms": platforms,
            "subsystems": subsystems,
            "uses": uses_json,
            "split": match self.args.split {
                WutSplit::None => "none",
                WutSplit::Owner => "owner",
            },
            "lanes": match self.args.lanes {
                WutLanes::Platform => "platform",
                WutLanes::Subsystem => "subsystem",
            },
        });
        Ok(PipelineValues::GraphInput(output))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(lno: u32, start: u32, end: u32, sym: &str, value: bool) -> SourceValue {
        SourceValue {
            lno,
            start,
            end,
            sym: ustr(sym),
            value,
        }
    }

    #[test]
    fn test_value_place() {
        let event = ustr("BLOBURL_blob");
        // `    let url = URL.createObjectURL(blob);`: the variable it's
        // assigned to, not the call's object, `URL.`.
        let made = [
            value(3, 8, 11, "url", true),
            value(3, 14, 17, "URL.", true),
            value(3, 18, 33, "BLOBURL_blob", false),
            value(3, 34, 38, "blob", true),
        ];
        assert_eq!(
            value_place(
                &made,
                event,
                3,
                "let url = URL.createObjectURL(blob);",
                (14, 29),
                false
            ),
            Some((ustr("url"), "forward"))
        );
        // `    URL.revokeObjectURL(this.url);`: the revoked argument.
        let revoked = [
            value(4, 4, 7, "URL.", true),
            value(4, 8, 23, "BLOBURL_blob", false),
            value(4, 29, 32, "this.url", true),
        ];
        assert_eq!(
            value_place(
                &revoked,
                event,
                4,
                "URL.revokeObjectURL(this.url);",
                (4, 19),
                true
            ),
            Some((ustr("this.url"), "backward"))
        );
        // `    return URL.createObjectURL(blob);`, `if (a == URL.createObjectURL(b))`:
        // no assignment.
        let returned = [
            value(5, 11, 14, "URL.", true),
            value(5, 15, 30, "BLOBURL_blob", false),
        ];
        assert_eq!(
            value_place(
                &returned,
                event,
                5,
                "return URL.createObjectURL(blob);",
                (11, 26),
                false
            ),
            None
        );
        let compared = [
            value(6, 8, 9, "a", true),
            value(6, 13, 16, "URL.", true),
            value(6, 17, 32, "BLOBURL_blob", false),
        ];
        assert_eq!(
            value_place(
                &compared,
                event,
                6,
                "if (a == URL.createObjectURL(b))",
                (13, 28),
                false
            ),
            None
        );
    }

    #[test]
    fn test_carried_events() {
        // A sender's caller and a receiver's callee carry the event; a sender
        // of another event, and a callee of a node that isn't a receiver,
        // don't.
        let edges = json!([
            { "from": "caller", "to": "sender" },
            { "from": "sender", "to": "E" },
            { "from": "other", "to": "F" },
            { "from": "E", "to": "receiver" },
            { "from": "receiver", "to": "callee" },
            { "from": "unrelated", "to": "callee2" },
        ]);
        let senders: HashSet<Ustr> = ["caller", "sender", "other"].map(ustr).into();
        let receivers: HashSet<Ustr> = ["receiver", "callee", "callee2"].map(ustr).into();
        let carries = carried_events(&edges, &[ustr("E"), ustr("F")], &senders, &receivers);
        let of = |sym: &str| -> Vec<usize> {
            carries
                .get(&ustr(sym))
                .map(|events| events.iter().copied().collect())
                .unwrap_or_default()
        };
        assert_eq!(of("caller"), [0]);
        assert_eq!(of("sender"), [0]);
        assert_eq!(of("receiver"), [0]);
        assert_eq!(of("callee"), [0]);
        assert_eq!(of("other"), [1]);
        assert!(of("callee2").is_empty());
        assert_eq!(of("E"), [0]);
    }
}
