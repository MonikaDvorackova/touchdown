# Contributing

Thank you for helping. Small, focused pull requests are easiest to review. For a larger change, open an issue first so nobody works in vain.

## Your first change

1. Pick a [good first issue](https://github.com/deepvariance/touchdown/issues?q=is%3Aissue+is%3Aopen+label%3A%22good+first+issue%22). Each one says what should happen and when it is done.
2. Leave a comment, so nobody does the same work twice. Take at most two at a time, so that others find something too. There are no bounties.
3. Open the pull request early if you are stuck, and ask there.

While you work, `cargo test -p touchdown-brain` runs only the tests of one part and is much faster than all of them. Everybody whose change is merged is named in the changelog.

No Rust? [Trying Touchdown on your system](https://github.com/deepvariance/touchdown/issues?q=is%3Aissue+is%3Aopen+label%3A%22help+wanted%22) and telling us what went wrong helps just as much.

You may use a coding agent. Read and understand every line before you send it, and run the tests yourself.

## Set up

You need [Rust](https://rustup.rs) 1.88 or newer and git. On Linux, also install `bubblewrap`.

```sh
cargo build
cargo test --workspace
cargo run -- doctor
```

Tests use a fake model server. They need no key and cost nothing.

## Before you open a pull request

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
node --test packaging/*.test.mjs   # only if you changed packaging/
```

- Add a test for what you change.
- Update the docs and the "Unreleased" part of [CHANGELOG.md](CHANGELOG.md) when users will notice it.
- Read [AGENTS.md](AGENTS.md) for the rules of this code and [docs/architecture.md](docs/architecture.md) for how it fits together.
- Changes to `safety.rs`, `sandbox.rs`, `redact.rs` or `trust.rs` need a test that shows the attack being stopped.
- New dependencies need a reason, and a licence that fits Apache 2.0.

## Benchmarks

Results from other computers, models and tasks are very welcome, also when Touchdown loses. Say which versions, model and number of runs you used. A new task is a folder in `bench/tasks` with `goal.txt`, `project/` (its tests must fail) and `solution/` (its tests must pass).

Making a release is described in [docs/releasing.md](docs/releasing.md).

## Licence

Contributions are accepted under the [Apache License 2.0](LICENSE).
