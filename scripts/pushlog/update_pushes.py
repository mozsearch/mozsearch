#!/usr/bin/env python3
"""Write a pushes file: each git revision's first push, in either era, for the
mozsearch tools' commit index (`build-commit-index --pushes`; see
`commit_index::UpdateOptions::pushes`), whose explore pages and landed
stacks' reviews say which push their commits landed in, with what else (ex:
other bugs' patches landed with them), and review a push's commits
(`/{tree}/explore/push/{repo}-{id}`).

Usage: update_pushes.py HG_PUSHES CACHE_DIR OUT [--repo REPO...]
                        [--base URL] [--min-interval SECONDS] [--offline]

- HG_PUSHES is the hg era's push dates file (derive_push_dates.py's:
  `GIT_REV<TAB>HG_REV<TAB>PUSHED<TAB>REPO<TAB>PUSH_ID` lines), whose pushes
  are hg's, up to the git migration's cutover.
- The git era's pushes are hg.mozilla.org's too: since the migration, hg is a
  mirror whose pushes replicate git's landings, and its json-pushes command
  (version 2) gives each push's git commits (`git_changesets`, beside its hg
  `changesets`), and who pushed (the lander).  For each REPO (default:
  integration/autoland and mozilla-central), the pushes after the last one
  HG_PUSHES or CACHE_DIR has are fetched, 1,000 at a time, and appended to
  CACHE_DIR's `{repo}.jsonl` (one push per line), so that a later run only
  fetches newer ones.
- OUT has `GIT_REV<TAB>HG_REV<TAB>PUSHED<TAB>REPO<TAB>PUSH_ID<TAB>USER` lines,
  sorted by git revision: HG_PUSHES's (without a USER) and each other git
  revision's first push (the earliest; ex: its autoland push, rather than its
  merge into mozilla-central).

Failing to fetch (ex: no network, or hg.mozilla.org's WAF answering 429, after
waiting out its cool-off once) only means fewer pushes: OUT is written from
what HG_PUSHES and CACHE_DIR have, so that indexing goes on.
"""

import argparse
import json
import os
import random
import sys
import time
import urllib.error
import urllib.request

BASE = "https://hg-edge.mozilla.org"
USER_AGENT = "searchfox-pushlog/1.0 (+https://github.com/mozsearch/mozsearch)"
CHUNK = 1000
COOL_OFF = 600
DEFAULT_REPOS = ["integration/autoland", "mozilla-central"]


def log(message):
    stamp = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    print(f"{stamp} update_pushes: {message}", file=sys.stderr, flush=True)


def iso(seconds):
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(seconds))


def cache_path(cache_dir, repo):
    return os.path.join(cache_dir, repo.replace("/", "_") + ".jsonl")


def read_cache(path):
    """The cached pushes (dicts with `id`, `date`, `user`, `git`, `hg`), in
    order.  A last line cut short (ex: a killed run's) is left out."""
    pushes = []
    if os.path.exists(path):
        with open(path) as f:
            for line in f:
                try:
                    pushes.append(json.loads(line))
                except ValueError:
                    break
    return pushes


class Fetcher:
    def __init__(self, base, min_interval):
        self.base = base
        self.min_interval = min_interval
        self.last = 0.0
        self.cooled_off = False

    def get(self, repo, start, end):
        """The pushes with IDs in (start, end] and the repo's last push ID, or
        None if fetching failed."""
        url = f"{self.base}/{repo}/json-pushes?version=2&startID={start}&endID={end}"
        while True:
            wait = self.last + self.min_interval - time.time()
            if wait > 0:
                time.sleep(wait)
            self.last = time.time()
            request = urllib.request.Request(
                url, headers={"User-Agent": USER_AGENT, "Accept": "application/json"}
            )
            try:
                with urllib.request.urlopen(request, timeout=120) as response:
                    data = json.loads(response.read())
                return data.get("pushes", {}), data.get("lastpushid", start)
            except urllib.error.HTTPError as e:
                # (Its WAF's rate limit: wait out its cool-off once, then go on
                # more slowly; a second one gives up.)
                if e.code == 429 and not self.cooled_off:
                    self.cooled_off = True
                    retry_after = e.headers.get("Retry-After", "")
                    wait = max(COOL_OFF, int(retry_after) if retry_after.isdigit() else 0)
                    wait += random.randint(30, 90)
                    self.min_interval = max(self.min_interval * 2, 4.0)
                    log(f"429 for {url}; waiting {wait} s")
                    time.sleep(wait)
                    continue
                log(f"{url}: HTTP {e.code}; using the pushes already known")
                return None
            except (OSError, ValueError) as e:
                log(f"{url}: {e}; using the pushes already known")
                return None


