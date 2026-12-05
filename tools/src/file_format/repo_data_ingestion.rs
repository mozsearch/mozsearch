use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::fs;
use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use liquid::Template;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, from_str, from_value, json, to_writer};
use ustr::{Ustr, ustr};

use crate::describe::describe_file;
use crate::file_format::code_coverage_report;
use crate::git_ops::{coverage_rev_for_head, coverage_summary};
use crate::languages::select_formatting;
use crate::templating::builder::build_and_parse;
use rayon::prelude::*;

use super::config::TreeConfig;
use super::globbing_file_list::GlobbingFileList;

#[derive(Deserialize)]
pub struct RepoIngestionConfig {
    #[serde(default)]
    pub textfile: BTreeMap<String, TextFileConfig>,
    #[serde(default)]
    pub jsonfile: BTreeMap<String, JsonFileConfig>,
    #[serde(default)]
    pub pathkind: BTreeMap<Ustr, PathKindConfig>,
    #[serde(default)]
    pub facets: FacetsConfig,
}

/// Choices about the facets of lists of files (see
/// `cmd_pipeline::facets::file_facets`), ex: config_defaults/per-file-info.toml's.
#[derive(Clone, Default, Deserialize)]
pub struct FacetsConfig {
    /// The subsystems (ex: "Core", Firefox's product with most of its code)
    /// whose nested values the subsystem facet shows at first, whatever their
    /// number (see `FacetView::with_expanded`).
    #[serde(default)]
    pub expanded_subsystems: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct PathKindConfig {
    pub name: Ustr,
    #[serde(default)]
    pub default: bool,
    /// The order in which heuristics will be greedily applied.
    pub decision_order: u32,
    /// The order in which results will be displayed.
    pub sort_order: u32,
    #[serde(default)]
    pub heuristics: PathKindHeuristics,
}

/// The heuristics mechanism is a way of classifying a file into a pathkind
/// based on its path.  This is secondary to any explicit mappings received via
/// explicit lists of files from the textfile/jsonfile mechanisms which will
/// clobber the value computed by these heuristics.
#[derive(Debug, Default, Deserialize)]
pub struct PathKindHeuristics {
    #[serde(default)]
    pub dir_names: Vec<String>,
    #[serde(default)]
    pub dir_prefixes: Vec<String>,
    #[serde(default)]
    pub dir_suffixes: Vec<String>,
    #[serde(default)]
    pub path_prefixes: Vec<String>,
}

impl PathKindHeuristics {
    pub fn file_matches<'a, I>(&self, file: &str, dir_segments: I) -> bool
    where
        I: Iterator<Item = &'a str>,
    {
        for prefix in &self.path_prefixes {
            if file.starts_with(prefix) {
                return true;
            }
        }

        for dir in dir_segments {
            if self.dir_names.iter().any(|x| x == dir) {
                return true;
            }

            for dir_prefix in &self.dir_prefixes {
                if dir.starts_with(dir_prefix) {
                    return true;
                }
            }

            for dir_suffix in &self.dir_suffixes {
                if dir.ends_with(dir_suffix) {
                    return true;
                }
            }
        }

        false
    }
}

/// The path kind the heuristics of the path kinds (by key) give the file at
/// `file_path`: the first (in decision order) whose heuristics match it, or else
/// the first.
pub fn heuristic_path_kind(path_kinds: &BTreeMap<Ustr, PathKindConfig>, file_path: &str) -> Ustr {
    let mut ordered_path_kinds: Vec<_> = path_kinds.iter().collect();
    ordered_path_kinds.sort_unstable_by_key(|(_key, x)| x.decision_order);
    // split in reverse order so we can skip the filename itself.
    let segments = file_path.rsplit("/").skip(1);
    for (key, pk_config) in &ordered_path_kinds {
        if pk_config
            .heuristics
            .file_matches(file_path, segments.clone())
        {
            return **key;
        }
    }
    *ordered_path_kinds[0].0
}

/// Describes a location a file might be found in a directory tree known to the
/// configuration.
///
/// Supported roots:
/// - `config_repo`: The root of the config repo, this is a checkout of
///   mozsearch-mozilla for searchfox.org.  The tree/repo name does not enter
///   into this
/// - `files`: The tree's source directory with checked out file state, which is
///   usually also its git directory.
/// - `index`: The root of the indexing tree.  This should only be used for
///   files located explicitly in the root.  Use one of the other options
///   instead of specifying a subdirectory.
/// - `mozsearch`: The root of the mozsearch checkout.
/// - `objdir`: The tree's objdir directory.
#[derive(Deserialize)]
pub struct SourceDescriptor {
    pub root: String,
    pub file: String,
}

/// Very limited support for processing text files.  The intent here is to
/// support `.eslintignore` and `.gitignore` style lists as well as very simple
/// "mark all these files as needing data review" in-tree mechanisms that would
/// otherwise potentially require building new `mach` infrastructure (for
/// firefox-main)
///
#[derive(Deserialize)]
pub struct TextFileConfig {
    pub source: Vec<SourceDescriptor>,
    /// One of the following file formats and associated semantics:
    /// - `file-glob-list`: Passes the list of all files in the repo against the
    ///   `filter_input_ext` extension if present to pre-filter, and then checks
    ///   each remaining file against the contents of the file using
    ///   `.gitignore` semantics where `!` can be used to provide for
    ///   exclusions.
    pub format: String,
    /// Filters the file list that we check against the "file-list" format.
    pub filter_input_ext: Option<Vec<Ustr>>,
    /// A tag to apply to the file if it matched the file list.
    pub apply_tag: Option<Ustr>,
    pub remove_tag: Option<Ustr>,
}

#[derive(Deserialize)]
pub struct JsonFileConfig {
    pub source: Vec<SourceDescriptor>,
    pub ingestion: FileIngestion,
    #[serde(default)]
    pub concise: ConciseIngestion,
    #[serde(default)]
    pub detailed: DetailedIngestion,
}

#[derive(Default, Deserialize)]
pub struct ConciseIngestion {
    pub path_kind: Option<JsonEvalNodeIngestion>,
    pub bugzilla_component: Option<JsonEvalNodeIngestion>,
    pub subsystem: Option<JsonEvalNodeIngestion>,
    #[serde(default)]
    pub info: JsonEvalDictIngestion,
}

#[derive(Default, Deserialize)]
pub struct DetailedIngestion {
    #[serde(default)]
    pub info: JsonEvalDictIngestion,
}

pub struct ProbeConfig {
    path: Option<Regex>,
}

impl ProbeConfig {
    pub fn new_from_env() -> Self {
        let path = std::env::var("PROBE_PATH")
            .ok()
            .and_then(|probe_path| Regex::new(&probe_path).ok());

        Self { path }
    }

    pub fn should_probe_path(&self, path: &str) -> bool {
        if let Some(path_regex) = &self.path {
            return path_regex.is_match(path);
        }
        false
    }
}

pub struct EvalContext<'a> {
    obj: liquid::Object,
    probe: &'a ProbeConfig,
}

/// Defines an object dictionary's contents.
#[derive(Default, Deserialize)]
pub struct JsonEvalDictIngestion {
    #[serde(flatten)]
    pub extra: BTreeMap<String, JsonEvalNodeIngestion>,
}

impl JsonEvalDictIngestion {
    pub fn eval(
        &mut self,
        ctx: &EvalContext,
        probing: bool,
        input_val: &Value,
        existing_output_value: Value,
    ) -> Value {
        let _obj_entered = if probing {
            let span = Some(trace_span!("dict_eval").entered());
            trace!(existing = ?existing_output_value);
            span
        } else {
            None
        };
        let mut mix_into = match existing_output_value {
            Value::Object(obj) => obj,
            _ => Map::new(),
        };
        for (key, value_ingest) in &mut self.extra {
            if probing {
                trace!(key = %key);
            }
            let existing = mix_into.remove(key).unwrap_or(Value::Null);
            let evaled = value_ingest.eval(ctx, probing, input_val, existing);

            if !evaled.is_null() {
                if probing {
                    trace!(key, val = ?evaled, "inserting non-null key/value");
                }
                mix_into.insert(key.clone(), evaled);
            } else if probing {
                trace!(key, val = ?evaled, "not inserting null value");
            }
        }
        Value::Object(mix_into)
    }

    pub fn is_empty(&self) -> bool {
        self.extra.is_empty()
    }
}

/// Defines a mapping transform over arrays only for now.
#[derive(Deserialize)]
pub struct JsonEvalMapIngestion {
    /// Offset to start from.
    pub first_index: usize,
    /// Transform to perform for each value in the array.
    pub each: JsonEvalNodeIngestion,
}

