use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    env,
    sync::Arc,
    time::Duration,
};

use axum::{
    Extension, Json, Router,
    extract::{Path, Query, Request},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use axum_macros::debug_handler;
use liquid::Template;
use serde_json::{Value, json};
use tools::{
    abstract_server::{
        AbstractServer, ServerError, make_all_local_servers, make_remote_servers,
        remote_trees_config, sym_info,
    },
    admission,
    cmd_pipeline::{
        PipelineValues,
        builder::build_pipeline_graph,
        facets::{
            CtxtraFacet, FacetAction, FacetFile, FacetValueView, FacetView, GraphFacetNode,
            LOCK_LABELS, PathKinds, PpFacet, file_facets, graph_facets, last_changed_facet,
        },
        interface::{FlattenedResultsBundle, GraphInput, ResultRelation},
    },
    data_api,
    file_format::config::{self, SearchEndpoint},
    file_format::jumpref::{JumprefData, JumprefTraversals},
    file_format::recency::Recency,
    hyperblame::history_grep::HistoryGrep,
    logging::{LoggedSpan, init_logging},
    memory_budget,
    query::{
        chew_query::{chew_query, terms_table},
        dwim::dwim_target,
        normalize::normalize_input,
    },
    query_limits::{self, Tier},
    templating::builder::build_and_parse_query_results,
};
use tracing::Instrument;
use ustr::{Ustr, UstrMap};

/// The facets of the files of file-centric results (see facet_bar.liquid), as
/// on the `/explore/` pages: their path kinds, subsystems, and directories, as
/// `{"facets": [...], "files": {PATH: {facets, groups, title}}, "lenses":
/// [...]}`.  And the facets of their lines, "Last changed" and
/// "Preprocessor", if they have them, whose values the lines have (see
/// query_results/line_span.liquid), and their files the union of theirs; see
/// `FlattenedLineSpan::facets`.  And the lenses showing more of the results
/// (see navigation_panel.liquid), if any (or null): "changes", the lines'
/// history digests, if they have them, and "overview", the queried methods'
/// override hierarchy and the queried classes' inheritance hierarchy (on at
/// first), if the results have more of them than those, whose data is
/// `overview` (or null; see `ResultsOverview` and query-overview.js).  And a
/// stack's leftovers' "Stack" facet, first: whether their files are ones the
/// stack touched (see `LeftoversNote::stack_files`).
fn results_file_facets(
    server: &(dyn AbstractServer + Send + Sync),
    results: &mut FlattenedResultsBundle,
) -> Value {
    let mut seen = HashSet::new();
    let mut files = vec![];
    for pk_group in &results.path_kind_results {
        let paths = pk_group.file_names.iter().chain(
            pk_group
                .kind_groups
                .iter()
                .flat_map(|kind_group| kind_group.by_file.iter().map(|file| &file.file)),
        );
        for path in paths {
            if !seen.insert(*path) {
                continue;
            }
            let info = server.file_facet_info(path);
            files.push(FacetFile {
                path: path.to_string(),
                kind: pk_group.path_kind,
                known: info.is_some(),
                subsystem: info.and_then(|(_, subsystem)| subsystem),
                platforms: server.path_platforms(path),
            });
        }
    }
    let (mut facets, mut data) = file_facets(
        &files,
        &PathKinds(server.path_kinds()),
        &server.expanded_subsystems(),
    );
    let mut add_file_values = |key: &str, file_values: HashMap<String, Vec<String>>| {
        for (path, values) in file_values {
            if let Some(file_data) = data.get_mut(&path) {
                let mut file_facets: serde_json::Map<String, Value> =
                    serde_json::from_str(&file_data.facets).unwrap_or_default();
                file_facets.insert(key.to_string(), json!(values));
                file_data.facets = Value::Object(file_facets).to_string();
            }
        }
    };

    // The "Stack" facet of a stack's leftovers' files: the files it touched,
    // or not (what a review's renames' prose says of them; see try_review.rs's
    // `leftovers_html`).
    if let Some(note) = results.leftovers.as_ref().filter(|note| note.stack) {
        let (touched, untouched): (Vec<&FacetFile>, Vec<&FacetFile>) = files
            .iter()
            .partition(|file| note.stack_files.contains(&Ustr::from(file.path.as_str())));
        let value = |key: &str, name: &str, title: &str, count: usize| FacetValueView {
            value: key.to_string(),
            name: name.to_string(),
            title: title.to_string(),
            count: count as u32,
            ..Default::default()
        };
        let values = vec![
            value(
                "touched",
                "Files the stack touched",
                "Leftovers in the files which the stack's patches changed",
                touched.len(),
            ),
            value(
                "untouched",
                "Other files",
                "Leftovers in files which the stack's patches didn't change",
                untouched.len(),
            ),
        ]
        .into_iter()
        .filter(|value| value.count > 0)
        .collect();
        facets.insert(0, FacetView::new("stack", "Stack".to_string(), values));
        for (key, files) in [("touched", touched), ("untouched", untouched)] {
            add_file_values(
                "stack",
                files
                    .into_iter()
                    .map(|file| (file.path.clone(), vec![key.to_string()]))
                    .collect(),
            );
        }
    }

    // The "Last changed" facet of the results' lines (and file name matches,
    // which don't have history digests).
    let lines = results.path_kind_results.iter().flat_map(|pk_group| {
        pk_group
            .file_names
            .iter()
            .map(|path| (path.as_str(), results.file_recency.get(path)))
            .chain(pk_group.kind_groups.iter().flat_map(|kind_group| {
                kind_group.by_file.iter().flat_map(|file| {
                    file.line_spans
                        .iter()
                        .map(move |span| (file.file.as_str(), span.recency.as_ref()))
                })
            }))
    });
    let recency = match last_changed_facet(lines) {
        Some((facet, file_values)) => {
            facets.push(facet);
            add_file_values("recency", file_values);
            true
        }
        None => false,
    };

    // The "Preprocessor" facet of the results' lines (not file name matches,
    // which aren't lines).
    let lines = results.path_kind_results.iter().flat_map(|pk_group| {
        pk_group.kind_groups.iter().flat_map(|kind_group| {
            kind_group.by_file.iter().flat_map(|file| {
                file.line_spans
                    .iter()
                    .map(move |span| (file.file.as_str(), span.pp.as_deref()))
            })
        })
    });
    let pp = PpFacet::new(lines).map(|(facet, file_values)| {
        add_file_values("pp", file_values);
        facet
    });

    // The "Placement" facet of the results' lines (see `CtxtraFacet`).
    let lines = results.path_kind_results.iter().flat_map(|pk_group| {
        pk_group.kind_groups.iter().flat_map(|kind_group| {
            kind_group.by_file.iter().flat_map(|file| {
                file.line_spans
                    .iter()
                    .map(move |span| (file.file.as_str(), span.ctxtra.as_slice()))
            })
        })
    });
    let ctxtra = CtxtraFacet::new(lines).map(|(facet, file_values)| {
        add_file_values("ctxtra", file_values);
        facet
    });

    // The "Lock held" facet of the results' lines: the mutexes held where
    // they are (see `AbstractServer::lock_regions`), which their context
    // says too (see `FlattenedLineSpan::inline_context`).
    for pk_group in &mut results.path_kind_results {
        for kind_group in &mut pk_group.kind_groups {
            for file in &mut kind_group.by_file {
                let Some(locks) = server.lock_regions(&file.file) else {
                    continue;
                };
                for span in &mut file.line_spans {
                    span.locks = locks.held_at(span.key_line);
                }
            }
        }
    }
    let lines = results.path_kind_results.iter().flat_map(|pk_group| {
        pk_group.kind_groups.iter().flat_map(|kind_group| {
            kind_group.by_file.iter().flat_map(|file| {
                file.line_spans
                    .iter()
                    .map(move |span| (file.file.as_str(), span.locks.as_slice()))
            })
        })
    });
    let lock = CtxtraFacet::labeled(&LOCK_LABELS, lines).map(|(facet, file_values)| {
        add_file_values("lock", file_values);
        facet
    });

    if recency || pp.is_some() || ctxtra.is_some() || lock.is_some() {
        for pk_group in &mut results.path_kind_results {
            for kind_group in &mut pk_group.kind_groups {
                for file in &mut kind_group.by_file {
                    for span in &mut file.line_spans {
                        let mut line_facets = serde_json::Map::new();
                        if recency {
                            line_facets.insert(
                                "recency".to_string(),
                                json!([Recency::last_changed(span.recency.as_ref())]),
                            );
                        }
                        if let Some(pp) = &pp {
                            line_facets.insert(
                                "pp".to_string(),
                                json!(pp.line_values(&file.file, span.pp.as_deref())),
                            );
                        }
                        if let Some(ctxtra) = &ctxtra {
                            line_facets.insert(
                                "ctxtra".to_string(),
                                json!(ctxtra.line_values(&span.ctxtra)),
                            );
                        }
                        if let Some(lock) = &lock {
                            line_facets
                                .insert("lock".to_string(), json!(lock.line_values(&span.locks)));
                        }
                        span.facets = Some(Value::Object(line_facets).to_string());
                    }
                }
            }
        }
    }
    if let Some(pp) = pp {
        facets.push(pp.view);
    }
    if let Some(ctxtra) = ctxtra {
        facets.push(ctxtra.view);
    }
    if let Some(lock) = lock {
        facets.push(lock.view);
    }
    // The "Relation" facet of the results' groups: how their symbols relate
    // to the queried ones (see `ResultRelation`), if they have several, as
    // checkboxes, some of which the results leave out at first (see
    // `FlattenedResultsBundle::relation_excluded`); first, since it's what a
    // symbol's results are of.  (The groups give their relation to their
    // files and lines; see query_results/kind_group.liquid.)
    let mut relation_files: BTreeMap<ResultRelation, HashSet<Ustr>> = BTreeMap::new();
    for pk_group in &results.path_kind_results {
        for kind_group in &pk_group.kind_groups {
            if let Some(relation) = kind_group.relation {
                relation_files
                    .entry(relation)
                    .or_default()
                    .extend(kind_group.by_file.iter().map(|file| file.file));
            }
        }
    }
    if !relation_files.is_empty() {
        let values = relation_files
            .iter()
            .map(|(relation, files)| FacetValueView {
                value: relation.key().to_string(),
                name: relation.name().to_string(),
                title: relation.title().to_string(),
                count: files.len() as u32,
                ..Default::default()
            })
            .collect();
        let mut view = FacetView::new("relation", "Relation".to_string(), values);
        view.toggles = true;
        view.default_excluded = results
            .relation_excluded
            .iter()
            .map(|relation| relation.key().to_string())
            .collect();
        facets.insert(0, view);
    }
    let mut lenses = vec![];
    if recency {
        lenses.push(json!({
            "key": "changes",
            "name": "changes",
            "title": "Show how much each result's history changed when, newest first (its history digest)",
            "default": false,
        }));
    }
    if results.overview.is_some() {
        lenses.push(json!({
            "key": "overview",
            "name": "overview",
            "title": "Show the hierarchy of the queried methods (what they override, and their overrides) or classes (their superclasses and subclasses), with what the results leave out at first",
            "default": true,
        }));
    }
    let lenses = match lenses.is_empty() {
        true => Value::Null,
        false => Value::Array(lenses),
    };
    let overview = serde_json::to_value(&results.overview).unwrap_or(Value::Null);
    json!({ "facets": facets, "files": data, "lenses": lenses, "overview": overview })
}

/// The facets of a history grep's rows' files (see
/// query_results/history_grep_root.liquid), as `results_file_facets`' are of
/// file-centric results' files: their path kinds (guessed from their paths,
/// for files the indexed revision doesn't have, ex: removed ones; see
/// `AbstractServer::path_facet_info`), subsystems, directories and types, as
/// `{"facets": [...], "files": {PATH: {facets, groups, title}}}`, or null if
/// there are none (ex: the rows are one file's).
fn history_grep_facets(server: &(dyn AbstractServer + Send + Sync), grep: &HistoryGrep) -> Value {
    let mut seen = HashSet::new();
    let files: Vec<FacetFile> = grep
        .rows
        .iter()
        .filter(|row| seen.insert(row.path.as_str()))
        .map(|row| {
            let (kind, known, subsystem) = server.path_facet_info(&row.path);
            FacetFile {
                platforms: server.path_platforms(&row.path),
                path: row.path.clone(),
                kind,
                known,
                subsystem,
            }
        })
        .collect();
    let (facets, data) = file_facets(
        &files,
        &PathKinds(server.path_kinds()),
        &server.expanded_subsystems(),
    );
    if facets.is_empty() {
        return Value::Null;
    }
    json!({ "facets": facets, "files": data })
}

/// The facets of a client-side diagram's nodes (see `graph_facets`), as
/// `{"facets": [...], "nodes": [{sym, pretty, facets}]}`, for
/// query_results/graph_input.liquid.  Beside the subsystems' facet's label,
/// links to the query traversing only the diagram's tree, or without one of
/// its linked trees, if it has their nodes (with the `tree:` and `-tree:`
/// terms; since hiding them leaves the traversal's limits as they were), or
/// if the query has those terms, with all of them (its own nodes can still
/// be linked trees', ex: a spec's symbol, whose definition is).
fn graph_facets_value(
    server: &(dyn AbstractServer + Send + Sync),
    tree: &str,
    preset: &str,
    query: &str,
    rev: Option<&str>,
    graphs: &GraphInput,
) -> Value {
    // (A wut diagram's nodes' platforms, by all of their definitions' files,
    // and the events they're on the way to or from; see cmd_wut.rs.)
    let wut = &graphs.graphs[0]["wut"];
    let wut_events: Vec<(usize, ustr::Ustr, String, String)> = wut["events"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(i, event)| {
            let pretty = event["pretty"].as_str().unwrap_or_default();
            let (name, title) = match event["owner"].as_str() {
                Some(owner) => (
                    format!("{} · {}", pretty, owner),
                    format!(
                        "{} in {}",
                        pretty,
                        event["path"].as_str().unwrap_or_default()
                    ),
                ),
                None => (
                    pretty.to_string(),
                    format!("On the way to or from {}", pretty),
                ),
            };
            (
                i,
                ustr::ustr(event["sym"].as_str().unwrap_or_default()),
                name,
                title,
            )
        })
        .collect();
    let nodes: Vec<GraphFacetNode> = graphs
        .graphs
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|graph| graph["nodes"].as_array().into_iter().flatten())
        .filter_map(|node| node.as_str().or_else(|| node["sym"].as_str()))
        .filter_map(|sym| graphs.symbols.get(&ustr::ustr(sym)))
        .map(|jumpref| GraphFacetNode {
            sym: jumpref.sym,
            pretty: jumpref.pretty,
            tree: jumpref.tree,
            subsystem: jumpref.meta.as_ref().and_then(|meta| meta.subsystem),
            // (Its parent, but a namespace, the parent of a C++ class's or
            // function's record.)
            class: jumpref
                .meta
                .as_ref()
                .and_then(|meta| meta.parent_sym)
                .filter(|parent| !parent.starts_with("NS_")),
            // (Its definition's file, or its declaration's.)
            path: jumpref
                .jumps
                .definition
                .as_ref()
                .or(jumpref.jumps.declaration.as_ref())
                .map(|jump| {
                    jump.rsplit_once('#')
                        .map_or(jump.as_str(), |(path, _)| path)
                        .to_string()
                }),
            platforms: vec![],
            events: wut["carries"][jumpref.sym.as_str()]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|i| wut_events.get(i.as_u64()? as usize).cloned())
                .collect(),
        })
        .map(|mut node| {
            node.platforms = match wut["platforms"].is_object() {
                true => wut["platforms"][node.sym.as_str()]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|p| p.as_str().map(ustr::ustr))
                    .collect(),
                false => node
                    .path
                    .as_deref()
                    .map(|path| server.path_platforms(path))
                    .unwrap_or_default(),
            };
            node
        })
        .collect();
    if nodes.is_empty() {
        return Value::Null;
    }

    lazy_static::lazy_static! {
        static ref TREE_TERMS: regex::Regex =
            regex::Regex::new(r#"(?:^|\s)-?tree:(?:'[^']*'|"[^"]*"|\S+)"#).unwrap();
    }
    let others = TREE_TERMS.replace_all(query, "").trim().to_string();
    let has_terms = others != query.trim();
    let has_linked = nodes.iter().any(|node| node.tree.is_some());
    let mut facets = graph_facets(tree, &nodes, has_linked || has_terms);
    let href = |query: String| {
        format!(
            "/{}/query/{}?q={}{}",
            tree,
            preset,
            urlencoding::encode(&query),
            rev.map_or(String::new(), |rev| format!(
                "&rev={}",
                urlencoding::encode(rev)
            )),
        )
    };
    let mut actions = vec![];
    if has_linked && !has_terms {
        actions.push(FacetAction {
            name: format!("only {}", tree),
            title: format!(
                "Traverse only {}'s symbols, not its linked trees' (with the tree: term)",
                tree
            ),
            href: href(format!("{} tree:{}", others, tree)),
        });
        for linked in &facets.linked_trees {
            actions.push(FacetAction {
                name: format!("without {}", linked),
                title: format!(
                    "Traverse without {}'s symbols (with the -tree: term)",
                    linked
                ),
                href: href(format!("{} -tree:{}", others, linked)),
            });
        }
    }
    if has_terms {
        actions.push(FacetAction {
            name: "all trees".to_string(),
            title: "Traverse the linked trees' symbols too (without the query's tree: terms)"
                .to_string(),
            href: href(others),
        });
    }
    if let Some(facet) = facets
        .facets
        .iter_mut()
        .find(|facet| facet.key == "subsystem")
    {
        facet.actions = actions;
    }
    // (No box of facets without any.)
    if facets.facets.is_empty() {
        return Value::Null;
    }
    json!({ "facets": facets.facets, "nodes": facets.nodes })
}

