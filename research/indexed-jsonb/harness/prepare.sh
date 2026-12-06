#!/bin/sh
set -eu

if [ "$#" -ne 1 ]; then
    echo "usage: $0 /path/to/turso-checkout-at-ca7c4b4d8751d6528b57f4c1ed62b4fc3223bfc8" >&2
    exit 2
fi

repo=$(cd "$1" && pwd)
actual=$(git -C "$repo" rev-parse HEAD)
expected=ca7c4b4d8751d6528b57f4c1ed62b4fc3223bfc8
if [ "$actual" != "$expected" ]; then
    echo "expected Turso $expected, got $actual" >&2
    exit 1
fi

cat > Cargo.toml <<EOF
[package]
name = "t20-jsonb-reference"
version = "0.1.0"
edition = "2021"

[dependencies]
anyhow = "1"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
turso = { path = "$repo/bindings/rust", default-features = false }
turso_core = { path = "$repo/core", default-features = false, features = ["baseline", "fs", "json"] }
serde_json = "1"
EOF

echo "Wrote Cargo.toml for $repo at $actual"
