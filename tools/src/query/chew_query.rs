use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    iter::FromIterator,
};

use query_parser::{TermValue, parse};
use serde::{Deserialize, Serialize};
use toml::value::Table;

use crate::{
    abstract_server::{ErrorDetails, ErrorLayer, Result, ServerError},
    cmd_pipeline::transforms::path_glob_transform,
};

/*
  Queries are translated into pipelines in the following steps:

  1. We parse the query string with the `query-parser` crate which provides us
     with a list of terms and values from `term:value` with a special case for
     bare values where there is no term.
  2. We look up each term (including "default" for bare values) which contain
     some combination of:
     - Term aliases: We just re-process the term as if the aliased term had been
       used.  This is intended for short-hands like "C" for "context" where we
       want our UI to act like "context" had been used when "C" is observed so
       that we can explain to the user what is going on without being cryptic.
     - Term expansions: We re-process the term as one or more other terms,
       potentially transforming the value associated with the term.  Allowing
       expansion to multiple terms lets us have a single query run against
       multiple data sources.  For example, our default term expands to
       "file" for filename/path search, "idprefix" for identifier lookup by
       prefix, and "text" for full-text search.  These will result in parallel
       execution pipelines which are stitched back together later via the
       "group" and "junction" config dictionaries.
     - Pipeline command invocations placed in a specific group.  Command
       invocations will create a command with the given name if it does not
       already exist, or reuse an existing command if one already exists
       (searching from the most recently added command).  Arguments are then
       contributed to the command.  This allows terms to add additional
       constraints or settings to a single pipeline command.
     - Maybe in the future: The ability to set some kind of global variable so
       that a single term can influence multiple pipeline commands that may or
       may not exist (and without bringing them into existence)?
  3. After the terms have produced the starting groups, we consult the "group"
     and "junction" nodes that have not yet been processed.  For each group /
     junction, we look up its config settings and:
     - For each group, we set its "output" and if there is a "next" group or a
       "junction" that should process its output, we create the group /
       junction if it does not exist and add/set the group's "output" as the/a
       input to the group/junction.  We populate the new group with a "command"
       and any "args" if they were provided.  We add the group/junction to the
       to-do list.
    - For each junction we similarly look at its "output" and any "next" group.
*/

#[derive(Deserialize)]
pub struct QueryConfig {
    pub term: BTreeMap<String, TermConfig>,
    pub group: BTreeMap<String, GroupConfig>,
    pub junction: BTreeMap<String, JunctionConfig>,
}

#[derive(Deserialize)]
pub struct TermConfig {
    pub alias: Option<String>,
    /// The values it can have, if only some (ex: `case:`'s).
    #[serde(default)]
    pub values: Vec<String>,
    #[serde(default)]
    pub conflicts: Vec<String>,
    #[serde(default)]
    pub expand: Vec<TermExpansion>,
    #[serde(default)]
    pub group: BTreeMap<String, Vec<PipelineUse>>,
    /// Whether its results for a partial value are worth showing while it's
    /// typed (ex: a text search's for `Servi`), as query boxes do (see
    /// `terms_table`), rather than only once it's whole (ex: a diagram's,
    /// whose identifier must be exact, or a regexp's, which may not parse).
    #[serde(default)]
    pub incremental: bool,
}

/// The query language's terms, for query boxes' results as one types (see
/// search.js's `QueryGate`): whether each term's results are worth showing
/// while its value is typed (`incremental`), and the values it can have, if
/// only some (`values`; an alias's are its term's); and the patterns of the
/// DWIM rules (as JavaScript's regexps' sources), whose input isn't searched
/// as it's typed, as it may go somewhere else (see `dwim::dwim_target`).
pub fn terms_table() -> serde_json::Value {
    let terms: serde_json::Map<String, serde_json::Value> = QUERY_CORE
        .term
        .iter()
        .map(|(name, term)| {
            let target = term
                .alias
                .as_deref()
                .and_then(|alias| QUERY_CORE.term.get(alias))
                .unwrap_or(term);
            let mut info = serde_json::json!({ "incremental": target.incremental });
            if !target.values.is_empty() {
                info["values"] = serde_json::json!(target.values);
            }
            (name.clone(), info)
        })
        .collect();
    serde_json::json!({
        "terms": terms,
        "dwim": crate::query::dwim::js_patterns(),
    })
}

#[derive(Deserialize)]
pub struct TermExpansion {
    pub term: String,
    #[serde(default)]
    pub transforms: Vec<String>,
}

#[derive(Deserialize)]
pub struct PipelineUse {
    pub command: String,
    #[serde(default)]
    pub priority: u32,
    #[serde(default)]
    pub args: Table,
    /// Only for this value of the term (ex: `case:sensitive`).
    pub when: Option<String>,
    /// Only adding its args to the group's step of the command, if the query
    /// has one (once all its terms are in), rather than adding the step (ex:
    /// `-path:`'s, which a diagram's query has no text search for).
    #[serde(default)]
    pub amend: bool,
}

#[derive(Deserialize)]
pub struct GroupConfig {
    pub output: String,
    #[serde(default)]
    pub commands: Vec<PipelineUse>,
    pub junction: Option<String>,
    pub next: Option<String>,
    /// Whether it's a view of its own (ex: a history grep's): a query with
    /// it has none of the searches compile-results compiles (whose filter
    /// terms, ex: `path:`, only amend it then).
    #[serde(default)]
    pub exclusive: bool,
}

#[derive(Deserialize)]
pub struct JunctionConfig {
    pub command: String,
    #[serde(default)]
    pub args: Table,
    pub output: String,
    pub next: Option<String>,
}

lazy_static! {
    static ref QUERY_CORE: QueryConfig = toml::from_str(include_str!("query_core.toml")).unwrap();
}

