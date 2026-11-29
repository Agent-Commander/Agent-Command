# CI and test hygiene audit

## 2026-11-29: v0.3 tests and `test.yml`

Scope: the 161 test functions added between `6f8d1ed` (PR #33) and `2e89590` (PR #43), plus `.github/workflows/test.yml`.

Result: no bloat found. Tests, sources and the workflow are unchanged.

### `test.yml` build step

`cargo test --locked --all-targets` already builds `target/debug/agent-command`, because `tests/cli.rs` and `tests/subscription_profiles.rs` read `CARGO_BIN_EXE_agent-command`. On Linux the `cargo build --locked --bin agent-command` step that follows finishes in 0.07 s and leaves the binary's timestamp unchanged.

The step is kept. It costs about a second of step overhead, and it names the artifact that the outside-checkout `--version`/`--help`/`--snapshot` smoke check copies, so that check keeps working if the integration tests ever stop using the binary.

`cargo clippy` produces check metadata and `cargo test` produces codegen output, so they share no build work and cannot be merged.

### Test sweep

| Check | Finding |
| --- | --- |
| Tests that cannot fail | None. Every new test asserts, unwraps or panics on a deadline. |
| Tests that assert a deleted feature is gone | None. |
| Tests that mirror implementation | None. The `include_str!` checks on `README.md` and `theme.toml` pin shipped content to code. |
| Fixed sleeps | Poll loops in `bridge.rs`, `mcp.rs` and `lib.rs` wait against a deadline. The 200 ms + 300 ms window in `dropping_the_app_cancels_every_running_specialist` and `SNOOZE_POLL * 3` in the snooze test prove that something does not happen, which needs a fixed window. The 25 ms producer delay in `wake_queue_delivers_background_results_reactively` passes in either order. |
| Test-only production code | None. Test doubles such as the `control.rs` scripted runner live in `#[cfg(test)]` modules. |
| Recurring failures | `7361ac2` and `d706709` fixed races on shared temp roots and polling. Every remaining temp root keyed by process id has a unique prefix or fixture name, and `usage::tests::Fixture` uses `fs::create_dir`, so a duplicated name fails at once. `d49ff5b` was a new Rust 1.100 lint that the existing `-D warnings` gate caught. |

Local gates on Rust 1.100.1: `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings` and `cargo test --locked --all-targets` all pass (621 tests).
