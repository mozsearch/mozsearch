#!/usr/bin/env python3
"""UI screenshots: where a tree's documents' elements are, by their ids, in
screenshots a Taskcluster task took (mozscreenshots, with its annotations: a
JSON file beside each screenshot, its documents and its elements' boxes; a
prototype try push's patch, so far), for source listings and diagrams to show
an element in its surroundings (see static/js/ui-screenshots.js).

Usage:
  ui-screenshots.py --task TASK_ID [--bundle BUNDLE] --revision REV
      --url-map URL_MAP (--analysis ANALYSIS_ROOT | --files-root FILES_ROOT)
      --out OUT [--git-root GIT_ROOT] [--cache CACHE]
  ui-screenshots.py --task TASK_ID --make-bundle BUNDLE [--cache CACHE]

- TASK_ID: the task whose artifacts (public/test_info/*.png and *.json) are
  the screenshots and their annotations.
- BUNDLE: a .tar.lz4 of the task's artifacts (their paths, public/test_info/
  ...), a path or a URL, which is read instead of the task's artifacts (which
  try's tasks keep for weeks), ex: searchfox.repositories's copy in S3; and
  which --make-bundle writes (see ui-screenshots-bundle.sh).
- REV: the revision the screenshots are of (the try push's base), for the
  staleness note: the documents' files and those defining their elements
  which changed since then (in GIT_ROOT, at its HEAD).
- URL_MAP: the tree's aliases/url-map.json (chrome:// and resource:// URLs'
  files; an about: page's underlying URL is in its annotation).
- ANALYSIS_ROOT: the analysis, whose markup's (and JS template strings')
  `UI_<id>` definitions say which file defines an element; or FILES_ROOT, the
  sources, whose markup's `id="..."` attributes do (for a prototype without
  an index).  An element without an id (annotations' version 4) is its Fluent
  id's (`l10n:<id>`, see `element_key`), defined where its message is used
  (`FTL_<id>` uses, or `data-l10n-id="..."`/`l10nId: "..."`), but in tests.

Writes OUT/images/<name>.png, OUT/shots.json (each screenshot's size,
configurations, the parts of it which are the screen's, and documents), and
OUT/files/<path>.json for each file defining shown elements: its elements'
screenshots and boxes, by id (the best few: the smallest screenshots, of
distinct configurations).
"""

import argparse
import concurrent.futures
import json
import os
import re
import shutil
import subprocess
import sys
import time
import urllib.error
import urllib.request

QUEUE = "https://firefox-ci-tc.services.mozilla.com/api/queue/v1"
USER_AGENT = "searchfox-cli/0.1"
# The most screenshots an element keeps.
MAX_SHOTS = 4
# The most screenshots a document's view has (ex: preferences.xhtml's
# panes, their sections, and their dialogs: 89).
MAX_VIEW_SHOTS = 96


def fetch(url):
    """URL's body, retried a few times (ex: Taskcluster's occasional 503s)."""
    request = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    for attempt in range(4):
        try:
            with urllib.request.urlopen(request, timeout=120) as response:
                return response.read()
        except (urllib.error.URLError, TimeoutError) as e:
            if attempt == 3 or getattr(e, "code", 500) < 500:
                raise
            time.sleep(5 * (attempt + 1))


def artifacts(task):
    names = []
    token = None
    while True:
        url = f"{QUEUE}/task/{task}/artifacts"
        if token:
            url += f"?continuationToken={token}"
        page = json.loads(fetch(url))
        names.extend(a["name"] for a in page.get("artifacts", []))
        token = page.get("continuationToken")
        if not token:
            return names


def download(task, names, cache):
    """The artifacts' local copies (in CACHE, by their base names)."""
    os.makedirs(cache, exist_ok=True)

    def one(name):
        local = os.path.join(cache, os.path.basename(name))
        if not os.path.exists(local) or os.path.getsize(local) == 0:
            data = fetch(f"{QUEUE}/task/{task}/artifacts/{name}")
            with open(local + ".part", "wb") as f:
                f.write(data)
            os.replace(local + ".part", local)
        return local

    with concurrent.futures.ThreadPoolExecutor(8) as pool:
        return dict(zip(names, pool.map(one, names)))