impl JsonEvalMapIngestion {
    pub fn eval(&mut self, ctx: &EvalContext, probing: bool, input_val: Value) -> Value {
        let _obj_entered = if probing {
            Some(trace_span!("map_eval").entered())
        } else {
            None
        };
        match input_val {
            Value::Array(arr) => Value::Array(
                arr.into_iter()
                    .skip(self.first_index)
                    .map(|v| self.each.eval(ctx, probing, &v, Value::Null))
                    .collect(),
            ),
            _ => Value::Null,
        }
    }
}

/// Defines a mechanism for evaluating a JSON input value and returning a JSON
/// output value, possibly via mutating an existing object dictionary that
/// already exists in the "slot" where this value will be stored.
///
/// Intended to be populated by TOML deserialization.
#[derive(Deserialize)]
pub struct JsonEvalNodeIngestion {
    /// Perform a JSON pointer value of the input value, replacing the input
    /// value for the purposes of processing any subsequent properties.
    /// An empty string returns the value itself.  See
    /// https://docs.rs/serde_json/latest/serde_json/value/enum.Value.html#method.pointer
    /// for more info.
    pub pointer: Option<String>,
    /// Perform a mapping transform over an array.  Evaluated prior to
    /// aggregation.
    pub map: Option<Box<JsonEvalMapIngestion>>,
    /// In the event of a null value, perform this evaluation instead.  This is
    /// being introduced to deal with WPT MANIFEST.json entries which optimize
    /// by omitting test id paths which are the same as the test file path.
    ///
    /// Introducing this does raise the question of whether we should just be
    /// adding support for something like skylark here rather than adding
    /// another specialized case.  I think adding this is appropriate based on
    /// my understanding of the domain, and would probably argue that we should
    /// probably push anything that would resemble embedded scripting upstream
    /// as a step that should be run separate from core searchfox logic.  We're
    /// not doing that in this case because I think an appropriate jq script for
    /// this would still be pretty confusing/complex compared to this
    /// incremental enhancement.
    pub null_fallback: Option<Box<JsonEvalNodeIngestion>>,
    /// Perform some kind of trivial computation on the pointer result from
    /// above.  Current options are:
    /// - "length": Assume we're given an array and get its length.
    pub aggregation: Option<String>,
    /// When present, indicates that the return value should be an object
    /// dictionary, and that the contained key/value definitions should be mixed
    /// in to any already existing object in this slot.
    pub object: Option<JsonEvalDictIngestion>,
    /// When present, indicates that the return value should be a string that
    /// is created by evaluating the payload as a liquid template and evaluating
    /// it with the input value exposed as `value`
    pub liquid: Option<String>,
    #[serde(skip)]
    pub liquid_cache: Option<Template>,
}

impl JsonEvalNodeIngestion {
    pub fn eval(
        &mut self,
        ctx: &EvalContext,
        probing: bool,
        input_val: &Value,
        existing_output_value: Value,
    ) -> Value {
        let _eval_entered = if probing {
            Some(trace_span!("node_eval").entered())
        } else {
            None
        };
        let mut traversed = match &self.pointer {
            Some(traversal) => match input_val.pointer(traversal) {
                Some(val) => {
                    if probing {
                        trace!(traversal, val = ?val, "traversed");
                    }
                    val.clone()
                }
                None => Value::Null,
            },
            None => input_val.clone(),
        };
        if traversed.is_null()
            && let Some(null_fallback) = &mut self.null_fallback
        {
            traversed = null_fallback.eval(ctx, probing, &traversed, Value::Null);
            if probing {
                trace!(val = ?traversed, "null_fallback");
            }
        }
        if let Some(mapper) = &mut self.map {
            traversed = mapper.eval(ctx, probing, traversed);
            if probing {
                trace!(val = ?traversed, "mapped");
            }
        }
        if let Some(aggr) = &self.aggregation {
            traversed = match aggr.as_str() {
                "length" => match traversed {
                    Value::Array(arr) => json!(arr.len()),
                    Value::Object(obj) => json!(obj.len()),
                    _ => Value::Null,
                },
                _ => traversed,
            };
            if probing {
                trace!(val = ?traversed, "length");
            }
        }
        if let Some(object_ingest) = &mut self.object {
            object_ingest.eval(ctx, probing, &traversed, existing_output_value)
        } else if let Some(liquid_str) = &self.liquid {
            let template = self
                .liquid_cache
                .get_or_insert_with(|| build_and_parse(liquid_str));
            let globals = liquid::object!({
                "value": traversed,
                "context": ctx.obj,
            });
            let rendered = template.render(&globals).unwrap();
            if probing {
                trace!(val = rendered, "rendered");
            }
            Value::String(rendered)
        } else {
            traversed
        }
    }
}

#[derive(Deserialize)]
pub struct FileIngestion {
    root: String,
    nesting: String,
    nesting_key: Option<String>,
    partitioned_by: Option<String>,
    #[serde(default)]
    path_prefix: String,
    filename_key: Option<String>,
    value_lookup: Option<String>,
}

pub struct RepoIngestion {
    pub config: RepoIngestionConfig,
    pub state: IngestionState,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ConcisePerFileInfo<T: Ord> {
    pub path_kind: T,
    pub is_dir: bool,
    pub file_size: u64,
    pub bugzilla_component: Option<(T, T)>,
    pub subsystem: Option<T>,
    pub tags: Vec<T>,
    pub description: Option<String>,
    pub info: Value,
    pub coverage: Option<code_coverage_report::NodeMetadata>,
    /// The platform families (see `platform_family`) whose builds analyzed,
    /// packaged or registered as tests the file, if only some of the tree's
    /// did (see `RepoIngestion::ingest_platforms`), ex: `["android"]` for
    /// netwerk/system/android's files, or `["linux", "mac", "windows"]` for
    /// browser/'s tests; `[ALL_PLATFORMS]` for a file every family's builds
    /// do; and none for a file none of them do, as far as their lists say
    /// (ex: reftests, docs, build files), which has no platform data.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub platforms: Vec<T>,
}

/// The `ConcisePerFileInfo::platforms` of a file which every platform family's
/// builds analyze, package or register as tests (rather than its families,
/// which `platform:` and `platform-only:` then needn't compare with the tree's;
/// see `PlatformFilter::keeps`).
pub const ALL_PLATFORMS: &str = "all";

/// The family of a platform the tree's builds are for (see
/// `ConcisePerFileInfo::platforms`): "android", "ios", "linux", "mac" or
/// "windows" (ex: of "android-aarch64", "macosx64-aarch64-opt" or "win64"),
/// else its name's first part.
pub fn platform_family(platform: &str) -> String {
    let first = platform.split('-').next().unwrap_or(platform);
    match first {
        "android" => "android",
        "ios" => "ios",
        "linux" | "linux64" | "linux32" => "linux",
        "macosx" | "macosx64" | "mac" => "mac",
        "win" | "win64" | "win32" => "windows",
        _ => first,
    }
    .to_string()
}

/// The order of platform families, for listing them (others after these,
/// alphabetically).
pub fn platform_family_order(family: &str) -> (usize, &str) {
    let order = ["android", "ios", "linux", "mac", "windows"];
    (
        order
            .iter()
            .position(|f| *f == family)
            .unwrap_or(order.len()),
        family,
    )
}

/// A platform family's name for people (ex: "iOS"), see `platform_family`.
pub fn platform_family_name(family: &str) -> String {
    match family {
        "android" => "Android".to_string(),
        "ios" => "iOS".to_string(),
        "linux" => "Linux".to_string(),
        "mac" => "Mac".to_string(),
        "windows" => "Windows".to_string(),
        _ => family.to_string(),
    }
}

/// An install manifest's (mozpack's `InstallManifest`, ex: a build's
/// `_build_manifests/install/_test_files`, its tests' files) sources: its
/// links', copies' and preprocessed files' source paths, and its patterns'
/// (their base directories joined with their patterns, ex:
/// `dom/base/test/file_*.html`), as the tree's configuration normalized
/// them (relative to the source directory; its objdir's, under
/// `__GENERATED__/`).  Its first line is its format's version; each other
/// line is an entry's type and fields, separated by U+001F: a link (1) or a
/// copy (2) has its destination and source, a pattern link (5) or copy (6)
/// its key, base, pattern and destination, and a preprocessed file (7) its
/// destination and source, then others.
pub fn install_manifest_sources(text: &str) -> (Vec<String>, Vec<String>) {
    let normalize = |path: &str| -> Option<String> {
        let path = path.replace('\\', "/");
        let mut parts: Vec<&str> = vec![];
        for part in path.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    parts.pop()?;
                }
                part => parts.push(part),
            }
        }
        // (Paths the configuration didn't normalize, ex: an unexpected
        // checkout's, aren't the tree's.)
        if path.starts_with('/') || parts.first().is_none_or(|first| first.contains(':')) {
            return None;
        }
        Some(parts.join("/"))
    };
    let mut paths = vec![];
    let mut patterns = vec![];
    for line in text.lines().skip(1) {
        let fields: Vec<&str> = line.trim_end_matches('\r').split('\u{1f}').collect();
        match fields.as_slice() {
            ["1" | "2" | "7", _dest, source, ..] => paths.extend(normalize(source)),
            ["5" | "6", _key, base, pattern, ..] => {
                patterns.extend(normalize(&format!("{}/{}", base, pattern)))
            }
            _ => {}
        }
    }
    (paths, patterns)
}

