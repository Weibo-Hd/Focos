.PHONY: all build fmt lint test smoke process-smoke check clean

TARGET := riscv64gc-unknown-none-elf
USER_ARTIFACTS := $(or $(CARGO_TARGET_DIR),target)/user
HOST_TARGET := $(shell rustc -vV | sed -n 's/^host: //p')

all: build

build:
	cargo build --locked --release --target $(TARGET)
	@set -e; for binary in init runner fatbench; do \
		elf="$(USER_ARTIFACTS)/$$binary"; \
		report=$$(LC_ALL=C readelf -l -d "$$elf"); \
		if printf '%s\n' "$$report" | grep -Eq 'INTERP|\(NEEDED\)'; then \
			echo "$$elf: unexpected PT_INTERP or DT_NEEDED" >&2; exit 1; \
		fi; \
	done

fmt:
	cargo fmt --all -- --check
	rustfmt --edition 2024 --check tests/process/init.rs tests/process/syslog_diff.rs tests/process/sched_diff.rs tests/process/mountns_diff.rs tests/process/creds_dac_diff.rs tests/process/mlock_rlimit_diff.rs
	rustfmt --edition 2024 --check user/init/main.rs user/runner/main.rs user/fatbench/main.rs

lint:
	cargo clippy --locked --release --target $(TARGET) -- -D warnings
	cargo clippy --locked -p focos-kernel --lib --target $(HOST_TARGET) -- -D warnings

test:
	cargo test --locked -p focos-kernel --lib --target $(HOST_TARGET)
	python3 -B -m unittest discover -s scripts -p 'test_*.py'

smoke: build
	python3 -B scripts/smoke.py

process-smoke: build
	python3 -B scripts/process_smoke.py
	python3 -B scripts/syslog_diff_smoke.py
	python3 -B scripts/sched_diff_smoke.py
	python3 -B scripts/mountns_diff_smoke.py
	python3 -B scripts/creds_dac_diff_smoke.py
	python3 -B scripts/mlock_rlimit_diff_smoke.py

check: fmt lint test smoke process-smoke

clean:
	cargo clean
