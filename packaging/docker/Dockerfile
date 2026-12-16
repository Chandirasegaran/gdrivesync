# Build image: oldest supported release, so the .deb runs on Ubuntu 24.04+ / Debian 13+.
FROM ubuntu:24.04
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    build-essential pkg-config libgtk-4-dev libadwaita-1-dev dpkg-dev ca-certificates
