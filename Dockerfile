# syntax=docker/dockerfile:1

FROM rust:1-bookworm AS builder

WORKDIR /usr/src/loci2d

COPY Cargo.toml Cargo.lock build.rs ./
COPY proto ./proto
COPY src ./src
COPY benches ./benches

RUN cargo build --release --locked --bin loci2d --bin client

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -m -u 1000 -s /bin/bash loci

COPY --from=builder /usr/src/loci2d/target/release/loci2d /usr/local/bin/loci2d
COPY --from=builder /usr/src/loci2d/target/release/client /usr/local/bin/loci2d-client
COPY examples/lua-template /app/examples/lua-template

RUN mkdir -p /replays && chown -R loci:loci /app /replays

WORKDIR /app
USER loci

ENV BIND_ADDR=0.0.0.0:8080
ENV LOCI_LOG=info

EXPOSE 8080/udp

ENTRYPOINT ["loci2d"]
CMD ["--script-path", "/app/examples/lua-template/main.lua", "--map", "lua_template"]
