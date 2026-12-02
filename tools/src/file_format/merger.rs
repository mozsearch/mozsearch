use itertools::Itertools;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;

extern crate regex;
use serde_json::to_value;
use serde_json::{Value, from_value, json, to_string};

use ustr::Ustr;

use super::analysis::AnalysisUnion;
use super::analysis::{
    AnalysisLine, AnalysisSource, AnalysisStructured, ExpansionInfo, Location, WithLocation,
    filter_analysis_value, for_each_analysis_line, group_by_location, parse_analysis_line,
};

#[derive(Debug)]
pub struct HashedStructured {
    pub platforms: Vec<usize>,
    pub loc: Location,
    pub data: AnalysisStructured,
}

/// Given a list of files and a matching parallel list of platform identifiers,
/// merge the records and write them to the provided writer.
///
/// This logic was extracted out from `merge-analyses.rs` for the purpose of
/// being able to test its logic through the introduction of `cmd_merge_analyses`.
///
/// The logic could almost certainly be further unified into the `cmd_pipeline`
/// data model, with callers potentially altered to use searchfox-tool and
/// eliminate the standalone merge-analyses.rs binary.  But there's no urgency.
/// A record of a file, as `merge_files` uses it.
enum Record {
    /// Not a record it uses (or not a record).
    Ignored,
    /// A target record, as it's written out (once, however many files have
    /// it).
    Target(String),
    /// A source record, with the platform it's from left to fill in.
    Source(Location, AnalysisSource<Ustr>),
    /// A structured record, with its JSON's hash.
    Structured(Location, u64, AnalysisStructured),
}

pub fn merge_files<W: std::io::Write>(filenames: &[String], platforms: &[String], writer: W) {
    merge_files_aliased(filenames, platforms, &HashMap::new(), writer)
}

/// The platforms in the order whose symbols `generated_symbol_aliases` keeps:
/// linux64's first, whose are those of a tree indexing only it (ex:
/// firefox-try, whose try pushes' analyses then need no aliasing), then the
/// config's collapse-generated-files.py's order.
pub const PLATFORM_PRIORITY: &[&str] = &[
    "linux64",
    "linux64-opt",
    "macosx64",
    "macosx64-aarch64",
    "macosx64-aarch64-opt",
    "win64",
    "win64-opt",
    "android-armv7",
    "android-aarch64",
    "ios",
];

/// Whether `sym` is one of the clang plugin's symbols named by a hash of its
/// location (see MozsearchIndexer.cpp's `mangleLocation`), whose hash, in a
/// generated file, includes the platform (`MOZSEARCH_PLATFORM`), as generated
/// files can differ between platforms: a macro's (`M_`), a `main` function's
/// (`MF_`), a lambda's (`L_`), a variable's which can't be mangled (`V_`), or
/// an unnamed type's or namespace's (`T_`, `TA_`, `NS_`, then the hash's hex
/// digits, rather than a qualified name).
pub fn is_location_hashed(sym: &str) -> bool {
    let hash = |rest: &str| {
        !rest.is_empty() && rest.len() <= 16 && rest.bytes().all(|b| b.is_ascii_hexdigit())
    };
    ["M_", "MF_", "L_", "V_"]
        .iter()
        .any(|prefix| sym.starts_with(prefix))
        || ["T_", "TA_", "NS_"]
            .iter()
            .any(|prefix| sym.strip_prefix(prefix).is_some_and(hash))
}