/// Whether a path or a part of one is a glob (see `install_pattern_matches`).
fn is_glob(path: &str) -> bool {
    path.contains(['*', '?', '[', '{'])
}

/// The tree's files an install manifest's pattern (see
/// `install_manifest_sources`), or a chrome map's source pattern, installs,
/// as mozpack matches them: `*` within a path's part, `**` across parts (as a
/// part of its own; within a part, ex: `extensions/**.xpi`, it's a `*`), and
/// a pattern matching a directory matching its files.
fn install_pattern_matches(
    concise: &BTreeMap<Ustr, ConcisePerFileInfo<Ustr>>,
    pattern: &str,
) -> Vec<Ustr> {
    let pattern = pattern
        .split('/')
        .map(|part| {
            if part == "**" || !part.contains("**") {
                return part.to_string();
            }
            let mut collapsed = String::new();
            for c in part.chars() {
                if !(c == '*' && collapsed.ends_with('*')) {
                    collapsed.push(c);
                }
            }
            collapsed
        })
        .collect::<Vec<_>>()
        .join("/");
    let pattern = pattern.as_str();
    let prefix: Vec<&str> = pattern
        .split('/')
        .take_while(|part| !is_glob(part))
        .collect();
    let prefix = prefix.join("/");
    let build = |glob: &str| {
        globset::GlobBuilder::new(glob)
            .literal_separator(true)
            .build()
            .ok()
            .map(|glob| glob.compile_matcher())
    };
    let (Some(matcher), Some(within)) = (build(pattern), build(&format!("{}/**", pattern))) else {
        return vec![];
    };
    let start = ustr(&prefix);
    concise
        .range(start..)
        .take_while(|(path, _)| path.as_str().starts_with(prefix.as_str()))
        .filter(|(path, info)| {
            !info.is_dir && (matcher.is_match(path.as_str()) || within.is_match(path.as_str()))
        })
        .map(|(path, _)| *path)
        .collect()
}

impl ConcisePerFileInfo<Ustr> {
    fn default_is_dir(is_dir: bool) -> Self {
        ConcisePerFileInfo {
            path_kind: ustr(""),
            is_dir,
            file_size: 0,
            bugzilla_component: None,
            subsystem: None,
            tags: vec![],
            description: None,
            info: json!({}),
            coverage: None,
            platforms: vec![],
        }
    }
}

#[derive(Deserialize, Serialize)]
pub struct DetailedPerFileInfo {
    pub is_dir: bool,
    pub info: Value,
}

impl DetailedPerFileInfo {
    fn default_is_dir(is_dir: bool) -> Self {
        DetailedPerFileInfo {
            is_dir,
            info: json!({}),
        }
    }
}

pub struct IngestionState {
    pub concise_per_file: BTreeMap<Ustr, ConcisePerFileInfo<Ustr>>,
    pub detailed_per_file: BTreeMap<Ustr, DetailedPerFileInfo>,
}

fn write_json_to_file<T: Serialize>(val: &T, path: &str) -> Option<()> {
    let file = File::create(path).ok()?;
    let writer = BufWriter::new(file);
    to_writer(writer, val).ok()?;
    Some(())
}

impl IngestionState {
    /// Call the helper function with the concise and detailed storages for the
    /// given path, creating the entries if they do not exist.
    pub fn with_file_info<F>(&mut self, path: &Ustr, is_dir: bool, f: F)
    where
        F: FnOnce(&mut ConcisePerFileInfo<Ustr>, &mut DetailedPerFileInfo),
    {
        let concise_storage = self
            .concise_per_file
            .entry(*path)
            .or_insert_with(|| ConcisePerFileInfo::default_is_dir(is_dir));

        let detailed_storage = self
            .detailed_per_file
            .entry(*path)
            .or_insert_with(|| DetailedPerFileInfo::default_is_dir(is_dir));

        f(concise_storage, detailed_storage);
    }

    pub fn write_out_concise_file_info(&self, index_path: &str) {
        let output_fname = format!("{}/concise-per-file-info.json", index_path);
        write_json_to_file(&self.concise_per_file, &output_fname);
    }

    pub fn write_out_and_drop_detailed_file_info(&mut self, index_path: &str) {
        for (path, detailed_info) in &self.detailed_per_file {
            let detailed_file_info_fname = if detailed_info.is_dir {
                // We flatten the directories because we already need to do name
                // transforming so we leverage the invariant that there should
                // never be consecutive slashes to normalize them to "_" after
                // doubling existing "_"s.
                format!(
                    "{}/detailed-per-dir-info/{}",
                    index_path,
                    path.replace("_", "__").replace("/", "_")
                )
            } else {
                format!("{}/detailed-per-file-info/{}", index_path, path)
            };

            // We haven't actually bothered to create this directory tree anywhere,
            // and we expect to be sparsely populating it, so just do the mkdir -p
            // ourself here.
            let detailed_path = std::path::Path::new(&detailed_file_info_fname);
            let parent_path = match detailed_path.parent() {
                Some(p) => p,
                None => {
                    warn!("Unable to derive parent of {}", detailed_file_info_fname);
                    continue;
                }
            };
            if let Err(e) = std::fs::create_dir_all(parent_path) {
                warn!(
                    "Problem creating parent of {}: {}",
                    detailed_file_info_fname, e
                );
                continue;
            }

            write_json_to_file(detailed_info, &detailed_file_info_fname);
        }
        self.detailed_per_file.clear();
    }
}

/// What `RepoIngestion::ingest_file_list_and_apply_heuristics` finds of a
/// file (see `scan_file`).
enum FileScan {
    /// Its metadata couldn't be read (`ignore`: as the tree expects, so it's
    /// only info).
    Missing {
        raw_file_path: String,
        error: std::io::Error,
        ignore: bool,
    },
    /// Its description's file couldn't be created (so it has no info).
    DescriptionUnwritable {
        description_fname: String,
        error: std::io::Error,
    },
    Found {
        path_kind: Ustr,
        file_size: u64,
        description: Option<String>,
        coverage: Option<code_coverage_report::NodeMetadata>,
        /// Whether it's minified (see `is_minified`).
        minified: bool,
    },
}

/// The tag of the files whose text is minified (see `is_minified`), whose
/// results' lines aren't shown (see `cmd_augment_results`).
pub const MINIFIED_TAG: &str = "minified";
/// A minified file's longest line has at least this many characters, and its
/// lines more than `MINIFIED_AVERAGE_LINE` on average.
pub const MINIFIED_LONGEST_LINE: usize = 10_000;
pub const MINIFIED_AVERAGE_LINE: usize = 500;

/// Whether `contents` are minified (ex: a bundle of JavaScript, or a
/// stylesheet, on a line), or otherwise of very long lines (ex: a data
/// file's): its longest line has at least `MINIFIED_LONGEST_LINE` characters,
/// and its lines more than `MINIFIED_AVERAGE_LINE` on average.  (Not an
/// ordinary file with a few long lines, ex: testing/talos's kraken
/// test-contents.js, whose lines are only cut in excerpts; see
/// `chunked_gzip::LONG_LINE_CHARS`.)
pub fn is_minified(contents: &str) -> bool {
    // (By bytes first, which are at least as many as characters, so most
    // files are only measured.)
    if contents.len() < MINIFIED_LONGEST_LINE {
        return false;
    }
    let lines = contents.lines().count().max(1);
    let longest_bytes = contents.lines().map(str::len).max().unwrap_or(0);
    if longest_bytes < MINIFIED_LONGEST_LINE || contents.len() / lines <= MINIFIED_AVERAGE_LINE {
        return false;
    }
    let longest = contents
        .lines()
        .filter(|line| line.len() >= MINIFIED_LONGEST_LINE)
        .map(|line| line.chars().count())
        .max()
        .unwrap_or(0);
    longest >= MINIFIED_LONGEST_LINE && contents.chars().count() / lines > MINIFIED_AVERAGE_LINE
}

