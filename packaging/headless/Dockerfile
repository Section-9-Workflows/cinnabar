# Headless Poulygon Realm client for Kubernetes (x86_64, no display/GPU).
# Build through Depot, project 04pq4c9316:
#   depot build --project 04pq4c9316 --platform linux/amd64 \
#     --file packaging/headless/Dockerfile --target headless-image \
#     --build-arg SOURCE_REVISION=<git commit> --build-arg BUILD_TAG=<tag> .
# The engine (poulygon) C backend is compiled but never opened in headless mode;
# POULYGON_HEADLESS=1 keeps facet_open, evdev input and audio output unused.
FROM docker.io/library/golang:1.26.1-bookworm AS core
WORKDIR /source/core
COPY core/ ./
COPY Cargo.toml /source/Cargo.toml
ARG SOURCE_REVISION
RUN --mount=type=cache,id=cinnabar-headless-go-mod,target=/go/pkg/mod \
    --mount=type=cache,id=cinnabar-headless-go-build,target=/root/.cache/go-build \
    version=$(sed -n '/^version = /s/version = "\([^\"]*\)"/\1/p' /source/Cargo.toml) \
    && CGO_ENABLED=0 GOOS=linux GOARCH=amd64 go build -trimpath \
       -ldflags="-s -w -X main.version=$version -X main.commit=$SOURCE_REVISION" \
       -o /out/bedrock-core ./cmd/bedrock-core

FROM docker.io/library/rust:1.99.0-bookworm AS client
RUN apt-get update && apt-get install -y --no-install-recommends \
    libdrm-dev libasound2-dev pkg-config python3 git ca-certificates \
    && rm -rf /var/lib/apt/lists/*
ENV CARGO_BUILD_BUILD_DIR=/target/build CARGO_TARGET_DIR=/target CARGO_BUILD_JOBS=8 \
    RUSTFLAGS="-C link-arg=-flto=auto -C link-arg=-fuse-ld=bfd"
WORKDIR /source
COPY --from=engine / /engine/
COPY . .
RUN cat >> Cargo.toml <<'PATCH'
[patch."https://github.com/Section-9-Workflows/poulygon"]
poulygon = { path = "/engine" }
PATCH
ARG BUILD_TAG=dev
ENV POULYGON_BUILD_TAG=$BUILD_TAG
ARG SOURCE_REVISION
RUN --mount=type=cache,id=cinnabar-headless-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=cinnabar-headless-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=cinnabar-headless-target-clean,target=/target \
    cargo build --profile poulygon -p poulygon-launcher --bin poulygon-realms \
      -p asset-compiler --bin assetc \
    && mkdir -p /realms/bin /realms/share/cinnabar \
    && cp /target/poulygon/poulygon-realms /target/poulygon/assetc /realms/bin/
COPY --from=core /out/bedrock-core /realms/bin/bedrock-core
RUN bash -c 'source packaging/common/stage-payload.sh; stage_resources /realms/share/cinnabar /realms/bin/assetc' \
    && cp /etc/ssl/certs/ca-certificates.crt /realms/ \
    && cp LICENSE /realms/LICENSE-cinnabar \
    && cp THIRD_PARTY_NOTICES.md /realms/ \
    && cp -a assets/licenses /realms/licenses \
    && cp docs/poulygon-realms.md /realms/README.md \
    && printf '%s\n' "$SOURCE_REVISION" > /realms/source-revision.txt

FROM docker.io/library/debian:bookworm-slim AS headless-image
RUN apt-get update && apt-get install -y --no-install-recommends \
    libdrm2 libasound2 ca-certificates python3 \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --uid 1000 --create-home --home-dir /data/home poulygon
COPY --from=client /realms/ /opt/poulygon/
COPY packaging/headless/entrypoint.py /opt/poulygon/entrypoint.py
COPY packaging/headless/poulygon-realms /opt/poulygon/poulygon-realms
RUN chmod 755 /opt/poulygon/poulygon-realms /opt/poulygon/bin/poulygon-realms \
      /opt/poulygon/bin/bedrock-core /opt/poulygon/bin/assetc /opt/poulygon/entrypoint.py \
    && mkdir -p /data/state /mnt/realm-auth && chown -R poulygon:poulygon /data
ARG SOURCE_REVISION
ARG BUILD_TAG=dev
LABEL org.opencontainers.image.revision=$SOURCE_REVISION \
      org.opencontainers.image.version=$BUILD_TAG \
      org.opencontainers.image.title="poulygon-realms-headless"
ENV POULYGON_HEADLESS=1 POULYGON_SURVIVAL=1 \
    XDG_STATE_HOME=/data/state HOME=/data/home \
    POULYGON_CORE=/opt/poulygon/bin/bedrock-core \
    POULYGON_LAUNCHER=/opt/poulygon/bin/poulygon-realms
USER poulygon
VOLUME ["/data"]
EXPOSE 8080
ENTRYPOINT ["python3", "/opt/poulygon/entrypoint.py"]
