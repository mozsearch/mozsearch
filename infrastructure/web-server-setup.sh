#!/usr/bin/env bash

set -x # Show commands
set -eu # Errors/undefined vars are fatal
set -o pipefail # Check all commands in a pipeline

if [ $# != 5 -a $# != 6 -a $# != 7 ]
then
    echo "usage: $0 <config-repo-path> <config-file-name> <index-path> <server-root> <log-dir> [<use_hsts>] [<nginx-cache-dir>]"
    exit 1
fi

MOZSEARCH_PATH=$(readlink -f $(dirname "$0")/..)

CONFIG_REPO=$(readlink -f $1)
CONFIG_INPUT="$2"
WORKING=$(readlink -f $3)
SERVER_ROOT=$(readlink -f $4)
LOG_DIR=$5
USE_HSTS=${6:-}
NGINX_CACHE_DIR=${7:-}

CONFIG_FILE="$SERVER_ROOT/config.json"

$MOZSEARCH_PATH/scripts/generate-config.sh $CONFIG_REPO $CONFIG_INPUT $WORKING $SERVER_ROOT

# ### The trees' own web server setup
#
# A tree can set up what its web server needs besides its index with a
# `web-server-setup` script in its config repo directory (ex: firefox-try's,
# which installs the sandbox its semantic analysis of try pushes builds them
# in), which runs here with the tree's variables (see load-vars.sh), like its
# indexing's `setup` and `build` scripts.  A failure only skips what it was
# for, not the web server.
for TREE_NAME in $(jq -r ".trees|keys_unsorted|.[]" ${CONFIG_FILE})
do
    if [ -x "$CONFIG_REPO/$TREE_NAME/web-server-setup" ]; then
        (
            . $MOZSEARCH_PATH/scripts/load-vars.sh $CONFIG_FILE $TREE_NAME
            export CONFIG_REPO MOZSEARCH_PATH
            "$CONFIG_REPO/$TREE_NAME/web-server-setup"
        ) || echo "WARNING: $TREE_NAME's web-server-setup failed."
    fi
done

# ### Create the docroot
#
# There is some awkwardness here where we create hierarchies centered on the
# docroot because nginx-setup.py is using `root` directives in a bunch of places
# where we probably should be using `alias`.  The main difference is whether the
# `location` path is used when looking on disk; if you have a location of
# "/foo/" and a request of "/foo/bar", then a `root`` of "/blah" will be
# "/blah/foo/bar" retaining the "/foo/" whereas an `alias` would be "/blah/bar".
#
# We likely want to change to using `alias` in cases where we conceptually are
# mapping a directory on a 1:1 basis.  For cases where we are mapping individual
# files, symlinks are probably still appropriate.
rm -rf $SERVER_ROOT/docroot
mkdir -p $SERVER_ROOT/docroot
DOCROOT=$(realpath $SERVER_ROOT/docroot)
NGINX_CONFIG_PATH="$SERVER_ROOT/nginx.conf"

DEFAULT_TREE_NAME=$(jq -r ".default_tree // empty" ${CONFIG_FILE})

for TREE_NAME in $(jq -r ".trees|keys_unsorted|.[]" ${CONFIG_FILE})
do
    mkdir -p $DOCROOT/file/$TREE_NAME
    mkdir -p $DOCROOT/dir/$TREE_NAME
    mkdir -p $DOCROOT/raw-analysis/$TREE_NAME
    mkdir -p $DOCROOT/raw/$TREE_NAME
    mkdir -p $DOCROOT/hyperblame/$TREE_NAME
    mkdir -p $DOCROOT/inlay-hints/$TREE_NAME
    mkdir -p $DOCROOT/spec-extensions/$TREE_NAME
    mkdir -p $DOCROOT/ui-screenshots/$TREE_NAME
    mkdir -p $DOCROOT/file-lists/$TREE_NAME/file-lists

    ln -s $WORKING/$TREE_NAME/file $DOCROOT/file/$TREE_NAME/source
    ln -s $WORKING/$TREE_NAME/dir $DOCROOT/dir/$TREE_NAME/source
    ln -s $WORKING/$TREE_NAME/analysis $DOCROOT/raw-analysis/$TREE_NAME/raw-analysis
    ln -s $WORKING/$TREE_NAME/raw $DOCROOT/raw/$TREE_NAME/raw
    ln -s $WORKING/$TREE_NAME/hyperblame $DOCROOT/hyperblame/$TREE_NAME/hyperblame
    ln -s $WORKING/$TREE_NAME/inlay-hints $DOCROOT/inlay-hints/$TREE_NAME/inlay-hints
    ln -s $WORKING/$TREE_NAME/spec-extensions $DOCROOT/spec-extensions/$TREE_NAME/spec-extensions
    ln -s $WORKING/$TREE_NAME/ui-screenshots $DOCROOT/ui-screenshots/$TREE_NAME/ui-screenshots

    for FILE_LIST in repo-files objdir-files; do
        ln -s $WORKING/$TREE_NAME/$FILE_LIST $DOCROOT/file-lists/$TREE_NAME/file-lists/$FILE_LIST
    done

    # Only update the help file if no default tree was specified OR
    # The tree was specified and this is that tree.
    if [ -z "$DEFAULT_TREE_NAME" -o "$DEFAULT_TREE_NAME" == "$TREE_NAME" ]
    then
        rm -f $DOCROOT/help.html
        ln -s $WORKING/$TREE_NAME/templates/help.html $DOCROOT
    fi
done

rm -f $DOCROOT/tree-list.js
if [[ -f $CONFIG_REPO/build-tree-list ]]; then
    $CONFIG_REPO/build-tree-list $CONFIG_REPO $DOCROOT/tree-list.js
else
    ln -s $CONFIG_REPO/tree-list.js $DOCROOT
fi

# ### Create and emplace the nginx configuration file
$MOZSEARCH_PATH/scripts/nginx-setup.py $CONFIG_FILE $DOCROOT "$USE_HSTS" "$NGINX_CACHE_DIR" "$LOG_DIR" > "$NGINX_CONFIG_PATH"

# ### Caching
#
# Iterate over the tree names in order of increasing priority so that we can
# make sure that the most important (by higher priority value) trees get their
# data cached last so if we run out of spare memory capacity, it's the less
# important trees that get their data evicted.
#
# (If we wanted decreasing priority, we would `reverse` the array after sorting.)
for TREE_NAME in $(jq -r ".trees|to_entries|sort_by(.value.priority)|.[].key" ${CONFIG_FILE})
do
    # source load-vars.sh to get our `cache_when_*` helpers.
    . $MOZSEARCH_PATH/scripts/load-vars.sh $CONFIG_FILE $TREE_NAME

    # The livegrep.idx is the most important file, so it's always the last thing
    # we cache.  These helpers also take into considerationg the "cache" setting
    # in the tree config.
    cache_when_everything crossref-extra
    cache_when_everything crossref
    cache_when_codesearch livegrep.idx
done

# ### Start (or restart) nginx with the new config
pkill -x nginx || true
nginx -c "$NGINX_CONFIG_PATH" -e stderr
