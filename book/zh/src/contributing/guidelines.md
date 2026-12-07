# 贡献与手册维护指南

本章汇总了仓库根目录 `CONTRIBUTING.md` 中的贡献规范，并说明如何维护双语版《Arona 手册》。

## 贡献规范

### 语言与分支

- 代码、注释、文档字符串与提交信息均使用英文撰写；技术术语保留原始形式或通用缩写。
- 开发必须在非 `main` 分支上进行，并以线性历史合入 `main`。

### 提交信息

每条提交信息的标题须使用英文祈使句，以大写动词开头且末尾不加句号：

```text
Add the Arona code review skill
Fix interrupt starvation from repeated timer rearming
```

- 仅在需要补充 diff 无法直接传达的背景信息时，空一行后添加正文说明。
- 性能优化提交须在正文中列出所有相关性能用例的对比数据，每条一行：

```text
perf <testcase> <before> to <after> <U/D>
```

其中 `U` 表示性能提升、`D` 表示性能下降，前后指标与单位须保持一致。
未经用户明确授权，Agent 工具不得将自身添加为共同作者（co-author）。

### 测试、注释与许可证

- 宿主机集成测试置于对应 crate 的 `tests/` 目录并保持与 `src/` 结构一致；裸机场景置于 `testkit/` 或 `arch/tests/`。
- 测试应围绕用户可观测行为、必要边界与错误路径编写（同时断言错误码与失败后资源状态），禁止编写回归测试或伪造硬件后端。
- SPDX 许可头（`// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later`）、注释标记与分目录 `unsafe`/`cfg` 约束请参阅[代码检查与规范](checks.md)。

## 双语手册维护

《Arona 手册》同步维护英文与中文两个版本：

| 语言 | 配置文件 | 源码目录 | 输出目录 |
|---|---|---|---|
| 英文 | `book/book.toml` | `book/src/` | `target/book/html/` |
| 中文 | `book/zh/book.toml` | `book/zh/src/` | `target/book-zh/html/`（合并至 `target/book/html/zh/`） |

### 保持双语同步

- **目录结构一致**：`book/src/SUMMARY.md` 与 `book/zh/src/SUMMARY.md` 必须按相同顺序列出完全一致的章节路径。
- **章节结构平行**：新增或重写章节时，需同步更新 `book/src/...` 与 `book/zh/src/...`，保持小节结构对应且技术事实一致。
- **相对链接有效**：仅使用相对路径链接到 `SUMMARY.md` 中实际存在的页面（例如 `[xtask 命令参考](../tools/xtask.md)`）。
- **核对真实实现**：所有命令、选项、文件路径与 lint 规则均应核对 `xtask/src/`、`Cargo.toml` 与 `.github/workflows/` 的实际内容。

### 工具链、构建与发布

CI 手册构建动作（`.github/actions/book-tools/action.yml`）使用 `mdbook` `0.4.51`、`mdbook-admonish` `1.20.0`、`mdbook-pdf` `0.1.11` 与 `mdbook-pdf-outline` `0.1.6`。

本地构建与预览：

```sh
cargo xtask book
cargo xtask book serve --open
cargo xtask book serve --zh --open
```

- `cargo xtask book` 将英文手册构建至 `target/book/html/`，将中文手册构建至 `target/book-zh/html/`，并把中文输出复制到 `target/book/html/zh/`。
- `.github/workflows/ci.yml` 会在每次 Pull Request 与向 `main` 推送时运行 `cargo xtask book`。
- 当 `main` 分支上的 `book/**`、`CONTRIBUTING.md` 或手册工作流文件发生变更时，`.github/workflows/book.yml` 会将 `target/book/html`（同时包含英文版与 `/zh/` 中文版）部署到 GitHub Pages。
