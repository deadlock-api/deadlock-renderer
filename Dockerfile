# syntax=docker/dockerfile:1.7
# Targets:
#   runtime    everything rendering needs (Proton, Steam bootstrap, Xvfb, PulseAudio, ffmpeg, the
#              capture layer) without a program: base image for your own one that uses the library
#   (default)  runtime + the deadlock-renderer command line program

FROM rust:1-trixie AS build-base
RUN apt-get update && apt-get install -y --no-install-recommends libvulkan-dev protobuf-compiler libprotobuf-dev && rm -rf /var/lib/apt/lists/*
WORKDIR /src

FROM build-base AS layer
COPY capture-layer capture-layer
RUN gcc -O2 -Wall -shared -fPIC -fvisibility=hidden -o /usr/local/lib/libdlr_capture.so capture-layer/capture_layer.c -lpthread

FROM build-base AS build
COPY Cargo.toml Cargo.lock ./
COPY crates crates
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p deadlock-renderer \
 && cp target/release/deadlock-renderer /usr/local/bin/

FROM debian:trixie-slim AS runtime
ARG PROTON_VERSION=GE-Proton11-7
ENV DEBIAN_FRONTEND=noninteractive
# steam-libs pull in the (32-bit) libraries the Steam client needs; Proton needs python3.
RUN sed -i 's/Components: main/Components: main contrib non-free non-free-firmware/' /etc/apt/sources.list.d/debian.sources \
 && dpkg --add-architecture i386 && apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates curl xz-utils python3 xvfb xauth dbus procps ffmpeg pulseaudio pulseaudio-utils \
        steam-libs steam-libs-i386 \
        libvulkan1 mesa-vulkan-drivers \
        libgl1 libgl1:i386 libegl1 \
        libfreetype6 libfontconfig1 fonts-dejavu-core libgnutls30 \
 && rm -rf /var/lib/apt/lists/* /usr/share/doc /usr/share/man

# GE-Proton: Wine + the lsteamclient bridge the game uses to talk to the Steam client.
# Gecko/Mono (HTML/.NET) are not needed by the game.
RUN mkdir -p /opt/proton \
 && curl -fsSL "https://github.com/GloriousEggroll/proton-ge-custom/releases/download/${PROTON_VERSION}/${PROTON_VERSION}-x86_64.tar.gz" \
    | tar xz -C /opt/proton --strip-components=1 \
 && rm -rf /opt/proton/files/share/wine/gecko /opt/proton/files/share/wine/mono /opt/proton/files/share/espeak-ng-data

RUN mkdir -p /opt/steam-bootstrap \
 && curl -fsSL https://repo.steampowered.com/steam/archive/stable/steam_latest.tar.gz \
    | tar xz -C /opt/steam-bootstrap --strip-components=1 steam-launcher/bootstraplinux_ubuntu12_32.tar.xz

COPY --from=layer /usr/local/lib/libdlr_capture.so /usr/lib/dlr/libdlr_capture.so
COPY capture-layer/dlr_capture.json /usr/share/vulkan/implicit_layer.d/dlr_capture.json

RUN useradd -m -u 1000 render && mkdir -p /jobs /output /cache /game && chown render /output /cache /game
USER render
ENV HOME=/home/render DISPLAY=:99 DLR_GAME_DIR=/game DLR_JOBS_DIR=/jobs DLR_OUTPUT_DIR=/output DLR_DEMOS_DIR=/cache/demos \
    MESA_VK_WSI_DEBUG=sw
VOLUME ["/home/render", "/cache"]

FROM runtime
COPY --from=build /usr/local/bin/deadlock-renderer /usr/local/bin/
# renders every job in /jobs (or `-` = stdin), then exits
ENTRYPOINT ["/usr/local/bin/deadlock-renderer"]
