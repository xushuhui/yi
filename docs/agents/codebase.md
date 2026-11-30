# 代码库细节（按需读取）

`AGENTS.md` 只留每轮都需要的规则；这里是展开细节，需要时再读，不必进系统提示词。

## 模块与职责

| 路径 | 作用 |
|---|---|
| `src/main.rs` | 薄壳：参数、启动与重放、输入循环、斜杠命令、底栏与回退页脚、图片路径识别 |
| `src/input.rs` | `reedline` 行编辑：历史、原地补全菜单、`Shift+Tab` 计划模式、`Ctrl-G` 挂图标记、多行粘贴整段提交；底栏借它的空闲回调补画 |
| `src/status_bar.rs` | 最后一行常驻底栏：`DECSTBM` 滚动区域、旋转帧、页脚字段、共享句柄给空闲回调补画 |
| `src/web.rs` | `/web` 的 HTTP 服务：令牌与 Cookie、会话列表、切换命令队列、快照轮询、二维码 |
| `src/web.html` | 内嵌的手机单页：会话列表、详情、输入框、停止；原生 JS，无前端构建 |
| `src/agent.rs` | 一轮对话的编排：循环、工具分发、连续失败检测、压缩触发、`/handoff` 文档生成与原地压缩 |
| `src/provider.rs` | OpenAI 兼容的 HTTP/SSE 客户端；请求体、重试、用量解析、`x-opencode-session` 头 |
| `src/session.rs` | JSONL 会话：追加、父链与当前路径、`/tree` 分支与回退、上下文重建、压缩规划、中断修复、`/new` 归档；网页用的只读摘要、归档提升与切换 |
| `src/tools.rs` | 九个工具与 JSON Schema；锚点快照、bash 日志与进程组；子 agent 的只读工具集 |
| `src/config.rs` | 供应商预置、配置文件、密钥与代理、系统提示词组装 |
| `src/render.rs` | 行式 markdown：标题/列表/引用/表格对齐、代码块交 `bat`、消息底色带（`Band`） |
| `src/quota.rs` | opencode-go 额度窗口：后台刷新 `/v1/usage`，给底栏提供已用百分比与重置倒计时 |
| `src/complete.rs` | 斜杠命令与技能名候选计算；菜单由 `input` 画，不做行内灰字 |
| `src/clipboard.rs` | `Ctrl-G` 在提交时用 `osascript` 从剪贴板取 PNG，落到 `$YI_HOME/clipboard/` |
| `src/jobs.rs` | 进程内后台命令登记表，最多 3 条；跑完的结果下一轮取回对话 |
| `src/program_status.rs` | OSC 7501 状态上报（Rex 标签页转圈与完成标记），只在真终端发 |
| `src/lsp.rs` | `gopls` / `phpantom_lsp` / `rust-analyzer` 客户端，按（语言, 项目根）缓存并回收 |
| `src/skills.rs` | 扫描 `SKILL.md`，生成提示词条目，展开 `/skill:` |
| `src/cancel.rs` | 本轮取消标志（SIGINT + 终端 `0x03`）与轮内草稿 |
| `src/crash.rs` | panic 钩子，把崩溃位置写成会话里的 `notice` |

## 数据流

```
main::run
  → input::Input::read（reedline 或管道逐行）
  → Agent::submit_with_images(prompt, images)
      → Session::append_user / append_image
      → loop:
          Session::context()            # 摘要 + 未越界消息，丢掉残缺的 tool_calls 对
          Provider::stream(...)         # 工作线程发请求、读 SSE，经 mpsc 回主线程
          on(Event::{Text, Reasoning, ToolCall, ToolResult, Notice})
          有 tool_calls → Tools::execute → Session::append_tool_result → 回到 loop
          没有          → 退出 loop
      → maybe_compact（超过窗口一半就写 compaction 条目）
      → Usage
  → 刷新底栏（或回退页脚）、cancel::disarm、Renderer::finish
```

网页模式把同一个主线程当成唯一执行者：网页线程只负责认证、扫描会话列表、把命令放进队列、返回快照；主线程在每轮开始前取命令，空闲时用 reedline 的 `break_signal` 叫醒自己。网页切换会话会重建 `Agent`、输入层、底栏和标题，终端跟着走；同一时刻仍然只有一条活动会话。

