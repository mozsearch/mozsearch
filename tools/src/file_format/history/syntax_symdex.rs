//! This file defines the ND-JSON records we write into files under
//! `history/syntax/symdex`.
//!
//! Symdex files are organized on a per-language basis and serve as very simple
//! cross-references from a pretty symbol identifier to the source files that
//! contain the declarations and definitions for that symbol and, if the symbol
//! is class-like, its members, fields, and any nested classes.  We currently
//! aren't planning to have entries for namespaces, but that's a weakly held
//! decision.
//!
//! Because the files represent an aggregation of information derived from
//! potentially multiple source files and our processing model only re-processes
//! files that are changed, our general approach for updating these files is:
//! - For every updated `history/syntax/files-struct` file that is updated
//!   because of its source file, we create a `SymdexRecord` from each of its
//!   `FileStructureRow` records and bin them based on their "pretty" and their
//!   parent's "pretty" if appropriate for the parent type.
//! - Once we've processed all the files, we process the resulting map structure
//!   on a per-symdex-file basis based on the "pretty" values:
//!   - We load the existing symdex file.
//!   - We filter out all `SymdexRecord` records for any files we have new
//!     records for.  (This saves us from having to compute any deltas.)
//!   - We append all the new records.
//!   - We sort the symdex records by their "pretty".
//!   - We write out the updated symdex file (including the leading header).

use git2::Oid;
use serde::{Deserialize, Serialize};

use super::syntax_files_struct::FileStructureRow;
use crate::tree_sitter_support::boilerplate::escape_controls;

// First record in a symdex file; it wants to be completely independent of the
// rest of the contents of the file and so there's not much to put in here other
// than if we eventually want to handle overload / "stop symbol" semantics for
// some reason.
#[derive(Debug, Serialize, Deserialize)]
pub struct SymdexHeader {}

/// The contents of a FileStructuredRow with a path added.
#[derive(Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct SymdexRecord {
    #[serde(flatten)]
    pub file_row: FileStructureRow,

    pub path: String,
}

/// The directories grouping a pretty identifier's symdex files: three levels
/// named by pairs of its first six characters (lowercased, and padded with "_"),
/// like `timeline_tokens::token_timeline_path`, so that a namespace's directory
/// doesn't get an entry for every top-level symbol, which git fast-import
/// handles slowly.
pub fn symdex_prefix_dir(pretty: &str) -> String {
    let mut prefix: Vec<char> = pretty
        .chars()
        .flat_map(char::to_lowercase)
        .take(6)
        .map(|c| {
            if c.is_alphanumeric() || c == '_' || c == '$' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    while prefix.len() < 6 {
        prefix.push('_');
    }
    prefix
        .chunks(2)
        .map(|pair| pair.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join("/")
}

/// The most bytes a path component of a symdex file can have (before its last
/// one gets ".ndjson"); see `symdex_path_for_pretty`.
pub const MAX_SYMDEX_SEGMENT_BYTES: usize = 128;

/// Convert a pretty identifier into a relative path by turning each "::"
/// delimited segment into a path component.  Segments are escaped so they
/// can't introduce additional path components or be "." or "..", which is
/// possible for things like INI section names.  Segments longer than
/// `MAX_SYMDEX_SEGMENT_BYTES` are shortened to a prefix and a hash of the whole
/// segment (the records have the whole pretty identifier): file systems limit
/// names to 255 bytes, and firefox has many longer ones (ex: the section names
/// of web-platform-tests metadata for WebGPU's conformance tests, which are
/// test URLs with long queries).
pub fn symdex_path_for_pretty(pretty: &str) -> String {
    pretty
        .split("::")
        .map(|segment| {
            // (Control characters too, which paths can't have, ex: NUL;
            // tokenizers escape them in symbols' names anyway.)
            let escaped = segment.replace('%', "%25").replace('/', "%2F");
            let escaped = escape_controls(&escaped).into_owned();
            let escaped = match escaped.as_str() {
                "" | "." | ".." => escaped.replace('.', "%2E") + "%",
                _ => escaped,
            };
            if escaped.len() <= MAX_SYMDEX_SEGMENT_BYTES {
                return escaped;
            }
            let hash = Oid::hash_object(git2::ObjectType::Blob, segment.as_bytes())
                .unwrap()
                .to_string();
            let mut end = MAX_SYMDEX_SEGMENT_BYTES - 17;
            while !escaped.is_char_boundary(end) {
                end -= 1;
            }
            format!("{}~{}", &escaped[..end], &hash[..16])
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// The path of a symbol's symdex file in a syntax tree (see the module's
/// docs): `symdex/LANG/PREFIX/PATH.ndjson`, its language's (its files'
/// `FileStructureHeader::effective_namespace`), by its pretty identifier.
pub fn symdex_file_path(lang: &str, pretty: &str) -> String {
    format!(
        "symdex/{}/{}/{}.ndjson",
        lang,
        symdex_prefix_dir(pretty),
        symdex_path_for_pretty(pretty)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_symdex_prefix_dir() {
        assert_eq!(symdex_prefix_dir("mozilla::dom::Foo"), "mo/zi/ll");
        assert_eq!(symdex_prefix_dir("test_foo"), "te/st/_f");
        assert_eq!(symdex_prefix_dir("Ab"), "ab/__/__");
        assert_eq!(symdex_prefix_dir("../x.y"), "__/_x/_y");
    }
    #[test]
    fn test_symdex_path_for_pretty() {
        // (Control characters, which paths can't have.)
        assert_eq!(symdex_path_for_pretty("#i\u{0}5"), "#i%005");
        assert_eq!(
            symdex_path_for_pretty("mozilla::dom::Foo"),
            "mozilla/dom/Foo"
        );
        assert_eq!(
            symdex_path_for_pretty("../x/test.html::a%20b"),
            "..%2Fx%2Ftest.html/a%2520b"
        );
        assert_eq!(symdex_path_for_pretty("a::..::b"), "a/%2E%2E%/b");
        assert_eq!(symdex_path_for_pretty("a::::b"), "a/%/b");
        // Long segments are shortened, differently for different segments.
        let long = format!("x.html?q={}", "é".repeat(100));
        let other = format!("{}é", long);
        let path = symdex_path_for_pretty(&format!("{}::b", long));
        let (first, rest) = path.split_once('/').unwrap();
        assert_eq!(rest, "b");
        assert!(first.len() <= MAX_SYMDEX_SEGMENT_BYTES && first.starts_with("x.html?q=é"));
        assert_ne!(first, symdex_path_for_pretty(&other));
        assert_eq!(path, symdex_path_for_pretty(&format!("{}::b", long)));
    }

    #[test]
    fn test_symdex_file_path() {
        assert_eq!(
            symdex_file_path("cpp", "mozilla::dom::Foo"),
            "symdex/cpp/mo/zi/ll/mozilla/dom/Foo.ndjson"
        );
    }
}
