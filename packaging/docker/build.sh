#!/bin/sh
# Runs cargo inside the Ubuntu 24.04 build image, using the host's Rust toolchain.
#   packaging/docker/build.sh build --release --workspace
set -eu
root=$(cd "$(dirname "$0")/../.." && pwd)
docker image inspect gdrive-build >/dev/null 2>&1 || docker build -t gdrive-build "$root/packaging/docker"
mkdir -p "$root/target-docker"
exec docker run --rm --user "$(id -u):$(id -g)" \
    -v "$root:/src" -v "$HOME/.cargo:/cargo" -v "$HOME/.rustup:/rustup" \
    -e CARGO_HOME=/cargo -e RUSTUP_HOME=/rustup -e HOME=/tmp \
    -e CARGO_TARGET_DIR=/src/target-docker \
    -e PATH=/cargo/bin:/usr/local/bin:/usr/bin:/bin \
    -w /src gdrive-build cargo "$@"
