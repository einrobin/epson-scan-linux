# es60w-server: collects scans over Wi-Fi, web page to arrange them, upload to paperless-ngx.
FROM docker.io/library/rust:1-slim-trixie AS build
RUN apt-get update && apt-get install -y --no-install-recommends gcc libc6-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
# dependencies first, so that they stay cached when only the sources change
RUN mkdir -p src/bin/es60w-server && echo 'fn main() {}' | tee src/main.rs > src/bin/es60w-server/main.rs \
 && touch src/lib.rs && cargo build --release --locked --no-default-features --features server --bin es60w-server
COPY src src
COPY packaging/icons packaging/icons
RUN touch src/lib.rs src/bin/es60w-server/main.rs \
 && cargo build --release --locked --no-default-features --features server --bin es60w-server

FROM gcr.io/distroless/cc-debian13:nonroot
COPY --from=build /src/target/release/es60w-server /es60w-server
ENV DATA_DIR=/data
EXPOSE 8080
ENTRYPOINT ["/es60w-server"]
