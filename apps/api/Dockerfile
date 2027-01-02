# syntax=docker/dockerfile:1

FROM node:24-slim AS base
ENV CI=true

# python3/make/g++ are node-gyp's toolchain. Native dependencies (sqlite3, ssh2) normally unpack
# a prebuilt binary and never invoke gyp, so this is dead weight on a good day — but the fallback
# `prebuild-install ... || node-gyp rebuild` runs whenever that download fails, and without a
# toolchain the fallback cannot succeed, so one lost download fails the whole `yarn install`
# rather than degrading into a slower build. The shipped image starts from its own node:24-slim
# below and copies only node_modules, so none of this reaches it.
RUN apt-get -o Acquire::Retries=3 -o APT::Update::Error-Mode=any update && apt-get install -y -o Acquire::Retries=3 --no-install-recommends bash ca-certificates curl python3 make g++ && \
  rm -rf /var/lib/apt/lists/*
RUN npm --fetch-retries=3 install -g corepack && corepack enable

WORKDIR /boxlite/apps

# Use the guest installer's pinned archive and checksum for the isolated sign-in process.
FROM base AS claude-login
RUN --mount=type=bind,source=apps/api/src/agent-starts/terminal-programs.ts,target=/programs.mts \
  node --input-type=module -e 'import {execFileSync} from "node:child_process"; \
    import {INSTALL_PROGRAM, programArgs} from "/programs.mts"; \
    execFileSync("/bin/sh", ["-ec", INSTALL_PROGRAM, "sh", ...programArgs("claude")], {stdio:"inherit"})'

FROM golang:1.26 AS cloud-app-supervisor
WORKDIR /src/supervisor
COPY apps/cloud-app-supervisor/ ./
ARG VERSION=dev
RUN --mount=type=secret,id=cloud_app_release_key make build RELEASE_KEY=/run/secrets/cloud_app_release_key VERSION="$VERSION"

FROM base AS deps
COPY apps/package.json apps/yarn.lock apps/.yarnrc.yml ./
RUN YARN_HTTP_RETRY=3 yarn install --immutable

FROM base AS runtime-deps
ENV NODE_ENV=production
COPY apps/package.json apps/yarn.lock apps/.yarnrc.yml ./
RUN yarn workspaces focus --all --production

FROM deps AS build
COPY apps/nx.json apps/tsconfig.base.json apps/NOTICE ./

ENV NX_DAEMON=false
ENV NX_SKIP_NX_CACHE=true
ENV NX_ISOLATE_PLUGINS=false

COPY apps/api/ api/
COPY apps/dashboard/ dashboard/
COPY apps/shared/ shared/

COPY apps/libs/ci-listener/ libs/ci-listener/
COPY apps/libs/runner-api-client/ libs/runner-api-client/
COPY apps/libs/api-client/ libs/api-client/
COPY apps/libs/analytics-api-client/ libs/analytics-api-client/
# Bundle the contracts used by the platform API.
COPY openapi/box.openapi.yaml openapi/admin.openapi.yaml openapi/apps.openapi.yaml ../openapi/
COPY apps/libs/cloud-app-shared/ libs/cloud-app-shared/

COPY apps/api/src/cloud-app/agent/ dist/apps/cloud-app-artifacts/
COPY --from=cloud-app-supervisor /src/supervisor/bin/ dist/apps/cloud-app-artifacts/

RUN yarn nx build api --configuration=production --nxBail=true --output-style=stream && \
  node --check dist/apps/api/main.js && node --test api/test/production-metadata.cjs

RUN VITE_BASE_API_URL=%BOXLITE_BASE_API_URL% yarn nx build dashboard --configuration=production --nxBail=true --output-style=stream

FROM node:24-slim AS boxlite
ENV CI=true
ENV NODE_ENV=production

RUN apt-get -o Acquire::Retries=3 -o APT::Update::Error-Mode=any update && apt-get install -y -o Acquire::Retries=3 --no-install-recommends bash ca-certificates curl util-linux && \
  rm -rf /var/lib/apt/lists/*

WORKDIR /boxlite/apps

COPY --from=runtime-deps --chown=node:node /boxlite/apps/package.json ./package.json
COPY --from=claude-login /usr/local/lib/boxlite-agent/claude /usr/local/bin/claude
COPY --from=runtime-deps --chown=node:node /boxlite/apps/node_modules ./node_modules
COPY --from=build --chown=node:node /boxlite/apps/NOTICE ./NOTICE
COPY --from=build --chown=node:node /boxlite/apps/dist/apps/api ./dist/apps/api
COPY --from=build --chown=node:node /boxlite/apps/dist/apps/dashboard ./dist/apps/dashboard
COPY --from=build --chown=node:node /boxlite/apps/dist/apps/cloud-app-artifacts ./dist/apps/cloud-app-artifacts

RUN --mount=type=bind,source=apps/api/.env.example,target=/tmp/api-bootstrap.env \
  node dist/apps/api/bootstrap-check.js /tmp/api-bootstrap.env

ARG VERSION=0.0.1
ENV VERSION=${VERSION}

EXPOSE 3000
HEALTHCHECK CMD [ "curl", "-f", "http://localhost:3000/api/config" ]

USER node

ENTRYPOINT ["node", "dist/apps/api/main.js"]
