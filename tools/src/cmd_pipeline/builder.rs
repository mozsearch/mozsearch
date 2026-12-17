use clap::Parser;

use crate::{
    abstract_server::AbstractServer,
    cmd_pipeline::{
        PipelineCommand, cmd_normalize_unstable_data::NormalizeUnstableDataCommand,
        cmd_query::QueryCommand, cmd_search_text::SearchTextCommand, interface::JunctionInvocation,
    },
    query::chew_query::QueryPipelineGroupBuilder,
};
use tracing::{trace, trace_span};
use url::Url;

use crate::{
    abstract_server::{
        ErrorDetails, ErrorLayer, Result, ServerError, make_local_server, make_remote_server,
    },
    cmd_pipeline::parser::{Command, OutputFormat, ToolOpts},
};

use super::{
    cmd_augment_results::AugmentResultsCommand, cmd_batch_render::BatchRenderCommand,
    cmd_block_diagram::BlockDiagramCommand, cmd_bug_comment::BugCommentCommand,
    cmd_crash_set::CrashSetCommand, cmd_crash_stack::CrashStackCommand,
    cmd_dataflow::DataflowCommand, cmd_format_symbols::FormatSymbolsCommand,
    cmd_fuse_crossrefs::FuseCrossrefsCommand, cmd_history_grep::HistoryGrepCommand,
    cmd_history_journal::HistoryJournalCommand, cmd_jq::JQCommand,
    cmd_jumpref_lookup::JumprefLookupCommand, cmd_landings::LandingsCommand,
    cmd_lock_held::LockHeldCommand, cmd_lock_regions::LockRegionsCommand,
    cmd_render::RenderCommand, cmd_rev_at::RevAtCommand, cmd_token_history::TokenHistoryCommand,
    cmd_token_names::TokenNamesCommand, cmd_token_timeline::TokenTimelineCommand,
    cmd_tokenize_source::TokenizeSourceCommand, cmd_traverse::TraverseCommand,
    cmd_try_review::TryReviewCommand, cmd_ui_view::UIViewCommand, cmd_webtest::WebtestCommand,
    cmd_wut::WutCommand,
};
use super::{
    cmd_cat_html::CatHtmlCommand,
    cmd_compile_results::CompileResultsCommand,
    cmd_crossref_expand::CrossrefExpandCommand,
    cmd_search::SearchCommand,
    cmd_search_files::SearchFilesCommand,
    interface::{NamedPipeline, PipelineJunctionCommand, ServerPipelineGraph},
    parser::{JunctionCommand, JunctionOpts},
};
use super::{
    cmd_crossref_lookup::CrossrefLookupCommand, cmd_filter_analysis::FilterAnalysisCommand,
    cmd_graph::GraphCommand, cmd_merge_analyses::MergeAnalysesCommand,
    cmd_search_identifiers::SearchIdentifiersCommand,
};
use super::{cmd_show_html::ShowHtmlCommand, interface::ParallelPipelines};

use super::interface::ServerPipeline;

pub enum CommandSafetyLevel {
    DangerousToolUseAllowed,
    WebSafety,
}

