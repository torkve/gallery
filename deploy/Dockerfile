# Gallery server container image.
#
# Build from the repository root (the context must be the whole workspace):
#   docker build -f deploy/Dockerfile -t gallery:local .
# deploy/Dockerfile.dockerignore keeps the Android/iOS toolchains, target/ and models/
# out of the build context (BuildKit reads <Dockerfile>.dockerignore next to the file).
#
# Status: built and run once on 2026-11-29 (Docker 29.1, overlay2, default seccomp
# profile; about 6 minutes, 617 MB image). What was checked: docs/INSTALL.md "Docker".
#
# Base images are pinned by the multi-arch index digest resolved from Docker Hub on
# 2026-11-29 (docker buildx imagetools inspect):
#   rust:1.100-slim-trixie  -> Rust 1.100.0 on Debian 13
#   debian:trixie-slim      -> Debian 13 (ffmpeg 7.1)
# Update both digests together when you bump them.

ARG RUST_IMAGE=docker.io/library/rust:1.100-slim-trixie@sha256:24516ae4487ab804e3db145c93f7240e58e225587ab9b7c62ea31a218727bf67
ARG RUNTIME_IMAGE=docker.io/library/debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0

# --- build ------------------------------------------------------------------------------
# The tag and digest are in the ARG above.
# hadolint ignore=DL3006
FROM ${RUST_IMAGE} AS build

# cmake + C++ compiler: libheif is compiled from its vendored source (gallery-media
# feature `heif`). libde265-dev / libdav1d-dev: when cmake finds them, libheif decodes
# HEIC (HEVC) and AVIF (AV1) natively; without them the server falls back to ffmpeg.
# libjpeg-dev: libheif's JPEG codec (HEIF files with JPEG-coded images).
# Package versions are not pinned: Debian replaces them with security updates, and the
# base image digest already fixes the release.
# hadolint ignore=DL3008
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
        cmake g++ make pkgconf \
        libde265-dev libdav1d-dev libjpeg62-turbo-dev \
 && rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY . .

# rust-toolchain.toml says channel "stable", which would make rustup download whatever
# is current; RUSTUP_TOOLCHAIN pins the toolchain that ships in the base image instead.
# --locked: build exactly the dependency versions of Cargo.lock.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    RUSTUP_TOOLCHAIN="${RUST_VERSION}" \
    cargo build --release --locked -p gallery-server --bin gallery \
 && install -D -m 0755 target/release/gallery /out/gallery

# --- runtime ----------------------------------------------------------------------------
# The tag and digest are in the ARG above.
# hadolint ignore=DL3006
FROM ${RUNTIME_IMAGE} AS runtime

# ffmpeg/ffprobe: video probing, posters, transcodes (libx264 + aac) and the HEIC/AVIF
# fallback. libde265-0/libdav1d7/libjpeg62-turbo: the libraries libheif was linked
# against in the build stage. curl: the HEALTHCHECK. tini: PID 1 that reaps orphaned
# ffmpeg processes of killed media workers. tzdata: IANA zones (library.default_timezone,
# import.shotwell_timezone) are read from /usr/share/zoneinfo.
# hadolint ignore=DL3008
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
        ffmpeg libde265-0 libdav1d7 libjpeg62-turbo libstdc++6 \
        ca-certificates curl tini tzdata \
 && rm -rf /var/lib/apt/lists/*

# Fixed uid/gid so bind-mounted library and secret files can be chowned on the host.
RUN groupadd --system --gid 10001 gallery \
 && useradd --system --uid 10001 --gid gallery --home-dir /var/lib/gallery \
        --shell /usr/sbin/nologin gallery \
 && install -d -o gallery -g gallery -m 0750 \
        /var/lib/gallery /var/lib/gallery/models /var/cache/gallery /srv/photos \
 && install -d -m 0755 /etc/gallery

COPY --from=build /out/gallery /usr/local/bin/gallery

# TMPDIR on the cache volume (its mount point always exists): the Shotwell dry run copies
# gallery.db into the temp directory, which would not fit the small /tmp tmpfs of
# compose.yaml.
ENV GALLERY_CONFIG=/etc/gallery/gallery.toml \
    GALLERY_LOG=info \
    NO_COLOR=1 \
    TMPDIR=/var/cache/gallery

# data_dir (gallery.db, backups, companions), the face models (faces.models_dir default
# <data_dir>/models; its own volume so models are fetched once and stay out of backups),
# cache_dir (disposable) and the library root. The configuration is mounted read-only at
# /etc/gallery/gallery.toml.
VOLUME ["/var/lib/gallery", "/var/lib/gallery/models", "/var/cache/gallery", "/srv/photos"]

USER gallery:gallery
WORKDIR /var/lib/gallery

# Proxy mode on loopback (the default of deploy/gallery.example.toml). The port is not
# published: the reverse proxy shares this container's network namespace
# (deploy/compose.yaml). Adjust the HEALTHCHECK if you change `listen`.
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --start-period=60s --retries=3 \
    CMD ["curl", "-fsS", "-o", "/dev/null", "http://127.0.0.1:8080/api/v1/health"]

STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/gallery"]
CMD ["serve"]
