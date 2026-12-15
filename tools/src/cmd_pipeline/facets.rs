//! Faceting of results, which groups them hierarchically by some aspect of
//! them (ex: the directories of their paths) when there are usefully sized
//! groups; see `ResultFacetRoot`.  Used by the "compile-results" pipeline
//! command for `/query/` results, and by the `/explore/` pages and interdiff
//! summaries (see `format::explore_facets`), whose files `file_facets`
//! facets for facet_bar.liquid and facets.js, as for `/query/`'s results;
//! and client-side diagrams' nodes (see `graph_facets`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use ustr::{Ustr, ustr};

use super::interface::{ResultFacetGroup, ResultFacetKind, ResultFacetRoot};
use super::recency_html::sparkline;
use crate::file_format::recency::{LAST_CHANGED, LAST_CHANGED_UNKNOWN, Recency};
use crate::file_format::repo_data_ingestion::ALL_PLATFORMS;
use crate::tree_sitter_support::preprocessor::{is_c_family, joined_condition};

/// Faceting support logic; the ResultFacetKind bakes in rules.
pub struct MaybeFacetRoot {
    pub kind: ResultFacetKind,
    pub root: MaybeFacetGroup,
}

impl MaybeFacetRoot {
    pub fn new(kind: ResultFacetKind) -> MaybeFacetRoot {
        MaybeFacetRoot {
            kind,
            root: MaybeFacetGroup::default(),
        }
    }

    /// Place the value within a fully built-out hierarchy.  We don't do dynamic
    /// hierarchy creation as things collide; instead we just create it all and
    /// then collapse it out of existence during the `compile` phase.
    pub fn place_item(&mut self, mut pieces: Vec<Ustr>, value: Ustr) {
        pieces.reverse();
        self.root.place_item(pieces, value);
    }

    /// Determine whether there's enough variety that faceting is appropriate,
    /// and if so, return a fully populated `ResultFacetRoot` according to the
    /// rules for this root's `ResultFacetKind`.
    ///
    /// The general algorithm here is:
    /// - Determine if each `MaybeFacetGroup` is "sole" (just one group),
    ///   "clumped" (has multiple sub-groups that meet the clump threshold),
    ///   "clump-able" (has one sub-group that meets the clump threshold and the
    ///   other groups can be clumped into an "Other" catch-all, if allowed)
    ///   or "sparse" (has sub-groups that don't meet the clump threshold).
    /// - A "sole" group that has a "sole" child gets merged with the child.
    ///   This happens for path-based faceting where multiple directory segments
    ///   may be shared in common with no deviation.
    /// -
    pub fn compile(self) -> Option<ResultFacetRoot> {
        if self.root.count == 0 {
            return None;
        }

        let (label, clump_thresh, other) = match self.kind {
            ResultFacetKind::SymbolByRelation => ("Relation".to_string(), 0, None),
            ResultFacetKind::PathByPath => ("Path".to_string(), 3, Some("*".to_string())),
            ResultFacetKind::PathByKind => ("Path kind".to_string(), 0, None),
            ResultFacetKind::PathBySubsystem => ("Subsystem".to_string(), 0, None),
            ResultFacetKind::PathByType => ("Type".to_string(), 0, None),
            ResultFacetKind::PathByPlatform => ("Platforms".to_string(), 0, None),
        };
        let (compiled, breadth) = self.root.compile("".to_string(), clump_thresh, other);
        if breadth > 1 {
            Some(ResultFacetRoot {
                label,
                kind: self.kind,
                groups: compiled.nested_groups,
            })
        } else {
            None
        }
    }
}

#[derive(Default)]
pub struct MaybeFacetGroup {
    pub nested_groups: BTreeMap<Ustr, MaybeFacetGroup>,
    pub values: Vec<Ustr>,
    /// Count of the values stored in this group in `values` and any nested
    /// groups.  This value will always be at least 1.
    pub count: u32,
}

impl MaybeFacetGroup {
    pub fn place_item(&mut self, mut reversed_pieces: Vec<Ustr>, value: Ustr) {
        self.count += 1;
        if let Some(next_piece) = reversed_pieces.pop() {
            self.nested_groups
                .entry(next_piece)
                .or_default()
                .place_item(reversed_pieces, value);
        } else {
            self.values.push(value);
        }
    }

    pub fn flatten(mut self) -> Vec<Ustr> {
        for subgroup in self.nested_groups.into_values() {
            let mut sub_flattened = subgroup.flatten();
            self.values.append(&mut sub_flattened);
        }

        self.values
    }

    /// Compiles the current group, returning the compiled result and the
    /// maximum number of nested groups known in the returned sub-tree which
    /// we're going to call the breadth.
    pub fn compile(
        mut self,
        prefix: String,
        clump_thresh: u32,
        other: Option<String>,
    ) -> (ResultFacetGroup, u32) {
        if self.nested_groups.is_empty() {
            // No sub-groups means we are a leaf node and should return as-is.
            return (
                ResultFacetGroup {
                    label: prefix,
                    values: self.values,
                    nested_groups: vec![],
                    count: self.count,
                },
                1,
            );
        } else if self.nested_groups.len() == 1 {
            let (sole_name, sole_group) = self.nested_groups.into_iter().next().unwrap();
            let (mut sole_compiled, breadth) = sole_group.compile(
                prefix.clone() + sole_name.as_str(),
                clump_thresh,
                other.clone(),
            );

            if self.values.is_empty() {
                // Collapse us into the nested group
                return (sole_compiled, breadth);
            }

            // We have values of our own and so we either want to fold the nested
            // group's contents into our own or retain our group and it as a
            // nested group.
            if breadth > 1 {
                // There's a tree somewhere down there, so just nest.
                return (
                    ResultFacetGroup {
                        label: prefix,
                        values: self.values,
                        nested_groups: vec![sole_compiled],
                        count: self.count,
                    },
                    breadth,
                );
            } else {
                // There's no tree below us, so fold its contents into us.  Note
                // that inductively according to this heuristic, we know the
                // sole_compiled will have no nested_groups and instead only
                // values.
                self.values.append(&mut sole_compiled.values);
                return (
                    ResultFacetGroup {
                        label: prefix,
                        values: self.values,
                        nested_groups: vec![],
                        count: self.count,
                    },
                    1,
                );
            }
        }

        // So there must be multiple nested_groups; the question is now how many
        // meet our clump criteria.
        let mut clump_hit_count: u32 = 0;
        let mut clump_miss_count: u32 = 0;

        for group in self.nested_groups.values() {
            if group.count >= clump_thresh {
                clump_hit_count += 1;
            } else {
                clump_miss_count += 1;
            }
        }

        if clump_hit_count >= 2 || (clump_hit_count >= 1 && other.is_some()) {
            let mut nested_groups = vec![];
            let mut breadth: u32;

            // Yes, we're going to materialize this group and some sub-groups.
            if let Some(other_label) = other.as_ref().filter(|_| clump_miss_count > 0) {
                let mut other_group = ResultFacetGroup {
                    label: prefix.clone() + other_label.as_str(),
                    values: vec![],
                    nested_groups: vec![],
                    count: 0,
                };
                breadth = clump_hit_count + 1;

                for (name, group) in self.nested_groups {
                    if group.count >= clump_thresh {
                        let (sub_compiled, sub_breadth) = group.compile(
                            prefix.clone() + name.as_str(),
                            clump_thresh,
                            other.clone(),
                        );
                        nested_groups.push(sub_compiled);
                        if sub_breadth > breadth {
                            breadth = sub_breadth;
                        }
                    } else {
                        other_group.count += group.count;
                        let mut sub_flattened = group.flatten();
                        other_group.values.append(&mut sub_flattened);
                    }
                }
                nested_groups.push(other_group);
            } else {
                breadth = self.nested_groups.len() as u32;
                // We don't need to worry about building up an "other" group.
                for (name, group) in self.nested_groups {
                    let (sub_compiled, sub_breadth) =
                        group.compile(prefix.clone() + name.as_str(), clump_thresh, other.clone());
                    nested_groups.push(sub_compiled);
                    if sub_breadth > breadth {
                        breadth = sub_breadth;
                    }
                }
            }

            (
                ResultFacetGroup {
                    label: prefix,
                    values: self.values,
                    nested_groups,
                    count: self.count,
                },
                breadth,
            )
        } else {
            // We're not going to materialize this group; just fold everything
            // in to ourselves.
            for subgroup in self.nested_groups.into_values() {
                let mut sub_flattened = subgroup.flatten();
                self.values.append(&mut sub_flattened);
            }

            (
                ResultFacetGroup {
                    label: prefix,
                    values: self.values,
                    nested_groups: vec![],
                    count: self.count,
                },
                1,
            )
        }
    }
}

/// A facet of a list of files (see `file_facets`), for facet_bar.liquid: its
/// key (as facets.js and URLs name it), label, and values, whether any of them
/// have nested values, and how many of them are elided (see `FacetView::new`).
/// And links beside its label, if any (ex: a diagram's queries without its
/// linked trees; see `graph_facets`).  And whether its values' clicks show
/// or leave out their items, as checkboxes (`toggles`), rather than showing
/// only them, and which it leaves out at first (`default_excluded`), unless
/// the page's URL says otherwise (ex: `/query/`'s results' relations; see
/// facets.js).  And whether it's collapsed at first, behind its label, with
/// all of its values in their order (`collapsed`; see `FacetView::collapsed`).
#[derive(Serialize)]
pub struct FacetView {
    pub key: &'static str,
    pub label: String,
    pub values: Vec<FacetValueView>,
    pub nested: bool,
    pub more: u32,
    pub actions: Vec<FacetAction>,
    pub toggles: bool,
    pub default_excluded: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub collapsed: bool,
    /// Whether its values are of the items' parts, rather than of the items
    /// (ex: a review's Rename-only hunks facet's, of its files' hunks; see
    /// `try_review::view_facets`): their counts are of parts, and a part is
    /// left out only once all of its values are (see facets.js's
    /// `data-parts`).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub parts: bool,
}

/// A link beside a facet's label (see `FacetView::actions`): its text, its
/// tooltip, and where it goes.
#[derive(Serialize)]
pub struct FacetAction {
    pub name: String,
    pub title: String,
    pub href: String,
}

/// How many of a facet's values show at first, and at most at each level of
/// a hierarchical facet's (counting the button showing the level's others).
const FACET_SHOWN: usize = 10;

