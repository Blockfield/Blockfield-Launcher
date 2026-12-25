# Blockfield Launcher

## After every Rust change

Covers the root workspace and `native/app/`; fix before claiming done:

```sh
cargo fmt --all
cargo fmt --manifest-path native/app/Cargo.toml --all
just clippy
```

## Native tests

Run `just native-test --test <name>` while iterating and the full `just native-test` once before pushing. Never use `--release` for tests or Clippy; build `--release` only to check the shipped binary, its performance or its packaging. `just` queues heavy Cargo commands across worktrees and caps them at 4 jobs; use a long timeout, because a queued command waits for its turn. With `sccache` installed (`brew install sccache`), `just` also reuses crates compiled in other worktrees; plain `cargo` does not.
