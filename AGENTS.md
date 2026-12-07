# Agent instructions for meetrs

meetrs follows the [rusty-dev](https://github.com/kerryhatcher/rusty-dev)
standards. Run `bessemer` to see the gaps.

## Before you report a task as complete

- Run `just ci`. At a minimum, run `just fmt lint doc test`.
- The macOS-only code (`crates/meetrs-core/src/capture/macos.rs`, `crates/meetrs-core/src/tcc.rs`) does not compile
  on Linux, so local checks do not cover it. The macOS CI job does.

## Code rules

- Never `unwrap` or `expect` on external or untrusted input: config files,
  session JSON, audio files, network responses, environment variables. Return
  an `anyhow` error with context.
- Use `#[expect(lint, reason = "...")]` for a lint exception. Never use a bare
  `#[allow]`.
- `unsafe_code` is `deny`. `unsafe` is allowed only in the FFI modules that
  carry `#[expect(unsafe_code, reason = "...")]`: `lock`, `tcc` and
  `capture::macos`. Every `unsafe` block needs a `// SAFETY:` comment.
- Never call `std::env::set_var` or `remove_var` in tests. Pass the value in,
  or set it on a child `Command`.
- Write a failing regression test before you fix a bug, and put both in the
  same commit or PR.
- The realtime audio callback must not allocate, lock, do I/O or panic.

## Toolchain and MSRV

- Edition 2024. The toolchain is pinned in `rust-toolchain.toml`.
- The MSRV is `rust-version` in `Cargo.toml`. Bump it only in its own PR
  (`chore: bump MSRV to X.Y`), together with the CI `msrv` job.
- Vulkan (`vulkan`) is enabled by default on Linux (and Metal on macOS).
  `--features cuda` adds NVIDIA CUDA support (requires the CUDA SDK; `just`
  auto-detects it locally).

## Commits and releases

- Conventional Commits: `feat:`, `fix:`, `docs:`, `chore:`, `ci:`,
  `refactor:`, `test:`, `build:`, `perf:`, `style:`. Use `!` for breaking
  changes (`feat!:`).
- release-plz owns `version` in `Cargo.toml` and `CHANGELOG.md`. Never edit
  them by hand.
