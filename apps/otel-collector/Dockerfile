FROM node:22-alpine AS build

ENV CI=true

RUN npm --fetch-retries=3 install -g corepack && corepack enable

COPY --from=golang:1.25.4-alpine /usr/local/go/ /usr/local/go/

ENV PATH="/usr/local/go/bin:${PATH}"

RUN --mount=type=bind,source=scripts/build,target=/build-scripts sh /build-scripts/install-apk.sh git

WORKDIR /boxlite/apps

# Yarn caching layer
COPY apps/package.json apps/yarn.lock apps/.yarnrc.yml ./
RUN YARN_HTTP_RETRY=3 yarn install --immutable

# Nx config
COPY apps/nx.json ./

# Go dependency layer (cached unless go.mod/go.sum change)
COPY apps/go.work apps/go.work.sum ./
COPY apps/otel-collector/exporter/go.mod apps/otel-collector/exporter/go.sum otel-collector/exporter/
COPY apps/otel-collector/runtimelogs/go.mod otel-collector/runtimelogs/
COPY apps/libs/api-client-go/go.mod apps/libs/api-client-go/go.sum libs/api-client-go/
COPY apps/libs/common-go/go.mod apps/libs/common-go/go.sum libs/common-go/
RUN head -1 go.work > go.work.tmp && printf '\nuse (\n\t./otel-collector/exporter\n\t./otel-collector/runtimelogs\n\t./libs/api-client-go\n\t./libs/common-go\n)\n' >> go.work.tmp && mv go.work.tmp go.work

ENV NX_DAEMON=false
ENV GOWORK=/boxlite/apps/go.work

RUN --mount=type=bind,source=scripts/build,target=/build-scripts \
    for module in otel-collector/exporter otel-collector/runtimelogs libs/api-client-go libs/common-go; do \
      sh /build-scripts/retry-fetch.sh go -C "$module" mod download || exit $?; \
    done

# Go source
COPY apps/otel-collector/ otel-collector/
COPY apps/libs/api-client-go/ libs/api-client-go/
COPY apps/libs/common-go/ libs/common-go/
RUN mkdir -p dist/apps/otel-collector

RUN yarn nx build otel-collector --configuration=production --nxBail=true

FROM alpine:3.22 AS otel-collector

RUN --mount=type=bind,source=scripts/build,target=/build-scripts sh /build-scripts/install-apk.sh curl

WORKDIR /usr/local/bin

COPY --from=build /boxlite/apps/dist/apps/otel-collector/boxlite-otel-collector boxlite-otel-collector
COPY --from=build /boxlite/apps/otel-collector/config.yaml /otelcol/collector-config.yaml
COPY --from=build /boxlite/apps/otel-collector/config.runtime-logs.yaml /otelcol/runtime-logs-config.yaml

RUN chmod +x boxlite-otel-collector

HEALTHCHECK CMD [ "curl", "-f", "http://localhost:13133/health/status" ]

EXPOSE 4317
EXPOSE 4318
EXPOSE 4319
EXPOSE 13133
EXPOSE 8888

ENTRYPOINT ["boxlite-otel-collector"]

CMD ["--config", "/otelcol/collector-config.yaml"]
