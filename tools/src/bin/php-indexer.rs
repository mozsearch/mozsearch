//! PHP's semantic analysis, as searchfox analysis records (the clang plugin's
//! and scip-indexer's kinds of records), with mago's crates: its parser
//! (mago-syntax), name resolution (mago-names), symbol table (mago-codex:
//! classes, their ancestors, members and overrides) and flow-sensitive type
//! analysis (mago-analyzer, whose "editor" artifacts are each method call's
//! and member access's targets).  Rather than SCIP, so that its records can
//! carry what SCIP can't (to come: call graphs' and dataflow's records, and
//! SQL tables' and columns').  See the notes' php-eval/README.md.
//!
//! For each of the tree's PHP files (`.php`, `.phtml`, but test data: paths
//! with `__tests__/data/`), in ANALYSIS_ROOT/{path}:
//! - Its definitions: classes, interfaces, traits and enums (`class`), their
//!   methods and the file's functions (`method`), properties, constants and
//!   enum cases (`field`), each with its structured record (supers, methods,
//!   fields, overrides), and its body's nesting range.
//! - Its uses: method calls (`$x->m()`, `X::m()`, `parent::m()`) by the
//!   types mago infers for their receivers, property and constant accesses
//!   (writes are `assign`s), and classes' and functions' names (`new X`, `X::`,
//!   type hints, `extends`, `foo()`), each in the context of the definition
//!   containing it (for calls-to and calls-from).
//!
//! Symbols are `S_php_` and SCIP-like descriptors, with classes', methods' and
//! functions' names lowercased, as PHP compares them case-insensitively
//! (properties' and constants' aren't): `S_php_foo#` (namespaces as `/`:
//! `S_php_ns/foo#`), `S_php_foo#bar().`, `S_php_foo#prop.` (without its `$`),
//! `S_php_foo#CONST.`, `S_php_bar().`.
//!
//! Beyond what mago does itself:
//! - A method without a declared or documented return type whose `return`s
//!   all return `$this` (libphutil's fluent setters, ex: `withPHIDs()`) returns
//!   `$this`, so that chains (`$query->setViewer($v)->withPHIDs($p)`) resolve.
//! - A magic method call (`__call`) `getFoo()` or `setFoo()` on a class with a
//!   property `$foo` (Phabricator's Lisk DAOs' accessors of their columns) is
//!   a use (or, `set`, an assign) of the property.
//! - Patches (`--patches`, mago's stub files which amend symbols, ex: the
//!   phabricator tree's libphutil `id()` as returning its argument).
//!
//! The DEPENDENCY directories' PHP files (ex: arcanist, which Phabricator's
//! classes extend) are in the symbol table, but not analyzed.
//!
//! Usage: php-indexer CONFIG_FILE TREE_NAME [--files-root DIR]
//!   [--analysis-root DIR] [--dependency DIR]... [--patches DIR]...
//!   [--only-files LIST]

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use clap::Parser;
use log::{info, warn};
use serde_json::Map;
use ustr::{Ustr, ustr};

use mago_allocator::LocalArena;
use mago_analyzer::Analyzer;
use mago_analyzer::analysis_result::AnalysisResult;
use mago_analyzer::artifacts::editor::{EditorFileData, MemberKind};
use mago_analyzer::plugin::PluginRegistry;
use mago_analyzer::settings::Settings;
use mago_codex::metadata::CodebaseMetadata;
use mago_codex::metadata::class_like::ClassLikeMetadata;
use mago_codex::metadata::function_like::FunctionLikeKind;
use mago_codex::metadata::ttype::TypeMetadata;
use mago_codex::populator::populate_codebase;
use mago_codex::reference::SymbolReferences;
use mago_codex::scanner::scan_program;
use mago_codex::ttype::atomic::TAtomic;
use mago_codex::ttype::atomic::object::TObject;
use mago_codex::ttype::atomic::object::named::TNamedObject;
use mago_codex::ttype::union::TUnion;
use mago_database::file::{File, FileId, FileType};
use mago_names::resolver::NameResolver;
use mago_php_version::PHPVersion;
use mago_prelude::Prelude;
use mago_span::{HasSpan, Span};
use mago_syntax::cst::{MethodBody, Node};
use mago_syntax::parser::parse_file;
use mago_word::Word;

use tools::file_format::analysis::{
    AnalysisKind, AnalysisSource, AnalysisStructured, AnalysisTarget, LineRange, Location,
    SourceRange, SourceTag, StructuredFieldInfo, StructuredMethodInfo, StructuredOverrideInfo,
    StructuredSuperInfo, StructuredTag, TargetTag, WithLocation,
};
use tools::file_format::analysis_manglings::mangle_file;
use tools::file_format::config;

#[derive(Parser)]
struct Cli {
    /// Path to the variable-expanded config file.
    #[arg(value_parser)]
    config_file: String,

    /// The tree whose PHP to analyze.
    #[arg(value_parser)]
    tree_name: String,

    /// The tree's files, if not its `files_path` (ex: a pull request's).
    #[arg(long, value_parser)]
    files_root: Option<PathBuf>,

