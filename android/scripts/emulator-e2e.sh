#!/usr/bin/env bash
# End-to-end check of the app against a real gallery server on a headless x86_64 emulator
# (README "Verified on an emulator"). Everything Android lives in android/.toolchain;
# server, certificates and test media live in $E2E_DIR (default /tmp/gallery-e2e).
# No secrets: the CA is generated per run and only trusted inside the emulator.
#
#   scripts/emulator-e2e.sh setup          # emulator + AOSP API 33 image (≈2.3 GB) + AVD
#   scripts/emulator-e2e.sh start          # boot headless, writable /system, test CA, hosts
#   scripts/emulator-e2e.sh server         # gallery serve (TLS files mode) + admin user
#   scripts/emulator-e2e.sh install-standard | install-system
#   scripts/emulator-e2e.sh pair           # fresh pairing code typed into the app's UI
#   scripts/emulator-e2e.sh add NAME [DIR] [e2e-media.py options…]  # new photo/video (.mp4)
#   scripts/emulator-e2e.sh wait NAME [TIMEOUT]   # until the server has it; prints seconds
#   scripts/emulator-e2e.sh media          # server-side media rows (sha256, GPS, tags)
#   scripts/emulator-e2e.sh stop | cleanup # cleanup also deletes the AVD and system image
#
# Needs: KVM, openssl, python3 with Pillow (test photos), ffmpeg (test videos), a built
# server (cargo build -p gallery-server) and the Android toolchain (setup-toolchain.sh).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
REPO="$(cd "$ROOT/.." && pwd)"
T="$ROOT/.toolchain"
E="${E2E_DIR:-/tmp/gallery-e2e}"
IMAGE="system-images;android-33;default;x86_64"   # AOSP, rootable, file-based CA store
AVD=gallery33
HOST=gallery.test
PORT=8443
ORIGIN="https://$HOST:$PORT"
PKG=org.gallery.android

export JAVA_HOME="$T/jdk" ANDROID_HOME="$T/sdk" ANDROID_SDK_ROOT="$T/sdk"
export ANDROID_USER_HOME="$T/android-home" ANDROID_EMULATOR_HOME="$T/android-home"
export ANDROID_AVD_HOME="$T/avd" GRADLE_USER_HOME="$T/gradle-home"
export HOME="$T/home"   # adb keys, emulator console token, sdkmanager's own unpacking
export ANDROID_SERIAL=emulator-5554
export PATH="$T/sdk/emulator:$T/sdk/platform-tools:$JAVA_HOME/bin:$PATH"

srv() { python3 -I "$ROOT/scripts/e2e-server.py" --origin "$ORIGIN" --connect "127.0.0.1:$PORT" \
          --ca "$E/certs/ca.pem" --state "$E/state" "$@"; }

wait_boot() {
  adb wait-for-device
  until [ "$(adb shell getprop sys.boot_completed 2>/dev/null | tr -d '\r')" = 1 ]; do sleep 2; done
}

root_remount() {
  adb root >/dev/null; sleep 2; adb wait-for-device
  local out
  out=$(adb remount 2>&1 || true)
  if grep -qi "reboot" <<<"$out"; then   # first time: verity off, needs a reboot
    adb reboot; sleep 5; wait_boot
    adb root >/dev/null; sleep 2; adb wait-for-device
    adb remount >/dev/null
  fi
}

