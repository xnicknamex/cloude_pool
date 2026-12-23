#!/usr/bin/env bash
# Builds the server and packs it with its guides (M7-4). Run from anywhere:
#   packaging/package.sh [OUTPUT_DIR]        default: target/package
# Makes cloude_pool-<version>-<target>.tar.gz (.zip on Windows) and beside it
# the same name with .sha256. Builds only from the committed lockfile.
set -euo pipefail
cd "$(dirname "$0")/.."
out=${1:-target/package}
target=$(rustc -vV | sed -n 's/^host: //p')
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
name=cloude_pool-$version-$target

cargo build --locked --release --target "$target" --bin cloude_pool
rm -rf "${out:?}/$name"
mkdir -p "$out/$name"
cp docs/operating.md docs/access-and-mounting.md "$out/$name/"

# The notices that the licenses of the dependencies ask for.
vendor=$out/vendor
rm -rf "$vendor"
cargo vendor --locked --versioned-dirs --quiet "$vendor" >/dev/null
for crate in "$vendor"/*/; do
    license=$(sed -n 's/^license = "\(.*\)"$/\1/p' "$crate/Cargo.toml")
    echo "==== $(basename "$crate") ($license)"
    find "$crate" -maxdepth 1 -type f \( -iname 'license*' -o -iname 'licence*' \
        -o -iname 'copying*' -o -iname 'copyright*' -o -iname 'notice*' \) -print0 |
        sort -z | xargs -0 -r cat
    echo
done >"$out/$name/THIRD-PARTY-NOTICES.txt"
rm -r "$vendor"

bin=target/$target/release/cloude_pool

if [[ $target == *windows* ]]; then
    cp "$bin.exe" "$out/$name/"
    cd "$out"
    rm -f "$name.zip"
    7z a -bso0 "$name.zip" "$name"
    file=$name.zip
else
    cp "$bin" packaging/cloude_pool.service "$out/$name/"
    cd "$out"
    tar --owner=0 --group=0 --numeric-owner -czf "$name.tar.gz" "$name"
    file=$name.tar.gz
fi
sha256sum "$file" >"$file.sha256"
rm -r "$name"
cat "$file.sha256"
