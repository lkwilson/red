#!/bin/bash
# Works on a stopped server's /data: save it as a restic snapshot and, if $SNAPSHOT
# is set, then replace it with that snapshot. Runs in the mc-backup image as a Job
# created by control.rs, which reads the "mc-ui:" lines for progress. Until the
# "swapping" line is printed the live world is untouched.
set -euo pipefail

say() { echo "mc-ui: $*"; }

# What the backups leave out (jars, logs, ...). It isn't in a snapshot, so it must
# also survive a swap. Same default as the image's backup-loop.sh.
excludes=()
IFS=, read -ra patterns <<<"${EXCLUDES-*.jar,cache,logs,*.tmp}"
for pattern in "${patterns[@]}"; do
  excludes+=(--exclude "$pattern")
done

# Tagged like the sidecar's snapshots, so it's listed and pruned with them.
save_world() {
  restic backup --retry-lock 2m --host "$BACKUP_HOST" \
    --tag mc_backups --tag world "$@" "${excludes[@]}" /data
}

if [[ -z ${SNAPSHOT:-} ]]; then
  say "saving the world"
  save_world
  exit 0
fi

stage=/data/.mc-restore
trap 'rm -rf "$stage"' EXIT
rm -rf "$stage"

say "checking free disk space"
size=$(restic stats --no-lock --mode restore-size --json "$SNAPSHOT" | jq -e .total_size)
free=$(($(df -Pk /data | awk 'NR == 2 { print $4 }') * 1024))
# The disk is shared with every other server, so leave it plenty of room.
if ((free < size + ${MIN_FREE_BYTES:-21474836480})); then
  echo "not enough free disk space: need $size bytes plus headroom, have $free" >&2
  exit 1
fi

if [[ ${SAVE_CURRENT:-true} == true ]]; then
  say "saving the current world first"
  save_world --tag pre-restore
fi

say "downloading the restore point"
mkdir "$stage"
restic restore --retry-lock 2m "$SNAPSHOT:/data" --target "$stage/new"
if ! compgen -G "$stage/new/*/level.dat" >/dev/null; then
  echo "restore point has no world in it" >&2
  exit 1
fi

# The unpacked root folder is ours, and rsync copies its owner onto /data.
chown "$(stat -c %u:%g /data)" "$stage/new"
chmod "$(stat -c %a /data)" "$stage/new"

say "swapping in the restored world"
# Top-level dotfiles are the image's record of installed mods and loader. They
# have to keep matching the jars, which aren't restored either.
rsync -a --delete "${excludes[@]}" --exclude '/.*' "$stage/new/" /data/
sync
say "restored"