/// The SYM_INFO (see `format::format_code`) of file-centric results: the
/// jumprefs of the symbols in their excerpts' `data-symbols` and of their
/// contexts' symbols (their "// found in", see
/// `FlattenedResultsBundle::inline_contexts`), and of the extra symbols the
/// context menu uses (ex: an XPIDL method's C++ binding), so that clicking a
/// symbol in them works like in a source listing.  But without the
/// structured information's platform variants and methods (see
/// `sym_info::UNUSED_META`).

async fn results_sym_info(
    server: &(dyn AbstractServer + Send + Sync),
    results: &FlattenedResultsBundle,
) -> String {
    let mut syms: BTreeSet<Ustr> = BTreeSet::new();
    for pk_group in &results.path_kind_results {
        for kind_group in &pk_group.kind_groups {
            for file in &kind_group.by_file {
                for span in &file.line_spans {
                    syms.extend(sym_info::html_symbols(&span.contents));
                    if !span.contextsym.is_empty() {
                        syms.insert(span.contextsym);
                    }
                }
            }
        }
    }

    // (Like `format::format_code`'s.)
    let mut sym_info: BTreeMap<Ustr, Option<JumprefData>> = BTreeMap::new();
    let mut traversed: UstrMap<JumprefTraversals> = UstrMap::default();
    sym_info::add_syms_info(server, syms, &mut sym_info, &mut traversed).await;
    let mut sym_info = serde_json::to_value(&sym_info).unwrap_or_default();
    if let Some(sym_info) = sym_info.as_object_mut() {
        for jumpref in sym_info.values_mut() {
            // (The history digests are in the results already.)
            if let Some(jumpref) = jumpref.as_object_mut() {
                jumpref.remove("recency");
                jumpref.remove("recency_from");
            }
        }
    }
    sym_info::strip_unused_meta(&mut sym_info);
    sym_info.to_string()
}

