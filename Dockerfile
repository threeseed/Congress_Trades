# Build the pipeline binary, then ship it in a slim runtime image.
# TLS roots are compiled in (webpki-roots), so the runtime needs no CA package.
FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY schema ./schema
RUN cargo build --release --locked

FROM debian:bookworm-slim
COPY --from=build /src/target/release/congress_trades /usr/local/bin/congress_trades
ENTRYPOINT ["/usr/local/bin/congress_trades"]
CMD ["all"]
