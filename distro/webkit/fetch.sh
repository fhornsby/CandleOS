#!/bin/sh
# Downloads WPE WebKit VERSION's release tarball from wpewebkit.org into DIR
# and unpacks it there as DIR/wpewebkit-VERSION, checked against the
# release's published SHA-256 sum when there is one.
set -eu

version=$1
dir=$2
release="wpewebkit-$version"
url="https://wpewebkit.org/releases/$release.tar.xz"

mkdir -p "$dir"
cd "$dir"
curl -fL --retry 3 -o "$release.tar.xz" "$url"
if curl -fsL --retry 3 -o "$release.tar.xz.sums" "$url.sums" \
    && grep -q "$release.tar.xz" "$release.tar.xz.sums"; then
    # The .sums file lists several digests; the SHA-256 one is 64 hex digits
    sum=$(grep -E "^[0-9a-f]{64}[[:space:]]+\*?$release\.tar\.xz$" "$release.tar.xz.sums" | head -n 1 | cut -c1-64)
    if [ -n "$sum" ]; then
        printf '%s  %s\n' "$sum" "$release.tar.xz" | sha256sum -c
    else
        echo "warning: no SHA-256 sum for $release in $url.sums; relying on HTTPS alone" >&2
    fi
else
    echo "warning: $url.sums isn't there; relying on HTTPS alone" >&2
fi
tar -xf "$release.tar.xz"
rm -f "$release.tar.xz" "$release.tar.xz.sums"
