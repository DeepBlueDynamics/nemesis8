# CrowdGPT — build & sign the client, the nemesis8 way

A run book for building and signing CrowdGPT's cross-platform client binary in
production on GitHub Actions, written as a worked adaptation of how
**nemesis8** does it today. It doubles as a prompt: paste it to an agent (or
follow it by hand) and the agent emits the three workflows, the secrets
checklist, and the first release run.

**How to use it as a prompt** — fill in the four `<>`-bracketed facts at the
top of section 0, then give the model this file and say:
"Develop the build and sign pipeline in section 2 as `.github/workflows/*.yml`
for my project. Keep the signing fallbacks and gotchas verbatim. Then walk me
through section 5's setup in the order given."

Everything in **section 2** (the reference pipeline) is read from nemesis8's
actual production files in this repo — `.github/workflows/release.yml`,
`nightly.yml`, `docker-base.yml`, and `docs/RELEASING.md` — not from memory.
Everything in **sections 5–6** is CrowdGPT-specific setup you own.

> Same trade every signed app makes: a flaky signing service must never block
> an unsigned-but-usable build. n8's rule, copied below, is **degrade, don't
> fail** — and it's saved the release from Azure 403s more than once.

---

## 0. Facts you must fill in first

| Fact | CrowdGPT value (placeholder — set yours) |
|---|---|
| Binary name | `crowdgpt` (`crowdgpt.exe` on Windows) |
| Platforms / targets | same five as n8 (see 2.2) or a subset |
| Version source | `Cargo.toml` (Rust) / your manifest's version field |
| Release repo | `<you>/CrowdGPT` on GitHub |
| Windows signing | Azure Trusted Signing account + certificate profile |
| macOS signing | an Apple Developer ID Application cert (p12) + App Store Connect user |

If CrowdGPT's client is not Rust, swap the build step (2.3) for your
toolchain's equivalent — the *matrix, signing, packaging, release-publishing,
and nightly* sections work unchanged for any single-binary-per-platform project.

---

## 1. The shape of the pipeline (what n8 actually runs)

n8 ships through **four channels**; the build+sign story lives in **Channel A**
(tagged GitHub Releases of signed binaries) plus two support channels:

```
                     push tag v*                daily cron / manual
                          │                            │
              ┌───────────▼──────────┐      ┌──────────▼──────────┐
              │  release.yml         │      │  nightly.yml        │
              │  build (5 targets)   │      │  build (5 targets)  │
              │  ├─ Windows: SIGNED  │      │  ├─ UNSIGNED        │
              │  ├─ macOS: signed    │      │  └─ rolling         │
              │  │   + notarized     │      │    nightly          │
              │  └─ Linux: unsigned  │      │    PRERELEASE       │
              │  container-bins (2)  │      └─────────────────────┘
              │  release + Discord   │
              └──────────┬───────────┘
                         │
      main push touching base inputs → docker-base.yml (multi-arch base image)
```

Rules that make this survivable (all copied verbatim into section 2):

1. **Tag pushes build only the product.** A separate workflow builds the heavy
   base/runtime image, triggered by `main` pushes that touch its inputs —
   because **tag pushes silently ignore `paths:` filters** (n8 learned this by
   pointlessly rebuilding a 1.4 GB base on every `v*` tag for months).
2. **Nightlies are unsigned and are marked `prerelease`, never `latest`** — so
   every installer / update-check keeps pointing at *real tagged* versions.
3. **Signing failures degrade, never block.** Windows signing runs with
   `continue-on-error: true`; macOS signing exits 0 with a `::warning::` if its
   secrets are unset. Users get an OS smart-screen prompt for a few days; they
   still get the binary.
4. **Version and tag must match, decided by a script, never by hand.**
   `scripts/bump.sh` bumps the patch, refreshes the lockfile, and *aborts* if
   the lockfile didn't take — the lockfile/version mismatch is the single most
   common broken-release cause.

---

## 2. The reference pipeline (nemesis8, production, today)

### 2.1 `release.yml` — trigger and permissions

```yaml
name: Release
permissions:
  contents: write      # release creation needs this; nothing else
  actions: read        # only if a notify job reads per-job conclusions

on:
  push:
    tags: [ 'v*' ]
```

