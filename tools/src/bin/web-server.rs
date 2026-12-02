extern crate env_logger;
extern crate hyper;
extern crate tools;

use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fs::{File, OpenOptions};
use std::io::BufReader;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use hyper::http;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, StatusCode, header};

use hyper_util::rt::TokioIo;
use tokio::sync::Semaphore;
use tools::abstract_server::{
    AbstractServer, make_local_server, make_remote_servers, remote_trees_config, sym_info,
};
use tools::admission;
use tools::commit_index::CommitIndex;
use tools::data_api;
use tools::diagnostics::diagnostics_from_config;
use tools::file_format::config;
use tools::file_format::jumpref::PrefetchedJumprefs;
use tools::file_format::per_file_info::path_facet_map;
use tools::format;
use tools::git_ops;
use ustr::UstrMap;

use tools::sidecars;
use tools::url_encode_path::url_decode_path;

struct WebRequest<'a> {
    path: &'a str,
    /// The query string (ex: a history page's `scope=...`), or "".
    query: &'a str,
    /// Whether it's a POST (only `/{tree}/try/{kind}/{id}`'s,
    /// `/{tree}/spec-prs/...`'s, `/{tree}/crash-sets/new`'s and
    /// `/{tree}/try-imports/restore`'s are allowed).
    post: bool,
    /// A POST's body, for those which read theirs (`/{tree}/crash-sets/new`'s
    /// form, whose API token mustn't be in a URL, and
    /// `/{tree}/try-imports/restore`'s inventory), or "".
    body: &'a str,
    /// Who it's from (see `admission::client_key`), if it's from outside.
    client: Option<String>,
    /// The site's origin, as the browser has it (ex: "https://searchfox.org"),
    /// for what needs absolute URLs (an OpenSearch description); see
    /// `request_origin`.
    origin: String,
}

struct WebResponse {
    status: StatusCode,
    content_type: String,
    redirect_location: Option<String>,
    output: String,
    /// Whether it mustn't be cached (ex: the status of a try import).
    no_store: bool,
    /// Whether other sites' pages may read it (ex: a try push's canvas's
    /// model, for a service keeping notes on it).
    shared: bool,
}

impl Default for WebResponse {
    fn default() -> WebResponse {
        WebResponse {
            status: StatusCode::OK,
            content_type: "text/plain".to_owned(),
            redirect_location: None,
            output: String::new(),
            no_store: false,
            shared: false,
        }
    }
}

impl WebResponse {
    fn html(body: String) -> WebResponse {
        WebResponse {
            content_type: "text/html".to_owned(),
            output: body,
            ..WebResponse::default()
        }
    }

    fn json(body: String) -> WebResponse {
        WebResponse {
            content_type: "application/json".to_owned(),
            output: body,
            ..WebResponse::default()
        }
    }

    fn internal_error(body: String) -> WebResponse {
        WebResponse {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            output: body,
            ..WebResponse::default()
        }
    }

    fn not_found() -> WebResponse {
        WebResponse {
            status: StatusCode::NOT_FOUND,
            output: "Not found".to_owned(),
            ..WebResponse::default()
        }
    }

    fn redirect(url: String) -> WebResponse {
        WebResponse {
            status: StatusCode::MOVED_PERMANENTLY,
            redirect_location: Some(url),
            ..WebResponse::default()
        }
    }

    /// Where to go for now (ex: by a DWIM rule, which may change).
    fn found(url: String) -> WebResponse {
        WebResponse {
            status: StatusCode::FOUND,
            redirect_location: Some(url),
            ..WebResponse::default()
        }
    }

    /// Where to go after a POST.
    fn see_other(url: String) -> WebResponse {
        WebResponse {
            status: StatusCode::SEE_OTHER,
            redirect_location: Some(url),
            ..WebResponse::default()
        }
    }

    /// A response nothing may cache (ex: a try import's status): browsers
    /// (`Cache-Control: no-store`), nor nginx (`X-Accel-Expires: 0`, which it
    /// heeds even where it ignores `Cache-Control`; see nginx-setup.py).
    fn uncached(self) -> WebResponse {
        WebResponse {
            no_store: true,
            ..self
        }
    }

    fn shared(self) -> WebResponse {
        WebResponse {
            shared: true,
            ..self
        }
    }
}

/// A `/rev/`, `/diff/`, `/commit/` or `/commit-info/` URL whose revision is a
/// ref name rather than a commit id (see `git_ops::is_ref_name`), as a redirect to the same
/// URL with the ref's commit's id (the tree's server's `map_rev` of the "ref"
/// kind), so that the page is a permalink.  As a ref name can have slashes
/// (ex: `release/esr128`), it's the fewest of the URL's segments after its
/// kind (up to 4) which are a ref's name.
fn redirect_ref_name(tree_name: &str, kind: &str, raw_path: &str) -> WebResponse {
    let Some(server) = tree_server(tree_name) else {
        return WebResponse::not_found();
    };
    // (Still percent-encoded, as the redirect's are.)
    let segments = raw_path[1..].split('/').skip(2).collect::<Vec<_>>();
    for count in 1..=segments.len().min(4) {
        let name = url_decode_path(&segments[..count].join("/"));
        if !git_ops::is_ref_name(&name) {
            continue;
        }
        let server = server.clonify();
        match format::run_on_runtime(async move { server.map_rev("ref", &name).await }) {
            Ok(Some(id)) => {
                let mut location = format!("/{}/{}/{}", tree_name, kind, id);
                for segment in &segments[count..] {
                    location.push('/');
                    location.push_str(segment);
                }
                return WebResponse::found(location);
            }
            Ok(None) => {}
            Err(err) => return WebResponse::internal_error(server_error_message(&err)),
        }
    }
    WebResponse::internal_error("Bad revision".to_owned())
}

fn handle_static(path: String, content_type: Option<&str>) -> WebResponse {
    let source_file = match File::open(&path) {
        Ok(f) => f,
        Err(_) => {
            return WebResponse::not_found();
        }
    };
    let mut reader = BufReader::new(&source_file);
    let mut input = String::new();
    match reader.read_to_string(&mut input) {
        Ok(_) => {}
        Err(_) => {
            return WebResponse::not_found();
        }
    }

    let inferred_content_type = match Path::new(&path).extension() {
        Some(ext) => match ext.to_str().unwrap() {
            "css" => "text/css",
            "js" => "text/javascript",
            _ => "text/html",
        },
        None => "text/html",
    };
    let content_type = match content_type {
        Some(ct) => ct,
        None => inferred_content_type,
    };

    WebResponse {
        content_type: content_type.to_owned(),
        output: input,
        ..WebResponse::default()
    }
}

/// Write a page's response (to a GET request at `raw_path`, without a query)
/// as a sidecar file (see `tools::sidecars`), which nginx serves from then
/// on, if it's of a route whose pages nginx looks for, and succeeded with HTML
/// or JSON and nothing a file can't have (ex: CORS headers); and return
/// whether it's there, in which case nginx mustn't cache the response too.
fn write_page_sidecar(cfg: &config::Config, raw_path: &str, response: &WebResponse) -> bool {
    if response.status != StatusCode::OK
        || response.no_store
        || response.shared
        || response.redirect_location.is_some()
    {
        return false;
    }
    let Some(suffix) = sidecars::page_suffix(&response.content_type) else {
        return false;
    };
    let path = url_decode_path(raw_path);
    let Some((tree_name, rest)) = path.strip_prefix('/').and_then(|path| path.split_once('/'))
    else {
        return false;
    };
    let route = rest.split('/').next().unwrap_or_default();
    let Some(tree_config) = cfg.trees.get(tree_name) else {
        return false;
    };
    sidecars::PAGE_ROUTES.contains(&route)
        && sidecars::write(
            &tree_config.paths.index_path,
            tree_name,
            &format!("{}{}", rest, suffix),
            &response.output,
        )
}

/// The pipeline-server's address, as its `PIPELINE_SERVER_ADDR` says, here.
fn pipeline_server_addr() -> String {
    env::var("PIPELINE_SERVER_ADDR")
        .unwrap_or_else(|_| "0.0.0.0:8002".to_string())
        .replace("0.0.0.0", "127.0.0.1")
}

/// A pull request of the tree's GitHub repository's review
/// (`/{tree}/review/github/{number}`), in a tree importing them (see
/// `tools::try_import::github_pull_requests`): the review of its import
/// (`github/{number}`), if its head is the pull request's, by GitHub's API
/// (see `tools::github_pulls`; or if the API doesn't answer); else its
/// import, again for its newer commits, as a person's request, whose page
/// says how far it is, until it's the review (see `format::format_try`).  A
/// pull request the API doesn't know, and which isn't imported, isn't found.
fn github_review_page(cfg: &config::Config, tree_name: &str, path: &[&str]) -> WebResponse {
    let number = match path.get(3) {
        Some(number) if path.len() == 4 => number
            .parse::<u64>()
            .ok()
            .filter(|n| *n > 0 && !number.starts_with('0')),
        _ => None,
    };
    let (Some(number), Some(repo)) = (
        number,
        tools::try_import::github_pull_requests(cfg, tree_name),
    ) else {
        return WebResponse::not_found();
    };
    let push = format!("github/{}", number);
    let base = cfg
        .github_api_url
        .clone()
        .unwrap_or_else(|| tools::github_pulls::GITHUB_API_URL.to_string());
    let repo_ = repo.clone();
    let current = format::run_on_runtime(async move {
        tools::github_pulls::cached_pull_request(&base, &repo_, number).await
    });
    let imported = tools::try_import::imported_head(cfg, tree_name, &push);
    let up_to_date = match (&imported, &current) {
        (Some(head), Some(current)) => head.to_string() == current.head,
        (Some(_), None) => true,
        (None, _) => false,
    };
    if up_to_date {
        tools::try_carry_over::note_viewed(cfg, tree_name, &push);
        let head = tools::try_import::semantic_head(cfg, tree_name, &push);
        return try_review_page(cfg, tree_name, &push, head.as_deref());
    }
    if imported.is_none() && current.is_none() {
        return WebResponse {
            status: StatusCode::NOT_FOUND,
            output: format!("{} has no pull request #{}", repo, number),
            ..WebResponse::default()
        }
        .uncached();
    }
    let Some(server) = tree_server(tree_name) else {
        return WebResponse::not_found();
    };
    let notice = format::request_try_import(server.as_ref(), &push).err();
    let mut writer = Vec::new();
    match format::format_try(
        cfg,
        server.as_ref(),
        tree_name,
        &push,
        notice.as_deref(),
        None,
        &mut writer,
    ) {
        Ok(true) => try_review_page(
            cfg,
            tree_name,
            &push,
            tools::try_import::semantic_head(cfg, tree_name, &push).as_deref(),
        ),
        Ok(false) => WebResponse::html(String::from_utf8(writer).unwrap()).uncached(),
        Err(err) => WebResponse::internal_error(err.to_owned()).uncached(),
    }
}

