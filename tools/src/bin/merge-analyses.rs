//! This tool merges the analysis data in the files provided as arguments,
//! and prints the merged analysis data to stdout. The "target" data lines
//! from the input files are emitted to the output, but normalized and
//! deduplicated. The "source" data lines are merged such that the `syntax`
//! and `sym` properties are unioned across all input lines that have a
//! matching (loc, pretty) tuple.
//! This ensures that for a given identifier, only a single context menu
//! item will be displayed for a given "pretty" representation, and that
//! context menu will link to all the symbols from all the input files that
//! match that.
//!
//! With `--batch <out-dir>`, it instead merges, for each tree-relative path
//! read from stdin (one per line), that path's analysis in each of the
//! current directory's `analysis-<platform>` directories, into
//! `<out-dir>/<path>`: what process-gecko-analysis.sh did with a
//! merge-analyses process per file (~250k for firefox), which spent most of
//! its time starting them.  (Callers give each process a chunk of the paths,
//! ex: `parallel --pipe -N 500`, as the analyses' interned strings are never
//! freed.)
//!
//! With `--aliases <file>` first, each record's symbols which the file (a
//! line per symbol: the symbol, a tab, and the symbol it's an alias of) has
//! are replaced, and with `--generated-aliases <out-file>`, it instead
//! writes such a file, of the location-hashed symbols the analyses of the
//! generated files whose paths are read from stdin (ex:
//! `__GENERATED__/dist/include/nsINetworkLinkService.h`) in each of the
//! current directory's `analysis-<platform>` directories define at the same
//! places with the same names, one symbol per platform (see the tools'
//! `merger::generated_symbol_aliases`; the config's
//! collapse-generated-files.py gives it the files which were the same on
//! every platform, before merging them).
//!
//! Note that as this code uses the analysis.rs code for parsing and printing,
//! the emitted output should always be in a consistent/normalized format.

use std::env;
use std::fs::File;
use std::io::{BufRead, BufWriter, Write, stdin, stdout};
use std::path::Path;

extern crate regex;
use regex::Regex;

extern crate env_logger;

extern crate tools;
use tools::file_format::merger::{generated_symbol_aliases, merge_files_aliased};

use rayon::prelude::*;
use std::collections::HashMap;

/// The analysis directories (`analysis-<platform>`) in the current
/// directory, in the order the indexers' shell's glob had them (see `batch`).
fn analysis_dirs() -> std::io::Result<Vec<String>> {
    let mut dirs: Vec<String> = std::fs::read_dir(".")?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with("analysis-"))
        .collect();
    dirs.sort_by_key(|name| format!("{}/", name));
    Ok(dirs)
}

/// The aliases a file (written by `--generated-aliases`) has.
fn read_aliases(path: &str) -> std::io::Result<HashMap<String, String>> {
    Ok(std::fs::read_to_string(path)?
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(alias, sym)| (alias.to_string(), sym.to_string()))
        .collect())
}

/// Write to `out` the aliases of the location-hashed symbols the analyses of
/// the generated files whose paths are read from stdin define, in each of the
/// current directory's `analysis-*` directories, at the same places (see
/// `generated_symbol_aliases`).
fn generated_aliases(out: &str, re_platform: &Regex) -> std::io::Result<()> {
    let dirs = analysis_dirs()?;
    let paths: Vec<String> = stdin()
        .lock()
        .lines()
        .map_while(Result::ok)
        .map(|line| line.trim_end_matches('\r').to_string())
        .filter(|path| !path.is_empty())
        .collect();
    let aliases: Vec<(String, String)> = paths
        .par_iter()
        .flat_map(|path| {
            let files: Vec<(String, String)> = dirs
                .iter()
                .map(|dir| format!("{}/{}", dir, path))
                .filter(|file| Path::new(file).is_file())
                .enumerate()
                .map(|(i, file)| (platform_of(re_platform, i, &file), file))
                .collect();
            generated_symbol_aliases(&files)
        })
        .collect();
    let mut writer = BufWriter::new(File::create(out)?);
    for (alias, sym) in &aliases {
        writeln!(writer, "{}\t{}", alias, sym)?;
    }
    writer.flush()?;
    eprintln!(
        "merge-analyses --generated-aliases: {} aliases in {} generated files",
        aliases.len(),
        paths.len()
    );
    Ok(())
}

