.PHONY: all build check test run clean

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

clean:
	$(CARGO) clean