/// A file's path kind, size, description (written to its description file),
/// and coverage (at the coverage repo's `coverage_rev`, if any).
fn scan_file(
    file_path: &Ustr,
    pathkind: &BTreeMap<Ustr, PathKindConfig>,
    tree_config: &TreeConfig,
    coverage_rev: Option<&str>,
) -> FileScan {
    let path_kind = heuristic_path_kind(pathkind, file_path);
    let raw_file_path = tree_config.find_source_file(file_path);
    let path_wrapper = Path::new(&raw_file_path);
    let metadata = match fs::symlink_metadata(path_wrapper) {
        Ok(m) => m,
        Err(error) => {
            let ignore = tree_config.should_ignore_missing_file(&raw_file_path);
            return FileScan::Missing {
                raw_file_path,
                error,
                ignore,
            };
        }
    };
    let file_size = metadata.len();
    let mut minified = false;
    let description = match fs::read_to_string(&raw_file_path) {
        Ok(contents) => {
            minified = is_minified(&contents);
            let format = select_formatting(&raw_file_path);
            let maybe_description = describe_file(&contents, path_wrapper, &format);
            if let Some(ref description) = maybe_description {
                let description_fname =
                    format!("{}/description/{}", tree_config.paths.index_path, file_path);
                let description_file = match File::create(&description_fname) {
                    Ok(df) => df,
                    Err(error) => {
                        return FileScan::DescriptionUnwritable {
                            description_fname,
                            error,
                        };
                    }
                };
                let desc_writer = BufWriter::new(description_file);
                let file_description = json!({
                    "description": description,
                });
                to_writer(desc_writer, &file_description).unwrap();
            }
            maybe_description
        }
        Err(_) => None,
    };
    let coverage = coverage_rev
        .and_then(|rev| coverage_summary(tree_config.git.as_ref(), rev, file_path.as_str()));
    FileScan::Found {
        path_kind,
        file_size,
        description,
        coverage,
        minified,
    }
}

impl RepoIngestion {
    pub fn new(config_str: &str) -> Result<RepoIngestion, String> {
        let config: RepoIngestionConfig =
            toml::from_str(config_str).map_err(|err| err.to_string())?;

        Ok(RepoIngestion {
            config,
            state: IngestionState {
                concise_per_file: BTreeMap::new(),
                detailed_per_file: BTreeMap::new(),
            },
        })
    }

    /// Process the file list of all files (not just files with analysis data)
    /// and apply both path kind heuristics based on the path as well as loading
    /// the file contents to perform trivial processing like having our
    /// `describe_file` mechanism try and derive a snippet.
    ///
    /// The describe mechanism previously happened during the output-file stage.
    pub fn ingest_file_list_and_apply_heuristics(
        &mut self,
        files: &Vec<Ustr>,
        tree_config: &TreeConfig,
    ) {
        // Each file's size, description (written to its description file)
        // and coverage, found in parallel, and applied, with their problems
        // logged, in order: stat-ing and reading every file of firefox's tree
        // (and reading the git repo's HEAD again for each one's coverage) on
        // one thread took 41-77 s of crossref, ~5 syscalls a file.
        let coverage_rev = coverage_rev_for_head(tree_config.git.as_ref());
        let pathkind = &self.config.pathkind;
        let scans: Vec<FileScan> = files
            .par_iter()
            .map(|file_path| scan_file(file_path, pathkind, tree_config, coverage_rev.as_deref()))
            .collect();
        for (file_path, scan) in files.iter().zip(scans) {
            match scan {
                FileScan::Missing {
                    raw_file_path,
                    error,
                    ignore,
                } => {
                    if ignore {
                        info!(
                            "Problem gathering metadata for {}: {}",
                            raw_file_path, error
                        );
                    } else {
                        warn!(
                            "Problem gathering metadata for {}: {}",
                            raw_file_path, error
                        );
                    }
                }
                FileScan::DescriptionUnwritable {
                    description_fname,
                    error,
                } => {
                    warn!(
                        "Problem creating description file {}: {}",
                        description_fname, error
                    );
                }
                FileScan::Found {
                    path_kind,
                    file_size,
                    description,
                    coverage,
                    minified,
                } => {
                    self.state.with_file_info(file_path, false, |pfi, _dfi| {
                        pfi.path_kind = path_kind;
                        pfi.description = description;
                        pfi.file_size = file_size;
                        pfi.coverage = coverage;
                        let tag = ustr(MINIFIED_TAG);
                        if let (true, Err(pos)) = (minified, pfi.tags.binary_search(&tag)) {
                            pfi.tags.insert(pos, tag);
                        }
                    });
                }
            }
        }
    }

