# Supply-chain audits (cargo vet)

`cargo vet --locked` runs in CI. It passes when every dependency is covered by
an audit (ours in `audits.toml`, or one imported from Google, Mozilla, ISRG or
the Bytecode Alliance) or by an exemption in `config.toml`.

The exemptions are the baseline from `cargo vet init` on 2026-12-05: every
dependency that no imported audit covered at that point. They are not
reviews. Replace them with audits over time (`cargo vet suggest`), and review
a new dependency or version with `cargo vet diff` / `cargo vet certify`
instead of adding another exemption. Revisit the list by 2027-06-05.

Also exempted on 2026-12-05, at `safe-to-run` (test-only): `insta` and its
dependencies `console`, `encode_unicode` and `similar`, added for snapshot
tests.

`toml_edit` `0.25.21+spec-1.1.0` was audited at `safe-to-deploy` in `audits.toml`
when `config::save` promoted it from a test-only dependency to a runtime
dependency of `meetrs-core`.

`meetrs-gui` is an unshipped workspace member (`publish = false`,
`dist = false`) whose `iced` dependency graph is excluded from vetting via
`[policy.meetrs-gui]` (`criteria = []`, `dev-criteria = []`). Raise
`[policy.meetrs-gui]` to `safe-to-deploy` and audit or baseline its GUI
dependencies before shipping `meetrs-gui`.

`futures-channel`, `futures-io`, `futures-macro` and `futures-sink` `0.3.34`
are exempted at `safe-to-deploy` (revisit by 2027-06-05) because Cargo
workspace feature unification with `meetrs-gui` (`iced`) activates optional
`futures-util` features on the `wasm32`-only
`rusqlite -> sqlite-wasm-rs -> js-sys -> futures-util` path in `meetrs-core`.

`cargo vet` rewrites `config.toml`, so keep notes here, not in that file.
