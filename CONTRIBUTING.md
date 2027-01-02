# Contributing

Thanks for helping. Bug reports and ideas are as welcome as code.

## Reporting a bug or asking for something

[Open an issue](https://github.com/mruiz42/nvrlink/issues/new/choose). For a bug, the
template asks for your nvrlink version, your operating system, and your device's model and
firmware. A log helps most. See [DEVELOPMENT.md](DEVELOPMENT.md#logs) for where it is.

Before posting anything, **remove passwords, IP addresses, serial numbers and camera
pictures**. Don't attach `RUST_LOG=trace` logs publicly: they contain login hashes.

Security problems go through a private report instead. See [SECURITY.md](SECURITY.md).

## Changing the code

1. For anything bigger than a small fix, open an issue first so we can agree on the
   approach.
2. Branch from `main` and open a pull request against `main`. Nothing is pushed to `main`
   directly.
3. Before you push, run what CI runs:

   ```bash
   cargo fmt -p nvrlink -p video -p nvrlink-probe -p detect --check
   cargo clippy -p nvrlink -p video -p nvrlink-probe -p detect --no-deps --all-targets -- -D warnings
   cargo test -p nvrlink -p video -p nvrlink-probe -p detect
   cargo test -p bairelay-neolink-core
   ```

4. If you change what users see, update the README and add a line to `CHANGELOG.md`
   under the version marked **unreleased**. If it's something most people would notice,
   also add one short, plain line to `crates/app/whats-new.md`, which the app shows under
   **⚙ Settings → What's new**.

[DEVELOPMENT.md](DEVELOPMENT.md) covers building, the command-line options, and working on
the interface without a recorder.

## Ground rules

- Never commit personal details: real addresses, serials, passwords or footage. Tests and
  screenshots use test clips, public-domain pictures and documentation addresses
  (`192.0.2.x`).
- `crates/bc` is a vendored copy of bairelay-neolink-core. Keep changes there small and
  listed in [NOTICE.md](NOTICE.md).
- By contributing, you agree that your work is licensed under the project's licence,
  [AGPL-3.0-or-later](LICENSE).