    /// Where to write the files' analyses, if not the tree's
    /// INDEX_ROOT/analysis.
    #[arg(long, value_parser)]
    analysis_root: Option<PathBuf>,

    /// Directories of PHP files for the symbol table only.
    #[arg(long, value_parser)]
    dependency: Vec<PathBuf>,

    /// Directories of mago patch stubs, which amend symbols.
    #[arg(long, value_parser)]
    patches: Vec<PathBuf>,

    /// Only write these files' analyses (a file of paths relative to the
    /// files root, one per line), though all of the tree's files are in the
    /// symbol table (ex: a pull request's changed files).
    #[arg(long, value_parser)]
    only_files: Option<PathBuf>,
}

/// Whether a path is one of the PHP files we analyze.
fn is_php_path(path: &str) -> bool {
    (path.ends_with(".php") || path.ends_with(".phtml")) && !path.contains("__tests__/data/")
}

/// The PHP files under `root`, as paths relative to it, sorted.
fn php_files(root: &Path) -> Vec<String> {
    let mut files: Vec<String> = walkdir::WalkDir::new(root)
        .into_iter()
        .filter_entry(|entry| entry.file_name() != ".git")
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_file())
        .filter_map(|entry| {
            let rel = entry.path().strip_prefix(root).ok()?.to_str()?.to_string();
            is_php_path(&rel).then_some(rel)
        })
        .collect();
    files.sort();
    files
}

fn load_file(root: &Path, rel: &str, file_type: FileType) -> Option<File> {
    let path = root.join(rel);
    let contents = match fs::read(&path) {
        Ok(contents) => contents,
        Err(err) => {
            warn!("Couldn't read {}: {}", path.display(), err);
            return None;
        }
    };
    Some(File::new(
        Cow::Owned(rel.as_bytes().to_vec()),
        file_type,
        Some(path),
        Cow::Owned(contents),
    ))
}

fn php_symbol(name: &str) -> String {
    name.to_ascii_lowercase().replace('\\', "/")
}

fn class_sym(class: &str) -> Ustr {
    ustr(&format!("S_php_{}#", php_symbol(class)))
}

fn method_sym(class: &str, method: &str) -> Ustr {
    ustr(&format!(
        "S_php_{}#{}().",
        php_symbol(class),
        method.to_ascii_lowercase()
    ))
}

fn function_sym(function: &str) -> Ustr {
    ustr(&format!("S_php_{}().", php_symbol(function)))
}

/// A property's (without its `$`) or a constant's or enum case's.
fn member_sym(class: &str, member: &str) -> Ustr {
    ustr(&format!(
        "S_php_{}#{}.",
        php_symbol(class),
        member.trim_start_matches('$')
    ))
}

fn word_str(word: &Word) -> String {
    word.to_string()
}

/// The `$this` return type of methods without a declared or documented one
/// whose `return`s all return `$this` (see the module's comment).
fn returns_only_this(node: Node<'_, '_>, src: &[u8], seen: &mut (usize, bool)) {
    match node {
        Node::Closure(_) | Node::ArrowFunction(_) | Node::AnonymousClass(_) | Node::Function(_) => {
            return;
        }
        Node::Return(ret) => {
            seen.0 += 1;
            let ok = ret.value.is_some_and(|value| {
                let span = value.span();
                &src[span.start.offset as usize..span.end.offset as usize] == b"$this"
            });
            seen.1 &= ok;
        }
        _ => {}
    }
    for child in node.children() {
        returns_only_this(child, src, seen);
    }
}

fn fluent_methods(
    node: Node<'_, '_>,
    src: &[u8],
    class: Option<&[u8]>,
    out: &mut Vec<(Vec<u8>, Vec<u8>)>,
) {
    let class = match node {
        Node::Class(class) => Some(class.name.value),
        Node::Trait(class) => Some(class.name.value),
        _ => class,
    };
    if let (Node::Method(method), Some(class)) = (node, class) {
        if let MethodBody::Concrete(block) = &method.body {
            let mut seen = (0usize, true);
            for statement in block.statements.iter() {
                returns_only_this(Node::Statement(statement), src, &mut seen);
            }
            if seen.0 > 0 && seen.1 {
                out.push((class.to_vec(), method.name.value.to_vec()));
            }
        }
        return;
    }
    for child in node.children() {
        fluent_methods(child, src, class, out);
    }
}

