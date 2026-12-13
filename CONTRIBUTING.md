# Contributing to starwatch

Thanks for taking a look. Bug reports, questions and pull requests are all welcome.

## Before you start

- For a bug, include the crate version, your platform, and a minimal reproduction.
- For a larger change, open an issue first so we can agree on the shape before you write code.

## Development

The crate is a normal Cargo package. From this directory:

```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

The `kqueue` tests run on macOS only, Windows has its own integration tests, and the polling fallback is covered by unit tests on Unix. If you touch process reaping, add a `Child::wait` call to the test and confirm which side collects the status on each platform.

When the crate is checked out inside a larger workspace, the same commands still work from the crate directory.

## Pull requests

- Keep the change focused, and add a test for any behavior you change.
- Update the docs when the public API changes.
- By submitting a pull request you agree to license your contribution under `MIT OR Apache-2.0`, the same terms as the crate.