def bundle_artifacts(bundle, cache):
    """A bundle's artifacts (see the usage), extracted in CACHE/bundle, by
    their names: a local .tar.lz4, or a URL's (downloaded to CACHE)."""
    os.makedirs(cache, exist_ok=True)
    if re.match(r"https?://", bundle):
        local = os.path.join(cache, os.path.basename(bundle))
        if not os.path.exists(local):
            data = fetch(bundle)
            with open(local + ".part", "wb") as f:
                f.write(data)
            os.replace(local + ".part", local)
        bundle = local
    root = os.path.join(cache, "bundle")
    shutil.rmtree(root, ignore_errors=True)
    os.makedirs(root)
    subprocess.run(["tar", "-I", "lz4", "-xf", bundle, "-C", root], check=True)
    found = {}
    for dirpath, _, filenames in os.walk(root):
        for name in filenames:
            path = os.path.join(dirpath, name)
            found[os.path.relpath(path, root)] = path
    return found


def make_bundle(task, out, cache):
    """A bundle of the task's screenshots and annotations (see the usage)."""
    names = [
        n
        for n in artifacts(task)
        if n.startswith("public/test_info/") and n.endswith((".png", ".json"))
    ]
    local = download(task, names, cache)
    root = os.path.join(cache, "bundle-out")
    shutil.rmtree(root, ignore_errors=True)
    for name, path in local.items():
        dest = os.path.join(root, name)
        os.makedirs(os.path.dirname(dest), exist_ok=True)
        os.link(path, dest)
    subprocess.run(
        ["tar", "-I", "lz4", "-cf", os.path.abspath(out), "-C", root, "public"], check=True
    )
    shutil.rmtree(root)
    print(f"ui-screenshots: bundled {len(names)} artifacts of task {task} in {out}")


def at_escape(text):
    return re.sub(r"[^A-Za-z0-9_/]", lambda m: "@{:02X}".format(ord(m.group(0))), text)


def url_files(url_map_path):
    with open(url_map_path) as f:
        url_map = json.load(f)

    def file_of(url):
        url = url.split("#")[0].split("?")[0]
        # (An about: page's underlying URL is its channel's, a jar: URL into
        # an omni.ja, ex: browser/omni.ja!/chrome/browser/content/..., whose
        # resource: URL the URL map has.)
        candidates = [url]
        if url.startswith("jar:") and "omni.ja!/" in url:
            inner = url.split("omni.ja!/", 1)[1]
            app = "/browser/omni.ja!/" in url
            candidates = [f"resource:///{inner}" if app else f"resource://gre/{inner}"]
        for candidate in candidates:
            for item in url_map.get("URL_" + at_escape(candidate), []):
                pretty = item.get("pretty", "")
                if pretty.startswith("file "):
                    return pretty[5:]
        return None

    return file_of


UI_DEF = re.compile(r'"sym":"UI_([^"]+)"')
FTL_USE = re.compile(r'"sym":"FTL_([^"]+)"')
LOC = re.compile(r'"loc":"0*(\d+):')
TEST_DIRS = re.compile(r"(^|/)tests?/")


def element_key(el):
    """An annotation's element's key: its id, or, without one, its Fluent
    id's (`l10n:<id>`), or None."""
    if el.get("id"):
        return el["id"]
    if el.get("l10n"):
        return "l10n:" + el["l10n"]
    return None


def analysis_definers(root):
    """Each element id's defining files, by the analysis's `UI_` definitions,
    and each Fluent id's (`l10n:<id>`), by its message's uses (markup's
    `data-l10n-id`, JS's `l10nId`s), but tests'."""
    definers = {}
    for dirpath, _, filenames in os.walk(root):
        for name in filenames:
            if not name.endswith((".xhtml", ".html", ".xul", ".js", ".mjs")):
                continue
            path = os.path.join(dirpath, name)
            rel = os.path.relpath(path, root)
            test = TEST_DIRS.search(rel)
            try:
                with open(path, errors="replace") as f:
                    for line in f:
                        if '"target"' not in line:
                            continue
                        m = None
                        if '"kind":"def"' in line and '"sym":"UI_' in line:
                            m = UI_DEF.search(line)
                            key = m and m.group(1)
                        elif not test and '"kind":"use"' in line and '"sym":"FTL_' in line:
                            m = FTL_USE.search(line)
                            key = m and "l10n:" + m.group(1)
                        if m:
                            loc = LOC.search(line)
                            definers.setdefault(key, set()).add(
                                (rel, int(loc.group(1)) if loc else 0)
                            )
            except OSError:
                pass
    return definers


ID_ATTR = re.compile(r'\bid\s*=\s*"([A-Za-z_][-A-Za-z0-9_:.]*)"')
L10N_ATTR = re.compile(r'\b(?:data-l10n-id\s*=\s*|l10nId:\s*)"([-A-Za-z0-9_.]+)"')


