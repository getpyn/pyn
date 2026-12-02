# PYN in bare-metal mode inside a container: it supervises the app processes of this image
# (e.g. gunicorn + celery) with zero-downtime restarts. Build from the repository root:
#   docker build -f packaging/docker/Dockerfile -t pyn .
#
# Notes
# - tini is PID 1 (reaps zombies, forwards signals); PYN runs as an unprivileged user.
# - Give PYN time to drain on `docker stop`: stop_grace_period >= shutdown_timeout (default 90s) + 10s.
# - Publish the public ports of your projects (-p 3000:3000). Set `proxy_bind_host: 0.0.0.0` (default).
# - Inside Docker, prefer Compose/Kubernetes to manage *containers*; PYN's Docker runtime needs the
#   Docker socket, which is root-equivalent.

# Base images are pinned by digest (tag kept for readability) and dependencies by Cargo.lock (--locked), so a
# rebuild produces the same binary. Bump both deliberately.
FROM rust:1.99.1-slim-bookworm@sha256:f2c004e3d2d8b547e8cf7ffbc29205385f4e71d23e53e4e383065db5e9f822cd AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p pyn

FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e
RUN apt-get update \
    && apt-get install -y --no-install-recommends tini ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --create-home --home-dir /var/lib/pyn --shell /usr/sbin/nologin pyn
COPY --from=build /src/target/release/pyn /usr/local/bin/pyn

# Config, data and logs all live under PYN_ROOT (mount a volume to keep them).
ENV PYN_ROOT=/var/lib/pyn
VOLUME ["/var/lib/pyn"]
USER pyn
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/pyn", "daemon"]
