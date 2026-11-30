.PHONY: all build check test run run-dev-broker clean

CARGO ?= cargo

all: build

build:
	$(CARGO) build --bins

check:
	$(CARGO) check --bins

test:
	$(CARGO) test --bins

run:
	$(CARGO) run --bin l-tasktabs

run-dev-broker:
	./scripts/run-dev-with-broker.sh

clean:
	$(CARGO) clean
