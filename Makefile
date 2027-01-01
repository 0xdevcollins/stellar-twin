# The demos, and the checks to run before a commit. Set TWIN_PORT if port
# 8000 is taken: make demo TWIN_PORT=8010
# Set PAUSE=1 to stop before the revert and open the trace page.

.PHONY: demo upgrade-demo pause-demo demo-live docker-demo page deploy-demo verify record-demo test test-web check

# A price drop and a Blend liquidation, on the recorded fork of mainnet
# in demo/. Needs no connection to mainnet.
demo:
	TWIN_CACHE=demo/mainnet.json.gz TWIN_OFFLINE=1 ./scripts/price-drop.sh

# An upgrade of Blend's price oracle that succeeds and leaves Blend without a
# price, then undone. On the same recorded fork.
upgrade-demo:
	TWIN_STEPS=scripts/bad_upgrade.py TWIN_CACHE=demo/mainnet.json.gz TWIN_OFFLINE=1 ./scripts/price-drop.sh

# An emergency stop of Blend's main pool as its admin, which is a contract, then
# undone. On a second recorded fork.
pause-demo:
	TWIN_STEPS=scripts/pause_pool.py TWIN_CACHE=demo/blend-pool.json.gz TWIN_OFFLINE=1 ./scripts/price-drop.sh

# make demo on a new fork, at mainnet's latest ledger.
demo-live:
	./scripts/price-drop.sh

# The same as make demo, in a container without a network. Needs only Docker.
docker-demo:
	docker build --target demo -t twin-demo .
	docker run --rm --network none twin-demo

# Build the web page and serve it at http://127.0.0.1:8080, or at PAGE_PORT.
# Needs Node and `rustup target add wasm32-unknown-unknown`.
PAGE_PORT ?= 8080
page:
	./scripts/build-page.sh
	@echo "Open http://127.0.0.1:$(PAGE_PORT) in a browser. Ctrl-C stops it."
	python3 -m http.server $(PAGE_PORT) --bind 127.0.0.1 --directory target/page

# Deploy and call a contract with the Stellar CLI, on a new fork.
deploy-demo:
	./scripts/deploy-demo.sh

# Check receipt 1, posted on testnet, against mainnet, and replay it.
verify:
	cargo build --release --quiet
	./target/release/twin verify 1 --bundle receipts/blend-liquidation.json

# Record demo/ again, from mainnet. Takes about 7 minutes.
record-demo:
	./scripts/record-demo.sh

test:
	cargo test
	cd contracts/receipts && cargo test

# Lint, build and test Twin's engine for web pages, and the web page. Needs what
# `make page` needs.
test-web:
	cargo clippy --package stellar-twin-wasm --target wasm32-unknown-unknown -- -D warnings
	npm --prefix js ci --no-audit --no-fund
	npm --prefix js run test:web
	npm --prefix web ci --ignore-scripts --no-audit --no-fund
	npm --prefix web test

check:
	cargo fmt --all --check
	cargo clippy --all-targets -- -D warnings
