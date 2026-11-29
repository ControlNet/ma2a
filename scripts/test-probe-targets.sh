#!/usr/bin/env bash
# Checks scripts/probe-targets.sh against native ARM64 Linux detection, skipped smoke on failed
# builds (no stale binary execution), and CARGO_TARGET_DIR handling.
set -euo pipefail

script_dir=$(cd "$(dirname "$0")" && pwd)
probe="$script_dir/probe-targets.sh"
temporary=$(mktemp -d)
trap 'rm -rf "$temporary"' EXIT

# 1. Failed package build must skip smoke instead of running a stale binary, and honor
# CARGO_TARGET_DIR for both binary lookup and default output directory.
stale_target_dir="$temporary/target-stale"
mkdir -p "$stale_target_dir/x86_64-unknown-linux-gnu/release" "$temporary/bin-fail"
cat > "$stale_target_dir/x86_64-unknown-linux-gnu/release/ma2a" <<'SH'
#!/bin/sh
echo "ma2a stale"
SH
chmod +x "$stale_target_dir/x86_64-unknown-linux-gnu/release/ma2a"

cat > "$temporary/bin-fail/cargo" <<'SH'
#!/bin/sh
if [ "$1" = "build" ]; then
  echo "simulated build failure" >&2
  exit 101
fi
echo "simulated check ok"
exit 0
SH
chmod +x "$temporary/bin-fail/cargo"

CARGO_TARGET_DIR="$stale_target_dir" PATH="$temporary/bin-fail:$PATH" \
  "$probe" x86_64-unknown-linux-gnu >/dev/null

stale_out="$stale_target_dir/architecture-evidence/x86_64-unknown-linux-gnu"
test -f "$stale_out/results.txt" || { printf 'default output ignored CARGO_TARGET_DIR\n' >&2; exit 1; }
grep -Fqx 'compile_exit=0' "$stale_out/results.txt" || { printf 'expected compile_exit=0\n' >&2; exit 1; }
grep -Fqx 'package_exit=101' "$stale_out/results.txt" || { printf 'expected package_exit=101\n' >&2; exit 1; }
if grep -Fqx 'smoke_exit=0' "$stale_out/results.txt"; then
  printf 'failed build still recorded smoke_exit=0\n' >&2
  exit 1
fi
if grep -Fq 'ma2a stale' "$stale_out/smoke.log"; then
  printf 'failed build ran stale binary during smoke\n' >&2
  exit 1
fi

# 2. Native ARM64 Linux hosts (aarch64 and arm64) run the binary directly without qemu-aarch64
# and look up the binary under CARGO_TARGET_DIR.
for host_arch in aarch64 arm64; do
  native_target_dir="$temporary/target-$host_arch"
  native_bin="$temporary/bin-$host_arch"
  native_out="$temporary/out-$host_arch"
  mkdir -p "$native_target_dir/aarch64-unknown-linux-gnu/release" "$native_bin"
  cat > "$native_target_dir/aarch64-unknown-linux-gnu/release/ma2a" <<'SH'
#!/bin/sh
printf 'ma2a 0.1.0-native %s\n' "$*"
SH
  chmod +x "$native_target_dir/aarch64-unknown-linux-gnu/release/ma2a"

  cat > "$native_bin/cargo" <<'SH'
#!/bin/sh
exit 0
SH
  cat > "$native_bin/uname" <<SH
#!/bin/sh
echo "$host_arch"
SH
  cat > "$native_bin/qemu-aarch64" <<'SH'
#!/bin/sh
echo "qemu-aarch64 should not be invoked on native arm64" >&2
exit 99
SH
  chmod +x "$native_bin/cargo" "$native_bin/uname" "$native_bin/qemu-aarch64"

  CARGO_TARGET_DIR="$native_target_dir" PATH="$native_bin:$PATH" \
    "$probe" aarch64-unknown-linux-gnu "$native_out" >/dev/null

  grep -Fqx "host_arch=$host_arch" "$native_out/results.txt" || {
    printf 'expected host_arch=%s\n' "$host_arch" >&2
    exit 1
  }
  grep -Fqx 'smoke_exit=0' "$native_out/results.txt" || {
    printf 'native %s smoke failed:\n' "$host_arch" >&2
    cat "$native_out/smoke.log" >&2
    exit 1
  }
  grep -Fq 'ma2a 0.1.0-native --version' "$native_out/smoke.log" || {
    printf 'native %s binary did not run\n' "$host_arch" >&2
    exit 1
  }
  if grep -Fq 'qemu-aarch64' "$native_out/smoke.log"; then
    printf 'native %s invoked qemu-aarch64\n' "$host_arch" >&2
    exit 1
  fi
done

# 3. Non-ARM64 host targeting aarch64-unknown-linux-gnu runs qemu-aarch64 with CARGO_TARGET_DIR.
cross_target_dir="$temporary/target-cross"
cross_bin="$temporary/bin-cross"
cross_out="$temporary/out-cross"
mkdir -p "$cross_target_dir/aarch64-unknown-linux-gnu/release" "$cross_bin"
cat > "$cross_bin/cargo" <<'SH'
#!/bin/sh
exit 0
SH
cat > "$cross_bin/uname" <<'SH'
#!/bin/sh
echo "x86_64"
SH
cat > "$cross_bin/qemu-aarch64" <<'SH'
#!/bin/sh
printf 'qemu-ran:%s:%s\n' "$1" "$2"
SH
chmod +x "$cross_bin/cargo" "$cross_bin/uname" "$cross_bin/qemu-aarch64"

CARGO_TARGET_DIR="$cross_target_dir" PATH="$cross_bin:$PATH" \
  "$probe" aarch64-unknown-linux-gnu "$cross_out" >/dev/null

grep -Fqx 'smoke_exit=0' "$cross_out/results.txt" || {
  printf 'cross smoke failed\n' >&2
  exit 1
}
grep -Fq "qemu-ran:$cross_target_dir/aarch64-unknown-linux-gnu/release/ma2a:--version" "$cross_out/smoke.log" || {
  printf 'cross smoke did not pass CARGO_TARGET_DIR binary to qemu-aarch64:\n' >&2
  cat "$cross_out/smoke.log" >&2
  exit 1
}

printf 'probe-targets.sh checks passed\n'