impl FacetView {
    /// The facet, with which of its values show at first: at each level, if
    /// it has more than `FACET_SHOWN`, the biggest (by count) but one, in
    /// their order, with the others elided (behind a button showing them);
    /// and the nested values of the biggest values, biggest first, as long as
    /// the values showing stay within `FACET_SHOWN` (with the biggest of a
    /// value's nested values, if they don't all fit, but at least two; and
    /// not those of smaller values if the biggest's don't fit), since a facet
    /// is for narrowing results down a step at a time, and a long list of
    /// values, nested in others, isn't.
    pub fn new(key: &'static str, label: String, values: Vec<FacetValueView>) -> FacetView {
        FacetView::with_expanded(key, label, values, &[])
    }

    /// A facet collapsed at first, behind its label (which shows how many
    /// values it has), with all of its values, in their order, none elided:
    /// ex: a review's Patch facet, whose values are its patches' labels,
    /// which would take up much of the bar, and are in their stack's order
    /// (see `try_review::view_facets`).
    pub fn collapsed(key: &'static str, label: String, values: Vec<FacetValueView>) -> FacetView {
        let nested = values.iter().any(|value| !value.values.is_empty());
        FacetView {
            key,
            label,
            values,
            nested,
            more: 0,
            actions: vec![],
            toggles: false,
            default_excluded: vec![],
            collapsed: true,
            parts: false,
        }
    }

    /// `FacetView::new`, but with the nested values of the values named by
    /// `expanded` (with or without their final "/", ex: "Core" for "Core/")
    /// showing at first whatever their number, and those values and their
    /// ancestors too (see `FacetsConfig::expanded_subsystems`).
    pub fn with_expanded(
        key: &'static str,
        label: String,
        mut values: Vec<FacetValueView>,
        expanded: &[String],
    ) -> FacetView {
        fn elide_all(values: &mut [FacetValueView]) {
            for value in values.iter_mut() {
                value.more = elide(&mut value.values, FACET_SHOWN).1;
                elide_all(&mut value.values);
            }
        }
        let (mut showing, more) = elide(&mut values, FACET_SHOWN);
        elide_all(&mut values);

        // The values to expand whatever their number, and their ancestors,
        // whose nested values count as showing.  Returns whether any are in
        // `values`.
        fn expand_named(
            values: &mut [FacetValueView],
            expanded: &[String],
            showing: &mut usize,
        ) -> bool {
            let mut any = false;
            for value in values.iter_mut() {
                let named = expanded
                    .iter()
                    .any(|name| name.trim_end_matches('/') == value.value.trim_end_matches('/'));
                let below = expand_named(&mut value.values, expanded, showing);
                if (named || below) && !value.values.is_empty() {
                    value.elided = false;
                    value.expanded = true;
                    let elided = value.values.iter().filter(|nested| nested.elided).count();
                    *showing += value.values.len() - elided + usize::from(elided > 0);
                    any = true;
                }
            }
            any
        }
        expand_named(&mut values, expanded, &mut showing);

        // The values showing with nested values which aren't expanded yet (in
        // those which are), as their indices at each level, which are expanded
        // biggest first if theirs fit.
        fn candidates(values: &[FacetValueView], at: &[usize], into: &mut Vec<Vec<usize>>) {
            for (i, value) in values.iter().enumerate() {
                if value.elided || value.values.is_empty() {
                    continue;
                }
                let at = [at, &[i]].concat();
                if value.expanded {
                    candidates(&value.values, &at, into);
                } else {
                    into.push(at);
                }
            }
        }
        fn node<'v>(values: &'v mut [FacetValueView], at: &[usize]) -> &'v mut FacetValueView {
            let (first, rest) = at.split_first().unwrap();
            rest.iter()
                .fold(&mut values[*first], |value, i| &mut value.values[*i])
        }
        let mut pending = vec![];
        candidates(&values, &[], &mut pending);
        while !pending.is_empty() {
            let biggest = (0..pending.len())
                .max_by_key(|i| {
                    let count = node(&mut values, &pending[*i]).count;
                    (count, std::cmp::Reverse(*i))
                })
                .unwrap();
            let at = pending.remove(biggest);
            let room = FACET_SHOWN.saturating_sub(showing);
            let value = node(&mut values, &at);
            if room < value.values.len().min(3) {
                break;
            }
            for nested in value.values.iter_mut() {
                nested.elided = false;
            }
            let (shown, more) = elide(&mut value.values, room);
            value.more = more;
            value.expanded = true;
            showing += shown;
            let mut nested = vec![];
            candidates(&value.values, &at, &mut nested);
            pending.extend(nested);
        }
        let nested = values.iter().any(|value| !value.values.is_empty());
        FacetView {
            key,
            label,
            values,
            nested,
            more,
            actions: vec![],
            toggles: false,
            default_excluded: vec![],
            collapsed: false,
            parts: false,
        }
    }
}

/// Facets which another server serialized (ex: a remote server's explore
/// page's), arranged here (see `FacetView::with_expanded`), since servers of
/// other versions may arrange them differently, or not say how at all.
/// Facets of unknown kinds are left as they are.
pub fn rearranged_facets(facets: &Value, expanded_subsystems: &[String]) -> Value {
    #[derive(Deserialize)]
    struct Facet {
        key: String,
        label: String,
        #[serde(default)]
        values: Vec<FacetValueView>,
    }
    fn reset(values: &mut [FacetValueView]) {
        for value in values {
            value.elided = false;
            value.expanded = false;
            value.more = 0;
            reset(&mut value.values);
        }
    }
    let Some(list) = facets.as_array() else {
        return facets.clone();
    };
    let arranged = list.iter().map(|facet| {
        let Ok(Facet {
            key,
            label,
            mut values,
        }) = serde_json::from_value::<Facet>(facet.clone())
        else {
            return facet.clone();
        };
        let key: &'static str = match key.as_str() {
            "kind" => "kind",
            "subsystem" => "subsystem",
            "dir" => "dir",
            "recency" => "recency",
            "pp" => "pp",
            "ctxtra" => "ctxtra",
            _ => return facet.clone(),
        };
        reset(&mut values);
        let expanded: &[String] = if key == "subsystem" {
            expanded_subsystems
        } else {
            &[]
        };
        serde_json::to_value(FacetView::with_expanded(key, label, values, expanded))
            .unwrap_or_else(|_| facet.clone())
    });
    Value::Array(arranged.collect())
}

/// Elide all but `limit` of `values`, if there are more: the biggest ones but
/// one (in their order), and a button for the others.  Returns how many show
/// (counting the button) and how many are elided.
fn elide(values: &mut [FacetValueView], limit: usize) -> (usize, u32) {
    if values.len() <= limit {
        return (values.len(), 0);
    }
    let mut by_count: Vec<usize> = (0..values.len()).collect();
    by_count.sort_by_key(|i| std::cmp::Reverse(values[*i].count));
    let shown = limit.saturating_sub(1).max(1);
    for i in &by_count[shown..] {
        values[*i].elided = true;
    }
    (shown + 1, (values.len() - shown) as u32)
}

/// A value of a facet (see `ResultFacetGroup`): its identity (its group's
/// label, ex: "dom/base/"), its name relative to its parent's (ex: "base/") and
/// a description, how many files it has, and its nested values.  And whether
/// it shows at first (see `FacetView::new`), and its nested values, and how
/// many of those are elided.  (Deserialized by `rearranged_facets`, from
/// servers which may not have all of the fields.)
#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub struct FacetValueView {
    pub value: String,
    pub name: String,
    pub title: String,
    pub count: u32,
    pub values: Vec<FacetValueView>,
    /// A sparkline of the value's history digests (see `last_changed_facet`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sparkline: Option<String>,
    pub elided: bool,
    pub expanded: bool,
    pub more: u32,
}

/// A file to facet (see `file_facets`): its path, its path kind and whether
/// that's the indexed revision's (rather than guessed from its path), and its
/// subsystem (ex: "Firefox/Sidebar"), and the platform families whose builds
/// analyzed or packaged it (see `AbstractServer::path_platforms`:
/// `[ALL_PLATFORMS]` if all of them did, none if there's no platform data).
pub struct FacetFile {
    pub path: String,
    pub kind: Ustr,
    pub known: bool,
    pub subsystem: Option<Ustr>,
    pub platforms: Vec<Ustr>,
}

/// The "Platforms" facet's value of a file with no platform data (see
/// `FacetFile::platforms`); every platform's files' is `ALL_PLATFORMS`'s, and
/// others' are their families, joined by "+" (ex: "android+ios").
pub const NO_PLATFORM_DATA: &str = "unknown";

/// facets.js's data for a file (see facet_bar.liquid), as JSON: the values of
/// each facet it's in (with their ancestors), and its group (a sort key and a
/// name) for each way of grouping files.  And a title for its link (ex: its
/// subsystem).
#[derive(Default, Serialize)]
pub struct FileFacetData {
    pub facets: String,
    pub groups: String,
    pub title: String,
}

/// A tree's path kinds' keys and names (see per-file-info.toml), in their
/// display order.
pub struct PathKinds(pub Vec<(Ustr, Ustr)>);

impl PathKinds {
    /// The kind's place in the display order (after the tree's kinds if it's
    /// not one of them).
    pub fn order(&self, kind: &str) -> usize {
        self.0
            .iter()
            .position(|(key, _)| *key == kind)
            .unwrap_or(self.0.len())
    }

    pub fn name(&self, kind: &str) -> String {
        self.0
            .iter()
            .find(|(key, _)| *key == kind)
            .map_or_else(|| "Files".to_string(), |(_, name)| name.to_string())
    }
}

/// The subsystem facet's value for files without subsystems.
pub const UNKNOWN_SUBSYSTEM: &str = "?";

/// A file's type, for the type facet (see `file_facets`): a name for people
/// (ex: "C/C++" for .cpp, .h and .mm files, or "Other"), and its extension
/// (ex: ".cpp"), or its name if it has none (ex: "Makefile").
pub fn file_type(path: &str) -> (&'static str, String) {
    let name = path.rsplit('/').next().unwrap_or(path);
    let ext = match name.rfind('.') {
        Some(at) if at > 0 => &name[at + 1..],
        _ => "",
    };
    let type_name = match ext.to_ascii_lowercase().as_str() {
        "c" | "cc" | "cpp" | "cxx" | "h" | "hh" | "hpp" | "hxx" | "inc" | "m" | "mm" => "C/C++",
        "js" | "jsm" | "mjs" | "cjs" | "sjs" | "jsx" => "JavaScript",
        "ts" | "mts" | "cts" | "tsx" => "TypeScript",
        "json" => "JSON",
        "rs" => "Rust",
        "py" | "pyi" => "Python",
        "java" => "Java",
        "kt" | "kts" => "Kotlin",
        "idl" | "webidl" | "ipdl" | "ipdlh" | "aidl" => "IDL",
        "html" | "htm" | "xhtml" | "xht" | "xml" | "xul" | "svg" => "HTML/XML",
        "css" | "scss" | "less" => "CSS",
        "ftl" | "properties" | "dtd" => "Localization",
        "build" | "mozbuild" | "configure" | "mk" | "gn" | "gni" | "cmake" => "Build",
        "toml" => "TOML",
        "yml" | "yaml" => "YAML",
        "ini" => "INI",
        "sh" | "bash" => "Shell",
        "md" | "rst" | "txt" => "Text",
        "" if name == "Makefile" || name.starts_with("Makefile.") => "Build",
        _ => match crate::languages::select_formatting(path) {
            crate::languages::FormatAs::Binary => "Binary",
            _ => "Other",
        },
    };
    let piece = match ext {
        "" => name.to_string(),
        ext => format!(".{}", ext),
    };
    (type_name, piece)
}

