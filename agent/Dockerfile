# The agent as an image of one file. The driver mounts it into both containers
# of each actor (`images.agent`), so the binary is static: it runs in any
# image. Context: the root of the repository.
FROM docker.io/library/rust:1.100.1-alpine3.24@sha256:18f976945a72e7862f00f6aa3b3c96e4abb0db4316dbb098498b0eb1b936c915 AS build
WORKDIR /src
COPY wire wire
COPY agent agent
RUN cargo build --locked --release --manifest-path agent/Cargo.toml
FROM scratch
COPY --from=build /src/agent/target/release/openshell-substrate-agent /agent
