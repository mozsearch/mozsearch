extern crate clap;
extern crate env_logger;
#[macro_use]
extern crate log;
extern crate protobuf;
extern crate scip;
extern crate tools;

use clap::Parser;
use lazy_static::lazy_static;
use regex::Regex;
use scip::types::descriptor::Suffix;
use scip::types::occurrence::Typed_range;
use scip::types::{MultiLineRange, SingleLineRange};
use serde_json::Map;
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io;
use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use tools::file_format::analysis::{
    AnalysisKind, AnalysisSource, AnalysisStructured, AnalysisTarget, BindingOwnerLang,
    BindingSlotLang, BindingSlotProps, DocLink, LineRange, Location, SourceRange, SourceTag,
    StructuredBindingSlotInfo, StructuredFieldInfo, StructuredMethodInfo, StructuredOverrideInfo,
    StructuredSuperInfo, StructuredTag, TargetTag, WithLocation,
};
use tools::file_format::analysis_manglings::mangle_file;
use tools::file_format::config;
use tools::jvm_docs::{Piece, jvm_docs};
use ustr::{Ustr, UstrMap, UstrSet, ustr};

use tree_sitter::StreamingIterator as _;

/// Normalize illegal symbol characters into underscores.
fn sanitize_symbol(sym: &str) -> String {
    // Downstream processing of the symbol doesn't deal well with
    // these characters, so replace them with underscores.
    fn is_special_char(c: char) -> bool {
        matches!(c, ',' | ' ' | '\n')
    }
    sym.replace(is_special_char, "_").trim_matches('_').into()
}

fn create_output_dir(output_file: &Path) -> io::Result<()> {
    let mut output_dir = output_file.to_owned();
    output_dir.pop();
    fs::create_dir_all(output_dir)
}

#[derive(Parser)]
struct ScipIndexerCli {
    /// Path to the variable-expanded config file
    #[clap(value_parser)]
    config_file: String,

    /// The tree in the config file we're cross-referencing
    #[clap(value_parser)]
    tree_name: String,

    #[arg(long, value_parser)]
    subtree_name: Option<String>,

    /// Relative path from the root of the searchfox source tree to the SCIP
    /// index's contents.  If the SCIP index is from the root then this should
    /// be ".", otherwise it should be the relative path like "js-subtree/".
    #[arg(long, value_parser)]
    subtree_root: String,

    /// Platform name if this is per-platform.
    #[arg(long, value_parser)]
    platform: Option<String>,

    /// Where to write the documents' analysis files, rather than the tree's
    /// index's analysis directory (ex: a try push's delta's; see
    /// scripts/try-analyze-typescript.sh).
    #[arg(long, value_parser)]
    analysis_root: Option<PathBuf>,

    /// Where the documents' source files are, rather than the tree's files
    /// (ex: a try push's checkout).
    #[arg(long, value_parser)]
    files_root: Option<String>,

    /// Leave out the structured records of the symbols that the documents
    /// don't define (written to a file named after the SCIP index), as an
    /// index of only some files' (ex: scip-typescript's `--only-files`)
    /// should, since the tree's analysis has them.
    #[arg(long)]
    no_leftovers: bool,

    /// The name of a directory of shims (ex: js-environments-projects'
    /// scope shims, `__jsenv_shims__`): their documents aren't written; each
    /// of their definitions (ex: `var ok = new testScope().ok;`'s `ok`) is
    /// instead an alias of its line's last reference (`testScope().ok.`),
    /// which the other documents' occurrences of it are of (and those of
    /// their definitions without one are dropped).
    #[arg(long, value_parser)]
    shims: Option<String>,

    /// The directory of pages' inline scripts' files (`<page>.js`, ex:
    /// js-environments-projects' `__jsenv_inline__`): their documents are
    /// their pages', whose analyses they write (their sources being the
    /// files, which have the pages' positions), and so are their symbols
    /// (their namespaces from the directory's down to the file's, the page's
    /// path's, as a tree file's would be).
    #[arg(long, value_parser)]
    inline_pages: Option<PathBuf>,

    /// rustc analysis directories or scip inputs
    #[arg(value_parser)]
    inputs: Vec<PathBuf>,
}

// https://docs.rs/scip/latest/scip/types/struct.Occurrence.html#structfield.range
fn scip_range_to_searchfox_location(range: &[i32]) -> Location {
    // Searchfox uses 1-indexed lines, 0-indexed columns.
    let line_start = range[0] as u32 + 1;
    let col_start = range[1] as u32;
    let line_end = if range.len() == 3 {
        line_start
    } else {
        range[2] as u32 + 1
    };
    let col_end = *range.last().unwrap() as u32;
    // Rust spans are multi-line... So we just use the start column as
    // the end column if it spans multiple rows, searchfox has fallback
    // code to handle this.
    let col_end = if line_start != line_end {
        col_start
    } else {
        col_end
    };
    Location {
        lineno: line_start,
        col_start,
        col_end,
    }
}

fn scip_typed_range_to_searchfox_location(range: &Typed_range) -> Location {
    match range {
        &Typed_range::SingleLineRange(SingleLineRange {
            line,
            start_character,
            end_character,
            ..
        }) => scip_range_to_searchfox_location(&[line, start_character, end_character]),
        &Typed_range::MultiLineRange(MultiLineRange {
            start_line,
            start_character,
            end_line,
            end_character,
            ..
        }) => scip_range_to_searchfox_location(&[
            start_line,
            start_character,
            end_line,
            end_character,
        ]),
        _ => panic!("Unexpected Typed_range message, cover the new enum values here"),
    }
}

fn node_range_to_searchfox_location(range: tree_sitter::Range) -> Location {
    // Searchfox uses 1-indexed lines, 0-indexed columns while tree-sitter uses
    // 0-based for both.
    Location {
        lineno: range.start_point.row as u32 + 1,
        col_start: range.start_point.column as u32,
        col_end: range.end_point.column as u32,
    }
}
fn node_range_to_searchfox_range(range: tree_sitter::Range) -> SourceRange {
    // Searchfox uses 1-indexed lines, 0-indexed columns while tree-sitter uses
    // 0-based for both.
    SourceRange {
        start_lineno: range.start_point.row as u32 + 1,
        start_col: range.start_point.column as u32,
        end_lineno: range.end_point.row as u32 + 1,
        end_col: range.end_point.column as u32,
    }
}

/// (Buffered: serde_json writes a record in many small pieces, which were a
/// system call each, most of the indexer's time.)
fn write_line(mut file: &mut BufWriter<File>, data: &impl serde::Serialize) {
    use std::io::Write;
    serde_json::to_writer(&mut file, data).unwrap();
    file.write_all(b"\n").unwrap();
}

fn scip_roles_to_searchfox_analysis_kind(roles: i32) -> AnalysisKind {
    macro_rules! map_to_searchfox {
        ($scip:ident, $sfox:ident) => {
            if roles & scip::types::SymbolRole::$scip as i32 != 0 {
                return AnalysisKind::$sfox;
            }
        };
    }

    map_to_searchfox!(Definition, Def);
    map_to_searchfox!(Import, Use);
    // Read/Write would be pretty neat to have, but neither rust-analyzer or
    // scip-typescript generates these values.
    map_to_searchfox!(WriteAccess, Use);
    map_to_searchfox!(ReadAccess, Use);
    map_to_searchfox!(Generated, Use);
    // This would be very interesting if it works for rust-analyzer, as our
    // current file-level granularity for determining the pathkind for grouping
    // obviously will be wrong for tests in the source file, which is definitely
    // a rust idiom.   (Also a python idiom too!)
    map_to_searchfox!(Test, Use);
    map_to_searchfox!(Import, Use);

    AnalysisKind::Use
}

/// Our specifically handled languages for conditional logic.  We currently
/// require tree-sitter support for all supported languages.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ScipLang {
    Python,
    Rust,
    Typescript,
    Jvm,
}

enum PrettyAction {
    /// Don't include this in the pretty, but keep using what we've built.
    Omit,
    /// Append this to the current list of pieces.
    Append,
    /// Reset the list and use this as the first entry of the new list.
    ResetAndUse,
    /// The symbol name is known to be useless and some other means of inferring
    /// a pretty name (Ex: from the documentation) must be used.  Reset the list
    /// and use the alternate name source.  Note that it's expected this will be
    /// the last directive expected; re-evaluate if you need to use this rule
    /// more than once.
    UseAlternateSource,
}

/// Helper structure that we use to populate our tree-sitter queries.  See the
/// block comment in `analyze_using_scip` for context.
///
/// This structure captures the relevant data for queries that help us know
/// which SCIP occurrence should be the definition that starts a nesting range
/// both for position:sticky purposes and for context/contextsym purposes.
/// In general this just means knowing the node name for a given construct plus
/// the field names for the name and body.  Frequently the field name is "name",
/// but sometimes it can be something like "type".  Usually the body is "body".
///
/// Note that the query syntax is quite powerful and the names of captures could
/// potentially be used to encode metadata, so if making any changes to the type
/// here or adding a whole bunch of additional instances below, it's probably
/// worth considering moving to using externally stored ".scm" files which
/// have semantic capture groups instead of this current approach.  In
/// particular, alternations could be invaluable.  Also, we should avoid doing
/// anything that resembles reinventing `tree-sitter-highlight`.
///
/// The current approach has been chosen for prototyping expediency and for
/// ease of adding sidecar data, but as noted above and after having done
/// additional research, especially around conventions (and limited rust binding
/// support) for `#`-prefixed predicates, it's clear this is not the path
/// forward without a very good reason.  (Readability could be a good reason;
/// the s-expr syntax is powerful but probably unfamiliar to most people.  That
/// said, its use around tree-sitter is so common that it seems like a
/// reasonable thing to understand if touching tree-sitter related code.)
///
/// A reasonable hybrid approach, depending on how easy it is to add custom
/// predicates to the rust bindings, is to embed full s-exprs here but leave
/// our sidecar structure so that we can just use rust logic for what would
/// otherwise be potentially complex predicates.
struct SitterNesting {
    root_node_type: Vec<&'static str>,
    name_field: &'static str,
    body_field: &'static str,
    body_node: &'static str,
}

