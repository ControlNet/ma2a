#!/usr/bin/env bash
set -euo pipefail

target=${1:?usage: probe-targets.sh TARGET [OUTPUT_DIR]}
output=${2:-target/architecture-evidence/$target}
mkdir -p "$output"

host_arch=$(uname -m)
set +e
{
  printf '$ cargo check --locked --workspace --all-targets --all-features --target %s\n' "$target"
  cargo check --locked --workspace --all-targets --all-features --target "$target"
} >"$output/compile.log" 2>&1
compile_exit=$?
{
  printf '$ cargo build --locked --release -p ma2a-app --target %s\n' "$target"
  cargo build --locked --release -p ma2a-app --target "$target"
} >"$output/package.log" 2>&1
package_exit=$?
case "$target" in
  aarch64-unknown-linux-gnu)
    smoke_cmd=(qemu-aarch64 "target/$target/release/ma2a" --version)
    ;;
  *-pc-windows-msvc)
    smoke_cmd=("target/$target/release/ma2a.exe" --version)
    ;;
  *)
    smoke_cmd=("target/$target/release/ma2a" --version)
    ;;
esac
{
  printf '$ uname -m\n%s\n' "$host_arch"
  printf '$ %s\n' "${smoke_cmd[*]}"
  "${smoke_cmd[@]}"
} >"$output/smoke.log" 2>&1
smoke_exit=$?
set -e

printf 'target=%s\nhost_arch=%s\ncompile_exit=%s\npackage_exit=%s\nsmoke_exit=%s\n' \
  "$target" "$host_arch" "$compile_exit" "$package_exit" "$smoke_exit" >"$output/results.txt"
cat "$output/results.txt"
