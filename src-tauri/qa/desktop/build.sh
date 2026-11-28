#!/bin/sh
set -eu
umask 077

case "${1-}" in
  live)
    mode=live
    feature=workbuddy-desktop-qa
    product='TokenMeter WB Desktop QA AC10 Shape 8Lehru' ;;
  fixture)
    mode=fixture
    feature=workbuddy-desktop-qa-synthetic
    product='TokenMeter WB Desktop Fixture Observe Fix 797vLm' ;;
  *) printf '%s\n' 'Expected live or fixture.' >&2; exit 2 ;;
esac

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
source=$(CDPATH= cd -- "$here/../../.." && pwd -P)
root=$(CDPATH= cd -- "$source/.." && pwd -P)
case "$root" in
  /private/tmp/tokenmeter-wb-desktop.*) ;;
  *) printf '%s\n' 'Expected private physical task root.' >&2; exit 2 ;;
esac
[ "$(stat -f '%OLp' "$root")" = 700 ]
target="$root/build-target"
artifacts="$root/artifacts"
[ -d "$artifacts" ] && [ ! -L "$artifacts" ] && [ "$(stat -f '%OLp' "$artifacts")" = 700 ]
destination="$artifacts/$product.app"
[ ! -e "$destination" ] && [ ! -L "$destination" ]
[ ! -L "$target" ]

cd "$source"
/usr/bin/env -u TAURI_CONFIG \
  -u APPLE_SIGNING_IDENTITY -u APPLE_CERTIFICATE -u APPLE_CERTIFICATE_PASSWORD \
  -u APPLE_ID -u APPLE_PASSWORD -u APPLE_TEAM_ID \
  -u APPLE_API_KEY -u APPLE_API_KEY_PATH -u APPLE_API_ISSUER \
  -u TAURI_SIGNING_PRIVATE_KEY -u TAURI_SIGNING_PRIVATE_KEY_PASSWORD \
  CARGO_TARGET_DIR="$target" CARGO_NET_OFFLINE=true \
  npm_config_offline=true npm_config_update_notifier=false \
  node node_modules/@tauri-apps/cli/tauri.js build \
  --config "$here/$mode.json" --target aarch64-apple-darwin --bundles app \
  --features "custom-protocol,$feature" --ci -- --locked --offline

staging=$(mktemp -d "$root/.pack-$mode.XXXXXX")
app="$staging/$product.app"
ditto "$target/aarch64-apple-darwin/release/bundle/macos/$product.app" "$app"
if [ "$mode" = live ]; then
  helper="$app/Contents/Helpers/WorkBuddy QA Opener.app"
  mkdir -p "$helper/Contents/MacOS"
  cp "$source/src-tauri/qa/WorkBuddyQAOpener-Info.plist" "$helper/Contents/Info.plist"
  xcrun swiftc -O -target arm64-apple-macos14 \
    "$source/src-tauri/qa/WorkBuddyQAOpener.swift" -o "$helper/Contents/MacOS/workbuddy-qa-opener"
  codesign --force --sign - "$helper"
fi
codesign --force --sign - "$app"
codesign --verify --strict --deep "$app"
# The task root is private and this stage has a single writer. Never replace an artifact.
[ ! -e "$destination" ] && [ ! -L "$destination" ]
mv "$app" "$destination"
rmdir "$staging"
