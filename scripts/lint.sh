#!/bin/bash
# 发布前的本地质量检查 (跨平台契约 + fmt + clippy + test + 面板 analyze/test)。
# 用法: scripts/lint.sh
set -e

echo "=== [1/7] JSON allow-list ==="
bash scripts/check-json-allowlist.sh

echo "=== [2/7] 跨平台契约 ==="
sh scripts/check-platform-parity.sh

echo "=== [3/7] rustfmt ==="
cargo fmt --check

echo "=== [4/7] clippy (全部可移植 crate) ==="
cargo clippy --workspace --exclude glaspen2_installer --all-targets -- -D warnings

echo "=== [5/7] tests (全部可移植 crate) ==="
cargo test --workspace --exclude glaspen2_installer

echo "=== [6/7] flutter analyze ==="
(cd flutter_settings && fvm flutter analyze)

echo "=== [7/7] flutter test ==="
# 用临时库跑 FRB wire 测试: 写操作不碰真实 dev 库, 也不会因"dev 库存在"被跳过
TEST_DB="$(mktemp -u)/glaspen2-wire-test.db"
(cd flutter_settings && GLASPEN2_DB_PATH="$TEST_DB" fvm flutter test)

echo
echo "✓ 全部通过"
