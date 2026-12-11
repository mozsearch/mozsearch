#!/usr/bin/env bash

# This script generates analysis data from the scip indices referenced in the
# config JSON.

set -x # Show commands
set -eu # Errors/undefined vars are fatal
set -o pipefail # Check all commands in a pipeline

if [ $# -lt 2 ]
then
    echo "Usage: scip-analyze.sh config-file.json tree_name"
    exit 1
fi

CONFIG_FILE=$(realpath $1)
TREE_NAME=$2

SCIP_TREE_INFO=$(jq -Mc ".trees[\"${TREE_NAME}\"]" ${CONFIG_FILE})
files_path=$(jq -Mr '.files_path' <<< "$SCIP_TREE_INFO")
index_path=$(jq -Mr '.index_path' <<< "$SCIP_TREE_INFO")

# Extract the list of scip_subtrees for our tree of interest.  We extract each
# full POJO object rather than its keys in this pass because we explicitly allow
# for the empty string as a value but the `read` command does not like that.
# This also arguably allows for some extra flexibility when processing inside
# the loop, which is part of why we moved to this.  (Another option, previously
# used is that we could avoid passing `-r` which would leave the strings quoted,
# but then re-interpreting them inside the loop is a hassle and the cleanest
# option was invoking jq again with `-r`, but then we might as well be picking
# out of the object.)
SCIP_SUBTREE_INFOS=$(jq -Mc ".scip_subtrees | to_entries? | .[]?" <<< "$SCIP_TREE_INFO")

# Note: This structuring avoids use of a pipe and sub-shells which allows us to
# mutate global variables if we want.
if [[ $SCIP_SUBTREE_INFOS ]]; then
  while read -r subtree_obj; do
    scip_index_path=$(jq -Mr '.value.scip_index_path' <<< "$subtree_obj")
    scip_index_path2=$(jq -Mr '.value.scip_index_path2' <<< "$subtree_obj")
    scip-indexer \
      --sources-dir "$files_path" \
      --target-dir "$index_path/analysis" \
      "${scip_index_path}" \
      "${scip_index_path2}"
  done <<< "$SCIP_SUBTREE_INFOS"
fi
