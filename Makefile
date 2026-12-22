.DEFAULT_GOAL := help
#MAKEFLAGS += --no-print-directory

# You can set these variables from the command line, and also from the environment for the first two.
PREFIX ?= /usr/local
BINPREFIX ?= "$(PREFIX)/bin"

VERSION       = $(shell cat VERSION)
# The one rule for "release candidate or final" (SemVer: a pre-release contains "-", e.g.
# 8.12.0-rc.1). Non-empty for an RC. Used by create-release and by the release-target guards.
IS_RC         = $(findstring -,$(VERSION))

SHELL	= bash
.ONESHELL:
# With .ONESHELL (GNU make >= 3.82) a recipe is one bash script: without -e a failed line does
# not stop it, e.g. a refused bump-my-version would still push and create the release.
# make 3.81 (macOS) ignores both .ONESHELL and .SHELLFLAGS and stops after a failed line anyway.
.SHELLFLAGS := -e -o pipefail -c

app_root := $(if $(PROJ_DIR),$(PROJ_DIR),$(CURDIR))

pkg_src =  $(app_root)/bkmr
tests_src = $(app_root)/bkmr/tests
BINARY = bkmr

# Makefile directory
CODE_DIR := $(dir $(abspath $(lastword $(MAKEFILE_LIST))))

