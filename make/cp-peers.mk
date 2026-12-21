# CI-3 exercises both upgrade orders with two independently compiled processes.
.PHONY: cp-peers
cp-peers:
	python3 -B apps/control-plane/ci/peers/check.py
