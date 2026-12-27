PREFIX ?= $(HOME)/.local
CARGO ?= cargo

.PHONY: build check install
build:
	$(CARGO) build --release --locked -p rspc -p rspc-ui

check: build
	$(CARGO) fmt --all -- --check
	$(CARGO) test --locked --workspace --lib
	$(CARGO) test --locked --workspace --bins --test '*' -- --test-threads=1
	$(CARGO) clippy --locked --workspace --all-targets -- -D warnings

install:
	./scripts/install.sh --prefix "$(PREFIX)"
