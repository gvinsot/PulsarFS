FROM rust:1-trixie AS build
WORKDIR /work
COPY Cargo.toml Cargo.lock ./
COPY src/ src/
RUN cargo build --locked --release

FROM build AS test
# The failover harness invokes the external kill command from procps, and the
# deployment tests create keys with ssh-keygen.
RUN apt-get update && apt-get install -y --no-install-recommends openssh-client procps python3
COPY tests/ tests/
# Compile the debug suite before the isolated run, including HA failpoints.
RUN cargo test --locked --no-run
COPY README.md AGENTS.md ./
COPY docs/ docs/
COPY examples/ examples/
COPY deploy/ deploy/
COPY .agents/skills/ .agents/skills/
COPY scripts/ scripts/
COPY devops/Dockerfile devops/docker-compose.swarm.yml devops/
CMD ["sh", "-ec", "python3 scripts/check-docs.py && sh scripts/smoke.sh target/release/pulsarfs && cargo test --locked --offline"]

FROM debian:trixie-slim AS runtime
COPY --from=build /work/target/release/pulsarfs /usr/local/bin/pulsarfs
USER 65532:65532
RUN ["pulsarfs", "--help"]
ENTRYPOINT ["/usr/local/bin/pulsarfs"]
CMD ["--help"]
