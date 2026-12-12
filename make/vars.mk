# Shared make variables
SHELL := /bin/bash
export PATH := $(HOME)/.cargo/bin:$(PATH)

# Git exports GIT_DIR, GIT_WORK_TREE, GIT_INDEX_FILE and friends to hooks. Recipes run
# inside this repository, so they find it without them; inheriting them makes a test
# fixture's `git init` in a temporary directory write into this repository instead.
unexport $(shell git rev-parse --local-env-vars 2>/dev/null)

PROJECT_ROOT := $(shell pwd)
SCRIPT_DIR := $(PROJECT_ROOT)/scripts
export PREK_VERSION ?= 0.3.3

PHONY_TARGETS :=
