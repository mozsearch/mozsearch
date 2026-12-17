use clap::{Parser, Subcommand, ValueEnum};

use super::cmd_augment_results::AugmentResults;
use super::cmd_batch_render::BatchRender;
use super::cmd_block_diagram::BlockDiagram;
use super::cmd_bug_comment::BugComment;
use super::cmd_cat_html::CatHtml;
use super::cmd_compile_results::CompileResults;
use super::cmd_crash_set::CrashSet;
use super::cmd_crash_stack::CrashStack;
use super::cmd_crossref_expand::CrossrefExpand;
use super::cmd_crossref_lookup::CrossrefLookup;
use super::cmd_dataflow::Dataflow;
use super::cmd_filter_analysis::FilterAnalysis;
use super::cmd_format_symbols::FormatSymbols;
use super::cmd_fuse_crossrefs::FuseCrossrefs;
use super::cmd_graph::Graph;
use super::cmd_history_grep::HistoryGrepCommandArgs;
use super::cmd_history_journal::HistoryJournal;
use super::cmd_jq::JQ;
use super::cmd_jumpref_lookup::JumprefLookup;
use super::cmd_landings::Landings;
use super::cmd_leftovers::LeftoversArgs;
use super::cmd_lock_held::LockHeld;
use super::cmd_lock_regions::LockRegions;
use super::cmd_merge_analyses::MergeAnalyses;
use super::cmd_normalize_unstable_data::NormalizeUnstableData;
use super::cmd_query::Query;
use super::cmd_render::Render;
use super::cmd_rev_at::RevAt;
use super::cmd_search::Search;
use super::cmd_search_files::SearchFiles;
use super::cmd_search_identifiers::SearchIdentifiers;
use super::cmd_search_text::SearchText;
use super::cmd_show_html::ShowHtml;
use super::cmd_token_history::TokenHistoryArgs;
use super::cmd_token_names::TokenNamesArgs;
use super::cmd_token_timeline::TokenTimelineArgs;
use super::cmd_tokenize_source::TokenizeSource;
use super::cmd_traverse::Traverse;
use super::cmd_try_review::TryReview;
use super::cmd_ui_view::UIView;
use super::cmd_webtest::Webtest;
use super::cmd_wut::Wut;

#[derive(Clone, Debug, PartialEq, ValueEnum)]
pub enum OutputFormat {
    // Pretty-printed JSON.
    Pretty,
    // Un-pretty-printed JSON.
    Concise,
}

#[derive(Debug, Parser)]
pub struct ToolOpts {
    /// URL of the server to query or the path to the root of the index tree if
    /// using local data.
    #[clap(
        long,
        value_parser,
        default_value = "https://searchfox.org/",
        env = "SEARCHFOX_SERVER"
    )]
    pub server: String,

    /// The name of the indexed tree to use.
    #[clap(
        long,
        value_parser,
        default_value = "mozilla-central",
        env = "SEARCHFOX_TREE"
    )]
    pub tree: String,

    /// Where to cache a remote server's responses on disk (see
    /// `abstract_server::remote_server`), if anywhere.  (No default, so that
    /// nothing fills a disk by surprise.)
    #[clap(long, value_parser, env = "SEARCHFOX_REMOTE_CACHE")]
    pub remote_cache: Option<String>,

    #[clap(long, short, value_parser, value_enum, default_value = "concise")]
    pub output_format: OutputFormat,

    #[clap(subcommand)]
    pub cmd: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    AugmentResults(AugmentResults),
    BatchRender(BatchRender),
    CatHtml(CatHtml),
    CrossrefExpand(CrossrefExpand),
    CrossrefLookup(CrossrefLookup),
    FilterAnalysis(FilterAnalysis),
    FormatSymbols(FormatSymbols),
    Graph(Graph),
    HistoryJournal(HistoryJournal),
    JumprefLookup(JumprefLookup),
    JQ(JQ),
    MergeAnalyses(MergeAnalyses),
    NormalizeUnstableData(NormalizeUnstableData),
    Query(Query),
    Render(Render),
    Search(Search),
    SearchFiles(SearchFiles),
    SearchIdentifiers(SearchIdentifiers),
    SearchText(SearchText),
    ShowHtml(ShowHtml),
    TokenizeSource(TokenizeSource),
    Dataflow(Dataflow),
    BlockDiagram(BlockDiagram),
    CrashStack(CrashStack),
    CrashSet(CrashSet),
    LockHeld(LockHeld),
    TryReview(TryReview),
    LockRegions(LockRegions),
    BugComment(BugComment),
    /// A document's screenshots, with its UI elements on them (see
    /// `cmd_ui_view`).
    UiView(UIView),
    Landings(Landings),
    RevAt(RevAt),
    HistoryGrep(HistoryGrepCommandArgs),
    /// Where a name is left as of a revision (see `cmd_leftovers`).
    Leftovers(LeftoversArgs),
    TokenHistory(TokenHistoryArgs),
    TokenNames(TokenNamesArgs),
    TokenTimeline(TokenTimelineArgs),
    Traverse(Traverse),
    Webtest(Webtest),
    Wut(Wut),
}

#[derive(Debug, Parser)]
pub struct JunctionOpts {
    #[structopt(subcommand)]
    pub cmd: JunctionCommand,
}

#[derive(Debug, Subcommand)]
pub enum JunctionCommand {
    CompileResults(CompileResults),
    FuseCrossrefs(FuseCrossrefs),
}
