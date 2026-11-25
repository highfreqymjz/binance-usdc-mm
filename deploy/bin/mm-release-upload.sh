#!/usr/bin/env bash
# Stage a verified release over SSH. The SSH user owns the temporary upload.
set -euo pipefail
[[ $# == 2 ]] || { echo 'usage: mm-release-upload.sh RELEASE_DIR SSH_HOST' >&2; exit 64; }
release=$(cd "$1" && pwd -P)
host=$2
identity=${release##*/}
[[ $identity =~ ^[0-9a-f]{64}$ && $host =~ ^[A-Za-z0-9_][A-Za-z0-9_.@-]*$ ]] || exit 64
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
verifier=$here/mm-release-manifest.py
python3 -I "$verifier" "$release" --expected "$identity" --production >&2
basis=$(ssh -o BatchMode=yes "$host" 'set -eu
  if test -L /opt/mm/current; then
    resolved=$(readlink -e /opt/mm/current)
    sha=${resolved##*/}
    test "$resolved" = "/opt/mm/releases/$sha"
    printf "%s\n" "$sha" | grep -Eq "^[0-9a-f]{64}$"
    cd "$resolved"
    printf "%s  manifest.json\n" "$sha" | sha256sum --check --status
    printf "%s\n" "$resolved"
  elif test -e /opt/mm/current; then exit 1; fi')
options=(-az --checksum --stats --partial-dir=.rsync-partial)
if [[ -n $basis ]]; then
  [[ $basis =~ ^/opt/mm/releases/[0-9a-f]{64}$ ]] || exit 1
  options+=("--copy-dest=$basis")
fi
stage=$(ssh -o BatchMode=yes "$host" 'umask 077; mktemp -d /var/tmp/mm-upload.XXXXXXXXXX')
[[ $stage =~ ^/var/tmp/mm-upload\.[A-Za-z0-9]{10}$ ]] || exit 1
dest=$stage/$identity
echo "Staging on $host:$dest" >&2
rsync "${options[@]}" -e 'ssh -o BatchMode=yes' "$release/" "$host:$dest/" >&2
ssh -o BatchMode=yes "$host" "python3 -I - '$dest' --expected '$identity' --machine \"\$(uname -m)\" --production" < "$verifier" >&2
printf '%s\n' "$dest"
