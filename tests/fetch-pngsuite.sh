#!/bin/sh
# Downloads the PngSuite test images into tests/pngsuite, from the copy that
# the image-png project keeps.
set -eu
commit=6f79aaacd121e63c31290917a93052df807c29ac
cd "$(dirname "$0")"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
curl -fsSL "https://codeload.github.com/image-rs/image-png/tar.gz/$commit" | tar xz -C "$work"
rm -rf pngsuite
mv "$work/image-png-$commit/tests/pngsuite" pngsuite