    /// Note the platform families (see `platform_family`) whose builds
    /// analyzed, packaged or registered as tests each file, from the index's
    /// lists of the tree's platforms' builds' files, which the tree's
    /// configuration writes from their artifacts: each platform's analyzed
    /// files (`analysis-files-PLATFORM.list`, ex: its C++, Rust, Java and
    /// Kotlin files, with `./` prefixes), its build's chrome map
    /// (`PLATFORM.chrome-map.json`, whose third object maps the build's
    /// packaged files to their sources, ex: JS modules, CSS, headers, as its
    /// moz.build files' conditions chose them, or patterns of them, as
    /// mozpack matches them, ex: a built-in add-on's
    /// `browser/extensions/pictureinpicture/video-wrappers/**`), the sources
    /// its other builds package (`PLATFORM.packaged.list`, which the
    /// configuration keeps, ex: Android's Gradle builds' copy of
    /// browser/extensions/webcompat/: paths or patterns, one per line, and,
    /// after `!`, patterns of files they don't package after all, ex: the
    /// Gradle build's excludes) and its build's tests' install
    /// manifest (`PLATFORM.test-files.map`, see `install_manifest_sources`:
    /// the manifests, tests and support files of the tests its moz.build
    /// files register, ex: no browser/ tests for Android's builds, which
    /// don't build browser/, whatever the tests' manifests' skip-ifs say),
    /// and its build's generated files (`generated-files-PLATFORM.list`, with
    /// `./` prefixes): the generated files themselves, as the tree has the
    /// ones whose platforms' builds' copies were the same, in one file of
    /// `__GENERATED__/` (see the configuration's collapse-generated-files.py:
    /// ex: XPIDL's `__GENERATED__/dist/include/nsIFoo.h`, every platform's,
    /// or a Windows-only header, though its path has no platform in it), and
    /// the IDL files they were generated from, by their names (if no other
    /// IDL file has them): XPIDL's `nsIFoo.h` for nsIFoo.idl, IPDL's `PFoo.h`
    /// or `PFoo.cpp` for PFoo.ipdl and `Foo.h` for Foo.ipdlh, and WebIDL's
    /// `FooBinding.h` for Foo.webidl, as their moz.build files' conditions
    /// chose them.  A generated file whose builds' copies were different is
    /// in each platform's directory, `__GENERATED__/__PLATFORM__/` (ex:
    /// `__GENERATED__/__win64-opt__/dist/include/mozilla-config.h`), which
    /// says whose it is, whether or not there are lists.  So it notes each file's
    /// families (see `ConcisePerFileInfo::platforms`): those of the files
    /// only some of the families have, and `ALL_PLATFORMS` for those all of
    /// them have.  The tree's platforms are those with analyzed files' lists
    /// (not other chrome maps, ex: the tests tree's fixtures).  A family none
    /// of whose platforms has a kind of list (ex: tests' maps, which builds
    /// before they uploaded them don't have) might have any of that kind's
    /// files (but that doesn't make a file all of them have).  Returns the
    /// families, how many files only some of them have, and how many all of
    /// them have.
    pub fn ingest_platforms(&mut self, index_path: &str) -> (Vec<String>, usize, usize) {
        // (The kinds of lists, as indices: analyzed files', chrome maps (and
        // other packaged files' lists), tests' maps and generated files'.)
        const ANALYZED: usize = 0;
        const PACKAGED: usize = 1;
        const TESTS: usize = 2;
        const GENERATED: usize = 3;
        // (A generated file in a platform's directory, by its path.)
        const GENERATED_PATH: usize = 4;
        let kinds = [
            ("analysis-files-", ".list", ANALYZED),
            ("", ".chrome-map.json", PACKAGED),
            ("", ".packaged.list", PACKAGED),
            ("", ".test-files.map", TESTS),
            ("generated-files-", ".list", GENERATED),
        ];
        // (Each platform's lists: its name, its file, and its kind.)
        let mut found: Vec<(String, std::path::PathBuf, usize)> = vec![];
        if let Ok(entries) = fs::read_dir(index_path) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if let Some((platform, kind)) = kinds.iter().find_map(|(prefix, suffix, kind)| {
                    let platform = name.strip_prefix(prefix)?.strip_suffix(suffix)?;
                    Some((platform.to_string(), *kind))
                }) {
                    found.push((platform, entry.path(), kind));
                }
            }
        }
        // (Only the platforms with analyzed files' lists.)
        let listed: std::collections::HashSet<String> = found
            .iter()
            .filter(|(_, _, kind)| *kind == ANALYZED)
            .map(|(platform, _, _)| platform.clone())
            .collect();
        let sources: Vec<(String, std::path::PathBuf, usize)> = found
            .into_iter()
            .filter(|(platform, _, _)| listed.contains(platform))
            .map(|(platform, file, kind)| (platform_family(&platform), file, kind))
            .collect();
        let mut families: Vec<String> = sources
            .iter()
            .map(|(family, _, _)| family.clone())
            .collect();
        families.sort_by(|a, b| platform_family_order(a).cmp(&platform_family_order(b)));
        families.dedup();
        if families.len() < 2 || families.len() > 32 {
            return (families, 0, 0);
        }
        let every = (1u32 << families.len()) - 1;
        let family_bit = |family: &str| 1u32 << families.iter().position(|f| f == family).unwrap();
        // (Each kind's families, as bits of their indices in `families`; a
        // generated file's platform's directory is every family's kind.)
        let mut kind_families = [0u32; 5];
        for (family, _, kind) in &sources {
            kind_families[*kind] |= family_bit(family);
        }
        kind_families[GENERATED_PATH] = every;
        // (Each file's families, and the kinds of lists it was in, as bits.)
        let mut built: std::collections::HashMap<Ustr, (u32, u8)> =
            std::collections::HashMap::new();
        let concise = &self.state.concise_per_file;
        let mut note = |path: &str, bit: u32, kind: usize| {
            let path = path.strip_prefix("./").unwrap_or(path);
            if let Some(path) = ustr::existing_ustr(path)
                && concise.get(&path).is_some_and(|info| !info.is_dir)
            {
                let entry = built.entry(path).or_default();
                entry.0 |= bit;
                entry.1 |= 1 << kind;
            }
        };
        // (The tree's IDL files by their names, if no other one has theirs,
        // for generated files' lists.)
        let mut idl_files: Option<std::collections::HashMap<&str, Option<Ustr>>> = None;
        for (family, file, kind) in &sources {
            let bit = family_bit(family);
            let Ok(text) = fs::read_to_string(file) else {
                continue;
            };
            match *kind {
                GENERATED => {
                    let idl_files = idl_files.get_or_insert_with(|| {
                        let mut by_name = std::collections::HashMap::new();
                        for path in concise.keys() {
                            let name = path.as_str().rsplit('/').next().unwrap_or_default();
                            if name.ends_with(".idl")
                                || name.ends_with(".ipdl")
                                || name.ends_with(".ipdlh")
                                || name.ends_with(".webidl")
                            {
                                by_name
                                    .entry(name)
                                    .and_modify(|only: &mut Option<Ustr>| *only = None)
                                    .or_insert(Some(*path));
                            }
                        }
                        by_name
                    });
                    for line in text.lines() {
                        // (The generated file, if its builds' copies were
                        // the same.)
                        let generated = line.strip_prefix("./").unwrap_or(line);
                        note(&format!("__GENERATED__/{}", generated), bit, GENERATED);
                        let name = line.rsplit('/').next().unwrap_or(line);
                        let Some(stem) = name
                            .strip_suffix(".h")
                            .or_else(|| name.strip_suffix(".cpp"))
                        else {
                            continue;
                        };
                        let mut idl_names = vec![
                            format!("{}.idl", stem),
                            format!("{}.ipdl", stem),
                            format!("{}.ipdlh", stem),
                        ];
                        if let Some(interface) = stem.strip_suffix("Binding") {
                            idl_names.push(format!("{}.webidl", interface));
                        }
                        for idl_name in idl_names {
                            if let Some(Some(path)) = idl_files.get(idl_name.as_str()) {
                                note(path.as_str(), bit, GENERATED);
                            }
                        }
                    }
                }
                PACKAGED if file.to_string_lossy().ends_with(".packaged.list") => {
                    // (Paths or patterns, one per line, and patterns, after
                    // `!`, of files which aren't packaged after all, ex: a
                    // Gradle build's excludes.)
                    let mut included = std::collections::BTreeSet::new();
                    let mut excluded = std::collections::BTreeSet::new();
                    for line in text.lines().map(str::trim) {
                        if line.is_empty() || line.starts_with('#') {
                            continue;
                        }
                        match line.strip_prefix('!') {
                            Some(pattern) => {
                                excluded.extend(install_pattern_matches(concise, pattern.trim()))
                            }
                            None => included.extend(install_pattern_matches(concise, line)),
                        }
                    }
                    for path in included.difference(&excluded) {
                        note(path.as_str(), bit, PACKAGED);
                    }
                }
                PACKAGED => {
                    let Ok(map) = from_str::<Value>(&text) else {
                        continue;
                    };
                    let packaged = map.get(2).and_then(Value::as_object);
                    for source in packaged.into_iter().flat_map(|packaged| packaged.values()) {
                        let Some(path) = source.get(0).and_then(Value::as_str) else {
                            continue;
                        };
                        // (Ex: a built-in add-on's directories, as
                        // `browser/extensions/pictureinpicture/video-wrappers/**`.)
                        if is_glob(path) {
                            for path in install_pattern_matches(concise, path) {
                                note(path.as_str(), bit, PACKAGED);
                            }
                        } else {
                            note(path, bit, PACKAGED);
                        }
                    }
                }
                TESTS => {
                    let (paths, patterns) = install_manifest_sources(&text);
                    for path in paths {
                        // (A link of a directory installs its files.)
                        let is_dir = ustr::existing_ustr(&path)
                            .and_then(|path| concise.get(&path))
                            .is_some_and(|info| info.is_dir);
                        if is_dir {
                            for path in install_pattern_matches(concise, &path) {
                                note(path.as_str(), bit, TESTS);
                            }
                        } else {
                            note(&path, bit, TESTS);
                        }
                    }
                    for pattern in patterns {
                        for path in install_pattern_matches(concise, &pattern) {
                            note(path.as_str(), bit, TESTS);
                        }
                    }
                }
                _ => {
                    for line in text.lines() {
                        note(line, bit, ANALYZED);
                    }
                }
            }
        }
        // (The generated files in a platform's directory, its family's.)
        let in_platform_dirs: Vec<(Ustr, u32)> = concise
            .keys()
            .filter_map(|path| {
                let (platform, _) = path
                    .as_str()
                    .strip_prefix("__GENERATED__/__")?
                    .split_once("__/")?;
                let family = platform_family(platform);
                let index = families.iter().position(|f| *f == family)?;
                Some((*path, 1u32 << index))
            })
            .collect();
        for (path, bit) in in_platform_dirs {
            note(path.as_str(), bit, GENERATED_PATH);
        }
        let (mut specific, mut everywhere) = (0, 0);
        for (path, (bits, kinds_noted)) in built {
            let Some(info) = self.state.concise_per_file.get_mut(&path) else {
                continue;
            };
            if bits == every {
                info.platforms = vec![ustr(ALL_PLATFORMS)];
                everywhere += 1;
                continue;
            }
            // (The families which might have the file, as they have no list
            // of a kind it was in: if they're the rest, that's no platform
            // data.)
            let unknown = (0..kind_families.len())
                .filter(|kind| kinds_noted & (1 << kind) != 0)
                .fold(0, |unknown, kind| unknown | (every & !kind_families[kind]));
            let bits = bits | unknown;
            if bits == every {
                continue;
            }
            info.platforms = families
                .iter()
                .enumerate()
                .filter(|(i, _)| bits & (1 << i) != 0)
                .map(|(_, family)| ustr(family))
                .collect();
            specific += 1;
        }
        (families, specific, everywhere)
    }

    pub fn ingest_dir_list(&mut self, dirs: &Vec<Ustr>, tree_config: &TreeConfig) {
        let coverage_rev = coverage_rev_for_head(tree_config.git.as_ref());
        for dir_path in dirs {
            self.state.with_file_info(dir_path, true, |cfi, _dfi| {
                cfi.coverage = coverage_rev.as_deref().and_then(|rev| {
                    coverage_summary(tree_config.git.as_ref(), rev, dir_path.as_str())
                });
            });
        }
    }

    pub fn ingest_files<F>(&mut self, maybe_read_file: F) -> Result<(), String>
    where
        F: Fn(&str, &str) -> Result<Option<String>, &'static str>,
    {
        let probe_config = ProbeConfig::new_from_env();

        let find_file = |descriptors: &Vec<SourceDescriptor>| -> Result<Option<String>, String> {
            for desc in descriptors {
                match maybe_read_file(&desc.root, &desc.file) {
                    Ok(Some(contents)) => {
                        return Ok(Some(contents));
                    }
                    Ok(None) => {}
                    Err(_) => {
                        return Err(format!(
                            "Problem reading '{}' from root '{}'",
                            desc.file, desc.root
                        ));
                    }
                }
            }

            Ok(None)
        };

        // ### Text Files
        let mut textfile_sources = vec![];
        for (name, config) in &self.config.textfile {
            if let Some(contents) = find_file(&config.source)? {
                textfile_sources.push((name.clone(), contents));
            }
        }
        for (name, contents) in textfile_sources {
            self.ingest_textfile_data(&name, contents, &probe_config)?;
        }

        // ### JSON Files
        let mut jsonfile_sources = vec![];
        for (name, config) in &self.config.jsonfile {
            if let Some(str_contents) = find_file(&config.source)? {
                let val: Value = match from_str(&str_contents) {
                    Err(e) => {
                        return Err(format!("JSON parsing problem for '{}': {:}", name, e));
                    }
                    Ok(v) => v,
                };
                jsonfile_sources.push((name.clone(), val));
            }
        }
        for (name, mut value) in jsonfile_sources {
            self.ingest_jsonfile_data(&name, &mut value, &probe_config)?;
        }

        Ok(())
    }

    pub fn ingest_textfile_data(
        &mut self,
        name: &str,
        file_contents: String,
        probe_config: &ProbeConfig,
    ) -> Result<(), String> {
        let config = match self.config.textfile.get(name) {
            Some(config) => config,
            None => {
                return Err(format!("No config for {}", name));
            }
        };
        info!(
            "Processing text file: {} using format {}",
            name, &config.format
        );

        match config.format.as_str() {
            "file-list" => {
                let globber = GlobbingFileList::new(file_contents);

                for (path, concise) in &mut self.state.concise_per_file {
                    let probing = probe_config.should_probe_path(path);

                    // Apply path extension pre-filter.
                    if let Some(exts) = &config.filter_input_ext {
                        if let Some(idx) = path.rfind('.') {
                            let ext = ustr(&path[idx + 1..]);
                            if exts.iter().any(|x| x == &ext) {
                                // good!
                            } else {
                                continue;
                            }
                        } else {
                            continue;
                        }
                    }

                    // Now apply the glob filter.
                    if !globber.is_match(path) {
                        if probing {
                            trace!("'{}' did not match", path);
                        }
                        continue;
                    } else if probing {
                        trace!("'{}' matched", path);
                    }

                    // It matches if we're here.
                    if let Some(tag) = config.apply_tag {
                        match concise.tags.binary_search(&tag) {
                            Ok(_) => {} // nothing to do, tag already present
                            Err(pos) => {
                                concise.tags.insert(pos, tag);
                            }
                        }
                    }
                    if let Some(tag) = config.remove_tag {
                        match concise.tags.binary_search(&tag) {
                            Ok(pos) => {
                                concise.tags.remove(pos);
                            }
                            Err(_pos) => {} // Nothing to do, tag is not present.
                        }
                    }
                }
                Ok(())
            }
            x => Err(format!("Unsupported file format '{}'", x)),
        }
    }

    /// Destructively ingest the given value for the given filename if we have a configuration
    /// entry for it.  The filename should just be the basename, without any dirname.
    ///
    /// Note: We can probably move this to just take a
    ///
    /// `input_val` is a `&mut Value` which we will use `take()` on, mutating
    /// the JSON in place and then consuming the data-structure to the extent
    /// possible to reduce allocations.  But practically speaking this class is
    /// going to tend to be a bit clone-heavy because of the generic nature of
    /// the concise/detailed data traversals which, although they could `take()`
    /// things, currently clone them because we don't actually care about the
    /// waste enough to impose a "you can only consume each piece of data once"
    /// restriction on the impl.  That seems like the kind of thing that would
    /// be super annoying for people.
    pub fn ingest_jsonfile_data(
        &mut self,
        name: &str,
        input_val: &mut Value,
        probe_config: &ProbeConfig,
    ) -> Result<(), String> {
        info!("Processing JSON file: {}", name);
        let config = match self.config.jsonfile.get_mut(name) {
            Some(config) => config,
            None => {
                return Err(format!("No config for {}", name));
            }
        };

        let mut lookups = None;
        if let Some(value_lookup) = &config.ingestion.value_lookup {
            match input_val.pointer_mut(value_lookup) {
                Some(Value::Object(obj)) => {
                    lookups = Some(obj.clone());
                }
                _ => {
                    return Err(format!("Unable to locate value lookup '{}'", value_lookup));
                }
            }
        }

        let mut root = match input_val.pointer_mut(&config.ingestion.root) {
            Some(v) => v.take(),
            None => {
                return Err(format!(
                    "Unable to find root of '{}'",
                    config.ingestion.root
                ));
            }
        };

        match config.ingestion.nesting.as_str() {
            // Used by:
            // - bugzilla mapping, uses the lookup
            // - wpt MANIFEST.json files, uses the
            "hierarchical-dict-dirs-are-dicts-files-are-values" => {
                let path_prefix = config.ingestion.path_prefix.clone();
                if let Some(_partition_key) = config.ingestion.partitioned_by.clone() {
                    if let Value::Object(obj) = root {
                        for (_, partitioned_root) in obj {
                            self.state.recurse_dir_dict_with_lookup(
                                config,
                                probe_config,
                                &lookups,
                                &path_prefix,
                                partitioned_root,
                            )?;
                        }
                    }
                    Ok(())
                } else {
                    self.state.recurse_dir_dict_with_lookup(
                        config,
                        probe_config,
                        &lookups,
                        &path_prefix,
                        root,
                    )
                }
            }
            "boring-dict-of-arrays" => {
                // for the path_prefix, normalize a trailing "/" onto it for
                // consistency with the path_so_far-based mechanisms.
                if let (Some(path_key), path_prefix, Value::Object(root_obj)) = (
                    &config.ingestion.nesting_key.clone(),
                    if config.ingestion.path_prefix.is_empty() {
                        "".to_string()
                    } else {
                        format!("{}/", config.ingestion.path_prefix)
                    },
                    root,
                ) {
                    // The serde Map wrapper lacks `into_values` so we destructure.
                    for (_, result_array_val) in root_obj.into_iter() {
                        if let Value::Array(result_array) = result_array_val {
                            for val in result_array {
                                if let Some(Value::String(path)) = val.get(path_key) {
                                    self.state.eval_file_values(
                                        config,
                                        probe_config,
                                        false,
                                        &ustr(&format!("{}{}", &path_prefix, path)),
                                        false,
                                        false,
                                        &val,
                                    );
                                }
                            }
                        }
                    }
                    Ok(())
                } else {
                    Err(format!(
                        "nesting_key required for {}",
                        config.ingestion.nesting
                    ))
                }
            }
            "flat-dir-dict-files-are-keys" => {
                if let (Some(children_key), filename_key, Value::Object(root_obj)) = (
                    &config.ingestion.nesting_key.clone(),
                    config.ingestion.filename_key.clone(),
                    root.take(),
                ) {
                    // If there's a path_prefix, normalize a trailing "/" onto it
                    // for consistency with our path_so_far-based mechanisms.
                    let use_path_prefix = if config.ingestion.path_prefix.is_empty() {
                        "".to_string()
                    } else {
                        format!("{}/", config.ingestion.path_prefix)
                    };
                    for (dir_path, dir_obj) in root_obj.into_iter() {
                        if let Some(Value::Object(file_list_obj)) = dir_obj.get(children_key) {
                            // note: I'm skipping the take() step here because lazy.
                            for (filename, file_contents) in file_list_obj {
                                let use_filename = match &filename_key {
                                    Some(key) => {
                                        if let Some(Value::String(s)) = file_contents.get(key) {
                                            s
                                        } else {
                                            continue;
                                        }
                                    }
                                    _ => filename,
                                };
                                let path =
                                    format!("{}{}/{}", use_path_prefix, dir_path, use_filename);
                                self.state.eval_file_values(
                                    config,
                                    probe_config,
                                    false,
                                    &ustr(&path),
                                    false,
                                    false,
                                    file_contents,
                                );
                            }
                        }
                    }
                    Ok(())
                } else {
                    Err(format!(
                        "nesting_key required for {}",
                        config.ingestion.nesting
                    ))
                }
            }
            _ => Err(format!(
                "no such nesting strategy: {}",
                config.ingestion.nesting
            )),
        }
    }
}