# UI helpers: uiautomator dump + tap by text (regex) — Compose exposes text, not ids.
ui_tap() {
  adb shell uiautomator dump /sdcard/ui.xml >/dev/null 2>&1
  local xy
  xy=$(adb exec-out cat /sdcard/ui.xml | python3 -I -c '
import re, sys, xml.etree.ElementTree as ET
pat = re.compile(sys.argv[1])
for n in ET.fromstring(sys.stdin.read()).iter("node"):
    if pat.search(n.get("text") or "") or pat.search(n.get("content-desc") or ""):
        a, b, c, d = map(int, re.findall(r"\d+", n.get("bounds")))
        if c > a:
            print((a + c) // 2, (b + d) // 2); break' "$1")
  [ -n "$xy" ] || { echo "no on-screen node matching '$1'" >&2; return 1; }
  adb shell input tap $xy
}

case "${1:-}" in
setup)
  df -h "$T" | tail -1
  "$T/sdk/cmdline-tools/latest/bin/sdkmanager" --sdk_root="$T/sdk" emulator "$IMAGE" < /dev/null
  # The image ships a fully allocated 4.3 GB system.img that is mostly zeros: punch holes.
  for f in "$T/sdk/system-images/android-33/default/x86_64/"*.img; do fallocate -d "$f"; done
  echo no | "$T/sdk/cmdline-tools/latest/bin/avdmanager" create avd -n "$AVD" -k "$IMAGE" -d pixel_5 --force
  sed -i -e 's/^disk.dataPartition.size=.*/disk.dataPartition.size=3G/' -e 's/^hw.sdCard=.*/hw.sdCard=no/' \
    -e 's/^hw.lcd.height=.*/hw.lcd.height=1280/' -e 's/^hw.lcd.width=.*/hw.lcd.width=720/' \
    -e 's/^hw.lcd.density=.*/hw.lcd.density=320/' -e 's/^hw.camera.back=.*/hw.camera.back=none/' \
    -e 's/^firstboot.saveToLocalSnapshot=.*/firstboot.saveToLocalSnapshot=no/' "$ANDROID_AVD_HOME/$AVD.avd/config.ini"
  du -sh "$T/sdk/emulator" "$T/sdk/system-images" "$ANDROID_AVD_HOME"
  ;;
start)
  mkdir -p "$E/certs"
  nohup emulator -avd "$AVD" -no-window -no-audio -no-boot-anim -gpu swiftshader_indirect \
    -writable-system -no-snapshot -memory 2048 -accel on -port 5554 > "$E/emulator.log" 2>&1 &
  wait_boot
  root_remount
  # (Re)generate unless a CA valid for at least another day exists.
  if ! openssl x509 -checkend 86400 -noout -in "$E/certs/ca.pem" >/dev/null 2>&1; then
    ( cd "$E/certs"
      openssl req -x509 -newkey rsa:2048 -nodes -keyout ca.key -out ca.pem -days 7 -subj "/CN=gallery e2e test CA" \
        -addext "basicConstraints=critical,CA:TRUE" -addext "keyUsage=critical,keyCertSign,cRLSign" 2>/dev/null
      openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -keyout key.pem -out leaf.csr \
        -subj "/CN=$HOST" 2>/dev/null
      printf "subjectAltName=DNS:%s\nbasicConstraints=CA:FALSE\nkeyUsage=digitalSignature\nextendedKeyUsage=serverAuth\n" \
        "$HOST" > ext.cnf
      openssl x509 -req -in leaf.csr -CA ca.pem -CAkey ca.key -CAcreateserial -out cert.pem -days 7 -extfile ext.cnf 2>/dev/null
      cat cert.pem ca.pem > fullchain.pem )
  fi
  # API ≤ 33: the system CA store is still files under /system (34+ moved it into an APEX).
  h=$(openssl x509 -subject_hash_old -in "$E/certs/ca.pem" -noout)
  adb push "$E/certs/ca.pem" "/system/etc/security/cacerts/$h.0" >/dev/null
  adb shell "chmod 644 /system/etc/security/cacerts/$h.0; restorecon /system/etc/security/cacerts/$h.0"
  # 10.0.2.2 is the host's loopback as seen from the emulator.
  adb shell "grep -q ' $HOST\$' /system/etc/hosts || echo '10.0.2.2 $HOST' >> /system/etc/hosts"
  echo "emulator up: $(adb shell getprop ro.build.fingerprint)"
  ;;
server)
  mkdir -p "$E/srv/data" "$E/srv/cache" "$E/srv/trash" "$E/srv/library" "$E/creds"
  pkill -f '^./gallery --config gallery.toml serve' || true
  while pgrep -f '^./gallery --config gallery.toml serve' >/dev/null; do sleep 1; done
  # A snapshot (the tree may be rebuilt meanwhile); rename so a running copy is never written.
  cp "$REPO/target/debug/gallery" "$E/gallery.new" && mv -f "$E/gallery.new" "$E/gallery"
  [ -f "$E/creds/gallery-pepper" ] || ( umask 077
    printf "1:%s\n" "$(head -c 32 /dev/urandom | base64)" > "$E/creds/gallery-pepper"
    head -c 32 /dev/urandom | base64 > "$E/creds/gallery-totp-key" )
  cat > "$E/gallery.toml" <<EOF
public_url = "$ORIGIN"
listen = "127.0.0.1:$PORT"
[tls]
mode = "files"
cert = "$E/certs/fullchain.pem"
key = "$E/certs/key.pem"
[paths]
data_dir = "$E/srv/data"
cache_dir = "$E/srv/cache"
trash_dir = "$E/srv/trash"
[library]
roots = ["$E/srv/library"]
default_timezone = "Europe/Moscow"
[faces]
enabled = false
[uploads]
min_free_mb = 256
[dev]
weak_password_hashing = true
EOF
  ( cd "$E" && CREDENTIALS_DIRECTORY="$E/creds" RUST_LOG=info NO_COLOR=1 \
      setsid nohup ./gallery --config gallery.toml serve >> server.log 2>&1 < /dev/null & )
  for i in $(seq 60); do
    curl -fsS --cacert "$E/certs/ca.pem" --resolve "$HOST:$PORT:127.0.0.1" "$ORIGIN/api/v1/health" >/dev/null 2>&1 && break
    [ "$i" = 60 ] && { echo "server did not come up:" >&2; tail -20 "$E/server.log" >&2; exit 1; }
    sleep 1
  done
  if [ ! -f "$E/state/admin.json" ]; then
    srv setup "$(grep -v '^\s*$' "$E/srv/data/setup-token" | tail -1 | tr -d ' ')"
  fi
  echo "server: $ORIGIN (pid $(pgrep -f '^./gallery --config gallery.toml serve'))"
  ;;
