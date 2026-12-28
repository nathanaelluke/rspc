PREFIX ?= $(HOME)/.local
CARGO ?= cargo

.PHONY: build check install
build:
	$(CARGO) build --release --locked -p rspc -p rspc-ui

check:
	$(CARGO) fmt --all -- --check
	$(CARGO) clippy --locked --workspace --all-targets -- -D warnings
	$(MAKE) build
	$(CARGO) test --locked --workspace --lib
	$(CARGO) test --locked --workspace --bins --test '*' -- --test-threads=1

install:
	./scripts/install.sh --prefix "$(PREFIX)"