/// A file's values in a type facet, from the top, with their names: its type
/// (ex: `("C/C++:", "C/C++")`), then its extension in that (ex: `("C/C++:.cpp",
/// ".cpp")`); see `file_type`.  For the facets of paths of values (the
/// lock-held views', crash sets' and diagrams'), as `file_facets`' type facet
/// has them.
pub fn type_value_path(path: &str) -> Vec<(String, String)> {
    let (type_name, extension) = file_type(path);
    vec![
        (format!("{}:", type_name), type_name.to_string()),
        (format!("{}:{}", type_name, extension), extension),
    ]
}

/// Whether a type facet of `type_value_path`s would have more than one value
/// (by their extensions), without which it's left out, as facets with one
/// value are.
pub fn type_values_split<'a>(values: impl IntoIterator<Item = &'a str>) -> bool {
    values
        .into_iter()
        .filter(|value| !value.ends_with(':'))
        .collect::<HashSet<_>>()
        .len()
        > 1
}

/// The "Last changed" facet of results' lines, by their history digests (see
/// `file_format::recency`), if any have them: its values (newest first, then
/// "unknown"), with how many files have lines in each and a sparkline of their
/// lines' digests, and the values of each file's lines, by path.
pub fn last_changed_facet<'a>(
    lines: impl IntoIterator<Item = (&'a str, Option<&'a Recency>)>,
) -> Option<(FacetView, HashMap<String, Vec<String>>)> {
    let mut any = false;
    let mut by_value: HashMap<&'static str, (HashSet<&str>, Recency)> = HashMap::new();
    let mut file_values: HashMap<String, BTreeSet<&'static str>> = HashMap::new();
    for (path, recency) in lines {
        any |= recency.is_some();
        let value = Recency::last_changed(recency);
        let (paths, total) = by_value.entry(value).or_default();
        paths.insert(path);
        if let Some(recency) = recency {
            total.accumulate(recency);
        }
        file_values
            .entry(path.to_string())
            .or_default()
            .insert(value);
    }
    if !any {
        return None;
    }
    let values = LAST_CHANGED
        .iter()
        .map(|(key, name, title, _)| (*key, *name, *title))
        .chain([LAST_CHANGED_UNKNOWN])
        .filter_map(|(key, name, title)| {
            let (paths, total) = by_value.get(key)?;
            Some(FacetValueView {
                value: key.to_string(),
                name: name.to_string(),
                title: title.to_string(),
                count: paths.len() as u32,
                values: vec![],
                sparkline: (!total.is_empty()).then(|| sparkline(total)),
                ..Default::default()
            })
        })
        .collect();
    let file_values = file_values
        .into_iter()
        .map(|(path, values)| (path, values.into_iter().map(String::from).collect()))
        .collect();
    Some((
        FacetView::new("recency", "Last changed".to_string(), values),
        file_values,
    ))
}

/// The "Preprocessor" facet's value for lines in no preprocessor conditionals
/// (or in languages without them).
pub const PP_NONE: &str = "";
/// The "Preprocessor" facet's value for lines whose conditionals aren't known:
/// C-family files' textual occurrences.
pub const PP_UNKNOWN: &str = "?";
/// How many conditions the "Preprocessor" facet shows at its top level, and
/// in each condition, before folding the rest into an "other" value.
const PP_SHOWN: [usize; 2] = [10, 5];

/// The "Preprocessor" facet of results' lines, by the preprocessor
/// conditionals' branches they're in (see `FlattenedLineSpan::pp`): for each
/// line, the conditions of its stack's prefixes (ex: "defined(XP_WIN)" and
/// "defined(XP_WIN)\ndefined(DEBUG)", the values in it), up to the most
/// common few at each level (see `PP_SHOWN`), and the rest's "other" value
/// (ex: "defined(XP_WIN)\n*"), or `PP_NONE` or `PP_UNKNOWN`.
pub struct PpFacet {
    pub view: FacetView,
    /// The values shown, which aren't folded into their levels' "other"s.
    shown: HashSet<String>,
}

impl PpFacet {
    /// The facet, if any of the lines (paths and stacks, with None for
    /// unknown) are in conditionals: its values (lines in none first, then
    /// the conditions with lines in the most files, and the other conditions,
    /// and lines in unknown ones), with how many files have lines in each, and
    /// the values of each file's lines, by path.
    pub fn new<'a>(
        lines: impl IntoIterator<Item = (&'a str, Option<&'a [String]>)>,
    ) -> Option<(PpFacet, HashMap<String, Vec<String>>)> {
        let lines: Vec<(&str, Option<&[String]>)> = lines.into_iter().collect();
        if !lines
            .iter()
            .any(|(_, pp)| pp.is_some_and(|pp| !pp.is_empty()))
        {
            return None;
        }
        // The files with lines in each value, and the values in each.
        let mut paths: HashMap<String, HashSet<&str>> = HashMap::new();
        let mut nested: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (path, pp) in &lines {
            let mut parent = String::new();
            for value in all_pp_values(path, *pp) {
                paths.entry(value.clone()).or_default().insert(path);
                nested.entry(parent).or_default().insert(value.clone());
                parent = value;
            }
        }
        let mut shown = HashSet::new();
        let values = pp_views(&String::new(), 0, &paths, &nested, &mut shown);
        let facet = PpFacet {
            view: FacetView::new("pp", "Preprocessor".to_string(), values),
            shown,
        };
        let mut file_values: HashMap<String, BTreeSet<String>> = HashMap::new();
        for (path, pp) in &lines {
            file_values
                .entry(path.to_string())
                .or_default()
                .extend(facet.line_values(path, *pp));
        }
        let file_values = file_values
            .into_iter()
            .map(|(path, values)| (path, values.into_iter().collect()))
            .collect();
        Some((facet, file_values))
    }

    /// A line's values (see `PpFacet`).
    pub fn line_values(&self, path: &str, pp: Option<&[String]>) -> Vec<String> {
        let mut values = vec![];
        for value in all_pp_values(path, pp) {
            if self.shown.contains(&value) {
                values.push(value);
                continue;
            }
            let other = match value.rsplit_once('\n') {
                Some((parent, _)) => format!("{}\n*", parent),
                None => "*".to_string(),
            };
            values.push(other);
            break;
        }
        values
    }
}

/// A line's values of the "Preprocessor" facet without any folded into
/// "other"s (see `PpFacet`).
fn all_pp_values(path: &str, pp: Option<&[String]>) -> Vec<String> {
    match pp {
        None if is_c_family(path) => vec![PP_UNKNOWN.to_string()],
        None | Some([]) => vec![PP_NONE.to_string()],
        Some(stack) => (1..=stack.len()).map(|n| stack[..n].join("\n")).collect(),
    }
}

/// The views of the "Preprocessor" facet's values in `parent` (see
/// `PpFacet::new`), noting those shown.
fn pp_views(
    parent: &String,
    depth: usize,
    paths: &HashMap<String, HashSet<&str>>,
    nested: &BTreeMap<String, BTreeSet<String>>,
    shown: &mut HashSet<String>,
) -> Vec<FacetValueView> {
    let Some(values) = nested.get(parent) else {
        return vec![];
    };
    let count = |value: &String| paths[value].len() as u32;
    let mut conditions: Vec<&String> = values
        .iter()
        .filter(|value| *value != PP_NONE && *value != PP_UNKNOWN)
        .collect();
    conditions.sort_by_key(|value| std::cmp::Reverse(count(value)));
    let limit = PP_SHOWN[depth.min(PP_SHOWN.len() - 1)];
    // (Not an "other" of just one condition.)
    let folded = if conditions.len() > limit + 1 {
        conditions.split_off(limit)
    } else {
        vec![]
    };
    let condition = |value: &str| {
        let stack: Vec<String> = value.split('\n').map(str::to_string).collect();
        joined_condition(&stack)
    };
    let mut views = vec![];
    if values.contains(PP_NONE) {
        shown.insert(PP_NONE.to_string());
        views.push(FacetValueView {
            value: PP_NONE.to_string(),
            name: "Not conditional".to_string(),
            title: "Lines in no preprocessor conditionals (but include guards)".to_string(),
            count: count(&PP_NONE.to_string()),
            values: vec![],
            sparkline: None,
            ..Default::default()
        });
    }
    for value in conditions {
        shown.insert(value.clone());
        let name = value.rsplit('\n').next().unwrap_or(value);
        views.push(FacetValueView {
            value: value.clone(),
            name: truncated(name, 60),
            title: format!("#if {}", condition(value)),
            count: count(value),
            values: pp_views(value, depth + 1, paths, nested, shown),
            sparkline: None,
            ..Default::default()
        });
    }
    if !folded.is_empty() {
        let files: HashSet<&str> = folded
            .iter()
            .flat_map(|value| paths[*value].iter().copied())
            .collect();
        views.push(FacetValueView {
            value: if parent.is_empty() {
                "*".to_string()
            } else {
                format!("{}\n*", parent)
            },
            name: "other".to_string(),
            title: if parent.is_empty() {
                "The other preprocessor conditions".to_string()
            } else {
                format!("The other conditions in #if {}", condition(parent))
            },
            count: files.len() as u32,
            values: vec![],
            sparkline: None,
            ..Default::default()
        });
    }
    if values.contains(PP_UNKNOWN) {
        shown.insert(PP_UNKNOWN.to_string());
        views.push(FacetValueView {
            value: PP_UNKNOWN.to_string(),
            name: "Unknown".to_string(),
            title: "Textual occurrences in C-family files, whose conditionals aren't known"
                .to_string(),
            count: count(&PP_UNKNOWN.to_string()),
            values: vec![],
            sparkline: None,
            ..Default::default()
        });
    }
    views
}

/// How many places the "Placement" facet shows at its top level, and in each
/// place, before folding the rest into an "other" value.
const CTXTRA_SHOWN: [usize; 2] = [10, 8];

