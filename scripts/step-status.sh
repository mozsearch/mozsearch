#!/usr/bin/env bash

# Record what an indexing is doing, for the instance's "status" tag: its
# arguments, as a short status, in $INDEXER_STATUS_FILE, which an AWS indexer's
# index.sh sets and whose status-reporter.sh puts in the tag when it changes,
# at most every 30 s (see infrastructure/aws/set-status.py and
# reblame-status.py, which shows it).  Nothing if INDEXER_STATUS_FILE isn't set
# (ex: in the container's runs).  Best effort: it never fails its caller.
#
# Usage: step-status.sh MESSAGE...
#        step-status.sh --progress MESSAGE...
# The first says since when (the step's start); --progress is for a tool's
# progress reports, which say it themselves (ex: build-history.py's, as its
# --status-command, with the tree it's for, `$TREE_NAME`).

[[ -n "${INDEXER_STATUS_FILE:-}" ]] || exit 0

if [[ ${1:-} == "--progress" ]]; then
    shift
    MESSAGE="${TREE_NAME:+$TREE_NAME: }$*"
else
    MESSAGE="$* (since $(date -u +%H:%M) UTC)"
fi
# (Written whole, then renamed, so that the reporter never reads half of it.)
TMP="$INDEXER_STATUS_FILE.$$"
{ printf '%s\n' "$MESSAGE" > "$TMP" && mv -f "$TMP" "$INDEXER_STATUS_FILE"; } 2> /dev/null || rm -f "$TMP"
exit 0