lazy_static! {
    // our list is manually derived from the tags.scm file:
    // https://github.com/tree-sitter/tree-sitter-python/blob/master/queries/tags.scm
    static ref PYTHON_NESTING: Vec<SitterNesting> = vec![
        SitterNesting {
            root_node_type: vec!["class_definition"],
            name_field: "name",
            body_field: "body",
            body_node: "",
        },
        SitterNesting {
            root_node_type: vec!["function_definition"],
            name_field: "name",
            body_field: "body",
            body_node: "",
        },
    ];
    // our list is manually derived from the tags.scm file:
    // https://github.com/tree-sitter/tree-sitter-rust/blob/master/queries/tags.scm
    static ref RUST_NESTING: Vec<SitterNesting> = vec![
        SitterNesting {
            root_node_type: vec!["struct_item"],
            name_field: "name",
            body_field: "body",
            body_node: "",
        },
        SitterNesting {
            root_node_type: vec!["enum_item"],
            name_field: "name",
            body_field: "body",
            body_node: "",
        },
        SitterNesting {
            root_node_type: vec!["union_item"],
            name_field: "name",
            body_field: "body",
            body_node: "",
        },
        SitterNesting {
            root_node_type: vec!["function_item"],
            name_field: "name",
            body_field: "body",
            body_node: "",
        },
        SitterNesting {
            root_node_type: vec!["trait_item"],
            name_field: "name",
            body_field: "body",
            body_node: "",
        },
        SitterNesting {
            root_node_type: vec!["mod_item"],
            name_field: "name",
            body_field: "body",
            body_node: "",
        },
        // TODO macro_definition lacks a body so the body needs to be the parent
        // node maybe?
        //
        // impl can also have a "trait" field, but symbol-wise I think the
        // important symbol for context is the struct type not the trait type.
        SitterNesting {
            root_node_type: vec!["impl_item"],
            name_field: "type",
            body_field: "body",
            body_node: "",
        },
    ];
    // tree-sitter support for typescript is a little weird because the
    // typescript languages (typescript and tsx) extend the javascript
    // language.
    //
    // for now we manually derive these from both base queries tags.scm files:
    // https://github.com/tree-sitter/tree-sitter-javascript/blob/master/queries/tags.scm
    // https://github.com/tree-sitter/tree-sitter-typescript/blob/master/queries/tags.scm
    static ref JS_NESTING: Vec<SitterNesting> = vec![
        // ### from the JS tags
        SitterNesting {
            root_node_type: vec!["method_definition"],
            name_field: "name",
            body_field: "body",
            body_node: "",
        },
        // There's an alt over class and class_declaration; class_declaration
        // becomes "class" if we add a "let blah = " ahead of it (and it stops
        // being a declaration).
        SitterNesting {
            root_node_type: vec!["class", "class_declaration"],
            name_field: "name",
            body_field: "body",
            body_node: "",
        },
        // There's also an alt over function/generators
        SitterNesting {
            root_node_type: vec![
                "function_expression",
                "function_declaration",
                "generator_function",
                "generator_function_declaration"
            ],
            name_field: "name",
            body_field: "body",
            body_node: "",
        },
        // TODO: tags.scm has logic for lexical binds on arrow functions and
        // this is worth considering, although arguably this might also resemble
        // the lambda case.  But this is also beyond our current approach with
        // generated syntax.  Also, conceptually, the arrow functions should
        // already exist within a nesting scope, which raises the question of
        // whether it's actually desirable to treat them like C++ lambdas which
        // we also currently fold in.
        // TODO: There's also property-defined arrow functions.
        //
        // ### from the TS tags
        // XXX skipping function_signature because it lacks a directly available
        // body.
        // XXX skipping (abstract_)method_signature because it lacks a directly
        // available body.
        SitterNesting {
            root_node_type: vec!["abstract_class_declaration"],
            name_field: "name",
            body_field: "body",
            body_node: "",
        },
        SitterNesting {
            root_node_type: vec!["module"],
            name_field: "name",
            body_field: "body",
            body_node: "",
        },
        SitterNesting {
            root_node_type: vec!["interface_declaration"],
            name_field: "name",
            body_field: "body",
            body_node: "",
        },
    ];
    // https://github.com/tree-sitter/tree-sitter-java/blob/master/queries/tags.scm
    static ref JAVA_NESTING: Vec<SitterNesting> = vec![
        SitterNesting {
            root_node_type: vec!["class_declaration"],
            name_field: "name",
            body_field: "body",
            body_node: "",
        },
        SitterNesting {
            root_node_type: vec!["method_declaration"],
            name_field: "name",
            body_field: "body",
            body_node: "",
        },
        SitterNesting {
            root_node_type: vec!["interface_declaration"],
            name_field: "name",
            body_field: "body",
            body_node: "",
        },
    ];
    // no tags.scm in tree-sitter-kotlin
    static ref KOTLIN_NESTING: Vec<SitterNesting> = vec![
        SitterNesting {
            root_node_type: vec!["class_declaration"],
            name_field: "name",
            body_field: "",
            body_node: "class_body",
        },
        SitterNesting {
            root_node_type: vec!["function_declaration"],
            name_field: "name",
            body_field: "",
            body_node: "function_body",
        },
    ];
}

struct NestedSymbol {
    /// The symbol covering this nested range that should be used for
    /// contextsym.
    sym: Ustr,
    /// The pretty identifier of that symbol.
    pretty: Ustr,
    /// The range it covers; we really only need the last line, but include this
    /// for debugging.
    nesting_range: SourceRange,
}

/// The grammars documents are parsed with (for their nesting; see
/// `nesting_query`).
#[derive(Clone, Copy)]
enum Grammar {
    Python,
    Rust,
    Typescript,
    Tsx,
    Java,
    Kotlin,
}

/// A grammar's language and nesting query, compiled once per process, not
/// once per document: compiling one (tree-sitter's analysis of its patterns)
/// was 86% of scip-indexer's CPU for a batch of 8,735 small documents
/// (web-platform-tests' Test262 tests; single-threaded, 88.7 s, now 6.8 s).
fn nesting_query(grammar: Grammar) -> &'static (tree_sitter::Language, tree_sitter::Query) {
    static QUERIES: [std::sync::OnceLock<(tree_sitter::Language, tree_sitter::Query)>; 6] =
        [const { std::sync::OnceLock::new() }; 6];
    QUERIES[grammar as usize].get_or_init(|| {
        let (language, nesting): (tree_sitter::Language, &Vec<SitterNesting>) = match grammar {
            Grammar::Python => (tree_sitter_python::LANGUAGE.into(), &PYTHON_NESTING),
            Grammar::Rust => (tree_sitter_rust::LANGUAGE.into(), &RUST_NESTING),
            Grammar::Typescript => (
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
                &JS_NESTING,
            ),
            Grammar::Tsx => (tree_sitter_typescript::LANGUAGE_TSX.into(), &JS_NESTING),
            Grammar::Java => (tree_sitter_java::LANGUAGE.into(), &JAVA_NESTING),
            Grammar::Kotlin => (tree_sitter_kotlin_ng::LANGUAGE.into(), &KOTLIN_NESTING),
        };
        let query = compile_nesting_queries(&language, nesting);
        (language, query)
    })
}

fn compile_nesting_queries(
    lang: &tree_sitter::Language,
    nesting: &[SitterNesting],
) -> tree_sitter::Query {
    let query_pats: Vec<String> = nesting
        .iter()
        .map(|ndef| {
            let mut parts = vec![];
            let mut indent = "";
            if ndef.root_node_type.len() > 1 {
                parts.push("[".to_string());
                indent = "  ";
            }
            for node_type in &ndef.root_node_type {
                parts.push(format!(
                    "{}({} {}: (_) @name {}({}) @body)",
                    indent,
                    node_type,
                    ndef.name_field,
                    if !ndef.body_field.is_empty() {
                        format!("{}: ", ndef.body_field)
                    } else {
                        "".to_string()
                    },
                    if ndef.body_node.is_empty() {
                        "_"
                    } else {
                        ndef.body_node
                    }
                ));
            }
            if ndef.root_node_type.len() > 1 {
                parts.push("]".to_string());
            }
            parts.join("\n")
        })
        .collect();
    tree_sitter::Query::new(lang, &query_pats.join("\n")).unwrap()
}

// ### Process SCIP Descriptors
//
// Map the descriptor individually to build up canonical
// mozsearch symbol name.  In general, we maintain the SCIP
// descriptor syntax because there's no reason not to.  The main
// exception is we don't re-wrap backtick-enclosed values.
// (Interestingly, the scip lib's format_symbol_with method also
// does not re-wrap descriptors, but this is probably an
// oversight.)
//
// Note that this implementation inherently looks a lot like
// part of the scip crate's format_symbol_with impl out of
// necessity (we're reversing an explicit spec).  We don't call
// that method with a format option to just request the
// descriptors because that method is destructive and we both
// want to ensure stability and control of this mapping, like
// not emitting backticks.  This is very much a one-way mapping
// with policy decisions made here.
struct SymbolAnalysis {
    kind: Option<&'static str>,
    pretty: Ustr,
    norm_sym: Ustr,
    parent_sym: Option<Ustr>,
    contributes_to_parent: bool,
}

