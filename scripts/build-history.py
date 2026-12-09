#!/usr/bin/env python3
"""Build or update the token-centric history ("hyperblame", bug 1517978) of a
source repo: run build-syntax-token-tree and build-timeline-tree in chunks of
revisions, keeping the history repos fast to read as they go.

The timeline runs alongside the syntax (unless --no-pipeline is passed): after
each syntax chunk, the timeline processes the revisions the syntax has
processed so far while the syntax goes on to its next chunk.  (The timeline
tool processes the syntax commits it hasn't processed from the syntax repo's
branch, which only moves when a syntax chunk finishes.)  Each tool is mostly
limited by a single git fast-import process, so this nearly halves the time,
at the cost of both tools' memory at once.

Each run of a tool leaves a pack in its repo, and build-timeline-tree also
leaves a pack per merge (it has git fast-import checkpoint so that it can read
the merge's parents from disk), so a single run over a long history (ex: all
of firefox-main, which has 28k merges) would leave tens of thousands of packs:
looking up an object means looking in each pack (on a firefox window, ~900
packs made the timeline 9% slower than one), and each pack is an open file
while it's being read.  So after each chunk, the repo is repacked in the
background while the next chunk runs, and the packs which those repacks wrote
are rolled up once there are enough of them, beside the repacks (see
`PackMaintenance`).  But
git fast-import keeps its packs (with .keep files) until it exits, so a
chunk's own packs can't be repacked until it ends, and build-timeline-tree
ends a chunk early after MAX_CHECKPOINTS checkpoints or MAX_WRITTEN_BYTES of
blobs.  A chunk waits to start while the repacks are behind (see
MAX_FAST_IMPORT_PACKS and MAX_CHUNKS_BEHIND), so that the tools run at most a
chunk ahead of them, however fast they are.  Chunking also
bounds how much state each git fast-import process accumulates (ex: its table
of every file name it has seen, which makes loading trees slower as it grows).
The tools resume from their source mapping notes, so a chunk is just a run
with COMMIT_LIMIT.

HISTORY_ROOT must contain the syntax/ and timeline/ repos, whose branch is
BLAME_REF (as for the tools; HEAD if unset), and rev-summaries/.  Arguments
after HISTORY_ROOT are passed to build-syntax-token-tree (ex: the history
configuration directory and old revision options).  Other environment
variables (ex: CINNABAR, NOTES_REF) are passed to the tools, except that
COMMIT_LIMIT limits how many revisions each tool processes in total, and the
tools get glibc malloc's transparent huge pages unless GLIBC_TUNABLES is set
(see TOOLS_GLIBC_TUNABLES).

With HISTORY_DETACHED_REPACKS set (as for the web server's try imports; see
scripts/import-try-push.sh), the repacks run in processes of their own, which
the script doesn't wait for before it exits (see `DetachedPackMaintenance`).

Sending this process SIGUSR1 restarts it in place (as the same process, so
whatever is waiting for it keeps waiting): the tools stop after the revision
they're processing (see the tools' `history_stop`), and once they and any
repacks have finished, the script runs itself again with the same arguments,
which resumes from the tools' notes without losing anything.  So a running
reblame can be upgraded by updating the checkout and the tools and sending
SIGUSR1 (see docs/aws.md).  With HISTORY_PAUSE_ON_FAILURE set, a failure (ex:
a tool crashing) makes it wait for SIGUSR1 to restart like that (ex: after
fixing the tool) rather than exiting.  To change environment variables when
restarting (ex: TIMELINE_COMPUTE_THREADS, to give a running reblame's timeline
idle CPUs), write them as NAME=VALUE lines (an empty value unsets one) to
build-history-env-PID in the temporary directory (TMPDIR, or else /tmp)
before sending SIGUSR1; see `Restart`.
"""

import argparse
import collections
import fcntl
import glob
import os
import re
import resource
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import traceback


def log(message):
    # (In UTC, like the tools' log lines.)
    now = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    print(f"build-history: [{now}] {message}", file=sys.stderr, flush=True)


# The exit status of a tool which stopped because we asked it to (the tools'
# `history_stop::STOPPED_EXIT_CODE`).
STOPPED_EXIT_CODE = 75
# The exit status of a tool which ended its run early with revisions left, so
# that we should just run it again (`history_stop::ENDED_EARLY_EXIT_CODE`).
ENDED_EARLY_EXIT_CODE = 76


class Stopped(Exception):
    """A tool stopped, or we didn't start one, because a restart was requested
    (see `Restart`)."""


def process_start_time():
    """When this process started (which running itself again doesn't change),
    as a `time.time()`."""
    with open("/proc/self/stat") as f:
        # The fields after the command name (in parentheses, which it can
        # contain), starting from the third, of which the 22nd is the start
        # time in clock ticks since boot.
        fields = f.read().rsplit(")", 1)[1].split()
    with open("/proc/stat") as f:
        boot = next(int(line.split()[1]) for line in f if line.startswith("btime "))
    return boot + int(fields[19]) / os.sysconf("SC_CLK_TCK")


class Restart:
    """Restarting this script in place on SIGUSR1; see the module docs."""

    def __init__(self):
        # The file that makes the tools stop (their `HISTORY_STOP_FILE`), which
        # is per process so that concurrent runs don't stop each other.
        self.stop_file = os.path.join(tempfile.gettempdir(), f"build-history-stop-{os.getpid()}")
        self._remove_stop_file()
        os.environ["HISTORY_STOP_FILE"] = self.stop_file
        # The file of environment variables to change when restarting, which
        # is also per process, and is read when the script starts (so that a
        # restart of an older version of it reads it too).
        self.env_file = os.path.join(tempfile.gettempdir(), f"build-history-env-{os.getpid()}")
        self._apply_env_file()
        self.requested = threading.Event()
        signal.signal(signal.SIGUSR1, self._request)

    def _remove_stop_file(self):
        try:
            os.remove(self.stop_file)
        except FileNotFoundError:
            pass

    def _apply_env_file(self):
        """Apply and remove the environment variables file, unless it's older
        than this process (and so was left by an earlier one with its pid)."""
        try:
            written = os.stat(self.env_file).st_mtime
            with open(self.env_file) as f:
                lines = f.read().splitlines()
            os.remove(self.env_file)
        except FileNotFoundError:
            return
        if written < process_start_time():
            return
        for line in lines:
            line = line.strip()
            if not line or line.startswith("#"):
                continue
            name, sep, value = line.partition("=")
            if not sep or not name:
                log(f"ignoring {line!r} in {self.env_file} (not NAME=VALUE)")
            elif value:
                log(f"setting {name}={value} (from {self.env_file})")
                os.environ[name] = value
            else:
                log(f"unsetting {name} (from {self.env_file})")
                os.environ.pop(name, None)

    def _request(self, signum, frame):
        if not self.requested.is_set():
            log("restarting (as SIGUSR1 requested) once the tools have stopped")
        with open(self.stop_file, "w"):
            pass
        self.requested.set()

    def check(self):
        if self.requested.is_set():
            raise Stopped()

    def restart(self):
        log("restarting")
        self._remove_stop_file()
        sys.stdout.flush()
        sys.stderr.flush()
        os.execv(sys.executable, [sys.executable, *sys.argv])


# The `Restart` for this process, set by main.
RESTART = None

# The git for the history repos (all the git this runs): the one the tools
# write them with (see `fast_import_git` in tools/src/git_ops.rs), our fork of
# git (see nix/mozsearch/git.nix), which the nix packages install as
# `mozsearch-git`, or else MOZSEARCH_GIT, as for the tools.
MOZSEARCH_GIT = os.environ.get("MOZSEARCH_GIT", "mozsearch-git")


def git_output(repo, *args):
    """The output of a git command, or None if it failed."""
    result = subprocess.run(
        [MOZSEARCH_GIT, "-C", repo, *args],
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
    )
    return result.stdout if result.returncode == 0 else None