def source_definers(files_root, ids):
    """Each id's defining files, by markup's (and JS template strings')
    `id="..."` attributes (but those in tests)."""
    definers = {}
    wanted = set(ids)
    for top in ("browser", "toolkit", "devtools", "security/manager", "services"):
        for dirpath, dirnames, filenames in os.walk(os.path.join(files_root, top)):
            dirnames[:] = [
                d for d in dirnames if d not in ("test", "tests", "node_modules", "vendor")
            ]
            for name in filenames:
                if not name.endswith((".xhtml", ".html", ".xul", ".mjs", ".js")):
                    continue
                path = os.path.join(dirpath, name)
                try:
                    with open(path, errors="replace") as f:
                        text = f.read()
                except OSError:
                    continue
                for key, m in [(m.group(1), m) for m in ID_ATTR.finditer(text)] + [
                    ("l10n:" + m.group(1), m) for m in L10N_ATTR.finditer(text)
                ]:
                    if key in wanted:
                        definers.setdefault(key, set()).add(
                            (os.path.relpath(path, files_root), text.count("\n", 0, m.start()) + 1)
                        )
    return definers


# The pixels around an element its crop shows (see ui-screenshots.js's
# `crop`).
CROP_PAD = 64


def coverage(rect, size, regions):
    """How much of an element's crop (its box, with `CROP_PAD` pixels around
    it, in the image) the screen's parts of the image are (the rest is
    hotpink), roughly (overlapping regions count twice)."""
    x, y, w, h = rect
    cx, cy = max(0, x - CROP_PAD), max(0, y - CROP_PAD)
    cw = min(size[0], x + w + CROP_PAD) - cx
    ch = min(size[1], y + h + CROP_PAD) - cy
    if cw <= 0 or ch <= 0:
        return 0
    covered = 0
    for rx, ry, rw, rh in regions:
        ix = max(0, min(cx + cw, rx + rw) - max(cx, rx))
        iy = max(0, min(cy + ch, ry + rh) - max(cy, ry))
        covered += ix * iy
    return min(1, covered / (cw * ch))


def shown(rect, size, regions):
    """How much of an element's box is in the image's screen parts (not past
    its edges, ex: a pane's element below the fold, nor in hotpink)."""
    x, y, w, h = rect
    if w <= 0 or h <= 0:
        return 0
    inside = 0
    for rx, ry, rw, rh in regions or [[0, 0, size[0], size[1]]]:
        rx2, ry2 = min(rx + rw, size[0]), min(ry + rh, size[1])
        ix = max(0, min(x + w, rx2) - max(x, rx, 0))
        iy = max(0, min(y + h, ry2) - max(y, ry, 0))
        inside += ix * iy
    return min(1, inside / (w * h))


# An element less shown than this isn't in a screenshot (ex: the privacy
# pane's "Clear Data..." button, whose top 11 pixels are at its bottom).
MIN_SHOWN = 0.5


POPUP_TAGS = ("panel", "menupopup", "popup", "tooltip")


def center_in(rect, box):
    cx, cy = rect[0] + rect[2] / 2, rect[1] + rect[3] / 2
    return box[0] <= cx < box[0] + box[2] and box[1] <= cy < box[1] + box[3]


