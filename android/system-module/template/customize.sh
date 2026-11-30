# Sourced by Magisk's install_module (variables: MODPATH, API, ARCH, ...).
PKG=org.gallery.android

if [ "$API" -lt 26 ]; then
  abort "! Android 8.0 (API 26) or newer is required"
fi
if [ ! -f "$MODPATH/system/priv-app/GalleryBackup/GalleryBackup.apk" ]; then
  abort "! The module zip contains no APK (build it with ./gradlew :app:magiskModule)"
fi

ui_print "- Installing Gallery Backup as a privileged, persistent system app"
set_perm_recursive "$MODPATH/system/priv-app/GalleryBackup" 0 0 0755 0644
set_perm "$MODPATH/system/etc/permissions/privapp-permissions-$PKG.xml" 0 0 0644
set_perm "$MODPATH/system/etc/sysconfig/gallery-backup.xml" 0 0 0644
set_perm "$MODPATH/system/etc/default-permissions/default-permissions-$PKG.xml" 0 0 0644
set_perm "$MODPATH/service.sh" 0 0 0755

if pm path "$PKG" 2>/dev/null | grep -q '^package:/data/'; then
  ui_print "! A user-installed copy of $PKG exists in /data/app."
  ui_print "! Uninstall it before rebooting: an installed update of the standard"
  ui_print "! build would override the system copy and it would not be persistent."
fi
ui_print "- Reboot, open the app once and pair it with your server."
