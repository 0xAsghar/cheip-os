#!/bin/sh
# Builds the postmarketOS side of the realme Pad RMP2103 port.
#   build.sh <pmaports-dir> <repo-dir>
#
# - device-realme-rmp2103: deviceinfo + kernel-cmdline.conf (from this folder)
# - linux-realme-rmp2103: mt6768-mainline/linux at the pinned commit, plus
#   kernel/*.patch and kernel/config-realme-rmp2103.aarch64
#
# The Port images workflow runs it after the Cheip OS packages step; the
# device package goes into aports first (the workflow copies it too). Then
# the workflow runs pmbootstrap install, which uses the built kernel package.
# Nothing here contains vendor files.
set -eu

HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../.." && pwd)
APORTS=${1:-}
REPO=${2:-$ROOT}
[ -n "$APORTS" ] || APORTS=$(${PMB:-pmbootstrap} config aports)
PMB=${PMB:-pmbootstrap}

DEV=device-realme-rmp2103
KERN=linux-realme-rmp2103
DEST="$APORTS/device/testing"

# 1. Device package: deviceinfo, kernel-cmdline.conf.
rm -rf "$DEST/$DEV"
cp -r "$HERE/$DEV" "$DEST/$DEV"

# 2. Kernel package: APKBUILD, our config and the numbered patch series.
rm -rf "$DEST/$KERN"
cp -r "$HERE/pmaports/$KERN" "$DEST/$KERN"
cp "$HERE/kernel/config-realme-rmp2103.aarch64" "$DEST/$KERN/"
cp "$HERE"/kernel/*.patch "$DEST/$KERN/"

# 3. Prefetch the kernel source tarball into pmbootstrap's distfiles cache.
#    GitHub answers 429 to big archive downloads, so fetch the pinned commit
#    from mt6768-mainline/linux with git (depth 1) and archive it. This yields
#    the same file as GitHub's auto-generated tarball, byte for byte, without
#    needing a token. A cached file makes abuild checksum/build skip the
#    network entirely.
WORK=$($PMB config work)
echo "WORK=[$WORK]" >&2
CACHE="$WORK/cache_distfiles"
mkdir -p "$CACHE"
ls -ld "$CACHE" >&2
touch "$CACHE/.wtest" && echo "cache writable" >&2 && rm -f "$CACHE/.wtest"
TAG=$(sed -n 's/^_tag="\([^"]*\)"/\1/p' "$DEST/$KERN/APKBUILD" | head -n1)
[ -n "$TAG" ] || { echo "could not read _tag from APKBUILD" >&2; exit 1; }
TARBALL="$CACHE/$TAG.tar.gz"
REPO_URL="https://github.com/mt6768-mainline/linux"
if [ ! -s "$TARBALL" ]; then
  i=0
  until [ -s "$TARBALL" ]; do
    i=$((i + 1))
    if [ "$i" -ge 6 ]; then
      echo "kernel source fetch failed after $i tries" >&2
      exit 1
    fi
    echo "fetching kernel source (try $i)" >&2
    rm -f "$TARBALL.tmp"
    TMP=$(mktemp -d)
    ok=0
    if git init -q "$TMP" >/dev/null 2>&1 && \
       git -C "$TMP" remote add origin "$REPO_URL" >/dev/null 2>&1 && \
       git -C "$TMP" fetch --depth 1 origin "$TAG" >/dev/null 2>&1; then
      if git -C "$TMP" archive --format=tar --prefix="linux-$TAG/" FETCH_HEAD 2>/dev/null | gzip -cn > "$TARBALL.tmp"; then
        if [ -s "$TARBALL.tmp" ]; then
          mv "$TARBALL.tmp" "$TARBALL"
          ok=1
        fi
      fi
    fi
    rm -rf "$TMP"
    if [ "$ok" -ne 1 ]; then
      rm -f "$TARBALL.tmp"
      echo "fetch failed, retrying in 60s" >&2
      sleep 60
    fi
  done
fi

# 4. Checksum and build. Retry a few times in case of transient errors.
i=0
until $PMB checksum "$KERN" "$DEV"; do
  i=$((i + 1))
  if [ "$i" -ge 5 ]; then
    echo "checksum failed after $i tries" >&2
    exit 1
  fi
  echo "checksum failed (try $i), retrying in 60s" >&2
  sleep 60
done
$PMB -y build --arch aarch64 "$KERN" "$DEV"