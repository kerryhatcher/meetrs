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

`cargo vet` rewrites `config.toml`, so keep notes here, not in that file.