impl IngestionState {
    #[allow(clippy::too_many_arguments)]
    pub fn eval_file_values(
        &mut self,
        config: &mut JsonFileConfig,
        probe_config: &ProbeConfig,
        parent_probing: bool,
        path: &Ustr,
        create_if_does_not_exist: bool,
        is_dir: bool,
        file_val: &Value,
    ) {
        let ctx = EvalContext {
            obj: liquid::object!({
                "path": path,
            }),
            probe: probe_config,
        };

        let probing = parent_probing || ctx.probe.should_probe_path(path);

        let concise_entry = self.concise_per_file.entry(*path);
        if let Entry::Vacant(_) = &concise_entry
            && !create_if_does_not_exist
        {
            return;
        }
        let concise_storage =
            concise_entry.or_insert_with(|| ConcisePerFileInfo::default_is_dir(is_dir));
        if let Some(ingestion) = &mut config.concise.path_kind {
            let evaled = ingestion.eval(&ctx, probing, file_val, Value::Null);
            if !evaled.is_null() {
                concise_storage.path_kind = from_value(evaled).unwrap();
            }
        }
        if let Some(ingestion) = &mut config.concise.bugzilla_component {
            let evaled = ingestion.eval(&ctx, probing, file_val, Value::Null);
            if !evaled.is_null() {
                concise_storage.bugzilla_component = Some(from_value(evaled).unwrap());
            }
        }
        if let Some(ingestion) = &mut config.concise.subsystem {
            let evaled = ingestion.eval(&ctx, probing, file_val, Value::Null);
            if !evaled.is_null() {
                concise_storage.subsystem = Some(from_value(evaled).unwrap());
            }
        }

        concise_storage.info =
            config
                .concise
                .info
                .eval(&ctx, probing, file_val, concise_storage.info.take());

        let detailed_storage = self
            .detailed_per_file
            .entry(*path)
            .or_insert_with(|| DetailedPerFileInfo::default_is_dir(is_dir));

        detailed_storage.info =
            config
                .detailed
                .info
                .eval(&ctx, probing, file_val, detailed_storage.info.take());
    }

