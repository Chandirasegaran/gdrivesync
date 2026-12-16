#!/bin/sh
# Builds dist/com.segar.gdrivesync_<version>_amd64.deb inside the Ubuntu 24.04 container.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
packaging/docker/build.sh build --release --locked --workspace
docker run --rm --user "$(id -u):$(id -g)" -v "$root:/src" -w /src -e HOME=/tmp gdrive-build \
    sh packaging/assemble-deb.sh
