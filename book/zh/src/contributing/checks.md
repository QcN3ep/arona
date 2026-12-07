# 代码检查与规范

Arona 通过自动化检查命令、目录级信任边界以及统一的 Rust 2024 格式化与 lint 规则保障代码质量。

## 自动化检查

在仓库根目录运行以下两条检查命令：

```sh
cargo xtask check --host
cargo xtask check --baremetal riscv64
cargo xtask check --baremetal loongarch64
```

- `cargo xtask check --host` 依次执行 `cargo fmt --all -- --check`、工作区 `clippy`（启用 `arona-devmgr/host-tests,arona-fs/host-tests`）、宿主机 `cargo test`，以及开启 `RUSTDOCFLAGS="-D warnings"` 的 `cargo doc --no-deps`（覆盖 `--workspace` 与双架构目标的 `arona-kernel`）。
- `cargo xtask check --baremetal <arch>` 对所有裸机库/二进制、`arona-arch` 测试目标以及用户态组件测试目标运行 `cargo clippy --locked`。

## Rust 2024、模块布局与 Clippy 规则

- **版本与格式化**：工作区统一使用 Rust 2024（`Cargo.toml` 与 `rustfmt.toml` 均配置 `edition = "2024"`）。
- **模块布局**：启用 `clippy::self_named_module_files`（经 `-D warnings` 提升为错误）。包含子模块的目录模块必须采用 `foo/mod.rs` 布局，禁止 `foo.rs` 与 `foo/` 并存。
- **函数长度与复杂度**：`clippy::too_many_lines`（`clippy.toml` 设置 `too-many-lines-threshold = 80`，`xtask check` 附加 `--force-warn clippy::too_many_lines`）与 `clippy::cognitive_complexity`（`cognitive-complexity-threshold = 25`）约束函数保持短小清晰。
- **安全性与私有项检查**：`clippy.toml` 启用 `check-private-items = true`。工作区 lint 将 `unsafe_op_in_unsafe_fn`、`clippy::correctness`、`clippy::missing_safety_doc` 与 `clippy::undocumented_unsafe_blocks` 设为 `deny`，并对 `elided_lifetimes_in_paths`、`unused_qualifications` 与 `clippy::all` 发出警告。

## 分目录 `unsafe` 与条件编译限制

| 目录 / Crate | `unsafe` | `#[cfg]` / `cfg_attr` / `cfg!` |
|---|---|---|
| `abi/` | 禁止（`#![forbid(unsafe_code)]`） | 禁止 |
| `kernel/src/` | 禁止（零 `unsafe`） | 禁止（零 `#[cfg]` / `cfg!`） |
| `kernel/tests/` | 允许 | 禁止 |
| `testkit/` | 禁止 | 禁止 |
| `arch/src/` | 允许（最小 TCB） | 允许（目标架构/特性选择） |
| `components/runtime/` | 允许 | 允许 |
| `components/net/lwip/` | 仅允许用于 C 适配层 | 允许用于原生平台选择 |
| 其他 `components/` | 禁止 | 禁止 |

保持 `kernel/src/` 完全不含 `unsafe` 与条件编译，可确保所有特权级资源管理逻辑在架构间可移植，并严格依赖[安全边界与不变量](../kernel/safety.md)中的契约。

## 命名、注释与 SPDX 许可头

- 函数与模块使用 `snake_case`，类型使用 `UpperCamelCase`。
- 所有代码、注释、文档字符串与提交信息均使用英文撰写。
- 文档注释仅允许使用 `///` 与 `//!`（禁止 `/* */`），遵循 rustdoc RFC 1574；所有 `unsafe` 函数与 trait 必须包含 `# Safety` 章节，模块注释应说明模块功能与暴露能力。
- 行注释仅允许使用 `//`，并在以下场景使用约定标记：
  - `// TODO:` — 待完成内容
  - `// HACK:` — 受外部约束不得不采用的非常规实现
  - `// FIXME:` — 已知功能或安全问题
  - `// REFERENCE: <url>` — 外部规范或非平凡算法出处
  - `// SAFETY:` — `unsafe` 块或存在不安全前置条件时的安全性说明
- 每个源码文件必须包含项目 SPDX 许可头：

```rust
// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later
```

无法添加注释的文件（`.md`、`.json`、`.toml`、图片等）在 `REUSE.toml` 中声明，完整许可证文本位于 `LICENSES/`。

## 代码审查要点

审查变更时，应沿着完整操作链路（入口、权限校验、状态更新、资源归属与失败回滚）逐项核对：

- 确认状态具有唯一清晰的持有者，且公开入口在成功与失败路径上均维持不变量。
- 检查锁、关中断区间与阻塞等待点是否与调用上下文匹配。
- 确认测试覆盖正常输入、必要边界与代表性错误（包含失败后的资源状态），且未引入回归测试或伪造硬件后端。
