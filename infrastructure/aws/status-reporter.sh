#!/usr/bin/env bash

# Put an indexing's status, as scripts/step-status.sh writes it in a file (with
# its slots', ex: each tree's setup's, beside each other; see
# compose-status.py), in the instance's "status" tag (see set-status.py)
# whenever it changes, at most every 30 s, so that steps can say what they're doing as often as they like
# without an EC2 API call each, and an earlier step's call can't land after a
# later one's.  index.sh starts it in the background and stops it (SIGTERM,
# then waits for it) before it exits, so that it never overwrites main.sh's
# "failed: ..." status: a push in progress finishes first (bash runs a trap
# after the command it's running), and none starts after.
#
# Usage: status-reporter.sh STATUS_FILE

set -u

STATUS_FILE=$1
INTERVAL=30
LAST=""
STOP=""
SLEEP_PID=""
trap 'STOP=1' TERM INT
while [[ -z $STOP ]]; do
    if [[ -f $STATUS_FILE ]]; then
        CURRENT=$("$AWS_ROOT/compose-status.py" "$STATUS_FILE" 2> /dev/null || cat "$STATUS_FILE" 2> /dev/null || true)
        if [[ -n $CURRENT && $CURRENT != "$LAST" ]]; then
            "$AWS_ROOT/set-status.py" "$CURRENT" > /dev/null 2>&1 || true
            LAST=$CURRENT
        fi
    fi
    [[ -z $STOP ]] || break
    # (In the background, as `wait` returns as soon as the trap runs, rather
    # than after the sleep.)
    sleep $INTERVAL &
    SLEEP_PID=$!
    wait $SLEEP_PID || true
done
[[ -z $SLEEP_PID ]] || kill $SLEEP_PID 2> /dev/null || true
