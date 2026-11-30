#!/system/bin/sh
# Runs as root in Magisk's late_start service stage on every boot. Grants the runtime
# permissions the app needs so backups start after boot without user interaction (on a
# ROM build default-permissions-*.xml does this at first boot instead). Idempotent.
PKG=org.gallery.android

until [ "$(getprop sys.boot_completed)" = "1" ]; do sleep 5; done
sleep 10

for perm in READ_MEDIA_IMAGES READ_MEDIA_VIDEO ACCESS_MEDIA_LOCATION POST_NOTIFICATIONS READ_EXTERNAL_STORAGE; do
  pm grant "$PKG" "android.permission.$perm" >/dev/null 2>&1
done
# Belt and braces next to sysconfig's allow-in-power-save.
dumpsys deviceidle whitelist "+$PKG" >/dev/null 2>&1
