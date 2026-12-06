use async_trait::async_trait;
use clap::Args;
use serde_json::json;
use ustr::{Ustr, ustr};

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
        // (The elements' symbols' information, for their boxes' context
        // menus, which are the symbols' (see ui-screenshots.js's `UIView`).)
        let mut syms: Vec<Ustr> = server
            .ui_screenshots_document(path)
            .await?
            .iter()
            .flat_map(|document| document["elements"].as_object())
            .flat_map(|shots| shots.values())
            .flat_map(|elements| elements.as_array())
            .flatten()
            // (An element's `UI_` symbol, or, without an id, its Fluent
            // message's.)
            .filter_map(
                |element| match (element["id"].as_str(), element["l10n"].as_str()) {
                    (Some(id), _) => Some(ustr(&format!("UI_{}", id))),
                    (None, Some(l10n)) => Some(ustr(&format!("FTL_{}", l10n))),
                    _ => None,
                },
            )
            .collect();
        syms.sort();
        syms.dedup();
        server.prefetch_jumpref(&syms).await;
        let mut symbols = serde_json::Map::new();
        for sym in syms {
            if let Some(jumpref) = server.jumpref_lookup(&sym).await? {
                symbols.insert(sym.to_string(), serde_json::to_value(jumpref)?);
            }
        }
        Ok(PipelineValues::TextFile(TextFile {
            mime_type: UI_VIEW_MIME.to_string(),
            contents: json!({ "tree": tree, "path": path, "symbols": symbols }).to_string(),
            transient: false,
            facets: None,
        }))
    }
}
