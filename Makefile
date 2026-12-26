.PHONY: all ai clean FORCE

BIN_DIR := bin

all: ai

ai: $(BIN_DIR)/ai

$(BIN_DIR)/ai: FORCE
	cargo build --release --manifest-path ai/Cargo.toml --bin ai
	@mkdir -p $(BIN_DIR)
	install -m 755 ai/target/release/ai $(BIN_DIR)/ai

clean:
	rm -rf $(BIN_DIR)
	cargo clean --manifest-path ai/Cargo.toml

FORCE:
