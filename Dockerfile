# ---- build stage: compile with the full Rust toolchain ----
FROM rust:1-slim-bookworm AS build
WORKDIR /src
# Copy manifests first and pre-fetch dependencies, so code changes don't
# re-download every crate.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs && echo '' > src/lib.rs \
    && cargo fetch --locked && rm -rf src
COPY src ./src
RUN cargo build --release --locked

# ---- runtime stage: just the two binaries on a small base image ----
FROM debian:bookworm-slim
COPY --from=build /src/target/release/remail-server /src/target/release/remail-bench /usr/local/bin/
COPY config /etc/remail
EXPOSE 2525 1143
ENTRYPOINT ["remail-server"]
CMD ["--config", "/etc/remail/remail.toml"]