/// The "Placement" facet of results' lines, by where they are in their
/// contexts beyond their context symbols (see `FlattenedLineSpan::ctxtra`,
/// ex: a task's `fetches › toolchain`): for each line, its keys' prefixes
/// (ex: "fetches" and "fetches\ntoolchain", the values in it), up to the most
/// common few at each level, and the rest's "other" value (ex:
/// "fetches\n*"), or "" for lines without any.
pub struct CtxtraFacet {
    pub view: FacetView,
    shown: HashSet<String>,
}

/// What a hierarchical facet of lines' keys (see `CtxtraFacet`) is called:
/// its key and label, its lines without keys' value's name and title, and
/// its folded values' title.
pub struct HierarchyLabels {
    pub key: &'static str,
    pub label: &'static str,
    pub none_name: &'static str,
    pub none_title: &'static str,
    pub other_title: &'static str,
}

/// The "Placement" facet's (see `CtxtraFacet`).
pub const CTXTRA_LABELS: HierarchyLabels = HierarchyLabels {
    key: "ctxtra",
    label: "Placement",
    none_name: "None",
    none_title: "Lines with no place in a context beyond its symbol (ex: textual occurrences)",
    other_title: "The other places",
};

/// The "Lock held" facet's: the mutexes held where the lines are, outer
/// ones first (see the tools' `dataflow::locks::FileLocks`).
pub const LOCK_LABELS: HierarchyLabels = HierarchyLabels {
    key: "lock",
    label: "Lock held",
    none_name: "None",
    none_title: "Lines where no mutex is held (that a scoped guard in its block holds)",
    other_title: "The other mutexes",
};

impl CtxtraFacet {
    /// The facet, if any of the lines (paths and keys) have keys, and the
    /// values of each file's lines, by path.
    pub fn new<'a>(
        lines: impl IntoIterator<Item = (&'a str, &'a [String])>,
    ) -> Option<(CtxtraFacet, HashMap<String, Vec<String>>)> {
        Self::labeled(&CTXTRA_LABELS, lines)
    }

    /// `new`, for a facet of other keys, as `labels` call it (ex: the
    /// "Lock held" facet's).
    pub fn labeled<'a>(
        labels: &HierarchyLabels,
        lines: impl IntoIterator<Item = (&'a str, &'a [String])>,
    ) -> Option<(CtxtraFacet, HashMap<String, Vec<String>>)> {
        let lines: Vec<(&str, &[String])> = lines.into_iter().collect();
        if !lines.iter().any(|(_, keys)| !keys.is_empty()) {
            return None;
        }
        let mut paths: HashMap<String, HashSet<&str>> = HashMap::new();
        let mut nested: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (path, keys) in &lines {
            let mut parent = String::new();
            for value in all_ctxtra_values(keys) {
                paths.entry(value.clone()).or_default().insert(path);
                nested.entry(parent).or_default().insert(value.clone());
                parent = value;
            }
        }
        let mut shown = HashSet::new();
        let values = ctxtra_views(labels, &String::new(), 0, &paths, &nested, &mut shown);
        let facet = CtxtraFacet {
            view: FacetView::new(labels.key, labels.label.to_string(), values),
            shown,
        };
        let mut file_values: HashMap<String, BTreeSet<String>> = HashMap::new();
        for (path, keys) in &lines {
            file_values
                .entry(path.to_string())
                .or_default()
                .extend(facet.line_values(keys));
        }
        let file_values = file_values
            .into_iter()
            .map(|(path, values)| (path, values.into_iter().collect()))
            .collect();
        Some((facet, file_values))
    }

    /// A line's values (see `CtxtraFacet`).
    pub fn line_values(&self, keys: &[String]) -> Vec<String> {
        let mut values = vec![];
        for value in all_ctxtra_values(keys) {
            if self.shown.contains(&value) {
                values.push(value);
                continue;
            }
            values.push(match value.rsplit_once('\n') {
                Some((parent, _)) => format!("{}\n*", parent),
                None => "*".to_string(),
            });
            break;
        }
        values
    }
}

fn all_ctxtra_values(keys: &[String]) -> Vec<String> {
    if keys.is_empty() {
        return vec![String::new()];
    }
    (1..=keys.len()).map(|n| keys[..n].join("\n")).collect()
}

fn ctxtra_views(
    labels: &HierarchyLabels,
    parent: &String,
    depth: usize,
    paths: &HashMap<String, HashSet<&str>>,
    nested: &BTreeMap<String, BTreeSet<String>>,
    shown: &mut HashSet<String>,
) -> Vec<FacetValueView> {
    let Some(values) = nested.get(parent) else {
        return vec![];
    };
    let count = |value: &String| paths[value].len() as u32;
    let mut places: Vec<&String> = values.iter().filter(|value| !value.is_empty()).collect();
    places.sort_by_key(|value| std::cmp::Reverse(count(value)));
    let limit = CTXTRA_SHOWN[depth.min(CTXTRA_SHOWN.len() - 1)];
    let folded = if places.len() > limit + 1 {
        places.split_off(limit)
    } else {
        vec![]
    };
    let mut views = vec![];
    if values.contains("") {
        shown.insert(String::new());
        views.push(FacetValueView {
            value: String::new(),
            name: labels.none_name.to_string(),
            title: labels.none_title.to_string(),
            count: count(&String::new()),
            values: vec![],
            sparkline: None,
            ..Default::default()
        });
    }
    for value in places {
        shown.insert(value.clone());
        let name = value.rsplit('\n').next().unwrap_or(value);
        views.push(FacetValueView {
            value: value.clone(),
            name: truncated(name, 60),
            title: format!("› {}", value.replace('\n', " › ")),
            count: count(value),
            values: ctxtra_views(labels, value, depth + 1, paths, nested, shown),
            sparkline: None,
            ..Default::default()
        });
    }
    if !folded.is_empty() {
        let files: HashSet<&str> = folded
            .iter()
            .flat_map(|value| paths[*value].iter().copied())
            .collect();
        views.push(FacetValueView {
            value: if parent.is_empty() {
                "*".to_string()
            } else {
                format!("{}\n*", parent)
            },
            name: "other".to_string(),
            title: labels.other_title.to_string(),
            count: files.len() as u32,
            values: vec![],
            sparkline: None,
            ..Default::default()
        });
    }
    views
}

/// `text`, cut to at most `max` characters (with an ellipsis if cut).
fn truncated(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_string(),
    }
}

