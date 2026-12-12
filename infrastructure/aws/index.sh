#!/usr/bin/env bash

set -x # Show commands
set -eu # Errors/undefined vars are fatal
set -o pipefail # Check all commands in a pipeline

if [ $# != 6 ]
then
    echo "usage: $0 <branch> <channel> <mozsearch-repo-url> <config-repo-url> <config-repo-path> <config-file-name>"
    exit 1
fi

SCRIPT_PATH=$(readlink -f "$0")
MOZSEARCH_PATH=$(dirname "$SCRIPT_PATH")/../..

BRANCH=$1
CHANNEL=$2
MOZSEARCH_REPO_URL=$3
CONFIG_REPO_URL=$4
CONFIG_REPO_PATH=$(readlink -f $5)
CONFIG_FILE_NAME="$6"

EC2_INSTANCE_ID=$(ec2metadata --instance-id)

# Find the revisions we actually checked out so that we can pass these to the
# web server because indexer and web server are a matched pair and we don't
# randomly want it running a different revision!
pushd mozsearch
MOZSEARCH_REV=$(git rev-parse HEAD)
popd

pushd config
CONFIG_REV=$(git rev-parse HEAD)
popd

echo "Branch is $BRANCH"
echo "  mozsearch repo $MOZSEARCH_REPO_URL rev is $MOZSEARCH_REV"
echo "  config repo $CONFIG_REPO_URL rev is $CONFIG_REV"
echo "Channel is $CHANNEL"

# What the indexing is doing goes in the instance's status tag, for
# reblame-status.py: its steps write it in a file (see scripts/step-status.sh,
# also setup's history tools' progress, by HISTORY_STATUS_COMMAND), which
# status-reporter.sh puts in the tag when it changes.  It's stopped before this
# script exits, so that it never overwrites main.sh's "failed: ..." status.
export INDEXER_STATUS_FILE=$HOME/indexer-status
export HISTORY_STATUS_COMMAND="$MOZSEARCH_PATH/scripts/step-status.sh --progress"
STEP_STATUS=$MOZSEARCH_PATH/scripts/step-status.sh
$STEP_STATUS "attaching the index volume"
$AWS_ROOT/status-reporter.sh "$INDEXER_STATUS_FILE" &
STATUS_REPORTER_PID=$!
stop_status_reporter() {
    if [[ -n ${STATUS_REPORTER_PID:-} ]]; then
        kill $STATUS_REPORTER_PID 2> /dev/null || true
        wait $STATUS_REPORTER_PID 2> /dev/null || true
        STATUS_REPORTER_PID=""
    fi
}
trap stop_status_reporter EXIT

VOLUME_ID=$($AWS_ROOT/attach-index-volume.py $CHANNEL $EC2_INSTANCE_ID "$CONFIG_REPO_PATH/$CONFIG_FILE_NAME")

# Since we know the volume id and it's exposed as the `SerialNumber` in the JSON
# structure (see above), we can look that up here too.  Note that we need to
# remove the/any dash from the volume id.
JQ_QUERY=".Devices[] | select(.SerialNumber == \"${VOLUME_ID/-/}\") | .DevicePath"

set +o pipefail   # The grep command below can return nonzero, so temporarily allow pipefail
for (( i = 0; i < 3600; i++ ))
do
    EBS_NVME_DEV=$(sudo nvme list -o json | jq --raw-output "$JQ_QUERY")
    if [[ $EBS_NVME_DEV ]]
    then break
    fi
    sleep 1
done
set -o pipefail

echo "Index volume detected"

# Create the "index-ebs" directory where the byproducts of indexing will
# permanently live.
# (Without ext4's root reservation; see mkscratch.sh.)
sudo mkfs -t ext4 -m 0 $EBS_NVME_DEV
sudo mkdir /index-ebs
sudo mount $EBS_NVME_DEV /index-ebs
sudo chown ubuntu.ubuntu /index-ebs

# Do indexer setup locally on disk.
$STEP_STATUS "setting up the trees (clones, downloads, histories)"
$MOZSEARCH_PATH/infrastructure/indexer-setup.sh $CONFIG_REPO_PATH $CONFIG_FILE_NAME /index
$STEP_STATUS "indexing"
case "$CHANNEL" in
release* )
    # Only upload files on release channels.
    $MOZSEARCH_PATH/infrastructure/indexer-upload.sh $CONFIG_REPO_PATH /index
    ;;
* )
    ;;
esac
# Now actually run the indexing.  If /index is the size of the volume (see
# mkscratch.sh, which then also made /scratch), the index is built in place
# there, and copied to the volume at the block level when it's done (below).
# Otherwise, the scripts move each tree's index to the volume as it completes.
# Either way, the web server mounts the volume at /index, to provide
# consistency of absolute paths because we use git-worktree.
if mountpoint -q /scratch; then
    IN_PLACE=1
    INDEX_FS=/index
    $MOZSEARCH_PATH/infrastructure/indexer-run.sh $CONFIG_REPO_PATH /index
else
    IN_PLACE=""
    INDEX_FS=/index-ebs
    $MOZSEARCH_PATH/infrastructure/indexer-run.sh $CONFIG_REPO_PATH /index /index-ebs