def uncovered_elements(note):
    """A version 1 annotation's elements which nothing covers (version 2's
    leave out those its hit tests find covered): not the test harness's
    window's (behind the browser's); not under an open popup they aren't in;
    and, outside of popups, not under a later document (a frame's: its
    elements' union, ex: an in-content dialog over its page's elements, or a
    page over its window's boxes around it), the annotations' documents being
    in their frames' order, outer first."""
    docs = note.get("documents", [])
    elements = [
        el
        for el in note.get("elements", [])
        if not (el.get("doc") is not None and el["doc"] < len(docs)
                and str(docs[el["doc"]].get("url", "")).startswith("chrome://mochikit/"))
    ]
    popups = {
        el["id"]: el["rect"]
        for el in elements
        if el.get("tag") in POPUP_TAGS and not el.get("popup")
    }
    unions = {}
    for el in elements:
        if el.get("popup") or el["id"] in popups:
            continue
        x, y, w, h = el["rect"]
        u = unions.get(el["doc"])
        unions[el["doc"]] = (
            [x, y, x + w, y + h]
            if u is None
            else [min(u[0], x), min(u[1], y), max(u[2], x + w), max(u[3], y + h)]
        )
    frames = {d: [u[0], u[1], u[2] - u[0], u[3] - u[1]] for d, u in unions.items() if d}
    kept = []
    for el in elements:
        own_popup = el.get("popup") or (el["id"] if el["id"] in popups else None)
        if any(pid != own_popup and center_in(el["rect"], box) for pid, box in popups.items()):
            continue
        if not own_popup and any(
            d > el["doc"] and center_in(el["rect"], box) for d, box in frames.items()
        ):
            continue
        kept.append(el)
    return kept


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--task", required=True)
    parser.add_argument("--bundle")
    parser.add_argument("--make-bundle")
    parser.add_argument("--revision")
    parser.add_argument("--url-map")
    parser.add_argument("--analysis")
    parser.add_argument("--files-root")
    parser.add_argument("--out")
    parser.add_argument("--git-root")
    parser.add_argument("--cache")
    args = parser.parse_args()

    if args.make_bundle:
        make_bundle(args.task, args.make_bundle, args.cache or args.make_bundle + ".cache")
        return
    if not (args.revision and args.url_map and args.out):
        parser.error("--revision, --url-map and --out are required")

    cache = args.cache or os.path.join(args.out, "cache")
    # (The artifacts: a bundle's, or the task's, downloaded as needed.)
    if args.bundle:
        extracted = bundle_artifacts(args.bundle, cache)
        names = sorted(extracted)

        def fetch_artifacts(_task, wanted, _cache):
            return {name: extracted[name] for name in wanted}

    else:
        names = artifacts(args.task)
        fetch_artifacts = download
    names = [
        n for n in names if n.startswith("public/test_info/") and n.endswith((".png", ".json"))
    ]
    jsons = [n for n in names if n.endswith(".json")]
    pngs = {n[: -len(".png")]: n for n in names if n.endswith(".png")}
    local = fetch_artifacts(args.task, [n for n in jsons if n[: -len(".json")] in pngs], cache)
    file_of = url_files(args.url_map)

    images = os.path.join(args.out, "images")
    os.makedirs(images, exist_ok=True)
    shots = {}
    # (id -> [(area, shot name, rect, document path)])
    candidates = {}
    by_shot = {}
    documents_shown = set()
    for name, path in sorted(local.items()):
        with open(path) as f:
            note = json.load(f)
        if note.get("version") not in (1, 2, 3, 4):
            continue
        if note["version"] == 1:
            note["elements"] = uncovered_elements(note)
        base = os.path.basename(name)[: -len(".json")]
        png = pngs[name[: -len(".json")]]
        docs = []
        for doc in note.get("documents", []):
            file = file_of(doc.get("src") or doc["url"]) if doc.get("url") else None
            docs.append({"url": doc.get("url"), "path": file})
            if file:
                documents_shown.add(file)
        size = note.get("size", [0, 0])
        shots[base] = {
            "image": f"images/{base}.png",
            "png": png,
            "size": size,
            "combo": note.get("combo", []),
            "regions": note.get("regions", []),
            "documents": docs,
        }
        area = size[0] * size[1]
        regions = note.get("regions", [])
        # (Elements with ids, or Fluent ids; see `element_key`.)
        by_shot[base] = [
            el
            for el in note.get("elements", [])
            if element_key(el) and shown(el["rect"], size, regions) >= MIN_SHOWN
        ]
        for el in by_shot[base]:
            doc = docs[el["doc"]] if el.get("doc") is not None and el["doc"] < len(docs) else {}
            candidates.setdefault(element_key(el), []).append(
                (
                    # (Wholly shown first, then the crops most the screen's,
                    # then the smallest.)
                    -round(shown(el["rect"], size, regions), 1),
                    -round(coverage(el["rect"], size, regions), 1),
                    area,
                    base,
                    el["rect"],
                    doc.get("path"),
                    el.get("popup"),
                    el.get("tag"),
                )
            )

    # With both, the analysis's definitions and, for ids it lacks, the
    # sources' (ex: a partial analysis, a prototype's).
    definers = analysis_definers(args.analysis) if args.analysis else {}
    if args.files_root:
        for element_id, defs in source_definers(
            args.files_root, set(candidates) - set(definers)
        ).items():
            definers[element_id] = defs

    # The best few screenshots of each element: the smallest, one of each
    # configuration set.
    used = set()
    files = {}
    for element_id, cands in candidates.items():
        # (The screenshots showing it whole, whose crops around it are most
        # the screen's, not hotpink, then the smallest.)
        cands.sort(key=lambda c: c[:4])
        chosen, combos = [], set()
        for _, _, area, base, rect, doc_path, popup, tag in cands:
            combo = tuple(shots[base]["combo"][:1])
            if combo in combos and len(cands) > MAX_SHOTS:
                continue
            combos.add(combo)
            chosen.append({"shot": base, "rect": rect, "doc": doc_path, "popup": popup, "tag": tag})
            used.add(base)
            if len(chosen) >= MAX_SHOTS:
                break
        for file, _ in definers.get(element_id, ()):
            files.setdefault(file, {})[element_id] = chosen

    # Each document's view's screenshots (the smallest few of distinct
    # configurations, which show it), with all of their elements.
    views = {}
    for base in sorted(shots, key=lambda b: (shots[b]["size"][0] * shots[b]["size"][1], b)):
        for doc in {d["path"] for d in shots[base]["documents"] if d["path"]}:
            view = views.setdefault(doc, [])
            combos = {tuple(shots[b]["combo"]) for b in view}
            if len(view) < MAX_VIEW_SHOTS and tuple(shots[base]["combo"]) not in combos:
                view.append(base)
                used.add(base)

    # (The screenshots elements use, copied from the cache.)
    to_fetch = [shots[b]["png"] for b in used]
    fetched = fetch_artifacts(args.task, to_fetch, cache)
    for base in used:
        dest = os.path.join(images, base + ".png")
        if not os.path.exists(dest):
            try:
                os.link(fetched[shots[base]["png"]], dest)
            except OSError:
                shutil.copyfile(fetched[shots[base]["png"]], dest)
    shots = {b: {k: v for k, v in s.items() if k != "png"} for b, s in shots.items() if b in used}

    meta = {"task": args.task, "revision": args.revision}
    with open(os.path.join(args.out, "shots.json"), "w") as f:
        json.dump({"meta": meta, "shots": shots}, f)
    for file, elements in files.items():
        out = os.path.join(args.out, "files", file + ".json")
        os.makedirs(os.path.dirname(out), exist_ok=True)
        with open(out, "w") as f:
            json.dump(
                {
                    "meta": meta,
                    "shots": {
                        b: shots[b]
                        for b in sorted({c["shot"] for cs in elements.values() for c in cs})
                    },
                    "elements": elements,
                },
                f,
            )
    # (The elements' defining files, by id, for diagrams' elements.)
    with open(os.path.join(args.out, "ids.json"), "w") as f:
        json.dump(
            {
                element_id: sorted(file for file, _ in definers[element_id])[0]
                for element_id in candidates
                if definers.get(element_id) and not element_id.startswith("l10n:")
            },
            f,
        )
    for doc, bases in views.items():
        out = os.path.join(args.out, "documents", doc + ".json")
        os.makedirs(os.path.dirname(out), exist_ok=True)
        with open(out, "w") as f:
            json.dump(
                {
                    "meta": meta,
                    # (In the configurations' order.)
                    "shots": {b: shots[b] for b in sorted(bases)},
                    "elements": {
                        b: [
                            {
                                k: v
                                for k, v in {
                                    "id": el.get("id"),
                                    "l10n": el.get("l10n"),
                                    "anchor": el.get("anchor"),
                                    "path": el.get("path"),
                                    "rect": el["rect"],
                                    "tag": el.get("tag"),
                                    "popup": el.get("popup"),
                                    "defs": sorted(definers.get(element_key(el), ()))[:4],
                                }.items()
                                if v is not None
                            }
                            for el in by_shot[b]
                        ]
                        for b in bases
                    },
                },
                f,
            )
    print(
        f"ui-screenshots: {len(views)} documents' views; "
        f"{len(shots)} screenshots of {len(candidates)} elements "
        f"({sum(len(e) for e in files.values())} in {len(files)} files defining them)"
    )

    # Staleness: the shown documents' files and their elements' defining
    # files which changed since the screenshots' revision.
    if args.git_root:
        watched = sorted(documents_shown | set(files))
        try:
            changed = subprocess.run(
                ["git", "-C", args.git_root, "diff", "--name-only", args.revision, "HEAD", "--"]
                + watched,
                check=True,
                capture_output=True,
                text=True,
            ).stdout.split()
        except subprocess.CalledProcessError as e:
            print(f"WARNING: ui-screenshots: couldn't compare with {args.revision}: {e.stderr.strip()}")
            changed = []
        # (A note, not a warning: the files change often enough that it
        # would be in every run's warnings; see ui-screenshots-bundle.sh for
        # refreshing the screenshots.)
        if changed:
            print(
                f"ui-screenshots: note: {len(changed)} of the screenshots' {len(watched)} "
                f"files changed since their revision {args.revision[:12]}, so they may show "
                f"an older UI (a new try push of mozscreenshots would update them):"
            )
            for path in changed[:40]:
                print(f"  {path}")


if __name__ == "__main__":
    main()