/// A Phabricator revision's review (`/{tree}/review/phab/D{number}`), at a URL
/// which stays the revision's whichever try push its latest diff is (and
/// whichever web server; see `tools::try_carry_over`), in the tree importing
/// the tree's hg try pushes (see `format::hg_try_importing`): the review of
/// the code review bot's try push of its latest diff (see
/// `tools::code_review`), or of the push the URL pins
/// (`/{tree}/review/phab/D{number}/{push}`, or `.../git/{rev}` for a git
/// push; see `tools::try_import::is_git_push`), which starts at the revision's
/// patch (see try-review.js's `focusRevision`).  A push which isn't imported
/// is asked for, as a person's request (but a landed revision's, whose page
/// offers it), and its page says how far its import is, until it's the
/// review; without a push, a page says so (see `format::format_review_missing`).
/// Both say whether the revision landed (linking to its commits) and when a
/// previous index's web server imported its pushes.
fn review_page(cfg: &config::Config, tree_name: &str, path: &[&str]) -> WebResponse {
    if path.get(2) == Some(&"github") {
        return github_review_page(cfg, tree_name, path);
    }
    let number = match (path.get(2), path.get(3)) {
        (Some(&"phab"), Some(revision)) if path.len() <= 6 => revision
            .strip_prefix('D')
            .and_then(|number| number.parse::<u64>().ok()),
        _ => None,
    };
    let Some(number) = number else {
        return WebResponse::not_found();
    };
    // (An hg push, by its revision, or a git push, `git/REV`.)
    let pinned = match (path.get(4), path.get(5)) {
        (Some(push), None) => match tools::try_import::normalize_rev(push) {
            Some(push) => Some(push),
            None => return WebResponse::not_found(),
        },
        (Some(&"git"), Some(rev)) => match tools::try_import::normalize_git_rev(rev) {
            Some(rev) => Some(format!("git/{}", rev)),
            None => return WebResponse::not_found(),
        },
        (Some(_), Some(_)) => return WebResponse::not_found(),
        _ => None,
    };
    let Some(importing) = format::hg_try_importing(cfg, tree_name) else {
        return WebResponse::not_found();
    };
    if importing != tree_name {
        return WebResponse::see_other(format!("/{}/{}", importing, path[1..].join("/")))
            .uncached();
    }
    let push = pinned.clone().or_else(|| {
        let base = cfg
            .code_review_url
            .clone()
            .unwrap_or_else(|| tools::code_review::CODE_REVIEW_URL.to_string());
        format::run_on_runtime(async move {
            tools::code_review::cached_try_push_of_revision(&base, number).await
        })
        .map(|diff| diff.push)
    });
    let revision =
        format::review_revision(cfg, tree_name, number, push.as_deref(), pinned.is_some());
    let mut writer = Vec::new();
    let Some(push) = push else {
        return match format::format_review_missing(cfg, tree_name, &revision, &mut writer) {
            Ok(()) => WebResponse {
                status: StatusCode::NOT_FOUND,
                ..WebResponse::html(String::from_utf8(writer).unwrap())
            }
            .uncached(),
            Err(err) => WebResponse::internal_error(err.to_owned()).uncached(),
        };
    };
    if let Some(imported) = tools::try_import::try_push(cfg, tree_name, &push) {
        tools::try_carry_over::note_viewed(cfg, tree_name, &push);
        return try_review_page(cfg, tree_name, &push, imported.semantic_head.as_deref());
    }
    let Some(server) = tree_server(tree_name) else {
        return WebResponse::not_found();
    };
    let notice = match revision.landed_url {
        Some(_) => None,
        None => format::request_try_import(server.as_ref(), &push).err(),
    };
    match format::format_try(
        cfg,
        server.as_ref(),
        tree_name,
        &push,
        notice.as_deref(),
        Some(&revision),
        &mut writer,
    ) {
        // (Imported meanwhile.)
        Ok(true) => try_review_page(
            cfg,
            tree_name,
            &push,
            tools::try_import::semantic_head(cfg, tree_name, &push).as_deref(),
        ),
        Ok(false) => WebResponse::html(String::from_utf8(writer).unwrap()).uncached(),
        Err(err) => WebResponse::internal_error(err.to_owned()).uncached(),
    }
}

/// An imported try push's page (but a spec pull request's): its review view,
/// the `try-review:` query's (see `tools::try_review`), as the
/// pipeline-server renders its query page, here at the push's URL; in the
/// context of its stack rebased onto the indexed revision, if that has its
/// semantic analysis (`head`), by the push's name (`push=`, whose head the
/// pipeline-server finds), so that the page's searches are of the push, at
/// URLs which stay the push's as new indexes rebase it again.
fn try_review_page(
    cfg: &config::Config,
    tree_name: &str,
    push: &str,
    head: Option<&str>,
) -> WebResponse {
    let response = review_query_page(tree_name, push, head.map(|_| push));
    // (Not cached while its semantic analysis is waiting or running, as the
    // review with it replaces it; see `tools::try_import::Phase`.)
    match tools::try_import::IMPORTS.status(cfg, tree_name, push) {
        tools::try_import::ImportStatus::Analyzing { .. } => response.uncached(),
        _ => response,
    }
}

/// A review's page (see `tools::try_review`): its query's (`review:NAME`, a
/// try push's or a landed stack's, ex: `bug/1975601`; see
/// `tools::try_review::landed_review_name`), as the pipeline-server renders
/// it, in the context of the try push `push` (`push=`, whose rebased head's
/// analysis it has), if any.  (A landed stack's explore page is its review;
/// see the `explore` route.)
fn review_query_page(tree_name: &str, name: &str, push: Option<&str>) -> WebResponse {
    let term = match tools::try_review::landed_review_name(name) {
        Some(_) => "review",
        None => "try-review",
    };
    query_page(tree_name, &format!("{}:{}", term, name), push)
}

/// The query page of `query` (ex: `landings:7`), as the pipeline-server
/// renders it, here at another URL (ex: a review's), in the context of the
/// try push `push` (`push=`), if any.
fn query_page(tree_name: &str, query: &str, push: Option<&str>) -> WebResponse {
    let url = format!(
        "http://{}/{}/query/default?q={}{}",
        pipeline_server_addr(),
        tree_name,
        urlencoding::encode(query),
        push.map_or(String::new(), |push| format!(
            "&push={}",
            urlencoding::encode(push)
        ))
    );
    let result = format::run_on_runtime(async move {
        let response = reqwest::Client::new()
            .get(&url)
            .header("Accept", "text/html")
            .timeout(PRECOMPUTE_TIMEOUT)
            .send()
            .await?;
        let status = response.status();
        response.text().await.map(|text| (status, text))
    });
    match result {
        Ok((status, text)) if status.is_success() => WebResponse::html(text),
        // (The query page's, which says what went wrong.)
        Ok((_, text)) => WebResponse {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            ..WebResponse::html(text)
        }
        .uncached(),
        Err(err) => {
            WebResponse::internal_error(format!("Its review couldn't be rendered: {}", err))
                .uncached()
        }
    }
}

/// How long precomputing a try push's slicing may take (see
/// `precompute_try_push`; big pushes' take minutes).
const PRECOMPUTE_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Precompute what the pages of the try push `rev`, which the tree has just
/// imported (see `tools::try_import`), show which takes long to compute, so
/// that they're ready by the time its import says it's done: its page, its
/// review (see `try_review_page`), and if it has a semantic analysis (see
/// `try_delta`), its canvas's page (see
/// `format::format_try_canvas`), written as a sidecar file, as its first
/// request's would be (see `write_page_sidecar`), and its slicing, in the
/// formats its pages ask for (the canvas's clusters' JSON, the slicing's
/// subway map, the "Open the slicing" link's, and the lines on its changes'
/// dataflow, its excerpts'; see `format::outline_excerpts_json`), which the pipeline-server's
/// step cache keeps (see `tools::step_cache`).  (Those are also lost when the
/// servers start over with another index or binary, after which they're
/// computed again when asked for.)  What happened to each is logged.
fn precompute_try_push(cfg: &config::Config, tree_name: &str, rev: &str) {
    let started = Instant::now();
    let Some(tree_config) = cfg.trees.get(tree_name) else {
        return;
    };
    // (Its review, its page, whether or not it has a semantic analysis; see
    // `try_review_page`.)
    if !tools::try_import::is_spec_pull_request(rev) {
        let review_started = Instant::now();
        let head = tools::try_import::try_push(cfg, tree_name, rev).and_then(|p| p.semantic_head);
        let response = try_review_page(cfg, tree_name, rev, head.as_deref());
        eprintln!(
            "Precomputed try push {}'s review in {:.1} s: {}",
            rev,
            review_started.elapsed().as_secs_f64(),
            response.status.as_u16()
        );
    }
    let Some(head) =
        tools::try_import::try_push(cfg, tree_name, rev).and_then(|push| push.semantic_head)
    else {
        return;
    };
    let Some(server) = tree_server(tree_name) else {
        return;
    };
    let Some(base) = server
        .try_overlay(&head)
        .and_then(|overlay| overlay.try_delta_meta())
        .map(|meta| meta.base)
    else {
        return;
    };

    // (What happened to each, for the log.)
    let mut outcomes = vec![];
    let mut html = Vec::new();
    match format::format_try_canvas(server.as_ref(), tree_name, &head, &mut html) {
        Ok(()) => {
            let written = sidecars::write(
                &tree_config.paths.index_path,
                tree_name,
                &format!("rev-canvas/{}.page.html", head),
                &String::from_utf8_lossy(&html),
            );
            outcomes.push(format!(
                "canvas {}",
                if written { "written" } else { "not written" }
            ));
        }
        Err(err) => outcomes.push(format!("canvas failed: {}", err)),
    }

    let addr = pipeline_server_addr();
    let slicing = format!("slice-rev:{}..{}", base, head);
    let queries = [
        (
            "json",
            format!("{} slice-format:json", slicing),
            "application/json",
        ),
        ("subway", slicing.clone(), "text/html"),
        (
            "lines",
            format!("{} slice-format:lines", slicing),
            "application/json",
        ),
    ];
    let client = reqwest::Client::new();
    for (name, query, accept) in queries {
        let url = format!(
            "http://{}/{}/query/default?q={}&rev={}",
            addr,
            tree_name,
            urlencoding::encode(&query),
            head
        );
        let request = client
            .get(&url)
            .header("Accept", accept)
            .timeout(PRECOMPUTE_TIMEOUT)
            .send();
        let query_started = Instant::now();
        // (With its body, which is what takes long to compute.)
        let outcome = tokio::runtime::Handle::current().block_on(async {
            let response = request.await?;
            let status = response.status();
            response.bytes().await.map(|_| status)
        });
        outcomes.push(match outcome {
            Ok(status) => format!(
                "{} {} ({:.1} s)",
                name,
                status.as_u16(),
                query_started.elapsed().as_secs_f64()
            ),
            Err(err) => format!("{} failed: {}", name, err),
        });
    }
    eprintln!(
        "Precomputed try push {}'s canvas and slicing in {:.1} s: {}",
        rev,
        started.elapsed().as_secs_f64(),
        outcomes.join(", ")
    );
}

/// The trees' servers made so far (see `tree_server`), or, for a local server
/// over remote trees, theirs (see `main`).
static SERVERS: LazyLock<Mutex<HashMap<String, Arc<dyn AbstractServer + Send + Sync>>>> =
    LazyLock::new(Default::default);

/// The tree's server (see `tools::abstract_server`), for the pages built over
/// one rather than over the index's files (ex: try pushes' canvases), made
/// when first needed: its local index (whose big parts load as they're
/// needed).
fn tree_server(tree_name: &str) -> Option<Arc<dyn AbstractServer + Send + Sync>> {
    let mut servers = SERVERS.lock().unwrap();
    if let Some(server) = servers.get(tree_name) {
        return Some(server.clone());
    }
    let server: Arc<dyn AbstractServer + Send + Sync> =
        Arc::from(make_local_server(&env::args().nth(1)?, tree_name).ok()?);
    servers.insert(tree_name.to_string(), server.clone());
    Some(server)
}

/// The page of the file at `path` in the revision `rev` over the tree's
/// server, with the jumprefs of its analysis's symbols looked up ahead of
/// time (see `format::render_rev_file`), if it's a file there.
fn rev_file_page(
    cfg: &config::Config,
    tree_name: &str,
    server: &(dyn AbstractServer + Send + Sync),
    rev: &str,
    path: &str,
) -> Result<Option<WebResponse>, tools::abstract_server::ServerError> {
    let (server, rev_, path_) = (server.clonify(), rev.to_string(), path.to_string());
    let file = format::run_on_runtime(async move {
        let Some(file) = server.rev_file(&rev_, &path_).await? else {
            return Ok(None);
        };
        let mut jumprefs = BTreeMap::new();
        if !file.analysis.is_empty() {
            // (A try push's rebased head's are the push's.)
            let source = server
                .try_overlay(&file.rev)
                .unwrap_or_else(|| server.clonify());
            let mut traversed = UstrMap::default();
            let syms = format::page_symbols(&path_, &file.analysis);
            sym_info::add_syms_info(source.as_ref(), syms, &mut jumprefs, &mut traversed).await;
        }
        Ok::<_, tools::abstract_server::ServerError>(Some((file, jumprefs)))
    })?;
    let Some((file, jumprefs)) = file else {
        return Ok(None);
    };
    let mut writer = Vec::new();
    Ok(Some(
        match format::render_rev_file(
            cfg,
            tree_name,
            path,
            file,
            &PrefetchedJumprefs(jumprefs),
            &mut writer,
        ) {
            Ok(()) => WebResponse::html(String::from_utf8(writer).unwrap()),
            Err(err) => WebResponse::internal_error(err.to_owned()),
        },
    ))
}