/// The symbol table of the files, the dependencies' and the patches'.
fn build_codebase(host: &[File], dependencies: &[File], patches: &[File]) -> CodebaseMetadata {
    let prelude = Prelude::build();
    let mut codebase = prelude.metadata;
    let mut references = prelude.symbol_references;
    let mut fluent_count = 0;
    for file in host.iter().chain(dependencies).chain(patches) {
        let arena = LocalArena::new();
        let program = parse_file(&arena, file);
        let resolved = NameResolver::new(&arena).resolve(program);
        let mut metadata = scan_program(&arena, file, program, &resolved, PHPVersion::PHP84);
        if file.file_type == FileType::Patch {
            metadata.convert_partial_to_patch();
        } else {
            let mut fluent = vec![];
            fluent_methods(Node::Program(program), &file.contents, None, &mut fluent);
            for (class, method) in fluent {
                let key = (
                    mago_word::word(class.to_ascii_lowercase()),
                    mago_word::word(method.to_ascii_lowercase()),
                );
                if let Some(function) = metadata.function_likes.get_mut(&key)
                    && function.return_type_metadata.is_none()
                    && function.return_type_declaration_metadata.is_none()
                {
                    let this = TUnion::from_single(Cow::Owned(TAtomic::Object(TObject::Named(
                        TNamedObject::new_this(mago_word::word(&class)),
                    ))));
                    let span = function.name_span.unwrap_or(function.span);
                    function.set_return_type_metadata(Some(TypeMetadata::new(this, span)));
                    fluent_count += 1;
                }
            }
        }
        codebase.extend(metadata);
    }
    codebase.apply_patches_pass();
    let safe_symbols = std::mem::take(&mut codebase.safe_symbols);
    let safe_members = std::mem::take(&mut codebase.safe_symbol_members);
    populate_codebase(&mut codebase, &mut references, safe_symbols, safe_members);
    info!(
        "{} methods return $this (`return $this;` only)",
        fluent_count
    );
    codebase
}

/// Byte offsets to searchfox locations.
struct Lines {
    starts: Vec<u32>,
}

impl Lines {
    fn new(src: &[u8]) -> Self {
        let mut starts = vec![0];
        for (i, byte) in src.iter().enumerate() {
            if *byte == b'\n' {
                starts.push(i as u32 + 1);
            }
        }
        Lines { starts }
    }

    /// The 0-based line and column of an offset.
    fn position(&self, offset: u32) -> (u32, u32) {
        let line = match self.starts.binary_search(&offset) {
            Ok(line) => line,
            Err(next) => next - 1,
        };
        (line as u32, offset - self.starts[line])
    }

    fn location(&self, (start, end): (u32, u32)) -> Location {
        let (line, col_start) = self.position(start);
        let (end_line, col_end) = self.position(end);
        Location {
            lineno: line + 1,
            col_start,
            // (A multi-line range's end is its start; see scip-indexer.)
            col_end: if end_line == line { col_end } else { col_start },
        }
    }

    fn range(&self, (start, end): (u32, u32)) -> SourceRange {
        let (start_line, start_col) = self.position(start);
        let (end_line, end_col) = self.position(end);
        SourceRange {
            start_lineno: start_line + 1,
            start_col,
            end_lineno: end_line + 1,
            end_col,
        }
    }
}

/// A definition in a file.
struct Def {
    name: (u32, u32),
    /// Its whole declaration (for a class, method or function, its body's
    /// nesting range, and the context of what's in it).
    whole: (u32, u32),
    sym: Ustr,
    pretty: Ustr,
    kind: &'static str,
    parent: Option<(Ustr, Ustr)>,
    structured: AnalysisStructured,
}

fn structured(sym: Ustr, pretty: Ustr, kind: &str, parent_sym: Option<Ustr>) -> AnalysisStructured {
    AnalysisStructured {
        structured: StructuredTag::Structured,
        pretty,
        sym,
        js_sym: None,
        type_pretty: None,
        kind: ustr(kind),
        subsystem: None,
        parent_sym,
        slot_owner: None,
        impl_kind: ustr("impl"),
        size_bytes: None,
        alignment_bytes: None,
        own_vf_ptr_bytes: None,
        binding_slots: vec![],
        ontology_slots: vec![],
        supers: vec![],
        methods: vec![],
        fields: vec![],
        overrides: vec![],
        props: vec![],
        labels: BTreeSet::default(),
        subclass_syms: vec![],
        overridden_by_syms: vec![],
        hooks: vec![],
        variants: vec![],
        supplement: false,
        docs: vec![],
        extra: Map::default(),
        can_gc: None,
        gc_path: None,
    }
}

/// Byte offsets, from start to end.
type Range = (u32, u32);

fn span_pair(span: Span) -> Range {
    (span.start.offset, span.end.offset)
}

/// Where `name` is in `src` within `within`, ex: a constant's name in its
/// declaration (whose metadata has only the declaration's span).
fn find_name(src: &[u8], within: (u32, u32), name: &[u8]) -> Option<(u32, u32)> {
    let (start, end) = (within.0 as usize, (within.1 as usize).min(src.len()));
    let hay = src.get(start..end)?;
    hay.windows(name.len())
        .position(|window| window == name)
        .map(|at| ((start + at) as u32, (start + at + name.len()) as u32))
}