/// The documentation of an external symbol (one the index uses but doesn't
/// define), by its descriptors: for JVM symbols, Android's reference (of the
/// platform, and the Java APIs it provides) and AndroidX's (see
/// `tools::jvm_docs`).
fn external_docs(lang: &ScipLang, symbol: &scip::types::Symbol) -> Vec<DocLink> {
    if !matches!(lang, ScipLang::Jvm) {
        return vec![];
    }
    let mut pieces = vec![];
    for descriptor in &symbol.descriptors {
        let name = descriptor.name.as_str();
        pieces.push(match descriptor.suffix.enum_value() {
            Ok(Suffix::Package | Suffix::Namespace) => Piece::Package(name),
            Ok(Suffix::Type) => Piece::Type(name),
            Ok(Suffix::Term) => Piece::Term(name),
            Ok(Suffix::Method) => Piece::Method(name),
            _ => return vec![],
        });
    }
    jvm_docs(&pieces)
}

fn symbol_name(lang_name: &str, subtree_name: Option<&str>, scip_symbol: &str) -> Ustr {
    if let Some(subtree_name) = subtree_name {
        ustr(&format!("S_{}_{}_{}", lang_name, subtree_name, scip_symbol))
    } else {
        ustr(&format!("S_{}_{}", lang_name, scip_symbol))
    }
}

fn analyse_symbol(
    symbol: &scip::types::Symbol,
    enclosing: Option<Ustr>,
    lang: &ScipLang,
    lang_name: &str,
    subtree_name: Option<&str>,
    relative_path: &str,
    doc_name: Option<&str>,
) -> SymbolAnalysis {
    let mut pretty_pieces = vec![];
    let mut sym_pieces = vec![];
    let mut last_kind = None;
    let mut last_contributes_to_parent = false;
    let mut prev_kind = None;

    if !symbol.package.name.is_empty() {
        sym_pieces.push(format!("{}/", symbol.package.name));
    }

    for descriptor in &symbol.descriptors {
        // Ignore descriptor enums from the future, skipping them.
        let suffix = match descriptor.suffix.enum_value() {
            // UnspecifiedSuffix is weird because it's an in-domain
            // value (it's explicitly part of the protobuf schema
            // for suffix), but since currently the suffix is only
            // built by parsing a string encoding of the enum, it
            // logically is similar in nature to the enum_value
            // being an Err.  Regardless, we skip it.
            Ok(Suffix::UnspecifiedSuffix) => {
                warn!("Experienced unspecified suffix on {}", symbol);
                continue;
            }
            Ok(v) => v,
            Err(_) => {
                warn!("Experienced weird suffix error on {}", symbol);
                continue;
            }
        };
        let escaped = sanitize_symbol(&descriptor.name);

        let (sym_piece, pretty_action, maybe_kind, contributes_to_parent) = match suffix {
            // Confusingly, package is deprecated in favor of
            // namespace, but right now the SCIP crate parses '/'
            // as Package, not Namespace.
            Suffix::Package | Suffix::Namespace => {
                // Pretty: For JS/TS the namespace includes the file path which
                // ends up way too verbose and now how humans would describe
                // things.
                //
                // For Rust, since github.com/rust-lang/rust-analyzer/pull/23173
                // symbols are namespaced by target (lib, bin/<bin>, etc).
                // Omit the leading lib:: or it ends up being added everywhere.
                //
                // TODO: Handle scip-typescript emitting symbols for file names
                // since our explicit heuristic above ends up leaving them
                // entirely with an empty pretty, and in that case we do want
                // to emit the path as a pretty, but we also want to emit a
                // "FILE_" symbol instead of a scip "S_" symbol.
                //
                // TODO: it would also be good to emit a "namespace" kind and/or
                // symbol for rust modules as we go? (For C++ we don't
                // emit a structured record but do emit an "NS_"-prefixed sym.)
                (
                    format!("{}/", escaped),
                    match lang {
                        ScipLang::Typescript => PrettyAction::Omit,
                        ScipLang::Rust
                            if Some(descriptor) == symbol.descriptors.first()
                                && descriptor.name == "lib" =>
                        {
                            PrettyAction::Omit
                        }
                        _ => PrettyAction::Append,
                    },
                    None,
                    false,
                )
            }
            Suffix::Type => (
                format!("{}#", escaped),
                PrettyAction::Append,
                Some("class"),
                false,
            ),
            Suffix::Term => (
                format!("{}.", escaped),
                PrettyAction::Append,
                Some("field"),
                true,
            ),
            Suffix::Method => (
                format!(
                    "{}({}).",
                    escaped,
                    sanitize_symbol(&descriptor.disambiguator)
                ),
                PrettyAction::Append,
                Some("method"),
                true,
            ),
            Suffix::TypeParameter => {
                // Not sure what cases this is used in...
                (
                    format!("[{}]", escaped),
                    PrettyAction::ResetAndUse,
                    None,
                    false,
                )
            }
            Suffix::Parameter => {
                // For now, at least, arguments don't get tracked by the parent.
                (
                    format!("({})", escaped),
                    PrettyAction::ResetAndUse,
                    Some("arg"),
                    false,
                )
            }
            Suffix::Macro => (
                format!("{}!", escaped),
                PrettyAction::Append,
                Some("macro"),
                false,
            ),
            Suffix::Meta => {
                // We see this used for fields in JS, at least when
                // preceded by a `Type#`.
                (
                    format!("{}:", escaped),
                    PrettyAction::Append,
                    Some("field"),
                    true,
                )
            }
            // Local is special because the symbol's "scheme" is
            // "local", so the suffix is interesting as a marker,
            // but doesn't actually exist on the descriptor as
            // an actual string suffix.
            Suffix::Local => {
                // We prefix the local with the relative path of the
                // doc, which should be the same as scip-typescript.
                // Conceptually, this is similar to what we do with
                // C++ where we hash over the filename/line and the
                // variable name.
                //
                // We also put a "#" on there to try and do a little
                // extra name-spacing.
                (
                    format!("{}/#{}", sanitize_symbol(relative_path), escaped),
                    PrettyAction::UseAlternateSource,
                    None,
                    false,
                )
            }
            // Suffix::UnspecifiedSuffix is not possible because we
            // excluded it above, but rust doesn't know that.
            Suffix::UnspecifiedSuffix => ("".to_owned(), PrettyAction::Omit, None, false),
        };
        prev_kind = last_kind;
        last_kind = maybe_kind;
        last_contributes_to_parent = contributes_to_parent;

        sym_pieces.push(sym_piece);

        match pretty_action {
            PrettyAction::Omit => {}
            PrettyAction::Append => {
                pretty_pieces.push(descriptor.name.clone());
            }
            PrettyAction::ResetAndUse => {
                pretty_pieces.clear();
                pretty_pieces.push(descriptor.name.clone());
            }
            PrettyAction::UseAlternateSource => {
                pretty_pieces.clear();
                if let Some(name) = doc_name {
                    pretty_pieces.push(name.to_string());
                } else {
                    pretty_pieces.push("unknown".to_string());
                }
            }
        }
    }

    // We've standardized on "::" as the delimiter here even though
    // one might argue on a convention of using ".".  But crossref
    // currently requires "::" and this seems like a reasonable
    // convention.  Especially as the introduction of private JS
    // symbols prefixed with "#" has mooted the hacky syntax
    // previously used by mozsearch and used as a convention on MDN
    // URLs.
    let pretty = ustr(&pretty_pieces.join("::"));
    let norm_sym = symbol_name(lang_name, subtree_name, &sym_pieces.join(""));

    // Infer a parent sym if it seems to be a slice
    let parent_sym = enclosing.or_else(|| {
        if prev_kind == Some("class") && sym_pieces.len() >= 2 {
            Some(symbol_name(
                lang_name,
                subtree_name,
                &sym_pieces[..sym_pieces.len() - 1].join(""),
            ))
        } else {
            None
        }
    });

    SymbolAnalysis {
        kind: last_kind,
        pretty,
        norm_sym,
        parent_sym,
        contributes_to_parent: last_contributes_to_parent,
    }
}

/// Resolve shims' definitions to their aliases (see `ScipIndexerCli::shims`).
fn resolve_shims(index: &mut scip::types::Index, shims: &str) {
    use std::collections::HashMap;
    let is_shim =
        |doc: &scip::types::Document| doc.relative_path.split('/').any(|part| part == shims);
    let definition = scip::types::SymbolRole::Definition as i32;
    let mut aliases: HashMap<String, Option<String>> = HashMap::new();
    for doc in index.documents.iter().filter(|d| is_shim(d)) {
        for def in doc
            .occurrences
            .iter()
            .filter(|o| o.symbol_roles & definition != 0 && !o.symbol.starts_with("local "))
        {
            let line = def.range.first().copied();
            let target = doc
                .occurrences
                .iter()
                .filter(|o| {
                    o.range.first().copied() == line
                        && o.symbol != def.symbol
                        && o.symbol_roles & definition == 0
                        && !o.symbol.starts_with("local ")
                })
                .max_by_key(|o| o.range.get(1).copied().unwrap_or(0))
                .map(|o| o.symbol.clone());
            aliases.insert(def.symbol.clone(), target);
        }
    }
    index.documents.retain(|d| !is_shim(d));
    for doc in index.documents.iter_mut() {
        doc.occurrences
            .retain_mut(|o| match aliases.get(&o.symbol) {
                Some(Some(target)) => {
                    o.symbol = target.clone();
                    true
                }
                Some(None) => false,
                None => true,
            });
    }
    index
        .external_symbols
        .retain(|s| !aliases.contains_key(&s.symbol));
}

