PREFIX ?= $(HOME)/.local
CARGO ?= cargo

.PHONY: build check install
build:
	$(CARGO) build --release --locked

check:
	$(CARGO) fmt --all -- --check
	$(CARGO) clippy --locked --all-targets -- -D warnings
	$(CARGO) test --locked

install:
	./scripts/install.sh --prefix "$(PREFIX)"