/// The definitions in each file, by its id.
fn definitions(
    codebase: &CodebaseMetadata,
    sources: &HashMap<FileId, &File>,
) -> HashMap<FileId, Vec<Def>> {
    let mut defs: HashMap<FileId, Vec<Def>> = HashMap::new();
    for class in codebase.class_likes.values() {
        let Some(name_span) = class.name_span else {
            continue;
        };
        let Some(file) = sources.get(&class.span.file_id) else {
            continue;
        };
        let lower = word_str(&class.name);
        if lower.contains('@') {
            // (Anonymous classes.)
            continue;
        }
        let pretty = ustr(&word_str(&class.original_name));
        let sym = class_sym(&lower);
        let mut record = structured(sym, pretty, "class", None);
        let mut supers: Vec<&Word> = class.direct_parent_class.iter().collect();
        supers.extend(class.direct_parent_interfaces.iter());
        for parent in supers {
            record.supers.push(StructuredSuperInfo {
                sym: class_sym(&word_str(parent)),
                offset_bytes: Some(0),
                props: vec![],
                layout: None,
            });
        }
        record.supers.sort_by_key(|info| info.sym);
        let file_defs = defs.entry(class.span.file_id).or_default();

        // Its methods.
        let mut methods: Vec<&Word> = class.methods.iter().collect();
        methods.sort();
        for method_name in methods {
            let Some(method) = codebase
                .function_likes
                .get(&(class.name, *method_name))
                .filter(|method| method.span.file_id == class.span.file_id)
            else {
                continue;
            };
            let Some(method_name_span) = method.name_span else {
                continue;
            };
            let msym = method_sym(&lower, &word_str(method_name));
            let method_pretty = ustr(&format!("{}::{}", pretty, word_str(&method.original_name)));
            let mut method_record = structured(msym, method_pretty, "method", Some(sym));
            if let Some(overridden) = class.overridden_method_ids.get(method_name) {
                for (_, id) in overridden.iter() {
                    method_record.overrides.push(StructuredOverrideInfo {
                        sym: method_sym(
                            &word_str(&id.get_class_name()),
                            &word_str(&id.get_method_name()),
                        ),
                    });
                }
                method_record.overrides.sort_by_key(|info| info.sym);
                method_record.overrides.dedup_by_key(|info| info.sym);
            }
            record.methods.push(StructuredMethodInfo {
                pretty: method_pretty,
                sym: msym,
                props: vec![],
                labels: BTreeSet::default(),
                args: vec![],
            });
            file_defs.push(Def {
                name: span_pair(method_name_span),
                whole: span_pair(method.span),
                sym: msym,
                pretty: method_pretty,
                kind: "method",
                parent: Some((sym, pretty)),
                structured: method_record,
            });
        }

        // Its properties, constants and enum cases.
        // (Each one's name, its name's span and its declaration's.)
        let mut fields: Vec<(String, Range, Range)> = vec![];
        for (name, property) in class.properties.iter() {
            let (Some(name_span), whole) = (property.name_span, property.span) else {
                continue;
            };
            if name_span.file_id != class.span.file_id
                || class
                    .declaring_property_ids
                    .get(name)
                    .is_some_and(|declaring| *declaring != class.name)
            {
                continue;
            }
            let whole = whole.map_or(span_pair(name_span), span_pair);
            fields.push((word_str(name), span_pair(name_span), whole));
        }
        for (name, constant) in class.constants.iter() {
            if !declared_in(class, constant.span) {
                continue;
            }
            let whole = span_pair(constant.span);
            if let Some(name_at) = find_name(&file.contents, whole, name.as_bytes()) {
                fields.push((word_str(name), name_at, whole));
            }
        }
        for (name, case) in class.enum_cases.iter() {
            if !declared_in(class, case.span) {
                continue;
            }
            fields.push((
                word_str(name),
                span_pair(case.name_span),
                span_pair(case.span),
            ));
        }
        fields.sort_by_key(|(_, name_at, _)| *name_at);
        for (name, name_at, whole) in fields {
            let field_sym = member_sym(&lower, &name);
            let field_pretty = ustr(&format!("{}::{}", pretty, name));
            record.fields.push(StructuredFieldInfo {
                line_range: ustr(""),
                pretty: field_pretty,
                sym: field_sym,
                type_pretty: ustr(""),
                type_sym: ustr(""),
                offset_bytes: None,
                bit_positions: None,
                size_bytes: None,
                labels: BTreeSet::default(),
                pointer_info: vec![],
            });
            file_defs.push(Def {
                name: name_at,
                whole,
                sym: field_sym,
                pretty: field_pretty,
                kind: "field",
                parent: Some((sym, pretty)),
                structured: structured(field_sym, field_pretty, "field", Some(sym)),
            });
        }

        file_defs.push(Def {
            name: span_pair(name_span),
            whole: span_pair(class.span),
            sym,
            pretty,
            kind: "class",
            parent: None,
            structured: record,
        });
    }

    // The files' functions.
    for function in codebase.function_likes.values() {
        if function.kind != FunctionLikeKind::Function
            || !sources.contains_key(&function.span.file_id)
        {
            continue;
        }
        let Some(name_span) = function.name_span else {
            continue;
        };
        let name = word_str(&function.name);
        let sym = function_sym(&name);
        let pretty = ustr(&word_str(&function.original_name));
        defs.entry(function.span.file_id).or_default().push(Def {
            name: span_pair(name_span),
            whole: span_pair(function.span),
            sym,
            pretty,
            kind: "method",
            parent: None,
            structured: structured(sym, pretty, "method", None),
        });
    }
    defs
}

