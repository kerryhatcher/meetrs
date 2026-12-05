# Releasing meetrs

Releases are automated. Do not edit `version` in `Cargo.toml` or
`CHANGELOG.md` by hand.

## How a release happens

1. Every merge to `main` runs `release-plz.yml`. Its `release-pr` job opens or
   updates a release pull request that bumps the version and the changelog
   from the Conventional Commits since the last tag. `feat` gives a minor bump,
   `fix` a patch bump, and `!` a breaking bump (minor while meetrs is `0.x`).
2. Review and merge the release pull request.
3. The `release` job then publishes the crate to crates.io with Trusted
   Publishing (OIDC, no stored token), pushes the `vX.Y.Z` tag and creates a
   **draft** GitHub release.
4. The tag starts `release.yml` (dist). It builds the Linux archive with
   `cargo-auditable`, the shell installer and checksums. `release-sbom.yml`
   adds the CycloneDX SBOM, its checksum and a provenance attestation. Then
   dist attests its own files, uploads them to the draft and publishes it.

If dist's `host` job starts before release-plz has created the draft, the
upload fails. Rerun the `Release` workflow for that tag.

macOS has no release archive: system-audio capture needs the signed `.app`
bundle, so macOS users install from source with `just install`.

## Verify a release

```sh
tag=vX.Y.Z
gh release download "$tag" --repo kerryhatcher/meetrs
sha256sum -c sha256.sum --ignore-missing
sha256sum -c SBOM-SHA256SUMS
gh attestation verify meetrs-x86_64-unknown-linux-gnu.tar.xz --repo kerryhatcher/meetrs
gh attestation verify meetrs-x86_64-unknown-linux-gnu.cdx.json --repo kerryhatcher/meetrs
```

The binary carries its dependency list (`cargo-auditable`), so
`cargo audit bin meetrs` checks an installed copy against RustSec.

## One-time setup

These live in GitHub and crates.io settings, not in the repository.

1. **First publish.** Trusted Publishing can be configured only for a crate
   that exists, so publish the first version by hand: `cargo publish --locked`.
2. **`release` environment.** In the repository settings, open
   **Environments**, create `release`, and allow deployments from `main` and
   from tags matching `v*` (dist runs on the tag). Add required reviewers if
   you want a manual gate.
3. **Trusted Publishing.** On crates.io, open the crate's **Settings →
   Trusted Publishing** and add GitHub: owner `kerryhatcher`, repository
   `meetrs`, workflow `release-plz.yml`, environment `release`.
4. **GitHub App.** Create an App with read and write access to **Contents**
   and **Pull requests**, install it on the repository, then add its client ID
   as the `RELEASE_APP_CLIENT_ID` variable and a private key as the
   `RELEASE_APP_PRIVATE_KEY` secret. Pull requests and tags made with the
   default `GITHUB_TOKEN` do not start other workflows, so without the App
   there is no release pull request CI and the tag does not start dist.
5. **Merge settings.** Allow squash merges only, with the pull request title
   as the commit title and a blank body. `pr-title.yml` checks the title.
6. **Rulesets.**
   - `main`: require a pull request with one review and Code Owner review, require the
     `ci-success` and `pr-title` checks plus the `security` jobs, block force
     pushes and deletion.
   - Tags `v*`: restrict creation, update and deletion to the release GitHub
     App.
7. **Security settings.** Turn on private vulnerability reporting, secret
   scanning with push protection, and code scanning (for the Trivy and
   bessemer SARIF uploads).
