/**
 * Common rust HTML output logic.
 **/
use std::{borrow::Cow, io::Write};

use chrono::{DateTime, FixedOffset, Local};
use serde::Serialize;

use crate::file_format::config::{self, SearchEndpoint};
use crate::html_escape::{escape_attr, escape_html};
use crate::url_encode_path::url_encode_path;

/// Selects where breadcrumbs links should point to
/// NOTE: This can't decided solely based on the value of Options::revision because main source code display also has a revision set in most cases.
#[derive(Clone, Copy)]
pub enum BreadcrumbsLinksTo {
    /// Breadcrumbs links to the /source endpoint
    Latest,
    /// Breadcrumbs links to the /rev endpoint
    Historical,
}

pub struct RevisionData<'a> {
    pub rev: &'a str,
    pub desc: &'a str,
    pub date: DateTime<FixedOffset>,
}

pub struct Options<'a> {
    pub title: &'a str,
    pub tree_name: &'a str,
    pub revision: Option<RevisionData<'a>>,
    pub breadcrumbs_links_to: BreadcrumbsLinksTo,
    pub include_date: bool,
    /// Extra classes to include on the content element.  This allows less padding to be used on
    /// source listings where we have particular styling needs for "position: sticky" but want
    /// every other display to have normal padding.
    pub extra_content_classes: &'a str,
    /// The try push whose context the page's searches are in, if any: the
    /// head of its stack rebased onto the indexed revision, whose semantic
    /// delta queries use (see `try_delta`).
    pub search_rev: Option<&'a str>,
}

/// Where the page's searches go: the tree's search endpoint, or in a try
/// push's context, its /query/.
fn search_url(opt: &Options) -> String {
    match opt.search_rev {
        Some(_) => format!("/{}/query/default", opt.tree_name),
        None => config::search_url(opt.tree_name),
    }
}

/// Where the page's search box sends what's typed into it (see
/// `config::search_box_url`).
fn search_box_url(opt: &Options) -> String {
    config::search_box_url(opt.tree_name, opt.search_rev.is_some())
}

/// The page's link to the tree's OpenSearch description (see web-server.rs's
/// `opensearch_description`), whose title must be its engine's name.
pub fn opensearch_link(tree_name: &str) -> String {
    format!(
        r#"<link rel="search" type="application/opensearchdescription+xml" href="/{0}/opensearch.xml" title="Searchfox ({0})">"#,
        tree_name
    )
}

pub fn file_url(opt: &Options, path: &str) -> String {
    let rev_fragment = match (opt.breadcrumbs_links_to, &opt.revision) {
        (BreadcrumbsLinksTo::Historical, Some(RevisionData { rev, .. })) => {
            Some(format!("rev/{rev}"))
        }
        (BreadcrumbsLinksTo::Latest, _) | (_, None) => None,
    };
    let rev_fragment = rev_fragment.as_deref().unwrap_or("source");
    format!(
        "/{}/{}/{}",
        opt.tree_name,
        rev_fragment,
        url_encode_path(path)
    )
}