/// A use in a file: its targets' symbols and prettys, kind (`class`,
/// `method`, `field`) and whether it's a write.
struct Use {
    at: (u32, u32),
    targets: Vec<(Ustr, Ustr)>,
    kind: &'static str,
    write: bool,
}

/// The class declaring a class constant or enum case, among `class` and its
/// ancestors.
fn declaring_constant_class(
    codebase: &CodebaseMetadata,
    class: &Word,
    name: &Word,
) -> Option<Word> {
    let metadata = codebase.get_class_like(class.as_bytes())?;
    let span = metadata
        .constants
        .get(name)
        .map(|constant| constant.span)
        .or_else(|| metadata.enum_cases.get(name).map(|case| case.span))?;
    std::iter::once(&metadata.name)
        .chain(metadata.all_parent_classes.iter())
        .chain(metadata.all_parent_interfaces.iter())
        .chain(metadata.used_traits.iter())
        .filter_map(|ancestor| codebase.get_class_like(ancestor.as_bytes()))
        .find(|ancestor| declared_in(ancestor, span))
        .map(|ancestor| ancestor.name)
}

/// Whether a span is in a class's own declaration: classes' maps of
/// constants have their ancestors' too, with their declarations' spans.
fn declared_in(class: &ClassLikeMetadata, span: Span) -> bool {
    span.file_id == class.span.file_id
        && class.span.start.offset <= span.start.offset
        && span.start.offset < class.span.end.offset
}

fn class_pretty(codebase: &CodebaseMetadata, class: &str) -> String {
    codebase
        .get_class_like(class.as_bytes())
        .map(|metadata| word_str(&metadata.original_name))
        .unwrap_or_else(|| class.to_string())
}

fn method_pretty(codebase: &CodebaseMetadata, class: &Word, method: &Word) -> String {
    let method_name = codebase
        .function_likes
        .get(&(*class, *method))
        .map(|metadata| word_str(&metadata.original_name))
        .unwrap_or_else(|| word_str(method));
    format!(
        "{}::{}",
        class_pretty(codebase, &word_str(class)),
        method_name
    )
}

/// The uses in a file, from mago's editor data and resolved names.
fn uses(
    codebase: &CodebaseMetadata,
    file: &File,
    editor: Option<&EditorFileData>,
    resolved: &[(u32, u32, String)],
    def_names: &HashSet<(u32, u32)>,
) -> Vec<Use> {
    let src = &file.contents;
    let text = |(start, end): (u32, u32)| -> String {
        String::from_utf8_lossy(&src[start as usize..(end as usize).min(src.len())]).into_owned()
    };
    let mut by_site: BTreeMap<(u32, u32), Use> = BTreeMap::new();
    fn add(
        by_site: &mut BTreeMap<(u32, u32), Use>,
        at: (u32, u32),
        sym: Ustr,
        pretty: String,
        kind: &'static str,
        write: bool,
    ) {
        let entry = by_site.entry(at).or_insert_with(|| Use {
            at,
            targets: vec![],
            kind,
            write,
        });
        if !entry.targets.iter().any(|(existing, _)| *existing == sym) {
            entry.targets.push((sym, ustr(&pretty)));
        }
    }

    if let Some(editor) = editor {
        for reference in editor.methods.iter() {
            if reference.dynamic {
                continue;
            }
            let class = reference.method.get_class_name();
            let method = reference.method.get_method_name();
            if !reference.magic {
                add(
                    &mut by_site,
                    reference.selector_span,
                    method_sym(&word_str(&class), &word_str(&method)),
                    method_pretty(codebase, &class, &method),
                    "method",
                    false,
                );
                continue;
            }
            // A magic accessor of a declared property (see the module's
            // comment).
            let name = text(reference.selector_span);
            let (Some(rest), write) = (
                name.strip_prefix("get")
                    .or_else(|| name.strip_prefix("set")),
                name.starts_with("set"),
            ) else {
                continue;
            };
            // (Lisk's `__call` finds the property case-insensitively, ex:
            // `getPHIDs()`'s `$phids`.)
            let wanted = format!("${}", rest).to_ascii_lowercase();
            let receiver = word_str(&reference.receiver_class);
            let Some((property, declaring)) = codebase
                .get_class_like(receiver.as_bytes())
                .and_then(|class| {
                    class
                        .declaring_property_ids
                        .iter()
                        .find(|(name, _)| word_str(name).to_ascii_lowercase() == wanted)
                })
                .map(|(name, declaring)| (word_str(name), word_str(declaring)))
            else {
                continue;
            };
            add(
                &mut by_site,
                reference.selector_span,
                member_sym(&declaring, &property),
                format!("{}::{}", class_pretty(codebase, &declaring), property),
                "field",
                write,
            );
        }
        for member in editor.members.iter() {
            if member.dynamic || member.magic {
                continue;
            }
            let Some(lookup) = member.lookup_class else {
                continue;
            };
            let declaring = match member.kind {
                MemberKind::Property => codebase
                    .get_declaring_property_class(lookup.as_bytes(), member.name.as_bytes())
                    .unwrap_or(lookup),
                MemberKind::ClassConstant | MemberKind::EnumCase => {
                    declaring_constant_class(codebase, &lookup, &member.name).unwrap_or(lookup)
                }
            };
            let declaring = word_str(&declaring);
            let name = word_str(&member.name);
            add(
                &mut by_site,
                member.selector_span,
                member_sym(&declaring, &name),
                format!("{}::{}", class_pretty(codebase, &declaring), name),
                "field",
                member.write,
            );
        }
    }

    // Classes' and functions' names.
    for (start, end, name) in resolved {
        let at = (*start, *end);
        if def_names.contains(&at) || by_site.contains_key(&at) {
            continue;
        }
        if let Some(class) = codebase.get_class_like(name.as_bytes()) {
            add(
                &mut by_site,
                at,
                class_sym(&word_str(&class.name)),
                word_str(&class.original_name),
                "class",
                false,
            );
        } else if let Some(function) = codebase.get_function(name.as_bytes()) {
            add(
                &mut by_site,
                at,
                function_sym(&word_str(&function.name)),
                word_str(&function.original_name),
                "method",
                false,
            );
        }
    }
    by_site.into_values().collect()
}