/// A redirect to the tree's `page` (ex: "rev", with `rest` after the revision)
/// for the revision `rev` of another kind (see `AbstractServer::map_rev`).
fn redirect_mapped_rev(
    tree_name: &str,
    kind: &str,
    rev: &str,
    page: &str,
    rest: &str,
) -> WebResponse {
    let Some(server) = tree_server(tree_name) else {
        return WebResponse::not_found();
    };
    let (server, kind_, rev_) = (server.clonify(), kind.to_string(), rev.to_string());
    match format::run_on_runtime(async move { server.map_rev(&kind_, &rev_).await }) {
        Ok(Some(mapped)) => WebResponse::redirect(match rest {
            "" => format!("/{}/{}/{}", tree_name, page, mapped),
            rest => format!("/{}/{}/{}/{}", tree_name, page, mapped, rest),
        }),
        Ok(None) => WebResponse::not_found(),
        Err(err) => WebResponse::internal_error(server_error_message(&err)),
    }
}

/// What a server's error says, for a page (the message of its reasons, ex:
/// "Bad revision").
fn server_error_message(err: &tools::abstract_server::ServerError) -> String {
    err.message()
}

/// A request's site's origin: its host (nginx's X-Forwarded-Host, else its
/// Host) and its scheme (the load balancer's X-Forwarded-Proto, else http), if
/// it's a host's.
fn request_origin(headers: &http::HeaderMap) -> String {
    let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    let host = header("x-forwarded-host")
        .or(header("host"))
        .filter(|host| {
            host.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-.:[]".contains(c))
        })
        .unwrap_or("localhost");
    let scheme = match header("x-forwarded-proto") {
        Some("https") => "https",
        _ => "http",
    };
    format!("{}://{}", scheme, host)
}

/// The tree's OpenSearch description (`/{tree}/opensearch.xml`, which its
/// pages link to; see `output::opensearch_link`): searching with `/search`
/// (router.py's, or a tree searching with queries' normalization into them;
/// see the `search` route), with suggestions of identifiers (see the
/// `suggest` route).  (Its URLs are forever: Firefox doesn't update them.)
/// (Firefox wants absolute URLs, and the link's title for the name.)
fn opensearch_description(tree_name: &str, origin: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<OpenSearchDescription xmlns="http://a9.com/-/spec/opensearch/1.1/" xmlns:moz="http://www.mozilla.org/2006/browser/search/">
  <ShortName>Searchfox ({tree})</ShortName>
  <Description>Search {tree} with Searchfox</Description>
  <InputEncoding>UTF-8</InputEncoding>
  <Image width="52" height="52" type="image/png">{origin}/{tree}/static/icons/search.png</Image>
  <Url type="text/html" method="get" template="{origin}/{tree}/search?q={{searchTerms}}"/>
  <Url type="application/x-suggestions+json" method="get" template="{origin}/{tree}/suggest?q={{searchTerms}}"/>
  <Url type="application/opensearchdescription+xml" rel="self" template="{origin}/{tree}/opensearch.xml"/>
  <moz:SearchForm>{origin}/{tree}/source/</moz:SearchForm>
</OpenSearchDescription>
"#,
        tree = tree_name,
        origin = origin,
    )
}

/// A request's query string's parameters.
/// How big a form's body can be (see `read_body`).
const MAX_FORM_BODY: usize = 64 * 1024;
/// How big an inventory of try imports posted to be restored can be (see
/// `tools::try_carry_over`): its pushes' stacks' summaries, about 1 KB a
/// push.
const MAX_INVENTORY_BODY: usize = 8 * 1024 * 1024;

/// A request's body, if it's at most `limit` bytes of UTF-8.
/// The most bytes of Content-Security-Policy violation reports the
/// web-server's log of them has (see `append_csp_report`).
const CSP_REPORT_LOG_LIMIT: u64 = 3 << 30;

/// Append a Content-Security-Policy violation report (which nginx passes on;
/// see nginx-setup.py's `/csp-report`) to the log at `path` (web-server-run.sh's
/// `$CSP_REPORT_LOG`), as its time and its JSON on one line, unless the log
/// has `limit` bytes already, as anyone can send them; returning whether it
/// did.
fn append_csp_report(path: &Path, limit: u64, body: &[u8]) -> bool {
    if std::fs::metadata(path).is_ok_and(|metadata| metadata.len() >= limit) {
        return false;
    }
    let body = String::from_utf8_lossy(body).replace(['\r', '\n'], " ");
    let line = format!(
        "{} {}\n",
        chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        body.trim()
    );
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut file| file.write_all(line.as_bytes()))
        .is_ok()
}

async fn read_body(mut body: hyper::body::Incoming, limit: usize) -> Option<String> {
    use hyper::body::Body;
    let mut bytes = vec![];
    while let Some(frame) =
        std::future::poll_fn(|cx| std::pin::Pin::new(&mut body).poll_frame(cx)).await
    {
        if let Ok(data) = frame.ok()?.into_data() {
            bytes.extend_from_slice(&data);
            if bytes.len() > limit {
                return None;
            }
        }
    }
    String::from_utf8(bytes).ok()
}

fn query_params(query: &str) -> HashMap<String, String> {
    url::form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect()
}

/// The tree's query page for the query (ex: normalized), and what it was
/// before, if it's different (which the page shows; see pipeline-server.rs),
/// in a try push's context (`context`: `rev`, its rebased head, or `push`,
/// the push, whose head the pipeline-server finds; see `try_context`).
fn query_url(tree_name: &str, query: &str, input: &str, context: Option<(&str, &str)>) -> String {
    preset_query_url(tree_name, "default", query, input, context)
}

/// `query_url`, of the query preset `preset` (ex: "default").
fn preset_query_url(
    tree_name: &str,
    preset: &str,
    query: &str,
    input: &str,
    context: Option<(&str, &str)>,
) -> String {
    let mut url = url::form_urlencoded::Serializer::new(String::new());
    url.append_pair("q", query);
    if input.trim() != query {
        url.append_pair("input", input);
    }
    if let Some((name, value)) = context.filter(|(_, value)| !value.is_empty()) {
        url.append_pair(name, value);
    }
    format!("/{}/query/{}?{}", tree_name, preset, url.finish())
}

/// A search's try push context, if any (see `query_url`): its `push`, if it
/// has one, which stays the push's as new indexes rebase it again, else its
/// `rev`.
fn try_context<'a>(param: impl Fn(&str) -> Option<&'a str>) -> Option<(&'static str, &'a str)> {
    match param("push").filter(|push| !push.is_empty()) {
        Some(push) => Some(("push", push)),
        None => param("rev").map(|rev| ("rev", rev)),
    }
}

/// The trees' servers for the data API's routes the web-server serves (see
/// `handle`), if the tree's API is on.
struct WebApiServers {
    enabled: bool,
}

impl data_api::ApiServers for WebApiServers {
    fn server(&self, tree: &str) -> Option<Box<dyn AbstractServer + Send + Sync>> {
        self.enabled
            .then(|| tree_server(tree))
            .flatten()
            .map(|server| server.clonify())
    }
}

