ARG TOOLCHAIN_STAGE=toolchain
FROM docker.io/library/golang:1.26.1-bookworm AS core
WORKDIR /source/core
COPY core/ ./
COPY Cargo.toml /source/Cargo.toml
ARG SOURCE_REVISION
RUN --mount=type=cache,id=cinnabar-poulygon-go-mod,target=/go/pkg/mod \
    --mount=type=cache,id=cinnabar-poulygon-go-build,target=/root/.cache/go-build \
    version=$(sed -n '/^version = /s/version = "\([^"]*\)"/\1/p' /source/Cargo.toml) \
    && CGO_ENABLED=0 GOOS=linux GOARCH=386 GO386=sse2 go build -trimpath \
       -ldflags="-s -w -X main.version=$version -X main.commit=$SOURCE_REVISION" -o /bedrock-core ./cmd/bedrock-core

FROM docker.io/library/rust:1.99.0-bookworm AS toolchain
RUN dpkg --add-architecture i386 && apt-get update && apt-get install -y --no-install-recommends \
    gcc-multilib libdrm-dev:i386 pkg-config python3 git openssh-client ca-certificates \
    && rm -rf /var/lib/apt/lists/*
RUN rustup target add i686-unknown-linux-gnu
ENV CARGO_NET_GIT_FETCH_WITH_CLI=true \
    GIT_CONFIG_COUNT=1 \
    GIT_CONFIG_KEY_0=url.ssh://git@github.com/Section-9-Workflows/poulygon.insteadOf \
    GIT_CONFIG_VALUE_0=https://github.com/Section-9-Workflows/poulygon \
    GIT_SSH_COMMAND="ssh -o StrictHostKeyChecking=yes -o UserKnownHostsFile=/run/secrets/github_known_hosts" \
    PKG_CONFIG_LIBDIR=/usr/lib/i386-linux-gnu/pkgconfig:/usr/share/pkgconfig \
    CARGO_BUILD_BUILD_DIR=/target/build \
    CARGO_TARGET_DIR=/target \
    CARGO_BUILD_JOBS=8 \
    RUSTFLAGS="-C target-cpu=bonnell -C link-arg=-flto=auto -C link-arg=-fuse-ld=bfd -D warnings"
# A private Depot context can carry an unpushed engine revision for live acceptance.
FROM toolchain AS toolchain-local
COPY --from=engine-source /poulygon.bundle /tmp/poulygon.bundle
RUN git clone --bare /tmp/poulygon.bundle /opt/poulygon.git && rm /tmp/poulygon.bundle
ENV GIT_CONFIG_KEY_0=url.file:///opt/poulygon.git.insteadOf
FROM ${TOOLCHAIN_STAGE} AS build
WORKDIR /source
COPY . .
RUN mkdir /artifacts
COPY --from=core /bedrock-core /artifacts/bedrock-core
RUN --mount=type=ssh,id=poulygon,required=true \
    --mount=type=secret,id=github_known_hosts,required=true \
    --mount=type=cache,id=cinnabar-poulygon-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=cinnabar-poulygon-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=cinnabar-poulygon-target,target=/target \
    cargo build --locked --profile poulygon --target i686-unknown-linux-gnu -p poulygon-render -p poulygon-launcher -p asset-compiler --bin assetc --bin poulygon-realms --lib --features poulygon-render/native \
    && cargo tree --locked -p poulygon-render --target i686-unknown-linux-gnu --edges normal --prefix none > /artifacts/dependencies.txt \
    && cargo tree --locked -p poulygon-launcher --target i686-unknown-linux-gnu --edges normal --prefix none > /artifacts/launcher-dependencies.txt \
    && cp /target/i686-unknown-linux-gnu/poulygon/poulygon-realms /artifacts/ \
    && cp /target/i686-unknown-linux-gnu/poulygon/assetc /artifacts/ \
    && cp /target/i686-unknown-linux-gnu/poulygon/libpoulygon_render.rlib /artifacts/
RUN --mount=type=ssh,id=poulygon,required=true \
    --mount=type=secret,id=github_known_hosts,required=true \
    --mount=type=cache,id=cinnabar-poulygon-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=cinnabar-poulygon-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=cinnabar-poulygon-target,target=/target \
    cargo build --locked --profile poulygon --target i686-unknown-linux-gnu -p client-runtime --no-default-features \
    && cargo tree --locked -p client-runtime --no-default-features --target i686-unknown-linux-gnu --edges normal --prefix none > /artifacts/world-runtime-dependencies.txt \
    && cp /target/i686-unknown-linux-gnu/poulygon/libclient_runtime.rlib /artifacts/
RUN --mount=type=ssh,id=poulygon,required=true \
    --mount=type=secret,id=github_known_hosts,required=true \
    --mount=type=cache,id=cinnabar-poulygon-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=cinnabar-poulygon-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=cinnabar-poulygon-target,target=/target \
    cargo build --locked --profile poulygon --target i686-unknown-linux-gnu -p client-runtime --no-default-features --features ui \
    && cargo tree --locked -p client-runtime --no-default-features --features ui --target i686-unknown-linux-gnu --edges normal --prefix none > /artifacts/ui-runtime-dependencies.txt \
    && cp /target/i686-unknown-linux-gnu/poulygon/libclient_runtime.rlib /artifacts/libclient_runtime_ui.rlib
RUN --mount=type=ssh,id=poulygon,required=true \
    --mount=type=secret,id=github_known_hosts,required=true \
    revision=$(python3 -c 'import tomllib; print(tomllib.load(open("Cargo.toml", "rb"))["workspace"]["dependencies"]["poulygon"]["rev"])') \
    && git init /engine && git -C /engine remote add origin https://github.com/Section-9-Workflows/poulygon \
    && git -C /engine fetch --depth 1 origin "$revision" && git -C /engine checkout --detach FETCH_HEAD \
    && git -C /engine rev-parse HEAD > /artifacts/poulygon-revision.txt
WORKDIR /engine
RUN --mount=type=cache,id=poulygon-native-cargo-target,target=/target \
    cargo build --release --target i686-unknown-linux-gnu --features native \
    && readelf -h -d /target/i686-unknown-linux-gnu/release/poulygon > /artifacts/engine-elf.txt \
    && mkdir -p dist/bin && cp /target/i686-unknown-linux-gnu/release/poulygon dist/bin/facet \
    && python3 tools/package.py \
    && tar -czf /artifacts/poulygon-engine-i686.tar.gz -C dist .
RUN mkdir -p /realms/bin \
    && cp /artifacts/poulygon-realms /artifacts/bedrock-core /realms/bin/ \
    && cp -a dist/lib dist/licenses /realms/ \
    && cp /source/tools/poulygon/poulygon-realms /realms/ \
    && chmod 755 /realms/poulygon-realms \
    && cp /etc/ssl/certs/ca-certificates.crt /realms/ \
    && cp /source/LICENSE /realms/LICENSE-cinnabar \
    && cp /source/THIRD_PARTY_NOTICES.md /realms/ \
    && cp -a /source/assets/licenses /realms/licenses/cinnabar \
    && cp /source/docs/poulygon-realms.md /realms/README.md \
    && bash -c 'source /source/packaging/common/stage-payload.sh; stage_prep_kit /realms/share/cinnabar/prep-kit /artifacts/assetc' \
    && mv /realms/share/cinnabar/prep-kit/bin/assetc /realms/bin/assetc \
    && install -m 755 /source/tools/poulygon/assetc /realms/share/cinnabar/prep-kit/bin/assetc \
    && readelf -h -d /realms/bin/assetc > /artifacts/assetc-elf.txt \
    && readelf -h -d /realms/bin/poulygon-realms > /artifacts/launcher-elf.txt \
    && readelf -h /realms/bin/bedrock-core > /artifacts/core-elf.txt \
    && tar -czf /artifacts/poulygon-realms-i686.tar.gz -C /realms .
ARG SOURCE_REVISION
RUN printf '%s\n' "$SOURCE_REVISION" > /artifacts/source-revision.txt \
    && rustc -vV > /artifacts/compiler.txt \
    && cd /artifacts && sha256sum * > SHA256SUMS
# Check shared API changes against the real desktop application without shipping it.
FROM ${TOOLCHAIN_STAGE} AS desktop-check
RUN apt-get update && apt-get install -y --no-install-recommends \
    libudev-dev libasound2-dev libwayland-dev libxkbcommon-dev libclang-dev cmake \
    && rm -rf /var/lib/apt/lists/*
ENV PKG_CONFIG_LIBDIR=/usr/lib/x86_64-linux-gnu/pkgconfig:/usr/share/pkgconfig \
    CARGO_BUILD_BUILD_DIR=/desktop-target/build \
    CARGO_TARGET_DIR=/desktop-target \
    RUSTFLAGS="-D warnings"
WORKDIR /source
COPY . .
ARG SOURCE_REVISION
RUN --mount=type=ssh,id=poulygon,required=true \
    --mount=type=secret,id=github_known_hosts,required=true \
    --mount=type=cache,id=cinnabar-poulygon-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=cinnabar-poulygon-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=cinnabar-poulygon-desktop-check,target=/desktop-target \
    cargo check --locked --lib -p cinnabar --no-default-features \
    && mkdir /check && printf '%s\n' "$SOURCE_REVISION" > /check/source-revision.txt

FROM scratch AS desktop-check-result
COPY --from=desktop-check /check/ /

FROM scratch AS artifacts
COPY --from=build /artifacts/ /
