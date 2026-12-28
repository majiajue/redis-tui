#!/bin/sh
set -eu

crate_dir=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd -P)
manifest="$crate_dir/Cargo.toml"
version=$(awk -F '"' '/^version = "/ { print $2; exit }' "$manifest")
target=x86_64-pc-windows-gnu
output=${1:-"$crate_dir/target/windows"}
mkdir -p -- "$output"
output=$(CDPATH= cd -- "$output" && pwd -P)
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
name="Redis-TUI-$version-windows-x86_64"
bundle="$stage/$name"
mkdir -- "$bundle"

export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-"$crate_dir/target"}
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS="-C target-feature=+crt-static -C link-arg=-static"
cargo build --release --locked --target "$target" --manifest-path "$manifest"
binary="$bundle/redis-tui-rust.exe"
install -m 755 "$CARGO_TARGET_DIR/$target/release/redis-tui-rust.exe" "$binary"
awk '{ sub(/\r$/, ""); printf "%s\r\n", $0 }' "$crate_dir/windows/Start-Redis-TUI.cmd" > "$bundle/Start-Redis-TUI.cmd"
x86_64-w64-mingw32-strip --strip-unneeded "$binary"
pe_info=$(x86_64-w64-mingw32-objdump -p "$binary")
printf '%s\n' "$pe_info" | grep -q 'Windows CUI'
if printf '%s\n' "$pe_info" | grep -Ei 'DLL Name:.*(libgcc|libwinpthread|libstdc\+\+|vcruntime|msvcp)'; then
    printf 'Found a DLL that requires a separately installed Windows runtime\n' >&2
    exit 1
fi

python3 "$crate_dir/third_party_notices.py" "$manifest" "$bundle/Licenses" "$target"
cp /usr/share/doc/mingw-w64-common/copyright "$bundle/Licenses/MinGW-Copyright.txt"
cp /usr/share/doc/gcc-mingw-w64-x86-64-win32-runtime/copyright "$bundle/Licenses/GCC-Runtime-Copyright.txt"
archive="$name.zip"
(
    cd "$stage"
    zip -X -qr "$archive" "$name"
    sha256sum "$archive" > "$archive.sha256"
)
mv -f -- "$stage/$archive" "$stage/$archive.sha256" "$output/"
printf 'Package: %s/%s\n' "$output" "$archive"