/// The package scip-typescript names a file's symbols by, and the file's
/// namespaces after it (its Packages.ts): those of the nearest directory above
/// it with a package.json (its name and version, `HEAD` without one; an
/// anonymous package, None, without a name), and its path from there; or
/// None, and its absolute path.
fn js_package_of(file: &Path) -> (Option<scip::types::Package>, Vec<String>) {
    let mut names: Vec<String> = file
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .into_iter()
        .collect();
    let mut dir = file.parent().map(Path::to_path_buf);
    while let Some(d) = dir {
        let package_json = d.join("package.json");
        if package_json.is_file() {
            let json: serde_json::Value = std::fs::read_to_string(&package_json)
                .ok()
                .and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or_default();
            let package = json["name"].as_str().map(|name| scip::types::Package {
                manager: "npm".to_string(),
                name: name.to_string(),
                version: json["version"].as_str().unwrap_or("HEAD").to_string(),
                ..Default::default()
            });
            names.reverse();
            return (package, names);
        }
        if let Some(name) = d.file_name() {
            names.push(name.to_string_lossy().to_string());
        }
        dir = d.parent().map(Path::to_path_buf);
    }
    names.reverse();
    (None, names)
}

/// Make pages' inline scripts' documents their pages' (see
/// `ScipIndexerCli::inline_pages`), returning each page's file: their paths,
/// and their symbols', whose package and namespaces down to their file's
/// (`.../<dir>/<page>.js/`) become those a tree file at the page's path
/// would have (see `js_package_of`).
fn resolve_inline_pages(
    index: &mut scip::types::Index,
    dir: &Path,
    files_root: &Path,
) -> std::collections::HashMap<String, PathBuf> {
    use std::collections::HashMap;
    let mut files: HashMap<String, PathBuf> = HashMap::new();
    let Some(marker) = dir.file_name().and_then(|n| n.to_str()) else {
        return files;
    };
    // (A path's page, its components after the directory's, without `.js`.)
    let page_of = |path: &str| -> Option<String> {
        let mut parts = path.split('/');
        parts.by_ref().find(|part| *part == marker)?;
        let rest: Vec<&str> = parts.collect();
        rest.join("/").strip_suffix(".js").map(str::to_string)
    };
    for doc in index.documents.iter_mut() {
        if let Some(page) = page_of(&doc.relative_path) {
            files.insert(page.clone(), dir.join(format!("{}.js", page)));
            doc.relative_path = page;
        }
    }
    if files.is_empty() {
        return files;
    }
    let packages: HashMap<&str, (Option<scip::types::Package>, Vec<String>)> = files
        .keys()
        .map(|page| (page.as_str(), js_package_of(&files_root.join(page))))
        .collect();
    let rewrite = |symbol: &mut String| {
        if !symbol.contains(marker) || symbol.starts_with("local ") {
            return;
        }
        let Ok(mut parsed) = scip::symbol::parse_symbol(symbol) else {
            return;
        };
        let Some(at) = parsed.descriptors.iter().position(|d| d.name == marker) else {
            return;
        };
        let mut descriptors: Vec<scip::types::Descriptor> =
            parsed.descriptors.drain(at + 1..).collect();
        // (The file's namespace, `<page>.js`, the one whose path is a page's.)
        let mut path = String::new();
        let mut file = None;
        for (i, descriptor) in descriptors.iter().enumerate() {
            if !path.is_empty() {
                path.push('/');
            }
            path.push_str(&descriptor.name);
            if let Some(package) = path.strip_suffix(".js").and_then(|p| packages.get(p)) {
                file = Some((i, package));
                break;
            }
        }
        let Some((i, (package, names))) = file else {
            return;
        };
        let rest = descriptors.split_off(i + 1);
        let suffix = descriptors[i].suffix;
        parsed.descriptors = names
            .iter()
            .map(|name| scip::types::Descriptor {
                name: name.clone(),
                suffix,
                ..Default::default()
            })
            .chain(rest)
            .collect();
        if let Some(package) = package {
            parsed.package = protobuf::MessageField::some(package.clone());
        }
        *symbol = scip::symbol::format_symbol(parsed);
    };
    let rewrite_info = |info: &mut scip::types::SymbolInformation| {
        rewrite(&mut info.symbol);
        rewrite(&mut info.enclosing_symbol);
        for relationship in info.relationships.iter_mut() {
            rewrite(&mut relationship.symbol);
        }
    };
    for doc in index.documents.iter_mut() {
        for occurrence in doc.occurrences.iter_mut() {
            rewrite(&mut occurrence.symbol);
        }
        doc.symbols.iter_mut().for_each(rewrite_info);
        // (And its hovers' file name, ex: its module's, `module <page>.js`.)
        if let Some(name) = files
            .contains_key(&doc.relative_path)
            .then(|| doc.relative_path.rsplit('/').next())
            .flatten()
        {
            let file_name = format!("{}.js", name);
            for info in doc.symbols.iter_mut() {
                for text in info.documentation.iter_mut() {
                    if text.contains(&file_name) {
                        *text = text.replace(&file_name, name);
                    }
                }
                if let Some(signature) = info.signature_documentation.as_mut()
                    && signature.text.contains(&file_name)
                {
                    signature.text = signature.text.replace(&file_name, name);
                }
            }
        }
    }
    index.external_symbols.iter_mut().for_each(rewrite_info);
    files
}

#[allow(clippy::too_many_arguments)]
fn analyze_using_scip(
    tree_config: &config::TreeConfig,
    subtree_name: Option<&str>,
    subtree_root: &str,
    platform: &Option<String>,
    analysis_root: Option<&Path>,
    leftovers: bool,
    shims: Option<&str>,
    inline_pages: Option<&Path>,
    scip_file: PathBuf,
) {
    use protobuf::Message;
    use scip::types::*;

    let file = File::open(&scip_file).expect("Can't open scip file");
    let byte_count = file.metadata().expect("Failed to get file metadata").len();
    let mut file = BufReader::new(file);
    let mut file = protobuf::CodedInputStream::from_buf_read(&mut file);
    let mut index = Index::parse_from(&mut file).expect("Failed to read scip index");
    if let Some(shims) = shims {
        resolve_shims(&mut index, shims);
    }
    let inline_files = inline_pages
        .map(|dir| resolve_inline_pages(&mut index, dir, Path::new(&tree_config.paths.files_path)))
        .unwrap_or_default();
    let index = index;

    let mut scip_symbol_to_structured: UstrMap<AnalysisStructured> = UstrMap::default();
    let mut our_symbol_to_scip_sym: UstrMap<Ustr> = UstrMap::default();
    // When walking the relationship edges for doc.symbols we may learn about
    // superclasses or overridden methods that we never receive more information
    // for.  (For example. JDK and AndroidX classes.)  We keep track of these so
    // we can generate best-effort structured representations for these cases.
    let mut possible_unknown_scip_symbols: UstrMap<SymbolAnalysis> = UstrMap::default();

    // (An empty index has nothing to analyze, ex: the phabricator tree's
    // rust.scip, which its build writes empty while the tree has no Rust
    // crate; not an unsupported language, which the config8 runs of
    // 2026-12-15/16 warned of.)
    if index.documents.is_empty() && index.external_symbols.is_empty() {
        info!(
            "{} is an empty SCIP index ({} bytes); nothing to analyze.",
            scip_file.display(),
            byte_count
        );
        return;
    }
    let (lang_name, lang) = match index.metadata.tool_info.name.as_str() {
        "rust-analyzer" => ("rs", ScipLang::Rust),
        "scip-python" => ("py", ScipLang::Python),
        "scip-typescript" => ("js", ScipLang::Typescript),
        "scip-java" => ("jvm", ScipLang::Jvm),
        tool => {
            warn!(
                "{}: unsupported SCIP indexer {:?}; we need tree-sitter support.",
                scip_file.display(),
                tool
            );
            return;
        }
    };

    // ## First Pass: Process Symbol Definitions
    //
    // It's necessary to process all of the symbol definitions first because
    // occurrences can reference symbols defined in other documents.  (The
    // exception is locals inherently are file-local.)
    //
    // This also provides us a good opportunity to normalize the symbol names we
    // see and perform structural inference from the descriptors.  Structural
    // inference inherently involves mutating symbols as we go, so we do not
    // write anything out during this pass.  This is just as well as we can make
    // sure to only emit structured information at the point of definition
    // (which we do not know until we look at the occurrences).
    // (The documents' symbols, and the index's external symbols: an index of
    // only some files' has the symbols its documents use that other files
    // define, as their documents would; see scip-typescript's --only-files.)
    let symbol_infos = index
        .documents
        .iter()
        .flat_map(|doc| {
            doc.symbols
                .iter()
                .map(move |info| (doc.relative_path.as_str(), info))
        })
        .chain(index.external_symbols.iter().map(|info| ("", info)));
    for (relative_path, scip_sym_info) in symbol_infos {
        // Process each symbol to:
        // - Derive a canonical mozsearch symbol name and map it.
        // - Derive structured analysis information that we will emit in the
        //   next pass if/when we see the definition.
        if let Ok(scip_sym) = scip::symbol::parse_symbol(&scip_sym_info.symbol) {
            // ### Extract Metadata from Documentation Markdown
            //
            // The documentation is what VS Code shows in tooltips for
            // symbols, which means there's dense information in there that
            // can be quite useful, but that it's intended for human
            // consumption, which means we need to regex it out.

            // XXX these should be made Option<u32>, but StructuredFieldInfo
            // needs to have its signature updated.  Right now this is hacky.
            let size_bytes = 0;
            //let mut align_bytes = 0;
            let offset_bytes = 0;

            // High confidence identifier name of what's being defined for
            // fallback use in the case of locals as extracted from the doc
            // strings.
            //
            // Because the doc strings are intended to be human-readable
            // rather than machine-readable, this may not always be
            // something we can reliably parse.  In particular, rust-analyzer
            // likes to excerpt the declaration, and our whole point in
            // using SCIP is to not be writing our own rust parser, although
            // we can probably evolve good-enough regexps, etc.
            //
            // TODO: Consider allowing for a fix-up pass when processing the
            // occurrences when we can potentially have the underlying token
            // available and/or a full tree-sitter parse.
            let mut fallback_kind = None;
            let mut doc_name = None;
            let mut type_pretty = None;

            lazy_static! {
                // used for modules, classes
                static ref RE_KT_FUNCTION: Regex =
                    Regex::new(r"^```kt\n([^ ]+) ([^ ]+) fun ([^ ]+)\(.*\)(?:: (.*))?\n```$").unwrap();
            }

            // TODO: Consider trying to do something where the documentation
            // is actually a real docstring.
            for (i, doc) in scip_sym_info.documentation.iter().enumerate() {
                if i == 0 {
                    match &lang {
                        ScipLang::Python => {
                            // TODO: try and extract some info from here;
                            // It looks like this could be very descriptor-dependent.
                        }
                        ScipLang::Rust => {}
                        ScipLang::Typescript => {}
                        ScipLang::Jvm => {
                            if let Some(caps) = RE_KT_FUNCTION.captures(doc) {
                                fallback_kind = Some("method");
                                if let Some(s) = caps.get(3) {
                                    doc_name = Some(s.as_str().to_string());
                                }
                            }
                        }
                    }
                }
                // Otherwise this is an extracted docstring, which we can't
                //use yet.
            }

            // Signature documentation is new and a more reliable source of
            // type information.
            if let Some(doc) = scip_sym_info.signature_documentation.as_ref()
                && !doc.text.is_empty()
            {
                lazy_static! {
                    // used for fields, methods, arguments/parameters
                    static ref RE_TS_TYPED: Regex =
                        Regex::new(r"^([^ ]+) (.+): ([^\n]+)$").unwrap();
                    // used for modules, classes
                    static ref RE_TS_UNTYPED: Regex =
                        Regex::new(r"^([^ ]+) (.+)\$").unwrap();
                }

                // (A hook's, scip-typescript's --hooks: `(hook) testSteps`.)
                if lang == ScipLang::Typescript
                    && let Some(name) = doc.text.strip_prefix("(hook) ")
                {
                    fallback_kind = Some("hook");
                    doc_name = Some(name.to_string());
                } else if lang == ScipLang::Typescript
                    && let Some(caps) = RE_TS_TYPED.captures(&doc.text)
                {
                    if let Some(s) = caps.get(1) {
                        fallback_kind = Some(s.as_str().trim_matches(|c| c == '(' || c == ')'));
                    }
                    if let Some(s) = caps.get(2) {
                        doc_name = Some(s.as_str().to_string());
                    }
                    if let Some(s) = caps.get(3) {
                        type_pretty = Some(ustr(s.as_str()));
                    }
                } else if lang == ScipLang::Typescript
                    && let Some(caps) = RE_TS_UNTYPED.captures(&doc.text)
                    && let Some(s) = caps.get(2)
                {
                    doc_name = Some(s.as_str().to_string());
                } else {
                    type_pretty = Some(ustr(&doc.text));
                }
            }

            let display_name = if !scip_sym_info.display_name.is_empty() {
                Some(scip_sym_info.display_name.as_str())
            } else {
                doc_name.as_deref()
            };

            let enclosing_symbol = if !scip_sym_info.enclosing_symbol.is_empty() {
                if let Ok(enclosing_symbol) =
                    scip::symbol::parse_symbol(&scip_sym_info.enclosing_symbol)
                {
                    let enclosing_symbol_info = analyse_symbol(
                        &enclosing_symbol,
                        None,
                        &lang,
                        lang_name,
                        subtree_name,
                        relative_path,
                        None,
                    );
                    Some(enclosing_symbol_info.norm_sym)
                } else {
                    info!("bad enclosing symbol: {}", scip_sym_info.enclosing_symbol);
                    None
                }
            } else {
                None
            };

            let mut symbol_info = analyse_symbol(
                &scip_sym,
                enclosing_symbol,
                &lang,
                lang_name,
                subtree_name,
                relative_path,
                display_name,
            );

            // A TypeScript property or variable whose value is a function, ex: an
            // object literal's `init() {}`, is a method, as its signature says
            // (`(method) init(): void`), though its descriptor (a meta or term
            // descriptor) says it's a field.
            if lang == ScipLang::Typescript
                && symbol_info.kind == Some("field")
                && matches!(fallback_kind, Some("method" | "function"))
            {
                symbol_info.kind = Some("method");
            }
            // (A hook's descriptor is a meta descriptor, its using script's,
            // whose path its pretty has, ex: `testing/xpcshell/head.js::run_test`,
            // as a namespace: its definitions, the tests' declarations, have
            // its name as theirs.)
            if fallback_kind == Some("hook") {
                symbol_info.kind = Some("hook");
                let path = scip_sym
                    .descriptors
                    .iter()
                    .filter(|d| {
                        matches!(
                            d.suffix.enum_value(),
                            Ok(Suffix::Namespace | Suffix::Package)
                        )
                    })
                    .map(|d| d.name.as_str())
                    .collect::<Vec<_>>()
                    .join("/");
                if let Some(last) = scip_sym.descriptors.last()
                    && !path.is_empty()
                {
                    symbol_info.pretty = ustr(&format!("{}::{}", path, last.name));
                }
            }

            let mut supers = vec![];
            let mut overrides = vec![];
            let mut hooks = vec![];

            // SCIP provides the full transitive closure of relationships,
            // but our current model favors only having the immediate links.
            // TODO: filter out indirect ancestors
            for rel in &scip_sym_info.relationships {
                let Ok(rel_scip_sym) = scip::symbol::parse_symbol(&rel.symbol) else {
                    info!("bad relationship symbol: {}", rel.symbol);
                    continue;
                };
                let parent_symbol_info = analyse_symbol(
                    &rel_scip_sym,
                    None,
                    &lang,
                    lang_name,
                    subtree_name,
                    relative_path,
                    None,
                );

                // (A definition of a hook, ex: a test's function its
                // harness calls by its name; see `AnalysisStructured::hooks`.)
                if rel.is_definition {
                    hooks.push(ustr(&parent_symbol_info.norm_sym));
                    let urel_sym = ustr(&rel.symbol);
                    if !scip_symbol_to_structured.contains_key(&urel_sym) {
                        possible_unknown_scip_symbols.insert(urel_sym, parent_symbol_info);
                    }
                    continue;
                }

                // If our symbol is a local (or if we failed to unwrap its kind for any reason),
                // fallback to the kind of the symbol it is related to
                if symbol_info.kind.is_none() {
                    symbol_info.kind = parent_symbol_info.kind;
                }
                match symbol_info.kind {
                    Some("class") => {
                        supers.push(StructuredSuperInfo {
                            sym: ustr(&parent_symbol_info.norm_sym),
                            offset_bytes: Some(0),
                            props: vec![],
                            layout: None,
                        });
                    }
                    Some("method") => {
                        overrides.push(StructuredOverrideInfo {
                            sym: ustr(&parent_symbol_info.norm_sym),
                        });
                    }
                    _ => {}
                }
                // Add this symbol to consideration for needing a fake structured rep generated
                // if we don't already know about it.  (We will also remove things from the map
                // as we add entries to scip_symbol_to_structured.)
                let urel_sym = ustr(&rel.symbol);
                if !scip_symbol_to_structured.contains_key(&urel_sym) {
                    possible_unknown_scip_symbols.insert(urel_sym, parent_symbol_info);
                }
            }

            // Ensure that supers and overrides are sorted to avoid flaky tests
            supers.sort_unstable_by_key(|r| r.sym);
            overrides.sort_unstable_by_key(|r| r.sym);
            hooks.sort_unstable();
            hooks.dedup();

            let (slot_owner, binding_slots) = binding_links(scip_sym_info, lang);

            let js_sym = if lang == ScipLang::Typescript
                && let Some(last_descriptor) = scip_sym.descriptors.last()
                && let Ok(suffix) = last_descriptor.suffix.enum_value()
            {
                use Suffix::*;
                match suffix {
                    Type | Term | Method => Some(format!("#{}", last_descriptor.name).into()),
                    UnspecifiedSuffix | Namespace | Package | TypeParameter | Parameter | Meta
                    | Local | Macro => None,
                }
            } else {
                None
            };

            let structured = AnalysisStructured {
                structured: StructuredTag::Structured,
                pretty: symbol_info.pretty,
                sym: symbol_info.norm_sym,
                js_sym,
                type_pretty,
                kind: ustr(symbol_info.kind.or(fallback_kind).unwrap_or("")),
                subsystem: None,
                parent_sym: symbol_info.parent_sym,
                slot_owner,
                impl_kind: ustr("impl"),
                size_bytes: if size_bytes > 0 {
                    Some(size_bytes)
                } else {
                    None
                },
                alignment_bytes: None,
                own_vf_ptr_bytes: None,
                binding_slots,
                ontology_slots: vec![],
                supers,
                methods: vec![],
                fields: vec![],
                overrides,
                props: vec![],
                labels: BTreeSet::default(),

                subclass_syms: vec![],
                overridden_by_syms: vec![],
                hooks,
                variants: vec![],
                supplement: false,
                docs: vec![],
                extra: Map::default(),

                can_gc: None,
                gc_path: None,
            };
            // for local symbols we use our own symbol because the SCIP symbol is not
            // actually unique; we also need to update our helper mapping.
            if scip_sym_info.symbol.starts_with("local ") {
                scip_symbol_to_structured.insert(symbol_info.norm_sym, structured);
                // I don't think there should potentially be such a key, but there's no harm.
                possible_unknown_scip_symbols.remove(&symbol_info.norm_sym);
                our_symbol_to_scip_sym.insert(symbol_info.norm_sym, symbol_info.norm_sym);
            } else {
                let usym = ustr(&scip_sym_info.symbol);
                scip_symbol_to_structured.insert(usym, structured);
                possible_unknown_scip_symbols.remove(&usym);
                our_symbol_to_scip_sym.insert(symbol_info.norm_sym, usym);
            }

            if symbol_info.contributes_to_parent
                && let Some(psym) = symbol_info.parent_sym
                && let Some(scip_psym) = our_symbol_to_scip_sym.get(&psym)
                && let Some(pstruct) = scip_symbol_to_structured.get_mut(scip_psym)
            {
                match &symbol_info.kind {
                    Some("method") => {
                        pstruct.methods.push(StructuredMethodInfo {
                            pretty: symbol_info.pretty,
                            sym: symbol_info.norm_sym,
                            props: vec![],
                            labels: BTreeSet::default(),
                            // TODO: see about trying to extract args from markdown?
                            args: vec![],
                        });
                    }
                    Some("field") => {
                        pstruct.fields.push(StructuredFieldInfo {
                            line_range: ustr(""),
                            pretty: symbol_info.pretty,
                            sym: symbol_info.norm_sym,
                            type_pretty: type_pretty.unwrap_or_else(|| ustr("")),
                            type_sym: ustr(""),
                            offset_bytes: Some(offset_bytes),
                            bit_positions: None,
                            size_bytes: if size_bytes > 0 {
                                Some(size_bytes)
                            } else {
                                None
                            },
                            labels: BTreeSet::default(),
                            pointer_info: vec![],
                        });
                    }
                    _ => {}
                }
            }
        } else {
            warn!(
                "Unable to parse SCIP symbol: {}\n:{:?}",
                scip_sym_info.symbol,
                scip::symbol::parse_symbol(&scip_sym_info.symbol)
            );
        }
    }

    let analysis_root = match analysis_root {
        Some(analysis_root) => analysis_root.to_owned(),
        None => Path::new(&tree_config.paths.index_path).join(match platform {
            None => "analysis".to_string(),
            Some(platform) => format!("analysis-{}", platform),
        }),
    };

    // The occurrences' symbols as we store them: locals' normalized to
    // include the file path, consistent with how we handled them in the prior
    // pass.  (Not actually an official SCIP symbol, but because the local
    // symbols are not namespaced, we store them using our normalized version.)
    let norm_occurrence_sym = |doc: &Document, occurrence: &Occurrence| -> (bool, Ustr) {
        if occurrence.symbol.starts_with("local ") {
            (
                true,
                symbol_name(
                    lang_name,
                    subtree_name,
                    &format!(
                        "{}/#{}",
                        sanitize_symbol(&doc.relative_path),
                        &occurrence.symbol[6..]
                    ),
                ),
            )
        } else {
            (false, ustr(&occurrence.symbol))
        }
    };

    // ## Fake structured records for the occurrences whose symbols have none,
    // made by the first document with each (in the documents' order, as one
    // pass over them did), so that the documents can then be processed in
    // parallel, only reading the records.  Documents whose sources can't be
    // read are skipped (and make none), as below.
    let sources: Vec<Option<String>> = index
        .documents
        .iter()
        .map(|doc| {
            let source_fname = match inline_files.get(&doc.relative_path) {
                Some(file) => file.to_string_lossy().to_string(),
                None => tree_config
                    .find_source_file(&format!("{}/{}", subtree_root, &doc.relative_path)),
            };
            let readable = File::open(&source_fname)
                .and_then(|f| f.metadata())
                .is_ok_and(|meta| meta.is_file());
            if !readable {
                error!("Unable to open source file {}", source_fname);
            }
            readable.then_some(source_fname)
        })
        .collect();
    for (doc, source) in index.documents.iter().zip(&sources) {
        if source.is_none() {
            continue;
        }
        for occurrence in &doc.occurrences {
            let (_, norm_scip_sym) = norm_occurrence_sym(doc, occurrence);
            if scip_symbol_to_structured.contains_key(&norm_scip_sym) {
                continue;
            }
            let symbol = match scip::symbol::parse_symbol(&occurrence.symbol) {
                Ok(s) => s,
                Err(e) => {
                    error!("{:?}", e);
                    continue;
                }
            };

            let symbol_info = analyse_symbol(
                &symbol,
                None,
                &lang,
                lang_name,
                subtree_name,
                &doc.relative_path,
                None,
            );

            let fake = AnalysisStructured {
                structured: StructuredTag::Structured,
                pretty: symbol_info.pretty,
                sym: symbol_info.norm_sym,
                js_sym: None,
                type_pretty: None,
                kind: ustr(symbol_info.kind.unwrap_or("")),
                subsystem: None,
                parent_sym: symbol_info.parent_sym,
                slot_owner: None,
                // Introducing the concept of "external" here to make it more
                // obvious when we generate a fake structured record and that
                // it is missing much of the expected metadata.
                impl_kind: ustr("external"),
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
                docs: external_docs(&lang, &symbol),
                extra: Map::default(),

                can_gc: None,
                gc_path: None,
            };
            scip_symbol_to_structured.insert(norm_scip_sym, fake);
            possible_unknown_scip_symbols.remove(&norm_scip_sym);
            our_symbol_to_scip_sym.insert(symbol_info.norm_sym, norm_scip_sym);
        }
    }

    // ## The documents' analysis files, in parallel (rayon), each document's
    // own (it was single-threaded: ~1.4 minutes for firefox-disco's
    // TypeScript), which give the symbols whose structured records they
    // emitted, so that what's leftover is emitted at the end.
    //
    // A path's analysis file is its last document's, as it was when each
    // document wrote its path's file over the ones before: a SCIP index can
    // have more than one document of a path (ex: firefox's
    // toolkit/components/extensions/Extension.sys.mjs, in two of
    // scip-typescript's projects), whose files, written at once, tore each
    // other's lines.  (The earlier documents' structured records are then
    // leftovers, unless another document emitted them.)
    let mut last_of_path: std::collections::HashMap<&str, usize> = Default::default();
    for (i, (doc, source)) in index.documents.iter().zip(&sources).enumerate() {
        if source.is_some() {
            last_of_path.insert(&doc.relative_path, i);
        }
    }
    let structured = &scip_symbol_to_structured;
    let analysis_root = &analysis_root;
    let lang = &lang;
    let emitted_by_doc: Vec<Vec<Ustr>> = index
        .documents
        .par_iter()
        .zip(sources.par_iter())
        .enumerate()
        .map(|(i, (doc, source))| {
            let mut emitted = vec![];
            let Some(source_fname) = source else {
                return emitted;
            };
            if last_of_path.get(doc.relative_path.as_str()) != Some(&i) {
                info!(
                    "Skipping '{}', which a later document has too",
                    doc.relative_path
                );
                return emitted;
            }
            write_document_analysis(
                doc,
                source_fname,
                inline_files.contains_key(&doc.relative_path),
                subtree_root,
                analysis_root,
                lang,
                structured,
                &norm_occurrence_sym,
                &mut emitted,
            );
            emitted
        })
        .collect();
    let emitted_scip_structured: UstrSet = emitted_by_doc.into_iter().flatten().collect();

    #[allow(clippy::too_many_arguments)]
    fn write_document_analysis(
        doc: &Document,
        source_fname: &str,
        inline_page: bool,
        subtree_root: &str,
        analysis_root: &Path,
        lang: &ScipLang,
        scip_symbol_to_structured: &UstrMap<AnalysisStructured>,
        norm_occurrence_sym: &(dyn Fn(&Document, &Occurrence) -> (bool, Ustr) + Sync),
        emitted: &mut Vec<Ustr>,
    ) {
        let searchfox_path = Path::new(&doc.relative_path).to_owned();
        let searchfox_path = Path::new(&subtree_root).to_owned().join(&searchfox_path);

        let output_file = analysis_root.join(&searchfox_path);
        if let Err(err) = create_output_dir(&output_file) {
            error!(
                "Couldn't create dir for: {}, {:?}",
                output_file.display(),
                err
            );
            return;
        }
        let mut file = match File::create(&output_file) {
            Ok(f) => BufWriter::new(f),
            Err(err) => {
                error!(
                    "Couldn't open output file: {}, {:?}",
                    output_file.display(),
                    err
                );
                return;
            }
        };

        let source_contents = match std::fs::read(source_fname) {
            Ok(f) => f,
            Err(_) => {
                error!("Unable to open source file {}", source_fname);
                return;
            }
        };

        // (A page's is js-analyze's, as the page's markup's analysis has it
        // too, which they're merged with; see scripts/js-environments-pages.sh.)
        let file_pretty = if inline_page {
            format!("file {}", doc.relative_path)
        } else {
            doc.relative_path.clone()
        };
        let file_sym = format!("FILE_{}", mangle_file(&doc.relative_path));
        let file_target_data = WithLocation {
            data: AnalysisTarget {
                target: TargetTag::Target,
                kind: AnalysisKind::Def,
                pretty: ustr(&file_pretty),
                sym: ustr(&file_sym),
                context: ustr(""),
                contextsym: ustr(""),
                peek_range: LineRange {
                    start_lineno: 0,
                    end_lineno: 0,
                },
                arg_ranges: vec![],
                slot: None,
                ctxtra: vec![],
                also_contextsyms: vec![],
                nameless: false,
            },
            loc: Location {
                lineno: 1,
                col_start: 0,
                col_end: 0,
            },
        };
        write_line(&mut file, &file_target_data);

        // (TypeScript has a grammar for TSX besides its own, and the JVM ones
        // for Java and Kotlin, so the grammar is the document's.)
        let mut parser = tree_sitter::Parser::new();
        let grammar = match lang {
            ScipLang::Python => Grammar::Python,
            ScipLang::Rust => Grammar::Rust,
            ScipLang::Typescript => {
                if doc.relative_path.ends_with(".tsx") || doc.relative_path.ends_with(".jsx") {
                    Grammar::Tsx
                } else {
                    Grammar::Typescript
                }
            }
            ScipLang::Jvm => {
                if doc.relative_path.ends_with(".kt") {
                    Grammar::Kotlin
                } else {
                    Grammar::Java
                }
            }
        };
        let (ts_lang, ts_query) = nesting_query(grammar);
        parser.set_language(ts_lang).expect("Error loading grammar");
        let name_capture_ix = ts_query.capture_index_for_name("name").unwrap();
        let body_capture_ix = ts_query.capture_index_for_name("body").unwrap();

        let parse_tree = match parser.parse(&source_contents[..], None) {
            Some(t) => t,
            _ => {
                warn!("tree-sitter parse failed, skipping file.");
                return;
            }
        };

        let mut query_cursor = tree_sitter::QueryCursor::new();
        let mut query_matches =
            query_cursor.matches(ts_query, parse_tree.root_node(), &source_contents[..]);
        let mut next_parse_match;
        let mut next_parse_loc = Location::default();
        let mut next_parse_nesting = SourceRange::default();

        let mut nesting_stack: Vec<NestedSymbol> = vec![];

        // The document's hooks' definers (see `AnalysisStructured::hooks`):
        // its symbols with is_definition relationships to them, whose names
        // their definitions are at, as their contexts.
        let mut hook_definers: UstrMap<(Ustr, Ustr)> = UstrMap::default();
        for info in &doc.symbols {
            for rel in info.relationships.iter().filter(|rel| rel.is_definition) {
                if let Some(definer) = scip_symbol_to_structured.get(&ustr(&info.symbol)) {
                    hook_definers.insert(ustr(&rel.symbol), (definer.sym, definer.pretty));
                }
            }
        }

        // (Its string literals of URLs, written in order among its
        // occurrences' records, in their contexts; see `url_literals`.)
        let mut urls = match grammar {
            Grammar::Typescript | Grammar::Tsx => {
                url_literals(parse_tree.root_node(), &source_contents[..])
            }
            _ => vec![],
        }
        .into_iter()
        .peekable();

        // Be chatty about the files we're outputting so that it's easier to follow
        // the path of rust analysis generation.
        info!(
            "Processing occurrences for '{}' to '{}'",
            searchfox_path.display(),
            output_file.display()
        );

        for occurrence in &doc.occurrences {
            let (is_local, norm_scip_sym) = norm_occurrence_sym(doc, occurrence);
            // (Every symbol has a structured record now, a fake if it had
            // none, but those whose symbols couldn't be parsed; see above.)
            let Some(sinfo) = scip_symbol_to_structured.get(&norm_scip_sym) else {
                continue;
            };
            let loc = occurrence
                .typed_range
                .as_ref()
                .map(scip_typed_range_to_searchfox_location)
                .unwrap_or_else(|| scip_range_to_searchfox_location(&occurrence.range));
            let kind = scip_roles_to_searchfox_analysis_kind(occurrence.symbol_roles);

            // ## Tree-Sitter Nesting Magic
            //
            // Goals:
            // 1. Provide `nesting_range` information for source records for
            //    relevant namespaces.
            // 2. Contribute context/contextsym information to target records.
            //    These should usually line up with the nesting information we
            //    want from the above.
            //
            // There are broadly 2 implementation approaches:
            // 1. Detailed AST traversal: We walk the AST ourselves and keep our
            //    cursor close to the occurrences.
            // 2. Use tree-sitter's query mechanism to have it give us a
            //    filtered set of the AST nodes that should correspond to the
            //    relevant nesting and namespace nesting levels.
            //
            // We're going with the 2nd approach because anything we do is going
            // to need to involve language-specific configuration data, and it
            // seems very silly to re-invent a worse version of the query
            // mechanism.
            //
            // A very nice thing about the query mechanism is it can tell you
            // which pattern index matched, which means we can define a little
            // data structure that we use to derive the query and also have
            // structured rust data that we can consult without any hacks.
            // (NB: As documented on the SitterNesting type, we probably should
            // be using a different approach based on `.scm` files.)

            // (The URLs before it, in the nested symbols around them.)
            while let Some((url_loc, _)) = urls.peek() {
                if *url_loc >= loc {
                    break;
                }
                let (url_loc, url) = urls.next().unwrap();
                while nesting_stack
                    .last()
                    .is_some_and(|nested| url_loc.lineno > nested.nesting_range.end_lineno)
                {
                    nesting_stack.pop();
                }
                write_url_records(&mut file, url_loc, &url, nesting_stack.last());
            }

            // Pop off any nested symbols which don't include the current line.
            while let Some(nested) = nesting_stack.last() {
                if loc.lineno > nested.nesting_range.end_lineno {
                    nesting_stack.pop();
                } else {
                    break;
                }
            }

            // Check if this symbol starts a nesting range or if we need to skip.
            // We defer pushing any nesting we start to simplify the logic below
            // that's nesting aware; a symbol shouldn't be its own contextsym!

            // Skip any matched symbols that are earlier than our current symbol.
            while next_parse_loc < loc {
                next_parse_match = query_matches.next();
                (next_parse_loc, next_parse_nesting) = if let Some(pm) = &next_parse_match {
                    (
                        node_range_to_searchfox_location(
                            pm.nodes_for_capture_index(name_capture_ix)
                                .next()
                                .unwrap()
                                .range(),
                        ),
                        node_range_to_searchfox_range(
                            pm.nodes_for_capture_index(body_capture_ix)
                                .next()
                                .unwrap()
                                .range(),
                        ),
                    )
                } else {
                    (
                        Location {
                            lineno: u32::MAX,
                            col_start: 0,
                            col_end: 0,
                        },
                        SourceRange {
                            start_lineno: u32::MAX,
                            start_col: 0,
                            end_lineno: u32::MAX,
                            end_col: 0,
                        },
                    )
                }
            }

            // If we match the name, then push this.  (Not a hook's definition,
            // at its defining symbol's name: it's no nesting's symbol, and
            // nothing in its definer's body is its.)
            let starts_nest = if next_parse_loc == loc && sinfo.kind != "hook" {
                // Note that it's possible this current approach could result
                // with us defining the start of 2+ nesting ranges on the same
                // line.  format.rs handles this and we similarly require any
                // other consumers to handle this.
                Some(NestedSymbol {
                    sym: sinfo.sym,
                    pretty: sinfo.pretty,
                    nesting_range: next_parse_nesting.clone(),
                })
            } else {
                None
            };

            let no_crossref = is_local && sinfo.supers.is_empty() && sinfo.overrides.is_empty();

            {
                let mut syntax = vec![kind.to_ustr()];
                if !sinfo.kind.is_empty() {
                    syntax.push(sinfo.kind);
                }
                let source_data = WithLocation {
                    data: AnalysisSource {
                        source: SourceTag::Source,
                        syntax,
                        pretty: ustr(&format!("{} {}", sinfo.kind, sinfo.pretty)),
                        sym: vec![sinfo.sym],
                        no_crossref,
                        nesting_range: if let Some(nest) = &starts_nest {
                            nest.nesting_range.clone()
                        } else {
                            SourceRange::default()
                        },
                        // TODO: Expose type information for fields/etc.
                        type_pretty: sinfo.type_pretty,
                        type_sym: None,
                        arg_ranges: vec![],
                        expansion_info: None,
                        confidence: None,
                    },
                    loc,
                };
                write_line(&mut file, &source_data);
            }

            // If this was the definition point, then write out the structured record.
            if kind == AnalysisKind::Def {
                emitted.push(norm_scip_sym);
                write_line(&mut file, &WithLocation { data: sinfo, loc });
            }

            // TODO: Contextual info.

            if !no_crossref {
                // (A hook's definition is at its definer's name, whose
                // symbol is its context, rather than what's on the stack,
                // which can be the definer already: a calls-from diagram of a
                // test goes down from the hook to it; see `traverse --test`.)
                let (contextsym, context) = if kind == AnalysisKind::Def && sinfo.kind == "hook" {
                    hook_definers
                        .get(&norm_scip_sym)
                        .map(|(sym, pretty)| (*sym, *pretty))
                        .unwrap_or((ustr(""), ustr("")))
                } else if let Some(nested) = nesting_stack.last() {
                    (nested.sym, nested.pretty)
                } else {
                    (ustr(""), ustr(""))
                };

                let target_data = WithLocation {
                    data: AnalysisTarget {
                        target: TargetTag::Target,
                        kind,
                        pretty: sinfo.pretty,
                        sym: sinfo.sym,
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
                    },
                    loc,
                };
                write_line(&mut file, &target_data);
            }

            // Push the nesting now that we've finished processing the symbol
            // and this avoids any consultations of the stack above.
            if let Some(nested) = starts_nest {
                nesting_stack.push(nested);
            }
        }
        for (url_loc, url) in urls {
            while nesting_stack
                .last()
                .is_some_and(|nested| url_loc.lineno > nested.nesting_range.end_lineno)
            {
                nesting_stack.pop();
            }
            write_url_records(&mut file, url_loc, &url, nesting_stack.last());
        }
        std::io::Write::flush(&mut file).unwrap();
    }

    // ## Create fake structured records for any remaining unknown scip symbols
    for (scip_sym, symbol_info) in possible_unknown_scip_symbols {
        let docs = scip::symbol::parse_symbol(&scip_sym)
            .map_or(vec![], |symbol| external_docs(&lang, &symbol));
        let fake = AnalysisStructured {
            structured: StructuredTag::Structured,
            pretty: symbol_info.pretty,
            sym: symbol_info.norm_sym,
            js_sym: None,
            type_pretty: None,
            kind: ustr(symbol_info.kind.unwrap_or("")),
            subsystem: None,
            parent_sym: symbol_info.parent_sym,
            slot_owner: None,
            // (see previous use above for more context)
            impl_kind: ustr("external"),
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
            docs,
            extra: Map::default(),

            can_gc: None,
            gc_path: None,
        };
        scip_symbol_to_structured.insert(symbol_info.norm_sym, fake);
    }

    // ## Emit any external structured records we didn't already emit
    if leftovers {
        // Let's name the analysis file after the SCIP file.
        let output_file = analysis_root.join(scip_file.file_name().unwrap());
        if let Err(err) = create_output_dir(&output_file) {
            error!(
                "Couldn't create dir for: {}, {:?}",
                output_file.display(),
                err
            );
            return;
        }
        let mut file = match File::create(&output_file) {
            Ok(f) => BufWriter::new(f),
            Err(err) => {
                error!(
                    "Couldn't open output file: {}, {:?}",
                    output_file.display(),
                    err
                );
                return;
            }
        };

        for (scip_sym, sinfo) in scip_symbol_to_structured {
            if !emitted_scip_structured.contains(&scip_sym) {
                write_line(
                    &mut file,
                    &WithLocation {
                        data: sinfo,
                        loc: Location {
                            lineno: 0,
                            col_start: 0,
                            col_end: 0,
                        },
                    },
                );
            }
        }
        std::io::Write::flush(&mut file).unwrap();
    }

    assert_eq!(file.pos(), byte_count, "Should've processed the whole file");
}

