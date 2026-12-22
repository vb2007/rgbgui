#!/bin/sh
# Fails if the tag already exists on origin. A checkout has no tags, so ask the remote.
set -u
git ls-remote --exit-code --tags origin "refs/tags/$1" >/dev/null
case $? in
    2) echo "Tag $1 is free." ;;
    0) echo "::error::Tag $1 already exists. Bump the version in source/Cargo.toml first."; exit 1 ;;
    *) echo "::error::Could not list the tags on origin."; exit 1 ;;
esac