pub fn fab_command_from_opts(
    opts: ToolOpts,
    safety: CommandSafetyLevel,
) -> Result<Box<dyn PipelineCommand + Send + Sync>> {
    match (opts.cmd, safety) {
        (Command::AugmentResults(ar), _) => Ok(Box::new(AugmentResultsCommand { args: ar })),

        (Command::BatchRender(br), _) => Ok(Box::new(BatchRenderCommand { args: br })),

        (Command::CatHtml(ch), _) => Ok(Box::new(CatHtmlCommand { args: ch })),

        (Command::CrossrefExpand(ce), _) => Ok(Box::new(CrossrefExpandCommand { args: ce })),

        (Command::CrossrefLookup(cl), _) => Ok(Box::new(CrossrefLookupCommand { args: cl })),

        (Command::FilterAnalysis(fa), _) => Ok(Box::new(FilterAnalysisCommand { args: fa })),

        (Command::FormatSymbols(fs), _) => Ok(Box::new(FormatSymbolsCommand { args: fs })),

        (Command::Graph(g), _) => Ok(Box::new(GraphCommand { args: g })),

        (Command::HistoryJournal(hj), _) => Ok(Box::new(HistoryJournalCommand { args: hj })),

        (Command::JumprefLookup(cl), _) => Ok(Box::new(JumprefLookupCommand { args: cl })),

        (Command::JQ(cl), _) => Ok(Box::new(JQCommand { args: cl })),

        (Command::MergeAnalyses(ma), _) => Ok(Box::new(MergeAnalysesCommand { args: ma })),

        (Command::NormalizeUnstableData(pf), _) => {
            Ok(Box::new(NormalizeUnstableDataCommand { args: pf }))
        }

        (Command::Query(q), _) => Ok(Box::new(QueryCommand { args: q })),

        (Command::Render(r), _) => Ok(Box::new(RenderCommand { args: r })),

        (Command::Search(q), _) => Ok(Box::new(SearchCommand { args: q })),

        (Command::SearchFiles(sf), _) => Ok(Box::new(SearchFilesCommand { args: sf })),

        (Command::SearchIdentifiers(si), _) => Ok(Box::new(SearchIdentifiersCommand { args: si })),

        (Command::SearchText(st), _) => Ok(Box::new(SearchTextCommand::new(st))),

        (Command::ShowHtml(sh), _) => Ok(Box::new(ShowHtmlCommand { args: sh })),

        (Command::TokenizeSource(ts), _) => Ok(Box::new(TokenizeSourceCommand { args: ts })),
        (Command::Dataflow(df), _) => Ok(Box::new(DataflowCommand { args: df })),

        (Command::BlockDiagram(b), _) => Ok(Box::new(BlockDiagramCommand { args: b })),

        (Command::CrashStack(c), _) => Ok(Box::new(CrashStackCommand { args: c })),
        (Command::CrashSet(c), _) => Ok(Box::new(CrashSetCommand { args: c })),
        (Command::LockHeld(c), _) => Ok(Box::new(LockHeldCommand { args: c })),
        (Command::TryReview(c), _) => Ok(Box::new(TryReviewCommand { args: c })),
        (Command::LockRegions(c), _) => Ok(Box::new(LockRegionsCommand { args: c })),
        (Command::BugComment(c), _) => Ok(Box::new(BugCommentCommand { args: c })),
        (Command::UiView(c), _) => Ok(Box::new(UIViewCommand { args: c })),
        (Command::Landings(l), _) => Ok(Box::new(LandingsCommand { args: l })),
        (Command::RevAt(r), _) => Ok(Box::new(RevAtCommand { args: r })),

        (Command::HistoryGrep(h), _) => Ok(Box::new(HistoryGrepCommand::new(h))),
        (Command::TokenHistory(t), _) => Ok(Box::new(TokenHistoryCommand { args: t })),
        (Command::Leftovers(l), _) => {
            Ok(Box::new(super::cmd_leftovers::LeftoversCommand { args: l }))
        }

        (Command::TokenNames(t), _) => Ok(Box::new(TokenNamesCommand { args: t })),

        (Command::TokenTimeline(t), _) => Ok(Box::new(TokenTimelineCommand { args: t })),

        (Command::Traverse(t), _) => Ok(Box::new(TraverseCommand { args: t })),

        (Command::Wut(w), _) => Ok(Box::new(WutCommand { args: w })),

        (Command::Webtest(t), CommandSafetyLevel::DangerousToolUseAllowed) => {
            Ok(Box::new(WebtestCommand { args: t }))
        }

        _ => Err(ServerError::StickyProblem(ErrorDetails {
            layer: ErrorLayer::BadInput,
            message: "Command not allowed in this context".to_string(),
        })),
    }
}

pub fn fab_junction_from_opts(
    opts: JunctionOpts,
) -> Result<Box<dyn PipelineJunctionCommand + Send + Sync>> {
    match opts.cmd {
        JunctionCommand::CompileResults(cr) => Ok(Box::new(CompileResultsCommand { args: cr })),

        JunctionCommand::FuseCrossrefs(fc) => Ok(Box::new(FuseCrossrefsCommand { args: fc })),
    }
}

/// Build a command pipeline from a shell-y string where we use pipe boundaries
/// to delineate the separate pipeline steps.
///
/// The shell-words module is used to parse `arg_str` into shell words, which we
/// then break into separate sub-commands whenever we see a `|`.  We then pass
/// these sub-commands to the structopt parsing `from_iter` method, taking care
/// to stuff our binary name into the first arg.
pub fn build_pipeline(bin_name: &str, arg_str: &str) -> Result<(ServerPipeline, OutputFormat)> {
    let span = trace_span!("build_pipeline", arg_str);
    let _span_guard = span.enter();

    let all_args = match shell_words::split(arg_str) {
        Ok(parsed) => parsed,
        Err(err) => {
            return Err(ServerError::StickyProblem(ErrorDetails {
                layer: ErrorLayer::BadInput,
                message: err.to_string(),
            }));
        }
    };

    let mut server_kind = "none";
    let mut server = None;
    let mut output_format = None;
    let mut first_time = true;

    let mut commands: Vec<Box<dyn PipelineCommand + Send + Sync>> = vec![];

    for arg_slices in all_args.split(|v| v == "|") {
        let mut fake_args = vec![bin_name.to_string()];
        fake_args.extend(arg_slices.iter().cloned());

        let opts = match ToolOpts::try_parse_from(fake_args) {
            Ok(opts) => opts,
            Err(err) => {
                return Err(ServerError::StickyProblem(ErrorDetails {
                    layer: ErrorLayer::BadInput,
                    message: err.to_string(),
                }));
            }
        };
        //println!("Pipeline segment: {:?}", opts);

        if first_time {
            (server_kind, server) = match Url::parse(&opts.server) {
                Ok(url) => (
                    "remote",
                    Some(make_remote_server(
                        url,
                        &opts.tree,
                        opts.remote_cache.as_deref(),
                    )?),
                ),
                Err(_) => ("local", Some(make_local_server(&opts.server, &opts.tree)?)),
            };
            output_format = Some(opts.output_format.clone());
            first_time = false;
        }

        trace!(cmd = ?opts.cmd);
        // We only use this method (`build_pipeline`) for searchfox-tool and
        // test_check_insta, and we allow them to do raw pipeline stuff that we
        // do not want to expose to the web.  The pipeline-server uses
        // `build_pipeline_graph` below.  (Also, the "query" command )
        commands.push(fab_command_from_opts(
            opts,
            CommandSafetyLevel::DangerousToolUseAllowed,
        )?);
    }

    Ok((
        ServerPipeline {
            server_kind: server_kind.to_string(),
            server: server.unwrap(),
            commands,
        },
        output_format.unwrap(),
    ))
}