/// A JS/TS document's string literals (and templates without substitutions)
/// of `chrome://`, `resource://` and `moz-src:///` URLs, with their places
/// (their quotes'), in order: js-analyze's links to the files they load, by
/// `URL_` symbols (which replace-aliases.py turns into the files' `FILE_`
/// symbols, by the tree's URL map) and `moz-src:///`'s paths' `FILE_`s (ex:
/// a dialog's URL, `gSubDialog.open("chrome://browser/content/sanitize_v2.xhtml")`,
/// a use of its document's file, in its function).
fn url_literals(root: tree_sitter::Node, source: &[u8]) -> Vec<(Location, String)> {
    let mut urls = vec![];
    let mut cursor = root.walk();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if matches!(node.kind(), "string" | "template_string") {
            let text = node.utf8_text(source).unwrap_or("");
            let value = text.get(1..text.len().saturating_sub(1)).unwrap_or("");
            let plain = node
                .named_children(&mut cursor)
                .all(|child| matches!(child.kind(), "string_fragment" | "comment"))
                && !value.contains(['\\', '\n']);
            if plain
                && (value.starts_with("chrome://")
                    || value.starts_with("resource://")
                    || value.starts_with("moz-src:///"))
            {
                urls.push((
                    node_range_to_searchfox_location(node.range()),
                    value.to_string(),
                ));
            }
            continue;
        }
        for i in (0..node.child_count()).rev() {
            if let Some(child) = node.child(i as u32) {
                stack.push(child);
            }
        }
    }
    urls.sort_by(|a, b| a.0.cmp(&b.0));
    urls
}