def notes_ref(repo, blame_ref):
    """The notes ref in which the tools record the revisions they've processed
    in `repo` (see tools/src/source_mapping.rs): NOTES_REF, or
    refs/notes/mozsearch-source-mapping-<BRANCH>."""
    if os.environ.get("NOTES_REF"):
        return os.environ["NOTES_REF"]
    target = blame_ref
    if blame_ref == "HEAD":
        target = (git_output(repo, "symbolic-ref", "-q", "HEAD") or "HEAD").strip()
    for prefix in ("refs/heads/", "refs/"):
        if target.startswith(prefix):
            target = target[len(prefix) :]
            break
    return f"refs/notes/mozsearch-source-mapping-{target}"


def num_processed(repo, blame_ref):
    """The number of revisions processed into `repo`, which each have a note.
    (The branch doesn't have them all, since it points at the last commit
    written, which can be on a side branch.)"""
    notes = git_output(repo, "ls-tree", "-r", "--name-only", notes_ref(repo, blame_ref))
    return len(notes.splitlines()) if notes else 0


# The threads a background repack's delta search uses, leaving most of the
# CPUs to the tools.
REPACK_THREADS = 8
# How many checkpoints build-timeline-tree does before ending a chunk early
# (its MAX_CHECKPOINTS), since each writes one of those packs, and it
# checkpoints before most merges.  (In the full firefox reblame, 25 minutes
# into a chunk of the 2010 merges, 600 packs had its merge threads mostly
# waiting for each other to look up objects in each of them, and a 10,000
# revision chunk of 2008 left ~735.)
MAX_CHECKPOINTS = 150
# How many bytes of blobs build-timeline-tree gives git fast-import before
# ending a chunk early (its MAX_WRITTEN_BYTES), since it rewrites whole
# journals: the full firefox reblame's 10,000 revision chunks of 2020 each left
# ~350 GiB of packs, which took ~19 minutes to repack, so with the chunk's
# packs over MAX_FAST_IMPORT_BACKLOG, each chunk waited that long.  This much
# repacks in ~5 minutes, while the next chunk runs.
MAX_WRITTEN_BYTES = 96 << 30
# Background repacks leave the packs of at least this size which earlier
# repacks wrote alone, so that none takes long: rolling a firefox timeline's
# 28, 30 and 9 GB packs into one took 51 minutes, during which the chunks'
# packs piled up, since we then ran one repack at a time.  (Not git
# fast-import's, which can be as big, but aren't deltified or very
# compressed.)  So the repos accumulate packs of this size or so until they're
# fully repacked (see `PackMaintenance`).
KEEP_PACK_BYTES = 8 << 30
# Background repacks roll up the packs which earlier repacks wrote (but those of
# KEEP_PACK_BYTES or more) only once there are this many of them, and then the
# oldest this many, into one.  A roll-up walks the trees of every commit in the
# packs it combines, single-threaded (for git's delta search; see
# `_combine_packs`), and a roll-up's pack under KEEP_PACK_BYTES is rolled up
# again later, its commits walked again: the 2026-12-02 firefox reblame, which
# rolled them up after each repack of git fast-import's packs (with git repack
# --geometric=2), spent a quarter of its timeline's 20 hours waiting for its
# repacks, the instance 97% idle meanwhile, and its last roll-up took 34
# minutes, as long as the repack of the last 233 GiB of git fast-import packs
# (3 chunks' worth) after it.  (This many packs doesn't make the tools any
# slower: on a firefox window, ~900 packs made the timeline 9% slower than
# one.)  Roll-ups run beside the repacks of git fast-import's packs (see
# `PackMaintenance`): in the 2026-12-09 firefox reblame, where a roll-up ran
# after a repack, in turn, its timeline's roll-ups of 8 packs (3-10 GiB) took
# 4-18 minutes each, 2.8 h of its first 9, during which the chunks' packs
# piled up past MAX_FAST_IMPORT_PACKS (445 by 13:46), so that 1.7 of its 2.8
# h of waiting for repacks were during roll-ups.  HISTORY_ROLLUP_PACKS can
# change it.
ROLLUP_PACKS = 8
# Before a chunk starts, we wait for the repacks while a repo has more than
# this many bytes of git fast-import's packs which no repack has combined yet.
# (In the full firefox reblame, whose timeline wrote ~6 GiB of them a minute
# once its git fast-import stored blobs uncompressed, a repack which took 3
# hours let 1.25 TB of them pile up, filling the disk to 94%.)  Its chunks of
# 2021 each write 96 GiB (MAX_WRITTEN_BYTES) in ~6.5 minutes, and a repack of
# the ~186 GiB they'd left took ~11 minutes, so the backlog reaches ~2 repacks'
# worth (counting the packs being repacked, which stay until it ends): with 256
# GiB, chunks spent 21% of 10 hours waiting for repacks.
MAX_FAST_IMPORT_BACKLOG = 512 << 30
# Before a chunk starts, we also wait while a repo has more than this many of
# git fast-import's packs which no repack has combined yet, or while they
# include the packs of more than MAX_CHUNKS_BEHIND earlier chunks, so that the
# repacks can't fall far behind the tools.  In the 2026-11-07 firefox reblame
# (whose timeline ran a third faster than the 2026-10-25 one's), they fell
# behind its first chunks (a repack of 2 chunks' packs took 15 minutes, during
# which 8 more chunks ended), and from there each repack had more to combine
# (repacks of 5, 1,688 and 4,415 packs took 30 minutes, 2h16m and hours more,
# as each walks the trees of every commit in its packs), while each object
# lookup looked through all of their packs (7,607 by then): its timeline
# slowed from 3,300 revisions a minute to 410.  With these, the tools run at
# most a chunk ahead of the repacks (as the 2026-10-25 reblame's repacks
# kept up), however fast they are.  (HISTORY_MAX_FAST_IMPORT_PACKS and
# HISTORY_MAX_CHUNKS_BEHIND can change them, ex: for a restart; see
# `Restart`.)
MAX_FAST_IMPORT_PACKS = 300
MAX_CHUNKS_BEHIND = 2
# The most of git fast-import's packs which one repack combines, the oldest
# first, so that none takes long even when many are waiting (ex: after a
# restart, or with the limits above raised), as the next repacks combine the
# rest (each walking only its own commits' trees, as the older packs are
# repacked by then).  (HISTORY_MAX_REPACK_PACKS can change it.)
MAX_REPACK_PACKS = 300


def history_limit(name, default):
    """A limit above, or the HISTORY_ environment variable changing it."""
    return int(os.environ.get(f"HISTORY_{name}") or default)


class RepackLane:
    """One of `PackMaintenance`'s lanes: a repack step (a git pack-objects) at a
    time, and the functions starting the steps after it."""

    def __init__(self):
        # The running step, if any, its arguments, what it does and when it
        # started and ended (for the log), and the packs it was given (see
        # `PackMaintenance._remove_packs`).
        self.proc = None
        self.args = None
        self.what = None
        self.started = None
        self.ended = None
        self.given = set()
        # The process writing the running step's input, if any (see
        # `PackMaintenance._combine_named_packs`).
        self.feeder = None
        self.next_steps = []
        # The names of the packs the lane's last step wrote (see
        # `PackMaintenance._remove_packs`).
        self.written_packs = set()

    def running(self):
        return self.proc is not None

    def idle(self):
        """Whether no step is running, nor about to start."""
        return self.proc is None and not self.next_steps

    def failed(self):
        return self.proc is not None and self.proc.poll() not in (None, 0)

    def end(self, returncode):
        """Note that the running step ended (raising if it, or its feeder,
        failed)."""
        done, self.proc = self.proc, None
        self.given = set()
        if self.feeder is not None:
            feeder, self.feeder = self.feeder, None
            if feeder.wait() != 0 and returncode == 0:
                returncode = feeder.returncode
        if returncode != 0:
            self.next_steps = []
            raise subprocess.CalledProcessError(returncode, self.args)
        self.written_packs = {f"pack-{name}.pack" for name in done.stdout.read().split()}
        done.stdout.close()
        ended = self.ended or time.monotonic()
        log(f"{self.what} in {ended - self.started:.1f} s")


