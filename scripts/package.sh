#!/usr/bin/env bash
#
# Build a signed, installable bundle.
#
# Tauri's bundler lives in its CLI, which is a separate install:
#
#   cargo install tauri-cli --version '^2' --locked
#
# The Rust build alone (cargo build -p agi-app) produces a runnable binary, but
# not a .app, a .dmg, an .msi or an .exe installer — those need the CLI, and on
# macOS a signature and a notarization ticket before Gatekeeper will open them
# without a warning.
#
# Usage:
#   scripts/package.sh              # the current platform
#   scripts/package.sh --universal  # macOS: arm64 + x86_64 in one bundle
#
set -euo pipefail

cd "$(dirname "$0")/.."

arch_list() {
  local path="$1"
  lipo -archs "$path" 2>/dev/null \
    | tr ' ' '\n' \
    | sed '/^$/d' \
    | LC_ALL=C sort \
    | tr '\n' ' '
}

verify_bundle_sidecar_arch() {
  local app_archs="$1"
  local sidecar="$2"
  local sidecar_archs

  if [[ ! -x "$sidecar" ]]; then
    echo "error: the bundle is missing executable $sidecar" >&2
    return 1
  fi
  sidecar_archs="$(arch_list "$sidecar")" || {
    echo "error: cannot read architectures from $sidecar" >&2
    return 1
  }
  if [[ "$sidecar_archs" != "$app_archs" ]]; then
    echo "error: $sidecar has architectures '$sidecar_archs', but the app binary has '$app_archs'" >&2
    return 1
  fi
}

verify_codesign_metadata() {
  local path="$1"
  local details
  local timestamp

  details="$(codesign --display --verbose=4 "$path" 2>&1)" || {
    printf '%s\n' "$details" >&2
    echo "error: cannot read code signature details from $path" >&2
    return 1
  }
  if ! grep -Eq 'flags=0x[[:xdigit:]]+\([^)]*runtime' <<<"$details"; then
    printf '%s\n' "$details" >&2
    echo "error: $path is not signed with the hardened runtime flag" >&2
    return 1
  fi
  timestamp="$(grep -m1 -E '^[[:space:]]*Timestamp=' <<<"$details" || true)"
  if [[ -z "$timestamp" || "$timestamp" == *"=none" || "$timestamp" == *"not set" ]]; then
    printf '%s\n' "$details" >&2
    echo "error: $path has no secure timestamp" >&2
    return 1
  fi
}

has_notarization_credentials() {
  if [[ -n "${APPLE_ID:-}" && -n "${APPLE_PASSWORD:-}" && -n "${APPLE_TEAM_ID:-}" ]]; then
    return 0
  fi
  if [[ -n "${APPLE_API_KEY:-}" && -n "${APPLE_API_ISSUER:-}" && -n "${APPLE_API_KEY_PATH:-}" ]]; then
    return 0
  fi
  return 1
}

if ! cargo tauri --version >/dev/null 2>&1; then
  cat >&2 <<'MISSING'
cargo-tauri is not installed.

  cargo install tauri-cli --version '^2' --locked

Without it, `cargo build -p agi-app --release` still produces a binary, but no
installer, no icon, no bundle metadata and no signature.
MISSING
  exit 1
fi

# The hook shim ships inside the app: the installer writes an absolute path to
# it into ~/.claude/settings.json, so it has to exist where the bundle puts it.
# It goes in as a Tauri resource — resources are signed and notarized with the
# bundle, which a file copied in afterwards would not be.
TARGET_DIR="${CARGO_TARGET_DIR:-target}"
mkdir -p crates/agi-app/resources
if [[ "${1:-}" == "--universal" ]]; then
  rustup target add aarch64-apple-darwin x86_64-apple-darwin
  cargo build --release -p agi-hook-shim --target aarch64-apple-darwin
  cargo build --release -p agi-hook-shim --target x86_64-apple-darwin
  lipo -create -output crates/agi-app/resources/agi-mizar-hook \
    "$TARGET_DIR/aarch64-apple-darwin/release/agi-mizar-hook" \
    "$TARGET_DIR/x86_64-apple-darwin/release/agi-mizar-hook"
else
  cargo build --release -p agi-hook-shim
  cp "$TARGET_DIR/release/agi-mizar-hook" crates/agi-app/resources/agi-mizar-hook