/// The aliases of the location-hashed symbols (see `is_location_hashed`)
/// which a generated file's platforms' analyses (`files`, each with its
/// platform), of copies of the file which were all the same (see the
/// config's collapse-generated-files.py), define or declare at the same
/// place with the same name: one symbol per platform, as the plugin's hash
/// included the platform, for one definition.  Each but one, the first in
/// `PLATFORM_PRIORITY`'s order (then the least), is an alias of that one, as
/// (alias, symbol).  Ex: XPIDL's nsINetworkLinkService.h's
/// `NS_DNS_SUFFIX_LIST_UPDATED_TOPIC`, 9 symbols for 9 platforms' builds,
/// each of whose searches found only its platform's uses.
pub fn generated_symbol_aliases(files: &[(String, String)]) -> Vec<(String, String)> {
    // (By (location, name, kind): each platform's rank, and its symbol.)
    let mut groups: BTreeMap<(String, String, String), Vec<(usize, String)>> = BTreeMap::new();
    for (platform, path) in files {
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        let rank = PLATFORM_PRIORITY
            .iter()
            .position(|p| p == platform)
            .unwrap_or(PLATFORM_PRIORITY.len());
        for line in text.lines() {
            if !line.contains("\"target\":1") {
                continue;
            }
            let Ok(record) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let text = |key: &str| record.get(key).and_then(Value::as_str).unwrap_or("");
            let (kind, sym) = (text("kind"), text("sym"));
            if !matches!(kind, "def" | "decl") || !is_location_hashed(sym) {
                continue;
            }
            groups
                .entry((
                    text("loc").to_string(),
                    text("pretty").to_string(),
                    kind.to_string(),
                ))
                .or_default()
                .push((rank, sym.to_string()));
        }
    }
    let mut aliased: HashSet<String> = HashSet::new();
    let mut aliases = vec![];
    for (_, mut syms) in groups {
        syms.sort();
        syms.dedup_by(|a, b| a.1 == b.1);
        let Some((_, canonical)) = syms.first().cloned() else {
            continue;
        };
        for (_, sym) in syms.into_iter().skip(1) {
            if sym != canonical && aliased.insert(sym.clone()) {
                aliases.push((sym, canonical.clone()));
            }
        }
    }
    aliases
}

/// `text` with the symbols `aliases` has replaced, if it has any: a symbol, or
/// a comma-separated list of them (ex: a source record's `sym`, or an
/// expansion's key, a symbol and its dependencies), each once; and in the
/// symbols named by another one, in angle brackets (ex: an unnamed enum's
/// enumerators', `E_<T_d1f3909cdb1d60ba>_LINK_TYPE_WIFI`).
fn aliased(text: &str, aliases: &HashMap<String, String>) -> Option<String> {
    // (Not the text which can't be an aliased symbol, quickly: every alias is
    // a location-hashed symbol, whose prefix ends with its second, third or
    // fourth character (see `is_location_hashed`), or named in brackets.)
    let may_be = |part: &str| part.as_bytes().get(1..4).is_some_and(|b| b.contains(&b'_'));
    if !text.contains('<') && !text.split(',').any(may_be) {
        return None;
    }
    // (A symbol's alias, or the symbol with those it names replaced.)
    let alias = |part: &str| -> Option<String> {
        if let Some(alias) = aliases.get(part) {
            return Some(alias.clone());
        }
        if !part.contains('<') {
            return None;
        }
        let mut out = String::with_capacity(part.len());
        let mut changed = false;
        let mut rest = part;
        while let Some(open) = rest.find('<') {
            out.push_str(&rest[..=open]);
            rest = &rest[open + 1..];
            let close = rest.find(['<', '>']).unwrap_or(rest.len());
            match aliases.get(&rest[..close]) {
                Some(alias) if rest[close..].starts_with('>') => {
                    out.push_str(alias);
                    changed = true;
                }
                _ => out.push_str(&rest[..close]),
            }
            rest = &rest[close..];
        }
        out.push_str(rest);
        changed.then_some(out)
    };
    if !text.contains(',') {
        return alias(text);
    }
    let mapped: Vec<Option<String>> = text.split(',').map(alias).collect();
    if mapped.iter().all(Option::is_none) {
        return None;
    }
    let mut parts: Vec<String> = vec![];
    for (part, mapped) in text.split(',').zip(mapped) {
        let part = mapped.unwrap_or_else(|| part.to_string());
        if !parts.contains(&part) {
            parts.push(part);
        }
    }
    Some(parts.join(","))
}