/// Whether a word is one of the query language's terms' names (ex: `path`).
pub fn is_term(name: &str) -> bool {
    QUERY_CORE.term.contains_key(name)
}

#[derive(Default, Serialize)]
pub struct PipelinePhase {
    pub groups: Vec<Vec<String>>,
    pub junctions: Vec<String>,
}

#[derive(Default, Serialize)]
pub struct QueryPipelineGroupBuilder {
    pub groups: BTreeMap<String, PipelineGroup>,
    pub junctions: BTreeMap<String, JunctionNode>,
    pub phases: Vec<PipelinePhase>,
    /// The args of `amend` pipeline uses (see `PipelineUse::amend`), by their
    /// groups and commands, for once all the terms are in.
    #[serde(skip)]
    amends: Vec<(String, String, PipelineArgs)>,
}

fn apply_transforms(user_val: String, transforms: &[String]) -> String {
    let mut val = user_val;
    for transform in transforms.iter() {
        val = match transform.as_str() {
            "regexp_escape" => regex::escape(&val),
            "path_glob" => path_glob_transform(&val),
            _ => val,
        }
    }
    val
}

fn flatten_args(user_val: &str, priority: u32, args: &Table) -> PipelineArgs {
    let mut flattened = PipelineArgs::default();
    for (key, arg_val) in args.iter() {
        if key.as_str() == "positional" {
            if let Some(arg_str) = arg_val.as_str() {
                flattened
                    .positional_args
                    .push(arg_str.replace("$0", user_val));
            }
        } else if let Some(arg_bool) = arg_val.as_bool() {
            // boolean command-line args should be omitted if false
            if arg_bool {
                flattened.bool_args.insert(key.clone());
            }
        } else if let Some(arg_str) = arg_val.as_str() {
            let replaced_arg = arg_str.replace("$0", user_val);
            flattened
                .named_args
                .insert(key.clone(), (replaced_arg, priority));
        }
    }
    flattened
}

impl QueryPipelineGroupBuilder {
    fn ensure_pipeline_step(&mut self, group_name: String, command: String, args: PipelineArgs) {
        let group = self.groups.entry(group_name).or_default();

        group.ensure_pipeline_step(command, args);
    }

    pub fn ingest_term(&mut self, root_term: &str, value: &str) -> Result<()> {
        let mut terms_to_process: VecDeque<(String, String)> = VecDeque::new();
        terms_to_process.push_back((root_term.to_string(), value.to_string()));

        let mut terms_processed = vec![];
        while let Some((term_str, term_value)) = terms_to_process.pop_front() {
            if let Some(term) = QUERY_CORE.term.get(&term_str) {
                if !term.values.is_empty() && !term.values.contains(&term_value) {
                    return Err(ServerError::StickyProblem(ErrorDetails {
                        layer: ErrorLayer::BadInput,
                        message: format!(
                            "{}: can be {}, not {:?}",
                            term_str,
                            term.values.join(" or "),
                            term_value
                        ),
                    }));
                }
                if let Some(alias) = &term.alias {
                    terms_to_process.push_back((alias.clone(), term_value.clone()));
                }

                for conflict in term.conflicts.iter() {
                    if terms_processed.iter().any(|x| x == conflict) {
                        return Err(ServerError::StickyProblem(ErrorDetails {
                            layer: ErrorLayer::BadInput,
                            message: format!("{} conflicts with {}", term_str, conflict),
                        }));
                    }
                }

                for expand in term.expand.iter() {
                    terms_to_process.push_back((
                        expand.term.clone(),
                        apply_transforms(term_value.clone(), &expand.transforms),
                    ));
                }

                for (group_name, pipeline_uses) in term.group.iter() {
                    for pipe_use in pipeline_uses.iter() {
                        if pipe_use
                            .when
                            .as_ref()
                            .is_some_and(|when| *when != term_value)
                        {
                            continue;
                        }
                        let flattened_args =
                            flatten_args(&term_value, pipe_use.priority, &pipe_use.args);
                        if pipe_use.amend {
                            self.amends.push((
                                group_name.clone(),
                                pipe_use.command.clone(),
                                flattened_args,
                            ));
                            continue;
                        }
                        self.ensure_pipeline_step(
                            group_name.clone(),
                            pipe_use.command.clone(),
                            flattened_args,
                        );
                    }
                }
            }

            terms_processed.push(term_str);
        }

        Ok(())
    }
}

/// Whether a term's value is what the parser leaves of a qualified name's
/// after its first part (ex: `Foo::Bar`'s `:Bar`, as the term `Foo`): one
/// colon, then not another (as a quoted name in the global namespace's,
/// `colorize-callees:'::Foo'`, has).
pub fn is_qualified_name(value: &str) -> bool {
    value.starts_with(':') && !value.starts_with("::")
}

#[derive(Default, Serialize)]
pub struct PipelineGroup {
    pub input: Option<String>,
    pub segments: Vec<PipelineSegment>,
    pub output: Option<String>,
    pub depth: u32,
}

impl PipelineGroup {
    fn ensure_pipeline_step(&mut self, command: String, args: PipelineArgs) {
        match self.segments.iter_mut().rfind(|seg| seg.command == command) {
            Some(seg) => {
                seg.args.merge(args);
            }
            None => {
                self.segments.push(PipelineSegment { command, args });
            }
        }
    }
}

#[derive(Default, Serialize)]
pub struct JunctionNode {
    pub inputs: Vec<String>,
    pub command: PipelineSegment,
    pub output: Option<String>,
    pub depth: u32,
}

#[derive(Default, Serialize)]
pub struct PipelineArgs {
    pub bool_args: BTreeSet<String>,
    // Only the named args need a priority for deciding when to clobber.
    pub named_args: BTreeMap<String, (String, u32)>,
    pub positional_args: Vec<String>,
}

