# Contributing and Handbook Maintenance

This chapter summarizes Arona's contribution rules (maintained in `CONTRIBUTING.md` at the repository root) and explains how to maintain the bilingual Arona Book.

## Contribution Rules

### Language and Branches

- Write documentation, commit messages, and code comments in English; keep technical terms in their standard form.
- Develop on a non-`main` branch and merge into `main` with a linear history.

### Commit Messages

Write every commit subject in English, in the imperative mood, starting with a capitalized verb and without a trailing period:

```text
Add the Arona code review skill
Fix interrupt starvation from repeated timer rearming
```

- Add a blank line and body only when explaining context that the diff cannot convey.
- Optimization commits must record before-and-after measurements for all relevant performance cases in the body, one line per case:

```text
perf <testcase> <before> to <after> <U/D>
```

Use `U` for an improvement and `D` for a regression, keeping the metric and unit identical.
Agent tools must not add themselves as co-authors without explicit user authorization.

### Tests, Comments, and Licensing

- Place host integration tests in the crate's `tests/` directory matching its source layout, and bare-metal scenarios in `testkit/` or `arch/tests/`.
- Test user-observable behavior, boundaries, and error paths (checking both error codes and post-failure resource state). Do not add regression tests or fake hardware backends.
- Follow the SPDX header (`// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later`), comment markers, and directory-specific `unsafe`/`cfg` rules detailed in [Code Checks and Style](checks.md).

## Bilingual Handbook Maintenance

The Arona Book is maintained in two parallel editions:

| Language | Configuration | Source Directory | Output Directory |
|---|---|---|---|
| English | `book/book.toml` | `book/src/` | `target/book/html/` |
| Chinese | `book/zh/book.toml` | `book/zh/src/` | `target/book-zh/html/` (copied to `target/book/html/zh/`) |

### Keeping Both Editions in Sync

- **Matching structure**: `book/src/SUMMARY.md` and `book/zh/src/SUMMARY.md` must list the exact same chapter paths in the same order.
- **Parallel sections**: When adding or rewriting a chapter, update both `book/src/...` and `book/zh/src/...` with matching headings and technical accuracy.
- **Valid relative links**: Only link to pages that exist in `SUMMARY.md`, using relative paths (for example, `[xtask Command Reference](../tools/xtask.md)`).
- **Accurate technical facts**: Verify commands, flags, file paths, and lint rules against `xtask/src/`, `Cargo.toml`, and `.github/workflows/` rather than relying on memory.

### Tooling, Build, and Deployment

The CI handbook action (`.github/actions/book-tools/action.yml`) uses `mdbook` `0.4.51`, `mdbook-admonish` `1.20.0`, `mdbook-pdf` `0.1.11`, and `mdbook-pdf-outline` `0.1.6`.

Build and preview locally with `xtask`:

```sh
cargo xtask book
cargo xtask book serve --open
cargo xtask book serve --zh --open
```

- `cargo xtask book` builds the English book into `target/book/html/`, builds the Chinese book into `target/book-zh/html/`, and copies the Chinese output into `target/book/html/zh/`.
- `.github/workflows/ci.yml` runs `cargo xtask book` on every pull request and push to `main`.
- `.github/workflows/book.yml` deploys `target/book/html` (both English and `/zh/`) to GitHub Pages whenever `book/**`, `CONTRIBUTING.md`, or the book workflow files change on `main`.