/// The breadcrumbs' tree link and tree switcher.
fn breadcrumbs_tree(opt: &Options) -> String {
    let mut breadcrumbs = format!(
        "<a href=\"{}\">{}</a>",
        escape_attr(&file_url(opt, "")),
        escape_html(opt.tree_name)
    );
    breadcrumbs.push_str(r#"<button id="tree-switcher" title="Open tree switcher menu" aria-expanded="false" aria-haspopup="true" aria-controls="tree-switcher-menu"></button>"#);
    breadcrumbs.push_str(r#"<div id="tree-switcher-menu" title="Tree switcher" role="menu" class="context-menu initially-hidden"></div>"#);
    breadcrumbs
}

/// Breadcrumbs of a page which isn't a file's or a directory's (ex: a tree
/// of specs' pull requests, `Spec PRs / dom`): the tree, and `trail`'s labels
/// and links (escaped here).
pub fn generate_breadcrumbs_trail(
    opt: &Options,
    writer: &mut dyn Write,
    trail: &[(&str, String)],
) -> Result<(), &'static str> {
    let mut breadcrumbs = breadcrumbs_tree(opt);
    for (label, link) in trail {
        breadcrumbs.push_str(&format!(
            r#"<span class="path-separator">/</span><a href="{}">{}</a>"#,
            escape_html(link),
            escape_html(label)
        ));
    }
    writeln!(*writer, "<div class=\"breadcrumbs\">{}</div>", breadcrumbs).map_err(|_| "Write err")
}

/// A view of a file (besides its source listing), for its pages' view
/// switchers (see `view_switcher_html`): its label (ex: "Rendered", a
/// document's rendered view; "Screenshots", its UI's, `ui-view:`), URL and
/// tooltip.
#[derive(Clone, Debug, Default, serde::Deserialize, Serialize)]
pub struct FileView {
    pub label: String,
    pub href: String,
    pub title: String,
}

/// A file's views (ex: "Source" and "Rendered"), as links beside its pages'
/// breadcrumbs (as then-now.js's buttons look, but navigations), the one
/// labeled `current` the page's.
pub fn view_switcher_html(views: &[FileView], current: &str) -> String {
    let mut html = String::from(r#"<nav class="view-switcher" aria-label="Views of this file">"#);
    for view in views {
        if view.label == current {
            html.push_str(&format!(
                r#"<a aria-current="page" title="{}">{}</a>"#,
                escape_attr(&view.title),
                escape_html(&view.label)
            ));
        } else {
            html.push_str(&format!(
                r#"<a href="{}" title="{}">{}</a>"#,
                escape_attr(&view.href),
                escape_attr(&view.title),
                escape_html(&view.label)
            ));
        }
    }
    html.push_str("</nav>");
    html
}

/// The source listing's view (see `FileView`), at `opt`'s revision if its
/// breadcrumbs link to it.
pub fn source_view(opt: &Options, path: &str) -> FileView {
    FileView {
        label: "Source".to_string(),
        href: file_url(opt, path),
        title: "The file's source, with its code's links".to_string(),
    }
}

pub fn generate_breadcrumbs(
    opt: &Options,
    writer: &mut dyn Write,
    path: &str,
    file_syms: &[String],
    generate_symbol: bool,
) -> Result<(), &'static str> {
    generate_breadcrumbs_with_views(opt, writer, path, file_syms, generate_symbol, &[], "")
}

/// `generate_breadcrumbs`, with the file's view switcher (see
/// `view_switcher_html`) if it has views.
pub fn generate_breadcrumbs_with_views(
    opt: &Options,
    writer: &mut dyn Write,
    path: &str,
    file_syms: &[String],
    generate_symbol: bool,
    views: &[FileView],
    current: &str,
) -> Result<(), &'static str> {
    let mut breadcrumbs = breadcrumbs_tree(opt);

    let mut path_so_far = "".to_string();

    if !path.is_empty() {
        for name in path.split('/') {
            breadcrumbs.push_str("<span class=\"path-separator\">/</span>");
            path_so_far.push_str(name);
            // (The tree's file and directory names.)
            breadcrumbs.push_str(&format!(
                "<a href=\"{}\">{}</a>",
                escape_attr(&file_url(opt, &path_so_far)),
                escape_html(name)
            ));
            path_so_far.push('/');
        }
    }

    if generate_symbol {
        breadcrumbs.push_str(&format!(
            "  <span data-symbols=\"{}\">(file symbol)</span>",
            escape_attr(&file_syms.join(",")),
        ));
    }

    if views.len() > 1 {
        breadcrumbs.push_str(&view_switcher_html(views, current));
    }

    writeln!(*writer, "<div class=\"breadcrumbs\">{}</div>", breadcrumbs)
        .map_err(|_| "Write err")?;

    Ok(())
}

