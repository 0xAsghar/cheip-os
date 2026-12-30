#!/bin/sh
# Runs inside alpine:edge (bridge-test.yml). $1: another APK's address
set -eu
APK=${1:-https://f-droid.org/repo/org.happysanta.gd_29.apk}
M=https://dl-cdn.alpinelinux.org/alpine/edge
printf '%s\n' "$M/main" "$M/community" "@cheip-bridge $M/testing" > /etc/apk/repositories
apk update -q
apk add -q bubblewrap sway grim jq curl dbus font-dejavu mesa-dri-gallium mesa-egl mesa-gles adwaita-icon-theme procps imagemagick
before=$(apk info -s 2>/dev/null | awk '/^[0-9]/ {s+=$1} END {print s}' || true)
apk add android-translation-layer@cheip-bridge | tee /out/packages.txt | tail -n 3
test -x /usr/bin/android-translation-layer
adduser -D cheip
su cheip -c 'mkdir -p ~/bridge ~/own/.local/share'
curl -fsSL "$APK" -o /home/cheip/bridge/app.apk
cat > /home/cheip/run.sh <<'R'
#!/bin/sh
export XDG_RUNTIME_DIR=/tmp/run WLR_BACKENDS=headless WLR_RENDERER=pixman WLR_LIBINPUT_NO_DEVICES=1
mkdir -p $XDG_RUNTIME_DIR; chmod 700 $XDG_RUNTIME_DIR
printf 'output HEADLESS-1 resolution 720x1280 scale 2\nxwayland disable\ndefault_border none\n' > ~/sway.conf
sway -c ~/sway.conf > /tmp/sway.log 2>&1 &
sleep 3
export WAYLAND_DISPLAY=$(cd $XDG_RUNTIME_DIR && ls -d wayland-? | head -n 1) SWAYSOCK=$(ls $XDG_RUNTIME_DIR/sway-ipc.* | head -n 1)
for go in first second; do
	s=$(date +%s%3N)
	GDK_BACKEND=wayland GTK_A11Y=none NO_AT_BRIDGE=1 ATL_DISABLE_WINDOW_DECORATIONS=0 GSK_RENDERER=cairo \
	bwrap --die-with-parent --dev-bind / / --bind ~/own ~ --ro-bind ~/bridge ~/bridge -- \
		/usr/bin/android-translation-layer ~/bridge/app.apk > /tmp/$go.log 2>&1 &
	p=$!
	id=""
	for i in $(seq 240); do
		id=$(swaymsg -t get_tree | jq -r '.. | .app_id? // empty' | head -n 1)
		[ -n "$id" ] && break
		kill -0 $p 2>/dev/null || break
		sleep 0.5
	done
	echo "$go: window '$id' after $(( $(date +%s%3N) - s )) ms"
	sleep 12
	swaymsg -t get_tree | jq -r '.. | .app_id? // empty' | sort -u
	grim /tmp/$go.png || true
	a=$(pgrep -f 'android-translation-layer /home' | tail -n 1)
	[ -n "$a" ] && grep -E '^(Pss|Rss):' /proc/$a/smaps_rollup
	kill $p 2>/dev/null; pkill -f 'translation-layer /home'; sleep 2
done
du -sh ~/own
R
chmod +x /home/cheip/run.sh
su cheip -c 'dbus-run-session ~/run.sh' 2>&1 | tee /out/result.txt || true
cp /tmp/*.log /tmp/*.png /out/ 2>/dev/null || true
for f in sway first second; do echo "== $f"; tail -n 40 /tmp/$f.log 2>/dev/null || true; done
# the picture, small, in the log too: base64 of a JPEG
if [ -s /tmp/second.png ]; then echo "== picture"; magick /tmp/second.png -resize 270x -quality 60 jpg:- | base64 -w 0; echo; fi
grep -q "window 'org" /out/result.txt