结构性事实：没有异步运行时；取消有两条入口（SIGINT / 终端字节）共用一个原子标志；会话前缀只追加才能命中供应商缓存；工具错误以 `ERROR: ...` 回灌而不中断循环。

## 错误处理

- 统一 `crate::Result<T>`；`Error` 变体：`Io`、`Json`、`Http`、`Api`、`Config`、`Cancelled`，`Display` 是中文。
- `Error::Cancelled` 是控制流信号，不是失败：`Agent::submit_with_images` 特判它并写 `notice`。
- 锁中毒用 `unwrap_or_else(|e| e.into_inner())` 降级；生产代码不出现 `unwrap` / `expect` / `panic!`。

## 测试基建

- `scripts/tui.py`：在伪终端里跑 yi、发按键、打印屏幕；界面改动用它验证，`|` 表示「发一段、截一次屏」。首次运行会在 `~/.cache/yi-tui/venv` 里装好 pyte，不碰系统 Python。
- `tests/common/mod.rs`：`start_server(Vec<String>)` 是手写 HTTP/SSE 服务器（标准库 `TcpListener`），记录 `FakeServer.bodies` / `.headers`；响应构造器 `sse_response`、`plain_response`、`tool_response`、`json_response`、`big_usage_response`；`temp_home(tag)` 生成唯一临时目录。
- 配置通过 `config(port, home, effort)` 显式注入，**不改进程环境变量**；每个用例必须用不同会话路径（文件锁会冲突）。
- 进程级全局状态要串行化：`tests/cancel.rs` 用 `static GATE: Mutex<()>`，`tests/crash.rs` 只有一个用例（`OnceLock`）。
- 同一进程里 `drop` 会话后立刻重开同一个文件会偶发 `WouldBlock`：别的用例线程正在 spawn 子进程时，子进程在 `fork` 与 `exec` 之间会短暂继承会话文件的 `flock`（实测窗口 1–2 毫秒）。真机上一次进程只开一次会话，不受影响；测试要重开就换一个 `temp_home`，或在测试辅助函数里对“已经有 yi 在运行”做有界重试（见 `tests/tools.rs` 的 `open_agent`）。
- 需要外部程序时先探测再跳过：`gopls_available()` / `rust_analyzer_available()` 失败就打印 `SKIP: ...` 后 return。
- 用例名是英文完整句子描述行为（`edit_rejects_a_stale_anchor`），一个用例证明一条行为；断言消息用中文并带实际值。
- 已知较慢：`lsp_reports_a_timeout_instead_of_hanging`（约 15 秒）、`bash_timeout_*`；没有 `#[ignore]`。

## 运行环境与配置

- 平台：macOS / Linux（`src/tools.rs` 用了 `std::os::unix::process::CommandExt`），不支持 Windows。
- Rust 1.89+（会话文件锁用到 `File::try_lock`）；edition 2024。
- 外部命令：`rg`（`grep` / `glob` 必需）、`/bin/sh`；可选 `bat`、`gopls`、`phpantom_lsp`、`rust-analyzer`、`git`，macOS 上 `osascript` 用于 `Ctrl-G` 剪贴板图片（缺失时只影响挂图）；`/web` 不需要额外程序，外出时可用外部 `cloudflared` 提供 HTTPS。
- 环境变量：`YI_HOME`（默认 `~/.yi`）、`OPENCODE_API_KEY` / `DEEPSEEK_API_KEY`、`YI_PROXY_<供应商>` → `YI_PROXY`（不读通用 `HTTPS_PROXY` / `ALL_PROXY`）、`NO_COLOR`。配置文件里的 `api_key` 会被忽略。
- 数据目录：`~/.yi/sessions/<编码路径>/session.jsonl`；同一项目只允许一个实例（文件锁）。

## 文档地图

- `README.md`：使用者视角。
- `.scratch/yi-phase-1/spec.md`：第一期规格与验收用例。
- `docs/adr/`：决定记录，编号递增；推翻旧决定时在新 ADR 里声明，并在旧条目上标注取代。
- `docs/dev-notes.md`：为什么这样设计 + 踩过的坑。
- `GLOSSARY.md`：领域词汇，写文档与命名时用它，不用 `_Avoid_` 里的同义词。
- `prompts/`：`system.md`、`compaction.md` 与 `handoff.md`，编译期内嵌。
