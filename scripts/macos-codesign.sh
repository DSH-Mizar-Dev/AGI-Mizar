#!/usr/bin/env bash
#
# Sign or verify every Mach-O file in a directory tree.
#
#   scripts/macos-codesign.sh sign   <root> <identity>
#   scripts/macos-codesign.sh verify <root> [identity]
#
# The Tauri bundler signs the outer .app and the executables it knows about, but
# it does not sign nested resources for us. Signing the staged Resources/ tree
# first means the outer signature, DMG and updater .app.tar.gz all seal the
# same Developer ID + hardened runtime + timestamp signatures.
#
set -euo pipefail

usage() {
  cat >&2 <<'USAGE'
usage:
  scripts/macos-codesign.sh sign   <root> <identity>
  scripts/macos-codesign.sh verify <root> [identity]
USAGE
  exit 2
}

MODE="${1:-}"
ROOT="${2:-}"
IDENTITY="${3:-}"
case "$MODE" in
  sign) [ "$#" -eq 3 ] || usage ;;
  verify) [ "$#" -eq 2 ] || [ "$#" -eq 3 ] || usage ;;
  *) usage ;;
esac
[ -d "$ROOT" ] || { echo "macos-codesign: not a directory: $ROOT" >&2; exit 1; }
if [ "$MODE" = sign ] && [ -z "$IDENTITY" ]; then usage; fi

is_macho() {
  file -b "$1" 2>/dev/null | grep -q 'Mach-O'
}

verify_metadata() {
  local path="$1"
  local want_identity="${2:-}"
  local details timestamp
  details="$(codesign --display --verbose=4 "$path" 2>&1)" || {
    printf '%s\n' "$details" >&2
    return 1
  }
  if [ -n "$want_identity" ]; then
    if ! grep -Fq "Authority=$want_identity" <<<"$details"; then
      printf '%s\n' "$details" >&2
      echo "macos-codesign: $path is not signed by $want_identity" >&2
      return 1
    fi
  elif ! grep -q '^Authority=Developer ID Application:' <<<"$details"; then
    printf '%s\n' "$details" >&2
    echo "macos-codesign: $path is not signed by a Developer ID Application identity" >&2
    return 1
  fi
  if ! grep -Eq 'flags=0x[[:xdigit:]]+\([^)]*runtime' <<<"$details"; then
    printf '%s\n' "$details" >&2
    echo "macos-codesign: $path is not signed with hardened runtime" >&2
    return 1
  fi
  timestamp="$(grep -m1 -E '^[[:space:]]*Timestamp=' <<<"$details" || true)"
  if [[ -z "$timestamp" || "$timestamp" == *"=none" || "$timestamp" == *"not set" ]]; then
    printf '%s\n' "$details" >&2
    echo "macos-codesign: $path has no secure timestamp" >&2
    return 1
  fi
}

LIST="$(mktemp)"
trap 'rm -f "$LIST"' EXIT
find "$ROOT" -type f -print0 | while IFS= read -r -d '' file; do
  if is_macho "$file"; then
    printf '%s\0' "$file" >> "$LIST"
  fi
done

count=0
while IFS= read -r -d '' file; do
  count=$((count + 1))
  if [ "$MODE" = sign ]; then
    codesign --force --options runtime --timestamp --sign "$IDENTITY" "$file"
    codesign --verify --strict --verbose=2 "$file"
    verify_metadata "$file" "$IDENTITY"
  else
    codesign --verify --strict --verbose=2 "$file"
    verify_metadata "$file" "$IDENTITY"
  fi
done < "$LIST"

if [ "$count" -eq 0 ]; then
  echo "macos-codesign: no Mach-O files found under $ROOT" >&2
  exit 1
fi
if [ "$MODE" = sign ]; then
  echo "macos-codesign: signed $count Mach-O files under $ROOT"
else
  echo "macos-codesign: verified $count Mach-O files under $ROOT"
fi