fn handle(cfg: &config::Config, req: WebRequest) -> WebResponse {
    let path = url_decode_path(req.path);
    let path = path[1..].split('/').collect::<Vec<_>>();

    if !path.is_empty() && path[0] == "static" {
        let path = cfg.mozsearch_path.clone() + req.path;
        return handle_static(path, None);
    }

    // The data API's routes for try pushes' imports, which this server
    // performs (see `data_api::Host`); nginx routes its others to the
    // pipeline-server.
    if path.len() >= 4 && path[1] == "api" {
        let path_and_query = match req.query {
            "" => req.path.to_string(),
            query => format!("{}?{}", req.path, query),
        };
        let enabled = cfg
            .trees
            .get(path[0])
            .is_some_and(|tree| tree.paths.data_api);
        let post = req.post;
        let (status, content_type, body) = format::run_on_runtime(async move {
            data_api::respond_parts(
                &WebApiServers { enabled },
                data_api::Host::WebServer,
                post,
                &path_and_query,
            )
            .await
        });
        return WebResponse {
            status: StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            content_type: content_type.to_string(),
            output: String::from_utf8_lossy(&body).into_owned(),
            ..WebResponse::default()
        }
        .uncached()
        .shared();
    }

    if path.len() < 2 {
        return WebResponse::not_found();
    }

    let tree_name = &path[0];
    let kind = &path[1];

    // (Only the config's trees, which the routes below index the config's
    // trees by.)
    if !cfg.trees.contains_key(*tree_name) {
        return WebResponse::not_found();
    }

    // Upstream revisions of a forest of specs' repos (ex: from a permalink to
    // a spec's own repository) are their forest commits'; see
    // `format::forest_rev`.  (A path in another spec than the revision's is an
    // error, rather than that spec's file at the time.)
    if matches!(&kind[..], "rev" | "rev-rendered" | "diff" | "commit")
        && path.len() >= 3
        && let Some((forest_rev, spec)) = format::forest_rev(cfg, tree_name, path[2])
    {
        let file_path = path[3..].join("/");
        if !file_path.is_empty() && file_path.split('/').next() != Some(spec.as_str()) {
            return WebResponse::internal_error(format!(
                "{} is a revision of {}, not of {}",
                path[2], spec, file_path
            ));
        }
        return WebResponse::redirect(format!(
            "/{}/{}/{}/{}",
            tree_name, kind, forest_rev, file_path
        ));
    }

    // A tree's try pushes' pages are the tree's that imports them, if it
    // doesn't (see `try_import::importing_tree`).
    if matches!(&kind[..], "try" | "try-status")
        && let Some(other) = tools::try_import::importing_tree(cfg, tree_name)
    {
        return WebResponse::see_other(format!("/{}/{}/{}", other, kind, path[2..].join("/")))
            .uncached();
    }

    // The revisions of these routes' URLs are commit ids, as the data API's
    // are (see `git_ops::is_hex_rev`): the first segment after the route, or
    // the first two for those comparing revisions, each maybe several,
    // comma-separated, and those of an explore page's or a try push's files'
    // stack strips and excerpts (after `explore/bug/{bugs}/stack-strip/`, ex).
    // (`rev`, `diff`, `commit` and `commit-info` redirect ref names; see
    // `redirect_ref_name`.)
    let rev_segments = match (&kind[..], path.get(4)) {
        ("rev-hyperblame" | "rev-rendered" | "rev-canvas" | "rev-algorithm" | "history", _) => 2..3,
        ("rev-outline" | "outline-diff" | "interdiff", _) => 2..4,
        ("explore" | "try", Some(&"stack-strip")) => 5..6,
        ("try", Some(&"source")) => 5..6,
        ("explore" | "try", Some(&"excerpts")) => 5..7,
        _ => 0..0,
    };
    // (An outline diff's baseline can be by date, ex: `since:2026-10-01`.)
    let since = matches!(&kind[..], "rev-outline" | "outline-diff");
    if let Some(segments) = path.get(rev_segments.clone())
        && !segments.iter().enumerate().all(|(i, segment)| {
            (since && i == 0 && git_ops::is_since_rev(segment))
                || segment.split(',').all(git_ops::is_hex_rev)
        })
    {
        return WebResponse::internal_error("Bad revision".to_owned());
    }

    match &kind[..] {
        "diagnostics" => match serde_json::to_string(&diagnostics_from_config(cfg, tree_name)) {
            Ok(s) => WebResponse::json(s),
            Err(err) => WebResponse::internal_error(err.to_string()),
        },

        "rev" => {
            if path.len() < 3 {
                return WebResponse::not_found();
            }

            let rev = &path[2];
            if !git_ops::is_hex_rev(rev) {
                return redirect_ref_name(tree_name, kind, req.path);
            }
            let path = path.clone().split_off(3);
            let path = path.join("/");

            // (A revision another tree has, ex: crash-stats' links to
            // firefox-main for revisions only on beta.)
            if let Some(other_tree) = format::tree_for_rev(cfg, tree_name, rev) {
                return WebResponse::redirect(format!("/{}/rev/{}/{}", other_tree, rev, path));
            }

            // A permalink to a revision at which the file is the same as at
            // the indexed revision goes to its source listing (with its
            // semantic information), which says so (see file-timeline.js's
            // PermalinkNote), unless it's for exactly that revision
            // (`?exactly`).
            let exactly =
                url::form_urlencoded::parse(req.query.as_bytes()).any(|(key, _)| key == "exactly");
            if !exactly && format::same_as_head(cfg, tree_name, rev, &path) {
                return WebResponse::redirect(format!(
                    "/{}/source/{}?permalink={}",
                    tree_name, path, rev
                ));
            }

            let mut writer = Vec::new();
            // (Directories' listings over the tree's server; see
            // `tree_server`.)
            if let Some(server) = tree_server(tree_name) {
                let (dir_server, rev_, path_) = (server.clonify(), rev.to_string(), path.clone());
                match format::run_on_runtime(async move { dir_server.rev_dir(&rev_, &path_).await })
                {
                    Ok(Some(data)) => {
                        return match format::render_dir_listing(
                            tree_name,
                            rev,
                            &path,
                            data,
                            &mut writer,
                        ) {
                            Ok(()) => WebResponse::html(String::from_utf8(writer).unwrap()),
                            Err(err) => WebResponse::internal_error(err.to_owned()),
                        };
                    }
                    Ok(None) => match rev_file_page(cfg, tree_name, server.as_ref(), rev, &path) {
                        Ok(Some(response)) => return response,
                        Ok(None) => {}
                        Err(_) if cfg.trees.get(*tree_name).is_some_and(|t| t.git.is_some()) => {}
                        Err(err) => return WebResponse::internal_error(server_error_message(&err)),
                    },
                    Err(_) if cfg.trees.get(*tree_name).is_some_and(|t| t.git.is_some()) => {}
                    Err(err) => return WebResponse::internal_error(server_error_message(&err)),
                }
            }
            match format::format_path(cfg, tree_name, rev, &path, &mut writer) {
                Ok(()) => WebResponse::html(String::from_utf8(writer).unwrap()),
                Err(err) => WebResponse::internal_error(err.to_owned()),
            }
        }

        // The hyperblame data files (`commits.json` and `lines-K.json`) of the
        // token-centric blame of `/rev/` pages, as
        // `/{tree}/rev-hyperblame/{rev}/{path}/{file}`.  The tip's are static
        // files; see `format::hyperblame_files`.
        "rev-hyperblame" => {
            if path.len() < 5 {
                return WebResponse::not_found();
            }

            let rev = path[2];

            // Peephole histories (see `format::peephole_json`) as
            // `/{tree}/rev-hyperblame/{rev}/{path}/peephole/{tokens}.json` for
            // comma-separated token indices, futures (see `format::future_json`)
            // as `.../future/{token}.json`, and where tokens were before they
            // were introduced (see `format::before_json`) as
            // `.../before/{token}.json`; and the data files (`commits.json`
            // and `lines-K.json`); over the tree's server (see
            // `format::hyperblame_json`).
            let (file_path, file) = if path.len() >= 6
                && matches!(path[path.len() - 2], "peephole" | "future" | "before")
            {
                (
                    path[3..path.len() - 2].join("/"),
                    format!("{}/{}", path[path.len() - 2], path[path.len() - 1]),
                )
            } else {
                (
                    path[3..path.len() - 1].join("/"),
                    path[path.len() - 1].to_string(),
                )
            };
            let Some(server) = tree_server(tree_name) else {
                return WebResponse::not_found();
            };
            let (server, rev) = (server.clonify(), rev.to_string());
            match format::run_on_runtime(async move {
                server.hyperblame_json(&rev, &file_path, &file).await
            }) {
                Ok(json) => WebResponse::json(json),
                Err(err) => WebResponse::internal_error(server_error_message(&err)),
            }
        }

        // How a file's outline changed between two revisions, as
        // `/{tree}/rev-outline/{from}/{to}/{path}`, where `from` may be
        // `since:YYYY-MM-DD`; see `format::outline_diff_data`.
        "rev-outline" => {
            if path.len() < 5 {
                return WebResponse::not_found();
            }
            let file_path = path[4..].join("/");
            // (Over the tree's server.)
            let Some(server) = tree_server(tree_name) else {
                return WebResponse::not_found();
            };
            let (server, from, to) = (server.clonify(), path[2].to_string(), path[3].to_string());
            match format::run_on_runtime(async move {
                server.outline_diff(&from, &to, &file_path, false).await
            }) {
                Ok(diff) => WebResponse::json(diff.to_string()),
                Err(err) => WebResponse::internal_error(server_error_message(&err)),
            }
        }

        // The page of how a file's outline changed between two revisions, as
        // `/{tree}/outline-diff/{from}/{to}/{path}`; see
        // `format::render_outline_diff`.
        "outline-diff" => {
            if path.len() < 5 {
                return WebResponse::not_found();
            }
            let file_path = path[4..].join("/");
            // (Over the tree's server.)
            let Some(server) = tree_server(tree_name) else {
                return WebResponse::not_found();
            };
            let (server_, from, to, path_) = (
                server.clonify(),
                path[2].to_string(),
                path[3].to_string(),
                file_path.clone(),
            );
            let diff = format::run_on_runtime(async move {
                server_.outline_diff(&from, &to, &path_, true).await
            })
            .map_err(|err| server_error_message(&err))
            .and_then(|diff| serde_json::from_value(diff).map_err(|err| err.to_string()));
            let mut writer = Vec::new();
            match diff.and_then(|diff| {
                format::render_outline_diff(tree_name, &file_path, diff, &mut writer)
                    .map_err(str::to_string)
            }) {
                Ok(()) => WebResponse::html(String::from_utf8(writer).unwrap()),
                Err(err) => WebResponse::internal_error(err),
            }
        }

        // Rendered views of documents, at the tip as `/{tree}/rendered/{path}`
        // and at other revisions as `/{tree}/rev-rendered/{rev}/{path}`; see
        // `format::format_rendered`.
        // (And at the tip with its spec repository's open pull requests'
        // changes beside it, as `/{tree}/rendered-prs/{path}`, uncached, since
        // syncs change them; see `tools::spec_prs`.)
        "rendered" | "rev-rendered" | "rendered-prs" => {
            let with_prs = *kind == "rendered-prs";
            let (rev, file_path) = if *kind != "rev-rendered" {
                (None, path[2..].join("/"))
            } else {
                if path.len() < 4 {
                    return WebResponse::not_found();
                }
                (Some(path[2]), path[3..].join("/"))
            };
            if let Some(rev) = rev
                && let Some(other_tree) = format::tree_for_rev(cfg, tree_name, rev)
            {
                return WebResponse::redirect(format!(
                    "/{}/rev-rendered/{}/{}",
                    other_tree, rev, file_path
                ));
            }

            // (Links to specs' anchors and lines go to the pages with them,
            // with their queries, ex: what a search going to a spec's URL's
            // anchor was for; see `dwim::searched_url`.)
            if let Some(url) = format::rendered_redirect(cfg, tree_name, rev, &file_path) {
                let url = match with_prs {
                    true => url.replacen(
                        &format!("/{}/rendered/", tree_name),
                        &format!("/{}/rendered-prs/", tree_name),
                        1,
                    ),
                    false => url,
                };
                let url = match (req.query, url.split_once('#')) {
                    ("", _) => url,
                    (query, Some((url, fragment))) => format!("{}?{}#{}", url, query, fragment),
                    (query, None) => format!("{}?{}", url, query),
                };
                return WebResponse::redirect(url);
            }

            // (Only some of its pull requests, `?prs=N,M`; see
            // `format_rendered`.)
            let only_prs: Option<Vec<u32>> = query_params(req.query)
                .get("prs")
                .filter(|_| with_prs)
                .map(|prs| {
                    prs.split(',')
                        .filter_map(|number| number.trim().parse().ok())
                        .take(50)
                        .collect::<Vec<u32>>()
                })
                .filter(|prs| !prs.is_empty());
            let mut writer = Vec::new();
            match format::format_rendered(
                cfg,
                tree_name,
                rev,
                &file_path,
                with_prs,
                only_prs.as_deref(),
                &mut writer,
            ) {
                Ok(()) if with_prs => {
                    WebResponse::html(String::from_utf8(writer).unwrap()).uncached()
                }
                Ok(()) => WebResponse::html(String::from_utf8(writer).unwrap()),
                Err(err) => WebResponse::internal_error(err.to_owned()),
            }
        }

        // A spec pull request's changes of a spec's rendered page, for its
        // view with them (`rendered-prs`), as
        // `/{tree}/spec-pr-blocks/{spec}/{number}/{head}/{path}`, with
        // `?after=COMMIT` only those after one of its commits (ex: another's
        // it's stacked on), cached once they're final; see
        // `format::spec_pr_blocks_json`.
        "spec-pr-blocks" => {
            if path.len() < 6 || !tools::spec_prs::valid_spec(path[2]) {
                return WebResponse::not_found();
            }
            let Ok(number) = path[3].parse::<u32>() else {
                return WebResponse::not_found();
            };
            let file_path = path[5..].join("/");
            let params = query_params(req.query);
            let after = params.get("after").map(String::as_str);
            match format::spec_pr_blocks_json(
                cfg, tree_name, path[2], number, path[4], &file_path, after,
            ) {
                Ok((json, true)) => WebResponse::json(json.to_string()),
                Ok((json, false)) => WebResponse::json(json.to_string()).uncached(),
                Err(err) => WebResponse::internal_error(err.to_owned()).uncached(),
            }
        }

        // The view of a spec's algorithm beside the code citing it and its
        // steps, as `/{tree}/algorithm/{sym}` (in the spec's tree, which a
        // linked tree's redirects to); see `format::format_algorithm`.
        "algorithm" => {
            if path.len() < 3 {
                return WebResponse::not_found();
            }
            let sym = path[2..].join("/");
            if let Some(url) = format::algorithm_redirect(cfg, tree_name, &sym) {
                return WebResponse::redirect(url);
            }
            let mut writer = Vec::new();
            match format::format_algorithm(cfg, tree_name, &sym, &mut writer) {
                Ok(()) => WebResponse::html(String::from_utf8(writer).unwrap()),
                Err(err) => WebResponse::internal_error(err.to_owned()),
            }
        }

        // A try push's canvas: the functions it adds or changes and the calls
        // among them, at the head of its rebased stack, as
        // `/{tree}/rev-canvas/{head}`, and its model, as
        // `/{tree}/rev-canvas/{head}/canvas.json`, which other sites' pages
        // can read (ex: a service keeping notes on it); see
        // `format::format_try_canvas`.
        "rev-canvas" => {
            // (Over the tree's server; see `tree_server`.)
            let Some(server) = tree_server(tree_name) else {
                return WebResponse::not_found();
            };
            match path.len() {
                3 => {
                    let mut writer = Vec::new();
                    match format::format_try_canvas(
                        server.as_ref(),
                        tree_name,
                        path[2],
                        &mut writer,
                    ) {
                        Ok(()) => WebResponse::html(String::from_utf8(writer).unwrap()),
                        Err(err) => WebResponse::internal_error(err.to_owned()),
                    }
                }
                4 if path[3] == "canvas.json" => {
                    match format::try_canvas_json(server.as_ref(), tree_name, path[2]) {
                        Ok(json) => WebResponse::json(json).shared(),
                        Err(err) => WebResponse::internal_error(err.to_owned()),
                    }
                }
                _ => WebResponse::not_found(),
            }
        }

        // The view of a spec's algorithm in a try push's context, beside the
        // code citing it at the head of the push's rebased stack, as
        // `/{tree}/rev-algorithm/{head}/{sym}`, compared with the spec tree's
        // view's code or, with `?versus={head}`, another push's; see
        // `format::format_try_algorithm`.
        "rev-algorithm" => {
            if path.len() < 4 {
                return WebResponse::not_found();
            }
            let sym = path[3..].join("/");
            let versus = url::form_urlencoded::parse(req.query.as_bytes())
                .find(|(key, _)| key == "versus")
                .map(|(_, value)| value.into_owned())
                .filter(|versus| !versus.is_empty());
            let mut writer = Vec::new();
            match format::format_try_algorithm(
                cfg,
                tree_name,
                path[2],
                &sym,
                versus.as_deref(),
                &mut writer,
            ) {
                Ok(()) => WebResponse::html(String::from_utf8(writer).unwrap()),
                Err(err) => WebResponse::internal_error(err.to_owned()),
            }
        }

        "hgrev" => {
            if path.len() < 3 {
                return WebResponse::not_found();
            }

            redirect_mapped_rev(tree_name, "hg", path[2], "rev", &path[3..].join("/"))
        }

        "oldrev" => {
            if path.len() < 3 {
                return WebResponse::not_found();
            }

            redirect_mapped_rev(tree_name, "old", path[2], "rev", &path[3..].join("/"))
        }

        "source" => {
            let path = path.clone().split_off(2);
            let path = path.join("/");

            // (Usually nginx's; over the tree's server.  A file's listing, or
            // else a directory's, as nginx's `try_files` does; or for a path
            // the tree doesn't have, which nginx sends here, where it went, or
            // a 404 page saying what became of it; see
            // `format::format_missing_source`.)
            let Some(server) = tree_server(tree_name) else {
                return WebResponse::not_found();
            };
            let server = server.clonify();
            let path_ = path.clone();
            match format::run_on_runtime(async move {
                use tools::abstract_server::HtmlFileRoot;
                match server.fetch_html(HtmlFileRoot::FormattedFile, &path_).await {
                    Ok(html) => Ok(html),
                    Err(_) => server.fetch_html(HtmlFileRoot::FormattedDir, &path_).await,
                }
            }) {
                Ok(html) => WebResponse::html(html),
                Err(_) => match format::format_missing_source(cfg, tree_name, &path) {
                    Ok(format::MissingSource::Redirect(url)) => WebResponse::found(url),
                    Ok(format::MissingSource::Page(html)) => WebResponse {
                        status: StatusCode::NOT_FOUND,
                        ..WebResponse::html(html)
                    },
                    Err(_) => WebResponse::not_found(),
                },
            }
        }

        "diff" => {
            if path.len() < 3 {
                return WebResponse::not_found();
            }

            let rev = path[2];
            if !git_ops::is_hex_rev(rev) {
                return redirect_ref_name(tree_name, kind, req.path);
            }
            let path = path.clone().split_off(3);
            let path = path.join("/");

            // (Over the tree's server; a revision which doesn't change the
            // file shows the file.)
            let Some(server) = tree_server(tree_name) else {
                return WebResponse::not_found();
            };
            let (server_, rev_, path_) = (server.clonify(), rev.to_string(), path.clone());
            match format::run_on_runtime(async move { server_.rev_diff(&rev_, &path_).await }) {
                Ok(Some(diff)) => {
                    let mut writer = Vec::new();
                    match format::render_diff(cfg, tree_name, rev, &path, diff, &mut writer) {
                        Ok(()) => WebResponse::html(String::from_utf8(writer).unwrap()),
                        Err(err) => WebResponse::internal_error(err.to_owned()),
                    }
                }
                Ok(None) => match rev_file_page(cfg, tree_name, server.as_ref(), rev, &path) {
                    Ok(Some(response)) => response,
                    Ok(None) => WebResponse::internal_error("Invalid path".to_owned()),
                    Err(err) => WebResponse::internal_error(server_error_message(&err)),
                },
                Err(err) => WebResponse::internal_error(server_error_message(&err)),
            }
        }

        // `/{tree}/interdiff/{A}/{B}` lists the files either side changed, and
        // `/{tree}/interdiff/{A}/{B}/{path}` is a file's interdiff, where each
        // side is comma-separated revisions; see `format::interdiff_file_data`.
        "interdiff" => {
            if path.len() < 4 {
                return WebResponse::not_found();
            }

            // (Over the tree's server.)
            let Some(server) = tree_server(tree_name) else {
                return WebResponse::not_found();
            };
            let (server, a, b) = (server.clonify(), path[2].to_string(), path[3].to_string());
            let mut writer = Vec::new();
            let result = if path.len() == 4 {
                format::run_on_runtime(async move { server.interdiff_files(&a, &b).await })
                    .map_err(|err| server_error_message(&err))
                    .and_then(|data| {
                        format::render_interdiff_files(tree_name, data, &mut writer)
                            .map_err(str::to_string)
                    })
            } else {
                let file_path = path[4..].join("/");
                let path_ = file_path.clone();
                format::run_on_runtime(async move { server.interdiff_file(&a, &b, &path_).await })
                    .map_err(|err| server_error_message(&err))
                    .and_then(|data| {
                        format::render_interdiff_file(cfg, tree_name, &file_path, data, &mut writer)
                            .map_err(str::to_string)
                    })
            };
            match result {
                Ok(()) => WebResponse::html(String::from_utf8(writer).unwrap()),
                Err(err) => WebResponse::internal_error(err),
            }
        }

        "olddiff" => {
            if path.len() < 3 {
                return WebResponse::not_found();
            }

            redirect_mapped_rev(tree_name, "old", path[2], "diff", &path[3..].join("/"))
        }

        // `/{tree}/explore/bug/{bugs}` and `/{tree}/explore/phab/{revs}`; see
        // `format::explore_page_data`.  And their files' patch stack strips, as
        // `.../stack-strip/{rev}/{path}`; see `format::stack_strip_json`.
        "explore" => {
            // (Over the tree's server.)
            let Some(server) = tree_server(tree_name) else {
                return WebResponse::not_found();
            };
            if path.len() >= 7 && path[4] == "stack-strip" {
                let stack = path[1..4].join("/");
                let file_path = path[6..].join("/");
                let (server, rev) = (server.clonify(), path[5].to_string());
                return match format::run_on_runtime(async move {
                    server.stack_strip_json(&stack, &rev, &file_path).await
                }) {
                    Ok(json) => WebResponse::json(json),
                    Err(err) => WebResponse::internal_error(server_error_message(&err)),
                };
            }
            // (Its files' excerpts, `.../excerpts/{from}/{to}/{path}`; see
            // `format::outline_excerpts_json`.)
            if path.len() >= 8 && path[4] == "excerpts" {
                let stack = path[1..4].join("/");
                let file_path = path[7..].join("/");
                return match format::outline_excerpts_json(
                    server.as_ref(),
                    tree_name,
                    &stack,
                    path[5],
                    path[6],
                    &file_path,
                ) {
                    Ok(json) => WebResponse::json(json),
                    Err(err) => WebResponse::internal_error(err.to_owned()),
                };
            }
            // (A file of one of its commits, as its review shows it:
            // `.../source/{commit}/{path}`, the commit's file, in the page's
            // stack context, or `.../source-parent/{commit}/{path}`, its
            // parent's, as it was before the commit; see
            // `tools::try_review::hunk_lines_html`.)
            if path.len() >= 7 && (path[4] == "source" || path[4] == "source-parent") {
                if !git_ops::is_hex_rev(path[5]) {
                    return WebResponse::not_found();
                }
                let rev = match path[4] == "source-parent" {
                    true => {
                        let Some(server) = tree_server(tree_name) else {
                            return WebResponse::not_found();
                        };
                        let (server, commit) = (server.clonify(), path[5].to_string());
                        match format::run_on_runtime(async move {
                            server.map_rev("parent", &commit).await
                        }) {
                            Ok(Some(parent)) => parent,
                            _ => return WebResponse::not_found(),
                        }
                    }
                    false => path[5].to_string(),
                };
                return WebResponse::see_other(format!(
                    "/{}/rev/{}/{}?stack={}",
                    tree_name,
                    rev,
                    tools::url_encode_path::url_encode_path(&path[6..].join("/")),
                    path[1..4].join("/")
                ));
            }
            let params: HashMap<String, String> = url::form_urlencoded::parse(req.query.as_bytes())
                .into_owned()
                .collect();
            // (`/{tree}/explore/`: the tree's recent landings, the last
            // `days=` days' (a week's), or the interesting ones
            // (`interesting=1`); in a tree importing try pushes, its imported
            // pushes, unless `landed=1`; see
            // `tools::cmd_pipeline::cmd_landings`.)
            if path.len() == 2 || (path.len() == 3 && path[2].is_empty()) {
                let days = params
                    .get("days")
                    .and_then(|days| days.parse::<u32>().ok())
                    .unwrap_or(format::LANDINGS_DAYS)
                    .clamp(1, format::MAX_LANDINGS_DAYS);
                let interesting = matches!(
                    params.get("interesting").map(String::as_str),
                    Some("1" | "true")
                );
                let pushes = format::hg_try_importing(cfg, tree_name).as_deref()
                    == Some(*tree_name)
                    && !matches!(params.get("landed").map(String::as_str), Some("1" | "true"));
                let term = match (pushes, interesting) {
                    (true, true) => "interesting-try-pushes",
                    (true, false) => "try-pushes",
                    (false, true) => "interesting-landings",
                    (false, false) => "landings",
                };
                return query_page(tree_name, &format!("{}:{}", term, days), None);
            }
            if path.len() != 4 {
                return WebResponse::not_found();
            }
            // (Its review, unless the outline view is asked for, ex: by the
            // review's link to it; see `review_query_page`.)
            if params.get("view").map(String::as_str) != Some("outline") {
                if let Some(name) =
                    tools::try_review::landed_review_name(&format!("{}/{}", path[2], path[3]))
                {
                    return review_query_page(tree_name, &name, None);
                }
            }

            let (server_, kind, keys) =
                (server.clonify(), path[2].to_string(), path[3].to_string());
            match format::run_on_runtime(async move { server_.explore_keys(&kind, &keys).await }) {
                Ok(data) => {
                    let mut writer = Vec::new();
                    match format::render_explore_page(server.as_ref(), tree_name, data, &mut writer)
                    {
                        Ok(()) => WebResponse::html(String::from_utf8(writer).unwrap()),
                        Err(err) => WebResponse::internal_error(err.to_owned()),
                    }
                }
                Err(err) => WebResponse::internal_error(server_error_message(&err)),
            }
        }

        "commit" => {
            if path.len() < 3 {
                return WebResponse::not_found();
            }

            let rev = path[2];
            if !git_ops::is_hex_rev(rev) {
                return redirect_ref_name(tree_name, kind, req.path);
            }

            // (Over the tree's server.)
            let Some(server) = tree_server(tree_name) else {
                return WebResponse::not_found();
            };
            let (server, rev_) = (server.clonify(), rev.to_string());
            match format::run_on_runtime(async move { server.commit_page(&rev_).await }) {
                Ok(data) => {
                    let mut writer = Vec::new();
                    match format::render_commit(tree_name, rev, data, &mut writer) {
                        Ok(()) => WebResponse::html(String::from_utf8(writer).unwrap()),
                        Err(err) => WebResponse::internal_error(err.to_owned()),
                    }
                }
                Err(err) => WebResponse::internal_error(server_error_message(&err)),
            }
        }

        "oldcommit" => {
            if path.len() < 3 {
                return WebResponse::not_found();
            }

            redirect_mapped_rev(tree_name, "old", path[2], "commit", "")
        }

        // (An hg revision's commit; ex: the DWIM rule "hg-commit"'s.)
        "hgcommit" => {
            if path.len() < 3 {
                return WebResponse::not_found();
            }

            redirect_mapped_rev(tree_name, "hg", path[2], "commit", "")
        }

        // We don't have an "oldcommit-info" because this endpoint is only for
        // AJAX-y use by the current blame strip UI that fetches commit-info on
        // demand, and these links are considered mozsearch-internal and will
        // never be generated for anything but a current revision.
        "commit-info" => {
            if path.len() < 3 {
                return WebResponse::not_found();
            }
            // (A ref name, ex: `HEAD`, redirects to its commit's id, whose
            // info has it as `rev`.)
            if !path[2].split(',').all(git_ops::is_hex_rev) {
                return redirect_ref_name(tree_name, kind, req.path);
            }

            // (Over the tree's server.)
            let Some(server) = tree_server(tree_name) else {
                return WebResponse::not_found();
            };
            let (server, revs) = (server.clonify(), path[2].to_string());
            match format::run_on_runtime(async move { server.commit_info_json(&revs).await }) {
                Ok(json) => WebResponse::json(json),
                Err(err) => WebResponse::internal_error(server_error_message(&err)),
            }
        }

        // A try push's page (`/{tree}/try/{kind}/{id}`, ex: `try/hg/{rev}`; see
        // `tools::try_import::url_push`), or (POST) asking for its import, and
        // its import's status; see `tools::try_import`.  And its files' patch
        // stack strips, as `.../stack-strip/{rev}/{path}`; see
        // `format::stack_strip_json`.
        "try" => {
            // (A file of one of a try push's own commits, as its review
            // shows it, at a URL which stays the commit's as new indexes
            // rebase the push again: `/{tree}/try/hg/{push}/source/{commit}/
            // {path}`, which goes to the file of the commit rebased onto the
            // indexed revision, if it is, else of the commit; see
            // `tools::try_review::shown_commit`, and its review's links; or
            // `.../source-parent/{commit}/{path}`, the file of that commit's
            // parent, as it was before the commit, which its review's
            // removed lines link.)
            if path.len() >= 7 && (path[4] == "source" || path[4] == "source-parent") {
                let parent = path[4] == "source-parent";
                let Some(push) = tools::try_import::url_push(cfg, tree_name, path[2], path[3])
                else {
                    return WebResponse::not_found();
                };
                let Some(server) = tree_server(tree_name) else {
                    return WebResponse::not_found();
                };
                let file_path = path[6..].join("/");
                let (server, push_, commit) = (server.clonify(), push.clone(), path[5].to_string());
                return match format::run_on_runtime(async move {
                    let shown =
                        tools::try_review::shown_commit(server.as_ref(), &push_, &commit).await?;
                    match parent {
                        true => server.map_rev("parent", &shown).await.ok().flatten(),
                        false => Some(shown),
                    }
                }) {
                    Some(rev) => WebResponse::see_other(format!(
                        "/{}/rev/{}/{}?stack={}",
                        tree_name,
                        rev,
                        tools::url_encode_path::url_encode_path(&file_path),
                        tools::try_import::push_url_path(&push)
                    ))
                    .uncached(),
                    None => WebResponse::not_found().uncached(),
                };
            }
            if path.len() >= 7 && path[4] == "stack-strip" {
                let stack = path[1..4].join("/");
                let file_path = path[6..].join("/");
                // (Over the tree's server; see `tree_server`.)
                let Some(server) = tree_server(tree_name) else {
                    return WebResponse::not_found();
                };
                let (server, rev) = (server.clonify(), path[5].to_string());
                // (Cached once it's there: an imported push doesn't change.)
                return match format::run_on_runtime(async move {
                    server.stack_strip_json(&stack, &rev, &file_path).await
                }) {
                    Ok(json) => WebResponse::json(json),
                    Err(err) => WebResponse::internal_error(server_error_message(&err)).uncached(),
                };
            }
            // (And its files' excerpts; see `format::outline_excerpts_json`.)
            if path.len() >= 8 && path[4] == "excerpts" {
                let stack = path[1..4].join("/");
                let file_path = path[7..].join("/");
                let Some(server) = tree_server(tree_name) else {
                    return WebResponse::not_found();
                };
                return match format::outline_excerpts_json(
                    server.as_ref(),
                    tree_name,
                    &stack,
                    path[5],
                    path[6],
                    &file_path,
                ) {
                    Ok(json) => WebResponse::json(json),
                    Err(err) => WebResponse::internal_error(err.to_owned()).uncached(),
                };
            }
            let push = match path.len() {
                4 => tools::try_import::url_push(cfg, tree_name, path[2], path[3]),
                _ => None,
            };
            let Some(push) = push else {
                return WebResponse::not_found();
            };
            // (Over the tree's server; see `tree_server`.)
            let Some(server) = tree_server(tree_name) else {
                return WebResponse::not_found();
            };
            let mut notice = None;
            if req.post {
                match format::request_try_import(server.as_ref(), &push) {
                    Ok(()) => {
                        // (A pull request's page may be cached as imported,
                        // before this import of its newer commits.)
                        return WebResponse::see_other(format!(
                            "/{}/{}{}",
                            tree_name,
                            tools::try_import::push_url_path(&push),
                            if tools::try_import::is_pull_request(&push) {
                                "?refresh"
                            } else {
                                ""
                            }
                        ))
                        .uncached();
                    }
                    Err(err) => notice = Some(err),
                }
            }
            // (Once it's imported, its review; see `try_review_page`.  Its
            // look is noted, for the next index's web server to import it
            // again; see `tools::try_carry_over`.)
            if notice.is_none() && !tools::try_import::is_spec_pull_request(&push) {
                if let Some(imported) = tools::try_import::try_push(cfg, tree_name, &push) {
                    tools::try_carry_over::note_viewed(cfg, tree_name, &push);
                    return try_review_page(
                        cfg,
                        tree_name,
                        &push,
                        imported.semantic_head.as_deref(),
                    );
                }
            }
            let mut writer = Vec::new();
            match format::format_try(
                cfg,
                server.as_ref(),
                tree_name,
                &push,
                notice.as_deref(),
                None,
                &mut writer,
            ) {
                // (The imported push's page doesn't change, but its import's
                // status's and a POST's do.)
                Ok(true) if notice.is_none() => {
                    WebResponse::html(String::from_utf8(writer).unwrap())
                }
                Ok(_) => WebResponse::html(String::from_utf8(writer).unwrap()).uncached(),
                Err(err) => WebResponse::internal_error(err.to_owned()).uncached(),
            }
        }

        // A scope's history; see `format::history_data`.
        "history" => {
            if path.len() < 4 {
                return WebResponse::not_found();
            }
            let file_path = path[3..].join("/");
            // (Its scope, or a token whose context is the scope; over the
            // tree's server.)
            let params: HashMap<String, String> = url::form_urlencoded::parse(req.query.as_bytes())
                .into_owned()
                .collect();
            let scope = params.get("scope").cloned();
            let token = params
                .get("token")
                .and_then(|token| token.parse::<usize>().ok());
            let Some(server) = tree_server(tree_name) else {
                return WebResponse::not_found();
            };
            let (server, rev) = (server.clonify(), path[2].to_string());
            match format::run_on_runtime(async move {
                server
                    .history(&rev, &file_path, scope.as_deref(), token)
                    .await
            }) {
                Ok(data) => {
                    let mut writer = Vec::new();
                    match format::render_history(tree_name, data, &mut writer) {
                        Ok(()) => WebResponse::html(String::from_utf8(writer).unwrap()),
                        Err(err) => WebResponse::internal_error(err.to_owned()),
                    }
                }
                Err(err) => WebResponse::internal_error(server_error_message(&err)),
            }
        }

        // A Phabricator revision's review; see `review_page`.
        "review" => review_page(cfg, tree_name, &path),

        // (`/{tree}/try-status/{kind}/{id}`, as for `try`.)
        "try-status" => {
            let push = match path.len() {
                4 => tools::try_import::url_push(cfg, tree_name, path[2], path[3]),
                _ => None,
            };
            let Some(push) = push else {
                return WebResponse::not_found();
            };
            let Some(server) = tree_server(tree_name) else {
                return WebResponse::not_found();
            };
            match format::format_try_status(server.as_ref(), &push) {
                Ok(json) => WebResponse::json(json).uncached(),
                Err(err) => WebResponse::internal_error(err.to_owned()).uncached(),
            }
        }

        // The carry-over of the tree's try imports to the next index's web
        // server (see `tools::try_carry_over`): its inventory, and on the
        // next index's web server, (POST, an old one's inventory) importing
        // its live set again, and their progress.  Only for requests from the
        // indexer, not through the load balancer (whose requests have
        // forwarding headers; see `admission::client_key`).  (Uncached.)
        "try-imports" => {
            if req.client.is_some()
                || path.len() != 3
                || tools::try_import::hook(cfg, tree_name).is_none()
            {
                return WebResponse::not_found().uncached();
            }
            let json = |value: serde_json::Value| WebResponse::json(value.to_string()).uncached();
            match (path[2], req.post) {
                ("inventory", false) => json(serde_json::json!({
                    "pushes": tools::try_carry_over::inventory(cfg, tree_name),
                })),
                ("restore-status", false) => json(
                    serde_json::to_value(tools::try_carry_over::status(cfg, tree_name))
                        .unwrap_or_default(),
                ),
                ("restore", true) => {
                    match serde_json::from_str::<tools::try_carry_over::CarriedPushes>(req.body) {
                        Ok(inventory) => json(
                            serde_json::to_value(tools::try_carry_over::restore(
                                cfg,
                                tree_name,
                                inventory.pushes,
                            ))
                            .unwrap_or_default(),
                        ),
                        Err(err) => WebResponse {
                            status: StatusCode::BAD_REQUEST,
                            output: format!("Not an inventory: {}", err),
                            ..WebResponse::default()
                        }
                        .uncached(),
                    }
                }
                _ => WebResponse::not_found().uncached(),
            }
        }

        // Crash sets (see `tools::crash_sets`): the form of a crash-stats
        // search whose crash reports to fetch (`/{tree}/crash-sets/new`, its
        // fields from the query, ex: a crash signature's view's link), and
        // (POST, its body the form's, with an optional API token, which never
        // goes in a URL) asking for their ingestion, which goes to its status
        // (`/{tree}/crash-sets/status/{job}`, `?format=json` polled), and
        // when it's done, to the set's view; a set's view's beacon of its use
        // (`touch/{id}`); and the next index's carry-over of sets
        // (`inventory`, `files`; see there).  (Uncached.)
        "crash-sets" => {
            let Some(store) = tree_server(tree_name).and_then(|server| server.crash_sets()) else {
                return WebResponse::not_found();
            };
            let form = |search: &tools::crash_sets::CrashSearch, notice: Option<&str>| {
                let mut writer = Vec::new();
                match format::format_crash_set_form(tree_name, search, notice, &mut writer) {
                    Ok(()) => WebResponse::html(String::from_utf8(writer).unwrap()).uncached(),
                    Err(err) => WebResponse::internal_error(err.to_owned()).uncached(),
                }
            };
            match (path.get(2).copied(), path.get(3).copied(), req.post) {
                (Some("new"), None, false) => {
                    // (Its fields from the query, else the last week's latest
                    // 100.)
                    let fields: Vec<(String, String)> =
                        url::form_urlencoded::parse(req.query.as_bytes())
                            .into_owned()
                            .collect();
                    let today = chrono::Utc::now().date_naive();
                    let mut defaults = vec![
                        (
                            "from".to_string(),
                            (today - chrono::Duration::days(7))
                                .format("%Y-%m-%d")
                                .to_string(),
                        ),
                        ("through".to_string(), today.format("%Y-%m-%d").to_string()),
                        ("limit".to_string(), "100".to_string()),
                    ];
                    defaults.retain(|(name, _)| !fields.iter().any(|(field, _)| field == name));
                    let fields: Vec<(String, String)> =
                        fields.into_iter().chain(defaults).collect();
                    let search =
                        tools::crash_sets::CrashSearch::from_form(&fields).unwrap_or_else(|_| {
                            tools::crash_sets::CrashSearch {
                                signature: fields
                                    .iter()
                                    .find(|(name, _)| name == "signature")
                                    .map(|(_, value)| value.clone()),
                                product: "Firefox".to_string(),
                                date_from: (today - chrono::Duration::days(7))
                                    .format("%Y-%m-%d")
                                    .to_string(),
                                date_to: (today + chrono::Duration::days(1))
                                    .format("%Y-%m-%d")
                                    .to_string(),
                                limit: 100,
                                ..Default::default()
                            }
                        });
                    form(&search, None)
                }
                (Some("new"), None, true) => {
                    let fields: Vec<(String, String)> =
                        url::form_urlencoded::parse(req.body.as_bytes())
                            .into_owned()
                            .collect();
                    // (The token only goes to the ingestion.)
                    let token = fields
                        .iter()
                        .find(|(name, _)| name == "token")
                        .map(|(_, value)| value.trim().to_string())
                        .filter(|token| !token.is_empty());
                    let search = match tools::crash_sets::CrashSearch::from_form(&fields) {
                        Ok(search) => search,
                        Err(problem) => {
                            // (Its fields as sent, as far as they go.)
                            let mut search = tools::crash_sets::CrashSearch::from_form(
                                &fields
                                    .iter()
                                    .cloned()
                                    .chain([("limit".to_string(), "100".to_string())])
                                    .collect::<Vec<_>>(),
                            )
                            .unwrap_or_default();
                            if search.product.is_empty() {
                                search.product = "Firefox".to_string();
                            }
                            return form(&search, Some(&problem));
                        }
                    };
                    let api = cfg
                        .crash_stats_api
                        .clone()
                        .unwrap_or_else(|| tools::crash_sets::CRASH_STATS_API.to_string());
                    match tools::crash_sets::request_ingestion(
                        store,
                        &api,
                        search.clone(),
                        token,
                        req.client.clone(),
                    ) {
                        Ok(job) => WebResponse::see_other(format!(
                            "/{}/crash-sets/status/{}",
                            tree_name, job
                        ))
                        .uncached(),
                        Err(problem) => form(&search, Some(&problem)),
                    }
                }
                (Some("status"), Some(job), false) if path.len() == 4 => {
                    let Some((search, status)) = tools::crash_sets::ingestion_status(job) else {
                        return WebResponse::not_found().uncached();
                    };
                    if query_params(req.query).get("format").map(String::as_str) == Some("json") {
                        let mut json = serde_json::to_value(&status).unwrap_or_default();
                        if let tools::crash_sets::IngestionStatus::Done { set } = &status {
                            json["url"] = format::crash_set_url(tree_name, set).into();
                        }
                        return WebResponse::json(json.to_string()).uncached();
                    }
                    let mut writer = Vec::new();
                    match format::format_crash_set_status(
                        tree_name,
                        job,
                        &search,
                        &status,
                        &mut writer,
                    ) {
                        Ok(()) => WebResponse::html(String::from_utf8(writer).unwrap()).uncached(),
                        Err(err) => WebResponse::internal_error(err.to_owned()).uncached(),
                    }
                }
                // (A set's view's use, its page's beacon; see
                // `CrashSetStore::touch`.)
                (Some("touch"), Some(id), true) if path.len() == 4 => match store.touch(id) {
                    Ok(()) => WebResponse {
                        status: StatusCode::NO_CONTENT,
                        ..WebResponse::default()
                    }
                    .uncached(),
                    Err(_) => WebResponse::not_found().uncached(),
                },
                // The next index's carry-over of the sets (see
                // infrastructure/aws/carry-over-crash-sets.py): which to carry
                // over within `?bytes=` (see `crash_sets::carry_over`), and
                // their files (POSTed, a path a line), as JSON lines of their
                // paths and their contents in base64.  Only for requests from
                // the indexer, not through the load balancer (whose requests
                // have forwarding headers; see `admission::client_key`).
                (Some("inventory" | "files"), None, _) if req.client.is_some() => {
                    WebResponse::not_found().uncached()
                }
                (Some("inventory"), None, false) => {
                    let Some(budget) = query_params(req.query)
                        .get("bytes")
                        .and_then(|bytes| bytes.parse().ok())
                    else {
                        return WebResponse {
                            status: StatusCode::BAD_REQUEST,
                            output: "Which ?bytes=".to_owned(),
                            ..WebResponse::default()
                        }
                        .uncached();
                    };
                    let carried =
                        tools::crash_sets::carry_over(&store, budget, std::time::SystemTime::now());
                    WebResponse::json(serde_json::to_string(&carried).unwrap()).uncached()
                }
                (Some("files"), None, true) => {
                    let mut output = String::new();
                    for path in req
                        .body
                        .lines()
                        .map(str::trim)
                        .filter(|path| !path.is_empty())
                    {
                        if let Some(contents) = tools::crash_sets::carried_file(&store, path) {
                            output.push_str(
                                &serde_json::json!({
                                    "path": path,
                                    "data": tools::crash_sets::base64(&contents),
                                })
                                .to_string(),
                            );
                            output.push('\n');
                        }
                    }
                    WebResponse {
                        content_type: "application/x-ndjson".to_owned(),
                        output,
                        ..WebResponse::default()
                    }
                    .uncached()
                }
                _ => WebResponse::not_found(),
            }
        }

        // A tree of specs' summaries of its spec repositories' open pull
        // requests (`/{tree}/spec-prs`, and a repository's at
        // `/{tree}/spec-prs/{spec}`), and (POST) asking for a sync of them
        // (`/{tree}/spec-prs/sync`, with `?spec=` for a repository's), and
        // its status (`/{tree}/spec-prs/sync-status`); and (POST) asking for
        // the imports of a repository's pull requests which need them
        // (`/{tree}/spec-prs/import?spec=`, or of those of `&numbers=`, comma
        // separated, which do), and their imports' status
        // (`/{tree}/spec-prs/import-status?spec=`); see `tools::spec_prs`.
        // (Uncached: syncs and imports change them.)
        "spec-prs" => {
            let Some(server) = tree_server(tree_name) else {
                return WebResponse::not_found();
            };
            let params = query_params(req.query);
            let spec = match path.get(2).copied().unwrap_or_default() {
                "sync" | "sync-status" | "import" | "import-status" => {
                    params.get("spec").map(String::as_str)
                }
                spec => Some(spec).filter(|spec| !spec.is_empty()),
            };
            // (Of the tree's spec repositories, if it knows them; see
            // `try_import::spec_repos`.)
            let repos = tools::try_import::spec_repos(cfg, tree_name);
            if path.len() > 3
                || spec.is_some_and(|spec| {
                    !tools::spec_prs::valid_spec(spec)
                        || (!repos.is_empty() && !repos.iter().any(|repo| repo.name == spec))
                })
            {
                return WebResponse::not_found();
            }
            let page = |notice: Option<&str>| {
                let mut writer = Vec::new();
                let specs = cfg
                    .trees
                    .get(*tree_name)
                    .and_then(|tree_config| format::tree_specs(tree_name, tree_config));
                match format::format_spec_prs(
                    server.as_ref(),
                    tree_name,
                    spec,
                    specs.as_deref(),
                    notice,
                    &mut writer,
                ) {
                    Ok(()) => WebResponse::html(String::from_utf8(writer).unwrap()).uncached(),
                    Err(err) => WebResponse::internal_error(err.to_owned()).uncached(),
                }
            };
            match (path.get(2).copied(), req.post) {
                (Some("sync-status"), false) => {
                    match format::format_spec_prs_sync_status(server.as_ref(), spec) {
                        Ok(json) => WebResponse::json(json).uncached(),
                        Err(err) => WebResponse::internal_error(err.to_owned()).uncached(),
                    }
                }
                (Some("sync"), true) => {
                    match format::request_spec_prs_sync(server.as_ref(), spec) {
                        Ok(()) => WebResponse::see_other(match spec {
                            Some(spec) => format!("/{}/spec-prs/{}", tree_name, spec),
                            None => format!("/{}/spec-prs", tree_name),
                        })
                        .uncached(),
                        Err(err) => page(Some(&err)),
                    }
                }
                (Some("import-status"), false) => {
                    let Some(spec) = spec else {
                        return WebResponse::not_found();
                    };
                    match format::format_spec_pr_imports(server.as_ref(), spec) {
                        Ok(json) => WebResponse::json(json).uncached(),
                        Err(err) => WebResponse::internal_error(err.to_owned()).uncached(),
                    }
                }
                (Some("import"), true) => {
                    let Some(spec) = spec else {
                        return WebResponse::not_found();
                    };
                    // (Those its page shows, filtered, if it says.)
                    let Some(numbers) =
                        tools::spec_prs::parse_numbers(params.get("numbers").map(String::as_str))
                    else {
                        return WebResponse::not_found();
                    };
                    match format::request_spec_pr_imports(server.as_ref(), spec, numbers) {
                        Ok(_) => {
                            WebResponse::see_other(format!("/{}/spec-prs/{}", tree_name, spec))
                                .uncached()
                        }
                        Err(err) => page(Some(&err)),
                    }
                }
                (Some("sync" | "sync-status" | "import" | "import-status"), _) | (_, true) => {
                    WebResponse::not_found()
                }
                _ => page(None),
            }
        }

        // What a person searched for (from a search box, a keyword or
        // OpenSearch engine, or router.py's search's URLs, with its form's
        // fields), in a tree searching with queries (nginx sends the requests
        // for JSON, and the other trees', to router.py): its query (see
        // `tools::query::normalize`), whose page (with the input) also says
        // where a DWIM rule says it may be (see pipeline-server.rs), in a try
        // push's context if it was (`rev`).  A query page's box's input is a
        // query already (`as=query`, of its `preset`; see
        // header_query.liquid), searched as it is, unless a DWIM rule goes
        // somewhere at once.  Either is without its helper prefix, ". " (see
        // `dwim::without_helper_prefix`).
        "search" if config::search_endpoint(tree_name) == config::SearchEndpoint::Query => {
            let params = query_params(req.query);
            let param = |name: &str| params.get(name).map(String::as_str);
            let input = tools::query::dwim::without_helper_prefix(param("q").unwrap_or_default());
            let form = tools::query::normalize::SearchForm {
                path: param("path"),
                case: param("case") == Some("true"),
                regexp: param("regexp") == Some("true"),
            };
            let as_query = param("as") == Some("query");
            let preset = param("preset")
                .filter(|preset| {
                    !preset.is_empty()
                        && preset
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                })
                .unwrap_or("default");
            let normalization = match as_query {
                true => tools::query::normalize::Normalization {
                    query: input.trim().to_string(),
                    changes: vec![],
                },
                false => tools::query::normalize::normalize_search(input, &form),
            };
            // (A DWIM rule's target which is where to go at once, without
            // searching, saying where the search is, for its page to offer;
            // see `dwim::DwimTarget::always`.)
            let has_path = |path: &str| {
                tree_server(tree_name).is_some_and(|server| server.file_facet_info(path).is_some())
            };
            let lookup = |kind: &str, capture: &dyn Fn(&str) -> Option<String>| {
                format::dwim_lookup(cfg, tree_name, kind, capture)
            };
            if let Some(target) =
                tools::query::dwim::dwim_target(tree_name, input, &has_path, &lookup)
                    .filter(|target| target.always)
            {
                let search = query_url(
                    tree_name,
                    &normalization.query,
                    &normalization.query,
                    try_context(param),
                );
                return WebResponse::found(tools::query::dwim::searched_url(
                    &target.url,
                    input,
                    &search,
                ));
            }
            WebResponse::found(preset_query_url(
                tree_name,
                preset,
                &normalization.query,
                input,
                try_context(param),
            ))
        }

        "opensearch.xml" if cfg.trees.contains_key(*tree_name) => WebResponse {
            content_type: "application/opensearchdescription+xml".to_string(),
            output: opensearch_description(tree_name, &req.origin),
            ..WebResponse::default()
        }
        .uncached(),

        // An OpenSearch engine's suggestions (see `opensearch_description`):
        // the identifiers the input's the prefix of (see `dwim::suggestion`),
        // as Firefox has them: `[input, [suggestion, ...]]`.  (Only a tree
        // searching with queries trims the spaces after those that look like
        // URLs to Firefox's address bar; router.py would search for them.)
        "suggest" => {
            let params = query_params(req.query);
            let input = params.get("q").cloned().unwrap_or_default();
            let mut suggestions: Vec<String> = vec![];
            if let Some((before, needle)) = tools::query::dwim::suggestion_needle(&input)
                && let Some(server) = tree_server(tree_name)
            {
                let (server, needle) = (server.clonify(), needle.to_string());
                let ids = format::run_on_runtime(async move {
                    server.search_identifiers(&needle, false, true, 50).await
                })
                .unwrap_or_default();
                let query_tree =
                    config::search_endpoint(tree_name) == config::SearchEndpoint::Query;
                for (_, id) in ids {
                    let suggestion = match query_tree {
                        true => tools::query::dwim::suggestion(before, &id),
                        false => format!("{}{}", before, id),
                    };
                    if !suggestions.contains(&suggestion) {
                        suggestions.push(suggestion);
                    }
                    if suggestions.len() == 10 {
                        break;
                    }
                }
            }
            WebResponse {
                content_type: "application/x-suggestions+json".to_string(),
                output: serde_json::json!([input, suggestions]).to_string(),
                ..WebResponse::default()
            }
        }

        "complete" => {
            // (Over the tree's server, as `IdentMap::lookup_json` would give
            // them.)
            let Some(server) = tree_server(tree_name) else {
                return WebResponse::not_found();
            };
            let (server, prefix) = (server.clonify(), path[2].to_string());
            match format::run_on_runtime(async move {
                server.search_identifiers(&prefix, false, false, 6).await
            }) {
                Ok(ids) => {
                    let ids: Vec<serde_json::Value> = ids
                        .into_iter()
                        .map(|(symbol, id)| serde_json::json!({ "id": id, "symbol": symbol }))
                        .collect();
                    WebResponse::json(serde_json::Value::Array(ids).to_string())
                }
                Err(_) => WebResponse::not_found(),
            }
        }

        _ => WebResponse::not_found(),
    }
}

