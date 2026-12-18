use std::collections::BTreeMap;

use async_trait::async_trait;
use clap::Args;
use serde::Serialize;
use ustr::{Ustr, ustr};

use super::interface::{
    FlattenedKindGroupResults, FlattenedLineSpan, FlattenedPathKindGroupResults,
    FlattenedResultsBundle, FlattenedResultsByFile, PipelineCommand, PipelineValues,
    PresentationKind,
};
use crate::abstract_server::{AbstractServer, Result, ServerError};
use crate::cmd_pipeline::highlight::HIT_CLASS;
use crate::hyperblame::leftovers::Leftovers;
use crate::rendered_docs::escape;

/// Where a name is left as of a revision (see
/// `hyperblame::leftovers::all_name_leftovers`): all of its instances which
/// can be found then (by a grep of the revision for it as a word, then in
/// the files of the commit which renamed it), as the query page's usual
/// results: by path kind, then by what they are (code, comments, strings and
/// plain text, as `PresentationKind::LeftoverCode` and so on), each file's
/// lines as rows of their text at the revision (the name's instances marked,
/// but not highlighted or linked), with the definitions holding them as their
/// contexts ("// found in ..."), and the files and line numbers linking to the
/// revision (`FlattenedResultsByFile::rev`); with a note saying how many of
/// the name's instances there are then (`LeftoversNote`).  The `leftovers:`
/// term's (with `renamed-in:` and `left-at:`), which a review's renames link
/// to when there are too many of a name's to list in the review (see
/// try_review.rs's `leftovers_html`).  (asuth, 2026-12-17: "is it possible
/// for us to basically use the normal query results presentation for
/// text-like results? ... so that the leftover UI doesn't feel like a
/// completely new UI that's in uncanny valley.")
#[derive(Debug, Args)]
pub struct LeftoversArgs {
    /// The name.
    #[clap(value_parser)]
    name: String,

    /// The commit which renamed it (whose files are looked in after the
    /// grep's); the revision looked at, if there's no `--at`.
    #[clap(long, value_parser)]
    renamed_in: Option<String>,

    /// The revision looked at: the renaming commit's, by default, or a later
    /// one (ex: its stack's last patch's); the renaming commit, if there's
    /// no `--renamed-in`.
    #[clap(long, value_parser)]
    at: Option<String>,

    /// The commits of the stack whose leftovers they are, comma-separated:
    /// whether a file is one they touched is the results' "Stack" facet (see
    /// `LeftoversNote::stack_files`).
    #[clap(long, value_parser)]
    stack: Option<String>,
}

#[derive(Debug)]
pub struct LeftoversCommand {
    pub args: LeftoversArgs,
}

/// What a `leftovers:` query's results are (see `LeftoversCommand`), for
/// the note above them (every field present, as the template compares
/// them).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct LeftoversNote {
    pub name: String,
    /// The commit which renamed it, and the revision looked at (as given;
    /// "" if neither was).
    pub renamed_in: String,
    pub at: String,
    /// Whether the history has the name's count as of the revision.
    pub known: bool,
    /// How many instances the history says there are then.
    pub count: i64,
    /// How many of them were found, and in how many files.
    pub found: u32,
    pub file_count: u32,
    /// Whether the query names the stack whose leftovers they are, and how
    /// many of those found are in the files it touched, which are
    /// `stack_files` (for the results' "Stack" facet; see pipeline-server's
    /// `results_file_facets`).
    pub stack: bool,
    pub in_stack: u32,
    #[serde(skip)]
    pub stack_files: std::collections::BTreeSet<Ustr>,
    /// Whether the tree's server has no histories.
    pub unsupported: bool,
}

/// A leftover's kind's (see `LeftoverPlace::kind`) results' kind.
fn presentation_kind(kind: &str) -> PresentationKind {
    match kind {
        "code" => PresentationKind::LeftoverCode,
        "comment" => PresentationKind::LeftoverComments,
        "string" => PresentationKind::LeftoverStrings,
        _ => PresentationKind::LeftoverText,
    }
}

