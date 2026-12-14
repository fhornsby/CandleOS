#!/bin/sh
# Prints the newest stable WPE WebKit release, such as 2.54.5: the highest
# wpewebkit-2.<even>.<n> tag in WebKit's repository. Odd minor versions are
# development releases. At least 2.50, the first with the WPEPlatform API
# Candle Browser uses.
set -eu

git ls-remote --tags --refs https://github.com/WebKit/WebKit 'refs/tags/wpewebkit-2.*' \
    | sed -n 's#.*refs/tags/wpewebkit-\(2\.[0-9]*\.[0-9]*\)$#\1#p' \
    | awk -F. '$2 % 2 == 0 && $2 >= 50' \
    | sort -t. -k1,1n -k2,2n -k3,3n \
    | tail -n 1 \
    | grep .