/// The facets of a list of files (ex: an `/explore/` page's, or `/query/`'s
/// results'), for facet_bar.liquid and facets.js: their path kinds (in the
/// tree's order), their subsystems (by product and then component, nested by
/// the components' "/"s, ex: "Core/DOM/Workers" in "Core/DOM/" in "Core/";
/// see per-file-info.toml), and their directories (the "Path" facet of
/// compile-results), the biggest first, and each file's data for facets.js, by
/// path.  `expanded_subsystems` are the subsystems whose nested values show at
/// first (see `FacetsConfig`).
pub fn file_facets(
    files: &[FacetFile],
    kinds: &PathKinds,
    expanded_subsystems: &[String],
) -> (Vec<FacetView>, HashMap<String, FileFacetData>) {
    let kind_order = |kind: &str| kinds.order(kind);
    let kind_name = |kind: &str| kinds.name(kind);

    // Each file's path kind, subsystem, directory and type, placed in the
    // facets.
    let mut kind_facet = MaybeFacetRoot::new(ResultFacetKind::PathByKind);
    let mut subsystem_facet = MaybeFacetRoot::new(ResultFacetKind::PathBySubsystem);
    let mut dir_facet = MaybeFacetRoot::new(ResultFacetKind::PathByPath);
    let mut type_facet = MaybeFacetRoot::new(ResultFacetKind::PathByType);
    let mut platform_facet = MaybeFacetRoot::new(ResultFacetKind::PathByPlatform);
    // (A subsystem which others are in, ex: "Core/Networking" and
    // "Core/Networking/HTTP", is its group's own files, like a directory's
    // files beside its subdirectories.)
    let groups: HashSet<&str> = files
        .iter()
        .filter_map(|file| file.subsystem.as_deref())
        .flat_map(|subsystem| {
            subsystem
                .match_indices('/')
                .map(move |(at, _)| &subsystem[..at])
        })
        .collect();
    for file in files {
        let path = ustr(&file.path);
        kind_facet.place_item(vec![file.kind], path);
        let subsystem_pieces = match file.subsystem.as_deref() {
            Some(subsystem) if groups.contains(subsystem) => format!("{}/", subsystem)
                .split_inclusive('/')
                .map(ustr)
                .collect(),
            Some(subsystem) => subsystem.split_inclusive('/').map(ustr).collect(),
            None => vec![ustr(UNKNOWN_SUBSYSTEM)],
        };
        subsystem_facet.place_item(subsystem_pieces, path);
        dir_facet.place_item(
            dir_of(&file.path).split_inclusive('/').map(ustr).collect(),
            path,
        );
        // (Its type, "C/C++:", and its extension in that, "C/C++:.cpp".)
        let (type_name, extension) = file_type(&file.path);
        type_facet.place_item(
            vec![ustr(&format!("{}:", type_name)), ustr(&extension)],
            path,
        );
        platform_facet.place_item(vec![ustr(&platforms_value(&file.platforms))], path);
    }

    // The facets' values, and the values each file is in (with their
    // ancestors), by facet.
    let mut memberships: HashMap<Ustr, BTreeMap<&'static str, Vec<String>>> = HashMap::new();
    // Products (ex: "Firefox"), their components and the groups of them (ex:
    // "Sidebar", "DOM"), and at the top, values of a product's components
    // alone named like Bugzilla does (ex: "Core :: DOM/Workers").
    let subsystem_name = |value: &str, parent: &str| {
        if value == UNKNOWN_SUBSYSTEM {
            return "Unknown".to_string();
        }
        let name = value.strip_prefix(parent).unwrap_or(value);
        let name = name.strip_suffix('/').unwrap_or(name);
        if parent.is_empty() {
            name.replacen('/', " :: ", 1)
        } else {
            name.to_string()
        }
    };
    // (The "*" groups of the other directories are "other", ex: "browser/
    // other" if the facet's top level has "browser/"'s.)
    let dir_name = |value: &str, parent: &str| {
        let name = value.strip_prefix(parent).unwrap_or(value);
        match name.strip_suffix('*') {
            Some("") => "other".to_string(),
            Some(dir) => format!("{} other", dir),
            None => name.to_string(),
        }
    };
    // (A type alone at the top, or with its extensions; an extension in its
    // type, or alone at the top if its type is the only one, ex: "C/C++
    // (.h)" beside "C/C++ (.cpp)".)
    // (Ex: "Android and iOS only", "All platforms", or "No platform data".)
    let platform_name = |value: &str, _parent: &str| platform_value_name(value);
    let type_name = |value: &str, parent: &str| match value.split_once(':') {
        Some((type_name, "")) => type_name.to_string(),
        Some((type_name, extension)) if parent.is_empty() => {
            format!("{} ({})", type_name, extension)
        }
        Some((_, extension)) => extension.to_string(),
        None => value.to_string(),
    };
    let mut facets = vec![];
    // (The directory facet is `/query/`'s "Path" facet, but "Directory" is
    // clearer next to the "Group by" choices.)
    type FacetSpec<'n> = (
        &'static str,
        Option<&'static str>,
        Option<ResultFacetRoot>,
        &'n dyn Fn(&str, &str) -> String,
    );
    // (Platforms first: whether code is desktop's or mobile's, or every
    // platform's, is often what a search is about.)
    let facet_specs: [FacetSpec; 5] = [
        ("platform", None, platform_facet.compile(), &platform_name),
        ("kind", None, kind_facet.compile(), &|value, _| {
            kind_name(value)
        }),
        (
            "subsystem",
            None,
            subsystem_facet.compile(),
            &subsystem_name,
        ),
        ("dir", Some("Directory"), dir_facet.compile(), &dir_name),
        ("type", None, type_facet.compile(), &type_name),
    ];
    for (key, label, root, name) in facet_specs {
        let Some(root) = root else {
            continue;
        };
        fn view(
            key: &'static str,
            group: ResultFacetGroup,
            parent: &str,
            ancestors: &mut Vec<String>,
            name: &dyn Fn(&str, &str) -> String,
            memberships: &mut HashMap<Ustr, BTreeMap<&'static str, Vec<String>>>,
        ) -> FacetValueView {
            ancestors.push(group.label.clone());
            for value in &group.values {
                memberships
                    .entry(*value)
                    .or_default()
                    .entry(key)
                    .or_default()
                    .extend(ancestors.iter().cloned());
            }
            let values = group
                .nested_groups
                .into_iter()
                .map(|nested| view(key, nested, &group.label, ancestors, name, memberships))
                .collect();
            ancestors.pop();
            let title = match group.label.strip_suffix('*') {
                Some("") => "The other directories".to_string(),
                Some(dir) => format!("The other directories in {}", dir),
                None if group.label == UNKNOWN_SUBSYSTEM => {
                    "Files without subsystems, or not in the indexed revision".to_string()
                }
                None if key == "platform" => platform_value_title(&group.label, "Files"),
                None if key == "type" => match group.label.split_once(':') {
                    Some((type_name, "")) => format!("{} files", type_name),
                    Some((type_name, extension)) => format!("{} files: {}", type_name, extension),
                    None => group.label.clone(),
                },
                None => group.label.clone(),
            };
            FacetValueView {
                name: name(&group.label, parent),
                value: group.label,
                title,
                count: group.count,
                values,
                sparkline: None,
                ..Default::default()
            }
        }
        let mut values: Vec<FacetValueView> = root
            .groups
            .into_iter()
            .map(|group| view(key, group, "", &mut vec![], name, &mut memberships))
            .collect();
        // (The unknown subsystem, the other directories and the other types
        // last.)
        fn biggest_first(values: &mut [FacetValueView]) {
            values.sort_by(|a, b| {
                let last = |value: &FacetValueView| {
                    value.value == UNKNOWN_SUBSYSTEM
                        || value.value.ends_with('*')
                        || value.value.starts_with("Other:")
                };
                last(a)
                    .cmp(&last(b))
                    .then(b.count.cmp(&a.count))
                    .then_with(|| a.value.cmp(&b.value))
            });
            for value in values {
                biggest_first(&mut value.values);
            }
        }
        match key {
            "kind" => values.sort_by_key(|value| kind_order(&value.value)),
            _ => biggest_first(&mut values),
        }
        let expanded: &[String] = if key == "subsystem" {
            expanded_subsystems
        } else {
            &[]
        };
        facets.push(FacetView::with_expanded(
            key,
            label.map_or(root.label, str::to_string),
            values,
            expanded,
        ));
    }

    // Each file's data.
    let data = files
        .iter()
        .map(|file| {
            let subsystem_group = match file.subsystem {
                Some(subsystem) => {
                    let name = subsystem.replacen('/', " :: ", 1);
                    json!([name, name])
                }
                None => json!(["\u{10ffff}", "Unknown subsystem"]),
            };
            let dir_group = match dir_of(&file.path) {
                "" => json!(["", "(top level)"]),
                dir => json!([dir, dir]),
            };
            let groups = json!({
                "kind": [kind_order(&file.kind), kind_name(&file.kind)],
                "subsystem": subsystem_group,
                "dir": dir_group,
            });
            let title = match (file.known, file.subsystem) {
                (false, _) => "Not in the indexed revision, so its path kind is guessed from its path, and its subsystem is unknown".to_string(),
                (true, Some(subsystem)) => format!("Subsystem: {}", subsystem.replacen('/', " :: ", 1)),
                (true, None) => String::new(),
            };
            let facets = json!(memberships.remove(&ustr(&file.path)).unwrap_or_default());
            (
                file.path.clone(),
                FileFacetData {
                    facets: facets.to_string(),
                    groups: groups.to_string(),
                    title,
                },
            )
        })
        .collect();
    (facets, data)
}

/// A node of a diagram to facet (see `graph_facets`): its symbol, its pretty
/// name (graph.js's blocks are the nodes with the same pretty name, ex: a
/// function's overloads), the linked tree whose symbol it is, if it isn't the
/// diagram's tree's, its subsystem (ex: "Core/DOM: Workers", or for a spec's
/// symbol, its spec, ex: "html"), its class's symbol, if it's in one (ex:
/// "T_mozilla::dom::WorkerPrivate"), and the path of its definition's file,
/// if it has one.
pub struct GraphFacetNode {
    pub sym: Ustr,
    pub pretty: Ustr,
    pub tree: Option<Ustr>,
    pub subsystem: Option<Ustr>,
    pub class: Option<Ustr>,
    pub path: Option<String>,
    /// Its platform families (see `ConcisePerFileInfo::platforms`): none for
    /// no platform data.
    pub platforms: Vec<Ustr>,
    /// The diagram's events it's on the way to or from (a wut diagram's; see
    /// cmd_wut.rs's `carried_events`): each one's order (its color's), symbol
    /// (its station's), name and title.
    pub events: Vec<(usize, Ustr, String, String)>,
}

/// A "Platforms" facet's value of files' (or nodes') platform families: ex:
/// "android+ios", `ALL_PLATFORMS`, or `NO_PLATFORM_DATA`, for none.
pub fn platforms_value(platforms: &[Ustr]) -> String {
    match platforms.is_empty() {
        true => NO_PLATFORM_DATA.to_string(),
        false => platforms
            .iter()
            .map(|p| p.as_str())
            .collect::<Vec<_>>()
            .join("+"),
    }
}

/// A "Platforms" facet's value's name: ex: "Android and iOS only", "All
/// platforms", or "No platform data".
pub fn platform_value_name(value: &str) -> String {
    if value == NO_PLATFORM_DATA {
        return "No platform data".to_string();
    }
    if value == ALL_PLATFORMS {
        return "All platforms".to_string();
    }
    let names: Vec<String> = value
        .split('+')
        .map(crate::file_format::repo_data_ingestion::platform_family_name)
        .collect();
    match names.as_slice() {
        [one] => format!("{} only", one),
        [first @ .., last] => format!("{} and {} only", first.join(", "), last),
        [] => value.to_string(),
    }
}

