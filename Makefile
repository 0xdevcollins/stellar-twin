# The demos, and the checks to run before a commit. Set TWIN_PORT if port
# 8000 is taken: make demo TWIN_PORT=8010
# Set PAUSE=1 to stop before the revert and open the trace page.

.PHONY: demo demo-live deploy-demo verify record-demo test check

# A price drop and a real Blend liquidation, on the recorded fork of mainnet
# in demo/. Needs no connection to mainnet.
demo:
	TWIN_CACHE=demo/mainnet.json.gz TWIN_OFFLINE=1 ./scripts/price-drop.sh

# The same on a new fork, at mainnet's latest ledger.
demo-live:
	./scripts/price-drop.sh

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

check:
	cargo fmt --all --check
	cargo clippy --all-targets -- -D warnings