/// The platform of an analysis file's path (`analysis-<platform>/...`), else
/// a name of its position.
fn platform_of(re_platform: &Regex, i: usize, fname: &str) -> String {
    re_platform
        .captures(fname)
        .and_then(|c| c.get(1))
        .map_or(format!("platform-{}", i), |m| m.as_str().to_string())
}

/// Merge each path read from stdin's analyses in the current directory's
/// `analysis-*` directories into `out_dir`, in the order the indexers'
/// shell's `analysis-*/<path>` glob had them: its collation (C.UTF-8's)
/// compares the whole paths, so `analysis-linux64-opt/...` came before
/// `analysis-linux64/...` ('-' sorts before '/'), as production's merged
/// analyses still show for generated files (ex: `FILE_linux64-opt@...`'s
/// records before `FILE_linux64@...`'s).
fn batch(
    out_dir: &str,
    re_platform: &Regex,
    aliases: &HashMap<String, String>,
) -> std::io::Result<()> {
    let dirs = analysis_dirs()?;
    for line in stdin().lock().lines() {
        let line = line?;
        let path = line.trim_end_matches('\r');
        if path.is_empty() {
            continue;
        }
        let files: Vec<String> = dirs
            .iter()
            .map(|dir| format!("{}/{}", dir, path))
            .filter(|file| Path::new(file).is_file())
            .collect();
        if files.is_empty() {
            continue;
        }
        let platforms: Vec<String> = files
            .iter()
            .enumerate()
            .map(|(i, file)| platform_of(re_platform, i, file))
            .collect();
        let out_path = Path::new(out_dir).join(path);
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut writer = BufWriter::new(File::create(&out_path)?);
        merge_files_aliased(&files, &platforms, aliases, &mut writer);
        writer.flush()?;
    }
    Ok(())
}

fn main() {
    env_logger::init();

    let mut args: Vec<_> = env::args().skip(1).collect();

    // (The aliases to replace, if any.)
    let mut aliases = HashMap::new();
    if args.len() >= 2 && args[0] == "--aliases" {
        match read_aliases(&args[1]) {
            Ok(read) => aliases = read,
            Err(e) => {
                eprintln!("merge-analyses: reading {}: {}", args[1], e);
                std::process::exit(1);
            }
        }
        args.drain(..2);
    }

    if args.is_empty()
        || ((args[0] == "--batch" || args[0] == "--generated-aliases") && args.len() != 2)
    {
        eprintln!("Usage: merge-analyses [--aliases <file>] <filename> [<filename> [...]]");
        eprintln!("  This tool will merge the analysis data from the given files");
        eprintln!("  and print it to stdout; each line will be in a normalized format.");
        eprintln!("   or: merge-analyses [--aliases <file>] --batch <out-dir> < <paths>");
        eprintln!("  merges each path's analysis-*/<path> files into <out-dir>/<path>.");
        eprintln!("   or: merge-analyses --generated-aliases <out-file> < <paths>");
        eprintln!("  writes the aliases of the symbols the generated files' analyses define.");
        std::process::exit(1);
    }

    // The paths are relative, so don't look for a leading slash, but instead anchor at the front.
    let re_platform = Regex::new(r"^analysis-([^/]+)/").unwrap();

    if args[0] == "--generated-aliases" {
        if let Err(e) = generated_aliases(&args[1], &re_platform) {
            eprintln!("merge-analyses --generated-aliases: {}", e);
            std::process::exit(1);
        }
        return;
    }

    if args[0] == "--batch" {
        if let Err(e) = batch(&args[1], &re_platform, &aliases) {
            eprintln!("merge-analyses --batch: {}", e);
            std::process::exit(1);
        }
        return;
    }

    // Build a list of platforms that parallels the list of files in `args`.
    let platforms: Vec<String> = args
        .iter()
        .enumerate()
        .map(|(i, fname)| platform_of(&re_platform, i, fname))
        .collect();

    merge_files_aliased(&args, &platforms, &aliases, &mut stdout());
}
