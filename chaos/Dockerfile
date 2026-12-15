# Build from the repository root:
#   docker build -f chaos/Dockerfile -t firewood-chaos:dev .
FROM rust:1-slim-trixie AS build
WORKDIR /src
COPY . .
# Symbol names stay for panic backtraces; full debuginfo would double the image.
ENV CARGO_PROFILE_RELEASE_DEBUG=false
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release -p firewood-chaos \
    && cp target/release/chaos-workload /usr/local/bin/

FROM debian:trixie-slim
ENV RUST_BACKTRACE=1
COPY --from=build /usr/local/bin/chaos-workload /usr/local/bin/
COPY chaos/entrypoint.sh /usr/local/bin/entrypoint.sh
ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