install-standard)
  ( cd "$ROOT" && ./gradlew -q assembleStandardDebug )
  adb install -r "$ROOT/app/build/outputs/apk/standard/debug/app-standard-debug.apk"
  # What the user grants in the app's permission dialogs (photos and videos incl. media
  # location, notifications); the dialogs themselves were checked by hand.
  for p in READ_MEDIA_IMAGES READ_MEDIA_VIDEO ACCESS_MEDIA_LOCATION POST_NOTIFICATIONS; do
    adb shell pm grant "$PKG" "android.permission.$p"
  done
  ;;
install-system)
  # What the Magisk module does, done by hand on the writable /system (Magisk itself is
  # not available on the emulator). service.sh is run once as root afterwards.
  ( cd "$ROOT" && ./gradlew -q :app:magiskModule )
  z=$(ls "$ROOT"/app/build/outputs/magisk/gallery-backup-magisk-*.zip | tail -1)
  rm -rf "$E/magisk" && mkdir -p "$E/magisk" && unzip -q "$z" -d "$E/magisk"
  adb uninstall "$PKG" >/dev/null 2>&1 || true
  root_remount
  adb shell mkdir -p /system/priv-app/GalleryBackup /system/etc/default-permissions
  for f in priv-app/GalleryBackup/GalleryBackup.apk etc/permissions/privapp-permissions-$PKG.xml \
           etc/sysconfig/gallery-backup.xml etc/default-permissions/default-permissions-$PKG.xml; do
    adb push "$E/magisk/system/$f" "/system/$f" >/dev/null
    adb shell "chmod 644 /system/$f; restorecon /system/$f"
  done
  adb push "$E/magisk/service.sh" /data/local/tmp/gallery-service.sh >/dev/null
  adb reboot; sleep 5; wait_boot
  adb root >/dev/null; sleep 2; adb wait-for-device
  adb shell sh /data/local/tmp/gallery-service.sh
  adb shell dumpsys package "$PKG" | grep -E "codePath|pkgFlags|privateFlags"
  ;;
pair)
  p=$(srv pair)
  adb shell am start -n "$PKG/.ui.MainActivity" >/dev/null; sleep 3
  ui_tap "^Or paste the pairing string$"; sleep 1
  adb shell "input text '$p'"; adb shell input keyevent KEYCODE_BACK; sleep 1
  ui_tap "^Continue$"; sleep 2
  ui_tap "^Connect$"; sleep 5
  srv devices
  ;;
add)
  name=$2; shift 2
  dir=DCIM/Camera
  if [ $# -gt 0 ] && [ "${1#-}" = "$1" ]; then dir=$1; shift; fi
  mkdir -p "$E/media"
  case "$name" in
    *.mp4) python3 -I "$ROOT/scripts/e2e-media.py" video "$E/media/$name" "$@" ;;
    *) python3 -I "$ROOT/scripts/e2e-media.py" photo "$E/media/$name" --seed "$(date +%s%N | cut -c8-16)" "$@" ;;
  esac
  adb shell mkdir -p "/sdcard/$dir"
  adb push "$E/media/$name" "/sdcard/$dir/$name" >/dev/null
  adb shell am broadcast -a android.intent.action.MEDIA_SCANNER_SCAN_FILE -d "file:///sdcard/$dir/$name" >/dev/null
  echo "added $name ($(sha256sum "$E/media/$name" | cut -c1-16)…) at $(date +%T)"
  ;;
wait)
  start=$(date +%s); to=${3:-600}
  until python3 -I -c 'import sqlite3, sys
c = sqlite3.connect("file:" + sys.argv[1] + "?mode=ro", uri=True)
sys.exit(0 if c.execute("select 1 from media where file_name = ?", (sys.argv[2],)).fetchone() else 1)' \
      "$E/srv/data/gallery.db" "$2"; do
    [ $(( $(date +%s) - start )) -lt "$to" ] || { echo "TIMEOUT: $2 not on the server after ${to}s"; exit 1; }
    sleep 1
  done
  echo "$2 on the server after $(( $(date +%s) - start )) s"
  ;;
media)
  python3 -I -c 'import sqlite3, sys
c = sqlite3.connect("file:" + sys.argv[1] + "?mode=ro", uri=True)
for r in c.execute("""select m.id, m.file_name, m.size, lower(hex(m.sha256)), m.lat, m.lon, m.rating,
    (select group_concat(coalesce(p.name || "/", "") || t.name) from media_tags mt join tags t on t.id = mt.tag_id
     left join tags p on p.id = t.parent_id where mt.media_id = m.id) from media m order by m.id"""):
    print(*r, sep="\t")' "$E/srv/data/gallery.db"
  ;;
stop)
  adb emu kill || true
  pkill -f '^./gallery --config gallery.toml serve' || true
  ;;
cleanup)
  "$0" stop
  rm -rf "$ANDROID_AVD_HOME/$AVD.avd" "$ANDROID_AVD_HOME/$AVD.ini" "$T/sdk/system-images/android-33"
  echo "kept: $T/sdk/emulator (delete it too if disk is short); $E (server, certificates, media)"
  ;;
*)
  sed -n '2,17p' "$0"; exit 2 ;;
esac