/// A file's analysis records, as JSON lines, in order of their locations.
fn file_records(path: &str, file: &File, defs: &[Def], uses: &[Use]) -> Vec<String> {
    let lines = Lines::new(&file.contents);
    let mut records: Vec<((u32, u32, u32), usize, String)> = vec![];
    let mut push = |loc: Location, json: String| {
        let order = records.len();
        records.push(((loc.lineno, loc.col_start, loc.col_end), order, json));
    };
    let file_loc = Location {
        lineno: 1,
        col_start: 0,
        col_end: 0,
    };
    push(
        file_loc,
        serde_json::to_string(&WithLocation {
            loc: file_loc,
            data: target(
                AnalysisKind::Def,
                ustr(path),
                ustr(&format!("FILE_{}", mangle_file(path))),
                None,
            ),
        })
        .unwrap(),
    );

    // The innermost definition containing an offset, for its uses' contexts.
    let mut containers: Vec<&Def> = defs.iter().filter(|def| def.kind != "field").collect();
    containers.sort_by_key(|def| (def.whole.0, std::cmp::Reverse(def.whole.1)));
    let context = |offset: u32| -> Option<(Ustr, Ustr)> {
        containers
            .iter()
            .rfind(|def| def.whole.0 <= offset && offset < def.whole.1)
            .map(|def| (def.sym, def.pretty))
    };

    for def in defs {
        let loc = lines.location(def.name);
        let nests = def.kind != "field";
        push(
            loc,
            serde_json::to_string(&WithLocation {
                loc,
                data: source(
                    "def",
                    def.kind,
                    def.pretty,
                    vec![def.sym],
                    if nests {
                        lines.range(def.whole)
                    } else {
                        SourceRange::default()
                    },
                ),
            })
            .unwrap(),
        );
        push(
            loc,
            serde_json::to_string(&WithLocation {
                loc,
                data: &def.structured,
            })
            .unwrap(),
        );
        push(
            loc,
            serde_json::to_string(&WithLocation {
                loc,
                data: target(AnalysisKind::Def, def.pretty, def.sym, def.parent),
            })
            .unwrap(),
        );
    }

    for site in uses {
        let loc = lines.location(site.at);
        let syms: Vec<Ustr> = site.targets.iter().map(|(sym, _)| *sym).collect();
        push(
            loc,
            serde_json::to_string(&WithLocation {
                loc,
                data: source(
                    "use",
                    site.kind,
                    site.targets[0].1,
                    syms,
                    SourceRange::default(),
                ),
            })
            .unwrap(),
        );
        let kind = if site.write {
            AnalysisKind::Assign
        } else {
            AnalysisKind::Use
        };
        for (sym, pretty) in &site.targets {
            push(
                loc,
                serde_json::to_string(&WithLocation {
                    loc,
                    data: target(kind, *pretty, *sym, context(site.at.0)),
                })
                .unwrap(),
            );
        }
    }
    records.sort_by_key(|(at, order, _)| (*at, *order));
    records.into_iter().map(|(_, _, json)| json).collect()
}

fn target(
    kind: AnalysisKind,
    pretty: Ustr,
    sym: Ustr,
    context: Option<(Ustr, Ustr)>,
) -> AnalysisTarget {
    let (contextsym, context) = context.unwrap_or((ustr(""), ustr("")));
    AnalysisTarget {
        target: TargetTag::Target,
        kind,
        pretty,
        sym,
        context,
        contextsym,
        peek_range: LineRange {
            start_lineno: 0,
            end_lineno: 0,
        },
        arg_ranges: vec![],
        slot: None,
        ctxtra: vec![],
        also_contextsyms: vec![],
        nameless: false,
    }
}

