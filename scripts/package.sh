#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
[[ $(uname -sm) == 'Linux x86_64' ]]
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$HOME=/build --remap-path-prefix=$PWD=/src --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo"
cargo build --locked --release
binary=target/release/inferwhy
if grep -aFq -e "$HOME/" -e "$PWD/" -e '/home/' "$binary"; then
    echo 'Local paths found in release binary' >&2
    exit 1
fi
stage=$(mktemp -d)
trap 'rm -r -- "$stage"' EXIT
mkdir -p target/dist
install -m755 "$binary" scripts/sweep.sh "$stage/"
install -m644 README.md "$stage/"
install -Dm644 docs/dashboard.png "$stage/docs/dashboard.png"
install -Dm644 -t "$stage/docs/capacity" docs/capacity/{grid,extended}.{md,json}
python3 scripts/notices.py > "$stage/THIRD-PARTY-NOTICES.txt"
"$stage/inferwhy" --version
tar --sort=name --numeric-owner --owner=0 --group=0 --mtime=@0 -czf target/dist/inferwhy-linux-x86_64.tar.gz -C "$stage" inferwhy README.md docs/dashboard.png docs/capacity sweep.sh THIRD-PARTY-NOTICES.txt
cd target/dist
sha256sum inferwhy-linux-x86_64.tar.gz > checksums.txt
sha256sum -c checksums.txt
