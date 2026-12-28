# Fiscenvo-ASP: one image with every service binary; the command chooses the service (docs/DEPLOYMENT.md,
# "The services"):
#   fiscenvo-asp serve | migrate | ...   (default: everything in one process; operator commands)
#   asp-api | asp-ap | asp-smp | asp-worker   (the scaled services)
# Build: docker build -t fiscenvo-asp .   (JOBS limits parallel compile jobs on a shared machine)
# Base images: Docker Hub's official images through their public ECR mirror (no Docker Hub pull limits). The
# build and runtime stages share one Debian release (13), so the binaries need no newer glibc than the runtime has.
# Pinned by digest (the tag says which line): a re-pushed tag changes nothing until Dependabot proposes it.
FROM public.ecr.aws/docker/library/rust:1-slim-trixie@sha256:bdf548b9314415469f081d13981d641e7720fb716ca288af2006993cdf8fd819 AS build
RUN apt-get update && apt-get install -y --no-install-recommends cmake clang pkg-config && rm -rf /var/lib/apt/lists/*
# Each program carries the list of its crates (4 KB), for vulnerability scanners and scripts/sbom.sh.
RUN cargo install --locked cargo-auditable@0.7.8
WORKDIR /src
COPY Cargo.toml Cargo.lock rustfmt.toml ./
COPY crates crates
COPY third_party third_party
ARG JOBS=3
RUN cargo auditable build --release --locked -j "$JOBS" -p fiscenvo-asp -p asp-api -p asp-ap -p asp-smp -p asp-worker \
 && mkdir /out \
 && for b in fiscenvo-asp asp-api asp-ap asp-smp asp-worker; do strip -o "/out/$b" "target/release/$b"; done

# glibc + CA certificates, no shell, runs as an unprivileged user.
FROM gcr.io/distroless/cc-debian13:nonroot@sha256:147226966a55b5d45e282d5c504872f2b0abcc2ef2a3a7eba44f8e175f872bdd
ARG VERSION=2.1.0
ARG REVISION=
ARG CREATED=
LABEL org.opencontainers.image.title="Fiscenvo ASP" \
      org.opencontainers.image.description="E-invoicing service provider for 23 countries: Peppol AS4 and SMP, official validation rules, reports to the tax authority" \
      org.opencontainers.image.url="https://github.com/pwn-all/Fiscenvo-ASP" \
      org.opencontainers.image.documentation="https://github.com/pwn-all/Fiscenvo-ASP/tree/main/docs" \
      org.opencontainers.image.source="https://github.com/pwn-all/Fiscenvo-ASP" \
      org.opencontainers.image.licenses="AGPL-3.0-or-later" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.revision="${REVISION}" \
      org.opencontainers.image.created="${CREATED}"
COPY --from=build /out/ /usr/local/bin/
COPY LICENSE THIRD-PARTY-LICENSES /usr/share/doc/fiscenvo-asp/
# Client API, AS4 endpoint, SMP, internal ops (health, readiness, metrics).
EXPOSE 8080 8081 8082 9090
USER nonroot
ENTRYPOINT ["/usr/local/bin/fiscenvo-asp"]
CMD ["serve"]