class PackMaintenance:
    """Repacks a history repo in the background after each chunk (see the module
    docs), and during a chunk when git fast-import packs from earlier chunks are
    left (ex: if a repack was running when the last chunk ended), unless its
    last repack of them is still running.  Repacking between chunks
    took 17-68% of each tool's time in the full firefox reblame on AWS, mostly
    single-threaded, even though on a firefox window it didn't make the tools
    any faster: it combined the packs and made them smaller (2.5x for the
    timeline, 15% for the syntax, since the tools have git fast-import store
    blobs whole), which matters for the full history's disk space.  These
    repacks combine git fast-import's packs, recompressing them, and once
    there are ROLLUP_PACKS of the packs which repacks wrote (but the biggest),
    they're rolled up into one (see `_roll_up`).  The repacks and the roll-ups
    each run in a lane of their own (see `RepackLane`), a step at a time, so
    that a long roll-up doesn't hold up the repacks which the next chunk waits
    for (see MAX_FAST_IMPORT_PACKS and ROLLUP_PACKS).  They combine different
    packs: git fast-import's, and those which repacks wrote.  Once a tool has
    processed every revision, it repacks git fast-import's last packs, so that
    a full repack only has well compressed packs to combine; with
    HISTORY_FULL_REPACK_FOLLOWS set (as reblame's scripts do, which fully
    repack the history before uploading it), it doesn't roll up the packs from
    then on, since the full repack does it all again.

    It never fully repacks a repo (like git gc), which needs memory for every
    object in it: for the full firefox history's timeline, 246M objects, ~50
    GiB, more than the indexers have to spare.  That's left to reblame's repack
    at the end, and to costly maintenance (see docs/aws.md), on big instances.
    (Without full repacks, the objects in different packs can't be deltas of
    each other, so the repos grow faster: a week of firefox's timeline took 688
    MiB once combined into one pack (see `_roll_up`), but 421 MiB as deltas of
    the history before it.)

    git and libgit2 cope with a repack deleting packs while they read the
    repo: the new pack is written first, and an object not found in the packs
    they know about makes them look for new packs.  (Not with a
    multi-pack-index, though, which would make even thousands of packs as fast
    as one: libgit2 then takes an object's pack from it, and fails to read the
    object if the pack was deleted before it opened it.  So we don't write
    one.)  But git pack-objects fails if a pack it was given is gone when it
    starts, so a step's packs are only removed once no running step was given
    them (see `_remove_packs`)."""

    def __init__(self, repo, names=False):
        self.repo = repo
        # Where the tool writes the names of the objects in each chunk's git
        # fast-import packs, if it does (see `names_file`), and the packs whose
        # objects' names are in each.  (Any there from before, ex: before a
        # restart, are for packs we don't know which they are, so they go.)
        self.names_dir = os.path.join(repo, ".git", "mozsearch-names") if names else None
        self.pack_names = {}
        # The file `object_list` writes the number of objects it gave the
        # running repack of named packs to (see `_check_named_repack`).
        self.named_repack_count = None
        if self.names_dir:
            shutil.rmtree(self.names_dir, ignore_errors=True)
            os.makedirs(self.names_dir)
        # The lanes in which the repacks of git fast-import's packs, and the
        # roll-ups of the packs which repacks wrote, run.
        self.repacks = RepackLane()
        self.rolling_up = RepackLane()
        # Each earlier chunk's git fast-import packs which no repack has
        # combined yet (see `_chunks_behind`).
        self.chunk_packs = []
        # Whether to roll up the packs which repacks wrote (see `_roll_up`).
        self.rollups = True
        # The packs which a step combined into the one it wrote, until they're
        # removed (see `_remove_packs`).
        self.retired = set()
        # Whether not to start roll-ups for now (see `after_chunk`).
        self.deferring_rollups = False

    def _lanes(self):
        return (self.repacks, self.rolling_up)

    def _poll(self, wait=False, lanes=None):
        """Note the lanes' steps which have ended (waiting for the steps of
        `lanes`, or else of both lanes, and the steps after them, to end if
        `wait`), and start the steps after them."""
        waited = self._lanes() if lanes is None else lanes
        while True:
            progressed = False
            for lane in self._lanes():
                if lane.running():
                    returncode = lane.proc.wait() if wait and lane in waited else lane.proc.poll()
                    if returncode is None:
                        continue
                    lane.end(returncode)
                    progressed = True
                if lane.next_steps:
                    lane.next_steps.pop(0)()
                    progressed = True
            if not progressed and (not wait or all(lane.idle() for lane in waited)):
                return

    def _repack_finished(self, wait=False):
        """Whether no repack of git fast-import's packs is running (after
        waiting for both lanes' steps, and the steps after them, to end if
        `wait`), starting the lanes' next steps as steps end."""
        self._poll(wait)
        return self.repacks.idle()

    def names_file(self):
        """A file for the tool to write the names of the objects of its next
        chunk in (its HISTORY_OBJECT_NAMES), if it does, which `after_chunk`
        is then given."""
        if not self.names_dir:
            return None
        return os.path.join(self.names_dir, f"{time.time_ns()}.names")

    def after_chunk(self, names=None):
        # (The packs of the chunk which just ended, which its git fast-import
        # no longer keeps, and the file the tool wrote their objects' names
        # in, if any.)
        earlier = set().union(*self.chunk_packs)
        self.chunk_packs.append(set(self._fast_import_packs()) - earlier)
        if names and os.path.exists(names):
            for pack in self.chunk_packs[-1]:
                self.pack_names[pack] = names
            # (The tool makes the file even for a chunk which wrote nothing.)
            if not self.chunk_packs[-1]:
                os.remove(names)
        # (A repack which ended doesn't start a roll-up here, since this may
        # have been the tool's last chunk, after which, with
        # HISTORY_FULL_REPACK_FOLLOWS, it would be for nothing (see `finish`):
        # `wait_for_repacks` starts it before the next chunk, or else
        # `finish`, without HISTORY_FULL_REPACK_FOLLOWS.)
        self.deferring_rollups = True
        try:
            finished = self._repack_finished()
        finally:
            self.deferring_rollups = False
        if not finished:
            log(f"not repacking {self.repo}, since its last repack is still running")
            return
        self._repack()

    def during_chunk(self):
        """Called periodically while a tool runs (from another thread than
        `after_chunk`, but never at the same time)."""
        # Leave a failed step for `after_chunk` or `finish` to raise.
        if any(lane.failed() for lane in self._lanes()):
            return
        # Repack git fast-import packs from earlier chunks as soon as we can:
        # a chunk's few big ones would otherwise wait for the next chunk to end
        # if a repack was running when theirs ended, which in the full firefox
        # reblame left 267 GiB of them for the next chunk to wait for (see
        # MAX_FAST_IMPORT_BACKLOG).
        fast_import_packs = self._repack_finished() and self._fast_import_packs()
        if fast_import_packs:
            batch = min(len(fast_import_packs), history_limit("MAX_REPACK_PACKS", MAX_REPACK_PACKS))
            log(
                f"repacking {self.repo}'s "
                + (f"{batch} oldest of its " if batch < len(fast_import_packs) else "")
                + f"{len(fast_import_packs)} git fast-import packs from earlier chunks"
            )
            self._repack()
        self._roll_up()

    def _packs(self):
        """The repo's packs, but those a step is writing or removing (which
        have no .idx: git pack-objects renames a pack's .idx into place last,
        and `_remove_packs` removes it first), and those retired (see
        `_remove_packs`)."""
        return [
            pack
            for pack in glob.glob(os.path.join(self.repo, ".git", "objects", "pack", "*.pack"))
            if pack not in self.retired and os.path.exists(pack.removesuffix(".pack") + ".idx")
        ]

    @staticmethod
    def _repacked(pack):
        """Whether git repack (or pack-objects) wrote `pack`: those packs have a
        reverse index (a .rev file, since git 2.41), and git fast-import's
        don't."""
        return os.path.exists(pack.removesuffix(".pack") + ".rev")

    @staticmethod
    def _kept_by_fast_import(pack):
        """Whether a running git fast-import wrote `pack` (and keeps it, until
        it exits)."""
        return os.path.exists(pack.removesuffix(".pack") + ".keep")

    def _fast_import_packs(self):
        """The packs which git fast-import wrote and no longer keeps."""
        return [
            pack
            for pack in self._packs()
            if not self._repacked(pack) and not self._kept_by_fast_import(pack)
        ]

    def _chunks_behind(self):
        """How many earlier chunks' git fast-import packs (see `after_chunk`)
        no repack has combined yet."""
        left = set(self._fast_import_packs())
        self.chunk_packs = [packs & left for packs in self.chunk_packs if packs & left]
        return len(self.chunk_packs)

    def wait_for_repacks(self):
        """Wait, repacking if need be, until the repo has at most
        MAX_FAST_IMPORT_BACKLOG bytes and MAX_FAST_IMPORT_PACKS of git
        fast-import's packs which no repack has combined yet, from at most
        MAX_CHUNKS_BEHIND earlier chunks, or a restart is requested.  (And
        start a roll-up if one is due, which a repack ending in `after_chunk`
        didn't.)"""
        self._repack_finished()
        self._roll_up()
        started = None
        while True:
            packs = self._fast_import_packs()
            backlog = sum(file_size(pack) for pack in packs)
            behind = self._chunks_behind()
            if (
                backlog <= MAX_FAST_IMPORT_BACKLOG
                and len(packs) <= history_limit("MAX_FAST_IMPORT_PACKS", MAX_FAST_IMPORT_PACKS)
                and behind <= history_limit("MAX_CHUNKS_BEHIND", MAX_CHUNKS_BEHIND)
            ):
                if started is not None:
                    log(f"waited {time.monotonic() - started:.1f} s for {self.repo}'s repacks")
                return
            RESTART.check()
            if started is None:
                log(
                    f"waiting for repacks of {self.repo}'s {len(packs)} git fast-import packs "
                    f"({backlog / 2**30:.1f} GiB, from {behind} earlier chunks) before the next "
                    "chunk"
                )
                started = time.monotonic()
            if self._repack_finished():
                self._repack()
            self._roll_up()
            self._wait_a_while()

    def _repack(self):
        """Start a repack of git fast-import's packs (the oldest
        MAX_REPACK_PACKS) into one, if there are any, which then removes them
        and starts a roll-up if one is due (see `_roll_up`), in the other lane.
        The caller checks that no repack is running (see
        `_repack_finished`)."""
        fast_import_packs = self._next_fast_import_packs()
        if not fast_import_packs:
            return
        self._combine_fast_import_packs(fast_import_packs)

        def then():
            self._remove_fast_import_packs(fast_import_packs)
            self._roll_up()

        self.repacks.next_steps = [then]

    def _next_fast_import_packs(self):
        """The git fast-import packs for the next repack: the oldest
        MAX_REPACK_PACKS, but only those of them, from the oldest, whose
        objects' names we have or don't, as the oldest's (see
        `_combine_fast_import_packs`)."""
        packs = sorted(self._fast_import_packs(), key=file_mtime)[
            : history_limit("MAX_REPACK_PACKS", MAX_REPACK_PACKS)
        ]
        named = [pack in self.pack_names for pack in packs]
        return packs[: next((i for i, n in enumerate(named) if n != named[0]), len(packs))]

    def _remove_fast_import_packs(self, packs):
        """Remove the git fast-import packs which the last repack combined
        (see `_remove_packs`), and the files with their objects' names, once
        no other packs' are in them."""
        self._check_named_repack()
        self._remove_packs(packs, self.repacks)
        names = {self.pack_names.pop(pack) for pack in packs if pack in self.pack_names}
        for name in names - set(self.pack_names.values()):
            os.remove(name)

    def _combine_packs(self, lane, packs, what, recompress=False):
        """Start combining `packs` into one in `lane` with git pack-objects
        --stdin-packs (as git repack --geometric runs it), recompressing
        everything if `recompress`.  It leaves out the objects which the other
        packs repacks wrote have, by excluding those packs, which also stops
        its walk of the commits in `packs` (which gives their objects the names
        git's delta search goes by) at their commits.  (`_remove_packs`
        removes `packs` afterwards.)  The other lane's running step can be
        combining some of those packs, whose objects its pack then has before
        they're removed (and the other packs it excludes, which it doesn't
        remove), so leaving them out is fine; and its pack, if it's being
        written, isn't one of them (see `_packs`), so it can have some of the
        same objects, which the next roll-up or full repack combines."""
        combined = set(packs)
        included = [os.path.basename(pack) for pack in packs]
        excluded = [
            os.path.basename(pack)
            for pack in self._packs()
            if self._repacked(pack) and pack not in combined
        ]
        self._start(
            lane,
            [
                "pack-objects",
                "--stdin-packs",
                *(["--no-reuse-object"] if recompress else []),
                "--delta-base-offset",
                "-q",
                os.path.join(".git", "objects", "pack", "pack"),
            ],
            what,
            input="".join(f"{name}\n" for name in included)
            + "".join(f"^{name}\n" for name in excluded),
            given=included + excluded,
        )

    def _combine_fast_import_packs(self, fast_import_packs):
        # All of git fast-import's packs (git repack --geometric leaves those
        # which happen to form a geometric progression alone, including a
        # single one), with --no-reuse-object to recompress everything, at
        # git's default level: it otherwise copies the objects it doesn't
        # deltify as they are, and git fast-import's are barely compressed, if
        # at all (see build-timeline-tree's core.compression), which made the
        # pack of 4,000 recent firefox revisions' timeline 799 MB rather than
        # 350 MB.
        count = len(fast_import_packs)
        size = sum(file_size(pack) for pack in fast_import_packs) / 2**30
        what = f"combined {self.repo}'s {count} git fast-import packs ({size:.1f} GiB)"
        if all(pack in self.pack_names for pack in fast_import_packs):
            self._combine_named_packs(fast_import_packs, what + " with their objects' names")
        else:
            self._combine_packs(self.repacks, fast_import_packs, what, recompress=True)

    def _combine_named_packs(self, packs, what):
        """Start combining git fast-import's `packs`, whose objects' names
        (the paths of the trees and blobs) the tool wrote (see `names_file`),
        into one, recompressing everything, by giving git pack-objects their
        objects and names (see `object_list`) rather than having it walk the
        commits in them for the names (see `_combine_packs`): that walk reads
        the whole tree of the first commit in them, and the trees each commit
        changed, single-threaded, which was 74% of a repack of 34 GiB of them
        in the 2026-12-09 firefox reblame (705 s of 959, as the repo's other
        packs weren't in memory), and ~780 s of each repack, however big.  On
        4,000 revisions of 2019, this made the same pack, of the same objects,
        in 72 s rather than 103 s (80 s rather than 161 s with their packs not
        in memory, with 16 threads).  It doesn't leave out the objects the
        other packs have, which git fast-import stores again (see the tool's
        fastimport.lookupPacks), and which the next roll-up does (4% of the
        objects of those 4,000 revisions).  `_check_named_repack` checks that
        the pack has every object before the packs are removed."""
        names = sorted({self.pack_names[pack] for pack in packs})
        self.named_repack_count = os.path.join(self.names_dir, f"{time.time_ns()}.count")
        self._start(
            self.repacks,
            [
                "pack-objects",
                "--no-reuse-object",
                "--delta-base-offset",
                "-q",
                os.path.join(".git", "objects", "pack", "pack"),
            ],
            what,
            given=[os.path.basename(pack) for pack in packs],
            feeder=[
                sys.executable,
                os.path.abspath(__file__),
                "--object-list",
                self.repo,
                self.named_repack_count,
                *names,
                "--",
                *packs,
            ],
        )

    def _check_named_repack(self):
        """After a repack of named packs (see `_combine_named_packs`), check
        that the pack it wrote has as many objects as it was given."""
        count_path = self.named_repack_count
        if not count_path:
            return
        self.named_repack_count = None
        with open(count_path) as f:
            wanted = int(f.read())
        os.remove(count_path)
        pack_dir = os.path.join(self.repo, ".git", "objects", "pack")
        written = sum(
            idx_object_count(os.path.join(pack_dir, name.removesuffix(".pack") + ".idx"))
            for name in self.repacks.written_packs
        )
        if written < wanted:
            raise RuntimeError(
                f"{self.repo}'s repack wrote {written} objects of the {wanted} it was given"
            )

    def _remove_packs(self, packs, lane):
        """Retire the packs which `lane`'s last step combined (the pack it
        wrote has all of their objects, but those in the packs which other
        repacks wrote), but one with the name of the pack it wrote (which has
        the same objects, and which git pack-objects then left as it was), so
        that no step is given them from now on (see `_packs`); and remove the
        retired packs which no running step was given.  (The other lane's
        running step may have been given some of them, to exclude, and git
        pack-objects fails if a pack it was given is gone when it starts; once
        it has, it copes, as git does, but we don't know when that is.  So
        those are removed once that step ends.)"""
        self.retired.update(
            pack for pack in packs if os.path.basename(pack) not in lane.written_packs
        )
        given = set().union(*(other.given for other in self._lanes() if other.running()))
        left = sorted(pack for pack in self.retired if os.path.basename(pack) in given)
        if left:
            log(
                f"not removing {len(left)} of {self.repo}'s packs yet, which a running repack "
                "step was given"
            )
        for pack in sorted(self.retired):
            if os.path.basename(pack) in given:
                continue
            self.retired.discard(pack)
            base = pack.removesuffix(".pack")
            # (In the order git repack removes them.)
            for path in (base + ".idx", pack, base + ".rev", base + ".bitmap"):
                try:
                    os.remove(path)
                except FileNotFoundError:
                    if path in (base + ".idx", pack):
                        raise

    def _rollup_packs(self):
        """The packs which roll-ups combine, the oldest first: those which
        repacks wrote under KEEP_PACK_BYTES (but kept ones, and cruft packs,
        which the full repacks at the end of a reblame and in costly
        maintenance can write)."""
        return sorted(
            (
                pack
                for pack in self._packs()
                if self._repacked(pack)
                and not os.path.exists(pack.removesuffix(".pack") + ".keep")
                and not os.path.exists(pack.removesuffix(".pack") + ".mtimes")
                and file_size(pack) < KEEP_PACK_BYTES
            ),
            key=file_mtime,
        )

    def _rollup_due(self):
        """Whether there are ROLLUP_PACKS packs to roll up (and roll-ups are
        on; see `finish`)."""
        return self.rollups and len(self._rollup_packs()) >= self._rollup_count()

    @staticmethod
    def _rollup_count():
        # (At least 2: rolling up 1 pack would just write it again, forever.)
        return max(2, history_limit("ROLLUP_PACKS", ROLLUP_PACKS))

    def _roll_up(self):
        """If one is due and none is running (and roll-ups aren't deferred;
        see `after_chunk`), start a roll-up: combining the oldest ROLLUP_PACKS
        of the packs which repacks wrote, under KEEP_PACK_BYTES, into one, and
        then removing them.  These packs' objects are well compressed (see
        `_combine_fast_import_packs`), so this reuses them and their deltas:
        redoing the deltas (with git repack -F) of two repacked timeline packs
        of 2 GB between them made a repack take 32 minutes in the full firefox
        reblame, since they held journals deltified about 75 times smaller.  It
        still looks for deltas for the objects which aren't deltas, though, ex:
        each pack's first version of each journal, so it mostly does away with
        the packs' separate copies of the journals: combining a week of
        firefox's daily timeline packs, 1,843 MiB, made 688 MiB in 30 seconds,
        and redoing all their deltas (-f), 638 MiB in 85.  (Daily repacks combine them as they go, which
        redoing the deltas made 1% smaller in twice the time.)"""
        if self.deferring_rollups or not self.rolling_up.idle() or not self._rollup_due():
            return
        candidates = self._rollup_packs()
        packs = candidates[: self._rollup_count()]
        size = sum(file_size(pack) for pack in packs) / 2**30
        log(
            f"rolling up {self.repo}'s {len(packs)} oldest of its {len(candidates)} packs which "
            f"repacks wrote under {KEEP_PACK_BYTES >> 30} GiB ({size:.1f} GiB)"
        )
        self._combine_packs(
            self.rolling_up, packs, f"rolled up {self.repo}'s {len(packs)} packs ({size:.1f} GiB)"
        )
        self.rolling_up.next_steps = [lambda: self._remove_packs(packs, self.rolling_up)]

    def _repack_last_fast_import_packs(self):
        """Repack all of git fast-import's packs into one, recompressing
        everything (see `_combine_fast_import_packs`), and wait for that, and
        for a running roll-up."""
        left = self._fast_import_packs()
        if left:
            log(f"repacking {self.repo}'s last {len(left)} git fast-import packs")
        while fast_import_packs := self._next_fast_import_packs():
            self._combine_fast_import_packs(fast_import_packs)
            self._poll(wait=True, lanes=(self.repacks,))
            self._remove_fast_import_packs(fast_import_packs)
        self._poll(wait=True)

    def _start(self, lane, git_args, what, input=None, given=(), feeder=None):
        """Start a step in `lane`, which the log calls `what` once it's done,
        and which was given the packs named `given` (see `_remove_packs`), with
        `input`, or else the output of the command `feeder`."""
        lane.args = [
            MOZSEARCH_GIT,
            "-c",
            f"pack.threads={REPACK_THREADS}",
            "-C",
            self.repo,
            *git_args,
        ]
        lane.what = what
        lane.started = time.monotonic()
        lane.ended = None
        lane.given = set(given)
        lane.written_packs = set()
        lane.feeder = None
        stdin = None if input is None else subprocess.PIPE
        if feeder:
            lane.feeder = subprocess.Popen(feeder, stdout=subprocess.PIPE)
            stdin = lane.feeder.stdout
        proc = lane.proc = subprocess.Popen(
            lane.args,
            stdin=stdin,
            # (git pack-objects writes the new pack's name; see
            # `RepackLane.end`.)
            stdout=subprocess.PIPE,
            text=True,
        )
        if feeder:
            # (So that git pack-objects sees the end of it when the feeder exits.)
            lane.feeder.stdout.close()
        if input is not None:
            proc.stdin.write(input)
            proc.stdin.close()

        # When it ends, for the log: `_poll` only sees that at its next call,
        # which can be a minute later (see `heartbeat`).
        def note_end():
            proc.wait()
            if lane.proc is proc:
                lane.ended = time.monotonic()

        threading.Thread(target=note_end, daemon=True).start()

    def finish(self, repack_fast_import_packs=False):
        """Wait for the running steps, if any, and then, if
        `repack_fast_import_packs` (once the tool has processed every
        revision), repack git fast-import's packs (see
        `_repack_last_fast_import_packs`).  From then on, with
        HISTORY_FULL_REPACK_FOLLOWS set, it doesn't roll up the packs which
        repacks wrote, even if one is due (ex: after the running repack), since
        the full repack does it all again."""
        if repack_fast_import_packs and os.environ.get("HISTORY_FULL_REPACK_FOLLOWS"):
            self.rollups = False
        start = time.monotonic()
        # (The last repack of git fast-import's packs runs beside a running
        # roll-up, which `_repack_last_fast_import_packs` then waits for.)
        lanes = (self.repacks,) if repack_fast_import_packs else self._lanes()
        running = not all(lane.idle() for lane in lanes)
        self._poll(wait=True, lanes=lanes)
        if running:
            log(f"waited {time.monotonic() - start:.1f} s for {self.repo}'s repack")
        if repack_fast_import_packs:
            self._repack_last_fast_import_packs()

    def _wait_a_while(self):
        """Wait up to 15 seconds for a running step, if any, to end.  (None is
        running if the repack which just finished left none of git
        fast-import's packs, and no roll-up was due.)"""
        procs = [lane.proc for lane in self._lanes() if lane.running()]
        deadline = time.monotonic() + 15
        while procs and all(proc.poll() is None for proc in procs):
            if time.monotonic() >= deadline:
                return
            time.sleep(0.5)


