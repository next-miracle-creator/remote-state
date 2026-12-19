PREFIX ?= $(HOME)/.local/bin
CARGO ?= cargo

.PHONY: build test check ci install

build:
	$(CARGO) build --release

test:
	$(CARGO) test --all-targets

check:
	$(CARGO) fmt --all -- --check
	$(CARGO) test --all-targets
	$(CARGO) clippy --all-targets -- -D warnings

ci: check

install: build
	install -d $(PREFIX)
	install -m 755 target/release/remote-state $(PREFIX)/remote-state
	ln -sf remote-state $(PREFIX)/gpu-state
	ln -sf remote-state $(PREFIX)/data-state
	ln -sf remote-state $(PREFIX)/free-state
	ln -sf remote-state $(PREFIX)/reserve-state
	ln -sf remote-state $(PREFIX)/when-state
