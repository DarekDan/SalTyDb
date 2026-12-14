# The SalTyDB server as a Linux image.
#
#   docker build -t saltydb .
#   docker run -p 8080:8080 -e SALTYDB_ADMIN_PASSWORD=... -v saltydb-data:/var/lib/saltydb saltydb
#
# The build is profile-guided (see PGO below; --build-arg PGO=0 for a plain
# build, a third of the time).
#
# Without a configuration of its own the container serves one database,
# `SalTyDB`, on port 8080, with users and passwords: the administrator
# `Admin` signs in first with the password SALTYDB_ADMIN_PASSWORD gives (or
# the file SALTYDB_ADMIN_PASSWORD_FILE names, a secret); without either the
# server does not start. Mount a configuration at /etc/saltydb/saltydb.json
# for anything else (docs/configuration.md).
# tools/docker/compose.yaml runs a cluster of three (docs/testing.md).
#
# The base images are named by version and pinned by digest, so that two
# builds of one commit use the same compiler and system to the byte (move
# both together, the version and its digest).
FROM rust:1.99-bookworm@sha256:e6f2cff35d0f309acf8433b4f05878ed77092602c5065cc81801177da0bb3a9c AS build
WORKDIR /src
COPY . .
# A profile-guided build, every time (the release pipeline, the cluster
# tests' image, an image built by hand): the training program
# (crates/saltydb-train) is built instrumented and run, and the programs
# are then built with what it recorded, so the profile is always of the
# sources being built. 16% faster on its workloads than a plain build, for
# three builds instead of one. PGO=0: a plain build.
ARG PGO=1
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    if [ "$PGO" = "1" ]; then \
        rustup component add llvm-tools \
        && rm -rf /tmp/pgo && mkdir -p /tmp/pgo \
        && RUSTFLAGS="-Cprofile-generate=/tmp/pgo" cargo build --release --locked -p saltydb-train --target-dir /src/target/pgo-gen \
        && /src/target/pgo-gen/release/saltydb-train \
        && "$(find "$(rustc --print sysroot)" -name llvm-profdata | head -1)" merge -o /tmp/pgo/merged.profdata /tmp/pgo \
        && RUSTFLAGS="-Cprofile-use=/tmp/pgo/merged.profdata" cargo build --release --locked -p saltydb-server --target-dir /src/target/pgo-use \
        && cp target/pgo-use/release/saltydb /usr/local/bin/; \
    else \
        cargo build --release --locked -p saltydb-server \
        && cp target/release/saltydb /usr/local/bin/; \
    fi \
    # The license texts and copyright notices of the open-source components
    # linked into the programs, for the image (tools/notices.mjs reads them
    # from the sources the build just used; it needs Node). Its metadata
    # names the tests' dependencies too, which the build did not fetch.
    && cargo fetch --locked --target x86_64-unknown-linux-gnu \
    && apt-get update && apt-get install -y --no-install-recommends nodejs && rm -rf /var/lib/apt/lists/* \
    && node tools/notices.mjs --triple x86_64-unknown-linux-gnu --out /usr/local/share/THIRD-PARTY-NOTICES.txt

# The programs alone, for the release pipeline to take out of the build
# (tools/release.ps1: docker build --target binaries --output <folder>).
FROM scratch AS binaries
COPY --from=build /usr/local/bin/saltydb /

FROM debian:12-slim@sha256:734a72b3d6142a71993b4bc580ca01d8ca687f77a2c422d96a961d3376b179bc AS runtime
# (The system's certificates: the server trusts them for the connections it makes.)
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/* \
    # The server runs as a user of its own, which owns its data and nothing else.
    && useradd --system --uid 10001 --home-dir /var/lib/saltydb --shell /usr/sbin/nologin saltydb \
    && mkdir -p /var/lib/saltydb && chown saltydb:saltydb /var/lib/saltydb \
    # No program of the image runs as its owner or its group, whoever starts
    # it (the system's `su`, `mount`, `passwd` and their like): the server's
    # user, and what its processes start, have that user's rights and no way
    # to others.
    && find / -xdev -perm /6000 -type f -exec chmod a-s {} +
COPY --from=build /usr/local/bin/saltydb /usr/local/bin/
COPY LICENSE.txt COMMERCIAL-LICENSE.md /usr/share/doc/saltydb/
COPY --from=build /usr/local/share/THIRD-PARTY-NOTICES.txt /usr/share/doc/saltydb/THIRD-PARTY-NOTICES.txt
# (What the image holds beside the programs: the Debian system under them.)
COPY tools/docker/IMAGE-NOTICES.txt /usr/share/doc/saltydb/IMAGE-NOTICES.txt
COPY tools/docker/single.json /etc/saltydb/saltydb.json
VOLUME /var/lib/saltydb
EXPOSE 8080 7101
# `docker stop` sends the termination signal: the server stops in order.
STOPSIGNAL SIGTERM
ENTRYPOINT ["saltydb", "--config", "/etc/saltydb/saltydb.json"]

# The image the cluster tests run (tools/docker/compose.yaml builds this
# stage): the server's image with `tc` for delay and loss between nodes,
# as root, which changing a node's network needs.
FROM runtime AS nettest
USER root
RUN apt-get update && apt-get install -y --no-install-recommends iproute2 && rm -rf /var/lib/apt/lists/*

# The server's image (the last stage: what `docker build .` gives).
FROM runtime
USER saltydb
