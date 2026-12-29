## Code formatting

Use `cargo +nightly-2026-12-15 fmt` for code formatting: CI pins that nightly (see `.github/workflows/ci.yml`), because newer nightlies fail to compile `poem` (E0477). Use the same toolchain for clippy and tests, and move all three forward together.

## Code style

### Generic bounds

Place generic bounds in `where` clauses rather than inline.

### Imports

- Use `crate::` instead of `super::` in non-test code. `use super::*` is acceptable in `#[cfg(test)]` modules.
- Declare imports at the top with `use` so the body uses short names. Avoid long inline paths.

### Comments

Do not use decorative divider comments (e.g. `// ── Section name ───────`). If a file needs clearer structure, split it into separate modules or files instead.

### Panic messages

`panic!()`, `unreachable!()`, `debug_assert!()`, and `assert!()` must always include a descriptive message string.

### Error handling

- Prefer `Result` over panics.
- Use `thiserror` for custom error types.

### Clippy

Run `cargo +nightly-2026-12-15 clippy --all-features --all-targets -- -D warnings` (as CI does) and fix all warnings before committing. An error inside `poem` with a newer nightly is the toolchain regression above, not your change.

### Documentation

- Public items should have doc comments.
- Use `//!` for module-level documentation, `///` for item documentation.
- Store connector submissions, review materials, test credentials, and other non-public submission documents under `docs/internal/`.
- Never commit or publish files under `docs/internal/`; the directory is intentionally excluded by `.gitignore`.

## Commit messages

Follow Conventional Commits: `<type>(<scope>): <description>`

Types: feat, fix, docs, style, refactor, test, chore
