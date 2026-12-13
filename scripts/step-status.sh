#!/usr/bin/env bash

# Record what an indexing is doing, for the instance's "status" tag: its
# arguments, as a short status, in $INDEXER_STATUS_FILE, which an AWS indexer's
# index.sh sets and whose status-reporter.sh puts in the tag when it changes,
# at most every 30 s (see infrastructure/aws/set-status.py and
# reblame-status.py, which shows it).  Nothing if INDEXER_STATUS_FILE isn't set
# (ex: in the container's runs).  Best effort: it never fails its caller.
#
# With INDEXER_STATUS_SLOT set (ex: a tree's name, for its setup, which runs
# beside other setup groups' trees; see infrastructure/indexer-setup.sh), the
# status is that slot's, in $INDEXER_STATUS_FILE.slots/SLOT, rather than the
# indexing's own, so that parallel setups' statuses don't overwrite each other:
# status-reporter.sh shows the indexing's with its slots' (see
# compose-status.py).
#
# Usage: step-status.sh MESSAGE...
#        step-status.sh --progress MESSAGE...
#        step-status.sh --clear
# The first says since when (the step's start); --progress is for a tool's
# progress reports, which say it themselves (ex: build-history.py's, as its
# --status-command, with the tree it's for, `$TREE_NAME`, unless the slot
# says it); --clear removes the slot's status (ex: when its tree's setup is
# done).

[[ -n "${INDEXER_STATUS_FILE:-}" ]] || exit 0

FILE=$INDEXER_STATUS_FILE
if [[ -n "${INDEXER_STATUS_SLOT:-}" ]]; then
    mkdir -p "$INDEXER_STATUS_FILE.slots" 2> /dev/null || exit 0
    FILE=$INDEXER_STATUS_FILE.slots/$INDEXER_STATUS_SLOT
fi

if [[ ${1:-} == "--clear" ]]; then
    [[ -z "${INDEXER_STATUS_SLOT:-}" ]] || rm -f "$FILE"
    exit 0
elif [[ ${1:-} == "--progress" ]]; then
    shift
    if [[ -n "${INDEXER_STATUS_SLOT:-}" ]]; then
        MESSAGE="$*"
    else
        MESSAGE="${TREE_NAME:+$TREE_NAME: }$*"
    fi
else
    MESSAGE="$* (since $(date -u +%H:%M) UTC)"
fi
# (Written whole, then renamed, so that the reporter never reads half of it;
# a slot's beside it as a dotfile, which compose-status.py leaves out.)
TMP="$(dirname "$FILE")/.$(basename "$FILE").$$"
{ printf '%s\n' "$MESSAGE" > "$TMP" && mv -f "$TMP" "$FILE"; } 2> /dev/null || rm -f "$TMP"
exit 0