def idx_object_count(idx):
    """The number of objects in a pack, from its .idx (version 2), whose
    fan-out table's last entry is that."""
    with open(idx, "rb") as f:
        header = f.read(8 + 256 * 4)
    if header[:4] != b"\377tOc":
        raise RuntimeError(f"{idx} isn't a version 2 pack index")
    return int.from_bytes(header[-4:], "big")


def object_list(repo, count_path, names_files, packs):
    """Write git pack-objects' input for a repack of git fast-import's
    `packs` (see `PackMaintenance._combine_named_packs`): every object in them,
    once, in the order they were written (the packs', and their offsets in
    them), each with its name (its path) if `names_files` have it; and their
    number to `count_path`."""
    order = []
    seen = set()
    for pack in packs:
        with open(pack.removesuffix(".pack") + ".idx", "rb") as idx:
            listed = subprocess.run(
                [MOZSEARCH_GIT, "-C", repo, "show-index"],
                stdin=idx,
                stdout=subprocess.PIPE,
                check=True,
            ).stdout
        entries = sorted((int(line.split()[0]), line.split()[1]) for line in listed.splitlines())
        for _, oid in entries:
            if oid not in seen:
                seen.add(oid)
                order.append(oid)
    names = {}
    for path in names_files:
        with open(path, "rb") as f:
            for line in f:
                oid, _, name = line.rstrip(b"\n").partition(b" ")
                if name and oid in seen and oid not in names:
                    names[oid] = name
    out = sys.stdout.buffer
    for oid in order:
        name = names.get(oid)
        out.write(oid + b" " + name + b"\n" if name else oid + b"\n")
    out.flush()
    with open(count_path, "w") as f:
        f.write(f"{len(order)}\n")


