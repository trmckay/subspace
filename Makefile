SHELL := /bin/sh
.DEFAULT_GOAL := check

.PHONY: check lint test build clean

check: lint test

lint: node_modules
	cargo fmt --all -- --check
	cargo clippy --locked -- -D warnings
	npm run lint
	./node_modules/.bin/prettier --check .github/dependabot.yml
	bash -n scripts/pre-commit scripts/install-pre-commit
	shellcheck scripts/pre-commit scripts/install-pre-commit

test: node_modules
	GIT_CONFIG_GLOBAL=/dev/null cargo test --locked
	cargo build --locked -p subspace-cli
	GIT_CONFIG_GLOBAL=/dev/null SUBSPACE_TEST_CLI="$(CURDIR)/target/debug/subspace" npm test

build: node_modules
	cargo build --locked
	npm run build

node_modules: package.json package-lock.json
	npm ci --no-audit --no-fund
	@touch node_modules

clean:
	cargo clean
	rm -rf dist