/// A URL literal's source and target records (see `url_literals`), as
/// js-analyze's `maybeLinkifyLiteral`'s, in the innermost nested symbol's
/// context.
fn write_url_records(
    file: &mut BufWriter<File>,
    loc: Location,
    url: &str,
    context: Option<&NestedSymbol>,
) {
    let sym = match url.strip_prefix("moz-src:///") {
        Some(path) => ustr(&format!("FILE_{}", mangle_file(path))),
        None => ustr(&format!("URL_{}", mangle_file(url))),
    };
    write_line(
        file,
        &WithLocation {
            data: AnalysisSource {
                source: SourceTag::Source,
                syntax: vec![ustr("file"), ustr("use")],
                pretty: ustr(&format!("file {}", url)),
                sym: vec![sym],
                no_crossref: false,
                nesting_range: SourceRange::default(),
                type_pretty: None,
                type_sym: None,
                arg_ranges: vec![],
                expansion_info: None,
                confidence: None,
            },
            loc,
        },
    );
    let (contextsym, context) = context.map_or((ustr(""), ustr("")), |c| (c.sym, c.pretty));
    write_line(
        file,
        &WithLocation {
            data: AnalysisTarget {
                target: TargetTag::Target,
                kind: AnalysisKind::Use,
                pretty: ustr(url),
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
            },
            loc,
        },
    );
}

