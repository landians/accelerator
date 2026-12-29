# AGENTS.md

## Architecture & Layout

- Two crates: root `accelerator` (multi-level cache runtime) and `macros/` (`accelerator-macros` proc-macro crate; must not depend on runtime crates).
- Keep runtime modules flat under `src/` (`src/bin/` is the only allowed subdirectory). Core `CacheError` belongs in `src/error.rs` (optional OTLP init errors in `src/telemetry.rs`).
- Prefer static dispatch (generics over `dyn Trait`) and native `fn -> impl Future` traits (no `async_trait`).
- Singleflight deduplication applies to single-key miss loads only; `mget` misses go directly to `MLoader::mload` and must return an entry for every requested key.

## Data & Security

- Diagnostics (`diagnostic_snapshot`, `metrics_snapshot`, `otel_metric_points`) are strictly read-only; expose no mutable runtime admin controls.
- Never log raw cache keys or value payloads.
- Fail fast on invalid config, inputs, or invariants — return explicit `CacheError` rather than silently compensating.

## Verification & Style

- Required gates (all must pass with zero warnings):
  - `./scripts/check-arch.sh`
  - `cargo fmt --all -- --check` and `cargo fmt --manifest-path macros/Cargo.toml -- --check`
  - `cargo clippy --all-targets -- -D warnings` and `cargo clippy --manifest-path macros/Cargo.toml --all-targets -- -D warnings`
  - `cargo test`
- Control flow: keep control flow flat — prefer guard clauses, `let ... else`, and `?` early returns over nested blocks (enforced by `clippy.toml` thresholds).
- Function naming (enforced by `check-arch.sh`): never use `ensure_*` or `normalize_*`. Use `is_*`/`can_*` for pure `bool` predicates, `require_*`/`verify_*`/`check_*` for `Result` guards, `load_*` for load+check, `find_or_create_*`/`upsert_*` for writes, and `parse`/`TryFrom` for sanitizing/type conversion.
- Comments: write in English only; explain *why* (non-obvious invariants, ordering constraints, security boundaries, external quirks) and never narrate *what* obvious code does.
- Testing: assert exact outcomes — never swallow errors, skip on missing dependencies without explicit opt-in, or accept multiple outcomes. Treat failing tests as implementation bugs by default: never weaken or alter test expectations just to make them pass; if a test expectation is genuinely wrong, state the business reason first.

## Reviews

- Report findings first, ordered by severity, with file and line.
