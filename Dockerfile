# Two images:
#   docker build -t twin .                        Twin itself
#   docker build -t twin-demo --target demo .     the offline demo
#
#   docker run --rm -p 127.0.0.1:8000:8000 twin   fork mainnet, RPC on port 8000
#   docker run --rm --network none twin-demo      run the demo without a network

FROM rust:1.93-slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates
RUN cargo build --release --locked && strip target/release/twin

FROM debian:bookworm-slim AS base
COPY --from=build /src/target/release/twin /usr/local/bin/twin
RUN useradd --create-home twin

FROM base AS demo
ARG TARGETARCH
ARG STELLAR_CLI=30.0.1
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl libdbus-1-3 libudev1 python3 \
 && rm -rf /var/lib/apt/lists/*
RUN case "$TARGETARCH" in \
      amd64) arch=x86_64 sum=48c70074020e09af0a3ebbd2bf62d53c9aec47935e49a112d3cd90fb4e37658f ;; \
      arm64) arch=aarch64 sum=145785bb4bfd9711a7af1b4cf13a38ae31034421401a5fed061be35baf01373a ;; \
      *) echo "no Stellar CLI for $TARGETARCH" >&2; exit 1 ;; \
    esac \
 && curl -fsSL -o /tmp/cli.tar.gz "https://github.com/stellar/stellar-cli/releases/download/v$STELLAR_CLI/stellar-cli-$STELLAR_CLI-$arch-unknown-linux-gnu.tar.gz" \
 && echo "$sum  /tmp/cli.tar.gz" | sha256sum -c - \
 && tar -xzf /tmp/cli.tar.gz -C /usr/local/bin stellar \
 && rm /tmp/cli.tar.gz
USER twin
WORKDIR /demo
COPY scripts scripts
COPY demo demo
ENV TWIN_BIN=/usr/local/bin/twin TWIN_CACHE=demo/mainnet.json.gz TWIN_OFFLINE=1
CMD ["./scripts/price-drop.sh"]

# The default image.
FROM base
USER twin
EXPOSE 8000
# Inside a container, localhost is the container's own, so listen on all its
# addresses. Publish the port on 127.0.0.1, as above: anyone who reaches a
# Twin can change its state.
ENTRYPOINT ["twin"]
CMD ["fork", "mainnet", "--host", "0.0.0.0"]