/// The query language's terms, for query boxes' results as one types (see
/// `chew_query::terms_table`), of any tree's (they're the same).
async fn handle_query_terms(
    local_servers: Extension<Arc<BTreeMap<String, Box<dyn AbstractServer + Send + Sync>>>>,
    Path(tree): Path<String>,
) -> Response {
    if !local_servers.contains_key(&tree) {
        return (StatusCode::NOT_FOUND, format!("No such tree: {}", tree)).into_response();
    }
    Json(terms_table()).into_response()
}

#[debug_handler]
async fn handle_query(
    local_servers: Extension<Arc<BTreeMap<String, Box<dyn AbstractServer + Send + Sync>>>>,
    templates: Extension<Arc<SomeTemplates>>,
    class: Option<Extension<admission::RequestClass>>,
    headers: HeaderMap,
    Path((tree, preset)): Path<(String, String)>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Response, ServerError> {
    let server = match local_servers.get(&tree) {
        Some(s) => s,
        None => {
            return Ok((StatusCode::NOT_FOUND, format!("No such tree: {}", tree)).into_response());
        }
    };

    // (A preset's terms, which the query gets; see query/presets.toml.)
    let preset_def = match preset.as_str() {
        "default" => None,
        name => match tools::query::presets::preset(name) {
            Some(preset_def) => Some(preset_def),
            None => {
                return Ok(
                    (StatusCode::NOT_FOUND, format!("No such preset: {}", preset)).into_response(),
                );
            }
        },
    };

    let maybe_log = params.contains_key("debug");
    let logged_span: Option<LoggedSpan> = if maybe_log {
        Some(LoggedSpan::new_logged_span("query"))
    } else {
        None
    };

    let user_query = match params.get("q") {
        Some(q) => q,
        None => {
            return Ok((StatusCode::BAD_REQUEST, "No 'q' parameter, no results!").into_response());
        }
    };
    // (What runs, with the preset's terms; the page and its links have the
    // person's own query, which the preset's page adds them to.)
    let with_preset;
    let query: &String = match preset_def {
        Some(preset_def) => {
            with_preset = format!("{} {}", user_query, preset_def.terms);
            &with_preset
        }
        None => user_query,
    };

    // A query in a try push's context, `rev` being the head of its stack
    // rebased onto the indexed revision, is of the tree as the push changes
    // it (see `try_delta`); or `push` naming the push, whose head that is on
    // this server (a URL which stays the push's as new indexes rebase it
    // again, ex: a try review's links; see try_review.rs's `slicing_url`).
    let push_head = match params.get("push").filter(|push| !push.is_empty()) {
        Some(push) => match server.try_push(push).await.ok().flatten() {
            Some(imported) => match imported.semantic_head {
                Some(head) => Some(head),
                None => {
                    return Ok((
                        StatusCode::NOT_FOUND,
                        format!("The try push {} has no semantic analysis here", push),
                    )
                        .into_response());
                }
            },
            None => {
                return Ok((
                    StatusCode::NOT_FOUND,
                    format!(
                        "The try push {} isn't imported here (its page, /{}/{}, imports it)",
                        push,
                        tree,
                        tools::try_import::push_url_path(&push)
                    ),
                )
                    .into_response());
            }
        },
        None => None,
    };
    let rev = params
        .get("rev")
        .filter(|rev| !rev.is_empty())
        .or(push_head.as_ref());
    let server: Box<dyn AbstractServer + Send + Sync> = match rev {
        Some(rev) => match server.try_overlay(rev) {
            Some(overlay) => overlay,
            None => {
                return Ok((
                    StatusCode::NOT_FOUND,
                    format!("No semantic analysis of a try push for {}", rev),
                )
                    .into_response());
            }
        },
        None => server.clonify(),
    };
    let try_meta = server.try_delta_meta();

    let accept = headers
        .get("accept")
        .map(|x| x.to_str().unwrap_or("text/html"));
    let make_html = !matches!(accept, Some("application/json"));

    let mut graph = {
        let _log_entered = logged_span
            .as_ref()
            .map(|lspan| lspan.span.clone().entered());

        let pipeline_plan = chew_query(query)?;

        build_pipeline_graph(server.clonify(), pipeline_plan)?
    };
    // (What its commands may cost the server, by who it's from; see
    // `query_limits`.)
    let tier = Tier::of(class.as_deref().copied());
    let expensive = graph.set_limits(&query_limits::limits_for(tier), tier);

    // (Its share of the memory budget, while it runs, by its estimate, which
    // it waits for, whoever it's from; see `memory_budget`.)
    let budget = memory_budget::budget();
    let estimate = graph.estimate();
    let share = budget.acquire(estimate).await;
    let memory_before = memory_budget::cgroup_memory_mib();

    let run_start = std::time::Instant::now();
    let mut run = match &logged_span {
        Some(lspan) => graph.run(true).instrument(lspan.span.clone()).await,
        _ => graph.run(true).await,
    };
    // (A query over its tier's limits, but not over a signed-in person's (the
    // server's most), runs anyway, with those, in the slow lane: one at a
    // time, after waiting for the one running; see `query_limits`.  Only one
    // too expensive for anyone is refused.  (Only the log says it was slowed:
    // not its response, which nginx may cache, and which needn't tell a
    // throttled client.)
    if let Err(ServerError::TooExpensive(refused)) = &run
        && refused.signed_in_allows
    {
        let refused = refused.clone();
        let Ok(Ok(_lane)) = tokio::time::timeout(SLOW_LANE_WAIT, SLOW_LANE.acquire()).await else {
            println!("Turned away {:?} ({:?}) for the slow lane", query, tier);
            return Ok((
                StatusCode::TOO_MANY_REQUESTS,
                [(axum::http::header::RETRY_AFTER, "30")],
                "The server is busy with other expensive queries.",
            )
                .into_response());
        };
        println!("Slowed {:?} ({:?}): {}", query, tier, refused.message());
        let mut graph = build_pipeline_graph(server.clonify(), chew_query(query)?)?;
        graph.set_limits(
            &query_limits::limits_for(Tier::Authenticated),
            Tier::Authenticated,
        );
        run = match &logged_span {
            Some(lspan) => graph.run(true).instrument(lspan.span.clone()).await,
            _ => graph.run(true).await,
        };
    }
    // (An expensive query's time is charged to its client; see
    // `admission::Charge`.)
    let charge = expensive.then(|| {
        admission::Charge(
            run_start.elapsed().as_secs_f64() * admission::EXPENSIVE_TOKENS_PER_SECOND,
        )
    });
    // (A query too expensive for its tier is a 422, with the page saying
    // why, for a person; see `query_limits`.)
    let mut too_expensive = None;
    // (A query which failed, for a person, is its page saying why, ex: a
    // server it needed didn't answer; see `problem_status`.)
    let mut problem: Option<ServerError> = None;
    let mut result = match run {
        Ok(result) => result,
        Err(ServerError::TooExpensive(refused)) => {
            println!("Refused {:?} ({:?}): {}", query, tier, refused.message());
            if !make_html {
                return Ok(ServerError::TooExpensive(refused).into_response());
            }
            too_expensive = Some(refused.to_json());
            PipelineValues::Void
        }
        Err(err) if make_html => {
            println!("Failed {:?}: {}", query, err.message());
            problem = Some(err);
            PipelineValues::Void
        }
        Err(err) => return Err(err),
    };
    if share.mib > 0 {
        println!(
            "Memory budget: {} of {} MiB for {:?} (waited {:.1} s; cgroup {:?} -> {:?} MiB)",
            share.mib,
            budget.mib(),
            query,
            share.waited.as_secs_f64(),
            memory_before,
            memory_budget::cgroup_memory_mib()
        );
    }

    // Where a DWIM rule says what a person searched for may be (see
    // `tools::query::dwim`; ex: a GitHub URL of a file, the tree's file), for
    // the page of their search (with its input; see web-server.rs's `search`
    // route), which goes there if the search finds nothing.  (The rules that
    // go at once, its `search` route has gone by; and lookups, which need the
    // trees' configs, are its.)
    let dwim = params.get("input").and_then(|input| {
        dwim_target(
            &tree,
            input,
            &|path: &str| server.file_facet_info(path).is_some(),
            &|_, _| None,
        )
    });
    if make_html
        && too_expensive.is_none()
        && problem.is_none()
        && let Some(target) = &dwim
        && finds_nothing(&result)
    {
        return Ok((StatusCode::FOUND, [(header::LOCATION, target.url.clone())]).into_response());
    }

    // (Corrections of the typos of a query which found nothing, for a
    // person; see `tools::typos`.)
    let corrections =
        match make_html && too_expensive.is_none() && problem.is_none() && finds_nothing(&result) {
            true => server
                .typo_corrections(user_query)
                .await
                .unwrap_or_default(),
            false => vec![],
        };

    let logs = match logged_span {
        Some(lspan) => lspan.retrieve_serde_json().await,
        _ => Value::Null,
    };

    // There are a bunch of ways to return headers to axum; this is the most
    // legible I found.
    let mut header_map = HeaderMap::new();
    header_map.insert(header::VARY, "Accept".parse().unwrap());
    // (A page saying of problems which may go away isn't cached by nginx,
    // which caches pages; ex: a view whose parts a server didn't answer for.)
    let transient = problem.as_ref().is_some_and(ServerError::is_transient)
        || matches!(&result, PipelineValues::TextFile(file) if file.transient);
    if transient {
        header_map.insert("X-Accel-Expires", "0".parse().unwrap());
    }

    if make_html {
        let sym_info_str = match &result {
            PipelineValues::GraphResultsBundle(grb) => {
                serde_json::to_string(&grb.symbols).unwrap_or_else(|_| "{}".to_string())
            }
            PipelineValues::GraphInput(graphs) => {
                serde_json::to_string(&graphs.symbols).unwrap_or_else(|_| "{}".to_string())
            }
            PipelineValues::SymbolTreeTableList(sttl) => {
                serde_json::to_string(&sttl.unioned_node_sets_as_jumprefs())
                    .unwrap_or_else(|_| "{}".to_string())
            }
            PipelineValues::FlattenedResultsBundle(results) => {
                results_sym_info(server.as_ref(), results).await
            }
            _ => "{}".to_string(),
        };

        // (The facets first, since inlining the contexts clears the lines'
        // conditionals.)
        let file_facets = match &mut result {
            PipelineValues::FlattenedResultsBundle(results) => {
                results_file_facets(server.as_ref(), results)
            }
            _ => Value::Null,
        };
        // (A history grep's rows' files'.)
        let history_facets = match &result {
            PipelineValues::HistoryGrep(grep) => history_grep_facets(server.as_ref(), grep),
            _ => Value::Null,
        };
        let graph_facets = match &result {
            PipelineValues::GraphInput(graphs) => graph_facets_value(
                server.as_ref(),
                &tree,
                &preset,
                user_query,
                rev.map(String::as_str),
                graphs,
            ),
            _ => Value::Null,
        };
        // (A view's own items' facets, ex: a crash report's threads; see
        // `TextFile::facets`.)
        let view_facets = match &result {
            PipelineValues::TextFile(file) => file.facets.clone().unwrap_or(Value::Null),
            _ => Value::Null,
        };
        // (Whether a diagram has badges, which the legend in the navigation
        // panel explains; see search.js's `Diagram.LABELS`.)
        let graph_badges = match &result {
            PipelineValues::GraphResultsBundle(grb) => grb
                .graphs
                .iter()
                .any(|graph| graph.graph.contains(r#"text-decoration="underline""#)),
            _ => false,
        };
        if let PipelineValues::FlattenedResultsBundle(results) = &mut result {
            results.inline_contexts();
            // (A spec tree's files' lines show their rendered blocks, if the
            // index has their excerpts, and go to their rendered views, if
            // they have them; a linked tree's files' by that tree's.)
            let excerpts =
                |file_tree: &str, path: &str, lines: &[u32]| match local_servers.get(file_tree) {
                    Some(server) => server.spec_excerpts(path, lines),
                    None => vec![None; lines.len()],
                };
            results.add_rendered_excerpts(&tree, rev.map(String::as_str), &excerpts);
            let rendered = |file_tree: &str, path: &str| {
                local_servers
                    .get(file_tree)
                    .and_then(|server| server.rendered_line_template(path))
            };
            results.link_line_numbers(&tree, rev.map(String::as_str), &rendered);
            results.add_recency_cells();
        }

        // For simplicity, the template expects "results" variable to always be
        // an array.
        // Use an empty array for the void result, which is used when the
        // query is an empty string.
        let result_value = match result {
            PipelineValues::Void => json!([]),
            _ => serde_json::to_value(result).unwrap(),
        };

        // What the query was before it was normalized (by `/search`; see
        // web-server.rs's `query_url`), and what normalizing changed, if it's
        // reproducible (else the input is only shown).
        let interpretation = match params
            .get("input")
            .filter(|input| input.trim() != user_query)
        {
            Some(input) => {
                let normalization = normalize_input(input);
                let changes = match &normalization.query == user_query {
                    true => normalization.changes,
                    false => vec![],
                };
                json!({ "input": input, "changes": changes })
            }
            None => Value::Null,
        };

        let globals = liquid::object!({
            "results": result_value,
            "query": user_query.clone(),
            "preset_terms": preset_def.map_or("", |preset_def| preset_def.terms.as_str()),
            "preset_description": preset_def.map_or("", |preset_def| preset_def.description.as_str()),
            "interpretation": interpretation,
            "dwim": dwim.map(|target| json!({ "url": target.url, "description": target.description })),
            "preset": preset.clone(),
            "tree": tree.clone(),
            // (The page's tree's, for its own results; see line_span.liquid.)
            "search_tree": tree.clone(),
            "search_url": config::search_url(&tree),
            "query_search": config::search_endpoint(&tree) == SearchEndpoint::Query,
            // The try push whose context the query is in, if any (and the
            // push, if it was named, for searching again by it).
            "search_rev": rev.cloned().unwrap_or_default(),
            "search_push": match push_head {
                Some(_) => params.get("push").cloned().unwrap_or_default(),
                None => String::new(),
            },
            "try_push": try_meta.as_ref().map(|meta| meta.push.clone()).unwrap_or_default(),
            "try_push_path": try_meta
                .as_ref()
                .map(|meta| tools::try_import::push_url_path(&meta.push))
                .unwrap_or_default(),
            "try_base": try_meta.as_ref().map(|meta| meta.base.clone()).unwrap_or_default(),
            "logs": logs,
            "debug": maybe_log,
            // (For the page's JSON data block; see `html_escape::json_for_script`.)
            "SYM_INFO_STR": tools::html_escape::escape_json_for_script(&sym_info_str),
            "file_facets": file_facets,
            "graph_facets": graph_facets,
            "history_facets": history_facets,
            "view_facets": view_facets,
            "graph_badges": graph_badges,
            "too_expensive": too_expensive.clone().unwrap_or(Value::Null),
            "problem": problem.as_ref().map_or(Value::Null, |problem| json!({
                "message": problem.message(),
                "transient": problem.is_transient(),
            })),
            "corrections": corrections,
        });

        let output = templates.query_results.render(&globals)?;
        let status = match (&too_expensive, &problem) {
            (Some(_), _) => StatusCode::UNPROCESSABLE_ENTITY,
            (None, Some(problem)) => problem_status(problem),
            (None, None) => StatusCode::OK,
        };
        let mut response = (status, header_map, Html(output)).into_response();
        if let Some(charge) = charge {
            response.extensions_mut().insert(charge);
        }
        Ok(response)
    } else {
        let mut response = (header_map, Json(result)).into_response();
        if let Some(charge) = charge {
            response.extensions_mut().insert(charge);
        }
        Ok(response)
    }
}

/// The slow lane of queries over their tiers' limits (see `handle_query`):
/// one at a time, each waiting at most `SLOW_LANE_WAIT` for its turn (or
/// it's a 429, to retry).
static SLOW_LANE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
const SLOW_LANE_WAIT: Duration = Duration::from_secs(60);

/// The status of the page of a query which failed (see `handle_query`): a
/// 400 for what it asked for (ex: a bug's comment which isn't there), a 503
/// for what may go away (ex: a server it needed didn't answer), and a 500
/// for the rest.
fn problem_status(problem: &ServerError) -> StatusCode {
    use tools::abstract_server::{ErrorDetails, ErrorLayer};
    match problem {
        ServerError::StickyProblem(ErrorDetails {
            layer: ErrorLayer::BadInput,
            ..
        }) => StatusCode::BAD_REQUEST,
        ServerError::TransientProblem(_) => StatusCode::SERVICE_UNAVAILABLE,
        ServerError::Unsupported => StatusCode::NOT_IMPLEMENTED,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// Whether a query's results are none.
fn finds_nothing(result: &PipelineValues) -> bool {
    match result {
        PipelineValues::Void => true,
        PipelineValues::FlattenedResultsBundle(bundle) => bundle
            .path_kind_results
            .iter()
            .all(|results| results.file_names.is_empty() && results.kind_groups.is_empty()),
        _ => false,
    }
}

struct SomeTemplates {
    query_results: Template,
}

/// Requests from outside wait for their client's tokens, or are turned away,
/// and agents and bots only get some of the concurrency limit's permits; and
/// then they're charged for their processing time, for the pools charging
/// for it (the data API's); see `tools::admission`.
async fn admit(mut req: Request, next: Next) -> Response {
    match admission::admit_request(req.headers(), req.uri().path()).await {
        Ok(admitted) => {
            // (Its class, if it's from outside, for its share of the memory
            // budget; see `handle_query`.)
            if admitted.from_outside() {
                req.extensions_mut().insert(admitted.class);
            }
            let response = next.run(req).await;
            if let Some(admission::Processing(processing)) = response.extensions().get() {
                admitted.charge(*processing);
            }
            if let Some(admission::Charge(tokens)) = response.extensions().get() {
                admitted.charge_tokens(*tokens);
            }
            response
        }
        Err(retry) => (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, retry.as_secs().to_string())],
            "Too many requests; please slow down.",
        )
            .into_response(),
    }
}

/// Process the request in one of the server's slots, which browsers' requests
/// get first (see `admission::Slots`), once it's admitted (by `admit`, which
/// says its class).
async fn in_slot(req: Request, next: Next) -> Response {
    let class = req.extensions().get::<admission::RequestClass>().copied();
    let _slot = admission::SLOTS.acquire(class).await;
    next.run(req).await
}

/// Time the request's processing (inside its slot), for `admit`.
async fn time_processing(req: Request, next: Next) -> Response {
    let start = std::time::Instant::now();
    let mut response = next.run(req).await;
    response
        .extensions_mut()
        .insert(admission::Processing(start.elapsed()));
    response
}

#[tokio::main]
async fn main() {
    init_logging();
    // libgit2 hashes every object it reads to check it (git itself doesn't),
    // which was a third of a history grep's time (a timeline of 5,375
    // revisions' 208,622 file versions took 20.4 s, and 13.6 s without); the
    // repos' objects were checked when they were fetched or written.
    git2::opts::strict_hash_verification(false);

    // The config file of the trees to serve, or for a local server over
    // remote trees (ex: for developing their pages' features without indexing
    // them), their URLs (see `make_remote_servers`), with their responses
    // cached where SEARCHFOX_REMOTE_CACHE says, if anywhere.
    let trees = env::args().nth(1).unwrap();
    let (local_servers, data_api_trees) = if trees.contains("://") {
        let cache = env::var("SEARCHFOX_REMOTE_CACHE").ok();
        let servers = make_remote_servers(&trees, cache.as_deref()).unwrap();
        // (For where their pages search.)
        remote_trees_config(&servers, "");
        // (Their data APIs are their servers'.)
        (Arc::new(servers), BTreeSet::new())
    } else {
        let local_servers = Arc::new(make_all_local_servers(&trees).unwrap());
        // Cache steps' results beside the trees' index directories (see
        // `step_cache`).
        let config = config::load(&trees, false, None, None, None);
        // (What queries may cost, by who they're from; see `query_limits`.)
        query_limits::init(config.query_limits.clone());
        if let Some(tree) = config.trees.values().next() {
            let root =
                tools::sidecars::sidecar_root(&tree.paths.index_path).with_file_name("step-cache");
            tools::step_cache::init(&root, tools::step_cache::CAP_BYTES);
            // (And files' dataflow IR, beside it; see `dataflow::ir_cache`.)
            tools::dataflow::ir_cache::init(
                &root.with_file_name("file-ir-cache"),
                tools::dataflow::ir_cache::CAP_BYTES,
            );
        }
        // (The trees whose data API is on; see `TreeConfigPaths::data_api`.)
        let data_api_trees = config
            .trees
            .iter()
            .filter(|(_, tree)| tree.paths.data_api)
            .map(|(name, _)| name.clone())
            .collect();
        (local_servers, data_api_trees)
    };
    // (The budget for its requests' expected memory; see `memory_budget`.)
    println!("Memory budget: {} MiB", memory_budget::budget().mib());
    let templates = Arc::new(SomeTemplates {
        query_results: build_and_parse_query_results(),
    });

    let app = Router::new()
        .route("/{tree}/query/{preset}", get(handle_query))
        .route("/{tree}/query-terms", get(handle_query_terms))
        .layer(Extension(local_servers.clone()))
        .layer(Extension(templates))
        .merge(data_api::router(local_servers, data_api_trees))
        .layer(middleware::from_fn(time_processing))
        .layer(middleware::from_fn(in_slot))
        // (Outside the slots, so that requests waiting for their tokens don't
        // hold them.)
        .layer(middleware::from_fn(admit));

    // (Elsewhere with PIPELINE_SERVER_ADDR, ex: beside a production server's
    // on a development machine.)
    let addr = env::var("PIPELINE_SERVER_ADDR").unwrap_or_else(|_| "0.0.0.0:8002".to_string());
    // (Waiting for it if the previous one still has it; see `listen`.)
    let listener = tools::listen::bind_waiting(&addr).await;
    axum::serve(listener, app).await.unwrap();
}
