# System install (DESIGN.md §11.2, mode 2)

The `system` flavour of the app is the same code as the standard APK plus a manifest
overlay (`app/src/system/AndroidManifest.xml`) with `android:persistent="true"` and one
privileged permission. Installed into `/system/priv-app` it is started by the system at
boot without user interaction and never killed. See `../README.md` for exactly which
behaviours differ from the standard install.

## Magisk module

```sh
cd android && . scripts/env.sh
./gradlew :app:magiskModule
# → app/build/outputs/magisk/gallery-backup-magisk-<version>.zip
```

The zip (template in `template/`) contains:

| Path | Purpose |
|---|---|
| `system/priv-app/GalleryBackup/GalleryBackup.apk` | the `systemRelease` APK |
| `system/etc/permissions/privapp-permissions-org.gallery.android.xml` | whitelist of the privileged permissions it requests |
| `system/etc/sysconfig/gallery-backup.xml` | `allow-in-power-save`, `allow-in-data-usage-save` |
| `system/etc/default-permissions/default-permissions-org.gallery.android.xml` | runtime permissions pre-granted on ROM builds |
| `service.sh` | at every boot: `pm grant` of the media / media-location / notification permissions, deviceidle whitelist |
| `customize.sh` | install-time checks (API ≥ 26, APK present), file modes, warning about a user-installed copy |

Install: Magisk app → Modules → Install from storage → reboot. Then open the app once
and pair it (scan the QR from the web UI).

Rules that matter:

- **Uninstall any user-installed copy first** (`adb uninstall org.gallery.android`).
  An update in `/data/app` overrides the system copy; if it is the standard build it is
  not persistent, and if it is signed with another key the system disables it.
- Updates: either rebuild and reinstall the module, or `adb install -r` a `systemRelease`
  APK signed with the **same key** (it becomes an updated system app and stays
  privileged and persistent). Configure release signing (see `../README.md`) before the
  first install if you intend to update this way.
- **Privileged permission whitelist.** On devices with
  `ro.control_privapp_permissions=enforce` (the default since Android 9), a privileged
  permission requested by a priv-app but missing from its whitelist stops the device from
  booting. `:app:verifySystemReleasePrivappPermissions` (run by `assembleSystemRelease`)
  fails the build if the merged manifest requests a privileged permission not in the XML,
  a whitelisted permission that is not requested, or a permission it cannot classify.
- Removing the module (Magisk app → remove → reboot) removes the app and its data.

## ROM integration variant

For an AOSP/LineageOS build put the files of `rom/` into e.g. `vendor/gallery/`, add
`GalleryBackup.apk` (the `systemRelease` APK) and the three XMLs from
`template/system/etc/`, and add `PRODUCT_PACKAGES += GalleryBackup` to the device
makefile. `rom/Android.bp` declares the app as `privileged: true`, `presigned: true`
(keeps the APK's signature so `adb install -r` updates work) and installs the XMLs via
`prebuilt_etc` into `etc/permissions`, `etc/sysconfig` and `etc/default-permissions`.
Differences from the Magisk variant:

- runtime permissions come from `default-permissions-*.xml`, applied by
  `DefaultPermissionGrantPolicy` at first boot (and after an OTA); there is no
  `service.sh`;
- the app is part of the system image and survives factory resets (its data does not).

## Verified on an emulator, not on hardware

On an AOSP API 33 emulator (`../scripts/emulator-e2e.sh install-system`) the module's
files were placed by hand on the writable `/system` and `service.sh` was run once as root:
the app boots as a persistent privileged system app, the whitelisted permission is
granted with `ro.control_privapp_permissions=enforce`, the sysconfig exemptions apply,
`service.sh` grants the runtime permissions, and photos are backed up after a reboot
with the app never opened (details in `../README.md`, "Verified on an emulator").
`default-permissions-*.xml` was not applied there, as expected without a first boot.

Not verified: installing the zip through Magisk (`customize.sh`, the module mount,
`service.sh` at `late_start`), a ROM build, and anything on real hardware.
