#!/usr/bin/env python3

# Show the status of blame/history rebuilding ("reblame") instances launched by
# trigger_blame_rebuild.py, costly maintenance instances launched by
# trigger_costly_maintenance.py, and indexers launched by trigger_indexer.py
# (whose status says their current tree and step; see scripts/step-status.sh),
# without ssh-ing into them: their state and the
# status they record in their "status" tag as they go (see set-status.py; ex:
# "timeline: 1200/5000 revisions (24.0%), 350/min, ETA 11m"), and the most
# recent of their logs, which are uploaded to S3 when they finish or fail.
# (Terminated instances are only listed for about an hour.)  A history tool's
# status also has the revisions it had done hours before, `{DONE@EPOCH}` (see
# build-history.py's `Progress.PACE_WINDOW`), which is shown as its pace since
# then, which, unlike its rate, has the waits between its chunks (ex: for
# repacks), and when it would finish at that pace.
#
# Usage: reblame-status.py [--logs N] [--tail [KEY]]
#   --logs N: How many recent logs to list (default 5).
#   --tail [KEY]: Print the end of the log with the given key (default: the
#     most recent).

import argparse
from datetime import datetime, timedelta, timezone
import gzip
import re

import boto3
import aws_credentials  # (Before using boto3; see there.)

# The tag keys of the instances, with the prefixes of their logs, and the
# names in their failure logs' keys (see upload-log.sh and main.sh).
KINDS = {
    'blame-builder': ('reblame-', 'rebuild-blame'),
    'costly-maintenance': ('costly-maintenance-', 'costly-maintenance'),
}
# And indexers, whose instances are listed, but not their logs, which the
# release channels' daily runs would crowd the others out of.
INSTANCE_KINDS = list(KINDS) + ['indexer']
LOG_BUCKET = 'indexer-logs'

# A history tool's progress in a status, with its earlier sample (see above).
# (With its tree's name before it, an indexer's setup's, as several trees' can
# be in a status at once; see compose-status.py.)
PROGRESS = re.compile(r'(?:(?P<tree>[\w.-]+): )?(?P<label>[\w-]+): (?P<done>\d+)/(?P<total>\d+) revisions[^;{]*'
                      r'\{(?P<then>\d+)@(?P<at>\d+)\}')
SAMPLE = re.compile(r' \{\d+@\d+\}')


def age(when, now):
    return duration((now - when).total_seconds())


def duration(seconds):
    seconds = int(seconds)
    days, seconds = divmod(seconds, 86400)
    hours, seconds = divmod(seconds, 3600)
    minutes = seconds // 60
    if days:
        return f'{days}d {hours}h'
    if hours:
        return f'{hours}h {minutes}m'
    return f'{minutes}m'


def show_instances(now):
    ec2 = boto3.resource('ec2')
    instances = list(ec2.instances.filter(Filters=[{'Name': 'tag-key', 'Values': INSTANCE_KINDS}]))
    if not instances:
        print('No reblame, costly maintenance or indexer instances.')
        return
    for instance in sorted(instances, key=lambda i: i.launch_time):
        tags = {tag['Key']: tag['Value'] for tag in instance.tags or []}
        kind = next(kind for kind in INSTANCE_KINDS if kind in tags)
        print(f"{instance.id} ({kind}) {instance.instance_type} {instance.state['Name']}, "
              f"up {age(instance.launch_time, now)}, channel {tags.get('channel')}, "
              f"{tags.get('cfile')} on {tags.get('branch')}")
        status = tags.get('status')
        if status:
            updated = tags.get('status-updated')
            when = ''
            if updated:
                when = f' ({age(datetime.fromisoformat(updated), now)} ago)'
            print(f'  status{when}: {SAMPLE.sub("", status)}')
            if updated:
                for line in paces(status, datetime.fromisoformat(updated)):
                    print(f'  {line}')


def paces(status, updated):
    """Lines saying each history tool's pace since its earlier sample, and
    when it would finish at it, from its status recorded at `updated`."""
    lines = []
    for m in PROGRESS.finditer(status):
        done, total, then = int(m['done']), int(m['total']), int(m['then'])
        span = updated.timestamp() - int(m['at'])
        if span <= 0 or done <= then:
            continue
        per_second = (done - then) / span
        finish = updated + timedelta(seconds=(total - done) / per_second)
        label = f"{m['tree']} {m['label']}" if m['tree'] else m['label']
        line = (f"{label}: {60 * per_second:.0f}/min over the last {duration(span)}, "
                f"waits included: done around {finish:%Y-%m-%d %H:%M} UTC")
        if m['label'] == 'timeline':
            line += ", then the history's final repack and upload"
        lines.append(line)
    return lines


def recent_logs(s3):
    logs = []
    prefixes = [prefix for prefix, _ in KINDS.values()]
    for prefix in prefixes + ['failed-']:
        paginator = s3.get_paginator('list_objects_v2')
        for page in paginator.paginate(Bucket=LOG_BUCKET, Prefix=prefix):
            for obj in page.get('Contents', []):
                # Failure logs are for every kind of run; keep ours.
                if prefix == 'failed-' and not any(name in obj['Key'] for _, name in KINDS.values()):
                    continue
                logs.append(obj)
    return sorted(logs, key=lambda obj: obj['LastModified'], reverse=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--logs', type=int, default=5)
    parser.add_argument('--tail', nargs='?', const='', metavar='KEY')
    args = parser.parse_args()

    now = datetime.now(timezone.utc)
    show_instances(now)

    s3 = boto3.client('s3')
    logs = recent_logs(s3)
    if args.logs:
        print()
        print(f'Recent reblame and costly maintenance logs (s3://{LOG_BUCKET}/):' if logs
              else 'No reblame or costly maintenance logs.')
        for obj in logs[:args.logs]:
            print(f"  {obj['Key']} ({obj['Size'] / 1e6:.1f} MB, {age(obj['LastModified'], now)} ago)")

    if args.tail is not None:
        key = args.tail or (logs[0]['Key'] if logs else None)
        if not key:
            return
        body = s3.get_object(Bucket=LOG_BUCKET, Key=key)['Body'].read()
        lines = gzip.decompress(body).decode('utf-8', 'replace').splitlines()
        print()
        print(f'The end of {key}:')
        for line in lines[-40:]:
            print(f'  {line}')


if __name__ == '__main__':
    main()