fi
chmod +x crates/agi-app/resources/agi-mizar-hook

# The remote-agent sidecar. It is what the settings-page install button runs,
# so it has to be inside the signed bundle, not a path the user happened to
# build in a target directory. A universal bundle needs a universal sidecar.
mkdir -p crates/agi-app/resources/bin
if [[ "${1:-}" == "--universal" ]]; then
  cargo build --release -p agi-remote --target aarch64-apple-darwin
  cargo build --release -p agi-remote --target x86_64-apple-darwin
  lipo -create -output crates/agi-app/resources/bin/agi-remote \
    "$TARGET_DIR/aarch64-apple-darwin/release/agi-remote" \
    "$TARGET_DIR/x86_64-apple-darwin/release/agi-remote"
else
  cargo build --release -p agi-remote
  cp "$TARGET_DIR/release/agi-remote" crates/agi-app/resources/bin/agi-remote
fi
chmod +x crates/agi-app/resources/bin/agi-remote

TARGET_ARGS=()
if [[ "${1:-}" == "--universal" ]]; then
  # One bundle that runs natively on both Apple Silicon and Intel. The CLI builds
  # both and lipos them; it needs both targets installed.
  TARGET_ARGS=(--target universal-apple-darwin)
fi

# cua-mcp and agi-cua-bridge use the same architecture as the app bundle:
# host-only locally, arm64 + x86_64 for a universal package.
if [[ "${1:-}" == "--universal" ]]; then
  scripts/package-macos-sidecars.sh --universal
else
  scripts/package-macos-sidecars.sh
fi

# The Computer Use adapter is loaded by DSH from inside the app bundle: the
# managed enrollment row points at `Resources/dsh-mizar/lib/computer-use.js`,
# and that module imports its siblings (`./computer-use/runtime.js`,
# `../link/endpoint.js`). Ship the plugin's compiled `lib/` as a resource so
# those relative imports resolve. The workspace's `dsh/` is the source; a
# release machine without it can set `DSH_PLUGIN_LIB`.
DSH_LIB="${DSH_PLUGIN_LIB:-../dsh/lib}"
if [[ ! -f "$DSH_LIB/computer-use.js" ]]; then
  echo "error: no dsh plugin lib at $DSH_LIB (set DSH_PLUGIN_LIB to dsh-mizar's lib/)" >&2
  exit 1
fi
rm -rf crates/agi-app/resources/dsh-mizar
mkdir -p crates/agi-app/resources/dsh-mizar
cp -R "$DSH_LIB" crates/agi-app/resources/dsh-mizar/lib

# Node code-mode runtime (js / js_reset / turn_ended). Tracked in `cua-js/`,
# staged here because `crates/agi-app/resources/` is generated and gitignored.
rm -rf crates/agi-app/resources/cua-js
cp -R cua-js crates/agi-app/resources/cua-js

# Sign every nested Mach-O before the bundler runs. Tauri signs the outer .app
# (and notarizes it when credentials are configured); pre-signing the resource
# tree means the app signature, DMG and updater .app.tar.gz all carry the same
# Developer ID + hardened runtime + timestamp signatures, and notarization no
# longer rejects nested binaries.
if [[ -n "${APPLE_SIGNING_IDENTITY:-}" ]]; then
  scripts/macos-codesign.sh sign crates/agi-app/resources "$APPLE_SIGNING_IDENTITY"
fi

# Signing and notarization, when the machine can do them.
#
# Tauri's bundler signs and notarizes on its own when these are set. Checking
# here turns "the DMG looked fine" into a sentence about what it actually is.
if [[ -n "${APPLE_SIGNING_IDENTITY:-}" ]]; then
  if ! security find-identity -v -p codesigning | grep -qF "$APPLE_SIGNING_IDENTITY"; then
    echo "warning: APPLE_SIGNING_IDENTITY is not in this keychain; the bundle will be ad-hoc signed" >&2
  fi
  if ! has_notarization_credentials; then
    echo "warning: notarization credentials are incomplete; the bundle will be signed but not notarized" >&2
  fi
else
  echo "note: no APPLE_SIGNING_IDENTITY; the bundle is ad-hoc signed and runs only on this Mac" >&2
fi

