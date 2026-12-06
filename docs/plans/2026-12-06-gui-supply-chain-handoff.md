# Handoff: `cargo vet` and `bessemer` failures after adding meetrs-gui

Date: 2026-12-06. Branch: `kudzu`. Status: **both gates fail. The owner must
choose an option for each before anyone edits them.**

## Context

Four commits on `kudzu`, on top of `main` (595798f):

| Commit | What |
|---|---|
| `18b97cc` feat(capture) | `[audio]` config (`input_device`, `system_audio`), `config::save` via `toml_edit` |
| `1104149` refactor(session) | recording lifecycle moved from `cli.rs` to `session.rs` |
| `8b64cc4` fix(transcribe) | skip a leg that is digital silence |
| `27e1e5c` feat(gui) | `meetrs-gui` (iced 0.14, `gui` feature), CI/justfile build with `gui` |

These pass: `just fmt lint doc test audit deny trivy zizmor msrv`. These fail:
`just vet` and `just bessemer`, so `just ci` fails.

**Do not change either gate without the owner's sign-off.** An attempt to add a
`bessemer.toml` exemption was blocked by the permission system as a change to
oversight tooling. Both gates are policy decisions, not code fixes.

## 1. `cargo vet`: 229 crates are not covered

`cargo vet --locked` lists 229 `missing ["safe-to-deploy"]` entries.
`Cargo.lock` grew from 354 to 579 packages.

### What is in the list

- **`toml_edit` 0.25.21 is not a GUI crate.** It was already in the lock, but
  only as a test dependency, exempted at `safe-to-run`
  (`supply-chain/config.toml`). `config::save` now makes it a runtime
  dependency of every build, so it needs `safe-to-deploy`. This gap starts at
  `18b97cc`, before the GUI commit.
- **`tempfile` 3.27.0** is exempted for tests only. It now reaches runtime
  through `iced_winit → mundy → zbus → uds_windows`, which is GUI-only.
- **Everything else comes in through `iced` (the `gui` feature)**: winit,
  wayland-*, x11rb, smithay-*, zbus and the async-* stack, cosmic-text, swash,
  skrifa and other font crates, tiny-skia, objc2-* (macOS), and windows-*, ndk,
  jni and android-* (targets meetrs never builds).
- **cargo vet checks every target**, so Windows and Android crates count even
  though meetrs ships only for Linux and macOS (`deny.toml [graph] targets`).
- **Some crates are a second version of one that is already exempt** (`objc2`,
  `block2`, `calloop`, `read-fonts`, `skrifa`, `jni-sys`, and others).

Full list: `cargo vet --locked 2>&1 | grep missing`.

### Tooling problem

`cargo vet suggest --locked` (cargo-vet 0.10.3) **panics**:
`called Option::unwrap() on a None value at src/storage.rs:837:40`. There are
therefore no review-size estimates yet. Try `cargo vet regenerate imports`
first, or a newer cargo-vet, before planning reviews.

### Options

`supply-chain/README.md` sets the policy: the exemptions are a baseline from
`cargo vet init` on 2026-12-05. New dependencies are reviewed with
`cargo vet diff` / `cargo vet certify`, not exempted.

- **A. Review everything.** This follows the policy. It is impractical for 229
  crates, many of them large (winit, wayland-protocols, zbus, x11rb).
- **B. Second dated baseline.** Exempt the GUI-only crates at `safe-to-deploy`
  with a revisit date, and record it in `supply-chain/README.md` as the
  2026-12-05 baseline was. This is fast, but it is a policy exception.
- **C. Shrink the graph first, then A or B for the rest.** Candidates to
  measure, not yet measured:
  - drop iced's `linux-theme-detection` feature (pulls `mundy → zbus` and the
    async-* stack);
  - drop `x11` or `wayland` if one is enough;
  - replace `smol` with another way to drive the 50 ms tick.
  Measure each with `cargo tree -e normal --features gui --target all | wc -l`
  before and after, and check the GUI still runs on X11 and Wayland.
- **D. Build the GUI elsewhere.** Move `meetrs-gui` to its own crate or
  workspace member with its own vet scope. This is a larger structural change.

### Recommendation

1. Fix `toml_edit` on its own, whatever happens to the GUI. Review it with
   `cargo vet certify toml_edit 0.25.21+spec-1.1.0`, or check for an imported
   audit of a nearby version (`cargo vet diff`). Then move it from `safe-to-run`
   to `safe-to-deploy`.
2. Do C. Report the crate count it saves.
3. Ask the owner to choose between A and B for what remains. If B: add the
   exemptions, add a dated note in `supply-chain/README.md` (GUI baseline,
   revisit date, reason), and leave `config.toml` to the tool (it rewrites the
   file).

### Done when

`just vet` passes, and `supply-chain/README.md` explains every new exemption.

## 2. `bessemer`: `gui/code-signing` fails

```
✗ error gui/code-signing
    No workflow signs the application
```

### Why

bessemer 0.1.0 detects the project type from dependencies. Any of `tauri`,
`iced`, `eframe`, `egui`, `slint` or `gpui` makes the project `gui`
(`src/project.rs:328`). With `iced` in the manifest, meetrs went from `cli-tui`
to `gui`, which has two effects:

- **It adds `gui/code-signing` (L3).** The rule passes when any workflow text
  contains `codesign`, `signtool`, `notarytool`, `apple_certificate` or
  `trusted-signing` (`src/rules/app_types.rs:123`). No workflow signs today.
  `scripts/sign.sh` signs only locally.
- **It drops the CLI rules** `cli/clap-derive` and `cli/dist`. meetrs stops
  being checked as the CLI it mainly is.

Measured: `bessemer --project-type cli-tui` gives 36 passed, 0 failed, level 3
reached.

`meetrs-gui` is **not shipped**. dist builds default features, and the binary
has `required-features = ["gui"]`. No artifact exists for a signing step to
sign.

### Options

- **A. Pin the type.** Add `project-type = "cli-tui"` to `bessemer.toml` with a
  comment. This keeps the CLI rules and states the truth: the shipped product
  is the CLI/TUI.
- **B. Exempt the rule.** `[exempt] "gui/code-signing" = "<reason>"`. This
  keeps the type as `gui`, so the CLI rules stay off.
- **C. Ship and sign the GUI.** Add `meetrs-gui` to the release (dist features
  or a separate job), and sign and notarize on macOS in `release.yml`. This
  needs an Apple Developer ID certificate and a notarization API key as
  secrets. It also needs a `meetrs-gui` app bundle: TCC consent is keyed to a
  bundle, see `scripts/bundle.sh`. Without one, macOS may refuse system audio
  to `meetrs-gui`.

### Recommendation

Use A now, with a comment saying to revisit when the GUI ships. Use C when
`meetrs-gui` becomes a release artifact; that is also when the macOS bundle
work is due. Get the owner's approval before editing `bessemer.toml`.

### Done when

`just bessemer` reaches level 3 with the CLI rules still evaluated, and
`bessemer.toml` records why.

## Verification after both

```sh
just ci   # fmt lint doc test audit msrv deny trivy zizmor vet geiger bessemer
```

Not covered locally: the macOS code (`src/capture/macos.rs` device listing and
system-audio muting, and the GUI on macOS). It has not been compiled. The macOS
CI jobs are its first build.
