# Blockfield Launcher

## Git workflow

Changes to `main` must go through a pull request. Never push or update `main` directly, including through GitHub APIs.

## After every Rust change

Run both in the root workspace and in `native/app/`, fix before claiming done:

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --manifest-path native/app/Cargo.toml --all
cargo clippy --manifest-path native/app/Cargo.toml --all-targets -- -D warnings
```

## Native tests

Run `just native-test --test <name>` while iterating and the full `just native-test` once before pushing. Never use `--release` for tests or Clippy; build `--release` only to check the shipped binary, its performance or its packaging. `just` queues heavy Cargo commands across worktrees and caps them at 4 jobs; use a long timeout, because a queued command waits for its turn.

## Локализация (RU / UK / EN)

- Любой пользовательский текст и сообщения об ошибках в `native/app/ui/*.slint`, `native/app/src/*.rs` и `core/*/src/*.rs` обязаны идти через `@tr(...)` (Slint с полными переводами `eng` и `ukr` в `native/app/lang/*/LC_MESSAGES/blockfield-native.po`) либо `tr!(ru, uk, en)` / `tr(...)` / `trn(...)` (Rust) по стандарту `COPY-GUIDE.md` и глоссарию `docs/i18n-glossary.json`.
- Не оставляй необёрнутую кириллицу в продакшн-коде (вне тестов, фикстур и логов). Редкие технические строки или протокольные маркеры помечай `// i18n-ignore: <причина>`.
- Перед коммитом обязательно запускай `python3 scripts/check-i18n.py` (а также `just i18n-check` / `just check` / `scripts/quality.py`).
