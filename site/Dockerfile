# The website as a static image: built with bun from README.md and docs/, served by Caddy on port 80.
#   docker build -f site/Dockerfile --build-arg SITE_URL=https://docs.example.com .
# SITE_URL is the public address, for the sitemap, canonical links, robots.txt and llms.txt.
FROM --platform=$BUILDPLATFORM oven/bun:1-alpine AS build
WORKDIR /repo
COPY site/package.json site/bun.lock site/
RUN cd site && bun install --frozen-lockfile
COPY README.md ./
COPY docs docs
# The landing page shows the logos of the hub.
COPY web/src/logos.ts web/src/
COPY site site
ARG SITE_URL=
ENV SITE_URL=$SITE_URL
RUN cd site && bun run build \
  && if [ -n "$SITE_URL" ]; then sed -i "s#https://temuku.dev#${SITE_URL%/}#g" dist/*.txt; fi

FROM caddy:2-alpine
COPY site/Caddyfile /etc/caddy/Caddyfile
COPY --from=build /repo/site/dist /srv
