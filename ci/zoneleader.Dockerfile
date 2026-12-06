# zoneleader's image (crates/zoneleader), built from the workspace:
#   docker build -f ci/zoneleader.Dockerfile -t registry.mesh.bmath.nyc/zoneleader:TAG .
# Drone builds it on every release tag (.drone.yaml, pipeline zoneleader).
FROM rust:1-trixie AS builder
# How many compiler jobs (the build hosts are small).
ARG CARGO_BUILD_JOBS=2
ENV CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS}
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p zoneleader

# Same Debian release as the builder (glibc). It runs as nobody, so it
# answers on a high port (ZONELEADER_LISTEN); a Service maps 53 to it.
FROM debian:trixie-slim
COPY --from=builder /src/target/release/zoneleader /usr/local/bin/zoneleader
USER 65534:65534
ENV ZONELEADER_LISTEN=0.0.0.0:10053
EXPOSE 10053/udp 10053/tcp
ENTRYPOINT ["/usr/local/bin/zoneleader"]
