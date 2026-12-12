#!/usr/bin/env bash
set -euo pipefail

macos_dir=$(CDPATH= cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
crate_dir=$(dirname -- "$macos_dir")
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
python3 "$macos_dir/third_party_notices.py" "$manifest" "$resources/Licenses"

identity=${MACOS_SIGN_IDENTITY:--}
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
ditto -c -k --norsrc --keepParent "$app" "$app_stage/$package"
unzip -tq "$app_stage/$package"
mv -f -- "$app_stage/$package" "$output/$package"
printf 'Package: %s\n' "$output/$package"