/// `text` as a result's row (as `FlattenedResultsBundle::ingest_html_lines`
/// makes them) of its line `line`, with `name`'s instances as a word marked
/// as hits; and their byte ranges in the line without its leading
/// whitespace (see `FlattenedLineSpan::hits`).
fn leftover_row(line: u32, text: &str, name: &str) -> (String, Vec<(u32, u32)>) {
    let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    let indent = text.len() - text.trim_start().len();
    let mut html = String::new();
    let mut hits = vec![];
    let mut rest = 0;
    if !name.is_empty() {
        for (start, _) in text.match_indices(name) {
            let end = start + name.len();
            if start < rest
                || word(text[..start].chars().next_back())
                || word(text[end..].chars().next())
            {
                continue;
            }
            html.push_str(&escape(&text[rest..start]));
            html.push_str(&format!(
                r#"<mark class="{}">{}</mark>"#,
                HIT_CLASS,
                escape(name)
            ));
            if start >= indent {
                hits.push(((start - indent) as u32, (end - indent) as u32));
            }
            rest = end;
        }
    }
    html.push_str(&escape(&text[rest..]));
    (
        format!(
            "<div role=\"row\" id=\"line-{}\" class=\"source-line-with-number\">\n  <div role=\"cell\" class=\"line-number\" data-line-number=\"{}\"></div>\n  <code role=\"cell\" class=\"source-line\">{}\n</code>\n</div>\n",
            line, line, html
        ),
        hits,
    )
}

/// `leftovers` of `name` as of the revision `at` as results (see
/// `LeftoversCommand`): `path_kind` gives a path's kind, and `path_kinds`
/// the kinds' display order.  Places without a line (whose files' sources
/// didn't tokenize as the history's tokens) are their path kinds' file
/// name matches.  With `stack` (the query named the stack whose leftovers
/// they are), whether each file is one it touched (see
/// `LeftoverPlace::in_stack`).
pub fn leftovers_results(
    name: &str,
    at: &str,
    leftovers: &Leftovers,
    path_kind: &dyn Fn(&str) -> Ustr,
    path_kinds: &[Ustr],
    stack: bool,
) -> FlattenedResultsBundle {
    // (By path kind, then kind, then path.)
    type Files = BTreeMap<String, Vec<FlattenedLineSpan>>;
    let mut groups: BTreeMap<Ustr, (Vec<Ustr>, BTreeMap<PresentationKind, Files>)> =
        BTreeMap::new();
    let mut places: Vec<_> = leftovers.places.iter().collect();
    places.sort_by(|a, b| a.path.cmp(&b.path).then(a.line.cmp(&b.line)));
    for place in places {
        let (file_names, kinds) = groups.entry(path_kind(&place.path)).or_default();
        if place.line == 0 {
            let path = ustr(&place.path);
            if !file_names.contains(&path) {
                file_names.push(path);
            }
            continue;
        }
        let (contents, hits) =
            leftover_row(place.line, place.text.as_deref().unwrap_or_default(), name);
        kinds
            .entry(presentation_kind(&place.kind))
            .or_default()
            .entry(place.path.clone())
            .or_default()
            .push(FlattenedLineSpan {
                key_line: place.line,
                line_range: (place.line, place.line),
                contents,
                context: ustr(place.symbol.as_deref().unwrap_or_default()),
                contextsym: ustr(""),
                hits,
                repeated: false,
                recency: None,
                recency_label: None,
                pp: None,
                ctxtra: vec![],
                locks: vec![],
                facets: None,
                more_hits: vec![],
                captures: vec![],
                syms: vec![],
            });
    }
    let order = |kind: &Ustr| {
        path_kinds
            .iter()
            .position(|known| known == kind)
            .unwrap_or(path_kinds.len())
    };
    let mut path_kind_results: Vec<FlattenedPathKindGroupResults> = groups
        .into_iter()
        .map(
            |(path_kind, (file_names, kinds))| FlattenedPathKindGroupResults {
                path_kind,
                file_names,
                kind_groups: kinds
                    .into_iter()
                    .map(|(kind, files)| FlattenedKindGroupResults {
                        kind,
                        pretty: ustr(""),
                        relation: None,
                        facets: vec![],
                        by_file: files
                            .into_iter()
                            .map(|(path, line_spans)| FlattenedResultsByFile {
                                file: ustr(&path),
                                line_spans,
                                tree: None,
                                rev: Some(ustr(at)),
                            })
                            .collect(),
                    })
                    .collect(),
            },
        )
        .collect();
    path_kind_results.sort_by_key(|group| order(&group.path_kind));
    let file_count = leftovers
        .places
        .iter()
        .map(|place| place.path.as_str())
        .collect::<std::collections::HashSet<_>>()
        .len() as u32;
    FlattenedResultsBundle {
        path_kind_results,
        content_type: "text/html".to_string(),
        limits_hit: vec![],
        text_pattern: None,
        file_recency: BTreeMap::new(),
        token_history: None,
        tally: None,
        relation_excluded: vec![],
        overview: None,
        leftovers: Some(LeftoversNote {
            name: name.to_string(),
            at: at.to_string(),
            known: true,
            count: leftovers.count,
            found: leftovers.found,
            file_count,
            stack,
            in_stack: leftovers
                .places
                .iter()
                .filter(|place| place.in_stack)
                .map(|place| place.count)
                .sum(),
            stack_files: match stack {
                true => leftovers
                    .places
                    .iter()
                    .filter(|place| place.in_stack)
                    .map(|place| ustr(&place.path))
                    .collect(),
                false => Default::default(),
            },
            ..Default::default()
        }),
    }
}