fn source(
    role: &str,
    kind: &str,
    pretty: Ustr,
    syms: Vec<Ustr>,
    nesting_range: SourceRange,
) -> AnalysisSource {
    AnalysisSource {
        source: SourceTag::Source,
        syntax: vec![ustr(role), ustr(kind)],
        pretty: ustr(&format!("{} {}", kind, pretty)),
        sym: syms,
        no_crossref: false,
        nesting_range,
        type_pretty: None,
        type_sym: None,
        arg_ranges: vec![],
        expansion_info: None,
        confidence: None,
    }
}

/// Analyze the files (of `host`, those in `wanted` if it's given), and
/// return each one's analysis records.
fn analyze(
    host: &[File],
    dependencies: &[File],
    patches: &[File],
    wanted: Option<&HashSet<String>>,
) -> BTreeMap<String, Vec<String>> {
    let started = Instant::now();
    let codebase = build_codebase(host, dependencies, patches);
    info!(
        "Symbol table of {} files ({} dependencies') in {:?}",
        host.len() + dependencies.len(),
        dependencies.len(),
        started.elapsed()
    );
    let sources: HashMap<FileId, &File> = host.iter().map(|file| (file.id, file)).collect();
    let mut defs = definitions(&codebase, &sources);
    let registry = PluginRegistry::with_library_providers();
    let mut out = BTreeMap::new();
    let started = Instant::now();
    for file in host {
        let path = String::from_utf8_lossy(&file.name).into_owned();
        if wanted.is_some_and(|wanted| !wanted.contains(&path)) {
            continue;
        }
        let arena = LocalArena::new();
        let program = parse_file(&arena, file);
        let resolved_names = NameResolver::new(&arena).resolve(program);
        let mut resolved: Vec<(u32, u32, String)> = resolved_names
            .iter()
            .map(|(start, end, name, _)| (start, end, String::from_utf8_lossy(name).into_owned()))
            .collect();
        resolved.sort();
        let analyzer = Analyzer::new(
            &arena,
            file,
            &resolved_names,
            &codebase,
            &registry,
            Settings::new(PHPVersion::PHP84),
        )
        .with_editor_artifacts();
        let mut result = AnalysisResult::new(SymbolReferences::new());
        let editor = match analyzer.analyze_with_artifacts(program, &mut result) {
            Ok(artifacts) => artifacts.editor_data(&file.contents, &codebase),
            Err(err) => {
                warn!("Couldn't analyze {}: {}", path, err);
                None
            }
        };
        let mut file_defs = defs.remove(&file.id).unwrap_or_default();
        file_defs.sort_by_key(|def| def.name);
        let def_names: HashSet<(u32, u32)> = file_defs.iter().map(|def| def.name).collect();
        let file_uses = uses(&codebase, file, editor.as_ref(), &resolved, &def_names);
        out.insert(
            path.clone(),
            file_records(&path, file, &file_defs, &file_uses),
        );
    }
    info!("Analyzed {} files in {:?}", out.len(), started.elapsed());
    out
}