# The updater's signature is what makes a downloaded bundle trusted; without the
# key the CLI refuses to produce the updater artifacts, which is the correct
# failure for a release but not for a local build.
UPDATER_ARTIFACTS=false
if [[ -n "${TAURI_SIGNING_PRIVATE_KEY:-}" || -n "${TAURI_SIGNING_PRIVATE_KEY_PATH:-}" ]]; then
  UPDATER_ARTIFACTS=true
else
  echo "note: no TAURI_SIGNING_PRIVATE_KEY; updater artifacts will not be produced" >&2
fi

if [[ ! -x crates/agi-app/resources/bin/llama-server ]]; then
  echo "note: no llama-server in resources/bin; run scripts/fetch-llama.sh" >&2
fi

set +e
cargo tauri build ${TARGET_ARGS[@]+"${TARGET_ARGS[@]}"} \
  --config "{\"bundle\":{\"createUpdaterArtifacts\":${UPDATER_ARTIFACTS},\"resources\":{\"resources/agi-mizar-hook\":\"agi-mizar-hook\",\"resources/cua-mcp\":\"cua-mcp\",\"resources/agi-cua-bridge\":\"agi-cua-bridge\",\"resources/cua-js\":\"cua-js\",\"resources/bin\":\"bin\",\"resources/dsh-mizar\":\"dsh-mizar\"}}}"
BUNDLE_STATUS=$?
set -e

# Nested binaries are not signed by the bundler: it signs MacOS/, Frameworks/
# and friends, not Resources/. Every dylib and the runner itself have to be
# signed with the same identity first, then the app re-signed around them. Do
# not use --deep here: it signs with the wrong options and hides the real error.
APP_DIR="$TARGET_DIR/release/bundle/macos/AGI Mizar.app"
if [[ "${#TARGET_ARGS[@]}" -gt 0 ]]; then
  APP_DIR="$TARGET_DIR/${TARGET_ARGS[1]}/release/bundle/macos/AGI Mizar.app"
fi
if [[ ! -d "$APP_DIR" ]]; then
  echo "error: tauri build failed before producing $APP_DIR (exit $BUNDLE_STATUS)" >&2
  exit "$BUNDLE_STATUS"
fi
if [[ "$BUNDLE_STATUS" -ne 0 ]]; then
  echo "warning: tauri exited $BUNDLE_STATUS after producing the app bundle; continuing without updater artifacts" >&2
fi

APP_EXECUTABLE="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleExecutable' "$APP_DIR/Contents/Info.plist")"
APP_MAIN_BINARY="$APP_DIR/Contents/MacOS/$APP_EXECUTABLE"
if [[ ! -x "$APP_MAIN_BINARY" ]]; then
  echo "error: the bundle is missing its main executable at $APP_MAIN_BINARY" >&2
  exit 1
fi
APP_ARCHS="$(arch_list "$APP_MAIN_BINARY")" || {
  echo "error: cannot read architectures from the app executable $APP_MAIN_BINARY" >&2
  exit 1
}

CUA_MCP_BUNDLED="$APP_DIR/Contents/Resources/cua-mcp"
CUA_BRIDGE_BUNDLED="$APP_DIR/Contents/Resources/agi-cua-bridge"
verify_bundle_sidecar_arch "$APP_ARCHS" "$CUA_MCP_BUNDLED"
verify_bundle_sidecar_arch "$APP_ARCHS" "$CUA_BRIDGE_BUNDLED"
echo "sidecars: cua-mcp and agi-cua-bridge match app architectures: $APP_ARCHS"

# The resources were signed before the build, so the bundler sealed them into
# the outer app signature. Verify rather than re-sign here: re-signing after the
# DMG and updater tarball were written would make the on-disk app differ from
# the packaged ones and break a stapled notarization ticket.
if [[ -n "${APPLE_SIGNING_IDENTITY:-}" ]]; then
  scripts/macos-codesign.sh verify "$APP_DIR/Contents" "$APPLE_SIGNING_IDENTITY"
  codesign --verify --deep --strict --verbose=2 "$APP_DIR"
  verify_codesign_metadata "$APP_DIR"
fi

# The bundler notarizes the .app, but the disk image around it is ours to
# submit. A DMG that is signed and not notarized is still rejected by
# Gatekeeper — "Unnotarized Developer ID" — so this step is not optional for a
# build somebody else will install.
BUNDLE_DIR="$TARGET_DIR/release/bundle"
if [[ "${#TARGET_ARGS[@]}" -gt 0 ]]; then
  BUNDLE_DIR="$TARGET_DIR/${TARGET_ARGS[1]}/release/bundle"