/// `generate_formatted` input type that allows for hierarchical indentation and
/// not having to call to_string() on everything.
#[derive(Clone)]
pub enum F {
    /// Indents its children by one 2-spaced level.
    /// Use like `F::Indent(vec![...])`.
    Indent(Vec<F>),
    /// Doesn't indent its children.
    /// Use like `F::Seq(vec![...])`.
    Seq(Vec<F>),
    /// For when you don't have a 'static lifetime string literal that's part of
    /// the program source.  Frequently this is the result of a `format!` call.
    /// Use like `F::T(format!(r#"<h>{}</h>"#, some_var))`.
    T(String),
    /// For string literals in the program.  Avoid having to type `to_string()`!
    /// Use like `F::S("<div>")` or `F::S(r#"<a href="/look-quotes">foo</a>"#)`.
    S(&'static str),
}

pub fn generate_formatted(
    writer: &mut dyn Write,
    formatted: &F,
    indent: u32,
) -> Result<(), &'static str> {
    match *formatted {
        F::Indent(ref seq) => {
            for f in seq {
                generate_formatted(writer, f, indent + 1)?;
            }
            Ok(())
        }
        F::Seq(ref seq) => {
            for f in seq {
                generate_formatted(writer, f, indent)?;
            }
            Ok(())
        }
        F::T(ref text) => {
            for _ in 0..indent {
                write!(writer, "  ").map_err(|_| "Write err")?;
            }
            writeln!(writer, "{}", text).map_err(|_| "Write err")?;
            Ok(())
        }
        F::S(text) => {
            for _ in 0..indent {
                write!(writer, "  ").map_err(|_| "Write err")?;
            }
            writeln!(writer, "{}", text).map_err(|_| "Write err")?;
            Ok(())
        }
    }
}