/// No results, with a note saying why (`note`).
fn no_results(note: LeftoversNote) -> FlattenedResultsBundle {
    FlattenedResultsBundle {
        path_kind_results: vec![],
        content_type: "text/html".to_string(),
        limits_hit: vec![],
        text_pattern: None,
        file_recency: BTreeMap::new(),
        token_history: None,
        tally: None,
        relation_excluded: vec![],
        overview: None,
        leftovers: Some(note),
    }
}

#[async_trait]
impl PipelineCommand for LeftoversCommand {
    async fn execute(
        &self,
        server: &(dyn AbstractServer + Send + Sync),
        _input: PipelineValues,
    ) -> Result<PipelineValues> {
        let name = self.args.name.trim();
        let renamed_in = self.args.renamed_in.clone().or(self.args.at.clone());
        let at = self.args.at.clone().or(renamed_in.clone());
        let mut note = LeftoversNote {
            name: name.to_string(),
            renamed_in: renamed_in.clone().unwrap_or_default(),
            at: at.clone().unwrap_or_default(),
            ..Default::default()
        };
        let (Some(renamed_in), Some(at)) = (renamed_in, at) else {
            return Ok(PipelineValues::FlattenedResultsBundle(no_results(note)));
        };
        let stack = self.args.stack.as_deref().filter(|stack| !stack.is_empty());
        let found = match server
            .rename_leftovers(&renamed_in, &at, Some(name), stack)
            .await
        {
            Ok(found) => found,
            Err(ServerError::Unsupported) => {
                note.unsupported = true;
                return Ok(PipelineValues::FlattenedResultsBundle(no_results(note)));
            }
            Err(err) => return Err(err),
        };
        let Some((_, leftovers)) = found.iter().find(|(found, _)| found == name) else {
            return Ok(PipelineValues::FlattenedResultsBundle(no_results(note)));
        };
        let kinds: Vec<Ustr> = server
            .path_kinds()
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        let path_kind = |path: &str| match server.path_facet_info(path).0 {
            kind if kind.is_empty() => ustr("normal"),
            kind => kind,
        };
        // (Whether its files are the stack's, if it's the tree's; see
        // `Leftovers::stack`.)
        let stack = stack.is_some() && leftovers.stack.is_some();
        let mut results = leftovers_results(name, &at, leftovers, &path_kind, &kinds, stack);
        if let Some(results_note) = &mut results.leftovers {
            results_note.renamed_in = note.renamed_in;
        }
        Ok(PipelineValues::FlattenedResultsBundle(results))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hyperblame::leftovers::LeftoverPlace;

    fn place(
        path: &str,
        line: u32,
        kind: &str,
        symbol: Option<&str>,
        text: Option<&str>,
    ) -> LeftoverPlace {
        LeftoverPlace {
            path: path.to_string(),
            line,
            count: 1,
            kind: kind.to_string(),
            symbol: symbol.map(str::to_string),
            text: text.map(str::to_string),
            in_stack: false,
        }
    }

    #[test]
    fn test_leftover_row() {
        let (row, hits) = leftover_row(
            7,
            "  nsPIDOMWindow<T> *w; // nsPIDOMWindowInner & <x>",
            "nsPIDOMWindow",
        );
        assert_eq!(
            row,
            "<div role=\"row\" id=\"line-7\" class=\"source-line-with-number\">\n  <div role=\"cell\" class=\"line-number\" data-line-number=\"7\"></div>\n  <code role=\"cell\" class=\"source-line\">  <mark class=\"query-hit\">nsPIDOMWindow</mark>&lt;T&gt; *w; // nsPIDOMWindowInner &amp; &lt;x&gt;\n</code>\n</div>\n"
        );
        assert_eq!(hits, vec![(0, 13)]);
        let (row, hits) = leftover_row(1, "a_Foo Foo", "Foo");
        assert!(
            row.contains(r#"a_Foo <mark class="query-hit">Foo</mark>"#),
            "{}",
            row
        );
        assert_eq!(hits, vec![(6, 9)]);
    }

    /// The results: by path kind (in the kinds' order), then by what they
    /// are, then by path, their lines in order, at the revision; places
    /// without lines as file name matches.
    #[test]
    fn test_leftovers_results() {
        let leftovers = Leftovers {
            count: 5,
            found: 5,
            places: vec![
                place("dom/base/b.h", 7, "comment", None, Some("// Foo here")),
                place(
                    "dom/base/a.cpp",
                    3,
                    "code",
                    Some("ns::F"),
                    Some("  Foo* f;"),
                ),
                place("README", 0, "text", None, None),
                place("dom/base/a.cpp", 1, "code", None, Some("class Foo;")),
                place(
                    "dom/tests/t.cpp",
                    2,
                    "string",
                    None,
                    Some("#include \"Foo.h\""),
                ),
            ],
            stack: None,
        };
        let path_kind = |path: &str| {
            ustr(if path.contains("/tests/") {
                "test"
            } else {
                "normal"
            })
        };
        let results = leftovers_results(
            "Foo",
            "abc",
            &leftovers,
            &path_kind,
            &[ustr("normal"), ustr("test")],
            false,
        );
        // (A stack's: which of its files the results are in, for the Stack
        // facet, and how many of them there are.)
        let mut stacked = leftovers.clone();
        stacked.places[1].in_stack = true;
        stacked.places[3].in_stack = true;
        let note = leftovers_results("Foo", "abc", &stacked, &path_kind, &[], true)
            .leftovers
            .unwrap();
        assert!(note.stack);
        assert_eq!(note.in_stack, 2);
        assert_eq!(
            note.stack_files.into_iter().collect::<Vec<_>>(),
            vec![ustr("dom/base/a.cpp")]
        );
        assert!(results.leftovers.as_ref().unwrap().stack_files.is_empty());
        let shape: Vec<(String, Vec<String>, Vec<(String, Vec<(String, Vec<u32>)>)>)> = results
            .path_kind_results
            .iter()
            .map(|group| {
                (
                    group.path_kind.to_string(),
                    group
                        .file_names
                        .iter()
                        .map(|path| path.to_string())
                        .collect(),
                    group
                        .kind_groups
                        .iter()
                        .map(|kind_group| {
                            (
                                serde_json::to_value(&kind_group.kind)
                                    .unwrap()
                                    .as_str()
                                    .unwrap()
                                    .to_string(),
                                kind_group
                                    .by_file
                                    .iter()
                                    .map(|file| {
                                        assert_eq!(file.rev, Some(ustr("abc")));
                                        (
                                            file.file.to_string(),
                                            file.line_spans
                                                .iter()
                                                .map(|span| span.key_line)
                                                .collect(),
                                        )
                                    })
                                    .collect(),
                            )
                        })
                        .collect(),
                )
            })
            .collect();
        let s = |text: &str| text.to_string();
        assert_eq!(
            shape,
            vec![
                (
                    s("normal"),
                    vec![s("README")],
                    vec![
                        (s("LeftoverCode"), vec![(s("dom/base/a.cpp"), vec![1, 3])]),
                        (s("LeftoverComments"), vec![(s("dom/base/b.h"), vec![7])]),
                    ]
                ),
                (
                    s("test"),
                    vec![],
                    vec![(s("LeftoverStrings"), vec![(s("dom/tests/t.cpp"), vec![2])])]
                ),
            ]
        );
        let span = &results.path_kind_results[0].kind_groups[0].by_file[0].line_spans[1];
        assert_eq!(span.context.as_str(), "ns::F");
        assert_eq!(span.hits, vec![(0, 3)]);
        assert_eq!(results.content_type, "text/html");
        let note = results.leftovers.unwrap();
        assert_eq!((note.count, note.found, note.file_count), (5, 5, 4));
    }

    /// The query page with `results`.
    fn render(results: serde_json::Value) -> String {
        let null = liquid::model::Value::Nil;
        let globals = liquid::object!({
            "results": liquid::model::to_value(&results).unwrap(),
            "query": "q",
            "interpretation": null.clone(),
            "dwim": null.clone(),
            "preset": "default",
            "preset_terms": "",
            "preset_description": "",
            "tree": "tests",
            "search_tree": "tests",
            "search_url": "/tests/search",
            "query_search": true,
            "search_rev": "",
            "search_push": "",
            "try_push": "",
            "try_base": "",
            "logs": null.clone(),
            "debug": false,
            "SYM_INFO_STR": "{}",
            // (As the pipeline-server's `results_file_facets` has them, each
            // file's.)
            "file_facets": liquid::model::to_value(&serde_json::json!({
                "files": {
                    "dom/a.cpp": { "facets": "{}", "groups": "{}" },
                    "dom/b.h": { "facets": "{}", "groups": "{}" },
                },
                "facets": [],
                "lenses": [],
                "overview": null,
            }))
            .unwrap(),
            "corrections": liquid::model::Value::Array(vec![]),
        });
        crate::templating::builder::build_and_parse_query_results()
            .render(&globals)
            .unwrap()
    }

    /// The results as the query page has them (after the pipeline-server's
    /// `inline_contexts` and `link_line_numbers`): the note, the kinds'
    /// headings, the files linked at the revision, and the contexts; and the
    /// notes without results.
    #[test]
    fn test_render() {
        let leftovers = Leftovers {
            count: 3,
            found: 2,
            places: vec![
                place("dom/a.cpp", 3, "code", Some("ns::F"), Some("Foo* f;")),
                place("dom/b.h", 1, "comment", None, Some("// Foo")),
            ],
            stack: None,
        };
        let mut results = leftovers_results(
            "Foo",
            &"b".repeat(40),
            &leftovers,
            &|_| ustr("normal"),
            &[ustr("normal")],
            false,
        );
        results.leftovers.as_mut().unwrap().renamed_in = "a".repeat(40);
        results.inline_contexts();
        results.link_line_numbers("tests", None, &|_, _| None);
        let html = render(serde_json::json!({ "FlattenedResultsBundle": results }));
        assert!(
            html.contains("Where <code>Foo</code> is left as of"),
            "{}",
            html
        );
        assert!(html.contains("2 found, in 2 files"), "{}", html);
        assert!(
            html.contains("the others aren't in the files looked at"),
            "{}",
            html
        );
        assert!(html.contains(">Code</span>"), "{}", html);
        assert!(html.contains(">Comments</span>"), "{}", html);
        let rev = "b".repeat(40);
        assert!(
            html.contains(&format!(r#"<a role="cell" class="query-line-number" href="/tests/rev/{}/dom/a.cpp#3">3</a>"#, rev)),
            "{}",
            html
        );
        assert!(
            html.contains(&format!(
                r#"<a href="/tests/rev/{}/dom/a.cpp">a.cpp</a>"#,
                rev
            )),
            "{}",
            html
        );
        assert!(
            html.contains(r#"<mark class="query-hit">Foo</mark>* f; <span class="result-context">// found in <code>ns::F</code></span>"#),
            "{}",
            html
        );
        // (A count the history doesn't have.)
        let unknown = no_results(LeftoversNote {
            name: "Foo".to_string(),
            renamed_in: "a".repeat(40),
            at: "a".repeat(40),
            ..Default::default()
        });
        let html = render(serde_json::json!({ "FlattenedResultsBundle": unknown }));
        assert!(html.contains("doesn't say how many instances"), "{}", html);
        // (No revision.)
        let none = no_results(LeftoversNote {
            name: "Foo".to_string(),
            ..Default::default()
        });
        let html = render(serde_json::json!({ "FlattenedResultsBundle": none }));
        assert!(html.contains("needs a revision"), "{}", html);
    }
}
