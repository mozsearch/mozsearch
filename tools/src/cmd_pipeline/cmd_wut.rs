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
        local_symbols::parameter_symbol,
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
/// property's, by its syntax, or a C++ local's or parameter's, whose syntax
/// is empty, by its pretty name, "variable data"), or of an event's use: its
/// line, columns, symbol (the first of its symbols) and name (its pretty
/// name's last part, ex: "mLinkUp", of "field nsNetworkLinkService::mLinkUp").
struct SourceValue {
    lno: u32,
    start: u32,
    end: u32,
    sym: Ustr,
    value: bool,
    name: String,
}

impl SourceValue {
    fn of(record: &Value) -> Option<Self> {
        record.get("source")?;
        let (lno, cols) = record["loc"].as_str()?.split_once(':')?;
        let (start, end) = cols.split_once('-')?;
        let sym = record["sym"].as_str()?.split(',').next()?;
        let syntax = record["syntax"].as_str().unwrap_or_default();
        let pretty = record["pretty"].as_str().unwrap_or_default();
        let value = syntax.split(',').any(|kind| {
            matches!(
                kind,
                "field" | "var" | "variable" | "local" | "arg" | "prop" | "param"
            )
        }) || (syntax.is_empty() && pretty.starts_with("variable "));
        let name = pretty.split_once(' ').map_or(pretty, |(_, name)| name);
        let name = name.rsplit("::").next().unwrap_or(name);
        Some(SourceValue {
            lno: lno.parse().ok()?,
            start: start.parse().ok()?,
            end: end.parse().ok()?,
            sym: ustr(sym),
            value,
            name: name.rsplit('.').next().unwrap_or(name).to_string(),
        })
    }
}

/// A use of an event in a file's analysis: its line, symbol, the binding slot its context fills (its stage, for a blob URL:
/// "send", its creation, "use", or "recv", its revocation), and its source
/// record's pretty name (what it does, and the event's, ex: "img.src = blob
/// URL"; see `use_how`).
struct RecordedUse {
    lno: u32,
    sym: Ustr,
    slot: Option<String>,
    source_pretty: Option<String>,
}

/// What a use does, its source record's pretty name without its event's
/// (ex: "img.src =", of "img.src = blob URL", or "img's load listener
/// revokes"; see blob_urls_js.toml), if it says.
fn use_how(source_pretty: &str, pretty: &str) -> Option<String> {
    let how = source_pretty.strip_suffix(pretty)?.trim();
    (!how.is_empty()).then(|| how.to_string())
}

