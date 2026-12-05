use async_trait::async_trait;
use clap::Args;
use serde_json::json;

use super::interface::{PipelineCommand, PipelineValues, TextFile};
use crate::abstract_server::{AbstractServer, Result};

/// The MIME type of a UI view's model (see `UIView`), which the query page's
/// static/js/ui-screenshots.js draws.
pub const UI_VIEW_MIME: &str = "application/vnd.searchfox.ui-view+json";

/// A document's screenshots, with its elements on them (see
/// scripts/ui-screenshots.py: the tree's `ui-screenshots/documents/<path>.json`,
/// which the page loads), whose context menus go to the code they run and
/// the tests clicking them: the `ui-view:` query term's.
#[derive(Debug, Args)]
pub struct UIView {
    /// The document's path (ex: browser/base/content/browser.xhtml).
    #[clap(value_parser)]
    path: String,
}

#[derive(Debug)]
pub struct UIViewCommand {
    pub args: UIView,
}

#[async_trait]
impl PipelineCommand for UIViewCommand {
    async fn execute(
        &self,
        server: &(dyn AbstractServer + Send + Sync),
        _input: PipelineValues,
    ) -> Result<PipelineValues> {
        let tree = server.tree_info()?.name;
        let path = self.args.path.trim_matches('/');
        Ok(PipelineValues::TextFile(TextFile {
            mime_type: UI_VIEW_MIME.to_string(),
            contents: json!({ "tree": tree, "path": path }).to_string(),
            transient: false,
            facets: None,
        }))
    }
}
