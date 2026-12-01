#!/bin/bash
# JSON allow-list gate: glaspen2-owned runtime must be typed protobuf.
#
# Allowed JSON:
# - third-party APIs we cannot change: GitHub update API, chat auth, OCR service
# - one-time legacy DB migrations (read-only)
# - Rust unit tests that mostly live in #[cfg(test)] modules
# - Flutter framework artifacts: ARB, Xcode Contents.json, generated pbjson/FRB
# - test fixtures
set -euo pipefail

fail=0
say_fail() { echo "JSON_ALLOWLIST_FAIL: $*"; fail=1; }

# ---- Rust ----
ALLOWED_RUST=(
  "crates/glaspen-core/src/db.rs"
  "crates/glaspen-core/src/export/bubbles.rs"
  "crates/glaspen-core/src/ocr.rs"
  "crates/glaspen-core/src/update.rs"
  "chat/src/auth.rs"
  "crates/glaspen-core/src/settings.rs"
  "crates/glaspen-core/src/settings_form.rs"
  "crates/glaspen-core/src/settings_apply.rs"
  "crates/glaspen-core/src/settings_snapshot.rs"
  "crates/glaspen-core/src/ui.rs"
)

while IFS= read -r file; do
  rel="${file#./}"
  ok=0
  for allowed in "${ALLOWED_RUST[@]}"; do
    if [ "$rel" = "$allowed" ]; then ok=1; break; fi
  done
  if [ "$ok" -ne 1 ]; then
    say_fail "Rust serde_json outside allow-list: $rel"
  fi
done < <(git grep -l -E 'serde_json|json!' -- '*.rs' 2>/dev/null | sort -u)

# ---- Dart panel ----
while IFS= read -r line; do
  say_fail "Dart jsonEncode/jsonDecode outside generated code: $line"
done < <(git grep -n -E 'jsonEncode|jsonDecode' -- '*.dart' 2>/dev/null | grep '^flutter_settings/lib/' | grep -v 'src/rust/frb_generated' | grep -v 'src/proto/glaspen/ipc/v1/ipc.pbjson.dart' || true)

while IFS= read -r line; do
  file="${line%%:*}"
  case "$file" in
    flutter_settings/lib/main.dart) ;;
    flutter_settings/lib/src/rust/frb_generated*.dart) ;;
    flutter_settings/lib/src/proto/glaspen/ipc/v1/ipc.pbjson.dart) ;;
    *) say_fail "Dart dart:convert outside allow-list: $line" ;;
  esac
done < <(git grep -n 'dart:convert' -- '*.dart' 2>/dev/null | grep '^flutter_settings/lib/' || true)

# ---- tracked JSON files ----
while IFS= read -r file; do
  case "$file" in
    flutter_settings/lib/l10n/*.arb) ;;
    flutter_settings/macos/Runner/Assets.xcassets/*/Contents.json) ;;
    flutter_settings/test/fixtures/*.json) ;;
    *) say_fail "tracked JSON file outside allow-list: $file" ;;
  esac
done < <(git ls-files '*.json' '*.arb' 2>/dev/null)

if [ "$fail" -ne 0 ]; then
  echo "JSON_ALLOWLIST_FAILED"
  exit 1
fi
echo "✓ JSON allow-list gate passed"
