FROM golang:1.26.1-bookworm AS core
RUN apt-get update && apt-get install -y --no-install-recommends patch && rm -rf /var/lib/apt/lists/*
COPY tools/poulygon/windows/go-win7.patch /tmp/go-win7.patch
RUN cd /usr/local/go && patch -p1 < /tmp/go-win7.patch
ENV GOTOOLCHAIN=local
WORKDIR /source/core
COPY core/ ./
ARG SOURCE_REVISION
RUN --mount=type=cache,id=cinnabar-poulygon-go-mod,target=/go/pkg/mod \
    --mount=type=cache,id=cinnabar-win7-go-build,target=/root/.cache/go-build \
    CGO_ENABLED=0 GOOS=windows GOARCH=amd64 go build -trimpath \
    -ldflags="-s -w -X main.commit=$SOURCE_REVISION" -o /out/bedrock-core.exe ./cmd/bedrock-core
FROM scratch AS core-artifact
COPY --from=core /out/ /

FROM rust:1.99.0-bookworm AS client
RUN apt-get update && apt-get install -y --no-install-recommends gcc-mingw-w64-x86-64 binutils-mingw-w64-x86-64 cmake clang python3 curl patch && rm -rf /var/lib/apt/lists/*
RUN rustup component add rust-src
ENV RUSTC_BOOTSTRAP=1 CARGO_BUILD_JOBS=8 CARGO_TARGET_DIR=/target CARGO_BUILD_BUILD_DIR=/target/build CARGO_TARGET_X86_64_WIN7_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc CC_x86_64_win7_windows_gnu=x86_64-w64-mingw32-gcc AR_x86_64_win7_windows_gnu=x86_64-w64-mingw32-ar
RUN curl -fsSL https://static.crates.io/crates/crash-handler/crash-handler-0.8.1.crate -o /tmp/crash-handler.crate \
    && echo 'b9897480a6a7009a9ca940c1813daf2755d8a3e6857e5ac4fd0ae526ff5682d1  /tmp/crash-handler.crate' | sha256sum -c - \
    && mkdir /compat && tar -xzf /tmp/crash-handler.crate -C /compat && rm /tmp/crash-handler.crate
COPY tools/poulygon/windows/crash-handler-gnu.patch /tmp/crash-handler-gnu.patch
RUN cd /compat/crash-handler-0.8.1 && patch -p1 < /tmp/crash-handler-gnu.patch
COPY --from=engine / /engine/
WORKDIR /source
COPY . .
# The engine context is kept separate from the Linux release pin during bring-up.
RUN cat >> Cargo.toml <<'PATCH'
[patch."https://github.com/Section-9-Workflows/poulygon"]
poulygon = { path = "/engine" }
PATCH
RUN sed -i '/^\[patch.crates-io\]$/a crash-handler = { path = "/compat/crash-handler-0.8.1" }' Cargo.toml
RUN --mount=type=cache,id=poulygon-win7-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=cinnabar-poulygon-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=cinnabar-win7-target,target=/target \
    cargo build -Z build-std=std,panic_abort --profile poulygon --target x86_64-win7-windows-gnu -p poulygon-launcher --bin poulygon-realms -p asset-compiler --bin assetc \
    && mkdir /out && cp /target/x86_64-win7-windows-gnu/poulygon/poulygon-realms.exe /out/ \
    && bash -c 'source packaging/common/stage-payload.sh; stage_resources /out/resources /target/x86_64-win7-windows-gnu/poulygon/assetc.exe'  \
    && x86_64-w64-mingw32-objdump -p /out/poulygon-realms.exe > /out/imports.txt \
    && cp Cargo.lock /out/build-Cargo.lock \
    && cp tools/poulygon/windows/README.md /out/README.md \
    && cp tools/poulygon/windows/LICENSE-go-win7 /out/resources/licenses/ \
    && cp /compat/crash-handler-0.8.1/LICENSE* /out/resources/licenses/ \
    && cd /out && sha256sum poulygon-realms.exe > SHA256SUMS
FROM scratch AS client-artifact
COPY --from=client /out/ /
COPY --from=core /out/ /