fi
case "$CHANNEL" in
release* )
    # And what indexing updated which the next indexing reuses (ex: caches).
    $MOZSEARCH_PATH/infrastructure/indexer-upload.sh $CONFIG_REPO_PATH /index upload-after-index
    ;;
* )
    ;;
esac

date
echo "Indexing complete"
$STEP_STATUS "indexed; carrying over imports and crash sets"

# The spec pull requests which the channel's web server imported, for the new
# one to import again, since they're only on the old one's index volume (see
# carry-over-imports.py).
$AWS_ROOT/carry-over-imports.py $CHANNEL $CONFIG_REPO_PATH /index/config.json $INDEX_FS ||
    echo "WARNING: The imported spec pull requests couldn't be carried over."
# And the crash sets (see carry-over-crash-sets.py), within the space the nginx
# cache leaves (see below).
$AWS_ROOT/carry-over-crash-sets.py $CHANNEL /index/config.json $INDEX_FS ||
    echo "WARNING: The crash sets couldn't be carried over."

# Copy indexing log to index mount so it's easy to get to from the
# web server instance
cp ~ubuntu/index-log $INDEX_FS/index-log
if [[ $IN_PLACE ]]; then
    # (As indexer-run.sh does when moving the index; see there.)
    cp -f /index/config.json /index/indexed-config.json
fi

AVAIL_IN_KB=$(df --output=avail $INDEX_FS | tail -1)
NGINX_CACHE_IN_KB=$((20 * 1024 * 1024))
if [[ $AVAIL_IN_KB -lt $NGINX_CACHE_IN_KB ]]; then
    echo ""
    echo "The $INDEX_FS volume does not have sufficient space for the nginx cache."
    echo "  available: $AVAIL_IN_KB kB"
    echo "   required: $NGINX_CACHE_IN_KB kB"
    exit 1
fi

# Because it's possible for shells to be in the "/index-ebs" dir and for this to
# cause problems unmounting /index-ebs (:asuth has done this a lot...), terminate
# all extant ssh sessions for our normal user as a one-off.  This does not
# preclude logging back in.
#
# pkill returns an exit status of 1 if no processes matched, so we need to make
# sure that we don't care about the exit code as this is just a hygiene measure,
# we don't actually expect for there to usually be sshd instances.
pkill -u ubuntu sshd || true
# And then sleep a little just in case there's some cleanup time required.
sleep 1
sudo umount /index-ebs

if [[ $IN_PLACE ]]; then
    # Copy the index to the volume at the block level: e2image copies the index
    # filesystem's used blocks to the volume, which has its size (see
    # mkscratch.sh), in big sequential writes, which only the volume's
    # throughput bounds, rather than its millions of files one by one, which
    # its IOPS bound.  (/index is mounted again afterwards for the web server's
    # checks, which read its config.json; see web-server-check.sh.)
    date
    $STEP_STATUS "copying the index to its volume"
    INDEX_DEV=$(findmnt -n -o SOURCE /index)
    if ! sudo umount /index; then
        sudo fuser -vm /index || true
        exit 1
    fi
    sudo e2image -ra $INDEX_DEV $EBS_NVME_DEV
    # (Before the volume is detached.)
    sync
    sudo mount $INDEX_DEV /index
    date
fi

$AWS_ROOT/detach-volume.py $EC2_INSTANCE_ID $VOLUME_ID
$STEP_STATUS "starting the web server"
# Path notes:
# - "/index" is passed below to be the 2nd arg to web-server-check.sh which
#   is used exclusively for its config.json file which stuck around.
$AWS_ROOT/trigger-web-server.py \
    $CHANNEL \
    $MOZSEARCH_REPO_URL \
    $MOZSEARCH_REV \
    $CONFIG_REPO_URL \
    $CONFIG_REV \
    $CONFIG_FILE_NAME \
    $VOLUME_ID \
    "$MOZSEARCH_PATH/infrastructure/web-server-check.sh" \
    $CONFIG_REPO_PATH \
    "/index" \
    $BRANCH

case "$CHANNEL" in
release* )
    DEST_EMAIL="searchfox-aws@mozilla.com"
    ;;
* )
    # For dev-channel runs, send emails to the author of the HEAD commit in the
    # repo.
    DEST_EMAIL=$(git --git-dir="$MOZSEARCH_PATH/.git" show --format="%aE" --no-patch HEAD)
    ;;
esac

$AWS_ROOT/send-warning-email.py "$AWS_ROOT/warning-suppression.patterns" "$CHANNEL/$BRANCH" "$DEST_EMAIL" /home/ubuntu/index-log

LOG_KEY=$($AWS_ROOT/upload-log.sh index "${CHANNEL}_${CONFIG_FILE_NAME%.*}")
stop_status_reporter
$AWS_ROOT/set-status.py "done; the log is indexer-logs/$LOG_KEY; terminating"

case "$CHANNEL" in
release* )
    # Don't send completion email notification for release channel.
    ;;
* )
    $AWS_ROOT/send-done-email.py "$CHANNEL/$BRANCH" "$DEST_EMAIL"
    ;;
esac

# Give logger time to catch up
sleep 30
$AWS_ROOT/terminate-indexer.py $EC2_INSTANCE_ID
