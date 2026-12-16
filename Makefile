# sshm 常用命令入口。
# 常用：make build / make run / make test / make lint / make fmt / make check
# 交叉编译：make cross TARGET=x86_64-unknown-linux-musl（需要 cross 与 Docker）

TARGET ?= x86_64-unknown-linux-musl

.PHONY: all build release run check check-compile test lint fmt fmt-check fix doc clean \
	smoke cross cross-test cross-all

all: build

build:
	cargo build

release:
	cargo build --release

run:
	cargo run

# 完整质量门禁：格式 + Clippy + 测试 + 编译检查
check: fmt-check lint test check-compile

check-compile:
	cargo check --all-targets

test:
	cargo test

lint:
	cargo clippy --all-targets -- -D warnings

fmt:
	cargo fmt --all

fmt-check:
	cargo fmt --all -- --check

fix:
	cargo fix --all-targets --allow-dirty

doc:
	cargo doc --no-deps

clean:
	cargo clean

# 本地真实协议冒烟（需要测试服务，详见 docs/development.md）
smoke:
	cargo test --test protocol_smoke -- --ignored --nocapture

# ---- 交叉编译 ----
cross:
	cross build --release --target $(TARGET)

cross-test:
	cross test --target $(TARGET)

cross-all:
	cross build --release \
		--target x86_64-unknown-linux-musl \
		--target aarch64-unknown-linux-musl