def file_size(path):
    """A file's size, or 0 if it's gone (ex: a pack a detached repack just
    removed)."""
    try:
        return os.path.getsize(path)
    except FileNotFoundError:
        return 0


def file_mtime(path):
    """A file's modification time, or 0 if it's gone."""
    try:
        return os.path.getmtime(path)
    except FileNotFoundError:
        return 0


def repack_lock_path(repo):
    """The file which a detached repack of `repo` locks while it runs (see
    `DetachedPackMaintenance`)."""
    return os.path.join(repo, ".git", "mozsearch-repack.lock")


def repack_locked(repo):
    """Whether a detached repack (of any process) is repacking `repo`."""
    with open(repack_lock_path(repo), "a") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return True
    return False


class DetachedPackMaintenance(PackMaintenance):
    """`PackMaintenance` whose repacks are processes of their own (this script
    with --repack-detached; see `repack_detached`), in their own sessions, with
    their output in HISTORY_ROOT/repacks.log, which the script doesn't wait
    for when it's done (with HISTORY_DETACHED_REPACKS; see the module docs):
    a try import's processing of a firefox push's 2 revisions took ~20 s, and
    then waiting for its repacks, ~32 s more.  Each locks the repo while it
    repacks, so that only one repacks it at a time, even if the next import's
    run starts while it's still going: that run doesn't start one while it is
    (as for its own), but at its end, if its packs aren't all being repacked,
    starts one which waits for the lock."""

    def __init__(self, repo):
        super().__init__(repo)
        # Our last detached repack's process, if any.
        self.repacking = None
        self.log_path = os.path.join(os.path.dirname(repo), "repacks.log")
        # The git fast-import packs there were when our last repack started
        # (which it repacks, if it's still running).
        self.repacking_packs = set()

    def _repack_finished(self, wait=False):
        if self.repacking is not None:
            returncode = self.repacking.wait() if wait else self.repacking.poll()
            if returncode is None:
                return False
            self.repacking = None
            # (A failed repack only leaves the packs for the next one.)
            if returncode != 0:
                log(f"a detached repack of {self.repo} failed (see {self.log_path})")
        if wait:
            with open(repack_lock_path(self.repo), "a") as lock:
                fcntl.flock(lock, fcntl.LOCK_EX)
            return True
        return not repack_locked(self.repo)

    def _repack(self):
        self._start_detached()

    def _start_detached(self):
        self.repacking_packs = set(self._fast_import_packs())
        log(
            f"repacking {self.repo} in the background ({len(self.repacking_packs)} git "
            f"fast-import packs; see {self.log_path})"
        )
        with open(self.log_path, "a") as output:
            self.repacking = subprocess.Popen(
                [sys.executable, os.path.abspath(__file__), "--repack-detached", self.repo],
                stdin=subprocess.DEVNULL,
                stdout=output,
                stderr=output,
                start_new_session=True,
            )

    def finish(self, repack_fast_import_packs=False):
        """Repack what the runs left (their git fast-import packs), unless our
        running repack is repacking them, without waiting for that."""
        left = set(self._fast_import_packs())
        if not left:
            return
        running = self.repacking is not None and self.repacking.poll() is None
        if not (running and left <= self.repacking_packs):
            self._start_detached()

    def _roll_up(self):
        # (Our detached repacks roll up, after their repacks; see
        # `repack_detached`.)
        if self._rollup_due() and self._repack_finished():
            self._start_detached()

    def _wait_a_while(self):
        if self.repacking is None:
            time.sleep(15)
            return
        try:
            self.repacking.wait(timeout=15)
        except subprocess.TimeoutExpired:
            pass