impl PipelineArgs {
    pub fn merge(&mut self, mut other: Self) {
        self.bool_args.append(&mut other.bool_args);
        for (key, (oth_val, oth_pri)) in other.named_args {
            if let Some(ptr) = self.named_args.get_mut(&key) {
                // Only clobber our current value if the new value has a higher priority.
                if oth_pri > ptr.1 {
                    *ptr = (oth_val, oth_pri);
                }
            } else {
                self.named_args.insert(key, (oth_val, oth_pri));
            }
        }
        self.positional_args.append(&mut other.positional_args);
    }

    // ## Escaping
    //
    // We don't need to deal with shell escaping, but we do need to deal with
    // our string-based interaction with clap meaning that clap can't magically
    // distinguish between us indicating an argument by passing a string
    // prefixed with double-dashed and a value that we want to start with
    // double-dashes.  However, we are able to deal with this by making sure
    // that:
    //
    // * Named args use the `--arg=value` syntax since `--arg=--value` is
    //   unambiguous.
    // * Positional args only come after the magic `--` delimiter.
    pub fn to_vec(&self) -> Vec<String> {
        let mut args = vec![];
        for arg in &self.bool_args {
            args.push(format!("--{}", arg));
        }
        for (key, (val, _pri)) in &self.named_args {
            args.push(format!("--{}={}", key, val));
        }
        if !self.positional_args.is_empty() {
            args.push("--".to_string());
            for arg in &self.positional_args {
                args.push(arg.clone());
            }
        }
        args
    }
}

#[derive(Default, Serialize)]
pub struct PipelineSegment {
    pub command: String,
    pub args: PipelineArgs,
}