def fetch_new(fetcher, repo, cache_dir, after):
    """Append `repo`'s pushes after push ID `after` (or the cache's last) to
    its cache, and return all of the cache's."""
    path = cache_path(cache_dir, repo)
    pushes = read_cache(path)
    start = max([after] + [p["id"] for p in pushes])
    fetched = 0
    with open(path, "a") as out:
        while True:
            answer = fetcher.get(repo, start, start + CHUNK)
            if answer is None:
                break
            chunk, last = answer
            for key in sorted(chunk, key=int):
                push = chunk[key]
                record = {
                    "id": int(key),
                    "date": push.get("date", 0),
                    "user": push.get("user", ""),
                    "git": push.get("git_changesets", []),
                    "hg": push.get("changesets", []),
                }
                out.write(json.dumps(record, separators=(",", ":")) + "\n")
                pushes.append(record)
                fetched += 1
            out.flush()
            start += CHUNK
            if start >= last:
                break
    log(f"{repo}: {fetched} new pushes, {len(pushes)} cached since push {after}")
    return pushes


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("hg_pushes")
    parser.add_argument("cache_dir")
    parser.add_argument("out")
    parser.add_argument("--repo", action="append", dest="repos")
    parser.add_argument("--base", default=BASE)
    parser.add_argument("--min-interval", type=float, default=1.0)
    parser.add_argument("--offline", action="store_true",
                        help="only use the cache (ex: for tests)")
    args = parser.parse_args()
    repos = args.repos or DEFAULT_REPOS
    os.makedirs(args.cache_dir, exist_ok=True)

    # The hg era's pushes, as they are, and each repo's last push there.
    lines = {}
    last_hg_push = {repo: 0 for repo in repos}
    if os.path.exists(args.hg_pushes):
        with open(args.hg_pushes) as f:
            for line in f:
                fields = line.rstrip("\n").split("\t")
                if len(fields) < 5:
                    continue
                lines[fields[0]] = (fields[2], fields[3], fields[4], fields[1], "")
                if fields[3] in last_hg_push and fields[4].isdigit():
                    last_hg_push[fields[3]] = max(last_hg_push[fields[3]], int(fields[4]))
    else:
        log(f"{args.hg_pushes} doesn't exist; only the fetched pushes")
    hg_era = len(lines)

    # The git era's, each git revision's earliest push (by date, and then by
    # the order of `repos`, ex: autoland's before mozilla-central's).
    rank = {repo: i for i, repo in enumerate(repos)}
    order = lambda line: (line[0], rank.get(line[1], -1))
    fetcher = Fetcher(args.base, args.min_interval)
    for repo in repos:
        pushes = (read_cache(cache_path(args.cache_dir, repo)) if args.offline
                  else fetch_new(fetcher, repo, args.cache_dir, last_hg_push[repo]))
        for push in pushes:
            if push["id"] <= last_hg_push[repo]:
                continue
            hgs = push["hg"] if len(push["hg"]) == len(push["git"]) else [""] * len(push["git"])
            for git_rev, hg_rev in zip(push["git"], hgs):
                line = (iso(push["date"]), repo, str(push["id"]), hg_rev, push["user"])
                known = lines.get(git_rev)
                if known is None or order(line) < order(known):
                    lines[git_rev] = line

    tmp = args.out + ".tmp"
    with open(tmp, "w") as out:
        for git_rev in sorted(lines):
            pushed, repo, push_id, hg_rev, user = lines[git_rev]
            out.write(f"{git_rev}\t{hg_rev}\t{pushed}\t{repo}\t{push_id}\t{user}\n")
    os.replace(tmp, args.out)
    log(f"wrote {len(lines)} revisions' pushes ({hg_era} of the hg era's) to {args.out}")


if __name__ == "__main__":
    main()
