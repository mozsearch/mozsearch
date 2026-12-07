#!/usr/bin/env bash

set -eu # Errors/undefined vars are fatal
set -o pipefail # Check all commands in a pipeline

if [ $# -ne 4 ]
then
    echo "Usage: ui-screenshots-bundle.sh TASK_ID REVISION CONFIG_REPO TREE"
    echo
    echo "Bundles the UI screenshots of TASK_ID (a mozscreenshots task with its"
    echo "annotations, of REVISION; see ui-screenshots.py), uploads the bundle"
    echo "to s3://searchfox.repositories/ui-screenshots/ (publicly readable; it"
    echo "needs AWS credentials which can), and points TREE's"
    echo "CONFIG_REPO/TREE/ui-screenshots.json at it, for indexing (see"
    echo "ui-screenshots.sh), since try's tasks' artifacts expire in weeks."
    exit 1
fi

TASK=$1
REVISION=$2
CONFIG_REPO=$(realpath "$3")
TREE=$4

KEY="ui-screenshots/$TREE-$TASK.tar.lz4"
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

"$(dirname "$0")/ui-screenshots.py" --task "$TASK" --make-bundle "$WORK/bundle.tar.lz4" \
    --cache "$WORK/cache"
aws s3 cp "$WORK/bundle.tar.lz4" "s3://searchfox.repositories/$KEY" --acl public-read --only-show-errors
jq -n --arg task "$TASK" --arg revision "$REVISION" --arg bundle "$KEY" \
    '{task: $task, revision: $revision, bundle: $bundle}' \
    > "$CONFIG_REPO/$TREE/ui-screenshots.json"
echo "Uploaded s3://searchfox.repositories/$KEY; commit $CONFIG_REPO/$TREE/ui-screenshots.json."
