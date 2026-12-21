# CP_GROUP narrows the dependency set. Use CP_RUN_DIR to isolate concurrent sessions.
.PHONY: cp-local-up cp-local-down cp-integration cp-local-check cp-local-config
cp-local-up cp-local-down cp-integration cp-local-check cp-local-config:
	python3 -B apps/control-plane/local/run.py $@
