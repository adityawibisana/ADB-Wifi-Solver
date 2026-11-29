# Published as adityawibisana/adbqr-relay on Docker Hub. To build it, from the repo root (it needs ../proto):
#   docker build -f relay/Dockerfile -t adbqr-relay .
#   docker run -p 8080:8080 -p 8080:8080/udp -e ADBQR_RELAY_KEYS=ak_... adbqr-relay

FROM rust:1-slim-bookworm AS build
WORKDIR /src
COPY proto proto
COPY relay relay
RUN cargo build --release --locked --manifest-path relay/Cargo.toml

FROM debian:bookworm-slim
COPY --from=build /src/relay/target/release/adbqr-relay /usr/local/bin/adbqr-relay
USER nobody
EXPOSE 8080 8080/udp
HEALTHCHECK CMD ["bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/8080"]
# Reads /etc/adbqr-relay/relay.toml if it's mounted, else only the ADBQR_RELAY_* environment variables.
WORKDIR /etc/adbqr-relay
ENTRYPOINT ["adbqr-relay"]
