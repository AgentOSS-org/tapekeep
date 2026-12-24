FROM rust:1.85-bookworm AS builder
WORKDIR /src
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates ./crates
COPY install ./install
COPY AGENT_GUIDE.md ./AGENT_GUIDE.md
RUN cargo build --release --locked -p tapekeep-server --bin tapekeepd -p tapekeep-cli --bin tapekeep
# why: distroless has no shell, and the nonroot user cannot create its own data directory at runtime
RUN mkdir -p /out/tapekeep

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=builder /src/target/release/tapekeepd /usr/local/bin/tapekeepd
COPY --from=builder /src/target/release/tapekeep /usr/local/bin/tapekeep
COPY --from=builder --chown=65532:65532 /out/tapekeep /var/lib/tapekeep
USER 65532:65532
EXPOSE 7620
ENTRYPOINT ["/usr/local/bin/tapekeepd"]
CMD ["--db", "/var/lib/tapekeep/archive.db", "serve", "--listen", "0.0.0.0:7620"]
