#!/usr/bin/env bash
#
# Submit a macOS .app / .dmg / .zip to Apple's notary service, staple it and
# validate the ticket.
#
#   scripts/notarize-macos-artifact.sh <path>
#
# Credentials come from either:
#   APPLE_ID, APPLE_PASSWORD, APPLE_TEAM_ID
# or the App Store Connect API key:
#   APPLE_API_KEY (key id), APPLE_API_ISSUER, APPLE_API_KEY_PATH (AuthKey_*.p8)
#
# A .app is zipped for notarization (notarytool does not accept a bare bundle);
# the submitted archive is temporary and removed afterwards. If the artifact
# already carries a valid stapled ticket the script is a no-op.
#
set -euo pipefail

TARGET="${1:-}"
[ -n "$TARGET" ] || { echo "usage: scripts/notarize-macos-artifact.sh <path>" >&2; exit 2; }
[ -e "$TARGET" ] || { echo "notarize-macos-artifact: no such path: $TARGET" >&2; exit 1; }
command -v xcrun >/dev/null 2>&1 || { echo "notarize-macos-artifact: xcrun is required" >&2; exit 1; }

if xcrun stapler validate "$TARGET" >/dev/null 2>&1; then
  echo "notarize-macos-artifact: already notarized and stapled: $TARGET"
  exit 0
fi

AUTH_ARGS=()
if [ -n "${APPLE_ID:-}" ] && [ -n "${APPLE_PASSWORD:-}" ] && [ -n "${APPLE_TEAM_ID:-}" ]; then
  AUTH_ARGS=(--apple-id "$APPLE_ID" --password "$APPLE_PASSWORD" --team-id "$APPLE_TEAM_ID")
elif [ -n "${APPLE_API_KEY:-}" ] && [ -n "${APPLE_API_ISSUER:-}" ] && [ -n "${APPLE_API_KEY_PATH:-}" ]; then
  [ -f "$APPLE_API_KEY_PATH" ] || { echo "notarize-macos-artifact: API key file not found: $APPLE_API_KEY_PATH" >&2; exit 1; }
  AUTH_ARGS=(--key "$APPLE_API_KEY_PATH" --key-id "$APPLE_API_KEY" --issuer "$APPLE_API_ISSUER")
else
  echo "notarize-macos-artifact: no notarization credentials configured (set APPLE_ID/APPLE_PASSWORD/APPLE_TEAM_ID or APPLE_API_KEY/APPLE_API_ISSUER/APPLE_API_KEY_PATH)" >&2
  exit 2
fi

TMP=""
cleanup() {
  if [ -n "$TMP" ]; then rm -rf "$TMP"; fi
}
trap cleanup EXIT

SUBMIT="$TARGET"
if [[ "$TARGET" == *.app ]]; then
  TMP="$(mktemp -d "${TMPDIR:-/tmp}/agi-mizar-notarize.XXXXXX")"
  SUBMIT="$TMP/notarize.zip"
  ditto -c -k --keepParent "$TARGET" "$SUBMIT"
fi

LOG="$(mktemp "${TMPDIR:-/tmp}/agi-mizar-notary.XXXXXX.log")"
cleanup_log() {
  rm -f "$LOG"
  cleanup
}
trap cleanup_log EXIT

echo "notarize-macos-artifact: submitting $TARGET"
if ! xcrun notarytool submit "$SUBMIT" "${AUTH_ARGS[@]}" --wait 2>&1 | tee "$LOG"; then
  echo "notarize-macos-artifact: notarytool failed for $TARGET" >&2
  exit 1
fi
if ! grep -q 'status: Accepted' "$LOG"; then
  echo "notarize-macos-artifact: notarization was not Accepted for $TARGET" >&2
  exit 1
fi
xcrun stapler staple "$TARGET"
xcrun stapler validate "$TARGET"
echo "notarize-macos-artifact: accepted, stapled and validated: $TARGET"
