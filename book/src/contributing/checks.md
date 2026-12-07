# Code Checks and Style

Arona enforces strict automated checks, directory-level trust boundaries, and uniform Rust 2024 formatting and lint rules.

## Automated Checks

Run the two check entry points from the repository root:

```sh
cargo xtask check --host
cargo xtask check --baremetal riscv64
cargo xtask check --baremetal loongarch64
```

- `cargo xtask check --host` runs `cargo fmt --all -- --check`, workspace `clippy` (with `arona-devmgr/host-tests,arona-fs/host-tests`), host `cargo test`, and `cargo doc --no-deps` with `RUSTDOCFLAGS="-D warnings"` for the workspace and `arona-kernel` on both `riscv64gc-unknown-none-elf` and `loongarch64-unknown-none`.
- `cargo xtask check --baremetal <arch>` runs `cargo clippy --locked` across all bare-metal libraries/binaries, `arona-arch` test targets, and user-space component test targets.

## Rust 2024, Module Layout, and Clippy Lints

- **Edition and formatting**: Workspace packages use Rust 2024 (`edition = "2024"` in `Cargo.toml` and `rustfmt.toml`).
- **Module layout**: `clippy::self_named_module_files` is enabled (`"warn"` promoted to error via `-D warnings`). Submodules with children must use the `foo/mod.rs` layout rather than `foo.rs` + `foo/`.
- **Function length and complexity**: `clippy::too_many_lines` (`too-many-lines-threshold = 80` in `clippy.toml`, `--force-warn clippy::too_many_lines` in `xtask check`) and `clippy::cognitive_complexity` (`cognitive-complexity-threshold = 25`) encourage small, focused functions.
- **Safety and private items**: `clippy.toml` sets `check-private-items = true`. Workspace lints deny `unsafe_op_in_unsafe_fn`, `clippy::correctness`, `clippy::missing_safety_doc`, and `clippy::undocumented_unsafe_blocks`, and warn on `elided_lifetimes_in_paths`, `unused_qualifications`, and `clippy::all`.

## Directory-Specific `unsafe` and Conditional Compilation Rules

| Directory / Crate | `unsafe` | `#[cfg]` / `cfg_attr` / `cfg!` |
|---|---|---|
| `abi/` | Forbidden (`#![forbid(unsafe_code)]`) | Forbidden |
| `kernel/src/` | Forbidden (zero `unsafe`) | Forbidden (zero `#[cfg]` / `cfg!`) |
| `kernel/tests/` | Allowed | Forbidden |
| `testkit/` | Forbidden | Forbidden |
| `arch/src/` | Allowed (minimal TCB) | Allowed (target/feature selection) |
| `components/runtime/` | Allowed | Allowed |
| `components/net/lwip/` | Allowed for the C adapter | Allowed for native platform selection |
| Other `components/` | Forbidden | Forbidden |

Keeping `kernel/src/` completely free of `unsafe` and conditional compilation ensures that all privileged resource logic is portable across architectures and relies exclusively on the contracts in [Safety Boundaries](../kernel/safety.md).

## Naming, Comments, and SPDX Headers

- Use `snake_case` for functions and modules, and `UpperCamelCase` for types.
- Write all code, comments, documentation strings, and commit messages in English.
- Doc comments may only use `///` and `//!` (never `/* */`), following rustdoc RFC 1574; every `unsafe` function or trait must include a `# Safety` section, and module docs should describe the module's purpose and exposed capabilities.
- Line comments may only use `//` and must use standardized markers where applicable:
  - `// TODO:` — pending work
  - `// HACK:` — unconventional workaround required by external constraints
  - `// FIXME:` — known functional or safety defect
  - `// REFERENCE: <url>` — external specification or non-trivial algorithm reference
  - `// SAFETY:` — justification for an `unsafe` block or unsafe precondition
- Every source file must carry the project SPDX header:

```rust
// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later
```

Non-commentable files (`.md`, `.json`, `.toml`, images, etc.) are covered by `REUSE.toml`, and full license texts reside in `LICENSES/`.

## Code Review Responsibilities

When reviewing changes, trace each operation end to end (entry point, permission checks, state updates, resource ownership, and failure rollback):

- Verify that state has a single clear owner and that public entry points preserve invariants on both success and error paths.
- Check that locks, interrupt-disabled sections, and blocking wait points match the calling context.
- Confirm that tests cover normal inputs, boundary values, and representative errors—including post-failure resource state—without adding regression tests or fake hardware backends.
