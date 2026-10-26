# Ghostty pins Zig 0.15.2; the system Zig is newer and refuses to build it.
export PATH := env_var('HOME') / ".local/share/zig/zig-x86_64-linux-0.15.2:" + env_var('PATH')

default:
    @just --list

# Debug build
build:
    cargo build

# Optimised build
release:
    cargo build --release

# Unit tests and the live probe suite
test:
    cargo test

lint:
    cargo clippy --all-targets -- -D warnings

# Install the release binary to ~/.local/bin
install: release
    install -m 755 target/release/ptyd ~/.local/bin/ptyd
