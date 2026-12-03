#!/bin/sh
# Prints bucket/linkd.json for a release tag from the .sha256 file the release job attached.
# usage: scoop.sh <tag> <repo-owner/repo> <dir containing the *.zip.sha256 file>
set -eu
tag=$1
repo=$2
dir=$3
target=x86_64-pc-windows-msvc
hash=$(cut -d' ' -f1 "$dir/linkd-$tag-$target.zip.sha256")
cat <<JSON
{
    "version": "${tag#v}",
    "description": "Configures, troubleshoots and maintains direct Thunderbolt, USB and LAN links between machines",
    "homepage": "https://github.com/$repo",
    "license": "MIT",
    "architecture": {
        "64bit": {
            "url": "https://github.com/$repo/releases/download/$tag/linkd-$tag-$target.zip",
            "hash": "$hash",
            "extract_dir": "linkd-$tag-$target"
        }
    },
    "bin": ["linkd.exe", "linkctl.exe"]
}
JSON