No `workflow_dispatch` on release — releases are *tag-driven only*, which
prevents "someone ran it off main and double-published."

### 2.2 The build matrix (5 native targets, no QEMU for builds)

```yaml
strategy:
  matrix:
    include:
      - os: ubuntu-latest      target: x86_64-unknown-linux-gnu
      - os: ubuntu-24.04-arm   target: aarch64-unknown-linux-gnu
      - os: windows-latest     target: x86_64-pc-windows-msvc
      - os: macos-latest       target: aarch64-apple-darwin   # Apple Silicon
      - os: macos-14           target: x86_64-apple-darwin    # Intel
```

Native runners per arch (the arm64 Ubuntu image exists as `ubuntu-24.04-arm`;
macOS runners cover both arches natively). The container-bins job similarly
uses native arch runners — QEMU only shows up in the base-image job, not for
compile-perf-critical steps.

### 2.3 Build step

```yaml
- uses: actions/checkout@v6
- name: Install Rust
  uses: dtolnay/rust-toolchain@stable
  with:
    targets: ${{ matrix.target }}
- name: Install OpenSSL (Linux)         # pkg-config + libssl-dev needed if the
  if: runner.os == 'Linux'              # binary links system OpenSSL
  run: sudo apt-get update && sudo apt-get install -y pkg-config libssl-dev
- name: Build
  run: cargo build --release --target ${{ matrix.target }}
```

### 2.4 Windows signing — Azure Trusted Signing

```yaml
- name: Sign (Windows)
  if: runner.os == 'Windows'
  continue-on-error: true                # degrade, don't fail — see rules
  uses: azure/trusted-signing-action@v0.5.1
  with:
    azure-tenant-id: ${{ secrets.AZURE_TENANT_ID }}
    azure-client-id: ${{ secrets.AZURE_CLIENT_ID }}
    azure-client-secret: ${{ secrets.AZURE_CLIENT_SECRET }}
    endpoint: https://eus.codesigning.azure.net/
    trusted-signing-account-name: <your-azure-signing-account>
    certificate-profile-name: <your-cert-profile>
    files-folder: target/${{ matrix.target }}/release
    files-folder-filter: exe
    file-digest: SHA256
    timestamp-rfc3161: http://timestamp.acs.microsoft.com
    timestamp-digest: SHA256
```

Why this shape: Trusted Signing keeps the private key in Microsoft's HSM (no
cert file in repo), produces an AppX/... no — a standard Authenticode-signed
exe with an RFC 3161 timestamp, and SmartScreen reputation accrues to the
publisher identity, not to a per-build hash. The `continue-on-error` is not
laziness: the service has intermittently returned 403 / `Failed` with a healthy
paid subscription and correct role, and n8 chooses "ship unsigned + SmartScreen
prompt until Azure recovers" over "no release at all."

### 2.5 macOS — codesign + notarize (the long one)

Secrets: `CSC_LINK` (the **base64-encoded** `.p12`), `CSC_KEY_PASSWORD`,
`APPLE_ID`, `APPLE_APP_SPECIFIC_PASSWORD`, `APPLE_TEAM_ID`.