    pub fn recurse_dir_dict_with_lookup(
        &mut self,
        config: &mut JsonFileConfig,
        probe_config: &ProbeConfig,
        lookups: &Option<Map<String, Value>>,
        path_so_far: &str,
        cur: Value,
    ) -> Result<(), String> {
        if let Value::Object(obj) = cur {
            for (filename, value) in obj {
                let path = if path_so_far.is_empty() {
                    filename.clone()
                } else {
                    format!("{}/{}", path_so_far, filename)
                };
                if value.is_object() {
                    self.recurse_dir_dict_with_lookup(config, probe_config, lookups, &path, value)?;
                } else if let Some(lookup_values) = lookups {
                    let lookup_key = match value {
                        Value::String(s) => s,
                        Value::Number(n) => format!("{}", n),
                        _ => "".to_string(),
                    };
                    if let Some(looked_up_value) = lookup_values.get(&lookup_key) {
                        self.eval_file_values(
                            config,
                            probe_config,
                            false,
                            &ustr(&path),
                            false,
                            false,
                            looked_up_value,
                        );
                    }
                } else {
                    self.eval_file_values(
                        config,
                        probe_config,
                        false,
                        &ustr(&path),
                        false,
                        false,
                        &value,
                    );
                }
            }
            Ok(())
        } else {
            Err(format!("expected Object at path '{}'", path_so_far))
        }
    }

