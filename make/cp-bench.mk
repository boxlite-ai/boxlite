.PHONY: cp-bench
cp-bench:
	cargo build --release -p cp-bench
	python3 -B apps/control-plane/bench/run.py