```yaml
- name: Sign + notarize (macOS)
  if: runner.os == 'macOS'
  env:
    CSC_LINK: ${{ secrets.CSC_LINK }}
    CSC_KEY_PASSWORD: ${{ secrets.CSC_KEY_PASSWORD }}
    APPLE_ID: ${{ secrets.APPLE_ID }}
    APPLE_APP_SPECIFIC_PASSWORD: ${{ secrets.APPLE_APP_SPECIFIC_PASSWORD }}
    APPLE_TEAM_ID: ${{ secrets.APPLE_TEAM_ID }}
  run: |
    set -euo pipefail
    # Graceful skip: no secrets configured -> ship UNSIGNED, with a warning.
    if [ -z "${CSC_LINK:-}" ] || [ -z "${APPLE_TEAM_ID:-}" ]; then
      echo "::warning::macOS signing secrets not set — shipping UNSIGNED."
      exit 0
    fi
    BIN="target/${{ matrix.target }}/release/crowdgpt"
    # Import the Developer ID Application cert into a throwaway keychain.
    echo "$CSC_LINK" | base64 --decode > "$RUNNER_TEMP/cert.p12"
    KC="$RUNNER_TEMP/build.keychain-db"
    KP="$(openssl rand -base64 24)"
    security create-keychain -p "$KP" "$KC"
    security set-keychain-settings -lut 21600 "$KC"      # auto-lock 6h
    security unlock-keychain -p "$KP" "$KC"
    security import "$RUNNER_TEMP/cert.p12" -k "$KC" -P "$CSC_KEY_PASSWORD" -T /usr/bin/codesign
    security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$KP" "$KC" >/dev/null
    security list-keychains -d user -s "$KC" $(security list-keychains -d user | sed 's/"//g')
    # Sign by the identity's SHA-1 — don't hardcode the org CN.
    IDENTITY=$(security find-identity -v -p codesigning "$KC" \
               | awk '/Developer ID Application/ {print $2; exit}')
    if [ -z "$IDENTITY" ]; then
      echo "::error::No 'Developer ID Application' identity in CSC_LINK cert."
      security find-identity -v -p codesigning "$KC" || true
      exit 1
    fi
    codesign --sign "$IDENTITY" --options runtime --timestamp --force --verbose "$BIN"
    codesign --verify --verbose=2 "$BIN"
    # A bare CLI Mach-O can't be STAPLED (only .app/.dmg/.pkg) — submit a zip;
    # Gatekeeper checks notarization online on first run.
    ( cd "$(dirname "$BIN")" && /usr/bin/zip -q "$RUNNER_TEMP/crowdgpt.zip" crowdgpt )
    xcrun notarytool submit "$RUNNER_TEMP/crowdgpt.zip" \
      --apple-id "$APPLE_ID" \
      --password "$APPLE_APP_SPECIFIC_PASSWORD" \
      --team-id "$APPLE_TEAM_ID" \
      --wait
    security delete-keychain "$KC" || true
    echo "macOS binary signed + notarized."
```

Hard-won details worth copying verbatim:

- **Throwaway keychain** created per job (with `-lut 21600`), never the login
  keychain — CI is stateful enough as is.
- **`set-key-partition-list`** is what stops codesign from hanging on a
  keychain-access prompt headless runners can't show.
- **Find the identity by SHA-1** (`/Developer ID Application/`), never match on
  your org CN — renewals and org renames will silently break that.
- **`--options runtime`** (hardened runtime) is required for notarization.
- **Notarize a zip, not the Mach-O**: `notarytool` doesn't staple bare
  executables; Gatekeeper re-checks online on first launch.

### 2.6 Packaging + upload

```yaml
- name: Package (Unix)                 # tar.gz on Linux/macOS
  if: runner.os != 'Windows'
  run: |
    cd target/${{ matrix.target }}/release
    tar czf ../../../crowdgpt-${{ github.ref_name }}-${{ matrix.target }}.tar.gz crowdgpt
- name: Package (Windows)              # zip on Windows
  if: runner.os == 'Windows'
  run: |
    cd target/${{ matrix.target }}/release
    Compress-Archive -Path crowdgpt.exe -DestinationPath ../../../crowdgpt-${{ github.ref_name }}-${{ matrix.target }}.zip
- uses: actions/upload-artifact@v6
  with:
    name: crowdgpt-${{ github.ref_name }}-${{ matrix.target }}
    path: crowdgpt-${{ github.ref_name }}-${{ matrix.target }}.*
```

Asset name pattern: `crowdgpt-vX.Y.Z-<target-triple>.tar.gz|zip`. The target
triple in the name is what update-checkers and curl one-liners key on — keep it.

### 2.7 The `container-bins` job (n8-specific, but the *lesson* is general)

