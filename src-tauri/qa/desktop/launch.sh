#!/bin/sh
set -eu
umask 077

mode=${1-}
case "$mode" in
  live) product='TokenMeter WB Desktop QA AC10 Shape 8Lehru' ;;
  fixture) product='TokenMeter WB Desktop Fixture Observe Fix 797vLm' ;;
  *) printf '%s\n' 'Expected live or fixture.' >&2; exit 2 ;;
esac
shift
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
root=$(CDPATH= cd -- "$here/../../../.." && pwd -P)
app="$root/artifacts/$product.app"
case "$root" in
  /private/tmp/tokenmeter-wb-desktop.*) ;;
  *) exit 2 ;;
esac
[ "$(stat -f '%OLp' "$root")" = 700 ]
codesign --verify --strict --deep "$app"
if [ "$mode" = fixture ]; then
  exec /usr/bin/sandbox-exec -f "$here/fixture.sb" \
    "$app/Contents/MacOS/tokenmeter" --workbuddy-desktop-qa "$@"
fi
exec "$app/Contents/MacOS/tokenmeter" --workbuddy-desktop-qa "$@"