/// The recorded uses of the events `syms` in a file's analysis records, in
/// order.
fn recorded_uses(records: &[Value], syms: &HashSet<Ustr>) -> Vec<RecordedUse> {
    let mut by_loc: BTreeMap<(u32, u32, Ustr), RecordedUse> = BTreeMap::new();
    for record in records {
        let Some(sym) = record["sym"].as_str().map(ustr) else {
            continue;
        };
        if !syms.contains(&sym) {
            continue;
        }
        let Some((lno, start)) = record["loc"].as_str().and_then(|loc| {
            let (lno, cols) = loc.split_once(':')?;
            let start = cols.split_once('-').map_or(cols, |(start, _)| start);
            Some((lno.parse().ok()?, start.parse().ok()?))
        }) else {
            continue;
        };
        let use_ = by_loc.entry((lno, start, sym)).or_insert(RecordedUse {
            lno,
            sym,
            slot: None,
            source_pretty: None,
        });
        if !record["target"].is_null() {
            use_.slot = record["slot"].as_str().map(str::to_string);
        } else if !record["source"].is_null() {
            use_.source_pretty = record["pretty"].as_str().map(str::to_string);
        }
    }
    by_loc.into_values().collect()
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

/// Where an observer notification's payload is, to follow in its code (see
/// wut.js's trace links), as its values' symbols, directions and names:
/// - a sender's (a notifying call's) arguments after the topic (its data),
///   on the line, to the call's closing parenthesis, or on the next line if
///   it's still open (ex: `NotifyObservers(NS_NETWORK_LINK_TOPIC, event)`'s
///   `event`, `mLinkUp ? NS_NETWORK_LINK_DATA_UP : ...`'s `mLinkUp`), and
///   the argument before it (its subject, ex: `notifyObservers(window,
///   "topic")`'s `window`), backward, where they come from;
/// - a receiver's (an observing function's, `func`'s) data and subject
///   parameters, which are those after and before its topic's (the topic
///   test's, ex: `!strcmp(aTopic, NS_NETWORK_LINK_TOPIC)`'s `aTopic`), or,
///   in a JS `switch`'s `case`, the third and first, as `observe(subject,
///   topic, data)`'s, forward from the line, where they go, if the topic's
///   branch uses them (after the line, before the next topic's test, ex:
///   not DoHController's `data`, which only its pref topic's `case` uses):
///   C++'s parameters by their symbols (see
///   `parameter_symbol`), scip's (JS's in TypeScript's analysis) by theirs,
///   `<function>(<name>)`.
/// Not a constant's (ex: `NS_NETWORK_LINK_DATA_CHANGED`), which its line
/// shows, nor JS's without TypeScript's analysis (ex: js-analyze's locals),
/// which dataflow doesn't follow.
fn observer_follows(
    values: &[SourceValue],
    event: Ustr,
    func: Ustr,
    lno: u32,
    line: &str,
    bounds: (u32, u32),
    received: bool,
) -> Vec<(Ustr, &'static str, String)> {
    let on_line: Vec<&SourceValue> = values.iter().filter(|value| value.lno == lno).collect();
    let Some(use_) = on_line.iter().find(|value| value.sym == event) else {
        return vec![];
    };
    let Some(indent) = use_.start.checked_sub(bounds.0) else {
        return vec![];
    };
    let text = |from: u32, to: u32| {
        line.get(from.saturating_sub(indent) as usize..to.saturating_sub(indent) as usize)
            .unwrap_or_default()
    };
    if received {
        let params: Vec<Ustr> = if func.starts_with("S_") {
            // (scip's, in the order they're defined.)
            let mut params: Vec<&SourceValue> = values
                .iter()
                .filter(|value| {
                    value.sym.strip_prefix(func.as_str()).is_some_and(|rest| {
                        rest.starts_with('(') && rest.ends_with(')') && !rest.contains("().")
                    })
                })
                .collect();
            params.sort_by_key(|value| (value.lno, value.start));
            let mut seen = HashSet::new();
            params
                .into_iter()
                .filter(|value| seen.insert(value.sym))
                .map(|value| value.sym)
                .collect()
        } else {
            (0..8).map(|i| ustr(&parameter_symbol(&func, i))).collect()
        };
        let topic = params
            .iter()
            .position(|param| {
                on_line
                    .iter()
                    .any(|value| value.sym == *param && value.end <= use_.start)
            })
            .or_else(|| (line.trim_start().starts_with("case ") && params.len() >= 3).then_some(1));
        let Some(topic) = topic else {
            return vec![];
        };
        // (Its branch: to the next topic's test, an `else if`'s or a
        // `case`'s, but the next line's, as a condition's second line, or
        // a `case` falling through to the next.)
        let branch_end = values
            .iter()
            .filter(|value| value.sym.starts_with("OBSTOPIC_") && value.lno >= lno + 2)
            .map(|value| value.lno)
            .min()
            .unwrap_or(u32::MAX);
        return [topic + 1, topic.wrapping_sub(1)]
            .into_iter()
            .filter_map(|i| params.get(i))
            .filter_map(|param| {
                values
                    .iter()
                    .find(|value| {
                        value.sym == *param
                            && value.lno < branch_end
                            && (value.lno > lno || (value.lno == lno && value.start >= use_.end))
                    })
                    .map(|value| (*param, "forward", value.name.clone()))
            })
            .collect();
    }
    // (The call's arguments after the topic, to its closing parenthesis.)
    let after = line
        .get(use_.end.saturating_sub(indent) as usize..)
        .unwrap_or_default();
    let mut depth = 1;
    let mut close = None;
    for (i, c) in after.char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(use_.end + i as u32);
                    break;
                }
            }
            _ => {}
        }
    }
    let mut args: Vec<&SourceValue> = values
        .iter()
        .filter(|value| value.value && value.sym != event)
        .filter(|value| match close {
            Some(close) => value.lno == lno && value.start >= use_.end && value.end <= close,
            None => (value.lno == lno && value.start >= use_.end) || value.lno == lno + 1,
        })
        .collect();
    args.sort_by_key(|value| (value.lno, value.start));
    // (Its subject: the value before it with only a comma between.)
    let subject = on_line
        .iter()
        .filter(|value| value.value && value.end <= use_.start)
        .max_by_key(|value| value.end)
        .filter(|value| {
            let between = text(value.end, use_.start);
            between.contains(',') && between.chars().all(|c| c == ',' || c.is_whitespace())
        });
    let mut seen = HashSet::new();
    args.into_iter()
        .chain(subject.copied())
        .filter(|value| seen.insert(value.sym))
        .map(|value| (value.sym, "backward", value.name.clone()))
        .collect()
}

