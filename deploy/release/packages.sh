#!/usr/bin/env bash
# Package the release client and its PipeWire helper as .deb, .rpm and an Arch
# package with nfpm (deploy/release/nfpm.yaml).
# Usage: packages.sh <version> <arch: x86_64|aarch64> <nfpm> <out-dir>
# Run after `cargo build --release --locked -p rusttalk-client -p rusttalk-pipewire`.
set -euo pipefail
# Files the packages install must be readable by everyone.
umask 022
version=$1 arch=$2 nfpm=$(realpath "$3") out=$4
case $arch in
  x86_64) export NFPM_ARCH=amd64 ;;
  aarch64) export NFPM_ARCH=arm64 ;;
  *) echo "unknown arch $arch" >&2; exit 1 ;;
esac
export VERSION=$version
config=$(realpath deploy/release/nfpm.yaml)
mkdir -p "$out"
out=$(realpath "$out")
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
target=${CARGO_TARGET_DIR:-target}/release
cp "$target/rusttalk-client" "$target/rusttalk-pipewire" deploy/release/rusttalk.desktop \
  deploy/release/rusttalk.svg deploy/release/install-update LICENSE NOTICE "$stage/"
for format in deb rpm arch; do echo "$format" > "$stage/package-$format"; done
cd "$stage"
# The file names match release.py's ARTIFACT pattern, which the updater reads.
"$nfpm" package -f "$config" -p deb -t "$out/rusttalk-$version-linux-$arch.deb"
"$nfpm" package -f "$config" -p rpm -t "$out/rusttalk-$version-linux-$arch.rpm"
"$nfpm" package -f "$config" -p archlinux -t "$out/rusttalk-$version-linux-$arch.pkg.tar.zst"