n8 also builds in-container helper binaries **inside its Docker base image**
(the runtime image itself) so their glibc matches the runtime container exactly
— a bare-runner build links a newer glibc than the Debian base and fails at
container start. If your product ships companion runtime components (or any
artifact that must match a runtime image's libc), do the same: compile inside
the FROM image, natively per arch, and ship the tarball as a release asset.

### 2.8 Publishing the release — notes are a file, not a field

```yaml
release:
  needs: [build, container-bins]
  runs-on: ubuntu-latest
  steps:
    - uses: actions/checkout@v6                       # to read release-notes.md
    - uses: actions/download-artifact@v7
      with: { path: artifacts, merge-multiple: true }
    # release-notes.md: first "# " line = release NAME, rest = body.
    # Missing file -> name falls back to "crowdgpt <tag>", body empty —
    # a release can never publish with auto-generated filler text.
    - uses: softprops/action-gh-release@v2
      with:
        draft: false
        name: ${{ steps.relnotes.outputs.name }}
        body_path: release-body.md
        files: artifacts/*
      env:
        GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
```

Writing the notes is part of *cutting the release*, before tagging — the
workflow reads the file **at the tag**.

### 2.9 Optional: one Discord/Slack status post per release

`notify-discord` runs `if: always()` (so partial releases also ping — that's
when it matters), collects every job's conclusion via `gh api`, and posts a
single embed. It **skips quietly when its secrets are unset**, so a missing bot
token never reddens a release. Copy the pattern for whatever chat you use.

### 2.10 `nightly.yml` — unsigned rolling prerelease

```yaml
on:
  schedule: [ { cron: "0 9 * * *" } ]
  workflow_dispatch: {}

jobs:
  build:            # same matrix as release.yml, NO signing steps
  publish:
    steps:
      - run: |
          gh release delete nightly --cleanup-tag --yes || true
          gh release create nightly artifacts/* \
            --prerelease \
            --target "$GITHUB_SHA" \
            --title "Nightly $(date -u +%Y-%m-%d) ($(echo "$GITHUB_SHA" | cut -c1-7))" \
            --notes "Unsigned nightly build from main. Not an official release."
```

The two properties that matter: **(a)** `--prerelease` so it never becomes the
"latest" release that update-checkers see; **(b)** delete-and-recreate so asset
URLs stay stable (`.../download/nightly/crowdgpt-nightly-<target>.tar.gz`).

### 2.11 `docker-base.yml` — the heavy runtime image (separate channel)

```yaml
on:
  push:
    branches: [ main ]
    paths: [ 'Dockerfile.base', 'requirements.txt' ]   # honored for BRANCH pushes
  workflow_dispatch:
```

Multi-arch (`linux/amd64,linux/arm64`) via buildx + QEMU, pushed with
`latest` + short-SHA tags, `cache-from/to: type=gha`. Remember rule 1: this
`paths:` filter is ignored on *tag* pushes — which is precisely why release
tags must not trigger this job, and equally why a tag **doesn't refresh** the
base. If you need a fresh base: push the input change, or dispatch manually.

---

## 3. Secrets checklist (set once in repo → Settings → Secrets and variables → Actions)

| Secret | Used by | Notes |
|---|---|---|
| `AZURE_TENANT_ID`, `AZURE_CLIENT_ID`, `AZURE_CLIENT_SECRET` | Windows signing | App registration principal with the Trusted Signing *Certificate Profile Contributor* role on the signing account |
| `CSC_LINK` | macOS signing | the `.p12` file **base64-encoded** (`base64 -i cert.p12 \| pbcopy`) |
| `CSC_KEY_PASSWORD` | macOS signing | the export password of that p12 |
| `APPLE_ID` | notarization | an App Store Connect user (App Manager+) |
| `APPLE_APP_SPECIFIC_PASSWORD` | notarization | NOT the Apple ID password — generate at appleid.apple.com |
| `APPLE_TEAM_ID` | notarization | the 10-char team ID, not the org name |
| (optional) `DOCKER_USERNAME`, `DOCKER_TOKEN` | base-image push | only if you ship a runtime image |
| (optional) chat bot token/ID/channel | release notify | skips quietly when unset |

---

## 4. Rollout order (do them in this sequence — each step is testable)

1. **Matrix + build + package, unsigned.** One tag → five assets. Nothing else.
   (`gh release view vX.Y.Z` and download each one; run the Linux one.)
2. **release-notes.md automation** (2.8). Next tag shows a real title/body.
3. **Nightly workflow** (2.10). Confirm `nightly` is a *prerelease* and that
   `gh release list` shows it apart from `latest`.
4. **macOS signing + notarization** (2.5). Verify from any Mac:
   `codesign -dv --verbose=2 crowdgpt` and `spctl -a -vv crowdgpt`.
5. **Windows signing** (2.4). Verify from Windows:
   `Get-AuthenticodeSignature .\crowdgpt.exe` → `Valid`, or
   `signtool verify /pa /v .\crowdgpt.exe`.
6. **Base/runtime image channel** (2.11) — only if you ship one.
7. Last: the chat-integration job (2.9). It's the only optional one.

---

## 5. CrowdGPT-specific setup (the accounts, not the YAML)

**Windows — Azure Trusted Signing:** create the Trusted Signing account + a
*public trust* code-signing certificate profile (identity validation for the
publishing entity is a prerequisite — do it first, it's the long pole); grant
the app-registration principal the Certificate Profile Contributor role on the
account; then set the three `AZURE_*` secrets. Expect the per-build signature
requests to occasionally 503/403 — that's why the workflow degrades.

**macOS — Apple:** you need a paid Apple Developer Program membership; an
**App Store Connect** user with App Manager (or at least Developer/access to
certs); a **Developer ID Application** certificate (created in App Store
Connect → Certificates, exported as p12 from Keychain Access, base64'd into
`CSC_LINK`); and an app-specific password for notarytool. Notarization checks
run online on first launch — there is no stapled ticket for a bare binary, so
don't promise "works offline" for the unsigned-path downloads.

**Do this before first release, both platforms:** sign a THROWAWAY binary and
run the two verification commands in 4.4 / 4.5. Signing config discovered
*during* a release is the classic way to ship a tag you have to delete.

---

## 6. Gotchas — steal all of them

- **Tag before bump** ≠ broken release, it IS a broken release. `crowdgpt -V`
  (or `--version`) MUST equal the tag. If they differ: re-bump, re-commit,
  delete + re-push the tag.
- **Lockfile staleness:** a version bump that didn't take in the lockfile makes
  `--locked` builds (and sometimes dependents) refuse. Bump via script; script
  aborts if the lock didn't refresh.
- **Tag pushes ignore `paths:` filters** — never hang a base-image job on tags.
- **`ubuntu-24.04-arm`** is a real, native runner label; don't QEMU-compile.
- **Bare Mach-O can't staple** — notarize the zip; first launch checks online.
- **macOS identity**: find by SHA-1 from keychain, never org-name match.
- **Signing-service flakiness is a when, not an if**: `continue-on-error` +
  ship unsigned + fix forward. Never make signing a required gate for a release
  users can still run.
- **Nightly ≠ release**: prerelease flag, never "latest", or your update
  checker and installer will ship a random build of main.
- **Write release notes before tagging** — the workflow reads them at the tag;
  nothing can compose them after the fact.
- **Companion/runtime-matching binaries**: compile inside the runtime image,
  not on the runner (glibc).

---

## 7. How to use this file as a development prompt

Give the model this file plus four facts:

```
Project: CrowdGPT (https://crowdgpt.net) — open, datacenterless AI; volunteers
run our client on their own Windows/macOS/Linux machines.
Binary name: crowdgpt (crowdgpt.exe). Language/runtime: <Rust | your stack>.
Platforms: Linux x64+arm64, macOS arm64+x64, Windows x64.
Signing: Azure Trusted Signing (account <name>, profile <name>) for Windows;
Apple Developer ID + notarization for macOS.
```

and ask it to:

1. Emit `.github/workflows/release.yml` following section 2 verbatim
   (2.1 → 2.9), substituting binary name and paths.
2. Emit `.github/workflows/nightly.yml` (2.10) and — only if a runtime image
   exists — `.github/workflows/docker-base.yml` (2.11).
3. Print the secrets checklist (section 3) as a TODO list with the exact
   in-repo path (Settings → Secrets and variables → Actions).
4. Do NOT enable any signing job until the throwaway-binary verification from
   section 4 steps 4–5 has been run by a human on a real Windows and macOS
   machine.

Then follow section 4's rollout order, top to bottom, one tag per step.

---

*Maintained in nemesis8 (`docs/CROWDGPT-BUILD-SIGN-RUNBOOK.md`). The reference
pipeline it documents is live: DeepBlueDynamics/nemesis8 →
`.github/workflows/{release,nightly,docker-base}.yml` + `scripts/bump.sh` +
`docs/RELEASING.md`.*
