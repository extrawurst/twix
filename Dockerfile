# cargo-chef splits the dependency build into its own layer, so CI's layer cache
# (type=gha) only recompiles deps when Cargo.toml/Cargo.lock change.
FROM rust:1-slim-bookworm AS chef
RUN cargo install cargo-chef --version ^0.1 --locked
WORKDIR /src

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS build
COPY --from=planner /src/recipe.json recipe.json
RUN cargo chef cook --release --recipe-path recipe.json
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY templates ./templates
COPY static ./static
COPY migrations ./migrations
COPY responses ./responses
RUN cargo build --release --locked && cp target/release/twix /twix

FROM debian:bookworm-slim
# ca-certificates: reqwest verifies GitHub's TLS against the system store. git: PR history scan.
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates git \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -u 1654 -m app
COPY --from=build /twix /usr/local/bin/twix
USER app
ENV PORT=8080
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/twix"]
