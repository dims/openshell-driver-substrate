# The front of the supervisor pool, as an image of one file. The build is in
# the image and the binary is static. FEATURES names the cargo features of
# the build: nothing for the product image, test-control for the image of a
# test. Its trust comes from files of the pod, so the image needs no CA
# bundle. Context: front/ of the repository.
FROM docker.io/library/rust:1.100.1-alpine3.24@sha256:18f976945a72e7862f00f6aa3b3c96e4abb0db4316dbb098498b0eb1b936c915 AS build
ARG FEATURES=""
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
RUN cargo build --locked --release --features "$FEATURES"
FROM scratch
COPY --from=build /src/target/release/openshell-front /usr/local/bin/openshell-front
USER 65534:65534
ENTRYPOINT ["/usr/local/bin/openshell-front"]
