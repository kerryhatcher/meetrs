# Plan: apply rusty-dev standards to meetrs

Source: https://github.com/kerryhatcher/rusty-dev (`skills/rust-dev`, `skills/rust-cli-tui`,
`ci-cd.md`, `supply-chain.md`, `governance.md`, `releases.md`, `msrv.md`, `testing.md`).

meetrs is a **CLI/TUI application** (bin only, no lib) with **required `unsafe`** (Core Audio
FFI in `src/capture/macos.rs`, `src/tcc.rs`, `src/model.rs`, `src/lock.rs`). Platform targets:
Linux (PipeWire) and macOS. Windows is out of scope, so the "Linux/macOS/Windows" test matrix
is cut down to Linux and macOS.

## Already compliant

- Edition 2024, `rust-version` declared, full package metadata, `include` list
- `Cargo.lock` committed, CI uses `--locked` for clippy/test
- Actions pinned to full SHAs, top-level `permissions: contents: read`, `persist-credentials: false`
- `cargo deny`, Trivy (pinned `v0.36.0`, above the compromised range), zizmor, weekly security schedule
- `justfile` exists; Conventional Commits documented in `CLAUDE.md`

## Gaps (ordered by bessemer tier, L1 → L3)

### Phase 1 — L1 Baseline (code quality)

1. **`rust-toolchain.toml`**: pin `channel` (current stable) + `rustfmt`, `clippy`.
   `chore(toolchain): pin rust toolchain`
2. **Lints in `Cargo.toml`**: `[lints.rust] unsafe_code = "deny"` (not `forbid`: FFI needs it)
   and the clippy set (`all`, `pedantic`, `allow_attributes`, `allow_attributes_without_reason`,
   `dbg_macro`, `todo`, `undocumented_unsafe_blocks = "deny"`).
   Land it in steps so each commit stays green:
   - a. add the lint table with `pedantic` and fix or `#[expect(..., reason)]` the findings
     module by module (`style:`/`refactor:` commits per module)
   - b. replace the 8 bare `#[allow]` with `#[expect(..., reason = "...")]`
   - c. put `#[expect(unsafe_code, reason)]` on the 4 FFI modules; add `// SAFETY:` to every
     `unsafe` block
3. **Panics on untrusted input**: audit the ~242 `unwrap`/`expect` calls. Keep invariant ones
   (document them), convert ones on config/JSON/file/network input to `anyhow` errors. Add
   negative tests (truncated config, bad JSON, empty WAV) that assert no `panicked at`.
4. **Bin/lib split**: move logic out of `main.rs` (974 lines) into `src/lib.rs`, keeping
   `main.rs` a thin entry point. This makes doctests, `tests/` integration tests and fuzzing possible.
   `refactor: split crate into lib and thin bin`
5. **Testing**: adopt `cargo-nextest`; add `tests/cli.rs` (`assert_cmd` + `tempfile`) for
   `--search`, `--reindex`, `--compress` on fixture sessions; `proptest` for `chunk.rs`/`vad.rs`
   boundary math and the resampler feed; `insta` for transcript output.
6. **justfile**: add the standard recipes (`fmt`, `fmt-fix`, `lint` with `--all-features --locked`,
   `doc`, `test` with nextest, `audit`, `msrv`, `deny`, `trivy`, `zizmor`, `vet`, `geiger`,
   and `ci` that runs them all). Keep the existing app recipes.
   Note: `--all-features` adds `cuda`, which needs the CUDA SDK. Use `--features vulkan` in
   place of `--all-features` and record that exception in the justfile and in `AGENTS.md`.
7. **`SECURITY.md`**: private vulnerability reporting, response times, supported versions,
   disclosure steps (GHSA → CVE → RustSec → yank).
8. **`AGENTS.md`**: the agent rules from the guide, with `@AGENTS.md` in `CLAUDE.md`.
9. **`.gitignore`**: add `rustc-ice-*.txt`, `**/mutants.out*/`, `lcov.info`,
   `.claude/settings.local.json`.

### Phase 2 — L2 Hardened (supply chain + CI)

10. **`.cargo/config.toml`**: `[registry] global-min-publish-age = "7 days"` (needs Cargo 1.100+,
    which is in line with item 1).
11. **`.github/dependabot.yml`**: cargo + github-actions, weekly, cooldown, grouped minor/patch.
12. **Restructure `ci.yml`**:
    - triggers: add `merge_group` and weekly `schedule`; concurrency should cancel in-progress
      runs only when the ref is not `main`
    - `lint & doc` job: fmt, clippy, `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --locked`
    - `test` matrix (ubuntu, macos), nextest, `fail-fast: false`
    - `msrv` job: `RUSTUP_TOOLCHAIN: "1.89"`, `cargo test --locked`
    - move `cargo audit` into `security.yml`, beside deny/trivy/zizmor
    - `ci-success` aggregator job (`if: always()`, `jq` over `needs`) as the single required check
    - update `actions/checkout` from v4 to the current SHA
