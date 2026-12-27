#!/usr/bin/env bash
set -euo pipefail

macos_dir=$(CDPATH= cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
crate_dir=$(dirname -- "$macos_dir")
identity=${MACOS_SIGN_IDENTITY:--}
notary_profile=${MACOS_NOTARY_PROFILE:-}
if [[ -n "$notary_profile" && "$identity" == "-" ]]; then
    printf '%s\n' 'MACOS_NOTARY_PROFILE requires a Developer ID Application identity in MACOS_SIGN_IDENTITY.' >&2
    exit 1
fi
output=${1:-"$crate_dir/target/macos"}
mkdir -p -- "$output"
output=$(CDPATH= cd -- "$output" && pwd -P)

manifest="$crate_dir/Cargo.toml"
version=$(awk -F '"' '/^version = "/ { print $2; exit }' "$manifest")
minimum=$(/usr/libexec/PlistBuddy -c 'Print :LSMinimumSystemVersion' "$macos_dir/Info.plist")
app_stage=$(mktemp -d "${TMPDIR:-/tmp}/redis-tui-release.XXXXXXXX")
trap 'rm -rf -- "$app_stage"' EXIT
app="$app_stage/Redis TUI.app"
contents="$app/Contents"
resources="$contents/Resources"
executables="$contents/MacOS"
mkdir -p -- "$resources" "$executables"

export MACOSX_DEPLOYMENT_TARGET="$minimum"
cargo_output="${CARGO_TARGET_DIR:-"$crate_dir/target"}"
export CARGO_TARGET_DIR="$cargo_output"
for target in aarch64-apple-darwin x86_64-apple-darwin; do
    cargo build --release --locked --manifest-path "$manifest" --target "$target"
done

lipo -create \
    "$cargo_output/aarch64-apple-darwin/release/redis-tui-rust" \
    "$cargo_output/x86_64-apple-darwin/release/redis-tui-rust" \
    -output "$executables/redis-tui-rust"
xcrun clang -arch arm64 -arch x86_64 -fobjc-arc -Wall -Wextra -Werror \
    -framework AppKit "$macos_dir/Launcher.m" -o "$executables/RedisTuiLauncher"

cp -- "$macos_dir/Info.plist" "$contents/Info.plist"
/usr/libexec/PlistBuddy -c "Set :CFBundleShortVersionString $version" \
    -c "Set :CFBundleVersion $version" "$contents/Info.plist"
plutil -lint "$contents/Info.plist"
cp -- "$macos_dir/Start.command" "$resources/Start.command"
chmod 755 "$executables/redis-tui-rust" "$executables/RedisTuiLauncher" "$resources/Start.command"

iconset="$app_stage/AppIcon.iconset"
mkdir -- "$iconset"
xcrun clang -fobjc-arc -Wall -Wextra -Werror -framework AppKit "$macos_dir/AppIcon.m" -o "$app_stage/draw-icon"
"$app_stage/draw-icon" "$app_stage/icon.png"
for size in 16 32 128 256 512; do
    sips -z "$size" "$size" "$app_stage/icon.png" --out "$iconset/icon_${size}x${size}.png" >/dev/null
    doubled=$((size * 2))
    sips -z "$doubled" "$doubled" "$app_stage/icon.png" --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$resources/AppIcon.icns"
python3 "$crate_dir/third_party_notices.py" "$manifest" "$resources/Licenses" aarch64-apple-darwin x86_64-apple-darwin

if [[ "$identity" == "-" ]]; then
    sign_options=(--sign -)
else
    sign_options=(--sign "$identity" --timestamp --options runtime)
fi
codesign --force "${sign_options[@]}" "$executables/redis-tui-rust"
codesign --force "${sign_options[@]}" "$app"
codesign --verify --deep --strict "$app"
for program in redis-tui-rust RedisTuiLauncher; do
    lipo "$executables/$program" -verify_arch arm64 x86_64
done

package="Redis-TUI-$version-macOS-universal.zip"
archive="$app_stage/$package"
ditto -c -k --norsrc --keepParent "$app" "$archive"
if [[ -n "$notary_profile" ]]; then
    xcrun notarytool submit "$archive" --keychain-profile "$notary_profile" --wait \
        --output-format json > "$app_stage/notary.json"
    python3 - "$app_stage/notary.json" <<'PY'
import json
import sys

with open(sys.argv[1], encoding="utf-8") as result:
    submission = json.load(result)
if submission.get("status") != "Accepted":
    raise SystemExit(f"Apple notarization was not accepted. Submission ID: {submission.get('id', 'unknown')}")
print(f"Apple notarization accepted: {submission.get('id', 'unknown')}")
PY
    xcrun stapler staple "$app"
    ditto -c -k --keepParent "$app" "$app_stage/stapled.zip"
    ditto -x -k "$app_stage/stapled.zip" "$app_stage/verification"
    verified_app="$app_stage/verification/Redis TUI.app"
    xcrun stapler validate "$verified_app"
    codesign --verify --deep --strict "$verified_app"
    spctl --assess --type execute --verbose=2 "$verified_app"
    mv -f -- "$app_stage/stapled.zip" "$archive"
fi
unzip -tq "$archive"
(cd "$app_stage" && shasum -a 256 "$package" > "$package.sha256")
mv -f -- "$app_stage/$package" "$output/$package"
mv -f -- "$app_stage/$package.sha256" "$output/$package.sha256"
printf 'Package: %s\n' "$output/$package"
