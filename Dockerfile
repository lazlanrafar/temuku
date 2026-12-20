FROM --platform=$BUILDPLATFORM oven/bun:1-alpine AS web
WORKDIR /web
COPY web/package.json web/bun.lock ./
RUN bun install --frozen-lockfile
COPY web .
RUN bun run build

FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev cmake make perl
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates
COPY install install
COPY --from=web /web/dist web/dist
ARG TARGETARCH
RUN cargo build --release --locked \
 && mkdir -p /out/agents /out/data \
 && cp target/release/temuku-hub /out/ \
 && cd /out/agents \
 && for p in agent deployer; do f=temuku-$p-linux-$TARGETARCH; cp /src/target/release/temuku-$p $f && sha256sum $f > $f.sha256 || exit 1; done

# The programs for the other architecture come from the GitHub release of the same version.
FROM scratch
COPY --from=build /out/temuku-hub /temuku-hub
COPY --from=build /out/agents /agents
COPY --from=build --chown=65532:65532 /out/data /data
WORKDIR /
ENV TEMUKU_AGENT_DIR=/agents
USER 65532:65532
VOLUME /data
EXPOSE 8090
HEALTHCHECK --interval=30s --timeout=5s CMD ["/temuku-hub", "healthcheck"]
ENTRYPOINT ["/temuku-hub"]