13. **`pr-title.yml`**: Conventional Commits regex, `permissions: {}`, title read from `env:`.
    Repository setting: squash-only merges, PR title as the commit title, blank body.
14. **`deny.toml`**: add `[graph] targets` (linux x86_64/aarch64, aarch64-apple-darwin),
    `[advisories] unmaintained = "workspace"`, `unsound = "all"`, `yanked = "deny"`,
    `[bans.std-replacements]`, `[sources.allow-org]`, and a threshold of `0.93`.
15. **MSRV policy**: document it in the README. The guide recommends latest stable or N-2 for
    apps, and 1.89 is old. Bump the MSRV in its own commit (`chore: bump MSRV to X.Y`).
16. **Maturity CI**: add `bessemer.toml` (`target-level = 2`) and `maturity.yml`.

### Phase 3 — L3 Enterprise

17. **`cargo vet`**: `cargo vet init`, imports (google, mozilla, isrg, bytecode-alliance), CI job.
18. **release-plz** with crates.io OIDC Trusted Publishing; `CHANGELOG.md` is generated from then
    on, so do not bump versions by hand (this replaces commits like `75e616d`).
19. **Release artifacts**: `cargo-auditable` builds, `SHA256SUMS`, SBOM, SLSA provenance via
    `actions/attest-build-provenance`. On macOS, the `.app` bundle is the artifact (see
    `rust-cli-tui` packaging).
20. **`CODEOWNERS`** for `.github/workflows/`, `deny.toml`, `supply-chain/`, `SECURITY.md`, and the
    `unsafe` FFI modules. **Rulesets** on `main` and `v*` tags (GitHub UI, not in the repo).
21. **Coverage / mutation** (optional): `cargo llvm-cov nextest`, `cargo mutants --in-diff`.

## bessemer baseline (2026-12-05, `bessemer --target-level 3`)

21 failures, all already covered above, plus `cli/dist` (run `dist init` for release
installers, Phase 3). `cargo/forbid-unsafe` cannot pass, because the FFI needs `unsafe`.
Add `bessemer.toml` with `[exempt] "cargo/forbid-unsafe" = "Core Audio/PipeWire FFI; unsafe is
confined to reviewed modules under unsafe_code = deny"`. If MIT-only stays, also exempt
`cargo/license-dual` and `governance/license-files`, with the reason.

## Decisions (maintainer, 2026-12-05)

- **License**: relicense to `MIT OR Apache-2.0` (sole contributor, so no sign-off needed).
- **TLS**: move `ureq` from `native-tls` to `rustls`; ban `openssl-sys` in `deny.toml`.
- **Windows**: dropped from the test matrix; there is no capture backend for it.
- **Sandboxing**: skipped. A recorder needs the mic, the network and `$HOME`.
- **Phase 3**: in scope. meetrs will be published to crates.io with release binaries.

## Execution notes

- One commit per numbered item (or sub-step), Conventional Commits, signed.
- Run `just ci` after each phase. Run `bessemer --target-level N` to confirm each tier.

## Status (2026-12-05): implemented

All items are done on the `standards` branch. `just ci` passes and
`bessemer` reports level 3 of 3. Differences from the plan:

- **Release targets:** dist builds Linux (`x86_64-unknown-linux-gnu`) only. A
  bare macOS binary cannot get system-audio consent, so macOS keeps the source
  install (`just install`).
- **Lints:** `cast_precision_loss` is allowed crate-wide (audio math);
  `[lints.cargo]` waits for an MSRV of 1.100.
- **heapless advisories:** nine unsound advisories via flacenc are ignored in
  `deny.toml` with reasons, to revisit by 2027-03-05.
- **cargo vet:** 291 baseline exemptions remain (see `supply-chain/README.md`).
- **insta snapshots:** the help text and the generated config template.
- **unwrap/expect:** none left outside tests. Of the ~242, all but 15 were in
  tests; those 15 are now non-panicking (poison recovery, saturating date math).
- **Coverage / mutants:** `just coverage` and `just mutants` exist; no CI gate.

Done with `gh` (PR #7): squash-only merges with the PR title, the `release`
environment (`main` and `v*` tags), a `main` ruleset (PR, one review and Code
Owner review, the `ci-success`, `pr-title` and security checks, no force push
or deletion; admins can bypass for a solo maintainer), a `v*` tag ruleset
(admins only), private vulnerability reporting, and secret scanning with push
protection. CI passes on Linux and macOS, so the macOS-only code is now
linted and tested.

The first manual `cargo publish` is done (0.3.0, 2026-12-05).

crates.io Trusted Publishing is set up (2026-12-06) for `release-plz.yml`
and the `release` environment.

Still to do by the maintainer (see `docs/releasing.md`): the release GitHub
App (its `RELEASE_APP_CLIENT_ID` variable and `RELEASE_APP_PRIVATE_KEY`
secret, and a bypass entry in the `v*` tag ruleset), and turning on code
scanning.
