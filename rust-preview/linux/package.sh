#!/bin/sh
set -eu

crate_dir=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd -P)
manifest="$crate_dir/Cargo.toml"
version=$(awk -F '"' '/^version = "/ { print $2; exit }' "$manifest")
target=$(rustc -vV | awk '/^host: / { print $2 }')
case "$target" in
    x86_64-unknown-linux-musl) cpu=x86_64 ;;
    aarch64-unknown-linux-musl) cpu=aarch64 ;;
    *) printf 'Unsupported Linux build target: %s\n' "$target" >&2; exit 1 ;;
esac

output=${1:-"$crate_dir/target/linux"}
mkdir -p -- "$output"
output=$(CDPATH= cd -- "$output" && pwd -P)
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
name="Redis-TUI-$version-linux-$cpu"
bundle="$stage/$name"
mkdir -- "$bundle"

# Use the compiler's bundled musl and unwind libraries.
export RUSTFLAGS="-C target-feature=+crt-static -C link-self-contained=yes"
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-"$crate_dir/target"}
cargo build --release --locked --target "$target" --manifest-path "$manifest"
binary="$bundle/redis-tui-rust"
install -m 755 "$CARGO_TARGET_DIR/$target/release/redis-tui-rust" "$binary"
strip --strip-unneeded "$binary"
elf_info=$(readelf --program-headers --dynamic "$binary")
if printf '%s\n' "$elf_info" | grep -E 'INTERP|NEEDED'; then
    printf 'Expected a statically linked Linux executable\n' >&2
    exit 1
fi

python3 "$crate_dir/third_party_notices.py" "$manifest" "$bundle/Licenses" "$target"
cp /usr/share/licenses/musl/COPYRIGHT "$bundle/Licenses/Musl-Copyright.txt"
cp /usr/share/licenses/libunwind/LICENSE.TXT "$bundle/Licenses/Libunwind-License.txt"
archive="$name.tar.gz"
tar -czf "$stage/$archive" -C "$stage" "$name"
(
    cd "$stage"
    sha256sum "$archive" > "$archive.sha256"
)
mv -f -- "$stage/$archive" "$stage/$archive.sha256" "$output/"
printf 'Package: %s/%s\n' "$output" "$archive"
