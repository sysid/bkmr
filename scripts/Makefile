# One entry point for every helper script in scripts/ (conventions: README.md).
#   make -C scripts test     run the tests of every script that has tests
#   make -C scripts lint     shellcheck, ruff, ty on every script
.DEFAULT_GOAL := help
MAKEFLAGS += --no-print-directory
SHELL := bash

# This Makefile's own directory, never PROJ_DIR or CURDIR: it works the same from the repo root
# (make -C scripts) and from inside scripts/.
root := $(patsubst %/,%,$(dir $(abspath $(lastword $(MAKEFILE_LIST)))))

bash_scripts = $(root)/tools/bkmr-render \
               $(root)/test/lib/seed.sh $(root)/test/lib/bkmr-dev $(wildcard $(root)/test/hsearch/*.sh)
py_scripts   = $(root)/tools/bkmr-image-note $(root)/test/lsp_probe.py $(root)/test/lib/tty_run.py
py_tests     = $(wildcard $(root)/tools/tests/test_*.py)
bats_tests   = $(wildcard $(root)/tools/tests/*.bats) $(wildcard $(root)/test/release/*.bats)

# cwebp -z 9 takes ~1 s per image, so the image tests run in parallel.
pytest = uv run --no-project --with pytest --with pytest-xdist pytest -q -n auto

################################################################################
# Testing \
TESTING:  ## ##################################################################

.PHONY: test
test: test-bats test-py  ## run all script tests

.PHONY: test-bats
test-bats:  ## bats: tests of the bash scripts
	bats $(bats_tests)

.PHONY: test-py
test-py:  ## pytest: tests of the Python scripts (image tests need macOS + pngquant, webp)
	$(pytest) $(py_tests)

################################################################################
# Code Quality \
QUALITY:  ## ##################################################################

.PHONY: lint
lint: shellcheck ruff ty  ## run all linters

.PHONY: shellcheck
shellcheck:  ## check the bash scripts
	shellcheck -x $(bash_scripts) $(bats_tests)

.PHONY: ruff
ruff:  ## check and format-check the Python scripts and tests (settings: ruff.toml)
	uvx ruff check $(py_scripts) $(py_tests)
	uvx ruff format --check $(py_scripts) $(py_tests)

.PHONY: ty
ty:  ## type-check the Python scripts
	uvx ty check $(py_scripts)

################################################################################
# Misc \
MISC:  ## ######################################################################

.PHONY: help
help:  ## show this help
	@grep -E '^[a-zA-Z_-]+:.*## ' $(MAKEFILE_LIST) | awk -F ':.*## ' '{printf "\033[36m%-14s\033[0m %s\n", $$1, $$2}'