    pub fn recurse_nested_explicit_children(
        &mut self,
        config: &mut JsonFileConfig,
        probe_config: &ProbeConfig,
        children_key: &str,
        path_so_far: &str,
        mut cur: Value,
    ) -> Result<(), String> {
        // We only want to evalute for leaf nodes because we do not currently
        // want to create derived files for directories.  In the future we may
        // want to do so, in which case we will need to explicitly brand the
        // entries as directories and ensure they get mangled to not collide
        // with their own directory.
        //
        // Currently the `children_key` is only for directories and there is no
        // other way to currently distinguish in the coverage file format, so we
        // key off of this.
        if let Some(v) = cur.get_mut(children_key) {
            if let Value::Object(obj) = v.take() {
                for (filename, value) in obj {
                    let path = if path_so_far.is_empty() {
                        filename.clone()
                    } else {
                        format!("{}/{}", path_so_far, filename)
                    };
                    self.recurse_nested_explicit_children(
                        config,
                        probe_config,
                        children_key,
                        &path,
                        value,
                    )?;
                }
            }
        } else if !path_so_far.is_empty() {
            // (path_so_far would only be empty in this case for a completely
            // empty file, but there's no need to risk doing buggy stuff in that
            // case.)
            self.eval_file_values(
                config,
                probe_config,
                false,
                &ustr(path_so_far),
                false,
                false,
                &cur,
            );
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Files' platform families, from the index's lists of each platform's
    /// analyzed files and its build's chrome map's packaged files: those only
    /// some families have, but not those every family has, or none.
    #[test]
    fn test_ingest_platforms() {
        let dir = std::env::temp_dir().join(format!("mozsearch-platforms-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let shared = "./netwerk/base/nsIOService.cpp\n";
        for (platform, extra) in [
            (
                "android-aarch64",
                "./netwerk/system/android/nsAndroidNetworkLinkService.cpp\n",
            ),
            ("linux64", "./widget/gtk/nsWindow.cpp\n"),
            ("linux64-opt", "./widget/gtk/nsWindow.cpp\n"),
            ("win64", "./widget/windows/nsWindow.cpp\n"),
        ] {
            fs::write(
                dir.join(format!("analysis-files-{}.list", platform)),
                format!("{}{}", shared, extra),
            )
            .unwrap();
        }
        // (A chrome map's third object maps packaged files to their sources.)
        fs::write(
            dir.join("android-aarch64.chrome-map.json"),
            r#"[{}, {}, {"dist/bin/modules/Store.sys.mjs": ["toolkit/components/passwordmgr/storage-geckoview.sys.mjs", null], "dist/bin/modules/Shared.sys.mjs": ["toolkit/modules/Shared.sys.mjs", null]}, {}]"#,
        )
        .unwrap();
        // (Desktop's maps package built-in add-ons' directories by patterns;
        // a `**` within a part is a `*`.)
        fs::write(
            dir.join("linux64.chrome-map.json"),
            r#"[{}, {}, {"dist/bin/modules/Shared.sys.mjs": ["toolkit/modules/Shared.sys.mjs", null], "dist/bin/browser/builtin-addons/pip/video-wrappers/**": ["browser/extensions/pip/video-wrappers/**", null], "dist/bin/browser/builtin-addons/webcompat/**": ["browser/extensions/webcompat/**", null], "_tests/ext/**.xpi": ["testing/ext/**.xpi", null]}, {}]"#,
        )
        .unwrap();
        fs::write(
            dir.join("win64.chrome-map.json"),
            r#"[{}, {}, {"dist/bin/modules/Win.sys.mjs": ["toolkit/modules/Win.sys.mjs", null], "dist/bin/browser/builtin-addons/pip/video-wrappers/**": ["browser/extensions/pip/video-wrappers/**", null], "dist/bin/browser/builtin-addons/webcompat/**": ["browser/extensions/webcompat/**", null]}, {}]"#,
        )
        .unwrap();
        // (Android's Gradle builds package a copy of an extension, but its
        // tests and run.js.)
        fs::write(
            dir.join("android-aarch64.packaged.list"),
            "# The webcompat extension, as android-components copies it.\nbrowser/extensions/webcompat\n!**/tests/**\n! browser/extensions/webcompat/run.js\n\n",
        )
        .unwrap();
        // (Builds' generated files: XPIDL's headers, IPDL's sources and
        // headers, and WebIDL's bindings, by their IDL files' names; an IDL
        // file whose name another one has isn't anyone's.)
        for (platform, generated) in [
            (
                "android-aarch64",
                "./dist/include/nsIShared.h\n./ipc/ipdl/PShared.cpp\n./dom/bindings/SharedBinding.h\n./dist/include/nsIAndroidOnly.h\n./dist/include/nsIDup.h\n./dist/include/mozilla-config.h\n",
            ),
            (
                "linux64",
                "./dist/include/nsIShared.h\n./ipc/ipdl/_ipdlheaders/mozilla/PShared.h\n./dom/bindings/SharedBinding.cpp\n./dist/include/nsIDesktop.h\n",
            ),
            (
                "win64",
                "./dist/include/nsIShared.h\n./ipc/ipdl/_ipdlheaders/mozilla/PShared.h\n./ipc/ipdl/_ipdlheaders/mozilla/PSharedParent.h\n./dom/bindings/SharedBinding.h\n./dist/include/nsIDesktop.h\n./ipc/ipdl/_ipdlheaders/mozilla/FooTypes.h\n",
            ),
        ] {
            fs::write(
                dir.join(format!("generated-files-{}.list", platform)),
                generated,
            )
            .unwrap();
        }
        // (A build's tests' install manifest: its version, then its links
        // (1) and patterns (5), whose fields U+001F separates; Windows' builds
        // have none, so they might have any test.)
        let test_files =
            |entries: &[&str]| format!("5\n{}\n", entries.join("\n")).replace('|', "\u{1f}");
        let dom_tests = [
            "1|_tests/testing/mochitest/tests/dom/tests/mochitest.toml|dom/tests/mochitest.toml",
            "1|_tests/testing/mochitest/tests/dom/tests/test_thing.html|dom/tests/test_thing.html",
            "5|_tests/testing/mochitest/tests/dom/tests/file_*.html|dom/tests|file_*.html|_tests/testing/mochitest/tests/dom/tests",
        ];
        fs::write(
            dir.join("android-aarch64.test-files.map"),
            test_files(&dom_tests),
        )
        .unwrap();
        let mut desktop_tests = dom_tests.to_vec();
        desktop_tests.extend([
            "1|_tests/testing/mochitest/browser/browser/base/test/browser.toml|browser/base/test/browser.toml",
            "1|_tests/testing/mochitest/browser/browser/base/test/browser_thing.js|browser/base/test/browser_thing.js",
            "5|_tests/testing/mochitest/browser/browser/base/test/../fixtures/**|browser/base/test/browser|../fixtures/**|_tests/testing/mochitest/browser/browser/base/test",
            "1|_tests/testing/mochitest/browser/browser/base/test/resources|browser/base/test/resources",
            // (A path the configuration didn't normalize isn't the tree's.)
            "1|_tests/testing/mochitest/browser/x.js|/builds/worker/checkouts/gecko/toolkit/modules/Shared.sys.mjs",
        ]);
        fs::write(
            dir.join("linux64.test-files.map"),
            test_files(&desktop_tests),
        )
        .unwrap();
        // (A chrome map of no platform with a list, ex: a test's fixture,
        // doesn't count.)
        fs::write(
            dir.join("test.chrome-map.json"),
            r#"[{}, {}, {"dist/bin/x.js": ["toolkit/modules/Shared.sys.mjs", null]}, {}]"#,
        )
        .unwrap();
        let mut ingestion = RepoIngestion::new("").unwrap();
        let paths = [
            "netwerk/base/nsIOService.cpp",
            "netwerk/system/android/nsAndroidNetworkLinkService.cpp",
            "widget/gtk/nsWindow.cpp",
            "widget/windows/nsWindow.cpp",
            "toolkit/components/passwordmgr/storage-geckoview.sys.mjs",
            "toolkit/modules/Shared.sys.mjs",
            "dom/tests/test_thing.html",
            "dom/tests/mochitest.toml",
            "dom/tests/file_a.html",
            "dom/tests/other.html",
            "browser/base/test/browser.toml",
            "browser/base/test/browser_thing.js",
            "browser/base/test/fixtures/data/one.json",
            "browser/base/test/resources/page.html",
            "layout/reftests/reftest.list",
            "browser/extensions/pip/video-wrappers/a.js",
            "browser/extensions/pip/video-wrappers/sub/b.js",
            "browser/extensions/webcompat/lib/x.js",
            "browser/extensions/webcompat/run.js",
            "browser/extensions/webcompat/tests/browser.toml",
            "testing/ext/a.xpi",
            "testing/ext/sub/b.xpi",
            "xpcom/base/nsIShared.idl",
            "widget/android/nsIAndroidOnly.idl",
            "widget/nsIDesktop.idl",
            "ipc/glue/PShared.ipdl",
            "ipc/glue/FooTypes.ipdlh",
            "dom/webidl/Shared.webidl",
            "a/nsIDup.idl",
            "b/nsIDup.idl",
            "__GENERATED__/dist/include/nsIShared.h",
            "__GENERATED__/dist/include/nsIDesktop.h",
            "__GENERATED__/dist/include/nsIAndroidOnly.h",
            "__GENERATED__/__win64__/dist/include/mozilla-config.h",
            "__GENERATED__/__linux64-opt__/dist/include/mozilla-config.h",
            "__GENERATED__/__ios__/dist/include/mozilla-config.h",
        ];
        for path in paths {
            ingestion
                .state
                .with_file_info(&ustr(path), false, |_, _| {});
        }
        ingestion
            .state
            .with_file_info(&ustr("browser/base/test/resources"), true, |_, _| {});
        let (families, specific, everywhere) = ingestion.ingest_platforms(dir.to_str().unwrap());
        assert_eq!(families, vec!["android", "linux", "windows"]);
        assert_eq!((specific, everywhere), (21, 6));
        let platforms = |path: &str| -> Vec<String> {
            ingestion.state.concise_per_file[&ustr(path)]
                .platforms
                .iter()
                .map(|p| p.to_string())
                .collect()
        };
        // (Every family's files are all platforms', not no platform data.)
        assert_eq!(
            platforms("netwerk/base/nsIOService.cpp"),
            vec![ALL_PLATFORMS]
        );
        assert_eq!(
            platforms("netwerk/system/android/nsAndroidNetworkLinkService.cpp"),
            vec!["android"]
        );
        assert_eq!(platforms("widget/gtk/nsWindow.cpp"), vec!["linux"]);
        assert_eq!(platforms("widget/windows/nsWindow.cpp"), vec!["windows"]);
        assert_eq!(
            platforms("toolkit/components/passwordmgr/storage-geckoview.sys.mjs"),
            vec!["android"]
        );
        assert_eq!(
            platforms("toolkit/modules/Shared.sys.mjs"),
            vec!["android", "linux"]
        );
        // (Tests every family with tests' maps registers, which Windows'
        // builds, with none, might too, and those no build registers, ex:
        // reftests, have no platform data; Android's builds don't register
        // browser/'s.)
        for path in [
            "dom/tests/test_thing.html",
            "dom/tests/mochitest.toml",
            "dom/tests/file_a.html",
            "dom/tests/other.html",
            "layout/reftests/reftest.list",
        ] {
            assert!(platforms(path).is_empty(), "{}", path);
        }
        for path in [
            "browser/base/test/browser.toml",
            "browser/base/test/browser_thing.js",
            "browser/base/test/fixtures/data/one.json",
            "browser/base/test/resources/page.html",
        ] {
            assert_eq!(platforms(path), vec!["linux", "windows"], "{}", path);
        }
        // (Chrome maps' patterns, and the sources other builds package, but
        // what they exclude.)
        for path in [
            "browser/extensions/pip/video-wrappers/a.js",
            "browser/extensions/pip/video-wrappers/sub/b.js",
            "browser/extensions/webcompat/run.js",
            "browser/extensions/webcompat/tests/browser.toml",
        ] {
            assert_eq!(platforms(path), vec!["linux", "windows"], "{}", path);
        }
        assert_eq!(
            platforms("browser/extensions/webcompat/lib/x.js"),
            vec![ALL_PLATFORMS]
        );
        assert_eq!(platforms("testing/ext/a.xpi"), vec!["linux"]);
        assert!(platforms("testing/ext/sub/b.xpi").is_empty());
        // (IDL files by their generated files.)
        for path in [
            "xpcom/base/nsIShared.idl",
            "ipc/glue/PShared.ipdl",
            "dom/webidl/Shared.webidl",
        ] {
            assert_eq!(platforms(path), vec![ALL_PLATFORMS], "{}", path);
        }
        assert_eq!(
            platforms("widget/android/nsIAndroidOnly.idl"),
            vec!["android"]
        );
        assert_eq!(platforms("widget/nsIDesktop.idl"), vec!["linux", "windows"]);
        assert_eq!(platforms("ipc/glue/FooTypes.ipdlh"), vec!["windows"]);
        assert!(platforms("a/nsIDup.idl").is_empty());
        assert!(platforms("b/nsIDup.idl").is_empty());
        // (Generated files: one file of the builds' identical copies, by the
        // builds' lists, and a platform's copy, by its directory, but one of
        // a platform with no analyzed files' list.)
        assert_eq!(
            platforms("__GENERATED__/dist/include/nsIShared.h"),
            vec![ALL_PLATFORMS]
        );
        assert_eq!(
            platforms("__GENERATED__/dist/include/nsIDesktop.h"),
            vec!["linux", "windows"]
        );
        assert_eq!(
            platforms("__GENERATED__/dist/include/nsIAndroidOnly.h"),
            vec!["android"]
        );
        assert_eq!(
            platforms("__GENERATED__/__win64__/dist/include/mozilla-config.h"),
            vec!["windows"]
        );
        assert_eq!(
            platforms("__GENERATED__/__linux64-opt__/dist/include/mozilla-config.h"),
            vec!["linux"]
        );
        assert!(platforms("__GENERATED__/__ios__/dist/include/mozilla-config.h").is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_is_minified() {
        // A bundle on a line, with or without a line or two of license
        // before it, is minified.
        let bundle = "x=1;".repeat(MINIFIED_LONGEST_LINE / 4);
        assert!(is_minified(&bundle));
        assert!(is_minified(&format!("/* license */\n{}\n", bundle)));
        // An ordinary file with a long line (ex: of data) isn't: its lines
        // are short on average.
        let ordinary = format!("{}{}\n", "let a = 1;\n".repeat(100), bundle);
        assert!(!is_minified(&ordinary));
        // Nor is a line just under the longest's minimum, nor short files.
        assert!(!is_minified(&"y".repeat(MINIFIED_LONGEST_LINE - 1)));
        assert!(!is_minified("z=1;"));
        // Characters, not bytes: 5,000 two-byte characters are 10,000 bytes.
        assert!(!is_minified(&"é".repeat(MINIFIED_LONGEST_LINE / 2)));
    }
}
