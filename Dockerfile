# syntax=docker/dockerfile:1.7

# Built natively per arch (see .github/workflows); no cross-compile target.
FROM rust:1-alpine AS builder
RUN apk add --no-cache musl-dev pkgconfig make
# jemalloc's defaults keep hundreds of MB. With these, 16 parallel 7.9 MB pages
# still fit in 256 MB; background_thread:true would add ~50 MB to that peak.
ENV JEMALLOC_SYS_WITH_MALLOC_CONF=narenas:1,thp:never,dirty_decay_ms:20
WORKDIR /build

# Cache deps separately from src changes.
COPY Cargo.toml Cargo.lock* ./
RUN mkdir src && echo 'fn main(){}' > src/main.rs \
 && cargo build --release --locked \
 && rm -rf src target/release/deps/facebed* target/release/facebed*

COPY src ./src
COPY assets ./assets
RUN touch src/main.rs && cargo build --release --locked

FROM scratch
WORKDIR /facebed
COPY --from=builder /build/target/release/facebed /facebed/facebed
# Non-root: uid/gid 65532 ("nobody" on most distros).
USER 65532:65532
EXPOSE 9812
ENTRYPOINT ["/facebed/facebed"]
CMD ["-c", "/facebed/config.yaml"]
