# Repository Guidelines

`yi` 是单人使用的终端编程 agent：Rust 单二进制、单进程、行式界面，同一时刻只有一条活动会话，可在项目间切换。默认供应商 `opencode-go`（模型 `deepseek-v4.1-flash`），另一套是 DeepSeek 官方；九个工具（含只读子 agent 的 `task`、按密钥出现的 `web_search`）；不做记忆、多供应商抽象、更深层的子 agent、MCP、跨压缩边界的分支回退、审批沙箱。

模块职责、测试基建、运行环境等细节见 `docs/agents/codebase.md`；要对齐 omp 的界面或接口时看 `docs/agents/omp-internals.md`。

## 架构要点

- 二进制是薄壳，逻辑都在库里；唯一测试接缝是 `Agent::submit` / `submit_with_images`。
- 一轮对话 = `Agent::run_turn` 的循环：`Session::context` → `Provider::stream` → 处理事件 → 有工具调用就 `Tools::execute` 并把结果回灌 → 直到某次回复不再调用工具。
- 没有异步运行时：线程 + `mpsc` + 原子标志。不要引入 tokio。
- 会话是只追加的 JSONL；前缀不改写才能命中供应商的缓存。
- 工具错误以 `ERROR: ...` 文本回灌给模型，不中断循环。

## 硬约束

- 不要调整 `Tools::definitions()` 里的工具顺序；不要随意给请求体加字段（前者破坏缓存，后者可能被供应商 400）。顺序由 `tests/repo_rules.rs` 锁定。
- 不限制直接依赖数量。判断标准是总成本：如果加一个依赖能把几百行手写代码变成几行，就加依赖；优先选同步、维护活跃、协议成熟的库。仍然不要引入异步运行时（tokio / async-std / smol 等）；`tests/repo_rules.rs` 会卡住这一类。
- `bash` 不按命令名拦截（ADR-0016）：删除、提权之类的命令直接执行，没有 `[y/N]` 确认，也不要再加回来；计划模式的只读白名单保持不变。
- 生产代码不 panic：`unwrap` / `expect` / `panic!` 只允许出现在 `#[cfg(test)]` 与 `tests/`。
- 改了 `prompts/*.md` 必须重新 `cargo build` / `cargo install`（两个提示词是 `include_str!` 内嵌的）。
- 测试不改进程环境变量；每个用例必须用不同的会话路径，否则文件锁冲突。
- 改工具行为时同步改 `README.md` 的工具表与 `.scratch/yi-phase-1/spec.md` 的验收用例。
- 已知上限的地方写 `SIMPLIFICATION:` 注释，说明上限与升级路径。

## 常用命令

```sh
cargo test                              # 全量
cargo test --test tools                 # 单文件
cargo test --test lsp lsp_finds_a_go_definition -- --nocapture
cargo test --test web                     # 网页认证、列表与命令队列
cargo clippy --all-targets              # 保持零警告
cargo fmt
cargo install --path . --root ~/.local --force --offline
```

交付前跑 `scripts/check.sh`：fmt → clippy（`-D warnings`，零警告）→ 全量测试，失败即非零退出；要装到 `~/.local` 就在后面加 `--install`（每次改完都装，别让常驻的 yi 跑旧二进制）。只改文档或想快速自查时用 `scripts/check.sh fast`。界面改动还要用 `scripts/tui.py` 在伪终端里真跑一遍（`--bg` 能打出每行底色、`--tool` 能脚本化工具调用；用法见 `docs/agents/codebase.md`），测试通过不算完成。

## 风格

- 标识符英文（`snake_case` / `CamelCase` / `SCREAMING_SNAKE`）；注释、断言消息、文档正文用中文。
- 模块头 `//!` 讲**为什么这样设计**并引用 ADR，不复述代码。
- 只在跨模块使用时 `pub`；单元测试放文件末尾的 `#[cfg(test)] mod tests`。
- 用 edition 2024 的 let-chains（`if let ... && ...`）与 `let-else`。
- 测试用例名是英文完整句子描述行为（`edit_rejects_a_stale_anchor`），不用 `test_` 前缀。

## Agent skills

### Issue tracker

问题单和规格以 Markdown 文件放在 `.scratch/` 下。见 `docs/agents/issue-tracker.md`。

### Triage labels

沿用默认五个标签：`needs-triage`、`needs-info`、`ready-for-agent`、`ready-for-human`、`wontfix`。见 `docs/agents/triage-labels.md`。

### Domain docs

单上下文：仓库根 `GLOSSARY.md`，决定记录在 `docs/adr/`。见 `docs/agents/domain.md`。
