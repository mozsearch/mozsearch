#!/usr/bin/env bash

set -x # Show commands
set -eu # Errors/undefined vars are fatal
set -o pipefail # Check all commands in a pipeline

if [ $# != 3 ]
then
    echo "usage: $0 <config-repo-path> <config-file> <tree-name>"
    exit 1
fi

CONFIG_REPO=$1
CONFIG_FILE=$2
TREE_NAME=$3

# This script also depends on a `handle_tree_error` function having been defined
# by `load-vars.sh` which will log a warning/error and either return a non-zero
# (failure) exit code if the `on_error` tree mode was "halt" or a zero (success)
# exit code if the mode was "continue".
#
# We annotate a bunch of analysis-related steps with the error handler here
# because they seem potentially prone to breakage due to changes in the tree but
# where the breakage is recoverable in the sense that if we keep going, nothing
# else is likely to break.  It's possible that some of these steps failing will
# in fact turn out to be fatal later on, but we can address that as situations
# arise.

export PYTHONPATH="$MOZSEARCH_PATH/scripts${PYTHONPATH:+:${PYTHONPATH}}"

# This was previously "full" but "1" is much more readable.  Obviously change
# this back if we end up missing things.
#
# Also note that if "parallel" is used, it's necessary to add an arg pair of
# "--env RUST_BACKTRACE" unless using "env_parallel".
export RUST_BACKTRACE=1

# Each step below has an associated name, and can be skipped with the following
# environment variables:
#   SKIP
#     A comma-separated list of names.
#     Steps included in the list are skipped.
#   SKIP_UNTIL
#     Steps before the step with this name are skipped.
#
# The following steps should be handled carefully when re-running with skipping
# some steps:
#   mkdirs
#     This step removes all intermedia files/directories.
#     If you're going to skip some steps that generates analysis etc,
#     this step should also be skipped.
#   compress-outputs
#     This step compresses the output and the analysis files.
#     If you're going to resume from earlier steps that depends on the
#     raw analysis file, this step should be skipped in the initial run.
#     If SKIP_UNTIL is set, those files are automatically uncompressed,
#     But skipping the compress-outputs step in the initial run will
#     reduce the turn around time.
#
# NOTE: These environment variables has effect only to the steps inside
#       mkindex.sh.  The step comment is emitted also by other scripts.
#
# Common use cases:
#   Modify js-analyze.js and check the result:
#     SKIP=compress-outputs make review-test-repo
#     and then
#     SKIP_UNTIL=js-analyze SKIP=compress-outputs make review-test-repo
#
#   Modify crossref handling and check the output:
#     SKIP=compress-outputs make review-test-repo
#     and then
#     SKIP_UNTIL=crossref SKIP=compress-outputs make review-test-repo
#
#   Modify anything that does not affect build:
#     SKIP=compress-outputs make review-test-repo
#     and then
#     SKIP=mkdirs,build,compress-outputs make review-test-repo
should_perform() {
    # (`ONLY`: only these steps, ex: indexer-run.sh's early steps.)
    if [[ ${ONLY:-} != "" ]]; then
        if ! echo ",$ONLY," | grep ",$1," > /dev/null; then
            return 1
        fi
    fi

    if [[ ${SKIP:-} != "" ]]; then
        if echo ",$SKIP," | grep ",$1," > /dev/null; then
            echo "Skipping $1 step"
            return 1
        fi
    fi

    if [[ ${SKIP_UNTIL:-} == "$1" ]]; then
        SKIP_UNTIL=
    fi

    if [[ ${SKIP_UNTIL:-} != "" ]]; then
        echo "Skipping $1 step"
        return 1
    fi

    echo "Performing $1 step for $TREE_NAME : $(date +"%Y-%m-%dT%H:%M:%S%z")"
    # (And in an AWS indexer's status tag; the next tree's early steps, which
    # run in the background beside this tree's, in their tree's slot; see
    # step-status.sh and indexer-run.sh.)
    if [[ -n ${INDEXER_STATUS_SLOT:-} ]]; then
        $MOZSEARCH_PATH/scripts/step-status.sh "early steps: $1"
    elif [[ ${ONLY:-} == "" ]]; then
        $MOZSEARCH_PATH/scripts/step-status.sh "$TREE_NAME${INDEXER_TREE_POSITION:+ ($INDEXER_TREE_POSITION)}: $1"
    fi
    return 0
}

if should_perform "find-repo-files"; then
    $MOZSEARCH_PATH/scripts/find-repo-files.py $CONFIG_REPO $CONFIG_FILE $TREE_NAME
fi


if should_perform "mkdirs"; then
    # NOTE: This step removes all intermediate files/directories from the
    #       previous run.
    $MOZSEARCH_PATH/scripts/mkdirs.sh
else
    SKIPPED_MKDIRS=1
fi

# (Unless indexer-run.sh ran the early steps, mkdirs included, already.)
if [[ ${SKIPPED_MKDIRS:-} -eq 1 && -z ${EARLY_STEPS_DONE:-} && -z ${ONLY:-} ]]; then
    # NOTE: Given that mkdirs is skipped, the intermediate files/directories
    #       are reused from the previous run.
    #       undo the compress-outputs step, just in case the previous run
    #       didn't skip the compress-outputs step.
    $MOZSEARCH_PATH/scripts/uncompress-outputs.sh $CONFIG_FILE $TREE_NAME || handle_tree_error "uncompress-outputs.sh"
fi

if should_perform "build"; then
    $MOZSEARCH_PATH/scripts/build.sh $CONFIG_REPO $CONFIG_FILE $TREE_NAME
fi

export RUST_LOG=info

# The web analysis steps (scip-analyze, js-environments-analyze, js-, html- and
# css-analyze, js-environments-pages and document-links) can be another tree's
# (`web_analysis_from`, the producer's, indexed first), whose own make a
# snapshot of their analyses for it, which its restore (the
# web-analysis-restore step, after js-environments) takes, if it can; see
# web-analysis-share.sh.  (A failed step's analyses aren't shared.)
WEB_ANALYSIS_FROM=$(jq -r --arg tree "$TREE_NAME" '.trees[$tree].web_analysis_from // empty' "$CONFIG_FILE")
WEB_ANALYSIS_FOR=$(jq -r --arg tree "$TREE_NAME" \
    '[.trees | to_entries[] | select(.value.web_analysis_from == $tree) | .key] | join(" ")' "$CONFIG_FILE")
WEB_ANALYSIS_SHARED=
WEB_ANALYSIS_FAILED=
web_analysis_error() {
    WEB_ANALYSIS_FAILED=1
    handle_tree_error "$1"
}
# (A web analysis step, unless the tree's web analyses are another's.)
should_perform_web() {
    if [[ -n $WEB_ANALYSIS_SHARED ]]; then
        if [[ ${SKIP_UNTIL:-} == "$1" ]]; then
            SKIP_UNTIL=
        fi
        echo "Skipping $1 step (the tree's web analyses are ${WEB_ANALYSIS_FROM}'s)"
        return 1
    fi
    should_perform "$1"
}

if [[ -n $WEB_ANALYSIS_FROM$WEB_ANALYSIS_FOR ]] && should_perform "web-analysis-list"; then
    $MOZSEARCH_PATH/scripts/web-analysis-share.sh list "$CONFIG_FILE" "$TREE_NAME" ||
        handle_tree_error "web-analysis-share.sh list"
fi

# idl-analyze runs in the background while the web analysis steps do: its
# WebIDL half is one python process (1.3 minutes for firefox-disco on the
# 2026-10-27 config8 run, on one core), and they write different analysis
# files (idl-analyze reads only the build's C++ analysis, of the IDL's
# generated headers).  Its log is shown once it's waited for (the
# idl-analyze-wait step).
IDL_ANALYZE_PID=
IDL_ANALYZE_LOG=$INDEX_ROOT/idl-analyze.log
if should_perform "idl-analyze"; then
    $MOZSEARCH_PATH/scripts/idl-analyze.sh $CONFIG_FILE $TREE_NAME > "$IDL_ANALYZE_LOG" 2>&1 &
    IDL_ANALYZE_PID=$!
fi

# Transform any .scip files the config `scip_subtrees` setting tells us
# about. This does not generate any .scip files; instead it is assumed that
# they would have been generated in the config's `build` script.  It's also
# assumed that for complicated situations like firefox-main where
# merge-analyses may be required, that the scripts will handle calling
# `scip-analyze.sh` or `scip-indexer` directly and will not list them in
# `scip_subtrees`.  (For a tree whose web analyses can be another's, after
# its web-analysis-restore step, if they aren't.)
scip_analyze() {
    $MOZSEARCH_PATH/scripts/scip-analyze.sh \
        "$CONFIG_FILE" \
        "$TREE_NAME" || web_analysis_error "scip-analyze.sh"
}
SCIP_ANALYZE_DEFERRED=
if should_perform "scip-analyze"; then
    if [[ -n $WEB_ANALYSIS_FROM ]]; then
        echo "(After the web-analysis-restore step, unless the tree's web analyses are ${WEB_ANALYSIS_FROM}'s.)"
        SCIP_ANALYZE_DEFERRED=1
    else
        scip_analyze
    fi
fi

if should_perform "find-objdir-files"; then
    $MOZSEARCH_PATH/scripts/find-objdir-files.sh
fi

if should_perform "objdir-mkdirs"; then
    $MOZSEARCH_PATH/scripts/objdir-mkdirs.sh
fi

URL_MAP_PATH=$INDEX_ROOT/aliases/url-map.json
DOC_TREES_MAP=$INDEX_ROOT/doc-trees.json

# The builds' chrome maps, for the URL map.  A tree whose web analyses are
# another's (`web_analysis_from`) at the same revision takes that tree's
# chrome maps of the platforms it doesn't build too (ex: firefox-try, which
# builds linux and android, firefox-disco's mac and windows ones), so that its
# URL map, and so its JS environments (whose chrome documents' scripts the URL
# map resolves), are the producer's, as its web analyses would be: else its
# web-analysis-restore refused every run since chrome documents became JS
# environments (2026-12-06), as firefox-disco's had mac- and windows-only
# documents' (ex: hiddenWindowMac.xhtml, aboutThirdParty.html), and its web
# analysis steps ran again (~5 minutes).
CHROME_MAPS=("$INDEX_ROOT"/*.chrome-map.json)
if [[ -n $WEB_ANALYSIS_FROM ]]; then
    PRODUCER_INDEX=$(jq -r --arg tree "$WEB_ANALYSIS_FROM" '.trees[$tree].index_path // empty' "$CONFIG_FILE")
    PRODUCER_FILES=$(jq -r --arg tree "$WEB_ANALYSIS_FROM" '.trees[$tree].files_path // empty' "$CONFIG_FILE")
    PRODUCER_REV=$(git -C "$PRODUCER_FILES" rev-parse HEAD 2>/dev/null || true)
    if [[ -n $PRODUCER_INDEX && -n $PRODUCER_REV && $PRODUCER_REV == "$(git -C "$FILES_ROOT" rev-parse HEAD 2>/dev/null || true)" ]]; then
        for map in "$PRODUCER_INDEX"/*.chrome-map.json; do
            if [[ -f $map && ! -e $INDEX_ROOT/$(basename "$map") ]]; then
                echo "Taking $WEB_ANALYSIS_FROM's $(basename "$map") for the URL map."
                CHROME_MAPS+=("$map")
            fi
        done
        # (In the producer's order, by their names, as its glob sorts them
        # (sort collates as globs do), as a URL's first file is its own's.)
        mapfile -t CHROME_MAPS < <(for map in "${CHROME_MAPS[@]}"; do
            printf '%s\t%s\n' "$(basename "$map")" "$map"
        done | sort | cut -f2-)
    fi
fi

if should_perform "process-chrome-map"; then
    $MOZSEARCH_PATH/scripts/process-chrome-map.py $GIT_ROOT $URL_MAP_PATH "${CHROME_MAPS[@]}" || handle_tree_error "process-chrome-map.py"
fi

# The JS environments (after process-chrome-map, whose URL map resolves
# chrome:// and resource:// URLs), and their analysis, before js-analyze, which
# leaves out the files it analyzes.
if should_perform "js-environments"; then
    $MOZSEARCH_PATH/scripts/js-environments.sh $CONFIG_FILE $TREE_NAME || handle_tree_error "js-environments.sh"
fi

# (Its web analyses, another tree's, if they can be, once its JS environments
# are known, or its deferred scip-analyze step.)
if [[ -n $WEB_ANALYSIS_FROM ]] && should_perform "web-analysis-restore"; then
    if $MOZSEARCH_PATH/scripts/web-analysis-share.sh restore "$CONFIG_FILE" "$TREE_NAME" "$WEB_ANALYSIS_FROM"; then
        WEB_ANALYSIS_SHARED=1
    fi
fi
if [[ -n $SCIP_ANALYZE_DEFERRED && -z $WEB_ANALYSIS_SHARED ]]; then
    echo "Performing scip-analyze step for $TREE_NAME : $(date +"%Y-%m-%dT%H:%M:%S%z")"
    scip_analyze
fi

if should_perform_web "js-environments-analyze"; then
    $MOZSEARCH_PATH/scripts/js-environments-analyze.sh $CONFIG_FILE $TREE_NAME || web_analysis_error "js-environments-analyze.sh"
fi

if should_perform "summarize-test-results"; then
    $MOZSEARCH_PATH/scripts/summarize-test-results.py $INDEX_ROOT/test-results.json $INDEX_ROOT/xpcshell-issues.json $INDEX_ROOT/mochitest-issues.json || handle_tree_error "summarize-test-results.py"
fi

if should_perform_web "js-analyze"; then
    $MOZSEARCH_PATH/scripts/js-analyze.sh $CONFIG_FILE $TREE_NAME || web_analysis_error "js-analyze.sh"
elif [[ -n $WEB_ANALYSIS_SHARED && -s $INDEX_ROOT/web-analysis-js-files ]] && should_perform "js-analyze"; then
    # (But for the files whose analyses before the steps weren't the other
    # tree's, ex: C++ .inc files another platform's build compiled.)
    echo "(For the $(wc -l < $INDEX_ROOT/web-analysis-js-files) files whose analyses aren't ${WEB_ANALYSIS_FROM}'s.)"
    $MOZSEARCH_PATH/scripts/js-analyze.sh $CONFIG_FILE $TREE_NAME $INDEX_ROOT/web-analysis-js-files ||
        handle_tree_error "js-analyze.sh"
fi

if should_perform_web "html-analyze"; then
    $MOZSEARCH_PATH/scripts/html-analyze.sh $CONFIG_FILE $TREE_NAME || web_analysis_error "html-analyze.sh"
fi

if should_perform_web "css-analyze"; then
    $MOZSEARCH_PATH/scripts/css-analyze.sh $CONFIG_FILE $TREE_NAME || web_analysis_error "css-analyze.sh"
fi

# Pages' analyses of their inline scripts (js-environments-analyze's) and of
# their markup (js- and html-analyze's), merged.
if should_perform_web "js-environments-pages"; then
    $MOZSEARCH_PATH/scripts/js-environments-pages.sh $CONFIG_FILE $TREE_NAME || web_analysis_error "js-environments-pages.sh"
fi

# web-platform-tests' pages' and stylesheets' links, in their analyses.
if should_perform_web "document-links"; then
    $MOZSEARCH_PATH/scripts/document-links.sh $CONFIG_FILE $TREE_NAME || web_analysis_error "document-links.sh"
fi

# (The web analyses, for the trees whose analyses are this one's.)
if [[ -n $WEB_ANALYSIS_FOR ]] && should_perform "web-analysis-snapshot"; then
    $MOZSEARCH_PATH/scripts/web-analysis-share.sh snapshot "$CONFIG_FILE" "$TREE_NAME" "$WEB_ANALYSIS_FAILED" ||
        handle_tree_error "web-analysis-share.sh snapshot"
fi

if [[ -n $IDL_ANALYZE_PID ]]; then
    echo "Performing idl-analyze-wait step for $TREE_NAME : $(date +"%Y-%m-%dT%H:%M:%S%z")"
    IDL_ANALYZE_STATUS=0
    wait $IDL_ANALYZE_PID || IDL_ANALYZE_STATUS=$?
    cat "$IDL_ANALYZE_LOG"
    rm -f "$IDL_ANALYZE_LOG"
    if [[ $IDL_ANALYZE_STATUS != 0 ]]; then
        handle_tree_error "idl-analyze.sh"
    fi
fi

if should_perform "ipdl-analyze"; then
    $MOZSEARCH_PATH/scripts/ipdl-analyze.sh $CONFIG_FILE $TREE_NAME || handle_tree_error "ipdl-analyze.sh"
fi

if should_perform "toml-analyze"; then
    $MOZSEARCH_PATH/scripts/toml-analyze.sh $CONFIG_FILE $TREE_NAME || handle_tree_error "toml-analyze.sh"
fi

if should_perform "semantic-analyze"; then
    $MOZSEARCH_PATH/scripts/semantic-analyze.sh $CONFIG_FILE $TREE_NAME || handle_tree_error "semantic-analyze.sh"
fi

# (Its UI screenshots, once its markup's UI elements are analyzed, by the
# files defining them; see ui-screenshots.sh.)
if should_perform "ui-screenshots"; then
    $MOZSEARCH_PATH/scripts/ui-screenshots.sh $CONFIG_REPO $CONFIG_FILE $TREE_NAME || handle_tree_error "ui-screenshots.sh"
fi

if should_perform "spec-analyze"; then
    $MOZSEARCH_PATH/scripts/spec-analyze.sh $CONFIG_REPO $CONFIG_FILE $TREE_NAME || handle_tree_error "spec-analyze.sh"
fi

if should_perform "mozbuild-analyze"; then
    $MOZSEARCH_PATH/scripts/mozbuild-analyze.sh $CONFIG_FILE $TREE_NAME || handle_tree_error "mozbuild-analyze.sh"
fi

if should_perform "metadata-analyze"; then
    $MOZSEARCH_PATH/scripts/metadata-analyze.sh $CONFIG_FILE $TREE_NAME || handle_tree_error "metadata-analyze.sh"
fi

ANALYSIS_FILES_PATH=$INDEX_ROOT/all-analysis-files

if should_perform "generate-analsysis-files-list"; then
    $MOZSEARCH_PATH/scripts/generate-analsysis-files-list.sh $ANALYSIS_FILES_PATH || handle_tree_error "generate-analsysis-files-list.sh"
fi

if should_perform "replace-aliases"; then
    $MOZSEARCH_PATH/scripts/replace-aliases.sh $ANALYSIS_FILES_PATH || handle_tree_error "replace-aliases.sh"
fi

if should_perform "annotate-gc"; then
    $MOZSEARCH_PATH/scripts/annotate-gc.sh $ANALYSIS_FILES_PATH || handle_tree_error "annotate-gc.sh"
fi

if should_perform "crossref"; then
    # crossref failures always need to be fatal because their outputs are required.
    $MOZSEARCH_PATH/scripts/crossref.sh $CONFIG_FILE $TREE_NAME $ANALYSIS_FILES_PATH
fi

if should_perform "token-names"; then
    # The token-name index of the tree's history, if it has one (see
    # tools/src/file_format/token_names.rs).
    build-token-names $CONFIG_FILE $TREE_NAME || handle_tree_error "build-token-names"
fi

if should_perform "output"; then
    $MOZSEARCH_PATH/scripts/output.sh $CONFIG_REPO $CONFIG_FILE $TREE_NAME $URL_MAP_PATH $DOC_TREES_MAP || handle_tree_error "output.sh"
fi

if should_perform "raw-generated"; then
    $MOZSEARCH_PATH/scripts/raw-generated.sh $CONFIG_FILE $TREE_NAME || handle_tree_error "raw-generated.sh"
fi

if should_perform "build-codesearch"; then
    $MOZSEARCH_PATH/scripts/build-codesearch.py $CONFIG_FILE $TREE_NAME || handle_tree_error "build-codesearch.py"
fi

if should_perform "compress-outputs"; then
    # This depends on INDEX_ROOT already being available.  The script doesn't
    # actually care about CONFIG_FILE or TREE_NAME, but it's helpful to
    # `indexer-logs-analyze.sh`.
    $MOZSEARCH_PATH/scripts/compress-outputs.sh $CONFIG_FILE $TREE_NAME || handle_tree_error "compress-outputs.sh"
fi

if should_perform "codesearch-start"; then
    # Check the resulting index for correctness, but there's no webserver so the
    # 4th argument needs to be empty.  We now also need the livegrep server to be
    # available, so start that first.
    codesearchctl $CONFIG_FILE start $TREE_NAME
fi

if should_perform "check-index"; then
    $MOZSEARCH_PATH/scripts/check-index.sh $CONFIG_FILE $TREE_NAME "filesystem" ""
fi

if should_perform "codesearch-stop"; then
    # And we want to stop it after.  It's possible if we errored above that it will
    # still be hanging around, but codesearch.py always stops an existing server
    # first, so we're not really concerned about this affecting a re-run of the
    # indexing process.
    codesearchctl $CONFIG_FILE stop $TREE_NAME
fi
