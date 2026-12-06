#!/usr/bin/env bash

set -x # Show commands
set -eu # Errors/undefined vars are fatal
set -o pipefail # Check all commands in a pipeline

if [ $# -ne 3 ]
then
    echo "Usage: ui-screenshots.sh config-repo config-file.json tree_name"
    exit 1
fi

CONFIG_REPO=$(realpath $1)
CONFIG_FILE=$(realpath $2)
TREE_NAME=$3

# The tree's UI screenshots (see ui-screenshots.py), if its config says which
# Taskcluster task took them, and of which revision, in
# <tree>/ui-screenshots.json ({"task": ..., "revision": ..., "bundle": ...}),
# with their bundle's key in the searchfox.repositories bucket, if they have
# one (see ui-screenshots-bundle.sh), else from the task's artifacts; a
# prototype, so their failure (ex: the task's artifacts expired) is only a
# warning.
SETTINGS=$CONFIG_REPO/$TREE_NAME/ui-screenshots.json
if [ ! -f "$SETTINGS" ]; then
    echo "No UI screenshots for $TREE_NAME."
    exit 0
fi
TASK=$(jq -r .task "$SETTINGS")
REVISION=$(jq -r .revision "$SETTINGS")
BUNDLE=$(jq -r '.bundle // empty' "$SETTINGS")
BUNDLE_ARGS=()
if [ -n "$BUNDLE" ]; then
    BUNDLE_ARGS=(--bundle "https://s3-us-west-2.amazonaws.com/searchfox.repositories/$BUNDLE")
fi

rm -rf "$INDEX_ROOT/ui-screenshots"
$MOZSEARCH_PATH/scripts/ui-screenshots.py --task "$TASK" "${BUNDLE_ARGS[@]}" --revision "$REVISION" \
    --url-map "$INDEX_ROOT/aliases/url-map.json" --analysis "$INDEX_ROOT/analysis" \
    --out "$INDEX_ROOT/ui-screenshots" --cache "$INDEX_ROOT/ui-screenshots-cache" \
    --git-root "$GIT_ROOT" ||
    echo "WARNING: The UI screenshots of task $TASK couldn't be ingested."
rm -rf "$INDEX_ROOT/ui-screenshots-cache"
