#!/usr/bin/env bash
# Lightweight architecture, layout, and naming guard.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"

fail=0
err() {
  printf 'arch-check: %s\n' "$1" >&2
  fail=1
}

# 1. Universal: ban vague ensure_* / normalize_* function prefixes.
while IFS= read -r match; do
  err "${match} — avoid ensure_*/normalize_*; use is_*/can_* (bool), require_*/verify_*/check_* (Result), load_*, find_or_create_*/upsert_*, or parse/TryFrom"
done < <(grep -rnE '^[[:space:]]*(pub(\([^)]*\))?[[:space:]]+)?(const[[:space:]]+)?(async[[:space:]]+)?fn[[:space:]]+(ensure|normalize)_[A-Za-z0-9_]*\b' --include='*.rs' src macros/src || true)

# 2. Crate dependency direction: proc-macro crate must not depend on runtime crates.
if grep -Eq '^[[:space:]]*(accelerator|tokio|moka|redis|opentelemetry)[[:space:]]*=' macros/Cargo.toml; then
  err "macros/Cargo.toml must not depend on runtime crates (accelerator, tokio, moka, redis, opentelemetry)"
fi

# 3. Allowed top-level subdirectories under src/ (keep runtime modules flat).
while IFS= read -r dir; do
  name=$(basename "$dir")
  if [ "$name" != "bin" ]; then
    err "unexpected subdirectory under src/: ${dir} (only src/bin is allowed)"
  fi
done < <(find src -mindepth 1 -maxdepth 1 -type d || true)

# 4. Core error enum placement: Error enums belong in src/error.rs (or src/telemetry.rs for optional OTLP init errors).
while IFS= read -r match; do
  file=${match%%:*}
  if [ "$file" != "src/error.rs" ] && [ "$file" != "src/telemetry.rs" ]; then
    err "${match} — define error enums in src/error.rs (or src/telemetry.rs for optional OTLP)"
  fi
done < <(grep -rnE '^[[:space:]]*pub[[:space:]]+enum[[:space:]]+[A-Za-z0-9_]*Error\b' --include='*.rs' src || true)

exit "$fail"