/// A "Platforms" facet's value's title, of `what` (ex: "Files").
pub fn platform_value_title(value: &str, what: &str) -> String {
    match value {
        ALL_PLATFORMS => format!(
            "{} every platform's builds analyze or package (or generate files from)",
            what
        ),
        NO_PLATFORM_DATA => format!(
            "{} no platform's builds analyze, package, generate files from or register \
             as tests, as far as their lists say (ex: docs, build files, reftests)",
            what
        ),
        _ => format!(
            "{} only {} builds analyze or package",
            what,
            value
                .split('+')
                .map(crate::file_format::repo_data_ingestion::platform_family_name)
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// facets.js's data for a diagram's node (see query_results/graph_input.liquid):
/// its symbol, the block it's in (its pretty name, which the counts are of),
/// and the values of each facet it's in (with their ancestors), as JSON.
#[derive(Serialize)]
pub struct GraphNodeFacets {
    pub sym: Ustr,
    pub pretty: Ustr,
    pub facets: String,
}

/// The facets of a diagram's nodes (see `graph_facets`), their data, and the
/// linked trees they're in (biggest first).
pub struct GraphFacets {
    pub facets: Vec<FacetView>,
    pub nodes: Vec<GraphNodeFacets>,
    pub linked_trees: Vec<Ustr>,
}

/// The facets of a diagram's nodes (for the client-side diagrams, which leave
/// out the nodes facets.js hides; see graph.js), as graph-clusters.js groups
/// them: "Subsystem", hierarchical (ex: "Core", then "DOM: Workers"), under
/// their trees if they're in several ("Tree and subsystem", the diagram's
/// tree first, ex: wubspecs' specs, then firefox-disco's subsystems, for its
/// implementations of their algorithms); "Class", their classes; and "Type",
/// their definitions' files' types (see `type_value_path`), if they're of
/// more than one.  The counts are of blocks (see `GraphFacetNode::pretty`).
/// The subsystems' facet is left out if none of its values would leave
/// anything out, unless `keep_subsystems` (ex: for its links; see
/// `FacetView::actions`).
pub fn graph_facets(
    own_tree: &str,
    nodes: &[GraphFacetNode],
    keep_subsystems: bool,
) -> GraphFacets {
    #[derive(Default)]
    struct Level {
        blocks: HashSet<Ustr>,
        nested: BTreeMap<String, Level>,
    }
    let tree_of = |node: &GraphFacetNode| {
        node.tree
            .map_or_else(|| own_tree.to_string(), |tree| tree.to_string())
    };
    let trees: BTreeSet<String> = nodes.iter().map(tree_of).collect();
    let several_trees = trees.len() > 1;
    let total = nodes
        .iter()
        .map(|node| node.pretty)
        .collect::<HashSet<_>>()
        .len() as u32;

    // Each node's subsystem's values (and their names), from the top: its
    // tree, if there are several (ex: "firefox-disco/"), then its subsystem's
    // segments (ex: "firefox-disco/Core", "firefox-disco/Core/DOM: Workers").
    let subsystem_values = |node: &GraphFacetNode| -> Vec<(String, String)> {
        let mut values = vec![];
        let mut prefix = String::new();
        if several_trees {
            prefix = format!("{}/", tree_of(node));
            values.push((prefix.clone(), tree_of(node)));
        }
        match node.subsystem {
            Some(subsystem) => {
                let mut full = String::new();
                for segment in subsystem.split('/') {
                    if !full.is_empty() {
                        full.push('/');
                    }
                    full.push_str(segment);
                    values.push((format!("{}{}", prefix, full), segment.to_string()));
                }
            }
            None => values.push((
                format!("{}{}", prefix, UNKNOWN_SUBSYSTEM),
                "Unknown".to_string(),
            )),
        }
        values
    };
    let mut root = Level::default();
    let mut names: HashMap<String, String> = HashMap::new();
    let mut memberships: HashMap<Ustr, BTreeMap<&'static str, BTreeSet<String>>> = HashMap::new();
    for node in nodes {
        let mut level = &mut root;
        for (value, name) in subsystem_values(node) {
            level = level.nested.entry(value.clone()).or_default();
            level.blocks.insert(node.pretty);
            memberships
                .entry(node.sym)
                .or_default()
                .entry("subsystem")
                .or_default()
                .insert(value.clone());
            names.insert(value, name);
        }
    }
    fn views(
        level: Level,
        names: &HashMap<String, String>,
        own_tree: &str,
        trees_level: bool,
        several_trees: bool,
    ) -> Vec<FacetValueView> {
        let mut values: Vec<FacetValueView> = level
            .nested
            .into_iter()
            .map(|(value, nested)| {
                let name = names.get(&value).cloned().unwrap_or_default();
                let title = if trees_level && name == own_tree {
                    format!("The diagram's tree's, {}'s", name)
                } else if trees_level {
                    format!("The linked tree {}'s", name)
                } else if value.ends_with(UNKNOWN_SUBSYSTEM) {
                    "Without subsystems".to_string()
                } else {
                    let subsystem = match several_trees {
                        true => value
                            .split_once('/')
                            .map_or(value.as_str(), |(_, rest)| rest),
                        false => value.as_str(),
                    };
                    subsystem.replacen('/', " :: ", 1)
                };
                FacetValueView {
                    count: nested.blocks.len() as u32,
                    values: views(nested, names, own_tree, false, several_trees),
                    value,
                    name,
                    title,
                    ..Default::default()
                }
            })
            .collect();
        // (The diagram's tree first, then the biggest, and those without
        // subsystems last.)
        values.sort_by(|a, b| {
            let first = |value: &FacetValueView| trees_level && value.name == own_tree;
            let last = |value: &FacetValueView| value.value.ends_with(UNKNOWN_SUBSYSTEM);
            first(b)
                .cmp(&first(a))
                .then(last(a).cmp(&last(b)))
                .then(b.count.cmp(&a.count))
                .then_with(|| a.value.cmp(&b.value))
        });
        values
    }
    // Whether some value would leave something out.
    fn splits(values: &[FacetValueView], total: u32) -> bool {
        values
            .iter()
            .any(|value| value.count < total || splits(&value.values, total))
    }
    let mut facets = vec![];
    // (The diagram's subject first: a wut diagram's events, its stations,
    // which its colors are of, in their order; then their platforms.)
    let mut events: Vec<(usize, Ustr, String, String, HashSet<Ustr>)> = vec![];
    for node in nodes {
        for (order, sym, name, title) in &node.events {
            let i = match events.iter().position(|event| event.1 == *sym) {
                Some(i) => i,
                None => {
                    events.push((*order, *sym, name.clone(), title.clone(), HashSet::new()));
                    events.len() - 1
                }
            };
            events[i].4.insert(node.pretty);
            memberships
                .entry(node.sym)
                .or_default()
                .entry("event")
                .or_default()
                .insert(sym.to_string());
        }
    }
    if !events.is_empty() {
        events.sort_by_key(|event| event.0);
        let values = events
            .into_iter()
            .map(|(_, sym, name, title, blocks)| FacetValueView {
                value: sym.to_string(),
                name,
                title,
                count: blocks.len() as u32,
                ..Default::default()
            })
            .collect();
        facets.push(FacetView::new("event", "Events".to_string(), values));
    }
    let mut platforms: BTreeMap<String, HashSet<Ustr>> = BTreeMap::new();
    for node in nodes {
        platforms
            .entry(platforms_value(&node.platforms))
            .or_default()
            .insert(node.pretty);
    }
    // (Only if some value would leave something out.)
    if platforms.len() > 1 {
        for node in nodes {
            memberships
                .entry(node.sym)
                .or_default()
                .entry("platform")
                .or_default()
                .insert(platforms_value(&node.platforms));
        }
    }
    if platforms.len() > 1 {
        let mut values: Vec<FacetValueView> = platforms
            .into_iter()
            .map(|(value, blocks)| FacetValueView {
                name: platform_value_name(&value),
                title: platform_value_title(&value, "Nodes whose files"),
                count: blocks.len() as u32,
                value,
                ..Default::default()
            })
            .collect();
        values.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.value.cmp(&b.value)));
        facets.push(FacetView::new("platform", "Platforms".to_string(), values));
    }
    let subsystems = views(root, &names, own_tree, several_trees, several_trees);
    let linked_trees = match several_trees {
        true => subsystems
            .iter()
            .filter(|value| value.name != own_tree)
            .map(|value| ustr(&value.name))
            .collect(),
        false => vec![],
    };
    if keep_subsystems || splits(&subsystems, total) {
        let label = match several_trees {
            true => "Tree and subsystem",
            false => "Subsystem",
        };
        facets.push(FacetView::new("subsystem", label.to_string(), subsystems));
    }

    // The classes, by their pretty names (their last parts, ex:
    // "WorkerPrivate", unless several have the same).
    let mut classes: BTreeMap<String, HashSet<Ustr>> = BTreeMap::new();
    for node in nodes {
        let Some(class) = node.class else {
            continue;
        };
        let Some(class) = class.as_str().strip_prefix("T_") else {
            continue;
        };
        classes
            .entry(class.to_string())
            .or_default()
            .insert(node.pretty);
        memberships
            .entry(node.sym)
            .or_default()
            .entry("class")
            .or_default()
            .insert(class.to_string());
    }
    let short = |class: &str| class.rsplit("::").next().unwrap_or(class).to_string();
    let mut shorts: HashMap<String, usize> = HashMap::new();
    for class in classes.keys() {
        *shorts.entry(short(class)).or_default() += 1;
    }
    let mut class_values: Vec<FacetValueView> = classes
        .into_iter()
        .map(|(class, blocks)| FacetValueView {
            name: match shorts[&short(&class)] {
                1 => short(&class),
                _ => class.clone(),
            },
            title: class.clone(),
            value: class,
            count: blocks.len() as u32,
            ..Default::default()
        })
        .collect();
    class_values.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.value.cmp(&b.value)));
    if !class_values.is_empty() {
        facets.push(FacetView::new("class", "Class".to_string(), class_values));
    }

    // The types of their definitions' files, and those types' extensions.
    let mut types = Level::default();
    let mut type_names: HashMap<String, String> = HashMap::new();
    for node in nodes {
        let Some(path) = node.path.as_deref() else {
            continue;
        };
        let mut level = &mut types;
        for (value, name) in type_value_path(path) {
            level = level.nested.entry(value.clone()).or_default();
            level.blocks.insert(node.pretty);
            memberships
                .entry(node.sym)
                .or_default()
                .entry("type")
                .or_default()
                .insert(value.clone());
            type_names.insert(value, name);
        }
    }
    fn type_views(level: Level, names: &HashMap<String, String>) -> Vec<FacetValueView> {
        let mut values: Vec<FacetValueView> = level
            .nested
            .into_iter()
            .map(|(value, nested)| FacetValueView {
                count: nested.blocks.len() as u32,
                values: type_views(nested, names),
                name: names.get(&value).cloned().unwrap_or_default(),
                title: match value.split_once(':') {
                    Some((type_name, "")) => format!("Defined in {} files", type_name),
                    Some((type_name, extension)) => {
                        format!("Defined in {} files: {}", type_name, extension)
                    }
                    None => value.clone(),
                },
                value,
                ..Default::default()
            })
            .collect();
        values.sort_by(|a, b| {
            let last = |value: &FacetValueView| value.value.starts_with("Other:");
            last(a)
                .cmp(&last(b))
                .then(b.count.cmp(&a.count))
                .then_with(|| a.value.cmp(&b.value))
        });
        values
    }
    if type_values_split(type_names.keys().map(String::as_str)) {
        facets.push(FacetView::new(
            "type",
            "Type".to_string(),
            type_views(types, &type_names),
        ));
    }

    let mut seen = HashSet::new();
    let nodes = nodes
        .iter()
        .filter(|node| seen.insert(node.sym))
        .map(|node| GraphNodeFacets {
            sym: node.sym,
            pretty: node.pretty,
            facets: json!(memberships.remove(&node.sym).unwrap_or_default()).to_string(),
        })
        .collect();
    GraphFacets {
        facets,
        nodes,
        linked_trees,
    }
}

