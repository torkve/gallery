# Build and deliver the iOS app without a Mac

Everything builds on a GitHub Actions **macOS runner**; no Mac or Xcode is needed
locally. The pipeline consists of three workflow parts:

| Workflow | What it does | Needs secrets |
|---|---|---|
| `ios` ▸ job `check` | `swift test` for `GalleryCore`, `xcodegen generate`, unsigned builds of the app and the upload extension for the simulator and for a device | no |
| `ios` ▸ job `release` | signed build ▸ **TestFlight** (internal) and/or **ad-hoc OTA** GitHub Release | yes |
| `ios-bootstrap-signing` | one-time: registers devices, creates certificates and profiles into the match repo | yes |

**Status.** The `check` job is green on `macos-26` with Xcode 26.6 (iOS 26.5 SDK): the
core's tests pass on macOS and the app and the upload extension compile unsigned for the
simulator and for a device. The signed `release` job and the bootstrap workflow have never
run, and the app has never been launched on a simulator or a device.

## 0. First compile (no Apple account needed)

1. Push this repository to GitHub.
2. Actions ▸ **ios** ▸ Run workflow ▸ lane `check` (it also runs on every push or pull
   request that touches `ios/`).
3. The job uploads `xcodebuild-logs`. Fix what it reports and repeat until green.

Runner and Xcode: the upload extension uses PhotoKit symbols introduced in iOS 26.1,
26.4 and 26.5, so it needs the iOS 26.5 SDK or newer (Xcode 26.6 on `macos-26` has it). Defaults are the `macos-26` image and
`latest-stable` Xcode. If that SDK is too old, set the repository **variables**
`IOS_RUNNER` (runner label) and/or `IOS_XCODE` (Xcode version) under Settings ▸ Secrets
and variables ▸ Actions ▸ Variables.

## 1. Prerequisites for signed builds

- A paid **Apple Developer Program** membership.
- A **private** GitHub repo for fastlane match; it stores the encrypted certificates
  and profiles. The owner created `github.com/torkve/gallery-imatch` for this (empty
  is fine), so `MATCH_GIT_URL` is `git@github.com:torkve/gallery-imatch.git` (deploy key, step 3).
- A reverse-DNS **bundle id** you own (e.g. `com.example.gallery`). The app uses it, the
  upload extension uses `<id>.upload`, the app group is `group.<id>`.
- The **https origin of your gallery server** (e.g. `https://photos.example.org`). Apple
  requires the upload extension's destination as a static Info.plist value, so it is
  baked into the build; the app enables the extension only when the paired server equals
  it. Changing servers means a new build.

## 2. App Store Connect API key (Team key)

App Store Connect ▸ **Users and Access ▸ Integrations ▸ App Store Connect API** ▸
generate a key with the **App Manager** role (a *Team* key — individual keys cannot
manage provisioning). Download `AuthKey_XXXXXXXXXX.p8` (once). Note the **Key ID** and the
**Issuer ID**.

```sh
base64 -w0 AuthKey_XXXXXXXXXX.p8      # macOS: base64 -i AuthKey_XXXXXXXXXX.p8 | tr -d '\n'
```

## 3. Access to the match repo

The workflows must read **and write** the private match repo (match pushes new
certificates during bootstrap). Either of:

- **Deploy key (narrowest).** Generate a key pair, add the public half to the match repo
  with write access, keep the private half as the `MATCH_DEPLOY_KEY` secret, and use the
  SSH form of the repo URL in `MATCH_GIT_URL` (`git@github.com:OWNER/REPO.git`):

  ```sh
  ssh-keygen -t ed25519 -N '' -C match-ci -f match_key
  gh repo deploy-key add match_key.pub --repo OWNER/MATCH_REPO --allow-write --title ci
  gh secret set MATCH_DEPLOY_KEY --repo OWNER/THIS_REPO < match_key
  rm match_key match_key.pub
  ```

- **Personal access token.** Fine-grained, repository access limited to the match repo,
  Permissions ▸ **Contents: Read and write**; `MATCH_GIT_URL` is the HTTPS URL and
  `MATCH_GIT_BASIC_AUTHORIZATION` is:

  ```sh
  printf '%s' 'YOUR_GH_USERNAME:YOUR_PAT' | base64
  ```

## 4. Repository variables and secrets

Settings ▸ Secrets and variables ▸ Actions.

**Variables** (not secret):