pub fn chew_query(full_arg_str: &str) -> Result<QueryPipelineGroupBuilder> {
    let mut builder = QueryPipelineGroupBuilder::default();
    // ## 1: Parse the Query
    let q = parse(full_arg_str);

    // ## 2: Ingest / process the terms
    // (Paths to leave out, `-path:` and `-pathre:`, as one regexp, for
    // `not-pathre`; only these terms can be negated.  A negated word is text
    // starting with a dash, ex: `-moz-appearance`, `--foo`, which the parser
    // takes as `moz-appearance` and `-foo`, negated.)
    let mut excluded: Vec<String> = vec![];
    // (The linked trees a diagram may reach, `tree:`, and those it leaves
    // out, `-tree:`, each as one term, of their values; see
    // `Traverse::trees`.)
    let mut trees: Vec<String> = vec![];
    let mut excluded_trees: Vec<String> = vec![];
    // (The macros assumed defined, `ifdef:`, and undefined, `ifndef:`, each
    // as one term, of all of their values: ex: `ifndef:DEBUG
    // ifndef:NIGHTLY_BUILD` as `ifndef:DEBUG,NIGHTLY_BUILD`, rather than the
    // first's alone, which the steps' args keep; see `PipelineArgs::merge`.)
    let mut ifdefs: Vec<String> = vec![];
    let mut ifndefs: Vec<String> = vec![];
    // (And `platform:`'s and `platform-only:`'s, likewise.)
    let mut platforms: Vec<String> = vec![];
    let mut platforms_only: Vec<String> = vec![];
    // (The bare words (and other text: a negated word, a qualified name, a
    // word that isn't a term's), which are one phrase, in their order, as a
    // person's search's are (see `normalize`): several default terms gave
    // their commands several values, ex: search-files two paths.)
    let mut bare: Vec<String> = vec![];
    for term in q.terms {
        if term.negated {
            let TermValue::Simple(value) = &term.value;
            match term.key.as_deref() {
                Some("path") if !is_qualified_name(value) => {
                    excluded.push(path_glob_transform(value))
                }
                Some("pathre") if !is_qualified_name(value) => excluded.push(value.clone()),
                Some("tree") if !is_qualified_name(value) => {
                    excluded_trees.extend(value.split(',').map(str::to_string))
                }
                None => bare.push(format!("-{}", value)),
                Some(key) if !QUERY_CORE.term.contains_key(key) || is_qualified_name(value) => {
                    bare.push(format!("-{}:{}", key, value))
                }
                Some(key) => {
                    return Err(ServerError::StickyProblem(ErrorDetails {
                        layer: ErrorLayer::BadInput,
                        message: format!(
                            "Only path:, pathre: and tree: terms can be negated (to leave out paths or trees), not {}:",
                            key
                        ),
                    }));
                }
            }
            continue;
        }
        match term.value {
            TermValue::Simple(value) => match term.key {
                // (A qualified name, `Foo::Bar` (the parser's term `Foo` with
                // the value `:Bar`), is text, even if `Foo` is a term's name
                // (ex: `C::Foo`, `context::Bar`); see `is_qualified_name`.)
                Some(key) if key == "default" => bare.push(value),
                Some(key) if key == "tree" && !is_qualified_name(&value) => {
                    trees.extend(value.split(',').map(str::to_string))
                }
                Some(key) if key == "ifdef" && !is_qualified_name(&value) => ifdefs.push(value),
                Some(key) if key == "ifndef" && !is_qualified_name(&value) => ifndefs.push(value),
                Some(key) if key == "platform" && !is_qualified_name(&value) => {
                    platforms.push(value)
                }
                Some(key) if key == "platform-only" && !is_qualified_name(&value) => {
                    platforms_only.push(value)
                }
                Some(key) if QUERY_CORE.term.contains_key(&key) && !is_qualified_name(&value) => {
                    builder.ingest_term(&key, &value)?;
                }
                // (Nor is a word that isn't a term's name (ex: `Foo::Bar`, or
                // a URL's scheme), which was ignored, so the query had no
                // pipelines.)
                Some(key) => bare.push(format!("{}:{}", key, value)),
                None => bare.push(value),
            },
        }
    }
    if !bare.is_empty() {
        builder.ingest_term("default", &bare.join(" "))?;
    }
    if !trees.is_empty() {
        builder.ingest_term("tree", &trees.join(","))?;
    }
    if !excluded_trees.is_empty() {
        builder.ingest_term("not-tree", &excluded_trees.join(","))?;
    }
    if !ifdefs.is_empty() {
        builder.ingest_term("ifdef", &ifdefs.join(","))?;
    }
    if !platforms.is_empty() {
        builder.ingest_term("platform", &platforms.join(","))?;
    }
    if !platforms_only.is_empty() {
        builder.ingest_term("platform-only", &platforms_only.join(","))?;
    }
    if !ifndefs.is_empty() {
        builder.ingest_term("ifndef", &ifndefs.join(","))?;
    }
    // (Groups, not non-capturing ones, which livegrep's `-file:` can't
    // parse.)
    match excluded.as_slice() {
        [] => {}
        [one] => builder.ingest_term("not-pathre", one)?,
        several => {
            let regexp = several
                .iter()
                .map(|re| format!("({})", re))
                .collect::<Vec<_>>()
                .join("|");
            builder.ingest_term("not-pathre", &regexp)?;
        }
    }
    // (A view of its own leaves out the searches; see
    // `GroupConfig::exclusive`.)
    let has_view = builder.groups.keys().any(|name| {
        QUERY_CORE
            .group
            .get(name)
            .is_some_and(|group| group.exclusive)
    });
    if has_view {
        // (The text it would have searched for, which the view says it
        // ignored, ex: a cut-off `until`.)
        if !bare.is_empty() {
            for (name, group) in &builder.groups {
                if QUERY_CORE
                    .group
                    .get(name)
                    .is_some_and(|group| group.exclusive)
                    && let Some(segment) = group.segments.first()
                {
                    let mut args = PipelineArgs::default();
                    args.named_args
                        .insert("ignored".to_string(), (bare.join(" "), 0));
                    builder
                        .amends
                        .push((name.clone(), segment.command.clone(), args));
                }
            }
        }
        builder.groups.retain(|name, _| {
            QUERY_CORE
                .group
                .get(name)
                .is_none_or(|group| group.junction.as_deref() != Some("compile"))
        });
    }
    // (A query of only paths, ex: `path:dom/quota/`, has a file search of
    // its own, of the files in them, which `pathre:` amends, as it does a
    // query's searches.)
    if builder.groups.is_empty()
        && builder.amends.iter().any(|(group, command, args)| {
            group == "file-search"
                && command == "search-files"
                && args.named_args.contains_key("pathre")
        })
    {
        builder.ensure_pipeline_step(
            "file-search".to_string(),
            "search-files".to_string(),
            PipelineArgs::default(),
        );
    }
    // (Amending the steps the terms added.)
    for (group_name, command, args) in std::mem::take(&mut builder.amends) {
        if let Some(segment) = builder.groups.get_mut(&group_name).and_then(|group| {
            group
                .segments
                .iter_mut()
                .rfind(|seg| seg.command == command)
        }) {
            segment.args.merge(args);
        }
    }

    // ## 3: Process group rules to build the graph suggested by the terms above
    let mut unprocessed_groups: VecDeque<String> = builder.groups.keys().cloned().collect();
    let mut unprocessed_junctions: VecDeque<String> = VecDeque::new();
    let mut queued_groups: HashSet<String> = builder.groups.keys().cloned().collect();
    // The set of groups without an input which means they should go in the
    // first `ParallelPipelines` instance.  We remove groups from this set as we
    // determine that they are actually depdendent on some earlier pipeline.
    let mut root_groups = BTreeSet::from_iter(unprocessed_groups.iter().cloned());
    // For phase 4 it's useful for us to be able to map an input to the set of
    // groups that consume it.  This is important because the group/junction
    // names effectively exist in a separate namespace from the inputs/outputs
    // where the name of a group will usually be the name of its output.  This
    // probably isn't strictly necessary if we did more in this pass, but this
    // is all fairly complicated and I do hope having the in-between
    // representations is helpful for the explanations we generate, etc.
    let mut inputs_to_names = HashMap::new();

    while !unprocessed_groups.is_empty() || !unprocessed_junctions.is_empty() {
        let mut next_group: Option<String> = None;
        let mut next_junction: Option<String> = None;
        let mut use_input: Option<String> = None;

        // We process groups first because junctions must have inputs and they
        // should probably already exist as groups, so our life is probably
        // easier if we process them first.
        if let Some(group_name) = unprocessed_groups.pop_front() {
            if let (Some(group_config), Some(group)) = (
                QUERY_CORE.group.get(&group_name),
                builder.groups.get_mut(&group_name),
            ) {
                group.output = Some(group_config.output.clone());
                use_input = group.output.clone();
                if let Some(next_group_name) = &group_config.next {
                    next_group = Some(next_group_name.clone());
                } else if let Some(next_junction_name) = &group_config.junction {
                    next_junction = Some(next_junction_name.clone());
                }
            }
        } else if let Some(junction_name) = unprocessed_junctions.pop_front()
            && let (Some(junction_config), Some(junction)) = (
                QUERY_CORE.junction.get(&junction_name),
                builder.junctions.get_mut(&junction_name),
            )
        {
            junction.output = Some(junction_config.output.clone());
            use_input = junction.output.clone();
            if let Some(next_group_name) = &junction_config.next {
                next_group = Some(next_group_name.clone());
            }
        }

        // Make the requested thing.
        if let Some(group_name) = next_group {
            if let (Some(group_config), group) = (
                QUERY_CORE.group.get(&group_name),
                builder
                    .groups
                    .entry(group_name.clone())
                    .or_insert_with(PipelineGroup::default),
            ) {
                group.input = use_input;
                if let Some(input_name) = &group.input {
                    root_groups.remove(&group_name);
                    inputs_to_names
                        .entry(input_name.clone())
                        .or_insert_with(std::vec::Vec::new)
                        .push(group_name.clone());
                }
                // group.output will be set and next/junction will be processed
                // in the 1st phase of the loop above; we're just ensuring the
                // group exists, establishing the "input" link, and adding any
                // commands/args listed.
                if queued_groups.insert(group_name.clone()) {
                    // (only process the group if we haven't already)
                    unprocessed_groups.push_back(group_name);
                }

                for cmd in &group_config.commands {
                    let flattened_args = flatten_args("", cmd.priority, &cmd.args);
                    group.ensure_pipeline_step(cmd.command.clone(), flattened_args);
                }
            }
        } else if let Some(junction_name) = next_junction
            && let (Some(junction_config), junction, Some(input)) = (
                QUERY_CORE.junction.get(&junction_name),
                builder
                    .junctions
                    .entry(junction_name.clone())
                    .or_insert_with(JunctionNode::default),
                use_input,
            )
        {
            inputs_to_names
                .entry(input.clone())
                .or_insert_with(std::vec::Vec::new)
                .push(junction_name.clone());
            junction.inputs.push(input);

            // junction.output will be set and next will be processed in the
            // 1st phase of the loop above; we're just ensuring the junction
            // exists and adding the "input" to the list.
            //
            // Logic to run only the first time we're processing the
            // junction:
            if junction.command.command.is_empty() {
                junction.command.command = junction_config.command.clone();
                junction.command.args = flatten_args("", 0, &junction_config.args);
                unprocessed_junctions.push_back(junction_name);
            }
        }
    }

    // ## 4: Walk the graph to build parallel pipelines
    //
    // We want to accumulate linear chains of groups until they hit a junction
    // or terminate with a "result" output.  Once we've hit all junctions, then
    // we want to flush those chains and the junctions they hit as a phase.
    // Then we want to restart the cycle with the outputs of the junctions until
    // we are left with a single "result" output.
    //
    // The primary interesting case for is a scenario like the following:
    //   g-a1 - g-a4 -\
    //   g-a2 - g-a5 --- j1 ----- j2
    //   g-a3 - g-a6 -/        /
    //                        /
    //   g-b1 - g-b2 - g-b3 -/
    //
    // The specific characteristic of note here is that we have a chain of
    // groups that reaches a junction that itself depends on the output of
    // another junction; whether there are groups in between or not doesn't
    // entirely matter but both cases should work.
    //
    // Our execution semantics dictate that all junctions in a phase run in
    // parallel, which means the data-dependency in j2 means that j2 must be in
    // a second phase and j1 in the first.  We can schedule the g-bN nodes in
    // either phase and have things be valid, but we do prefer to do all work as
    // early as possible.  (Note that this does force j1 to wait for g-bN,
    // currently, but this is also just a hypothetical scenario and our goal is
    // to just have a high probability of things working at this point.)
    //
    // Our algorithm is then to maintain 2 key state structures beyond our
    // `cur_phase` that we build incrementally for the current phase:
    // 1. `next_groups`: the set of groups we know we need to investigate next
    //    for this phase, initialized with the content of `root_groups`.  This
    //    is expressed as VecDeque of tuples of (group name, index in the
    //    PipelinePhase::groups array to place this group in).
    // 2. `pending_junctions`: a map from the junction names that groups have
    //    arrived at so far to the number of other groups we are waiting to
    //    arrive at this node.  The value is initialized to the length of the
    //    `JunctionInvocation::input_names` and decremented for each group that
    //    arrives at the junction.
    //
    // Starting from the initial `next_groups` population of `root_groups`, we
    // iteratively consume that deque, looking up the names to find out if they
    // are groups or junctions (which live in the same namespace).  If it's a
    // group, we add the current group to the appropriate
    // `PipelinePhase::groups` vec slot and push the output's name onto
    // `next_groups` including that vec slot.  If it was a junction, we
    // ensure there's an entry in `pending_junctions` for the junction and
    // decrement its waiting count for the current group.  If the the junction's
    // waiting count reaches 0, we push it onto the `PipelinePhase::junctions`
    // vec.  We continue this process until we run out of `next_groups`.
    //
    // Once we have no more `next_groups`, we traverse the list of junctions in
    // the current phase, use those to populate `next_groups`.  Note that
    // "result" is a magic group name for the terminal node (which will also
    // have impacted the logic above) and which will not go into `next_groups`.
    // We then flush the current phase.  If there are `next_groups`, we repeat
    // the loop with a new phase, otherwise we're done.

    let mut next_groups: VecDeque<(String, Option<usize>)> =
        root_groups.into_iter().map(|x| (x, None)).collect();
    let mut pending_junctions = BTreeMap::new();
    let mut seen = HashSet::new();

    // Control flow structure:
    //
    // Each pass through the outer loop creates a new PipelinePhase and pushes
    // it into the list of phases.  Each inner loop fully processes the set of
    // `next_groups` which accumulate into the current phase, and when the inner
    // loop completes it looks for any groups that the junctions in that phase
    // produces.
    while !next_groups.is_empty() {
        let mut cur_phase = PipelinePhase::default();
        while let Some((thing_name, group_slot)) = next_groups.pop_front() {
            if let Some(group) = builder.groups.get(&thing_name) {
                // Check if we've processed this group before.  We can't do this
                // suppression check on adding things to `next_groups` because
                // we could be adding a junction, which absolutely can be
                // arrived at multiple times.
                if !seen.insert(thing_name.clone()) {
                    return Err(ServerError::StickyProblem(ErrorDetails {
                        layer: ErrorLayer::ConfigLayer,
                        message: format!("pipeline loop: group {} used multiple times", thing_name),
                    }));
                }

                // This is a group, put it in the current phase.
                let next_group_slot = match group_slot {
                    Some(slot) => {
                        cur_phase.groups[slot].push(thing_name.clone());
                        Some(slot)
                    }
                    None => {
                        let slot = cur_phase.groups.len();
                        cur_phase.groups.push(vec![thing_name.clone()]);
                        Some(slot)
                    }
                };

                // Figure out what's next for this group
                if let Some(next_input) = &group.output {
                    if next_input.as_str() == "result" {
                        // result is a terminal output and so there's nothing to do.
                    } else {
                        for next_group in inputs_to_names.get(next_input).ok_or_else(|| {
                            ServerError::StickyProblem(ErrorDetails {
                                layer: ErrorLayer::ConfigLayer,
                                message: format!(
                                    "group {} output {} is never consumed",
                                    thing_name, next_input,
                                ),
                            })
                        })? {
                            next_groups.push_back((next_group.clone(), next_group_slot));
                        }
                    }
                }
            } else if let Some(junction) = builder.junctions.get(&thing_name) {
                let waiting_count = pending_junctions
                    .entry(thing_name.clone())
                    .or_insert_with(|| junction.inputs.len());
                *waiting_count -= 1;

                if *waiting_count == 0 {
                    cur_phase.junctions.push(thing_name.clone());
                    pending_junctions.remove(&thing_name);
                }
            }
        }

        for junction_name in cur_phase.junctions.iter() {
            // Both of these Some()s should probably use ok_or_else to error,
            // as these should absolutely exist.
            if let Some(junction) = builder.junctions.get(junction_name) {
                // Complain if this isn't the first time we've processed this
                // junction as it does indicate some kind of loop.
                if !seen.insert(junction_name.clone()) {
                    return Err(ServerError::StickyProblem(ErrorDetails {
                        layer: ErrorLayer::ConfigLayer,
                        message: format!(
                            "pipeline loop: junction {} used multiple times",
                            junction_name
                        ),
                    }));
                }

                if let Some(output) = &junction.output {
                    if output.as_str() == "result" {
                        // result is a terminal output and there's nothing to do
                    } else {
                        for next_group in inputs_to_names.get(output).ok_or_else(|| {
                            ServerError::StickyProblem(ErrorDetails {
                                layer: ErrorLayer::ConfigLayer,
                                message: format!(
                                    "junction {} output {} is never consumed",
                                    junction_name, output,
                                ),
                            })
                        })? {
                            next_groups.push_back((next_group.clone(), None));
                        }
                    }
                }
            }
        }
        builder.phases.push(cur_phase);
    }

    Ok(builder)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The values the query's groups' commands get.
    fn values(query: &str) -> String {
        serde_json::to_string(&chew_query(query).unwrap().groups).unwrap()
    }

    /// `path:` amends the query's searches: an identifier's or a symbol's has
    /// no text search (which, without text, was an error), nor a file search
    /// (of every file in the path), but a query of only paths lists their
    /// files.
    #[test]
    fn test_path_amends() {
        for query in [
            "id:MOZ_CRASH path:dom",
            "symbol:_ZL12MOZ_NoReturni path:dom",
        ] {
            let plan = values(query);
            assert!(
                !plan.contains("search-text") && !plan.contains("search-files"),
                "{}",
                plan
            );
            assert!(plan.contains("\"pathre\":[\"dom"), "{}", plan);
        }
        let files = values("path:dom/quota/");
        assert!(
            files.contains("search-files") && !files.contains("search-text"),
            "{}",
            files
        );
        assert!(files.contains("\"pathre\":[\"dom/quota/"), "{}", files);
        // (Text is still searched in the paths: the files' paths, their
        // text, the semantic results and the token's removals.)
        let text = values("Foo path:dom/");
        assert!(
            text.contains("search-text") && text.contains("search-files"),
            "{}",
            text
        );
        assert_eq!(text.matches("\"pathre\":[\"dom/").count(), 4, "{}", text);
        // (A query of only paths left out has no search.)
        assert_eq!(values("-path:dom/"), "{}");
    }

    /// Repeated `ifndef:` (and `ifdef:`) terms are one term, of all of their
    /// values, as their comma-separated lists are, rather than the first's.
    /// `platform:` and `platform-only:` amend the file, text and semantic
    /// searches, and repeated, they're one term, as `ifdef:`s are.
    #[test]
    fn test_platform_terms() {
        let plan = values("platform_probe platform-only:windows platform-only:linux platform:mac");
        assert_eq!(
            plan.matches(r#""platform-only":["windows,linux""#).count(),
            3,
            "{}",
            plan
        );
        assert_eq!(plan.matches(r#""platform":["mac""#).count(), 3, "{}", plan);
    }

    #[test]
    fn test_repeated_ifdefs() {
        let repeated =
            values("MOZ_CRASH ifndef:DEBUG ifndef:MOZ_DIAGNOSTIC_ASSERT_ENABLED,NIGHTLY_BUILD");
        assert_eq!(
            repeated,
            values("MOZ_CRASH ifndef:DEBUG,MOZ_DIAGNOSTIC_ASSERT_ENABLED,NIGHTLY_BUILD")
        );
        assert!(
            repeated.contains("\"ifndef\":[\"DEBUG,MOZ_DIAGNOSTIC_ASSERT_ENABLED,NIGHTLY_BUILD\"")
        );
        assert!(
            values("Foo ifdef:XP_WIN ifdef:NIGHTLY_BUILD")
                .contains("\"ifdef\":[\"XP_WIN,NIGHTLY_BUILD\"")
        );
    }

    #[test]
    fn test_qualified_names() {
        // (A C++ qualified name is searched for, as bare text is, rather than
        // taken as an unknown term and ignored.)
        let builder = chew_query("serviceworkercontainer::register").unwrap();
        assert!(!builder.groups.is_empty());
        assert!(
            values("serviceworkercontainer::register").contains("serviceworkercontainer::register")
        );
        assert_eq!(
            values("outerNS::Thing::doStuff"),
            values("default:outerNS::Thing::doStuff")
        );
        // (Even if its first part is a term's name.)
        assert_eq!(values("context::Bar"), values("default:context::Bar"));
        assert_eq!(values("C::Foo"), values("default:C::Foo"));
        // (Terms are still terms.)
        assert!(values("path:foo").contains("foo"));
        assert_ne!(values("context:3 Foo"), values("default:context:3 Foo"));
        // (Including those whose quoted values are names in the global
        // namespace.)
        let colorize = values("colorize-callees:'::isFriendlyCat'");
        assert!(colorize.contains("::isFriendlyCat") && !colorize.contains("colorize-callees:::"));
    }

    #[test]
    fn test_excluded_paths() {
        // (The searches of files and text leave out the paths, as one regexp.)
        let groups: serde_json::Value =
            serde_json::from_str(&values("Foo -path:dom/ -pathre:^testing/")).unwrap();
        for (group, command) in [
            ("file-search", "search-files"),
            ("text-search", "search-text"),
        ] {
            let segment = groups[group]["segments"]
                .as_array()
                .unwrap()
                .iter()
                .find(|segment| segment["command"] == command)
                .unwrap();
            let not = segment["args"]["named_args"]["not-pathre"][0]
                .as_str()
                .unwrap();
            assert_eq!(not, "(dom/)|(^testing/)");
        }
        // (A query without them, ex: a diagram's, doesn't get them.)
        let diagram = values("calls-to:Foo -path:dom/");
        assert!(!diagram.contains("not-pathre") && !diagram.contains("search-text"));
        assert!(values("Foo -path:dom/").contains("\"not-pathre\":[\"dom/\""));
        // (Nor can other terms be negated; a negated word is text, with its
        // dash.)
        assert!(chew_query("Foo -calls-to:Bar").is_err());
        assert_eq!(values("-moz-appearance"), values("'-moz-appearance'"));
        assert_eq!(values("--foo"), values("'--foo'"));
        assert_eq!(values("-Foo::Bar"), values("'-Foo::Bar'"));
        // (A term's value can start with one, ex: a vendor prefix's.)
        assert!(values("token-history:-moz-box-align").contains("\"-moz-box-align\""));
    }

    #[test]
    fn test_tree_terms() {
        // (A diagram's traversal's linked trees: those it may reach, and
        // those it leaves out, each as one argument of their values.)
        let groups: serde_json::Value = serde_json::from_str(&values(
            "calls-to-sym:'SPEC_html_x' tree:wubspecs,webkit -tree:firefox-disco -tree:firefox-try",
        ))
        .unwrap();
        let traverse = groups["graph-traverse"]["segments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|segment| segment["command"] == "traverse")
            .unwrap();
        let arg = |name: &str| {
            traverse["args"]["named_args"][name][0]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert_eq!(arg("trees"), "wubspecs,webkit");
        assert_eq!(arg("exclude-trees"), "firefox-disco,firefox-try");
    }

    #[test]
    fn test_case_sensitivity() {
        // (The searches of text and identifiers are case-sensitive, and so is
        // the token's history's.)
        let groups: serde_json::Value =
            serde_json::from_str(&values("Foo case:sensitive")).unwrap();
        for (group, command) in [
            ("text-search", "search-text"),
            ("semantic-search", "search-identifiers"),
            ("removal-search", "token-history"),
        ] {
            let segment = groups[group]["segments"]
                .as_array()
                .unwrap()
                .iter()
                .find(|segment| segment["command"] == command)
                .unwrap();
            assert!(
                segment["args"]["bool_args"]
                    .as_array()
                    .unwrap()
                    .contains(&serde_json::json!("case-sensitive"))
            );
        }
        assert!(!values("Foo case:insensitive").contains("case-sensitive"));
        assert!(!values("Foo").contains("case-sensitive"));
        // (Not a diagram's, which has no searches of text.)
        assert!(!values("calls-to:Foo case:sensitive").contains("search-text"));
        assert!(chew_query("Foo case:upper").is_err());
    }

    #[test]
    fn test_bare_words() {
        // (Bare words are one phrase, as a quoted one is, whatever's between
        // them.)
        assert_eq!(
            values("HTTP-redirect fetch"),
            values("'HTTP-redirect fetch'")
        );
        assert!(values("foo path:dom bar").contains("\"foo bar\""));
        assert_eq!(values("foo"), values("default:foo"));
    }

    #[test]
    fn test_token_history() {
        // (A search looks up its token's history for compile-results, and
        // `token-history:` shows it.)
        let groups: serde_json::Value = serde_json::from_str(&values("BackstagePass")).unwrap();
        let segment = &groups["removal-search"]["segments"][0];
        assert_eq!(segment["command"], "token-history");
        assert_eq!(segment["args"]["positional_args"][0], "BackstagePass");
        assert!(!values("BackstagePass").contains("\"view\""));
        let groups: serde_json::Value =
            serde_json::from_str(&values("token-history:BackstagePass")).unwrap();
        let segment = &groups["token-history"]["segments"][0];
        assert_eq!(segment["command"], "token-history");
        assert_eq!(segment["args"]["bool_args"][0], "view");
        assert!(groups.get("text-search").is_none());
    }

    /// `leftovers:`, with the renaming commit and the revision looked at, is
    /// a view of its own.
    #[test]
    fn test_leftovers() {
        let groups: serde_json::Value = serde_json::from_str(&values(
            "leftovers:nsPIDOMWindow renamed-in:eb17a37caaff left-at:09ac05923076 stack:aa11,eb17a37caaff",
        ))
        .unwrap();
        let segment = &groups["leftovers"]["segments"][0];
        assert_eq!(segment["command"], "leftovers");
        assert_eq!(segment["args"]["positional_args"][0], "nsPIDOMWindow");
        assert_eq!(
            segment["args"]["named_args"]["renamed-in"][0],
            "eb17a37caaff"
        );
        assert_eq!(segment["args"]["named_args"]["at"][0], "09ac05923076");
        assert_eq!(
            segment["args"]["named_args"]["stack"][0],
            "aa11,eb17a37caaff"
        );
        assert!(groups.get("text-search").is_none());
    }

    #[test]
    fn test_token_timeline() {
        // (Each term adds its token to the one timeline.)
        let groups: serde_json::Value = serde_json::from_str(&values(
            "token-timeline:BackstagePass token-timeline:SystemGlobal case:sensitive",
        ))
        .unwrap();
        let segment = &groups["token-timeline"]["segments"][0];
        assert_eq!(segment["command"], "token-timeline");
        assert_eq!(
            segment["args"]["positional_args"],
            serde_json::json!(["BackstagePass", "SystemGlobal"])
        );
        assert_eq!(segment["args"]["bool_args"][0], "case-sensitive");
        assert!(groups.get("text-search").is_none());
    }

    #[test]
    fn test_crash_report() {
        // (A crash report's ID, and which of its threads, as the DWIM rule for
        // crash-stats reports' URLs makes them, are the crash-stack command's.)
        let groups: serde_json::Value = serde_json::from_str(&values(
            "crash-report:b40697bb-fa73-46e6-bcd3-0f1ce0261030 crash-threads:all",
        ))
        .unwrap();
        let segment = &groups["crash"]["segments"][0];
        assert_eq!(segment["command"], "crash-stack");
        let arg = |name: &str| {
            segment["args"]["named_args"][name][0]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert_eq!(arg("report"), "b40697bb-fa73-46e6-bcd3-0f1ce0261030");
        assert_eq!(arg("threads"), "all");
    }

    #[test]
    fn test_crash_signature() {
        // (A crash signature, quoted, as the DWIM rule for crash-stats'
        // signatures' URLs makes it, is the crash-stack command's.)
        let groups: serde_json::Value = serde_json::from_str(&values(
            "crash-signature:'OOM | large | IPC::ParamTraits<JSStructuredCloneData>::Read | mozilla::dom::Foo'",
        ))
        .unwrap();
        let segment = &groups["crash"]["segments"][0];
        assert_eq!(segment["command"], "crash-stack");
        assert_eq!(
            segment["args"]["positional_args"][0],
            "OOM | large | IPC::ParamTraits<JSStructuredCloneData>::Read | mozilla::dom::Foo"
        );
    }

    #[test]
    fn test_include_tests() {
        // (It amends the query's traversal, trace or slicing, and starts none.)
        let bool_args = |query: &str, group: &str| {
            let groups: serde_json::Value = serde_json::from_str(&values(query)).unwrap();
            groups[group]["segments"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|segment| segment["args"]["bool_args"].as_array().unwrap().clone())
                .collect::<Vec<_>>()
        };
        let include = serde_json::json!("include-tests");
        for (query, group) in [
            ("calls-to:Foo", "graph-traverse"),
            ("follow-backward:Foo", "dataflow"),
            ("slice-rev:abc", "slicing"),
        ] {
            assert!(bool_args(&format!("{query} include-tests:true"), group).contains(&include));
            assert!(!bool_args(query, group).contains(&include));
        }
        let traversal = values("calls-to:Foo include-tests:true");
        assert!(!traversal.contains("\"dataflow\"") && !traversal.contains("\"slicing\""));
        assert!(!values("follow-backward:Foo include-tests:true").contains("graph-traverse"));
    }

    #[test]
    fn test_test_environment() {
        // (A diagram of a test's JS environments' code; see `traverse --test`.)
        let traversal = values("calls-from:Foo test:dom/test/test_a.js");
        assert!(
            traversal.contains("\"test\":[\"dom/test/test_a.js\""),
            "{traversal}"
        );
        assert!(!values("calls-from:Foo").contains("\"test\":"));
    }

    #[test]
    fn test_show_calls() {
        // (The groups of calls a calls diagram leaves out to show; see
        // `traverse --show-calls`.  Amending: it starts no traversal.)
        let traversal = values("calls-from:Foo show-calls:strings,getters");
        assert!(
            traversal.contains("\"show-calls\":[\"strings,getters\""),
            "{traversal}"
        );
        assert!(!values("show-calls:all").contains("graph-traverse"));
    }

    #[test]
    fn test_terms_table() {
        // (For query boxes' results as one types; see search.js's
        // `QueryGate`.)
        let table = terms_table();
        let terms = &table["terms"];
        for name in [
            "default", "text", "file", "idprefix", "path", "p", "pathre", "C",
        ] {
            assert_eq!(terms[name]["incremental"], true, "{name}");
        }
        for name in [
            "calls-to",
            "id",
            "symbol",
            "re",
            "block-diagram",
            "text-history",
            "crash-report",
        ] {
            assert_eq!(terms[name]["incremental"], false, "{name}");
        }
        assert_eq!(
            terms["case"]["values"],
            serde_json::json!(["sensitive", "insensitive"])
        );
        assert!(terms["text"].get("values").is_none());
        // The DWIM rules' patterns, without Rust's named groups' syntax.
        let dwim = table["dwim"].as_array().unwrap();
        assert!(dwim.len() > 10);
        assert!(
            dwim.iter()
                .all(|pattern| !pattern.as_str().unwrap().contains("(?P<"))
        );
        assert!(
            dwim.iter()
                .any(|pattern| pattern.as_str().unwrap().contains("(?<rev>"))
        );
    }
}
