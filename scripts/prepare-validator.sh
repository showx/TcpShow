#!/bin/sh
# Fetch the official Nu Html Checker distribution once, without running npm
# install scripts. The application never downloads anything during validation.
set -eu
cd "$(dirname "$0")/.."
version=26.12.22
dir=build/validator
mkdir -p "$dir"
work=$(mktemp -d "$dir/.download.XXXXXXXX")
trap 'rm -f "$work/vnu.tgz" "$work/vnu.jar" "$work/LICENSE"; rmdir "$work"' EXIT
curl --proto '=https' --proto-redir '=https' --fail --show-error --location \
    "https://registry.npmjs.org/vnu-jar/-/vnu-jar-$version.tgz" -o "$work/vnu.tgz"
echo "1350f94d396a5efef624a887a7292737e37eb9b68fcdb4e09fcd32eec4ee984f  $work/vnu.tgz" | shasum -a 256 -c -
tar -xOf "$work/vnu.tgz" package/build/dist/vnu.jar > "$work/vnu.jar"
tar -xOf "$work/vnu.tgz" package/LICENSE > "$work/LICENSE"
echo "8698214009140805a6eecaebd0f978489814c7c7def7948fcbfa7fa4913c089b  $work/vnu.jar" | shasum -a 256 -c -
mv "$work/vnu.jar" "$work/LICENSE" "$dir/"
