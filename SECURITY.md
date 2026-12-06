# Security policy

## Supported versions

| Version | Supported |
|---------|-----------|
| Latest release on crates.io | Yes |
| Older releases | No. Upgrade to the latest release. |

## Report a vulnerability

Do not open a public issue for a security problem.

1. Use GitHub private vulnerability reporting:
   [Report a vulnerability](https://github.com/kerryhatcher/meetrs/security/advisories/new).
2. If that page is not available, open an issue titled
   `Security contact request`. Do not put details in it. The maintainer
   replies with a private way to send the report.

## What to expect

| Step | Time |
|------|------|
| We confirm that we received the report | In 3 business days or less |
| We do the first severity assessment | In 7 business days or less |
| We publish a fix, or give a mitigation plan with dates | In 30 days or less |

## Scope

meetrs records audio and handles meeting content, so these are in scope:

- Recordings, transcripts or the SQLite index written somewhere other than
  `~/.meetrs`, or readable by other local users.
- R2 credentials leaked to logs, transcripts, crash output or the wrong host.
- Uploads that go to a host other than the configured R2 endpoint, or that
  skip TLS verification.
- A model download that is not checked against its SHA-256 before use.
- Memory-safety bugs in the `unsafe` FFI code (`src/capture/macos.rs`,
  `src/tcc.rs`, `src/lock.rs`).
- A crafted config file, session directory or audio file that causes code
  execution, or a panic in place of an error.

Out of scope: the content of meetings you choose to record, and bugs in
whisper.cpp, PipeWire or Core Audio themselves (report those upstream).

## Disclosure process

1. We confirm the problem and develop a fix in a private fork.
2. We publish a fixed release.
3. We publish a GitHub Security Advisory and request a CVE.
4. We submit a RustSec advisory to
   [rustsec/advisory-db](https://github.com/rustsec/advisory-db).
5. If the problem is severe, we yank the affected versions on crates.io.

We credit reporters in the advisory unless they ask us not to.