| Variable | Value |
|---|---|
| `IOS_BUNDLE_ID` | your bundle id, e.g. `com.example.gallery`. The `release` job is skipped while this is unset. |
| `IOS_SERVER_ORIGIN` | your server origin, e.g. `https://photos.example.org` |
| `IOS_RUNNER`, `IOS_XCODE` | optional, see step 0 |

**Secrets**:

| Secret | Value |
|---|---|
| `APPLE_TEAM_ID` | your 10-character Team ID |
| `ASC_KEY_ID` | API Key ID |
| `ASC_ISSUER_ID` | API Issuer ID |
| `ASC_KEY_P8_BASE64` | base64 of the `.p8` (step 2) |
| `MATCH_GIT_URL` | URL of the private match repo: SSH form with a deploy key, HTTPS with a token |
| `MATCH_DEPLOY_KEY` *or* `MATCH_GIT_BASIC_AUTHORIZATION` | the deploy key's private half, or base64 `user:pat` (step 3) |
| `MATCH_PASSWORD` | a passphrase you choose (encrypts the match repo) |
| `DEVICE_UDIDS` | device UDID(s) for ad-hoc, one `UDID Name` per line (skip for TestFlight only) |

A device UDID is a persistent fingerprint: keep it in the secret, never in the repo. The
bootstrap workflow writes `ios/fastlane/devices.txt` from it at run time (git-ignored).

## 5. One-time Portal setup (web UI)

App IDs with an App Group cannot be created with only an API key, so do this once:

1. **Bundle IDs** — [Developer portal ▸ Identifiers](https://developer.apple.com/account/resources/identifiers/list)
   ▸ **＋**. Create two App IDs and enable **App Groups** on each:
   - `<IOS_BUNDLE_ID>` (the app)
   - `<IOS_BUNDLE_ID>.upload` (the PhotoKit background upload extension)
2. **App Group** — Identifiers ▸ type dropdown ▸ **App Groups** ▸ **＋** ▸ create
   `group.<IOS_BUNDLE_ID>`, then assign it to **both** bundle ids (Configure next to App
   Groups).
3. **App Store Connect app record** (for TestFlight) — App Store Connect ▸ Apps ▸ **＋ ▸
   New App**, platform iOS, pick the app bundle id. In the app ▸ **TestFlight**, add
   yourself as an internal tester.

The keychain group (`<TeamID>.<IOS_BUNDLE_ID>.shared`) needs no portal setup. Whether the
PhotoKit background upload extension point needs an additional capability on the
extension's App ID is **not verified** — if the first signed build or TestFlight
processing complains about an entitlement, add the capability it names to
`<IOS_BUNDLE_ID>.upload` and re-run the bootstrap workflow.

## 6. One-time bootstrap (signing)

Actions ▸ **ios-bootstrap-signing** ▸ Run workflow. It registers the device(s) and creates
the development, App Store and ad-hoc certificates and profiles into the match repo. If a
`match` pass fails while generating a profile, step 5 is incomplete — usually the App
Group is not assigned to both bundle ids. If Apple reports the certificate limit, run it
again with `nuke_first` (only on an account whose certificates all belong to this app).

## 7. Ship

| Trigger | Result |
|---|---|
| push to `main` touching `ios/` | `check`, then **TestFlight** (internal) |
| push a tag `ios-v*` | `check`, then **TestFlight** + **ad-hoc OTA** GitHub Release |
| Actions ▸ ios ▸ Run workflow | `check`, `beta`, `adhoc` or `both` |

**TestFlight:** install the build from the TestFlight app (internal testers skip review).
**Ad-hoc OTA:** open the GitHub Release created by the run and tap **Install Gallery
Backup** on the registered iPhone; trust the developer certificate on first launch. If
this repository is private, the release assets are not reachable by the phone's installer
without authentication — use TestFlight, or publish the ad-hoc release from a public repo.

## Known gaps before a first TestFlight upload

- **First compile.** See step 0.
- The app icon (`GalleryApp/App/Assets.xcassets/AppIcon.appiconset`, light and dark
  1024×1024, no alpha) was drawn for this project; replace the two PNGs to change it.

## How it fits together

```
GitHub Actions (macOS runner)
  ├─ swift test (GalleryCore)
  ├─ xcodegen generate            ▸ GalleryBackup.xcodeproj
  ├─ xcodebuild (unsigned)        ▸ compile check, simulator + device
  ├─ fastlane match (readonly)    ▸ certs + profiles
  ├─ fastlane gym                 ▸ signed .ipa (app + upload extension)
  └─ upload_to_testflight  and/or  GitHub Release + itms-services manifest
```
