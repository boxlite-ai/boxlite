FROM python:3.12-slim-bookworm
ARG COMPONENT
RUN if [ "$COMPONENT" = autoscaler ]; then pip install --no-cache-dir ortools==9.14.6206; fi
COPY --chmod=0555 program /usr/local/bin/service
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/service"]
