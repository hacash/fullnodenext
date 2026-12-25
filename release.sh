#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
export SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-$(date -u +%s)}"
mkdir -p dist
stage=$(mktemp -d dist/.build.XXXXXXXX)
trap 'rm -rf -- "$stage"' EXIT
build() { cargo build --locked --release "$@"; }
native="$CARGO_TARGET_DIR/release"
build -p fullnode -p supply-audit --features fullnode/leveldb,supply-audit/leveldb
for bin in fullnode supply_audit; do
    install -m755 "$native/$bin" "$stage/hacash_${bin}_ubuntu"
done
build -p worker --features cx16rs
for bin in poworker diaworker; do
    install -m755 "$native/$bin" "$stage/hacash_${bin}_ubuntu"
done
if [[ ${OPENCL:-1} == 1 ]]; then
    build -p worker --features cx16rs,opencl
    for bin in poworker diaworker; do
        install -m755 "$native/$bin" "$stage/hacash_${bin}_opencl_ubuntu"
    done
fi
if [[ ${MUSL:-1} == 1 ]]; then
    target=x86_64-unknown-linux-musl
    build -p fullnode --target "$target" --no-default-features --features redb
    install -m755 "$CARGO_TARGET_DIR/$target/release/fullnode" "$stage/hacash_fullnode_linux_musl"
fi
cp ./*.ini.example "$stage/"
(cd "$stage" && sha256sum hacash_* *.ini.example > SHA256SUMS)
version=$("$stage/hacash_fullnode_ubuntu" --version | cut -d' ' -f2)
out="dist/hacash-fullnode-$version-linux-x86_64.tar.gz"
tar --sort=name --mtime="@$SOURCE_DATE_EPOCH" --owner=0 --group=0 -czf "$stage.tar.gz" -C "$stage" .
mv "$stage.tar.gz" "$out"
echo "$out"