#[tokio::main]
async fn main() {
    env_logger::init();
    // (libgit2 needn't hash every object it reads; see pipeline-server's.)
    git2::opts::strict_hash_verification(false);

    // The config file of the trees to serve, or for a local server over
    // remote trees (ex: for developing their try pushes' pages and canvases
    // without indexing them), their URLs (see `make_remote_servers`), with
    // their responses cached where SEARCHFOX_REMOTE_CACHE says, if anywhere,
    // and their pages' static files and templates from MOZSEARCH_PATH (by
    // default, the checkout of this binary).  Its pages over the trees'
    // servers work (see `tree_server`); the others need the trees' files.
    let trees = env::args().nth(1).unwrap();
    let cfg = if trees.contains("://") {
        let cache = env::var("SEARCHFOX_REMOTE_CACHE").ok();
        let servers = make_remote_servers(&trees, cache.as_deref()).unwrap();
        let mozsearch_path = env::var("MOZSEARCH_PATH").unwrap_or_else(|_| {
            // (tools/target/release/web-server's.)
            env::current_exe()
                .ok()
                .and_then(|exe| Some(exe.ancestors().nth(4)?.to_string_lossy().into_owned()))
                .unwrap_or_default()
        });
        let cfg = remote_trees_config(&servers, &mozsearch_path);
        SERVERS.lock().unwrap().extend(
            servers
                .into_iter()
                .map(|(name, server)| (name, Arc::from(server))),
        );
        cfg
    } else {
        config::load(&trees, true, None, None, None)
    };

    let cfg = Arc::new(cfg);

    {
        // We *append* to the status file because other server components
        // also write to this file when they are done starting up, and we
        // don't want to clobber those messages.
        let mut status_out = OpenOptions::new()
            .append(true)
            .create(true)
            .open(env::args().nth(2).unwrap())
            .unwrap();
        writeln!(status_out, "web-server.rs loaded").unwrap();
    }

    // The `/explore/` pages facet their files on the files' path kinds and
    // subsystems, which take a few seconds to load for firefox, so load them
    // now for the trees with explore pages (those with a commit index).
    {
        let cfg = cfg.clone();
        std::thread::spawn(move || {
            for (tree_name, tree_config) in &cfg.trees {
                let has_commit_index = tree_config.git.as_ref().is_some_and(|git| {
                    git.history.as_ref().is_some_and(|history| {
                        let branch = tree_config.paths.git_branch.as_deref().unwrap_or("HEAD");
                        CommitIndex::open_branch(
                            &Path::new(&history.path).join("commit-index"),
                            branch,
                        )
                        .is_some()
                    })
                });
                if has_commit_index {
                    let start = std::time::Instant::now();
                    let loaded = path_facet_map(&cfg, tree_name).is_some();
                    println!(
                        "Loaded {}'s path kinds and subsystems ({}) in {:?}",
                        tree_name,
                        if loaded { "ok" } else { "failed" },
                        start.elapsed()
                    );
                }
            }
        });
    }

    // Try pushes' imports, as they're asked for, on `threads` threads (into a
    // history, spec pull requests', and those of a tree's try pushes which its
    // `try_import_workers` allows, run beside others); see `tools::try_import`.
    for _ in 0..tools::try_import::threads(&cfg) {
        let cfg = cfg.clone();
        let runtime = tokio::runtime::Handle::current();
        std::thread::spawn(move || {
            // (Precomputing uses the server's runtime; see `run_on_runtime`.)
            let _runtime = runtime.enter();
            tools::try_import::IMPORTS.run(&cfg, &|tree_name, rev| {
                precompute_try_push(&cfg, tree_name, rev)
            })
        });
    }

    // The syncs of trees of specs' pull request summaries, one at a time, as
    // they're asked for; see `tools::spec_prs`.
    {
        let cfg = cfg.clone();
        std::thread::spawn(move || tools::spec_prs::SYNCS.run(&cfg));
    }

    // A new index's trees of specs' pull request summaries, synced, and the
    // imports of the spec pull requests which the previous index's web server
    // had imported, again, if the indexer carried them over; see
    // `tools::spec_prs::start`.
    for tree_name in cfg.trees.keys() {
        let (cfg, tree_name) = (cfg.clone(), tree_name.clone());
        std::thread::spawn(move || tools::spec_prs::start(&cfg, &tree_name));
    }

    // And the imports of the live set of the try pushes which the previous
    // index's web server had imported, again, if the indexer carried them
    // over; see `tools::try_carry_over`.
    for tree_name in cfg.trees.keys() {
        let (cfg, tree_name) = (cfg.clone(), tree_name.clone());
        std::thread::spawn(move || tools::try_carry_over::start(&cfg, &tree_name));
    }

    // The eviction of sidecar files when the disk fills up; see
    // `tools::sidecars`.
    {
        let cfg = cfg.clone();
        std::thread::spawn(move || sidecars::janitor(&cfg));
    }

    // Limit ourselves to processing 4 requests at the same time.
    static SEMAPHORE: Semaphore = Semaphore::const_new(4);
    // Peephole histories and futures (see `format::peephole_json` and
    // `format::future_json`) are relatively expensive and lower priority than
    // pages, so only one of them is processed at a time, and they wait for this
    // before taking one of the above.
    static PEEPHOLE_SEMAPHORE: Semaphore = Semaphore::const_new(1);

    // (Elsewhere with WEB_SERVER_ADDR, ex: beside a production server's on a
    // development machine.)
    let addr: SocketAddr = env::var("WEB_SERVER_ADDR")
        .unwrap_or_else(|_| "0.0.0.0:8001".to_string())
        .parse()
        .unwrap();
    // (Waiting for it if the previous one still has it; see `listen`.)
    let server = tools::listen::bind_waiting(&addr.to_string()).await;
    println!("Listening on http://{addr}");
    loop {
        let (stream, _) = server.accept().await.unwrap();
        let io = TokioIo::new(stream);

        let cfg = cfg.clone();
        tokio::spawn(async move {
            let handler = async |req: http::Request<_>| {
                // (Content-Security-Policy violation reports, at most 64 KiB
                // each, as nginx's.)
                if req.method() == Method::POST && req.uri().path() == "/csp-report" {
                    if let Some(body) = read_body(req.into_body(), 64 << 10).await
                        && let Some(path) = env::var_os("CSP_REPORT_LOG")
                    {
                        let _ = tokio::task::spawn_blocking(move || {
                            append_csp_report(
                                Path::new(&path),
                                CSP_REPORT_LOG_LIMIT,
                                body.as_bytes(),
                            )
                        })
                        .await;
                    }
                    return http::Response::builder()
                        .status(StatusCode::NO_CONTENT)
                        .body(String::new());
                }
                // (Only a try push's page takes POSTs, to import it, and the
                // pull request summaries' syncs' (see `tools::spec_prs`), as
                // do the data API's routes for those, crash sets' form (see
                // `tools::crash_sets`), and the next index's web server's
                // restores of try imports (see `tools::try_carry_over`).)
                let post = req.method() == Method::POST
                    && (matches!(
                        req.uri().path().split('/').nth(2),
                        Some("try" | "spec-prs" | "crash-sets" | "try-imports")
                    ) || req.uri().path().ends_with("/api/v1/try-import")
                        || req.uri().path().ends_with("/api/v1/spec-prs-sync")
                        || req.uri().path().ends_with("/api/v1/spec-prs-import"));
                if req.method() != Method::GET && !post {
                    return http::Response::builder()
                        .status(StatusCode::METHOD_NOT_ALLOWED)
                        .body("Invalid method".to_string());
                }

                // Requests from outside wait for their client's tokens, or are
                // turned away, and agents and bots only get some of the
                // permits below; see `tools::admission`.
                let _admitted =
                    match admission::admit_request(req.headers(), req.uri().path()).await {
                        Ok(admitted) => admitted,
                        Err(retry) => {
                            return http::Response::builder()
                                .status(StatusCode::TOO_MANY_REQUESTS)
                                .header(header::CONTENT_TYPE, "text/plain")
                                .header(header::RETRY_AFTER, retry.as_secs().to_string())
                                .body("Too many requests; please slow down.".to_string());
                        }
                    };

                // (A crash set's form's body, which has its API token; see
                // `tools::crash_sets`.  Nothing logs it.  And a web server's
                // inventory of try imports, for the next index's to restore;
                // see `tools::try_carry_over`.)
                let (parts, incoming) = req.into_parts();
                let req = http::Request::from_parts(parts, ());
                let limit = match req.uri().path().contains("/try-imports/") {
                    true => MAX_INVENTORY_BODY,
                    false => MAX_FORM_BODY,
                };
                let body = match post
                    && (req.uri().path().contains("/crash-sets/")
                        || req.uri().path().contains("/try-imports/"))
                {
                    true => match read_body(incoming, limit).await {
                        Some(body) => body,
                        None => {
                            return http::Response::builder()
                                .status(StatusCode::PAYLOAD_TOO_LARGE)
                                .body("Too much".to_string());
                        }
                    },
                    false => String::new(),
                };
                let client = admission::client_key(
                    req.headers()
                        .get("fastly-client-ip")
                        .and_then(|value| value.to_str().ok()),
                    req.headers()
                        .get("x-forwarded-for")
                        .and_then(|value| value.to_str().ok()),
                );
                let response = {
                    let low_priority = {
                        let path = req.uri().path();
                        ["/peephole/", "/future/", "/before/"]
                            .iter()
                            .any(|kind| path.contains(kind))
                    };
                    let _peephole_permit = if low_priority {
                        Some(PEEPHOLE_SEMAPHORE.acquire().await.unwrap())
                    } else {
                        None
                    };
                    let _permit = SEMAPHORE.acquire().await.unwrap();
                    let cfg = cfg.clone();
                    match tokio::task::spawn_blocking(move || {
                        let path = req.uri().path();
                        let query = req.uri().query().unwrap_or("");
                        let origin = request_origin(req.headers());
                        let response = handle(
                            &cfg,
                            WebRequest {
                                path,
                                query,
                                post,
                                body: &body,
                                client,
                                origin,
                            },
                        );
                        let written =
                            !post && query.is_empty() && write_page_sidecar(&cfg, path, &response);
                        (response, written)
                    })
                    .await
                    {
                        Ok(response) => response,

                        Err(join_err) if join_err.is_panic() => {
                            eprintln!("Request handler panicked: {:?}", join_err);
                            (
                                WebResponse::internal_error("Internal server error".to_owned()),
                                false,
                            )
                        }

                        Err(join_err) => {
                            eprintln!(
                                "Request handler task failed or was cancelled: {:?}",
                                join_err
                            );
                            (
                                WebResponse::internal_error("Internal server error".to_owned()),
                                false,
                            )
                        }
                    }
                };
                let (response, written_as_sidecar) = response;

                let mut builder = http::Response::builder()
                    .status(response.status)
                    .header(header::CONTENT_TYPE, response.content_type);

                if let Some(loc) = response.redirect_location {
                    builder = builder.header(header::LOCATION, loc);
                }
                if response.no_store {
                    builder = builder
                        .header(header::CACHE_CONTROL, "no-store")
                        .header("X-Accel-Expires", "0");
                }
                if response.shared {
                    builder = builder.header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*");
                }
                // (nginx serves the page's sidecar file from now on.)
                if written_as_sidecar {
                    builder = builder.header("X-Accel-Expires", "0");
                }

                builder.body(response.output)
            };

            if let Err(err) = http1::Builder::new()
                .serve_connection(io, service_fn(handler))
                .await
            {
                println!("Error serving connection: {:?}", err);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reports are appended, a line each, until the log has the limit's bytes.
    #[test]
    fn test_append_csp_report() {
        let path = env::temp_dir().join(format!("csp-reports-test-{}.log", std::process::id()));
        let _ = std::fs::remove_file(&path);
        assert!(append_csp_report(&path, 100, b"{\"a\":\n1}"));
        let log = std::fs::read_to_string(&path).unwrap();
        assert!(log.ends_with(" {\"a\": 1}\n"), "{}", log);
        assert_eq!(log.lines().count(), 1);
        while append_csp_report(&path, 100, b"{}") {}
        let size = std::fs::metadata(&path).unwrap().len();
        assert!((100..140).contains(&size), "{}", size);
        let _ = std::fs::remove_file(&path);
    }
}