pub fn build_pipeline_graph(
    server: Box<dyn AbstractServer + Send + Sync>,
    query: QueryPipelineGroupBuilder,
) -> Result<ServerPipelineGraph> {
    let mut pipelines = vec![];
    for phase in query.phases {
        let mut phase_pipelines = vec![];
        for groups_in_pipeline in phase.groups {
            let mut commands = vec![];
            let mut first = true;
            let mut input_name = None;
            let mut output_name = "".to_string();
            for group_name in groups_in_pipeline {
                let group_info = query.groups.get(&group_name).ok_or_else(|| {
                    // This really shouldn't happen.
                    ServerError::StickyProblem(ErrorDetails {
                        layer: ErrorLayer::RuntimeInvariantViolation,
                        message: format!("bad group name somehow: {}", group_name),
                    })
                })?;
                if first {
                    first = false;
                    input_name = group_info.input.clone();
                }

                for segment in &group_info.segments {
                    // The args needs to include a fake binary name, then the
                    // command, then the args.
                    let full_args: Vec<String> =
                        ["searchfox-tool".to_string(), segment.command.clone()]
                            .iter()
                            .chain(&segment.args.to_vec())
                            .cloned()
                            .collect();
                    trace!(full_args = ?full_args);
                    let opts = match ToolOpts::try_parse_from(full_args) {
                        Ok(opts) => opts,
                        Err(err) => {
                            return Err(ServerError::StickyProblem(ErrorDetails {
                                layer: ErrorLayer::BadInput,
                                message: err.to_string(),
                            }));
                        }
                    };

                    trace!(cmd = ?opts.cmd);
                    commands.push(fab_command_from_opts(opts, CommandSafetyLevel::WebSafety)?);
                }

                output_name = group_info
                    .output
                    .as_ref()
                    .ok_or_else(|| {
                        // This really shouldn't happen.
                        ServerError::StickyProblem(ErrorDetails {
                            layer: ErrorLayer::RuntimeInvariantViolation,
                            message: format!("pipeline lacking output: {}", group_name),
                        })
                    })?
                    .clone();
            }
            phase_pipelines.push(NamedPipeline {
                input_name,
                output_name,
                commands,
            });
        }

        let mut phase_junctions = vec![];
        for junction_name in phase.junctions {
            let junction_info = query.junctions.get(&junction_name).ok_or_else(|| {
                // This really shouldn't happen.
                ServerError::StickyProblem(ErrorDetails {
                    layer: ErrorLayer::RuntimeInvariantViolation,
                    message: format!("bad junction name somehow: {}", junction_name),
                })
            })?;

            let full_args: Vec<String> = [
                "searchfox-tool".to_string(),
                junction_info.command.command.clone(),
            ]
            .iter()
            .chain(&junction_info.command.args.to_vec())
            .cloned()
            .collect();
            trace!(full_args = ?full_args);
            let opts = match JunctionOpts::try_parse_from(full_args) {
                Ok(opts) => opts,
                Err(err) => {
                    return Err(ServerError::StickyProblem(ErrorDetails {
                        layer: ErrorLayer::BadInput,
                        message: err.to_string(),
                    }));
                }
            };

            trace!(cmd = ?opts.cmd);
            let command = fab_junction_from_opts(opts)?;

            let invoc = JunctionInvocation {
                input_names: junction_info.inputs.clone(),
                output_name: junction_info
                    .output
                    .as_ref()
                    .ok_or_else(|| {
                        // This really shouldn't happen.
                        ServerError::StickyProblem(ErrorDetails {
                            layer: ErrorLayer::RuntimeInvariantViolation,
                            message: format!("junction lacking output: {}", junction_name),
                        })
                    })?
                    .clone(),
                command,
            };
            phase_junctions.push(invoc);
        }

        pipelines.push(ParallelPipelines {
            pipelines: phase_pipelines,
            junctions: phase_junctions,
        });
    }

    Ok(ServerPipelineGraph { server, pipelines })
}