/// `value`, an analysis record, with the symbols `aliases` has (see
/// `generated_symbol_aliases`) replaced: in its strings, and its objects'
/// keys (ex: its expansions', by symbol), whose values (objects, ex: by
/// platform) are merged if two of its keys become one.
pub fn alias_symbols(value: &mut Value, aliases: &HashMap<String, String>) {
    match value {
        Value::String(text) => {
            if let Some(new) = aliased(text, aliases) {
                *text = new;
            }
        }
        Value::Array(items) => {
            for item in items {
                alias_symbols(item, aliases);
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                alias_symbols(item, aliases);
            }
            if map.keys().any(|key| aliased(key, aliases).is_some()) {
                let old = std::mem::take(map);
                for (key, item) in old {
                    let key = aliased(&key, aliases).unwrap_or(key);
                    match (map.get_mut(&key), item) {
                        (Some(Value::Object(into)), Value::Object(from)) => {
                            for (k, v) in from {
                                into.entry(k).or_insert(v);
                            }
                        }
                        (Some(_), _) => {}
                        (None, item) => {
                            map.insert(key, item);
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

/// `merge_files`, with the symbols `aliases` has (see
/// `generated_symbol_aliases`) replaced in each record as it's read.
pub fn merge_files_aliased<W: std::io::Write>(
    filenames: &[String],
    platforms: &[String],
    aliases: &HashMap<String, String>,
    mut writer: W,
) {
    let mut unique_targets = HashSet::new();
    // Maps from symbol name to a BTreeMap<u64 hash, HashedStructured>
    let mut structured_syms: BTreeMap<Ustr, BTreeMap<u64, HashedStructured>> = BTreeMap::new();
    let mut sources: Vec<WithLocation<AnalysisSource<Ustr>>> = vec![];

    let record_of = |mut obj: Value, loc: &Location| -> Record {
        if !aliases.is_empty() {
            alias_symbols(&mut obj, aliases);
        }
        let Ok(unified) = from_value::<AnalysisUnion<Ustr>>(obj) else {
            return Record::Ignored;
        };
        match unified {
            AnalysisUnion::Source(src) => Record::Source(*loc, src),
            // for target objects, just print them back out (deduplicated)
            AnalysisUnion::Target(tgt) => Record::Target(
                to_string(&WithLocation {
                    data: tgt,
                    loc: *loc,
                })
                .unwrap(),
            ),
            // Structured objects may have different data for different platforms.  We
            // detect this by building a map for each symbol from the hash of the string
            // representation of their JSON encoding to the AnalysisStructured
            // representation.  If, after processing the files we find there was a single
            // hash, then we emit that record as we originally found it.  However, if there
            // were multiple hashes, we pick the last.
            //
            // We used to have AnalysisStructured be hashable, but the `extra` Map was
            // not currently hashable due to https://github.com/serde-rs/json/issues/747
            // and in reality we just want to hash the JSON string, but it's already
            // been parsed into a Value, which is why we're not using the string.
            //
            // (By hash, in order, so that the output doesn't depend on a HashMap's
            // random order when variants tie: ex: a local variable's and a
            // parameter's records with the same location-derived symbol, from one
            // platform.)
            AnalysisUnion::Structured(structured) => {
                let json_str = to_string(&structured).unwrap();
                let mut hasher = DefaultHasher::new();
                json_str.hash(&mut hasher);
                Record::Structured(*loc, hasher.finish(), structured)
            }
        }
    };
    // A record of file `i_file`'s.
    let mut use_record = |record: &Record, i_file: usize| match record {
        Record::Ignored => {}
        Record::Target(target_str) => {
            if !unique_targets.contains(target_str) {
                writeln!(writer, "{}", target_str).unwrap();
                unique_targets.insert(target_str.clone());
            }
        }
        Record::Source(loc, src) => {
            let mut src = src.clone();
            // populate the platform key of expansions and expanded symbols
            use ExpansionInfo::*;
            match src.expansion_info {
                Some(ExpandsTo(ref mut expansions)) => {
                    for expansions in expansions.values_mut() {
                        if let Some(unnamed_expansions) = expansions.remove("") {
                            expansions.insert(platforms[i_file].clone(), unnamed_expansions);
                        }
                    }
                }
                Some(InExpansionAt(ref mut offsets)) => {
                    for offsets in offsets.values_mut() {
                        if let Some(unnamed_offsets) = offsets.remove("") {
                            offsets.insert(platforms[i_file].clone(), unnamed_offsets);
                        }
                    }
                }
                None => {}
            }
            sources.push(WithLocation {
                data: src,
                loc: *loc,
            });
        }
        Record::Structured(loc, hash_key, structured) => {
            let variants = structured_syms.entry(structured.sym).or_default();
            let hs = variants
                .entry(*hash_key)
                .or_insert_with(|| HashedStructured {
                    platforms: vec![],
                    loc: *loc,
                    data: structured.clone(),
                });
            hs.platforms.push(i_file);
        }
    };

    // The files' records, in order (as `read_analyses` reads them), each line
    // parsed once: a file's platforms' analyses mostly have the same lines
    // (firefox's: 18% of the lines without locals' edits are distinct).  (The
    // records locals' edits make are used as they come.)
    let mut records_of_lines: HashMap<String, Record> = HashMap::new();
    for (i_file, filename) in filenames.iter().enumerate() {
        let used_filename =
            if filename.ends_with(".gz") && !std::fs::exists(filename).unwrap_or(false) {
                &filename[..filename.len() - 3]
            } else {
                filename.as_str()
            };
        // (`filter_analysis_value` takes the location out, as `read_analyses`
        // does.)
        let mut record_of_value = |data: Value| -> Record {
            let mut out = vec![];
            filter_analysis_value(
                data,
                i_file,
                &mut |obj, loc, _| Some(record_of(obj, loc)),
                &mut out,
            );
            out.pop().map_or(Record::Ignored, |with_loc| with_loc.data)
        };
        for_each_analysis_line(used_filename, &mut |line| match line {
            AnalysisLine::Unedited { lineno, line } => {
                // (A target record is written out the first time: then it's
                // as good as ignored.)
                if let Some(record) = records_of_lines.get_mut(line) {
                    use_record(record, i_file);
                    if let Record::Target(_) = record {
                        *record = Record::Ignored;
                    }
                    return;
                }
                let mut record = parse_analysis_line(used_filename, lineno, line)
                    .map_or(Record::Ignored, &mut record_of_value);
                use_record(&record, i_file);
                if let Record::Target(_) = record {
                    record = Record::Ignored;
                }
                records_of_lines.insert(line.to_string(), record);
            }
            AnalysisLine::Edited(data) => use_record(&record_of_value(data), i_file),
        });
    }
    drop(records_of_lines);
    let src_data = group_by_location(sources);

    // For each bucket of source data at a given location, sort the source data by
    // the `pretty` field. This allows us to walk through the bucket and operate
    // with the assumption that entries with the same (location, pretty) tuple are
    // adjacent. If we do run into such entries we merge them to union the tokens
    // in the `syntax` and `sym` fields.  (All at once, in their order: see
    // `AnalysisSource::merge_all`.)
    //
    // But records of what's in a macro's expansion (`InExpansionAt`, whose
    // location is the macro's use) are merged only with those of the same
    // symbols: a record's symbols are those at each of its offsets in the
    // expansion, so merging records of different symbols gave each offset all
    // of their symbols.  (Ex: js/src/jit/LIR.cpp's `LIR_OPCODE_LIST` use,
    // whose expansion has a `std::is_polymorphic_v<L...>` for each of ~1,000
    // LIR instructions, each a record of its own instantiation's symbol on
    // each platform: merged, every one of them in the expansion had all 2,495
    // symbols, and the page was 1.6 GB.)
    for mut loc_data in src_data {
        loc_data.data.sort_by(|s1, s2| s1.pretty.cmp(&s2.pretty));
        let mut entries = std::mem::take(&mut loc_data.data).into_iter().peekable();
        while let Some(first) = entries.next() {
            let mut same_pretty: Vec<AnalysisSource> = vec![first];
            while let Some(entry) = entries.next_if(|e| e.pretty == same_pretty[0].pretty) {
                same_pretty.push(entry);
            }
            // (Groups to merge, in their first records' order: the records not
            // in an expansion, and those in one by their symbols.)
            let mut groups: Vec<Vec<AnalysisSource>> = vec![];
            let mut group_of_syms: HashMap<Option<Vec<Ustr>>, usize> = HashMap::new();
            for entry in same_pretty {
                let key = matches!(entry.expansion_info, Some(ExpansionInfo::InExpansionAt(_)))
                    .then(|| entry.sym.clone());
                match group_of_syms.get(&key) {
                    Some(&i) => groups[i].push(entry),
                    None => {
                        group_of_syms.insert(key, groups.len());
                        groups.push(vec![entry]);
                    }
                }
            }
            for group in groups {
                let mut group = group.into_iter();
                let mut first = group.next().unwrap();
                let rest: Vec<AnalysisSource> = group.collect();
                if !rest.is_empty() {
                    first.merge_all(rest);
                }
                loc_data.data.push(first);
            }
        }
        // We can't convert WithLocation<Vec<T>> directly to JSON; we need to
        // spread the loc to each individual piece of data.
        let loc = loc_data.loc;
        for datum in loc_data.data {
            writeln!(
                writer,
                "{}",
                to_string(&WithLocation { loc, data: datum }).unwrap()
            )
            .unwrap();
        }
    }

    for (_id, mut hmap) in structured_syms {
        if hmap.len() == 1 {
            // There was only one variant of the structured info, so we can just use it as-is.
            let (_hash, hs) = hmap.pop_first().unwrap();
            writeln!(
                writer,
                "{}",
                to_string(&WithLocation {
                    loc: hs.loc,
                    data: hs.data
                })
                .unwrap()
            )
            .unwrap();
        } else {
            // There are multiple variants, so we want to:
            // 1. Pick one of the variants as the canonical variant.  For now our heuristic is to
            //    pick the highest platform index.  This is because the platform list is currently
            //    accomplished via wildcard that puts "android-armv7" first and that's a 32-bit
            //    platform, and we'd rather our defaults be 64-bit.
            // 2. Using the `extras` field, populate a `platforms` value in
            //    the canonical variant as well a `variants` field.  This should
            //    allow round-tripping while also avoiding us actually doing
            //    anything with this surplus-ish info which we expect to only be
            //    consumed by front-end JS UI at this time for the purposes of
            //    showing differing memory layouts across platforms.
            //
            // Prior to the conversion to serde_json, the `extras` field was a
            // JSON-string `payload` field and we just did a lot of sketchy
            // gluing together of raw JSON string fragments.

            // Do a pass to pick the best hash.
            let mut best_hash = 0;
            let mut best_plat = 0;
            for (hash, hs) in hmap.iter() {
                let local_plat = hs.platforms.iter().max().unwrap();
                if local_plat >= &best_plat {
                    best_plat = *local_plat;
                    best_hash = *hash;
                }
            }

            let mut hs = hmap.remove(&best_hash).unwrap();
            hs.data.extra.insert(
                "platforms".to_string(),
                json!(
                    hs.platforms
                        .iter()
                        .map(|x| platforms[*x].clone())
                        .collect::<Vec<String>>()
                ),
            );
            let mut values: Vec<HashedStructured> = hmap.into_values().collect();
            values.sort_by(|a, b| {
                let pa = a.platforms.iter().map(|x| platforms[*x].clone()).join(",");
                let pb = b.platforms.iter().map(|x| platforms[*x].clone()).join(",");
                pa.cmp(&pb)
            });
            hs.data.extra.insert(
                "variants".to_string(),
                values
                    .into_iter()
                    .map(|mut variant| {
                        variant.data.extra.insert(
                            "platforms".to_string(),
                            json!(
                                variant
                                    .platforms
                                    .iter()
                                    .map(|x| platforms[*x].clone())
                                    .collect::<Vec<String>>()
                            ),
                        );
                        to_value(&variant.data).unwrap()
                    })
                    .collect(),
            );

            writeln!(
                writer,
                "{}",
                to_string(&WithLocation {
                    loc: hs.loc,
                    data: hs.data
                })
                .unwrap()
            )
            .unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The source records of `merge_files`'s output at a location with a
    /// `pretty`, as (symbols, expansion offsets by platform).
    fn sources(out: &str, loc: &str, pretty: &str) -> Vec<(String, Value)> {
        out.lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|v| v["loc"] == loc && v["pretty"] == pretty && v.get("source").is_some())
            .map(|v| {
                let offsets = v["inExpansionAt"]
                    .as_object()
                    .and_then(|keys| keys.values().next().cloned())
                    .unwrap_or(Value::Null);
                (v["sym"].as_str().unwrap().to_string(), offsets)
            })
            .collect()
    }

    #[test]
    fn test_merge_expansion_records_by_symbols() {
        let dir = std::env::temp_dir().join(format!("merger-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // (A macro use whose expansion has `f` twice, a different
        // instantiation each time, on platform "a", and once on "b"; and a
        // variable used outside the expansion on both.)
        let a = dir.join("a");
        std::fs::write(
            &a,
            [
                r#"{"loc":"00010:0-5","source":1,"syntax":"macro,use","pretty":"macro M","sym":"M_1","expandsTo":{"M_1":{"":"f(1); f(2);"}}}"#,
                r#"{"loc":"00010:0-5","source":1,"syntax":"use,function","pretty":"function f","sym":"F_1","inExpansionAt":{"M_1":{"":[0]}}}"#,
                r#"{"loc":"00010:0-5","source":1,"syntax":"use,function","pretty":"function f","sym":"F_2","inExpansionAt":{"M_1":{"":[6]}}}"#,
                r#"{"loc":"00012:0-3","source":1,"syntax":"use,variable","pretty":"variable v","sym":"V_a"}"#,
            ]
            .join("\n"),
        )
        .unwrap();
        let b = dir.join("b");
        std::fs::write(
            &b,
            [
                r#"{"loc":"00010:0-5","source":1,"syntax":"macro,use","pretty":"macro M","sym":"M_1","expandsTo":{"M_1":{"":"f(1);"}}}"#,
                r#"{"loc":"00010:0-5","source":1,"syntax":"use,function","pretty":"function f","sym":"F_1","inExpansionAt":{"M_1":{"":[0]}}}"#,
                r#"{"loc":"00012:0-3","source":1,"syntax":"use,variable","pretty":"variable v","sym":"V_b"}"#,
            ]
            .join("\n"),
        )
        .unwrap();
        let mut out = vec![];
        merge_files(
            &[
                a.to_str().unwrap().to_string(),
                b.to_str().unwrap().to_string(),
            ],
            &["pa".to_string(), "pb".to_string()],
            &mut out,
        );
        std::fs::remove_dir_all(&dir).unwrap();
        let out = String::from_utf8(out).unwrap();

        // (Each instantiation's record keeps its own offsets, the same
        // symbol's merged across the platforms.)
        let mut fs = sources(&out, "00010:0-5", "function f");
        fs.sort_by(|x, y| x.0.cmp(&y.0));
        assert_eq!(
            fs,
            vec![
                ("F_1".to_string(), json!({"pa": [0], "pb": [0]})),
                ("F_2".to_string(), json!({"pa": [6]})),
            ]
        );
        // (Records outside expansions merge as before.)
        let vs = sources(&out, "00012:0-3", "variable v");
        assert_eq!(vs.len(), 1);
        let mut syms: Vec<&str> = vs[0].0.split(',').collect();
        syms.sort();
        assert_eq!(syms, vec!["V_a", "V_b"]);
    }

    /// The location-hashed symbols a generated file's platforms' analyses
    /// define at the same places with the same names are aliases of the
    /// first platform's (linux64's), which merging puts in their place, in
    /// all of a record's symbols: its own, its expansions' keys (whose
    /// platforms' expansions are then one symbol's), and its target records,
    /// which are then one.  (As XPIDL's nsINetworkLinkService.h's
    /// `NS_DNS_SUFFIX_LIST_UPDATED_TOPIC`, a symbol per platform.)
    #[test]
    fn test_generated_symbol_aliases() {
        assert!(is_location_hashed("M_40510a1effc93b6"));
        assert!(is_location_hashed("V_1a2b_3c4d"));
        assert!(is_location_hashed("T_0123456789abcdef"));
        assert!(!is_location_hashed("T_nsISupports"));
        assert!(!is_location_hashed("_ZN7mozilla3net10TRRService4InitEb"));

        let dir = std::env::temp_dir().join(format!("merger-aliases-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let header = |name: &str, macro_sym: &str, fn_sym: &str| {
            let path = dir.join(name);
            std::fs::write(
                &path,
                [
                    format!(r#"{{"loc":"00217:8-40","target":1,"kind":"def","pretty":"NS_TOPIC","sym":"{}"}}"#, macro_sym),
                    format!(r#"{{"loc":"00030:9-12","target":1,"kind":"decl","pretty":"F","sym":"{}"}}"#, fn_sym),
                ]
                .join("\n"),
            )
            .unwrap();
            path.to_str().unwrap().to_string()
        };
        // (In the indexers' glob's order, which isn't the priority's; and a
        // function whose mangled names differ, which aren't location hashes.)
        let files = vec![
            (
                "android-aarch64".to_string(),
                header("h-android", "M_0a", "_Zfm"),
            ),
            ("linux64".to_string(), header("h-linux", "M_1b", "_Zfm")),
            ("win64".to_string(), header("h-win", "M_2c", "_Zfy")),
        ];
        let aliases = generated_symbol_aliases(&files);
        assert_eq!(
            aliases,
            vec![
                ("M_2c".to_string(), "M_1b".to_string()),
                ("M_0a".to_string(), "M_1b".to_string()),
            ]
        );
        let aliases: HashMap<String, String> = aliases.into_iter().collect();

        // (A use of the macro, on each platform.)
        let use_of = |name: &str, sym: &str| {
            let path = dir.join(name);
            std::fs::write(
                &path,
                [
                    format!(r#"{{"loc":"00144:20-52","source":1,"syntax":"macro,use","pretty":"macro NS_TOPIC","sym":"{0}","expandsTo":{{"{0}":{{"":"\"topic\""}}}}}}"#, sym),
                    format!(r#"{{"loc":"00144:20-52","target":1,"kind":"use","pretty":"NS_TOPIC","sym":"{}","context":"f","contextsym":"_Zf"}}"#, sym),
                ]
                .join("\n"),
            )
            .unwrap();
            path.to_str().unwrap().to_string()
        };
        let mut out = vec![];
        merge_files_aliased(
            &[
                use_of("u-android", "M_0a"),
                use_of("u-linux", "M_1b"),
                use_of("u-win", "M_2c"),
            ],
            &[
                "android-aarch64".to_string(),
                "linux64".to_string(),
                "win64".to_string(),
            ],
            &aliases,
            &mut out,
        );
        std::fs::remove_dir_all(&dir).unwrap();
        let out: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let sources: Vec<&Value> = out.iter().filter(|v| v.get("source").is_some()).collect();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0]["sym"], "M_1b");
        assert_eq!(
            sources[0]["expandsTo"],
            json!({"M_1b": {"android-aarch64": "\"topic\"", "linux64": "\"topic\"", "win64": "\"topic\""}})
        );
        let targets: Vec<&Value> = out.iter().filter(|v| v.get("target").is_some()).collect();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0]["sym"], "M_1b");

        // (And the symbols naming them, ex: an unnamed enum's enumerators',
        // but not others which only look alike.)
        let aliases: HashMap<String, String> = [("T_2c".to_string(), "T_1b".to_string())]
            .into_iter()
            .collect();
        assert_eq!(
            aliased("E_<T_2c>_LINK_UP", &aliases).as_deref(),
            Some("E_<T_1b>_LINK_UP")
        );
        assert_eq!(
            aliased("E_<T_2c>_A,E_<T_1b>_A,M_x", &aliases).as_deref(),
            Some("E_<T_1b>_A,M_x")
        );
        assert_eq!(aliased("E_<T_2cd>_A", &aliases), None);
        assert_eq!(aliased("a < T_2c", &aliases), None);
    }
}
