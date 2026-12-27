#!/usr/bin/env bash
# Runs before every commit (via .githooks/pre-commit). Prints file names only,
# never the matching text, so a caught secret isn't echoed to the terminal.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

fail() { echo "BLOCKED: $1" >&2; exit 1; }

# --- 1. Files that must never be committed
bad_files=$(git diff --cached --name-only --diff-filter=d |
  grep -E '(^|/)\.env($|\.)|\.(db|sqlite3?|log|gguf|pem|key)$|^(target|data|results|models)/' |
  grep -vx '.env.example' || true)
[ -z "$bad_files" ] || fail "these files should not be committed: $bad_files"

# --- 2. Private details in the added lines
added() { git diff --cached --unified=0 --diff-filter=d -- "$1" | grep -E '^\+' | grep -vE '^\+\+\+ ' || true; }
while IFS= read -r file; do
  [ -n "$file" ] || continue
  text=$(added "$file")
  check() { ! grep -qE -- "$2" <<<"$text" || fail "$1 in $file"; }
  check "something like a bot token" '[0-9]{8,10}:[A-Za-z0-9_-]{30,}'
  check "a home directory path" '/(Users|home)/[A-Za-z0-9]'
  # Loopback and "any" addresses are not private.
  if [ "$file" != Cargo.lock ]; then
    ips=$(grep -oE '\b([0-9]{1,3}\.){3}[0-9]{1,3}\b' <<<"$text" | grep -vxE '127\.0\.0\.1|0\.0\.0\.0' || true)
    [ -z "$ips" ] || fail "an IP address in $file"
  fi
  for private in "$(id -un)" "$(hostname -s)"; do
    ! grep -qiwF -- "$private" <<<"$text" || fail "this machine's username or hostname in $file"
  done
  # Compare against the real values in .env without ever printing them.
  if [ -f .env ]; then
    while IFS='=' read -r key value; do
      case "$key" in TELEGRAM_*) ;; *) continue ;; esac
      value=${value%\"}; value=${value#\"}
      [ "${#value}" -ge 6 ] && [ "$value" != replace-me ] || continue
      ! grep -qF -- "$value" <<<"$text" || fail "the real $key in $file"
    done < .env
  fi
done < <(git diff --cached --name-only --diff-filter=d)

# --- 3. Secret scanner
command -v gitleaks >/dev/null || fail "gitleaks is not installed"
gitleaks git --staged --redact --no-banner --log-level error . || fail "gitleaks found a secret"

# --- 4. Code quality
cargo fmt --check
cargo clippy --quiet --all-targets -- -D warnings
cargo test --quiet
echo "All checks passed."
