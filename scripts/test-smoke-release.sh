#!/usr/bin/env bash
# Checks scripts/smoke-release.sh when invoked outside the repository root and verifies that
# cleanup invokes stop for a Windows binary that lacks POSIX execute bits.
set -euo pipefail

script_dir=$(cd "$(dirname "$0")" && pwd)
smoke="$script_dir/smoke-release.sh"
temporary=$(mktemp -d)
trap 'rm -rf "$temporary"' EXIT

# 1. Running smoke-release.sh from another working directory must still find
# extract-runtime-references.pl next to the script.
mkdir -p "$temporary/unix-stage/ma2a-stub" "$temporary/stub-bin" "$temporary/elsewhere"
cat > "$temporary/unix-stage/ma2a-stub/ma2a" <<'SH'
#!/bin/sh
case "$*" in
  *--version*)
    printf 'ma2a 0.1.0-stub\n'
    ;;
  *"status --json"*)
    printf '{"result":{"payload":{"endpoint":{"online":true},"spaces":[]}}}\n'
    ;;
  *"space create release-smoke --json"*)
    printf '{"result":{"payload":{"space_id":"space-1"}}}\n'
    ;;
  *"ui start --json"*)
    printf '{"url":"http://127.0.0.1:41999"}\n'
    ;;
  *)
    ;;
esac
SH
chmod +x "$temporary/unix-stage/ma2a-stub/ma2a"
unix_archive="$temporary/ma2a-app-x86_64-unknown-linux-gnu.tar.xz"
tar -cJf "$unix_archive" -C "$temporary/unix-stage" ma2a-stub

cat > "$temporary/stub-bin/curl" <<'SH'
#!/bin/sh
set -eu
out=""
write_out=""
cookie=""
cookie_jar=""
method="GET"
url=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --output) out=$2; shift 2 ;;
    --write-out) write_out=$2; shift 2 ;;
    --cookie) cookie=$2; shift 2 ;;
    --cookie-jar) cookie_jar=$2; shift 2 ;;
    --request) method=$2; shift 2 ;;
    --header|--config|--data-binary) shift 2 ;;
    --silent|--show-error) shift ;;
    *) url=$1; shift ;;
  esac
done

state_file="${STUB_CURL_STATE:?}"
code=500
ctype="application/octet-stream"
case "$url" in
  */api/v1/web/auth/login)
    body=$(cat)
    if printf '%s' "$body" | grep -Fq 'ma2a-release-smoke-password'; then
      code=200
      ctype="application/json"
      printf '{"csrf_token":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}\n' > "$out"
      [ -n "$cookie_jar" ] && printf 'session=valid\n' > "$cookie_jar"
      printf 'active\n' > "$state_file"
    else
      code=401
    fi
    ;;
  */login)
    code=200
    ctype="text/html; charset=utf-8"
    printf '<!doctype html><script src="/app.js"></script>\n' > "$out"
    ;;
  */app.js)
    code=200
    ctype="text/javascript; charset=utf-8"
    printf 'fetch("/api/v1/snapshot");\n' > "$out"
    ;;
  */api/v1/web/auth/logout)
    if [ "$method" = "POST" ]; then
      code=204
      [ -n "$cookie_jar" ] && printf 'session=revoked\n' > "$cookie_jar"
      printf 'revoked\n' > "$state_file"
    fi
    ;;
  */api/v1/snapshot)
    if [ -n "$cookie" ] && [ -f "$state_file" ] && grep -Fqx 'active' "$state_file"; then
      code=200
      ctype="application/json"
      printf '{"endpoint":{"id":"ep-1"},"spaces":[{"id":"space-1"}]}\n' > "$out"
    else
      code=401
    fi
    ;;
esac

case "$write_out" in
  *'%{content_type}'*) printf '%s\t%s' "$code" "$ctype" ;;
  *) printf '%s' "$code" ;;
esac
SH
chmod +x "$temporary/stub-bin/curl"

(
  cd "$temporary/elsewhere"
  STUB_CURL_STATE="$temporary/curl-state" PATH="$temporary/stub-bin:$PATH" \
    "$smoke" "$unix_archive" x86_64-unknown-linux-gnu >/dev/null
)

# 2. Cleanup must still invoke stop for a Windows binary that lacks POSIX +x.
mkdir -p "$temporary/win-stage/ma2a-stub"
printf 'not-executable-placeholder\n' > "$temporary/win-stage/ma2a-stub/ma2a.exe"
chmod 644 "$temporary/win-stage/ma2a-stub/ma2a.exe"
win_archive="$temporary/ma2a-app-x86_64-pc-windows-msvc.zip"
(cd "$temporary/win-stage" && zip -q -r "$win_archive" ma2a-stub)

trace="$temporary/win-cleanup.trace"
(
  cd "$temporary/elsewhere"
  BASH_XTRACEFD=3 bash -x "$smoke" "$win_archive" x86_64-pc-windows-msvc 3>"$trace" >/dev/null 2>&1 || true
)
if ! grep -Eq 'ma2a\.exe --state-dir .* stop' "$trace"; then
  printf 'cleanup skipped stop for a non-executable Windows binary\n' >&2
  exit 1
fi

printf 'smoke-release.sh checks passed\n'