/// The directory of the file at `path`, with its "/" (or "" at the top).
fn dir_of(path: &str) -> &str {
    match path.rfind('/') {
        Some(offset) => &path[..offset + 1],
        None => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ustr::ustr;

    #[test]
    fn test_pp_facet() {
        let stack = |conditions: &[&str]| -> Vec<String> {
            conditions.iter().map(|c| c.to_string()).collect()
        };
        let win_debug = stack(&["defined(XP_WIN)", "defined(DEBUG)"]);
        let win = stack(&["defined(XP_WIN)"]);
        let none = stack(&[]);
        let mut lines: Vec<(&str, Option<&[String]>)> = vec![
            ("a.cpp", Some(&win_debug)),
            ("a.cpp", Some(&none)),
            ("b.cpp", Some(&win)),
            // (A textual occurrence, and a JS line.)
            ("b.cpp", None),
            ("c.js", None),
        ];
        // (Lots of other conditions, with a file each, to fold.)
        let others: Vec<(String, Vec<String>)> = (0..12)
            .map(|i| (format!("o{}.h", i), vec![format!("C{}", i)]))
            .collect();
        lines.extend(
            others
                .iter()
                .map(|(path, stack)| (path.as_str(), Some(stack.as_slice()))),
        );
        let (facet, file_values) = PpFacet::new(lines.clone()).unwrap();
        fn names(values: &[FacetValueView]) -> Vec<String> {
            values
                .iter()
                .map(|value| {
                    let nested = names(&value.values);
                    if nested.is_empty() {
                        format!("{} {}", value.name, value.count)
                    } else {
                        format!("{} {} [{}]", value.name, value.count, nested.join(", "))
                    }
                })
                .collect()
        }
        assert_eq!(
            names(&facet.view.values),
            vec![
                "Not conditional 2",
                "defined(XP_WIN) 2 [defined(DEBUG) 1]",
                "C0 1",
                "C1 1",
                "C10 1",
                "C11 1",
                "C2 1",
                "C3 1",
                "C4 1",
                "C5 1",
                "C6 1",
                "other 3",
                "Unknown 1",
            ]
        );
        assert_eq!(
            facet.line_values("a.cpp", Some(&win_debug)),
            vec!["defined(XP_WIN)", "defined(XP_WIN)\ndefined(DEBUG)"]
        );
        assert_eq!(facet.line_values("o9.h", Some(&others[9].1)), vec!["*"]);
        assert_eq!(facet.line_values("b.cpp", None), vec![PP_UNKNOWN]);
        assert_eq!(facet.line_values("c.js", None), vec![PP_NONE]);
        let mut a_values = file_values["a.cpp"].clone();
        a_values.sort();
        assert_eq!(
            a_values,
            vec!["", "defined(XP_WIN)", "defined(XP_WIN)\ndefined(DEBUG)"]
        );

        // Without any conditionals, there's no facet.
        assert!(PpFacet::new([("a.cpp", Some(none.as_slice())), ("b.cpp", None)]).is_none());
    }

    #[test]
    fn test_path_facet_other() {
        // Directories with fewer than 3 items are lumped into "a/*".
        let mut facet = MaybeFacetRoot::new(ResultFacetKind::PathByPath);
        for (pieces, value) in [
            (vec!["a/", "b/"], "a/b/1"),
            (vec!["a/", "b/"], "a/b/2"),
            (vec!["a/", "b/"], "a/b/3"),
            (vec!["a/", "c/"], "a/c/1"),
            (vec!["a/", "d/"], "a/d/1"),
        ] {
            facet.place_item(pieces.into_iter().map(ustr).collect(), ustr(value));
        }
        let root = facet.compile().unwrap();
        let groups: Vec<(&str, u32)> = root
            .groups
            .iter()
            .map(|group| (group.label.as_str(), group.count))
            .collect();
        assert_eq!(groups, vec![("a/b/", 3), ("a/*", 2)]);
        assert_eq!(root.groups[1].values, vec![ustr("a/c/1"), ustr("a/d/1")]);
    }

    #[test]
    fn test_subsystem_nesting() {
        let file = |path: &str, subsystem: Option<&str>| FacetFile {
            path: path.to_string(),
            kind: ustr("normal"),
            known: true,
            subsystem: subsystem.map(ustr),
            platforms: vec![],
        };
        let files = [
            file("dom/workers/a.cpp", Some("Core/DOM/Workers")),
            file("dom/workers/b.cpp", Some("Core/DOM/Workers")),
            file("dom/events/a.cpp", Some("Core/DOM/Events")),
            file("netwerk/a.cpp", Some("Core/Networking")),
            file("netwerk/http/a.cpp", Some("Core/Networking/HTTP")),
            file("netwerk/dns/a.cpp", Some("Core/Networking/DNS")),
            file("dom/media/gmp/a.cpp", Some("Core/Audio-Video/GMP")),
            file("browser/a.js", Some("Firefox/General")),
            file("x.txt", None),
        ];
        let (facets, data) = file_facets(&files, &PathKinds(vec![]), &[]);
        let subsystem = facets.iter().find(|f| f.key == "subsystem").unwrap();
        fn tree(values: &[FacetValueView]) -> Vec<String> {
            values
                .iter()
                .map(|value| {
                    let nested = tree(&value.values);
                    if nested.is_empty() {
                        format!("{} {}", value.name, value.count)
                    } else {
                        format!("{} {} ({})", value.name, value.count, nested.join(", "))
                    }
                })
                .collect()
        }
        // Components are nested by their "/"s, the biggest first, and a
        // component which others are in is its group's own files.  (A group's
        // only nested value with no more nesting is folded into it, as for
        // directories.)
        assert_eq!(
            tree(&subsystem.values),
            vec![
                "Core 7 (DOM 3 (Workers 2, Events 1), Networking 3 (DNS 1, HTTP 1), Audio-Video/GMP 1)",
                "Firefox :: General 1",
                "Unknown 1",
            ]
        );
        assert!(subsystem.nested);
        assert_eq!(subsystem.values[0].values[1].value, "Core/Networking/");
        let in_facet = |path: &str| -> Vec<String> {
            let facets: serde_json::Value = serde_json::from_str(&data[path].facets).unwrap();
            serde_json::from_value(facets["subsystem"].clone()).unwrap()
        };
        assert_eq!(in_facet("netwerk/a.cpp"), ["Core/", "Core/Networking/"]);
        assert_eq!(
            in_facet("netwerk/http/a.cpp"),
            ["Core/", "Core/Networking/", "Core/Networking/HTTP"]
        );
    }

    /// The "Platforms" facet: files only some platforms' builds analyze or
    /// package, by their families, and the others, which aren't
    /// platform-specific; and each file's value.
    #[test]
    fn test_platform_facet() {
        let file = |path: &str, platforms: &[&str]| FacetFile {
            path: path.to_string(),
            kind: ustr("normal"),
            known: true,
            subsystem: None,
            platforms: platforms.iter().map(|p| ustr(p)).collect(),
        };
        let files = [
            file("netwerk/base/nsIOService.cpp", &[ALL_PLATFORMS]),
            file("dom/base/Document.cpp", &[ALL_PLATFORMS]),
            file("dom/docs/index.md", &[]),
            file(
                "netwerk/system/android/nsAndroidNetworkLinkService.cpp",
                &["android"],
            ),
            file("widget/android/nsAppShell.cpp", &["android"]),
            file("mobile/shared/Shared.cpp", &["android", "ios"]),
            file("widget/nsBaseWidget.cpp", &["linux", "mac", "windows"]),
        ];
        let (facets, data) = file_facets(&files, &PathKinds(vec![]), &[]);
        let facet = facets.into_iter().find(|f| f.key == "platform").unwrap();
        assert_eq!(facet.label, "Platforms");
        let values: Vec<(String, String, u32)> = facet
            .values
            .iter()
            .map(|v| (v.value.clone(), v.name.clone(), v.count))
            .collect();
        assert_eq!(
            values,
            vec![
                ("all".to_string(), "All platforms".to_string(), 2),
                ("android".to_string(), "Android only".to_string(), 2),
                (
                    "android+ios".to_string(),
                    "Android and iOS only".to_string(),
                    1
                ),
                (
                    "linux+mac+windows".to_string(),
                    "Linux, Mac and Windows only".to_string(),
                    1
                ),
                ("unknown".to_string(), "No platform data".to_string(), 1),
            ]
        );
        assert!(
            data["widget/android/nsAppShell.cpp"]
                .facets
                .contains(r#""platform":["android"]"#)
        );
    }

    #[test]
    fn test_type_facet() {
        let file = |path: &str| FacetFile {
            path: path.to_string(),
            kind: ustr("normal"),
            known: true,
            subsystem: None,
            platforms: vec![],
        };
        let type_values = |paths: &[&str]| -> Option<Vec<String>> {
            let files: Vec<FacetFile> = paths.iter().map(|path| file(path)).collect();
            let (facets, _) = file_facets(&files, &PathKinds(vec![]), &[]);
            let facet = facets.into_iter().find(|f| f.key == "type")?;
            Some(
                facet
                    .values
                    .iter()
                    .map(|value| {
                        let nested: Vec<String> = value
                            .values
                            .iter()
                            .map(|v| format!("{} {}", v.name, v.count))
                            .collect();
                        match nested.is_empty() {
                            true => format!("{} {}", value.name, value.count),
                            false => {
                                format!("{} {} ({})", value.name, value.count, nested.join(", "))
                            }
                        }
                    })
                    .collect(),
            )
        };
        // Types with their extensions nested, the biggest first, "Other" last,
        // and a type with one extension alone.
        assert_eq!(
            type_values(&[
                "a.cpp",
                "x/b.cpp",
                "c.h",
                "d.js",
                "e.sys.mjs",
                "f.rs",
                "Makefile",
                "g.html.ini",
                "h.liquid",
            ])
            .unwrap(),
            vec![
                "C/C++ 3 (.cpp 2, .h 1)",
                "JavaScript 2 (.js 1, .mjs 1)",
                "Build (Makefile) 1",
                "INI (.ini) 1",
                "Rust (.rs) 1",
                "Other (.liquid) 1",
            ]
        );
        // One type's extensions, at the top.
        assert_eq!(
            type_values(&["a.cpp", "b.cpp", "c.h"]).unwrap(),
            vec!["C/C++ (.cpp) 2", "C/C++ (.h) 1"]
        );
        // And no facet for one extension, as for any facet with one value.
        assert_eq!(type_values(&["a.cpp", "b.cpp"]), None);

        let files = [file("dom/a.cpp"), file("dom/b.h"), file("c.js")];
        let (facets, data) = file_facets(&files, &PathKinds(vec![]), &[]);
        let facet = facets.iter().find(|f| f.key == "type").unwrap();
        assert_eq!(facet.label, "Type");
        assert_eq!(facet.values[0].title, "C/C++ files");
        assert_eq!(facet.values[0].values[0].title, "C/C++ files: .cpp");
        let in_facet: serde_json::Value = serde_json::from_str(&data["dom/a.cpp"].facets).unwrap();
        assert_eq!(in_facet["type"], json!(["C/C++:", "C/C++:.cpp"]));

        // The values of the facets of paths of values (the lock-held views',
        // crash sets' and diagrams'), which are left out with one extension.
        assert_eq!(
            type_value_path("dom/a.cpp"),
            vec![
                ("C/C++:".to_string(), "C/C++".to_string()),
                ("C/C++:.cpp".to_string(), ".cpp".to_string()),
            ]
        );
        assert!(!type_values_split(["C/C++:", "C/C++:.cpp"]));
        assert!(type_values_split(["C/C++:", "C/C++:.cpp", "C/C++:.h"]));
        assert!(type_values_split(["C/C++:.cpp", "Rust:.rs"]));
    }

    #[test]
    fn test_rearranged_facets() {
        // (As a server without `FacetView::new`'s arrangement serialized it.)
        let values: Vec<serde_json::Value> = (0..12)
            .map(|i| json!({"value": format!("d{}/", i), "name": format!("d{}/", i), "title": "", "count": 12 - i, "values": []}))
            .collect();
        let old = json!([
            {"key": "dir", "label": "Directory", "values": values},
            {"key": "mystery", "label": "Mystery", "values": []},
        ]);
        let arranged = rearranged_facets(&old, &[]);
        assert_eq!(arranged[0]["more"], 3);
        assert_eq!(arranged[0]["values"][11]["elided"], true);
        assert_eq!(arranged[0]["values"][0]["elided"], false);
        assert_eq!(arranged[1], old[1], "Unknown kinds are left as they are");
    }

    #[test]
    fn test_facet_view_shown() {
        let value = |name: &str, count: u32, nested: usize| FacetValueView {
            value: name.to_string(),
            name: name.to_string(),
            count,
            values: (0..nested)
                .map(|i| FacetValueView {
                    value: format!("{}/{}", name, i),
                    name: i.to_string(),
                    count: 1 + i as u32,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let shown = |values: &[FacetValueView]| -> Vec<String> {
            values
                .iter()
                .filter(|value| !value.elided)
                .map(|value| value.name.clone())
                .collect()
        };

        // Of 12 values, the 9 biggest, in their order, and a button for the
        // other 3; and none expanded, with no room.
        let values: Vec<FacetValueView> = (0..12)
            .map(|i| {
                value(
                    &format!("v{}", i),
                    [5, 1, 9, 2, 8, 7, 3, 6, 4, 10, 11, 12][i],
                    2,
                )
            })
            .collect();
        let view = FacetView::new("dir", "Directory".to_string(), values);
        assert_eq!(view.more, 3);
        assert_eq!(
            shown(&view.values),
            ["v0", "v2", "v4", "v5", "v7", "v8", "v9", "v10", "v11"]
        );
        assert!(view.values.iter().all(|v| !v.expanded));

        // The biggest value's nested values show if there's room for at
        // least 3 of them (2 and a button), its biggest if not all of them;
        // and then the next biggest's, if there's still room.
        let view = FacetView::new(
            "subsystem",
            "Subsystem".to_string(),
            vec![value("a", 100, 20), value("b", 10, 2), value("c", 5, 0)],
        );
        let a = &view.values[0];
        assert!(a.expanded);
        assert_eq!(shown(&a.values), ["14", "15", "16", "17", "18", "19"]);
        assert_eq!(a.more, 14);
        // (3 at the top, and 6 and the button in "a", so no room for "b"'s 2.)
        assert!(!view.values[1].expanded);
        assert_eq!(view.more, 0);

        let view = FacetView::new(
            "subsystem",
            "Subsystem".to_string(),
            vec![value("a", 100, 4), value("b", 10, 2), value("c", 5, 0)],
        );
        assert!(view.values[0].expanded && view.values[1].expanded);
        assert_eq!(view.values[0].more, 0);

        // Values named to be expanded are, whatever their number, with their
        // biggest nested values, and their ancestors; the rest of the room
        // goes to the others as usual.
        let mut values = vec![value("a", 100, 20), value("b", 10, 2)];
        values.extend((0..6).map(|i| value(&format!("c{}", i), 5, 0)));
        let view = FacetView::with_expanded(
            "subsystem",
            "Subsystem".to_string(),
            values,
            &["a".to_string()],
        );
        assert!(view.values[0].expanded && !view.values[1].expanded);
        assert_eq!(shown(&view.values[0].values).len(), 9);
        assert_eq!(view.values[0].more, 11);
        let mut nested = value("a", 100, 3);
        nested.values[0] = value("a/0", 1, 2);
        let view = FacetView::with_expanded(
            "subsystem",
            "Subsystem".to_string(),
            vec![nested, value("b", 50, 2)],
            &["a/0/".to_string()],
        );
        assert!(view.values[0].expanded && view.values[0].values[0].expanded);
        assert!(view.values[1].expanded, "with room for b's");

        // Not a smaller value's nested values if the biggest's don't fit.
        let mut values = vec![value("a", 100, 20), value("b", 10, 2)];
        values.extend((0..6).map(|i| value(&format!("c{}", i), 5, 0)));
        let view = FacetView::new("subsystem", "Subsystem".to_string(), values);
        assert!(view.values.iter().all(|v| !v.expanded));
    }

    #[test]
    fn test_graph_facets_events_platforms() {
        // A wut diagram's nodes: its events first (its stations, in their
        // order), then their platforms, before their subsystems.
        // (b's station is the first.)
        let event = |sym: &str, name: &str| {
            let order = if sym.ends_with('b') { 0 } else { 1 };
            (
                order,
                ustr(sym),
                name.to_string(),
                format!("{} title", name),
            )
        };
        let node = |sym: &str, platforms: &[&str], events: Vec<(usize, Ustr, String, String)>| {
            GraphFacetNode {
                sym: ustr(sym),
                pretty: ustr(sym),
                tree: None,
                subsystem: Some(ustr("Core/Networking")),
                class: None,
                path: None,
                platforms: platforms.iter().map(|p| ustr(p)).collect(),
                events,
            }
        };
        let nodes = vec![
            node("OBSTOPIC_b", &[], vec![event("OBSTOPIC_b", "b")]),
            node("OBSTOPIC_a", &[], vec![event("OBSTOPIC_a", "a")]),
            node(
                "win",
                &["windows"],
                vec![event("OBSTOPIC_b", "b"), event("OBSTOPIC_a", "a")],
            ),
            node("android", &["android"], vec![event("OBSTOPIC_b", "b")]),
            node("shared", &[ALL_PLATFORMS], vec![event("OBSTOPIC_a", "a")]),
        ];
        let facets = graph_facets("tree", &nodes, false);
        let keys: Vec<String> = facets.facets.iter().map(|f| f.key.to_string()).collect();
        assert_eq!(keys, ["event", "platform"]);
        let values = |i: usize| -> Vec<String> {
            facets.facets[i]
                .values
                .iter()
                .map(|v| format!("{} {}", v.name, v.count))
                .collect()
        };
        assert_eq!(values(0), ["b 3", "a 3"]);
        assert_eq!(
            values(1),
            [
                "No platform data 2",
                "All platforms 1",
                "Android only 1",
                "Windows only 1"
            ]
        );
        let data: HashMap<_, _> = facets
            .nodes
            .iter()
            .map(|n| (n.sym.as_str(), n.facets.as_str()))
            .collect();
        assert_eq!(
            data["win"],
            r#"{"event":["OBSTOPIC_a","OBSTOPIC_b"],"platform":["windows"],"subsystem":["Core","Core/Networking"]}"#
        );
    }

    #[test]
    fn test_graph_facets() {
        let node = |sym: &str,
                    pretty: &str,
                    tree: Option<&str>,
                    subsystem: Option<&str>,
                    class: Option<&str>| {
            GraphFacetNode {
                sym: ustr(sym),
                pretty: ustr(pretty),
                tree: tree.map(ustr),
                subsystem: subsystem.map(ustr),
                class: class.map(ustr),
                path: None,
                platforms: vec![],
                events: vec![],
            }
        };
        // A spec's algorithms, and a linked tree's implementations of them
        // (two overloads, the same block, and another class's method of the
        // same name).
        let nodes = vec![
            node("SPEC_a", "html a", None, Some("html"), None),
            node("SPEC_b", "fetch b", None, Some("fetch"), None),
            node(
                "_Z1",
                "mozilla::Loader::A",
                Some("firefox"),
                Some("Core/DOM: Workers"),
                Some("T_mozilla::Loader"),
            ),
            node(
                "_Z2",
                "mozilla::Loader::A",
                Some("firefox"),
                Some("Core/DOM: Workers"),
                Some("T_mozilla::Loader"),
            ),
            node(
                "_Z3",
                "js::Loader::B",
                Some("firefox"),
                Some("Core/JavaScript Engine"),
                Some("T_js::Loader"),
            ),
            node(
                "_Z4",
                "js::Map::C",
                Some("firefox"),
                None,
                Some("T_js::Map"),
            ),
        ];
        let facets = graph_facets("specs", &nodes, false);
        assert_eq!(facets.linked_trees, vec![ustr("firefox")]);
        let keys: Vec<_> = facets
            .facets
            .iter()
            .map(|f| (f.key, f.label.as_str()))
            .collect();
        assert_eq!(
            keys,
            vec![("subsystem", "Tree and subsystem"), ("class", "Class")]
        );
        let summary = |values: &[FacetValueView]| -> Vec<String> {
            values
                .iter()
                .map(|v| format!("{} {} {}", v.value, v.name, v.count))
                .collect()
        };
        let trees = &facets.facets[0].values;
        // (The diagram's tree first, though it's smaller; the blocks counted.)
        assert_eq!(summary(trees), vec!["specs/ specs 2", "firefox/ firefox 3"]);
        assert_eq!(
            summary(&trees[1].values),
            vec!["firefox/Core Core 2", "firefox/? Unknown 1"],
            "Those without subsystems last"
        );
        assert_eq!(
            summary(&trees[1].values[0].values),
            vec![
                "firefox/Core/DOM: Workers DOM: Workers 1",
                "firefox/Core/JavaScript Engine JavaScript Engine 1"
            ]
        );
        assert_eq!(trees[1].values[0].values[0].title, "Core :: DOM: Workers");
        assert_eq!(trees[1].title, "The linked tree firefox's");
        // Classes by their last parts, unless several have the same.
        assert_eq!(
            summary(&facets.facets[1].values),
            vec![
                "js::Loader js::Loader 1",
                "js::Map Map 1",
                "mozilla::Loader mozilla::Loader 1"
            ]
        );
        assert_eq!(facets.facets[1].values[1].title, "js::Map");
        // Each node's values, with their ancestors.
        let data: HashMap<_, _> = facets
            .nodes
            .iter()
            .map(|n| (n.sym.as_str(), n.facets.as_str()))
            .collect();
        assert_eq!(
            data["_Z1"],
            r#"{"class":["mozilla::Loader"],"subsystem":["firefox/","firefox/Core","firefox/Core/DOM: Workers"]}"#
        );
        assert_eq!(data["SPEC_a"], r#"{"subsystem":["specs/","specs/html"]}"#);
        assert_eq!(facets.nodes.len(), 6);

        // One tree's: its subsystems at the top, and no facet of them if
        // they'd leave nothing out, unless it's kept (for its links).
        let one = vec![
            node("_Z1", "A", None, Some("Core/DOM"), None),
            node("_Z2", "B", None, Some("Core/DOM"), None),
        ];
        assert!(graph_facets("firefox", &one, false).facets.is_empty());
        let kept = graph_facets("firefox", &one, true);
        assert_eq!(kept.facets[0].label, "Subsystem");
        assert_eq!(summary(&kept.facets[0].values), vec!["Core Core 2"]);
        assert!(kept.linked_trees.is_empty());
    }
}
