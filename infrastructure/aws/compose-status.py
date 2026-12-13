#!/usr/bin/env python3

# The status an indexing's status-reporter.sh puts in the instance's "status"
# tag: the indexing's own (STATUS_FILE, as scripts/step-status.sh writes it),
# and if it has slots (STATUS_FILE.slots/SLOT, ex: each tree's setup, which run
# beside each other, see infrastructure/indexer-setup.sh, and the next tree's
# early steps, beside this tree's others, see infrastructure/indexer-run.sh),
# each of them, the most recently updated first, ex:
#
#   setting up the trees (since 06:32 UTC); phabricator: timeline: 9500/17293
#   revisions (54.9%), 2480/min, ETA 3m {0@1797135548}; wubspecs: setting up
#   (since 06:33 UTC)
#
# within the 256 characters of an EC2 tag's value: if they're too long, the
# slots' statuses without their history tools' earlier samples
# (`{DONE@EPOCH}`, for reblame-status.py's paces), then with their progress
# compacted ("timeline: 9500/17293 (54.9%)"), then only its percentage
# ("timeline: 54.9%"), and then each of them shortened alike.
#
# Usage: compose-status.py STATUS_FILE

import os
import re
import sys

# The maximum length of an EC2 tag value (as set-status.py's).
MAX_TAG_VALUE = 256

SAMPLE = re.compile(r" \{\d+@\d+\}")
# A history tool's progress's details, but its revisions and percentage.
PROGRESS_DETAILS = re.compile(r"(\d+/\d+) revisions( \([\d.]+%\))?[^;]*")
PERCENTAGE_ONLY = re.compile(r"\d+/\d+ \(([\d.]+%)\)")


def read(path):
    try:
        with open(path) as f:
            return f.read().strip()
    except OSError:
        return ""


def compose(status, slots):
    """The tag's status from the indexing's and its slots' (a list of (name,
    status) pairs, the most recently updated first)."""
    slots = [(name, text) for name, text in slots if text]
    if not slots:
        return status[:MAX_TAG_VALUE]
    prefix = f"{status}; " if status else ""
    parts = [f"{name}: {text}" for name, text in slots]
    composed = prefix + "; ".join(parts)
    if len(composed) <= MAX_TAG_VALUE:
        return composed
    parts = [SAMPLE.sub("", part) for part in parts]
    composed = prefix + "; ".join(parts)
    if len(composed) <= MAX_TAG_VALUE:
        return composed
    parts = [PROGRESS_DETAILS.sub(lambda m: m[1] + (m[2] or ""), part) for part in parts]
    composed = prefix + "; ".join(parts)
    if len(composed) <= MAX_TAG_VALUE:
        return composed
    parts = [PERCENTAGE_ONLY.sub(r"\1", part) for part in parts]
    composed = prefix + "; ".join(parts)
    if len(composed) <= MAX_TAG_VALUE:
        return composed
    room = MAX_TAG_VALUE - len(prefix) - 2 * (len(parts) - 1)
    each = max(room // len(parts), 1)
    parts = [part if len(part) <= each else part[: max(each - 1, 0)] + "…" for part in parts]
    return (prefix + "; ".join(parts))[:MAX_TAG_VALUE]


def slots_of(status_file):
    directory = status_file + ".slots"
    try:
        names = [name for name in os.listdir(directory) if not name.startswith(".")]
    except OSError:
        return []
    found = []
    for name in names:
        path = os.path.join(directory, name)
        try:
            mtime = os.stat(path).st_mtime
        except OSError:
            continue
        found.append((mtime, name, read(path)))
    found.sort(key=lambda slot: (-slot[0], slot[1]))
    return [(name, text) for _, name, text in found]


if __name__ == "__main__":
    status_file = sys.argv[1]
    print(compose(read(status_file), slots_of(status_file)))
