# Blockfield Launcher

## After every Rust change

Run both in the root workspace and in `native/app/`, fix before claiming done:

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --manifest-path native/app/Cargo.toml --all
cargo clippy --manifest-path native/app/Cargo.toml --all-targets -- -D warnings
```

## Native tests

Run `CARGO_BUILD_JOBS=4 just native-test --test <name>` while iterating and the full `CARGO_BUILD_JOBS=4 just native-test` once before pushing. Never use `--release` for tests or Clippy; build `--release` only to check the shipped binary, its performance or its packaging.