fi
DMG="$(find "$BUNDLE_DIR/dmg" -maxdepth 1 -name '*.dmg' -print -quit 2>/dev/null || true)"
if [[ -n "$DMG" ]]; then
  if ! xcrun stapler validate "$DMG" >/dev/null 2>&1; then
    if has_notarization_credentials; then
      scripts/notarize-macos-artifact.sh "$DMG"
    else
      echo "warning: $DMG is not notarized (set APPLE_ID, APPLE_PASSWORD, APPLE_TEAM_ID or APPLE_API_KEY, APPLE_API_ISSUER, APPLE_API_KEY_PATH)" >&2
    fi
  fi
  xcrun stapler validate "$DMG" >/dev/null 2>&1 && echo "dmg: notarized and stapled"
fi

# The Tauri CLI writes the updater artifacts (the .app.tar.gz and its .sig) but
# not `latest.json`: that manifest is a release-level merge of every platform and
# its URLs point at the GitHub release. Write the local one here with the same
# tool CI runs, so a hand-built release can be published with the manifest the
# updater expects. GitHub renames uploaded assets (spaces become dots), and the
# tool applies that rule when it builds the URL.
LATEST_JSON=""
if [[ "$UPDATER_ARTIFACTS" == true ]]; then
  SIG_FILE="$(find "$BUNDLE_DIR/macos" -maxdepth 1 -name '*.app.tar.gz.sig' -print -quit 2>/dev/null || true)"
  VERSION="$(sed -n 's/^[[:space:]]*"version": "\([0-9][^"]*\)".*/\1/p' crates/agi-app/tauri.conf.json | head -1)"
  if [[ -z "$SIG_FILE" ]]; then
    echo "warning: updater artifacts were enabled but no .app.tar.gz.sig exists under $BUNDLE_DIR/macos; latest.json not written" >&2
  elif [[ -z "$VERSION" ]]; then
    echo "warning: cannot read the bundle version from crates/agi-app/tauri.conf.json; latest.json not written" >&2
  elif ! command -v node >/dev/null 2>&1; then
    echo "error: node is not on PATH; scripts/updater-json.mjs writes latest.json for updater builds" >&2
    exit 1
  else
    LATEST_JSON="$BUNDLE_DIR/latest.json"
    node scripts/updater-json.mjs \
      --version "$VERSION" \
      --tag "v$VERSION" \
      --repo "${RELEASE_REPO:-DSH-Mizar-Dev/AGI-Mizar}" \
      --out "$LATEST_JSON" \
      --platform "darwin-aarch64=$SIG_FILE" \
      --platform "darwin-x86_64=$SIG_FILE"
    echo "latest.json: $LATEST_JSON (darwin-aarch64, darwin-x86_64)"
  fi
fi

if [[ -n "${APPLE_SIGNING_IDENTITY:-}" ]] && has_notarization_credentials; then
  cat <<DONE

Built, signed and notarized. Gatekeeper on another Mac will open it.

DONE
else
  cat <<'NEXT'

Built. What the bundle still needs before anybody can install it:

  macOS
    APPLE_SIGNING_IDENTITY="Developer ID Application: …"
    APPLE_ID, APPLE_PASSWORD (an app-specific password), APPLE_TEAM_ID
    The CLI signs and notarizes when those are set; without them the .app runs
    only on this machine (right-click → Open), and the .dmg is unsigned.

  Windows
    A code-signing certificate in the user's store. Without one, SmartScreen
    warns on first run; the installer still works.

  Both
    The first launch should offer to install the Claude Code hooks rather than
    doing it silently — ~/.claude/settings.json belongs to the operator.
NEXT
fi

# The release upload needs both the signed bundle and the manifest that points
# at it; saying which of the two is missing here saves a failed release.
if [[ -n "$LATEST_JSON" ]]; then
  echo "updater: latest.json is at $LATEST_JSON — upload it next to the .app.tar.gz and its .sig"
elif [[ "$UPDATER_ARTIFACTS" == true ]]; then
  echo "updater: no latest.json was written (see the warning above)" >&2
fi
