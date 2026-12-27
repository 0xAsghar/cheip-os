#!/bin/sh
# Builds the Cheip OS support packages for the Samsung Galaxy Tab S3
# (SM-T820 / SM-T825).
#
# Usage:
#   build.sh <pmaports-dir> <cheip-os-repo-dir> [image]
#
# The device and kernel packages come from a gts3lwifi-mainline checkout
# (GTS3_DIR, default: next to the cheip-os repository; it is cloned when
# missing). Nothing here contains vendor blobs.
set -eu

A=${1:?usage: build.sh <pmaports-dir> <cheip-os-repo-dir> [image]}
REPO=${2:?usage: build.sh <pmaports-dir> <cheip-os-repo-dir> [image]}
GTS3_DIR="${GTS3_DIR:-$(dirname "$REPO")/gts3lwifi-mainline}"
GTS3_URL=https://github.com/wh1ter0z3/gts3lwifi-mainline.git
PATH="$HOME/.local/bin:$PATH"
export PATH

[ -d "$A" ] || { echo "pmaports dir not found: $A" >&2; exit 1; }
[ -d "$REPO" ] || { echo "cheip-os dir not found: $REPO" >&2; exit 1; }

# 1. Overlay device and kernel packages from gts3lwifi-mainline
if [ ! -d "$GTS3_DIR/pmaports" ]; then
	git clone --depth 1 "$GTS3_URL" "$GTS3_DIR"
fi
R="$GTS3_DIR/pmaports"
mkdir -p "$A/device/testing" "$A/cheip"
rm -rf "$A/device/testing/device-samsung-gts3lwifi" \
	"$A/device/testing/linux-postmarketos-qcom-msm8996"
cp -r "$R/device-samsung-gts3lwifi" "$R/linux-postmarketos-qcom-msm8996" \
	"$A/device/testing/"
if [ -f "$A/device/testing/linux-postmarketos-qcom-msm8996/APKBUILD.pmaports" ]; then
	mv "$A/device/testing/linux-postmarketos-qcom-msm8996/APKBUILD.pmaports" \
	   "$A/device/testing/linux-postmarketos-qcom-msm8996/APKBUILD"
fi
rm -f "$A/device/testing/linux-postmarketos-qcom-msm8996/APKBUILD.diff"

# 2. Overlay the Cheip OS device package
rm -rf "$A/cheip/cheip-device-samsung-gts3lwifi"
cp -r "$REPO/devices/samsung-gts3lwifi/pkg" "$A/cheip/cheip-device-samsung-gts3lwifi"
pmbootstrap checksum cheip-device-samsung-gts3lwifi

# 3. Put the Cheip OS core packages into pmaports (sets ui=cheip)
( cd "$REPO" && sh scripts/pmaports-cheip.sh "$A" )

pmbootstrap config device samsung-gts3lwifi

# 4. Build the packages for aarch64
pmbootstrap -y build --arch aarch64 \
	linux-postmarketos-qcom-msm8996 \
	device-samsung-gts3lwifi \
	cheip-device-samsung-gts3lwifi

[ "${3:-}" = image ] || exit 0

: "${CHEIP_INSTALL_PASSWORD:?set CHEIP_INSTALL_PASSWORD to the user password for the image}"
pmbootstrap -y install --no-fde --password "$CHEIP_INSTALL_PASSWORD" \
	--add "cheip-device-samsung-gts3lwifi"

OUT=$(mktemp -d)
pmbootstrap export "$OUT"
echo "Exported Cheip OS images for samsung-gts3lwifi to: $OUT"
ls -lh "$OUT"