/// Returns the binding slot data for scip_sym_info.
///
/// There is at most one other symbol this symbol is a binding to, but many symbols can bind to it.
///
/// This currently extracts binding information from the symbol's documentation.
fn binding_links(
    symbol: &scip::types::SymbolInformation,
    language: ScipLang,
) -> (
    Option<StructuredBindingSlotInfo>,
    Vec<StructuredBindingSlotInfo>,
) {
    lazy_static! {
        static ref RE_BINDING_TO: Regex = Regex::new(
            r"binding_to\s*\(\s*(?<language>[^,]+)\s*,\s*(?<kind>[^,]+)\s*,\s*(?<symbol>[^,]+)\s*\)"
        )
        .unwrap();
        static ref RE_BOUND_AS: Regex = Regex::new(
            r"bound_as\s*\(\s*(?<language>[^,]+)\s*,\s*(?<kind>[^,]+)\s*,\s*(?<symbol>[^,]+)\s*\)"
        )
        .unwrap();
    }

    let mut slot_owners = symbol
        .documentation
        .iter()
        .flat_map(|doc| RE_BINDING_TO.captures_iter(doc))
        .map(|captures| captures.extract())
        .flat_map(|(_, [target_language, kind, target_symbol])| {
            let self_language = match language {
                ScipLang::Python => return None,
                ScipLang::Rust => BindingSlotLang::Rust,
                ScipLang::Typescript => BindingSlotLang::JS,
                ScipLang::Jvm => BindingSlotLang::Jvm,
            };

            let other_language = target_language.parse().ok()?;
            let kind = kind.parse().ok()?;

            let props = BindingSlotProps {
                slot_kind: kind,
                slot_lang: self_language,
                owner_lang: other_language,
                impl_kind: None,
            };

            let info = StructuredBindingSlotInfo {
                props,
                pretty: None,
                sym: ustr(target_symbol),
            };

            Some(info)
        });
    let slot_owner = slot_owners.next();
    for extra_slot_owner in slot_owners {
        // Technically, nothing prevents having multiple binding_to annotations on the same item
        warn!("Extra slot owner ignored: {:?}", extra_slot_owner);
    }

    let binding_slots = symbol
        .documentation
        .iter()
        .flat_map(|doc| RE_BOUND_AS.captures_iter(doc))
        .map(|captures| captures.extract())
        .flat_map(|(_, [target_language, kind, target_symbol])| {
            let self_language = match language {
                ScipLang::Python => return None,
                ScipLang::Rust => BindingOwnerLang::Rust,
                ScipLang::Typescript => BindingOwnerLang::JS,
                ScipLang::Jvm => BindingOwnerLang::Jvm,
            };

            let other_language = target_language.parse().ok()?;
            let kind = kind.parse().ok()?;

            let props = BindingSlotProps {
                slot_kind: kind,
                slot_lang: other_language,
                owner_lang: self_language,
                impl_kind: None,
            };

            let info = StructuredBindingSlotInfo {
                props,
                pretty: None,
                sym: ustr(target_symbol),
            };

            Some(info)
        })
        .collect();

    (slot_owner, binding_slots)
}

fn main() {
    env_logger::init();

    let cli = ScipIndexerCli::parse();

    let tree_name = &cli.tree_name;
    let cfg = config::load(&cli.config_file, false, Some(tree_name), None, None);
    // (Its sources can be elsewhere; see `files_root`.)
    let mut paths = cfg.trees.get(tree_name).unwrap().paths.clone();
    if let Some(files_root) = cli.files_root {
        paths.files_path = files_root;
    }
    let tree_config = config::TreeConfig { paths, git: None };

    for file in cli.inputs {
        if file.to_str() == Some("null") {
            continue;
        }
        analyze_using_scip(
            &tree_config,
            cli.subtree_name.as_deref(),
            &cli.subtree_root,
            &cli.platform,
            cli.analysis_root.as_deref(),
            !cli.no_leftovers,
            cli.shims.as_deref(),
            cli.inline_pages.as_deref(),
            file,
        );
    }
}