# define files
MANS = $(wildcard ./*.md)
MAN_HTML = $(MANS:.md=.html)
MAN_PAGES = $(MANS:.md=.1)
# avoid circular targets
MAN_BINS = $(filter-out ./tw-extras.md, $(MANS))

################################################################################
# Admin \
ADMIN::  ## ##################################################################

.PHONY: init-demo
init-demo:  ## init-demo
	@rm -fr ~/xxx
	mkdir -p ~/xxx/bkmr-demos
	bkmr create-db ~/xxx/bkmr-demos/demo.db
	@tree -a ~/xxx

.PHONY: init
init:  ## init
	@rm -vf $(app_root)/db/*.db
	@rm -fr ~/xxx
	mkdir -p ~/xxx
	@echo "-M- copy full buku db to ~/xxx"
	@cp -v $(VIMWIKI_PATH)/buku/bm.db ~/xxx/bkmr.db
	@cp -vf bkmr/tests/resources/schema_v1_migration_test.db ~/xxx/
	@cp -vf bkmr/tests/resources/schema_v2_with_embeddings.db ~/xxx/
	@cp -vf bkmr/tests/resources/schema_v2_no_embeddings.db ~/xxx/
	@echo "Test database will be created fresh by test infrastructure"
	@tree -a ~/xxx
	@tree -a  $(app_root)/db

.PHONY: test
test:  ## L1: unit + integration tests incl. LSP over stdio, single-threaded (see TESTING.md)
	@set -euo pipefail
	@rm -f $(app_root)/db/bkmr.db $(app_root)/db/bkmr.db-shm $(app_root)/db/bkmr.db-wal
	pushd $(pkg_src) && RUST_LOG=error BKMR_DB_URL=../db/bkmr.db cargo test --locked -- --test-threads=1 --quiet

.PHONY: test-scenarios
test-scenarios:  ## L2: black-box scenarios (hsearch; downloads the embedding model on first run)
	@set -euo pipefail
	@cargo build --manifest-path $(pkg_src)/Cargo.toml
	@bash scripts/test/hsearch/setup.sh
	@bash scripts/test/hsearch/verify.sh

.PHONY: test-all
test-all: test test-scenarios  ## L1 + L2: all automated tests

.PHONY: test-scripts
test-scripts:  ## helper scripts in scripts/: tests and lint (see scripts/README.md)
	@$(MAKE) -C scripts test lint

BKMR_DEV_DIR ?= /tmp/bkmr-dev
.PHONY: test-env
test-env:  ## L3: seed $(BKMR_DEV_DIR) for manual editor testing (nvim, IntelliJ; see TESTING.md)
	@set -euo pipefail
	@cargo build --manifest-path $(pkg_src)/Cargo.toml
	@mkdir -p $(BKMR_DEV_DIR)/bin $(BKMR_DEV_DIR)/proj
	@bash scripts/test/lib/seed.sh lsp $(BKMR_DEV_DIR)/test.db
	@ln -sf $(app_root)/scripts/test/lib/bkmr-dev $(BKMR_DEV_DIR)/bin/bkmr
	@touch $(BKMR_DEV_DIR)/proj/t.rs $(BKMR_DEV_DIR)/proj/t.js $(BKMR_DEV_DIR)/proj/t.sh $(BKMR_DEV_DIR)/proj/t.py
	@: > $(BKMR_DEV_DIR)/lsp.log
	@echo ""
	@echo "nvim:     cd $(BKMR_DEV_DIR)/proj && PATH=$(BKMR_DEV_DIR)/bin:\$$PATH nvim t.rs"
	@echo "IntelliJ: Settings > Tools > bkmr > Binary Path = $(BKMR_DEV_DIR)/bin/bkmr"
	@echo "log:      tail -f $(BKMR_DEV_DIR)/lsp.log"

.PHONY: import-files
import-files:  ## import-files for testing from tests/resources/import_test/
	bkmr import-files bkmr/tests/resources/import_test/

.PHONY: install-diesel-cli
install-diesel-cli:  ## install-diesel-cli
	cargo install diesel_cli --no-default-features --features sqlite
	asdf reshim rust

################################################################################
# Building, Deploying \
BUILDING:  ## ##################################################################

.PHONY: all
all: clean build install  ## all
	:

.PHONY: all-fast
all-fast: clean build-fast install-debug  ## all-debug: debug build
	:

.PHONY: generate-ci
generate-ci:  ## generate-ci
	maturin generate-ci github --platform macos --platform linux -m bkmr/Cargo.toml

.PHONY: upload
# A crates.io version is permanent (yank only), so release candidates stay off it.
upload: rc_hint = release candidates are not published to crates.io; upload the final version after 'make release'.
upload: require-final  ## Publish to crates.io
	@test -n "$$CARGO_REGISTRY_TOKEN" || { echo "Error: CARGO_REGISTRY_TOKEN not set"; exit 1; }
	cd $(pkg_src) && cargo publish
	# pushd $(pkg_src) && cargo release publish --execute


.PHONY: build-wheel
build-wheel:  ## build the release wheel (py3-none, maturin bin bindings) into dist/
	maturin build --release -m bkmr/Cargo.toml --out dist
	@echo "-M- Wheel(s) in dist/:" && ls -1 dist/*.whl

.PHONY: build
build:  ## build release version
	pushd $(pkg_src) && cargo build --release

.PHONY: build-fast
build-fast:  ## build debug version
	pushd $(pkg_src) && cargo build

# macOS Code Signing Fix:
# When Rust's linker builds a binary, it creates an adhoc linker-signed signature.
# When copied with `cp`, macOS preserves this signature but it becomes invalid
# because the hash was computed for the original path/inode. macOS AMFI (Apple
# Mobile File Integrity) detects the mismatch and kills the process with SIGKILL
# (signal 9, exit code 137). Re-signing with `codesign --force --sign -` creates
# a fresh adhoc signature valid for the new location.

.PHONY: install-debug
install-debug: uninstall  ## install-debug (no release version)
	@VERSION=$(shell cat VERSION) && \
		echo "-M- Installing $$VERSION" && \
		cp -vf bkmr/target/debug/$(BINARY) ~/bin/$(BINARY)$$VERSION && \
		codesign --force --sign - ~/bin/$(BINARY)$$VERSION && \
		ln -vsf ~/bin/$(BINARY)$$VERSION ~/bin/$(BINARY)
		~/bin/$(BINARY) completion bash > ~/.bash_completions/bkmr

.PHONY: install
install: uninstall  ## install
	@VERSION=$(shell cat VERSION) && \
		echo "-M- Installing $$VERSION" && \
		cp -vf bkmr/target/release/$(BINARY) ~/bin/$(BINARY)$$VERSION && \
		codesign --force --sign - ~/bin/$(BINARY)$$VERSION && \
		ln -vsf ~/bin/$(BINARY)$$VERSION ~/bin/$(BINARY)
		~/bin/$(BINARY) completion bash > ~/.bash_completions/bkmr

.PHONY: uninstall
uninstall:  ## uninstall
	-@test -f ~/bin/$(BINARY) && rm -v ~/bin/$(BINARY)
	rm -vf ~/.bash_completions/bkmr

.PHONY: bump-major
bump-major:  require-final check-github-token  ## bump-major, tag and push
	bump-my-version bump --commit --tag major
	git push
	git push --tags
	@$(MAKE) create-release

.PHONY: bump-minor
bump-minor:  require-final check-github-token  ## bump-minor, tag and push
	bump-my-version bump --commit --tag minor
	git push
	git push --tags
	@$(MAKE) create-release

.PHONY: bump-patch
bump-patch:  require-final check-github-token  ## bump-patch, tag and push
	bump-my-version bump --commit --tag patch
	git push
	git push --tags
	@$(MAKE) create-release

# Release candidates, opt-in: rc-* enters X.Y.Z-rc.1, bump-rc makes rc.N+1, release leaves the
# RC as X.Y.Z. A pre-release is not GitHub's "latest", so homebrew-core does not pick it up.
.PHONY: rc-major rc-minor rc-patch
rc-major:  ## start release candidate X+1.0.0-rc.1, tag and push
rc-minor:  ## start release candidate X.Y+1.0-rc.1, tag and push
rc-patch:  ## start release candidate X.Y.Z+1-rc.1, tag and push
rc-major rc-minor rc-patch: require-final check-github-token
	bump-my-version bump --commit --tag --new-version "$$(bump-my-version show --increment $(@:rc-%=%) new_version)-rc.1"
	git push
	git push --tags
	@$(MAKE) create-release

.PHONY: bump-rc
bump-rc: final_hint = start a release candidate with 'make rc-patch|rc-minor|rc-major'.
bump-rc: require-rc check-github-token  ## next release candidate X.Y.Z-rc.N+1, tag and push
	bump-my-version bump --commit --tag rc
	git push
	git push --tags
	@$(MAKE) create-release

.PHONY: release
release: final_hint = no candidate to release; use 'make bump-patch|bump-minor|bump-major'.
release: require-rc check-github-token  ## release the current candidate X.Y.Z-rc.N as X.Y.Z, tag and push
	bump-my-version bump --commit --tag --new-version "$(firstword $(subst -, ,$(VERSION)))"
	git push
	git push --tags
	@$(MAKE) create-release

# Guards, as prerequisites so they stop make before anything changes. A bump-* on an RC would
# silently abandon it (8.12.0-rc.1 -> 8.12.1); bump-rc on a final version would make 8.11.3-rc.1.
# rc_hint and final_hint say what to do instead. upload, bump-rc and release set their own as
# target-specific variables, which the guard inherits as their prerequisite.
rc_hint = use 'make bump-rc' for the next candidate or 'make release' to release it.

.PHONY: require-final
require-final:
	@if [ -n "$(IS_RC)" ]; then \
		echo "VERSION $(VERSION) is a release candidate: $(rc_hint)" >&2; \
		exit 1; \
	fi

.PHONY: require-rc
require-rc:
	@if [ -z "$(IS_RC)" ]; then \
		echo "VERSION $(VERSION) is final: $(final_hint)" >&2; \
		exit 1; \
	fi

.PHONY: create-release
create-release: check-github-token  ## create a release on GitHub via the gh cli
	@if ! command -v gh &>/dev/null; then \
		echo "You do not have the GitHub CLI (gh) installed. Please create the release manually."; \
		exit 1; \
	else \
		echo "Creating GitHub release for v$(VERSION)"; \
		gh release create "v$(VERSION)" --generate-notes $(if $(IS_RC),--prerelease,--latest); \
	fi

.PHONY: check-github-token
check-github-token:  ## Check if GITHUB_TOKEN is set
	@if [ -z "$$GITHUB_TOKEN" ]; then \
		echo "GITHUB_TOKEN is not set. Please export your GitHub token before running this command."; \
		exit 1; \
	fi
	@echo "GITHUB_TOKEN is set"
	#@$(MAKE) fix-version  # not working: rustrover deleay


.PHONY: fix-version
fix-version: check-github-token  ## fix-version of Cargo.toml, re-connect with HEAD
	git add bkmr/Cargo.lock
	git commit --amend --no-edit
	git tag -f "v$(VERSION)"
	git push --force-with-lease
	git push --tags --force

.PHONY: format
format:  ## format
	BKMR_DB_URL=../db/bkmr.db pushd $(pkg_src) && cargo fmt

.PHONY: lint
lint:  ## lint and fix
	#BKMR_DB_URL=../db/bkmr.db pushd $(pkg_src) && cargo clippy
	BKMR_DB_URL=../db/bkmr.db pushd $(pkg_src) && cargo clippy --fix  -- -A unused_imports  # avoid errors
	BKMR_DB_URL=../db/bkmr.db pushd $(pkg_src) && cargo fix --lib -p bkmr --tests

# The page loads Mermaid from a CDN, so its version is a literal in the template. mmdlint pins the version
# GitHub renders with; using the same one means a diagram that passes mmdlint is also drawn here.
.PHONY: update-mermaid
update-mermaid:  ## use the Mermaid version mmdlint pins on main (needs network)
	@VERSION=$$(curl -fsSL https://raw.githubusercontent.com/sysid/mmdlint/main/package.json \
		| sed -nE 's/.*"mermaid": "([0-9]+\.[0-9]+\.[0-9]+)".*/\1/p'); \
	[ -n "$$VERSION" ] || { echo "Cannot read an exact Mermaid version from mmdlint's package.json"; exit 1; }; \
	VERSION="$$VERSION" perl -pi -e 's#(/npm/mermaid\@)[^/]+#$$1$$ENV{VERSION}#' \
		$(pkg_src)/src/application/actions/markdown_template.html; \
	grep -o 'npm/mermaid@[^/]*' $(pkg_src)/src/application/actions/markdown_template.html

.PHONY: doc
doc:  ## doc
	@rustup doc --std
	pushd $(pkg_src) && cargo doc --open

################################################################################
# Clean \
CLEAN:  ## ############################################################

.PHONY: clean
clean:clean-rs  ## clean all
	:

.PHONY: clean-build
clean-build: ## remove build artifacts
	rm -fr build/
	rm -fr dist/
	rm -fr .eggs/
	find . \( -path ./env -o -path ./venv -o -path ./.env -o -path ./.venv \) -prune -o -name '*.egg-info' -exec rm -fr {} +
	find . \( -path ./env -o -path ./venv -o -path ./.env -o -path ./.venv \) -prune -o -name '*.egg' -exec rm -f {} +

.PHONY: clean-pyc
clean-pyc: ## remove Python file artifacts
	find . -name '*.pyc' -exec rm -f {} +
	find . -name '*.pyo' -exec rm -f {} +
	find . -name '*~' -exec rm -f {} +
	find . -name '__pycache__' -exec rm -fr {} +

.PHONY: clean-rs
clean-rs:  ## clean-rs
	pushd $(pkg_src) && cargo clean -v

################################################################################
# Misc \
MISC:  ## ############################################################

define PRINT_HELP_PYSCRIPT
import re, sys

for line in sys.stdin:
	match = re.match(r'^([%a-zA-Z0-9_-]+):.*?## (.*)$$', line)
	if match:
		target, help = match.groups()
		if target != "dummy":
			print("\033[36m%-20s\033[0m %s" % (target, help))
endef
export PRINT_HELP_PYSCRIPT

.PHONY: help
help:
	@python -c "$$PRINT_HELP_PYSCRIPT" < $(MAKEFILE_LIST)

debug:  ## debug
	@echo "-D- CODE_DIR: $(CODE_DIR)"


.PHONY: list
list: *  ## list
	@echo $^

.PHONY: list2
%: %.md  ## list2
	@echo $^


%-plan:  ## call with: make <whatever>-plan
	@echo $@ : $*
	@echo $@ : $^