def repack_detached(repo):
    """Repack `repo` as `PackMaintenance` does after a chunk, once no other
    detached repack is running (see `DetachedPackMaintenance`)."""
    with open(repack_lock_path(repo), "a") as lock:
        start = time.monotonic()
        fcntl.flock(lock, fcntl.LOCK_EX)
        waited = time.monotonic() - start
        packs = PackMaintenance(repo)
        fast_import_packs = len(packs._fast_import_packs())
        start = time.monotonic()
        packs._repack()
        packs._repack_finished(wait=True)
        packs._roll_up()
        packs._repack_finished(wait=True)
        log(
            f"repacked {repo} ({fast_import_packs} git fast-import packs) in "
            f"{time.monotonic() - start:.1f} s"
            + (f", after waiting {waited:.1f} s for another repack" if waited >= 1 else "")
        )


def format_duration(seconds):
    minutes = int(seconds // 60)
    days, minutes = divmod(minutes, 24 * 60)
    hours, minutes = divmod(minutes, 60)
    if days:
        return f"{days}d {hours}h"
    if hours:
        return f"{hours}h {minutes}m"
    return f"{minutes}m"


class Status:
    """Reports status messages to the log and to the --status-command (with
    the latest message of each tool, joined, as its last argument), at most
    once a minute unless forced."""

    INTERVAL = 60

    def __init__(self, command):
        self.command = shlex.split(command) if command else None
        self.last = None
        # The latest message of each tool, in the order they started.
        self.messages = {}
        # Reports come from the threads reading the tools' logs and their
        # heartbeats.
        self.lock = threading.Lock()

    def report(self, message, force=False, key=None):
        with self.lock:
            self.messages[key] = message
            now = time.monotonic()
            if not force and self.last is not None and now - self.last < self.INTERVAL:
                return
            self.last = now
            log(message)
            if self.command:
                try:
                    subprocess.run(self.command + ["; ".join(self.messages.values())], timeout=120)
                except (OSError, subprocess.SubprocessError) as e:
                    log(f"The status command failed: {e}")


class Progress:
    """A tool's progress through its revisions across chunks, which we get
    from its log: it says how many revisions it has to process when it starts
    and logs "progress I/N" as it starts each one.  (Only for reporting; if the
    log changes, we just report less.)"""

    REMAINING = re.compile(rb"(\d+) revisions to process")
    STARTED = re.compile(rb"progress (\d+)/\d+")

    # Heartbeat reports mention the current revision once it has taken this
    # long (ex: a history window's start, which takes minutes).
    SLOW_REVISION = 120
    # The rate (and so the ETA) is over about this long, so that a slow
    # revision (ex: that window start) doesn't skew it for long.
    RATE_WINDOW = 600
    # And the pace over about this long, of wall-clock time, which the waits
    # between chunks (ex: for repacks; see `PackMaintenance.wait_for_repacks`)
    # slow down, unlike the rate, since the tools aren't running then: the
    # status has the window's first sample, `{DONE@EPOCH}` (the revisions done
    # then, and its Unix time), which reblame-status.py makes a pace and a
    # finishing time of, rather than the status saying them, which instances'
    # status tags are too short for.
    PACE_WINDOW = 3 * 3600

    def __init__(self, label, status):
        self.label = label
        self.status = status
        self.start = time.monotonic()
        # The revisions processed before the current chunk.
        self.processed = 0
        self.done = 0
        self.total = None
        # When the current revision started, and whether we've reported yet.
        self.revision_started = None
        self.reported = False
        # (time, done) samples for the rate, oldest first.
        self.samples = collections.deque([(self.start, 0)])
        # (Unix time, done) samples for the pace, oldest first, from the first
        # revision this process started (rather than its start, for a resumed
        # history's sake).
        self.pace_samples = collections.deque()
        # Another tool's Progress whose total is at least ours, if any: when the
        # timeline follows the syntax, each timeline chunk only knows about the
        # revisions the syntax has processed so far.
        self.total_from = None

    def chunk_started(self, processed):
        self.processed = self.done = processed
        self.revision_started = None

    def log_line(self, line):
        if b"revisions to process" in line and (m := self.REMAINING.search(line)):
            self.total = self.processed + int(m.group(1))
        elif b"progress " in line and (m := self.STARTED.search(line)):
            self.done = self.processed + int(m.group(1)) - 1
            self.revision_started = time.monotonic()
            self.samples.append((self.revision_started, self.done))
            # Keep one sample from before the window.
            while len(self.samples) > 2 and self.samples[1][0] < self.revision_started - self.RATE_WINDOW:
                self.samples.popleft()
            wall = time.time()
            self.pace_samples.append((wall, self.done))
            while len(self.pace_samples) > 2 and self.pace_samples[1][0] < wall - self.PACE_WINDOW:
                self.pace_samples.popleft()
            # Always report the tool starting, even just after the last tool's
            # final report.  (Later chunks start just after a report.)
            self.report(force=not self.reported)
            self.reported = True

    def report(self, force=False):
        now = time.monotonic()
        total = self.total
        if self.total_from and self.total_from.total:
            total = max(total or 0, self.total_from.total)
        message = f"{self.label}: {self.done}"
        if total:
            message += f"/{total} revisions ({100 * self.done / total:.1f}%)"
        else:
            message += " revisions"
        since, done_then = self.samples[0]
        if self.done > done_then and now > since:
            per_second = (self.done - done_then) / (now - since)
            message += f", {60 * per_second:.0f}/min"
            if total:
                message += f", ETA {format_duration((total - self.done) / per_second)}"
        started = self.revision_started
        if started is not None and now - started >= self.SLOW_REVISION:
            message += f", on revision {self.done + 1} for {format_duration(now - started)}"
        if total and self.pace_samples and self.done > self.pace_samples[0][1]:
            wall_then, done_then = self.pace_samples[0]
            message += f" {{{done_then}@{int(wall_then)}}}"
        self.status.report(message, force, key=self.label)


def heartbeat(progress, stop, during):
    """Report the progress every minute (subject to Status's limit) even when
    the tool logs nothing, so that a long revision doesn't look like a hang,
    and call `during`."""
    while not stop.wait(Status.INTERVAL):
        progress.report()
        during()


# The tools' processes, so that a failure of one can stop the other.
RUNNING = set()
RUNNING_LOCK = threading.Lock()


def terminate_running():
    with RUNNING_LOCK:
        for proc in RUNNING:
            proc.terminate()


# The tools' glibc tunables, unless GLIBC_TUNABLES is set: transparent huge
# pages for malloc's memory.  glibc maps big allocations afresh each time, and
# the kernel then faults them in a page at a time, which with the HTML
# Standard's ~90 MiB token files, rebuilt from their deltas several times per
# revision, was 62% of the wubspecs reblame's timeline's time, with its 16
# compute threads taking turns on the process's memory map lock.  With huge
# pages, its timeline went from 42-54 revisions a minute to 65-72.  On 4,000
# recent revisions of the 2-year firefox history, the timeline went from
# 1,026-1,030 a minute to 1,053-1,096 and the syntax from 403 to 407, with the
# same output and within 2% of the memory.
TOOLS_GLIBC_TUNABLES = "glibc.malloc.hugetlb=1"


def run_tool(command, limit, progress, during=lambda: None, env=None):
    """Run a tool with COMMIT_LIMIT (and `env`), passing its log through, and
    calling `during` every minute while it runs.  Returns whether it ended
    early with revisions left (see ENDED_EARLY_EXIT_CODE)."""
    tool_env = dict(os.environ, **(env or {}), COMMIT_LIMIT=str(limit))
    tool_env.setdefault("GLIBC_TUNABLES", TOOLS_GLIBC_TUNABLES)
    proc = subprocess.Popen(
        command,
        env=tool_env,
        stderr=subprocess.PIPE,
    )
    with RUNNING_LOCK:
        RUNNING.add(proc)
    stop = threading.Event()
    beat = threading.Thread(target=heartbeat, args=(progress, stop, during), daemon=True)
    beat.start()
    try:
        for line in proc.stderr:
            sys.stderr.buffer.write(line)
            progress.log_line(line)
        sys.stderr.buffer.flush()
    finally:
        stop.set()
        beat.join()
        returncode = proc.wait()
        with RUNNING_LOCK:
            RUNNING.discard(proc)
    if returncode == STOPPED_EXIT_CODE:
        raise Stopped()
    if returncode == ENDED_EARLY_EXIT_CODE:
        return True
    if returncode != 0:
        raise subprocess.CalledProcessError(returncode, command)
    return False


class ChunkedTool:
    """Runs a tool with COMMIT_LIMIT (and `env`) in chunks, maintaining `repo`'s
    packs after each run, and reports its progress."""

    def __init__(
        self,
        name,
        label,
        command,
        repo,
        ref,
        chunk_size,
        total_limit,
        status,
        env=None,
        names=False,
    ):
        self.name = name
        self.label = label
        self.command = command
        self.env = env
        self.repo = repo
        self.ref = ref
        self.chunk_size = chunk_size
        # The most revisions to process in total, if nonzero.
        self.total_limit = total_limit
        self.status = status
        self.progress = Progress(label, status)
        maintenance = (
            DetachedPackMaintenance
            if os.environ.get("HISTORY_DETACHED_REPACKS")
            else PackMaintenance
        )
        # (The tool writes its objects' names, for the repacks, if `names`;
        # not for detached repacks, which run as processes of their own.)
        self.packs = (
            maintenance(repo)
            if maintenance is DetachedPackMaintenance
            else maintenance(repo, names)
        )
        self.processed = 0
        self.chunks = 0

    def catch_up(self, after_chunk=None, stopped=lambda: False, before_chunk=None):
        """Run chunks until the tool has processed every revision there is to
        process (or total_limit revisions), calling `before_chunk` just before
        each chunk starts and `after_chunk` after it ends, and stopping early
        if `stopped()`."""
        before = num_processed(self.repo, self.ref)
        while not stopped():
            limit = self.chunk_size
            if self.total_limit:
                limit = min(limit, self.total_limit - self.processed)
                if limit <= 0:
                    return
            self.packs.wait_for_repacks()
            RESTART.check()
            if before_chunk:
                before_chunk()
            self.chunks += 1
            log(
                f"{self.name} chunk {self.chunks} (up to {limit} revisions, "
                f"{self.processed} processed so far)"
            )
            self.progress.chunk_started(self.processed)
            names = self.packs.names_file()
            env = dict(self.env or {}, **({"HISTORY_OBJECT_NAMES": names} if names else {}))
            ended_early = run_tool(self.command, limit, self.progress, self.packs.during_chunk, env)
            after = num_processed(self.repo, self.ref)
            log(
                f"{self.name} processed {after - before} revisions"
                + (" (and ended the chunk early)" if ended_early else "")
            )
            self.packs.after_chunk(names)
            self.processed += after - before
            self.progress.chunk_started(self.processed)
            self.progress.report(force=True)
            if after_chunk:
                after_chunk()
            # The tools only process fewer revisions than the limit if that's
            # all there were, unless they ended early.
            if after - before < limit and not ended_early:
                return
            before = after

    def finish(self):
        self.packs.finish(repack_fast_import_packs=True)
        self.status.report(
            f"{self.label}: processed {self.processed} revisions in {self.chunks} chunks in "
            f"{format_duration(time.monotonic() - self.progress.start)}",
            force=True,
            key=self.label,
        )


class Pipeline:
    """Lets the timeline follow the syntax's chunks (see the module docs)."""

    def __init__(self):
        self.cond = threading.Condition()
        self.syntax_chunks = 0
        # Whether the syntax's last chunk has ended (so that its branch has all
        # of its revisions), and whether it's done (after repacking).
        self.syntax_ended = False
        self.syntax_done = False
        self.failed = False

    def syntax_chunk_done(self):
        with self.cond:
            self.syntax_chunks += 1
            self.cond.notify_all()

    def end_syntax(self):
        with self.cond:
            self.syntax_ended = True

    def syntax_has_ended(self):
        with self.cond:
            return self.syntax_ended

    def finish_syntax(self):
        with self.cond:
            self.syntax_done = True
            self.cond.notify_all()

    def fail(self):
        with self.cond:
            self.failed = True
            self.cond.notify_all()

    def wait_for_syntax(self, seen):
        """Wait for a syntax chunk after the first `seen`, the end of the
        syntax, or a failure, returning (chunks, done, failed)."""
        with self.cond:
            self.cond.wait_for(
                lambda: self.syntax_chunks > seen or self.syntax_done or self.failed
            )
            return self.syntax_chunks, self.syntax_done, self.failed


def run_pipelined(syntax, timeline):
    pipeline = Pipeline()
    errors = []

    def fail(e):
        errors.append(e)
        pipeline.fail()
        # A tool which stopped for a restart stops the other one too, since
        # it stops for the same reason.
        if not isinstance(e, Stopped):
            terminate_running()

    def follow_syntax():
        try:
            seen = 0
            while True:
                seen, syntax_done, failed = pipeline.wait_for_syntax(seen)
                if failed:
                    return
                # Whether the syntax had ended when the timeline's last chunk
                # started, which then saw all of its revisions: if so, that's
                # all, rather than waiting for the repacks (see
                # `PackMaintenance.wait_for_repacks`) only to run a chunk of
                # none, as the 2026-12-02 firefox reblame's timeline did,
                # since that wait can start a roll-up, which `finish` doesn't
                # with HISTORY_FULL_REPACK_FOLLOWS.
                ended_then = [syntax_done]

                def before_chunk():
                    ended_then[0] = pipeline.syntax_has_ended()

                timeline.catch_up(stopped=lambda: pipeline.failed, before_chunk=before_chunk)
                if ended_then[0]:
                    break
            if not pipeline.failed:
                timeline.finish()
        except BaseException as e:
            fail(e)

    thread = threading.Thread(target=follow_syntax)
    thread.start()
    try:
        syntax.catch_up(after_chunk=pipeline.syntax_chunk_done, stopped=lambda: pipeline.failed)
        if not pipeline.failed:
            pipeline.end_syntax()
            syntax.finish()
        pipeline.finish_syntax()
    except BaseException as e:
        fail(e)
    thread.join()
    for e in errors:
        if not isinstance(e, Stopped):
            raise e
    if errors:
        raise errors[0]


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument(
        "--chunk-size",
        type=int,
        default=10000,
        help="The most revisions to process per run of a tool (default: 10000).",
    )
    parser.add_argument(
        "--timeline-chunk-size",
        type=int,
        help="The most revisions to process per run of the timeline tool (default: "
        "--chunk-size, or TIMELINE_CHUNK_SIZE from the environment, which a restart "
        "can change; see `Restart`).  Each run's start and end take a while (its "
        "git fast-import writing out its packs, reading the notes, and the caches "
        "starting empty), so this can be bigger than a --chunk-size chosen for the "
        "syntax tool's memory (ex: wubspecs' 500, which made those 15%% of its "
        "timeline's time).",
    )
    parser.add_argument(
        "--no-pipeline",
        dest="pipeline",
        action="store_false",
        help="Run the timeline after the syntax rather than alongside it.",
    )
    parser.add_argument(
        "--tools-dir",
        help="The directory with the tools (default: find them on PATH).",
    )
    parser.add_argument(
        "--status-command",
        help="A command to run with a progress message (ex: \"timeline: "
        "1200/5000 revisions (24.0%%), 350/min, ETA 11m\") as its last argument, "
        "at most once a minute (ex: infrastructure/aws/set-status.py).",
    )
    parser.add_argument("source_repo")
    parser.add_argument("history_root")
    parser.add_argument("syntax_args", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    if args.chunk_size <= 0:
        parser.error("--chunk-size must be positive")
    # (The environment variables a restart changes apply from here on.)
    global RESTART
    RESTART = Restart()
    timeline_chunk_size = int(
        os.environ.get("TIMELINE_CHUNK_SIZE") or args.timeline_chunk_size or args.chunk_size
    )
    if timeline_chunk_size <= 0:
        parser.error("the timeline's chunk size must be positive")

    # Each pack a tool reads is an open file, and the timeline's packs of a
    # chunk (one per merge) and of the chunks since the last repack finished
    # could be more than the usual soft limit of 1024.
    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    wanted = hard if hard != resource.RLIM_INFINITY else 1 << 20
    if soft != resource.RLIM_INFINITY and soft < wanted:
        resource.setrlimit(resource.RLIMIT_NOFILE, (wanted, hard))

    def tool(name):
        return os.path.join(args.tools_dir, name) if args.tools_dir else name

    ref = os.environ.get("BLAME_REF", "HEAD")
    total_limit = int(os.environ.get("COMMIT_LIMIT") or 0)
    syntax = os.path.join(args.history_root, "syntax")
    timeline = os.path.join(args.history_root, "timeline")
    rev_summaries = os.path.join(args.history_root, "rev-summaries")
    status = Status(args.status_command)
    syntax_tool = ChunkedTool(
        "build-syntax-token-tree",
        "syntax",
        [tool("build-syntax-token-tree"), args.source_repo, syntax, *args.syntax_args],
        syntax,
        ref,
        args.chunk_size,
        total_limit,
        status,
    )
    timeline_tool = ChunkedTool(
        "build-timeline-tree",
        "timeline",
        [tool("build-timeline-tree"), args.source_repo, syntax, timeline, rev_summaries],
        timeline,
        ref,
        timeline_chunk_size,
        total_limit,
        status,
        env={
            "MAX_CHECKPOINTS": str(MAX_CHECKPOINTS),
            "MAX_WRITTEN_BYTES": str(MAX_WRITTEN_BYTES),
        },
        names=True,
    )
    try:
        if args.pipeline:
            timeline_tool.progress.total_from = syntax_tool.progress
            run_pipelined(syntax_tool, timeline_tool)
        else:
            syntax_tool.catch_up()
            syntax_tool.finish()
            timeline_tool.catch_up()
            timeline_tool.finish()
        return
    except Stopped:
        pass
    except Exception as e:
        if not os.environ.get("HISTORY_PAUSE_ON_FAILURE"):
            raise
        traceback.print_exc()
        failure = e
        if isinstance(e, subprocess.CalledProcessError):
            failure = f"{' '.join(map(str, e.cmd[:1]))} failed with exit code {e.returncode}"
        status.report(
            f"paused after a failure ({failure}); send SIGUSR1 to build-history.py "
            f"(pid {os.getpid()}) to restart it",
            force=True,
            key="paused",
        )
        while not RESTART.requested.wait(60):
            pass
    for chunked in (syntax_tool, timeline_tool):
        try:
            chunked.packs.finish()
        except subprocess.CalledProcessError as e:
            log(f"a repack of {chunked.repo} failed with exit code {e.returncode}")
    RESTART.restart()


if __name__ == "__main__":
    try:
        if sys.argv[1:2] == ["--object-list"]:
            split = sys.argv.index("--")
            object_list(sys.argv[2], sys.argv[3], sys.argv[4:split], sys.argv[split + 1 :])
        elif sys.argv[1:2] == ["--repack-detached"]:
            repack_detached(sys.argv[2])
        else:
            main()
    except subprocess.CalledProcessError as e:
        log(f"{' '.join(map(str, e.cmd))} failed with exit code {e.returncode}")
        sys.exit(1)