pub fn generate_header(opt: &Options, writer: &mut dyn Write) -> Result<(), &'static str> {
    let css = ["mozsearch.css", "icons.css", "font-icons.css"];
    let css_tags = css.iter().map(|c| {
        F::T(format!(
            r#"<link href="/{}/static/css/{}" rel="stylesheet" media="screen"/>"#,
            opt.tree_name, c
        ))
    });

    let mut head_seq = vec![
        F::S(r#"<meta charset="utf-8" />"#),
        F::S(r#"<meta name="color-scheme" content="light dark">"#),
        F::T(format!(
            r#"<link href="/{}/static/icons/search.png" rel="shortcut icon">"#,
            opt.tree_name
        )),
        // (Ex: a file's name, the tree's.)
        F::T(format!("<title>{}</title>", escape_html(opt.title))),
        F::T(opensearch_link(opt.tree_name)),
    ];
    head_seq.extend(css_tags);
    // (In the head, so that the page's layout can follow the settings as it
    // loads; see `EarlyLayout` in settings.js.  Keep this in sync with
    // tools/templates/header_query.liquid and header_search.liquid.)
    head_seq.push(F::T(format!(
        r#"<script src="/{0}/static/js/trusted-html.js"></script><script src="/{0}/static/js/settings.js"></script>"#,
        opt.tree_name
    )));

    // Trees searching with the pipeline-server's /query/ have a single field,
    // submitted with Enter (see `config::SearchEndpoint`), and so do pages in
    // a try push's context, whose searches are queries of the push.
    let query_search =
        opt.search_rev.is_some() || config::search_endpoint(opt.tree_name) == SearchEndpoint::Query;

    let mut fieldset = vec![
        F::S(r#"<div id="query-section">"#),
        F::Indent(vec![
            F::S(r#"<label for="query" class="query_label visually-hidden">Find</label>"#),
            F::T(format!(
                r#"<input type="text" name="q" value="" maxlength="2048" id="query" accesskey="s" title="Search" placeholder="Search {}" autocomplete="off" />"#,
                opt.tree_name
            )),
            F::S(r#"<div class="zero-size-container">"#),
            F::Indent(vec![
                F::S(r#"<div class="bubble" id="query-bubble">"#),
                F::S("</div>"),
            ]),
            F::S("</div>"),
            F::S(r#"<section id="spinner"></section>"#),
        ]),
        F::S("</div>"),
    ];
    let search_options = vec![
        F::S(r#"<div id="option-section" class="v-flex-container">"#),
        F::Indent(vec![
            F::S(r#"<label for="case">"#),
            F::Indent(vec![F::S(
                r#"<input type="checkbox" name="case" id="case" class="option-checkbox" value="true" accesskey="c"/><span class="access-key">C</span>ase-sensitive"#,
            )]),
            F::S("</label>"),
            F::S(r#"<label for="regexp">"#),
            F::Indent(vec![F::S(
                r#"<input type="checkbox" name="regexp" id="regexp" class="option-checkbox" value="true" accesskey="r"/><span class="access-key">R</span>egexp search"#,
            )]),
            F::S("</label>"),
        ]),
        F::S("</div>"),
        F::S(r#"<div id="path-section">"#),
        F::Indent(vec![
            F::S(r#"<label for="path" class="query_label visually-hidden">Path</label>"#),
            F::S(
                r#"<input type="text" name="path" value="" maxlength="2048" id="path" accesskey="p" title="Path" placeholder="Path filter (supports globbing and ^, $)" autocomplete="off" />"#,
            ),
            F::S(r#"<div class="zero-size-container">"#),
            F::Indent(vec![
                F::S(r#"<div class="bubble" id="path-bubble">"#),
                F::S("</div>"),
            ]),
            F::S("</div>"),
        ]),
        F::S("</div>"),
    ];
    if !query_search {
        fieldset.extend(search_options);
    }

    let revision = match opt.revision {
        Some(RevisionData { rev, desc, date }) => {
            let iso_date = date.to_rfc3339();
            let human_date = date.format("%F");
            vec![
                F::T(format!(
                    r#"<span id="rev-id">Showing <a href="/{}/commit/{}">{}</a> from <time datetime="{}">{}</time>:</span>"#,
                    opt.tree_name,
                    escape_attr(rev),
                    escape_html(rev.get(..8).unwrap_or(rev)),
                    iso_date,
                    human_date,
                )),
                // (The description is one line, cut short if need be, with
                // all of it in its tooltip.)
                F::T(format!(
                    r#"<span id="rev-desc" title="{}">{}</span>"#,
                    escape_html(&strip_tags(&desc)),
                    desc
                )),
            ]
        }
        None => vec![],
    };

    let submit = if query_search {
        F::S(r#"<input type="submit" value="Search" class="visually-hidden" />"#)
    } else {
        F::Seq(vec![
            F::S(
                "<!-- disabled to avoid enter-submits behavior that conflicts with JS search logic -->",
            ),
            F::S(r#"<input type="submit" value="Search" disabled class="visually-hidden" />"#),
        ])
    };
    let rev_input = match opt.search_rev {
        Some(rev) => F::T(format!(
            r#"<input type="hidden" name="rev" value="{}" />"#,
            rev
        )),
        None => F::Seq(vec![]),
    };
    let form = vec![
        F::S("<fieldset>"),
        F::Indent(fieldset),
        F::S("</fieldset>"),
        submit,
        rev_input,
        F::S(r#"<div id="revision">"#),
        F::Indent(revision),
        F::S("</div>"),
    ];

    let root_class = if opt.revision.is_some() {
        "old-rev"
    } else {
        ""
    };

    let f = F::Seq(vec![
        F::S("<!DOCTYPE html>"),
        F::T(format!(r#"<html lang="en-US" class="{}">"#, root_class)),
        F::S("<head>"),
        F::Indent(head_seq),
        F::S("</head>"),
        F::S(""),
        F::S("<body>"),
        F::Indent(vec![
            F::S(r#"<div id="fixed-header">"#),
            F::T(format!(
                r#"<form method="get" action="{}" class="search-box" id="search-box">"#,
                search_box_url(opt)
            )),
            F::Indent(form),
            F::S("</form>"),
            F::S("</div>"),
            F::S(r#"<div id="scrolling">"#),
            F::T(format!(
                r#"<div id="content" class="content {}" data-no-results="No results for current query.">"#,
                opt.extra_content_classes
            )),
        ]),
    ]);

    generate_formatted(writer, &f, 0)?;

    Ok(())
}

pub fn generate_footer(
    opt: &Options,
    tree_name: &str,
    path: &str,
    writer: &mut dyn Write,
) -> Result<(), &'static str> {
    let mut date = F::Seq(vec![]);
    if opt.include_date {
        let local: DateTime<Local> = Local::now();
        let time_str = local.to_rfc2822();

        date = F::Seq(vec![
            F::S(r#"<div id="foot" class="footer">"#),
            F::Indent(vec![F::T(format!(
                r#"This page was generated by <a href="/">Searchfox</a> <span class="pretty-date" data-datetime="{}"></span>."#,
                time_str
            ))]),
            F::S("</div>"),
        ]);
    }

    // NOTE: Keep this in sync with tools/templates/scroll_footer.liquid
    // (settings.js and trusted-html.js are in the head, see `generate_header`,
    // and page-data.js is first, as the others use the globals it sets.)
    let scripts = [
        "page-data.js",
        "search.js",
        "context-menu.js",
        "inlay-hints.js",
        "panel.js",
        "code-highlighter.js",
        "blame.js",
        "hyperblame.js",
        "file-timeline.js",
        "outline.js",
        "stack-strip.js",
        "redirect-note.js",
        "interdiff.js",
        "change-nav.js",
        "d3.v7.min.js",
        "coverage-history.js",
        "query-frames.js",
    ];
    // (Markup's and JS's listings' UI elements' screenshots; see
    // static/js/ui-screenshots.js.)
    let ui_screenshots = [".xhtml", ".html", ".htm", ".xul", ".js", ".mjs"]
        .iter()
        .any(|extension| path.ends_with(extension))
        .then_some("ui-screenshots.js");
    let script_tags: Vec<_> = scripts
        .iter()
        .chain(ui_screenshots.iter())
        .map(|s| {
            F::T(format!(
                r#"<script src="/{}/static/js/{}"></script>"#,
                opt.tree_name, s
            ))
        })
        .collect();

    let f = F::Seq(vec![
        F::Indent(vec![
            F::Indent(vec![F::S("</div>")]),
            date,
            F::T(format!(
                r#"<span id="data" data-root="/" data-search="{}" data-tree="{}" data-path="{}"{}></span>"#,
                escape_attr(&search_url(opt)),
                escape_attr(tree_name),
                escape_attr(path),
                match opt.search_rev {
                    Some(rev) => format!(r#" data-search-rev="{}""#, escape_attr(rev)),
                    None => String::new(),
                }
            )),
            F::S(r#"<script src="/tree-list.js"></script>"#),
            F::Seq(script_tags),
            F::S("</div>"), // close out #scrolling
            F::S("</body>"),
        ]),
        F::S("</html>"),
    ]);

    generate_formatted(writer, &f, 0)?;

    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PanelItemLabel {
    Plaintext(String),
    Html(String),
}

impl PanelItemLabel {
    pub fn as_html<'a>(&'a self) -> Cow<'a, String> {
        use PanelItemLabel::*;
        match self {
            Plaintext(plaintext) => Cow::Owned(
                plaintext
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;"),
            ),
            Html(html) => Cow::Borrowed(html),
        }
    }
}

impl std::fmt::Display for PanelItemLabel {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.as_html())
    }
}

#[derive(Serialize)]
pub struct PanelItem {
    pub label: PanelItemLabel,
    pub tooltip: String,
    pub id: &'static str,
    pub link: String,
    /// This is a pattern which will be appended to the URL, where `{}` is
    /// replaced by the line number.
    pub update_link_lineno: &'static str,
    pub accel_key: Option<char>,
    pub copyable: bool,
    pub extras: PanelItemExtras,
}

/// A panel item's optional parts.
#[derive(Default, Serialize)]
pub struct PanelItemExtras {
    /// What its copy button copies, if not its link (ex: a file's path).
    pub copy_text: Option<String>,
    /// A link beside it (ex: to the rule giving it its value).
    pub link: Option<PanelItemLink>,
}

/// A link beside a panel item.
#[derive(Serialize)]
pub struct PanelItemLink {
    pub label: String,
    pub tooltip: String,
    pub link: String,
}

#[derive(Serialize)]
pub struct PanelSection {
    pub name: String,
    pub items: Vec<PanelItem>,
    pub raw_items: Vec<String>,
}

/// HTML's text, without its tags (but its entities).
fn strip_tags(html: &str) -> String {
    lazy_static! {
        static ref TAG: regex::Regex = regex::Regex::new(r"<[^>]*>").unwrap();
    }
    TAG.replace_all(html, "")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

/// Text escaped for an HTML attribute's value (or text).
static COPY_ICONS: &str =
    r#"<span class="icon-docs copy-icon"></span><span class="icon-ok tick-icon"></span>"#;

/// A panel item's HTML (see `generate_panel`), as a list item.
fn panel_item(item: &PanelItem) -> F {
    let update_attr = if !item.update_link_lineno.is_empty() {
        format!(
            r#" data-update-link="{}" data-link="{}""#,
            escape_attr(item.update_link_lineno),
            escape_attr(&item.link)
        )
    } else {
        String::new()
    };
    let accel = if let Some(key) = item.accel_key {
        format!(r#" <span class="accel">{}</span>"#, key)
    } else {
        String::new()
    };
    let data_accel = if let Some(key) = item.accel_key {
        format!(r#" data-accel="{key}""#)
    } else {
        String::new()
    };
    let is_link = !item.link.is_empty();
    let copy = if item.copyable {
        if is_link {
            let copy_text = item
                .extras
                .copy_text
                .as_ref()
                .map_or(String::new(), |text| {
                    format!(r#" data-copy="{}""#, escape_html(text))
                });
            format!(
                r#"<button class="copy" title="Copy to clipboard"{}>{}</button>"#,
                copy_text, COPY_ICONS
            )
        } else {
            format!(r#"<span class="icon copy indicator">{}</span>"#, COPY_ICONS)
        }
    } else {
        String::new()
    };
    let tag = if is_link { "a" } else { "button" };
    let href = if is_link {
        format!(r#" href="{}""#, escape_attr(&item.link))
    } else {
        String::new()
    };
    let id_attr = if !item.id.is_empty() {
        format!(r#" id="{}""#, escape_attr(item.id))
    } else {
        String::new()
    };
    // (A link beside it, not in it: links don't nest.)
    let extra = item.extras.link.as_ref().map_or(String::new(), |extra| {
        format!(
            r#"<a class="item-extra" href="{}" title="{}">{}</a>"#,
            escape_html(&extra.link),
            escape_html(&extra.tooltip),
            escape_html(&extra.label)
        )
    });
    F::Seq(vec![
        F::S(if extra.is_empty() {
            "<li>"
        } else {
            r#"<li class="with-extra">"#
        }),
        F::T(format!(
            r#"<{}{}{}{} title="{}" class="icon item"{}>{}{}{}</{}>{}"#,
            tag,
            id_attr,
            href,
            data_accel,
            // (Ex: a file's bug component's, from the tree.)
            escape_attr(&item.tooltip),
            update_attr,
            item.label,
            accel,
            copy,
            tag,
            extra
        )),
        F::S("</li>"),
    ])
}

/// A collapsible group of panel items' HTML (ex: the file's review skills),
/// for a section's raw items: a list item of a `<details>`, collapsed, whose
/// summary is `summary` (with its `tooltip`), and whose list is the items'.
pub fn panel_item_group(summary: &str, tooltip: &str, items: &[PanelItem]) -> String {
    let f = F::Seq(vec![
        F::S(r#"<li class="panel-group">"#),
        F::Indent(vec![
            F::S("<details>"),
            F::Indent(vec![
                F::T(format!(
                    r#"<summary title="{}">{}</summary>"#,
                    escape_attr(tooltip),
                    escape_html(summary)
                )),
                F::S("<ul>"),
                F::Seq(items.iter().map(panel_item).collect()),
                F::S("</ul>"),
            ]),
            F::S("</details>"),
        ]),
        F::S("</li>"),
    ]);
    let mut out = Vec::new();
    let _ = generate_formatted(&mut out, &f, 0);
    // (Without its last newline: raw items are written as lines.)
    String::from_utf8(out)
        .map(|html| html.trim_end().to_string())
        .unwrap_or_default()
}

/// Generate HTML for a panel containing the given sections and write it to the
/// provided writer.  This is expected to be called once per document.
pub fn generate_panel(
    opt: &Options,
    writer: &mut dyn Write,
    sections: &[PanelSection],
    collapsed: bool,
) -> Result<(), &'static str> {
    let sections = sections
        .iter()
        .map(|section| {
            let items = section.items.iter().map(panel_item).collect::<Vec<_>>();

            let raw_items = section
                .raw_items
                .iter()
                .map(|raw_item| F::T(raw_item.to_string()))
                .collect::<Vec<_>>();

            // (A section without a name is its raw items, its heading too; ex:
            // one from a template, see `InfoBoxes::load_dir`.)
            if section.name.is_empty() && section.items.is_empty() {
                return F::Seq(raw_items);
            }

            F::Seq(vec![
                F::T(format!("<h4>{}</h4>", escape_html(&section.name))),
                F::S("<ul>"),
                F::Seq(items),
                F::Seq(raw_items),
                F::S("</ul>"),
            ])
        })
        .collect::<Vec<_>>();

    let f = F::Seq(vec![
        F::S(r#"<div class="panel" id="panel">"#),
        F::Indent(vec![
            F::S(r#"<button id="panel-toggle">"#),
            F::Indent(vec![
                F::T(format!(
                    r#"<span class="navpanel-toggle-icon icon-down-dir{}" aria-hidden="false"></span>"#,
                    if collapsed { "" } else { " expanded" }
                )),
                F::S("Navigation"),
                F::S(r#"<span class="navpanel-other-icons">"#),
                F::T(format!(
                    r#"<a id="open-help" title="Open help page" href="https://firefox-source-docs.mozilla.org/contributing/searchfox.html" target="_blank"><span class="navpanel-icon icon-help-circled" aria-hidden="false"></span></a><a id="show-settings" title="Go to settings page" href="/{}/pages/settings.html"><span class="navpanel-icon icon-cog expanded" aria-hidden="false"></span></a>"#,
                    opt.tree_name
                )),
                F::S(r#"</span>"#),
            ]),
            F::S("</button>"),
            F::T(format!(
                r#"<section id="panel-content" aria-expanded="{}" aria-hidden="{}"{}>"#,
                if collapsed { "false" } else { "true" },
                if collapsed { "true" } else { "false" },
                if collapsed {
                    r#" class="initially-hidden""#
                } else {
                    ""
                }
            )),
            F::Seq(sections),
            F::S("</section>"),
        ]),
        F::S("</div>"),
        // (Docking it as the fancy bar before the page's contents come; see
        // `EarlyLayout` in settings.js.)
        F::T(format!(
            r#"<script src="/{}/static/js/early-layout-panel.js"></script>"#,
            opt.tree_name
        )),
    ]);

    generate_formatted(writer, &f, 0)?;

    Ok(())
}

pub fn generate_svg_preview(writer: &mut dyn Write, url: &str) -> Result<(), &'static str> {
    let f = F::Seq(vec![
        F::S(r#"<div class="svg-preview">"#),
        F::Indent(vec![
            F::S("<h4>SVG Preview (Scaled)</h4>"),
            F::S(
                r#"<input id="svg-preview-background-default" type="radio" name="svg-preview-background" value="default" checked>"#,
            ),
            F::S(r#"<label for="svg-preview-background-default">Default</label>"#),
            F::S(
                r#"<input id="svg-preview-background-checkerboard" type="radio" name="svg-preview-background" value="checkerboard">"#,
            ),
            F::S(r#"<label for="svg-preview-background-checkerboard">Checkerboard</label>"#),
            F::S(
                r#"<input id="svg-preview-background-light" type="radio" name="svg-preview-background" value="light">"#,
            ),
            F::S(r#"<label for="svg-preview-background-light">Light</label>"#),
            F::S(
                r#"<input id="svg-preview-background-dark" type="radio" name="svg-preview-background" value="dark">"#,
            ),
            F::S(r#"<label for="svg-preview-background-dark">Dark</label>"#),
            F::T(format!(r#"<a href="{}">"#, url)),
            F::Indent(vec![F::T(format!(
                r#"<img src="{0}" alt="Preview of {0}"/>"#,
                url
            ))]),
            F::S("</a>"),
        ]),
        F::S("</div>"),
    ]);

    generate_formatted(writer, &f, 0)?;
    Ok(())
}
