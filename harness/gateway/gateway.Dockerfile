# The gateway with the driver linked in, as a container, from the binary cargo
# built on this host (same glibc as the build host). Context: a directory
# holding that binary.
FROM ubuntu:24.04@sha256:168a88cc61bdd95c8f871e3903d4e0a525e340c2b28a70dadd6d1503ecc7c391
RUN apt-get update -q && apt-get install -y -q --no-install-recommends ca-certificates >/dev/null && rm -rf /var/lib/apt/lists/*
COPY openshell-gateway-substrate /usr/local/bin/openshell-gateway-substrate
USER 1000:1000
ENTRYPOINT ["/usr/local/bin/openshell-gateway-substrate"]