/// A UI element's (`UI_<id>`'s; see ui_markup.toml) tag, label, container and
/// definition, from its crossref data: its definition's line's tag (ex:
/// "menuitem", of `<menuitem id="context-take-screenshot"`; "ui element", for
/// a JS object's), the first of its Fluent messages' (its callees') texts
/// (its `.label`'s, value's, `.title`'s, ...; ex: "Take Screenshot"), and the
/// element it's in (its definition's context's id).
async fn ui_element(
    server: &(dyn AbstractServer + Send + Sync),
    info: &CrossrefData,
) -> Result<Value> {
    let def = info
        .definitions
        .iter()
        .flatten()
        .find_map(|hits| hits.lines.first().map(|line| (hits.path, line)));
    let tag = def
        .and_then(|(_, line)| {
            let at = line.line.find('<')?;
            let name: String = line.line[at + 1..]
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '-' || *c == ':')
                .collect();
            let name = name.strip_prefix("html:").unwrap_or(&name).to_string();
            (!name.is_empty()).then_some(name)
        })
        .unwrap_or_else(|| "ui element".to_string());
    let container = def
        .and_then(|(_, line)| line.contextsym.strip_prefix("UI_"))
        .map(str::to_string);
    let mut label: Option<String> = None;
    'messages: for callee in info.callees.iter().flatten() {
        let Some(message) = callee.sym.strip_prefix("FTL_") else {
            continue;
        };
        for suffix in [
            ".label",
            "",
            ".title",
            ".tooltiptext",
            ".value",
            ".aria-label",
        ] {
            let Some(text) = server
                .crossref_lookup(&format!("FTL_{}{}", message, suffix))
                .await?
                .and_then(|ftl| {
                    let line = ftl
                        .definitions?
                        .into_iter()
                        .next()?
                        .lines
                        .into_iter()
                        .next()?;
                    let (_, text) = line.line.split_once('=')?;
                    let text = text.trim();
                    (!text.is_empty()).then(|| text.to_string())
                })
            else {
                continue;
            };
            label = Some(text);
            break 'messages;
        }
        if label.is_none() {
            label = Some(message.to_string());
        }
    }
    Ok(json!({
        "tag": tag,
        "label": label,
        "container": container,
        "def": def.map(|(path, line)| format!("{}#{}", path, line.lineno)),
    }))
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
            // (Senders' callers by their names too, up to the UI elements
            // whose handlers call them; see `Traverse::js_names`.)
            if edge == "uses" {
                args.push("--js-names");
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
        // (The events' callees traversal's nodes are their receivers and
        // their users, its use slots' symbols (ex: functions using blob URLs,
        // as images' `src`), but those which are receivers too.)
        let mut use_slots: HashSet<Ustr> = HashSet::new();
        let mut recv_slots: HashSet<Ustr> = HashSet::new();
        for slot in events
            .iter()
            .flat_map(|event| event.crossref_info.meta.iter())
            .flat_map(|meta| &meta.binding_slots)
            .filter(|slot| slot.props.owner_lang == BindingOwnerLang::Event)
        {
            match slot.props.slot_kind {
                BindingSlotKind::Use => use_slots.insert(slot.sym),
                BindingSlotKind::Recv => recv_slots.insert(slot.sym),
                _ => false,
            };
        }
        let (user_nodes, receiver_nodes): (Vec<Ustr>, Vec<Ustr>) = graph_nodes(&receivers)
            .into_iter()
            .filter(|sym| !event_syms.contains(sym))
            .partition(|sym| use_slots.contains(sym) && !recv_slots.contains(sym));
        merge_graph_inputs(&mut output, receivers);

        // The files' analyses: their source records of values (see
        // `value_place`), and their records of the events' uses (see
        // `RecordedUse`).
        let in_graph: HashSet<Ustr> = graph_nodes(&output).into_iter().collect();
        let mut file_values: HashMap<Ustr, Vec<SourceValue>> = HashMap::new();
        let mut file_uses: HashMap<Ustr, Vec<RecordedUse>> = HashMap::new();
        for hits in events
            .iter()
            .flat_map(|event| event.crossref_info.uses.iter().flatten())
        {
            if skip(&hits.path_kind, &hits.path)
                || file_values.contains_key(&hits.path)
                || !hits
                    .lines
                    .iter()
                    .any(|line| in_graph.contains(&line.contextsym))
            {
                continue;
            }
            let mut records = vec![];
            if let Ok(mut stream) = server.fetch_raw_analysis(&hits.path).await {
                while let Some(record) = stream.next().await {
                    records.push(record);
                }
            }
            file_values.insert(
                hits.path,
                records.iter().filter_map(SourceValue::of).collect(),
            );
            file_uses.insert(hits.path, recorded_uses(&records, &event_syms));
        }

        // The nodes' uses of the events (for their context menus' "Go to use
        // of ..." items; see wut.js's `nodeJumps`), and whether their
        // contexts fill the events' send slots, recv slots, and use slots
        // (ex: both of the first, `SelectableProfile#getAvatarURL`, which
        // revokes its last blob URL and makes another), and each use's own
        // slot and what it does, by its records (see `RecordedUse`).
        struct EventUse {
            event: usize,
            sym: Ustr,
            path: Ustr,
            lno: u32,
            line: String,
            bounds: (u32, u32),
            sends: bool,
            receives: bool,
            slot: Option<String>,
            how: Option<String>,
        }
        impl EventUse {
            /// Its stage: its own slot, or else its context's.
            fn stage(&self) -> &str {
                match (&self.slot, self.sends, self.receives) {
                    (Some(slot), _, _) => slot,
                    (None, true, true) => "both",
                    (None, true, false) => "send",
                    (None, false, true) => "recv",
                    (None, false, false) => "use",
                }
            }
        }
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
            let pretty = event.get_pretty();
            for hits in event.crossref_info.uses.iter().flatten() {
                if skip(&hits.path_kind, &hits.path) {
                    continue;
                }
                // (A line's uses are its records' in order, ex: `img.src =
                // URL.createObjectURL(blob)`'s use and creation.)
                let mut on_line: Vec<&_> = hits.lines.iter().collect();
                on_line.sort_by_key(|line| (line.lineno, line.bounds.0));
                let mut index = 0;
                for (k, line) in on_line.iter().enumerate() {
                    index = match k > 0 && on_line[k - 1].lineno == line.lineno {
                        true => index + 1,
                        false => 0,
                    };
                    if line.contextsym.is_empty() || !in_graph.contains(&line.contextsym) {
                        continue;
                    }
                    let recorded = file_uses.get(&hits.path).and_then(|recorded| {
                        recorded
                            .iter()
                            .filter(|use_| use_.lno == line.lineno && use_.sym == event.symbol)
                            .nth(index)
                    });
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
                        slot: recorded.and_then(|use_| use_.slot.clone()),
                        how: recorded
                            .and_then(|use_| use_.source_pretty.as_deref())
                            .and_then(|source_pretty| use_how(source_pretty, &pretty)),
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
            // senders, receivers and users.)
            struct Split {
                event: usize,
                key: String,
                name: String,
                path: Ustr,
                senders: BTreeSet<Ustr>,
                receivers: BTreeSet<Ustr>,
                users: BTreeSet<Ustr>,
            }
            let mut splits: Vec<Split> = vec![];
            let mut split_of: HashMap<(usize, String), usize> = HashMap::new();
            for use_ in &uses {
                let (key, name) = owners[&(use_.event, use_.sym)].clone();
                let j = *split_of
                    .entry((use_.event, key.clone()))
                    .or_insert_with(|| {
                        splits.push(Split {
                            event: use_.event,
                            key,
                            name,
                            path: use_.path,
                            senders: BTreeSet::new(),
                            receivers: BTreeSet::new(),
                            users: BTreeSet::new(),
                        });
                        splits.len() - 1
                    });
                match use_.stage() {
                    "both" => {
                        splits[j].senders.insert(use_.sym);
                        splits[j].receivers.insert(use_.sym);
                    }
                    "recv" => {
                        splits[j].receivers.insert(use_.sym);
                    }
                    "use" => {
                        splits[j].users.insert(use_.sym);
                    }
                    _ => {
                        splits[j].senders.insert(use_.sym);
                    }
                }
            }
            let split_sym = |j: usize| -> Ustr {
                ustr(&format!(
                    "{}~{}",
                    events[splits[j].event].symbol, splits[j].key
                ))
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
            // (How many of a split's receives are in event listeners, by
            // their events, ex: `{"load": 1}`, for an image revoking its blob
            // URL once it's loaded; see blob_urls_js.toml.)
            let revoked_on = |event: usize, key: &str| -> BTreeMap<String, usize> {
                let mut on: BTreeMap<String, usize> = BTreeMap::new();
                for use_ in &uses {
                    if use_.event != event
                        || owners
                            .get(&(use_.event, use_.sym))
                            .map(|owner| owner.0.as_str())
                            != Some(key)
                        || use_.stage() != "recv"
                    {
                        continue;
                    }
                    if let Some(listener) = use_
                        .how
                        .as_deref()
                        .and_then(|how| how.strip_suffix(" listener revokes"))
                        .and_then(|rest| rest.rsplit(' ').next())
                    {
                        *on.entry(listener.to_string()).or_default() += 1;
                    }
                }
                on
            };
            // (Owners' names which several splits have, ex: pdf.js's
            // viewer.mjs's and viewer-geckoview.mjs's `BaseDownloadManager`s,
            // whose stations' pretty names get their files' names, since
            // graph.js makes one block of the symbols of a pretty name.)
            let mut name_counts: HashMap<(usize, &str), usize> = HashMap::new();
            for split in &splits {
                *name_counts
                    .entry((split.event, split.name.as_str()))
                    .or_default() += 1;
            }
            for (j, split) in splits.iter().enumerate() {
                let Split {
                    event,
                    key,
                    name,
                    path,
                    senders,
                    receivers,
                    users,
                } = split;
                let station_name = match name_counts[&(*event, name.as_str())] {
                    1 => name.clone(),
                    _ => format!("{} ({})", name, path.rsplit('/').next().unwrap_or(path)),
                };
                let sym = split_sym(j);
                nodes.push(json!(sym));
                let first = uses
                    .iter()
                    .find(|use_| use_.event == *event && owners[&(use_.event, use_.sym)].0 == *key)
                    .map(|use_| format!("{}#{}", use_.path, use_.lno));
                let pretty = events[*event].get_pretty();
                if let Ok(jumpref) = serde_json::from_value(json!({
                    "sym": sym,
                    "pretty": format!("{} · {}", pretty, station_name),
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
                    "users": users.len(),
                    "revoked_on": revoked_on(*event, key),
                }));
            }
            output.graphs[0]["nodes"] = json!(nodes);
            split_json = Some(json_splits);
        }
        // (And where each use's values are, for following them in its code:
        // an observer notification's payload, see `observer_follows`, or a
        // made value, see `value_place`.)
        let mut uses_json: BTreeMap<Ustr, Vec<Value>> = BTreeMap::new();
        for use_ in &uses {
            let event_sym = events[use_.event].symbol;
            // (A used value's comes from what's used, ex: `img.src = url`'s
            // `url`, as a revoked one's.)
            let received = matches!(use_.stage(), "recv" | "use");
            let follows: Vec<Value> = match file_values.get(&use_.path) {
                None => vec![],
                Some(values) if event_kind(&event_sym) == "OBSTOPIC" => observer_follows(
                    values,
                    event_sym,
                    use_.sym,
                    use_.lno,
                    &use_.line,
                    use_.bounds,
                    received,
                )
                .into_iter()
                .map(|(sym, direction, name)| {
                    json!({ "sym": sym, "direction": direction, "name": name })
                })
                .collect(),
                Some(values) => value_place(
                    values,
                    event_sym,
                    use_.lno,
                    &use_.line,
                    use_.bounds,
                    received,
                )
                .into_iter()
                .map(|(sym, direction)| json!({ "sym": sym, "direction": direction }))
                .collect(),
            };
            uses_json.entry(use_.sym).or_default().push(json!({
                "follows": follows,
                "event": events[use_.event].get_pretty(),
                "slot": use_.stage(),
                "how": use_.how,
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
        // The UI elements' (see ui_markup.toml): their tags (or "ui element",
        // for JS's), labels (their Fluent messages', ex: "Take Screenshot",
        // `main-context-menu-take-screenshot`'s `.label`), and the elements
        // they're in (ex: "contentAreaContextMenu").
        let mut ui_json: BTreeMap<Ustr, Value> = BTreeMap::new();
        for sym in graph_nodes(&output) {
            if !sym.starts_with("UI_") {
                continue;
            }
            let Some(info) = server.crossref_lookup(&sym).await? else {
                continue;
            };
            ui_json.insert(sym, ui_element(server, &info).await?);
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
            &receiver_nodes.iter().chain(&user_nodes).copied().collect(),
        );
        output.graphs[0]["wut"] = json!({
            "carries": carries,
            "events": events_json,
            "files": all_files,
            "senders": sender_nodes,
            "receivers": receiver_nodes,
            "users": user_nodes,
            "platforms": platforms,
            "subsystems": subsystems,
            "uses": uses_json,
            "ui": ui_json,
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
        named(lno, start, end, sym, value, sym)
    }

    fn named(lno: u32, start: u32, end: u32, sym: &str, value: bool, name: &str) -> SourceValue {
        SourceValue {
            lno,
            start,
            end,
            sym: ustr(sym),
            value,
            name: name.to_string(),
        }
    }

    #[test]
    fn test_source_value_names() {
        // C++'s locals and parameters (whose syntax is empty) are values, by
        // their pretty names; fields and scip's arguments are by their
        // syntax; their names are their pretty names' last parts.
        let of = |record: Value| {
            let value = SourceValue::of(&record).unwrap();
            (value.value, value.name)
        };
        assert_eq!(
            of(json!({"loc": "01481:37-41", "source": 1, "syntax": "",
                      "pretty": "variable data", "sym": "V_2dfd14c6f8615baf_2"})),
            (true, "data".to_string())
        );
        assert_eq!(
            of(
                json!({"loc": "01039:41-48", "source": 1, "syntax": "field,use",
                      "pretty": "field nsNetworkLinkService::mLinkUp",
                      "sym": "F_<T_nsNetworkLinkService>_mLinkUp"})
            ),
            (true, "mLinkUp".to_string())
        );
        assert_eq!(
            of(
                json!({"loc": "00830:26-30", "source": 1, "syntax": "def,arg", "pretty": "arg data",
                      "sym": "S_js_typescript_a.sys.mjs/DoHController.observe().(data)"})
            ),
            (true, "data".to_string())
        );
        assert_eq!(
            of(
                json!({"loc": "01536:28-49", "source": 1, "syntax": "macro,use",
                      "pretty": "macro NS_NETWORK_LINK_TOPIC", "sym": "M_cabd191effc93b6"})
            ),
            (false, "NS_NETWORK_LINK_TOPIC".to_string())
        );
    }

    #[test]
    fn test_observer_follows() {
        let event = ustr("OBSTOPIC_network@3Alink@2Dstatus@2Dchanged");
        let topic = "OBSTOPIC_network@3Alink@2Dstatus@2Dchanged";
        // nsIOService::Observe's `  } else if (!strcmp(topic,
        // NS_NETWORK_LINK_TOPIC)) {` and `    OnNetworkLinkEvent(
        // NS_ConvertUTF16toUTF8(data).get());`: its data parameter (the one
        // after its topic's), forward; not its subject, which it doesn't use
        // after the line.  (The parameters' symbols are the indexer's, ex:
        // `V_2dfd14c6f8615baf_2`.)
        let observe = ustr("_ZN7mozilla3net11nsIOService7ObserveEP11nsISupportsPKcPKDs");
        assert_eq!(parameter_symbol(&observe, 2), "V_2dfd14c6f8615baf_2");
        let observing = [
            named(1480, 34, 41, "V_2dfd14c6f8615baf_0", true, "subject"),
            named(1480, 55, 60, "V_2dfd14c6f8615baf_1", true, "topic"),
            named(1481, 37, 41, "V_2dfd14c6f8615baf_2", true, "data"),
            named(1536, 21, 26, "V_2dfd14c6f8615baf_1", true, "topic"),
            value(1536, 28, 49, topic, false),
            named(1537, 45, 49, "V_2dfd14c6f8615baf_2", true, "data"),
        ];
        assert_eq!(
            observer_follows(
                &observing,
                event,
                observe,
                1536,
                "} else if (!strcmp(topic, NS_NETWORK_LINK_TOPIC)) {",
                (26, 47),
                true
            ),
            vec![(ustr("V_2dfd14c6f8615baf_2"), "forward", "data".to_string())]
        );
        // `  if (!strcmp(aTopic, NS_NETWORK_LINK_TOPIC) && mSettings) {`, of
        // an observer which doesn't use its data: nothing (not `mSettings`).
        let proxy = ustr("_ZN19NetworkLinkObserver7ObserveEP11nsISupportsPKcPKDs");
        let settings = [
            named(98, 15, 21, &parameter_symbol(&proxy, 1), true, "aTopic"),
            value(98, 23, 44, topic, false),
            named(
                98,
                49,
                58,
                "F_<T_NetworkLinkObserver>_mSettings",
                true,
                "mSettings",
            ),
        ];
        assert_eq!(
            observer_follows(
                &settings,
                event,
                proxy,
                98,
                "if (!strcmp(aTopic, NS_NETWORK_LINK_TOPIC) && mSettings) {",
                (21, 42),
                true
            ),
            vec![]
        );
        // `  NotifyObservers(NS_NETWORK_LINK_TOPIC, mLinkUp ?
        // NS_NETWORK_LINK_DATA_UP` (its call open to the next line): its
        // data's `mLinkUp`, backward.
        let sender = ustr("_ZN20nsNetworkLinkService19UpdateReachabilityEv");
        let link_up = "F_<T_nsNetworkLinkService>_mLinkUp";
        let notifying = [
            value(
                1039,
                2,
                17,
                "_ZN20nsNetworkLinkService15NotifyObserversEPKcS1_",
                false,
            ),
            value(1039, 18, 39, topic, false),
            named(1039, 41, 48, link_up, true, "mLinkUp"),
        ];
        assert_eq!(
            observer_follows(
                &notifying,
                event,
                sender,
                1039,
                "NotifyObservers(NS_NETWORK_LINK_TOPIC, mLinkUp ? NS_NETWORK_LINK_DATA_UP",
                (16, 37),
                false
            ),
            vec![(ustr(link_up), "backward", "mLinkUp".to_string())]
        );
        // `      os->NotifyObservers(nullptr, NS_NETWORK_LINK_TOPIC,` and
        // `                          aStatus->ToString().get());`: the next
        // line's `aStatus`; not `os`, the call's object.
        let status = "V_aaaaaaaaaaaaaaaa_0";
        let android = [
            named(36, 6, 8, "V_bbbbbbbbbbbbbbbb_0", true, "os"),
            value(36, 35, 56, topic, false),
            named(37, 26, 33, status, true, "aStatus"),
        ];
        assert_eq!(
            observer_follows(
                &android,
                event,
                sender,
                36,
                "os->NotifyObservers(nullptr, NS_NETWORK_LINK_TOPIC,",
                (29, 50),
                false
            ),
            vec![(ustr(status), "backward", "aStatus".to_string())]
        );
        // `    NotifyObservers(NS_NETWORK_LINK_TOPIC, NS_NETWORK_LINK_DATA_CHANGED);`
        // and a value on the next line, after the call's closed: nothing.
        let constant = [
            value(311, 20, 41, topic, false),
            value(312, 4, 9, "V_cccccccccccccccc_0", true),
        ];
        assert_eq!(
            observer_follows(
                &constant,
                event,
                sender,
                311,
                "NotifyObservers(NS_NETWORK_LINK_TOPIC, NS_NETWORK_LINK_DATA_CHANGED);",
                (16, 37),
                false
            ),
            vec![]
        );
        // `    Services.obs.notifyObservers(win, "topic");`: its subject.
        let js_sender = ustr("S_js_typescript_a.sys.mjs/f().");
        let with_subject = [
            named(9, 4, 12, "S_js_typescript_Services.", true, "Services"),
            named(
                9,
                33,
                36,
                "S_js_typescript_a.sys.mjs/f().(win)",
                true,
                "win",
            ),
            value(9, 38, 45, topic, false),
        ];
        assert_eq!(
            observer_follows(
                &with_subject,
                event,
                js_sender,
                9,
                "Services.obs.notifyObservers(win, \"topic\");",
                (34, 41),
                false
            ),
            vec![(
                ustr("S_js_typescript_a.sys.mjs/f().(win)"),
                "backward",
                "win".to_string()
            )]
        );
        // DoHController's `  observe(subject, topic, data) {`, `    switch
        // (topic) {` and `      case kLinkStatusChangedTopic:`: its data (the
        // third parameter) if it uses it after the case, else nothing.
        let doh = ustr("S_js_typescript_d.sys.mjs/DoHController.observe().");
        let param = |name: &str| format!("{}({})", doh, name);
        let mut cases = vec![
            named(830, 10, 17, &param("subject"), true, "subject"),
            named(830, 19, 24, &param("topic"), true, "topic"),
            named(830, 26, 30, &param("data"), true, "data"),
            named(831, 12, 17, &param("topic"), true, "topic"),
            value(832, 11, 34, topic, false),
        ];
        let case_line = "case kLinkStatusChangedTopic:";
        assert_eq!(
            observer_follows(&cases, event, doh, 832, case_line, (5, 28), true),
            vec![]
        );
        // (Nor if only another topic's `case` uses it, ex: `      case
        // kPrefChangedTopic:` and `        this.onPrefChanged(data);`.)
        cases.push(value(841, 11, 28, "OBSTOPIC_doh-pref-changed", false));
        cases.push(named(842, 27, 31, &param("data"), true, "data"));
        assert_eq!(
            observer_follows(&cases, event, doh, 832, case_line, (5, 28), true),
            vec![]
        );
        cases.push(named(833, 30, 34, &param("data"), true, "data"));
        assert_eq!(
            observer_follows(&cases, event, doh, 832, case_line, (5, 28), true),
            vec![(ustr(&param("data")), "forward", "data".to_string())]
        );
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

    #[test]
    fn test_recorded_uses() {
        // A line's uses of an event, in order, with their slots (their
        // target records') and what they do (their source records' pretty
        // names, without the event's); but other symbols'.
        let records: Vec<Value> = [
            r#"{"loc":"00003:2-9","source":1,"syntax":"use","pretty":"img.src = blob URL","sym":"BLOBURL_blob"}"#,
            r#"{"loc":"00003:2-9","target":1,"kind":"use","pretty":"blob URL","sym":"BLOBURL_blob","slot":"use"}"#,
            r#"{"loc":"00003:16-31","source":1,"syntax":"use","pretty":"new blob URL","sym":"BLOBURL_blob"}"#,
            r#"{"loc":"00003:16-31","target":1,"kind":"use","pretty":"blob URL","sym":"BLOBURL_blob","slot":"send"}"#,
            r#"{"loc":"00003:2-5","source":1,"syntax":"use,arg","pretty":"arg img","sym":"local_img"}"#,
            r#"{"loc":"00004:40-55","source":1,"syntax":"use","pretty":"img's load listener revokes blob URL","sym":"BLOBURL_blob"}"#,
            r#"{"loc":"00004:40-55","target":1,"kind":"use","pretty":"blob URL","sym":"BLOBURL_blob","slot":"recv"}"#,
        ]
        .iter()
        .map(|record| serde_json::from_str(record).unwrap())
        .collect();
        let syms: HashSet<Ustr> = [ustr("BLOBURL_blob")].into_iter().collect();
        let uses: Vec<(u32, Option<String>, Option<String>)> = recorded_uses(&records, &syms)
            .into_iter()
            .map(|use_| {
                let how = use_
                    .source_pretty
                    .as_deref()
                    .and_then(|pretty| use_how(pretty, "blob URL"));
                (use_.lno, use_.slot, how)
            })
            .collect();
        let some = |s: &str| Some(s.to_string());
        assert_eq!(
            uses,
            [
                (3, some("use"), some("img.src =")),
                (3, some("send"), some("new")),
                (4, some("recv"), some("img's load listener revokes")),
            ]
        );
        assert_eq!(use_how("blob URL", "blob URL"), None);
    }
}
