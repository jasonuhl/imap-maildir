FROM docker.io/library/rust:1.100.1-slim-trixie AS rust
RUN useradd --uid 1000 --create-home user && install -d -o user -g user /cargo /src
USER user
WORKDIR /src

FROM rust AS check
RUN rustup component add clippy rustfmt
ENV CARGO_HOME=/cargo

FROM check AS dev
RUN CARGO_HOME=/usr/local/cargo cargo install --locked cargo-audit@0.23.0

FROM rust AS build
ENV CARGO_HOME=/cargo
COPY Cargo.toml Cargo.lock ./
COPY src src
# The cache mount speeds up rebuilds. It isn't part of the image, so copy the program out.
# It must be private to work in gVisor.
RUN --mount=type=cache,private,target=/cargo,uid=1000,gid=1000,sharing=locked \
    cargo build --release --locked --target-dir /cargo/target \
    && cp /cargo/target/release/imap-maildir /home/user/

FROM docker.io/library/debian:trixie-slim
RUN useradd --uid 1000 --create-home user
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates tini \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build --chown=root:root /home/user/imap-maildir /usr/local/bin/
USER user
ENTRYPOINT ["tini", "--", "imap-maildir"]