fn main() {
    env_logger::init();
    let cli = Cli::parse();
    let cfg = config::load(&cli.config_file, false, Some(&cli.tree_name), None, None);
    let paths = &cfg.trees.get(&cli.tree_name).expect("No such tree").paths;
    let files_root = cli
        .files_root
        .clone()
        .unwrap_or_else(|| PathBuf::from(&paths.files_path));
    let analysis_root = cli
        .analysis_root
        .clone()
        .unwrap_or_else(|| Path::new(&paths.index_path).join("analysis"));

    let host: Vec<File> = php_files(&files_root)
        .iter()
        .filter_map(|rel| load_file(&files_root, rel, FileType::Host))
        .collect();
    let mut dependencies = vec![];
    for dir in &cli.dependency {
        for rel in php_files(dir) {
            // (Named apart from the tree's files, with which they'd share
            // their file ids otherwise.)
            if let Some(mut file) = load_file(dir, &rel, FileType::Vendored) {
                let name = format!("{}/{}", dir.display(), rel);
                file = File::new(
                    Cow::Owned(name.into_bytes()),
                    FileType::Vendored,
                    file.path,
                    file.contents,
                );
                dependencies.push(file);
            }
        }
    }
    let mut patches = vec![];
    for dir in &cli.patches {
        for rel in php_files(dir) {
            if let Some(file) = load_file(dir, &rel, FileType::Patch) {
                let name = format!("{}/{}", dir.display(), rel);
                patches.push(File::new(
                    Cow::Owned(name.into_bytes()),
                    FileType::Patch,
                    file.path,
                    file.contents,
                ));
            }
        }
    }
    let wanted: Option<HashSet<String>> = cli.only_files.as_ref().map(|list| {
        fs::read_to_string(list)
            .expect("Couldn't read the files list")
            .lines()
            .filter(|line| !line.is_empty())
            .map(String::from)
            .collect()
    });

    let analyses = analyze(&host, &dependencies, &patches, wanted.as_ref());
    for (path, records) in analyses {
        let output = analysis_root.join(&path);
        if let Some(dir) = output.parent()
            && let Err(err) = fs::create_dir_all(dir)
        {
            warn!("Couldn't create {}: {}", dir.display(), err);
            continue;
        }
        let mut writer = match fs::File::create(&output) {
            Ok(file) => BufWriter::new(file),
            Err(err) => {
                warn!("Couldn't create {}: {}", output.display(), err);
                continue;
            }
        };
        for record in records {
            writeln!(writer, "{}", record).unwrap();
        }
        writer.flush().unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(files: &[(&str, &str)]) -> Vec<File> {
        files
            .iter()
            .map(|(name, contents)| {
                File::new(
                    Cow::Owned(name.as_bytes().to_vec()),
                    FileType::Host,
                    None,
                    Cow::Owned(contents.as_bytes().to_vec()),
                )
            })
            .collect()
    }

    /// The records of a file, as (kind of record, its syntax or kind, its
    /// sym, its context sym, its location's text) tuples.
    fn summary(src: &str, records: &[String]) -> Vec<String> {
        let lines: Vec<&str> = src.split('\n').collect();
        records
            .iter()
            .map(|record| {
                let value: serde_json::Value = serde_json::from_str(record).unwrap();
                let loc = value["loc"].as_str().unwrap();
                let (line, cols) = loc.split_once(':').unwrap();
                let line: usize = line.parse().unwrap();
                let (start, end) = cols.split_once('-').unwrap_or((cols, cols));
                let (start, end): (usize, usize) = (start.parse().unwrap(), end.parse().unwrap());
                let text = lines[line - 1].get(start..end).unwrap_or("");
                let what = if value.get("source").is_some() {
                    format!("source {}", value["syntax"].as_str().unwrap())
                } else if value.get("structured").is_some() {
                    format!("structured {}", value["kind"].as_str().unwrap())
                } else {
                    format!("target {}", value["kind"].as_str().unwrap())
                };
                let sym = value["sym"].as_str().unwrap_or("");
                let context = value["contextsym"].as_str().unwrap_or("");
                format!("{} {} [{}] '{}'", what, sym, context, text)
            })
            .collect()
    }

    #[test]
    fn test_definitions_and_uses() {
        let base = "<?php\nabstract class Base {\n  protected $phids;\n  const KEY = 'k';\n  public function withPHIDs(array $phids) {\n    $this->phids = $phids;\n    return $this;\n  }\n  abstract public function load();\n}\n";
        let query = "<?php\nfinal class FooQuery extends Base {\n  public function load() {\n    return id(new FooQuery())->withPHIDs(array())->load();\n  }\n  public function key() {\n    return self::KEY . $this->getPHIDs();\n  }\n  public function __call($name, $args) {}\n}\n/**\n * @template T\n * @param T $x\n * @return T\n */\nfunction id($x) { return $x; }\n";
        let files = host(&[("base.php", base), ("query.php", query)]);
        let analyses = analyze(&files, &[], &[], None);
        let base_summary = summary(base, &analyses["base.php"]);
        for expected in [
            "target def FILE_base@2Ephp [] ''",
            "source def,class S_php_base# [] 'Base'",
            "structured class S_php_base# [] 'Base'",
            "source def,field S_php_base#phids. [] '$phids'",
            "target def S_php_base#KEY. [S_php_base#] 'KEY'",
            "source def,method S_php_base#withphids(). [] 'withPHIDs'",
            "target assign S_php_base#phids. [S_php_base#withphids().] 'phids'",
        ] {
            assert!(
                base_summary.contains(&expected.to_string()),
                "{expected} not in {base_summary:#?}"
            );
        }
        let query_summary = summary(query, &analyses["query.php"]);
        for expected in [
            // `extends Base`, `new FooQuery()`, `id()`.
            "target use S_php_base# [S_php_fooquery#] 'Base'",
            "target use S_php_fooquery# [S_php_fooquery#load().] 'FooQuery'",
            "target use S_php_id(). [S_php_fooquery#load().] 'id'",
            // `id()`'s argument's type, then `withPHIDs()`'s `$this`.
            "target use S_php_base#withphids(). [S_php_fooquery#load().] 'withPHIDs'",
            "target use S_php_fooquery#load(). [S_php_fooquery#load().] 'load'",
            "target use S_php_base#KEY. [S_php_fooquery#key().] 'KEY'",
            // A magic accessor of a declared property.
            "target use S_php_base#phids. [S_php_fooquery#key().] 'getPHIDs'",
            "source def,method S_php_id(). [] 'id'",
        ] {
            assert!(
                query_summary.contains(&expected.to_string()),
                "{expected} not in {query_summary:#?}"
            );
        }
        // `load()` overrides `Base::load()`, and `FooQuery` extends `Base`.
        let structured: Vec<serde_json::Value> = analyses["query.php"]
            .iter()
            .map(|record| serde_json::from_str(record).unwrap())
            .filter(|value: &serde_json::Value| value.get("structured").is_some())
            .collect();
        let load = structured
            .iter()
            .find(|value| value["sym"] == "S_php_fooquery#load().")
            .unwrap();
        assert_eq!(load["overrides"][0]["sym"], "S_php_base#load().");
        let class = structured
            .iter()
            .find(|value| value["sym"] == "S_php_fooquery#")
            .unwrap();
        assert_eq!(class["supers"][0]["sym"], "S_php_base#");
    }
}
