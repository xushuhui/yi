// 生产代码不 panic：和库里同一条规则，放在 CLI 这层也拦一道。
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

use std::io::{self, IsTerminal, Write};

use std::path::Path;

use yi::agent::Agent;
use yi::clipboard;
use yi::config::{self, Config};
use yi::input::Action;
use yi::program_status;
use yi::provider::Event;
use yi::render::{self, Renderer};
use yi::session::Usage;
use yi::{Error, Result};

fn main() {
    if let Err(err) = run() {
        eprintln!("yi: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    yi::crash::install_hook();
    // 只认第一个参数：`-h` 与 `-v`，其余一律报错。没有参数就是默认行为。
    if let Some(arg) = std::env::args().nth(1) {
        if arg == "-h" || arg == "--help" {
            print_help();
            return Ok(());
        }
        if arg == "-v" || arg == "--version" {
            println!("yi {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        return Err(Error::Config(format!("未知参数 {arg}；用 -h 查看用法")));
    }

    let cwd = std::env::current_dir()?.to_string_lossy().to_string();
    let cfg = Config::load()?;
    let session_path = cfg
        .home
        .join("sessions")
        .join(config::encode_project(&cwd))
        .join("session.jsonl");
    let mut agent = Agent::new(&cfg, &cwd, &session_path)?;
    // 额度是后台信息：拿不到就不显示，绝不影响启动与对话。
    yi::quota::start(&cfg, agent.session_id());
    let skills: Vec<(String, String)> =
        yi::skills::discover(&yi::skills::roots(&cfg.home, Path::new(&cwd)))
            .into_iter()
            .map(|skill| (skill.name, skill.description))
            .collect();
    // 终端标题：Rex 的标签页、Ghostty 的标题栏都读它。
    let project = Path::new(&cwd)
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| cwd.clone());
    let mut title = Title::new(io::stdout().is_terminal(), project);
    // 只在真终端里上色；管道输出、NO_COLOR 时保持原样。
    let color = io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    let theme = render::DRACULA;
    // 行编辑器只给真人用：标准输入是管道时一个字节都不加。
    let interactive = io::stdin().is_terminal();
    // 常驻底栏：左边状态标记、右边页脚。管道与 NO_COLOR 时回退成每轮页脚。
    let bar = yi::status_bar::BottomBar::new(color);
    let mut last_usage = Usage::default();
    if bar.enabled() {
        bar.set_content(bar_content(&agent, &cwd, &last_usage, &theme));
        print!("{}", bar.setup(&theme));
    }
    // 剪贴板图片落在数据目录里，不落 /tmp：会话只记路径，重启后还要能读到。
    let clip_dir = cfg.home.join("clipboard");
    let idle = if bar.enabled() {
        let bar = bar.clone();
        Some(Box::new(move || {
            let out = bar.idle(&theme);
            if !out.is_empty() {
                print!("{out}");
                let _ = io::stdout().flush();
            }
        }) as Box<dyn FnMut() + Send>)
    } else {
        None
    };
    let mut input = if interactive {
        Some(yi::input::Input::new(
            skills,
            agent.prompt_history(),
            agent.plan(),
            idle,
        )?)
    } else {
        None
    };
    let mut renderer = Renderer::new(color);
    // 回复区左右各留一格底色，表格按剩下的宽度排，避免折到色带之外。
    if color {
        let width = render::terminal_width()
            .unwrap_or(80)
            .saturating_sub(2)
            .max(20);
        renderer = renderer.with_width(width);
    }
    let mut stage = String::new();

    println!(
        "yi · {} · {} · {cwd}",
        agent.provider_display(),
        agent.model_display()
    );
    println!("会话：{}", session_path.display());
    println!("输入 /help 查看命令，Ctrl-D 退出。\n");
    // 只给真人看：管道与重定向里保持逐字节稳定。
    if io::stdout().is_terminal() {
        print_replay(&agent, color, &theme);
    }

    // 上一轮里敲的字：轮末取出来放回提示符，免得白打。
    let mut draft = String::new();
    loop {
        // 每轮或每条命令回到这里：顺手同步底栏内容，并在窗口尺寸变过时重设边距。
        if bar.enabled() {
            bar.set_content(bar_content(&agent, &cwd, &last_usage, &theme));
            print!("{}", bar.refresh(&theme));
        }
        bar.mark_dirty();
        let prefill = std::mem::take(&mut draft);
        let line = match &mut input {
            Some(input) => {
                // 提示符要反映最新的模式：`/plan` 改过之后也得跟上。
                input.set_planned(agent.plan());
                let mut toggle_plan = || {
                    let planned = !agent.plan();
                    if let Err(err) = agent.set_plan(planned) {
                        println!("{err}");
                    }
                    agent.plan()
                };
                match input.read(&prefill, &mut toggle_plan)? {
                    Action::Line(line) => line,
                    Action::Interrupted => continue,
                    Action::Eof => break,
                }
            }
            None => {
                // 管道与重定向：逐行读，不加任何界面字节。
                print!("> ");
                io::stdout().flush()?;
                let mut line = String::new();
                if io::stdin().read_line(&mut line)? == 0 {
                    break;
                }
                line
            }
        };
        // Ctrl-G 在行里留了标记；先留住原文用于重绘，再换回文字并把图片取出来。
        let typed = line.clone();
        let (line, has_image) = clipboard::strip_tokens(&line);
        let prompt = line.trim();
        if prompt.is_empty() && !has_image {
            continue;
        }
        // 真终端里把刚提交的输入行重画成一块底色带，和回复区区分开。
        if interactive && color {
            let width = render::terminal_width().unwrap_or(80);
            let indicator = if agent.plan() { "plan> " } else { "> " };
            print!("{}", render::user_block(&typed, indicator, &theme, width));
            let _ = io::stdout().flush();
        }
        agent.note_prompt(prompt)?;
        let mut message = if let Some(rest) = prompt.strip_prefix("/skill:") {
            match yi::skills::expand(rest, &cfg.home, std::path::Path::new(&cwd)) {
                Ok(text) => text,
                Err(err) => {
                    println!("{err}\n");
                    continue;
                }
            }
        } else if prompt.starts_with('/') {
            if let Some(text) = handle_command(prompt, &mut agent, &cfg) {
                draft = text;
            }
            continue;
        } else {
            prompt.to_string()
        };

        let columns = render::terminal_width().unwrap_or(80);
        let mut band = render::Band::new(theme.page_bg, columns, color);
        // 用户块和回复块之间留一行页面底色，和 omp 的消息间距一致。
        print!("{}", band.blank());
        yi::cancel::reset();
        yi::cancel::arm();
        // 用户可以直接把图片路径贴进来（拖拽到终端也是路径文本），或用 @路径 提及。
        let mut images = image_paths(&message, Path::new(&cwd));
        if has_image {
            match clipboard::image_path(&clip_dir) {
                Some(path) => images.insert(0, path),
                None => print!(
                    "{}",
                    band.paint(&format!(
                        "{}\n",
                        render::dim_line("剪贴板里没有图片，这一轮只发文字", color, &theme)
                    ))
                ),
            }
        }
        if message.is_empty() && !images.is_empty() {
            // 只挂图不写字：空消息供应商会拒，补一句最小的话。
            message = "看看这张图片里有什么。".to_string();
        }
        for path in &images {
            print!(
                "{}",
                band.paint(&format!(
                    "{}\n",
                    render::dim_line(&format!("图片：{}", path.display()), color, &theme)
                ))
            );
        }
        // 干活期间藏光标：底栏独立于输入行，光标停在行尾会被当成「又在等你输入」。
        hide_cursor();
        announce_stage(&mut stage, "等待模型");
        print!("{}", bar.start(&theme));
        title.start_working();
        let result = agent.submit_with_images(&message, &images, &mut |event| match event {
            // 空转一下：推进底栏的旋转帧与耗时，不代表有内容。
            Event::Tick => {
                title.spin();
                print!("{}", bar.tick(&theme));
                let _ = io::stdout().flush();
            }
            Event::Text(text) => {
                title.spin();
                let out = renderer.push(&text);
                if !out.is_empty() {
                    print!("{}", band.paint(&out));
                }
                let _ = io::stdout().flush();
            }
            Event::Reasoning(_) => {
                announce_stage(&mut stage, "思考中");
                title.spin();
            }
            Event::Notice(notice) => {
                let half = renderer.flush_line();
                print!("{}", band.paint(&format!("{half}\n· {notice}\n")));
                let _ = io::stdout().flush();
            }
            Event::ToolCall { name, .. } => {
                // 过程不打印：只在终端状态里露一下工具名，失败时才有红行。
                announce_stage(&mut stage, &format!("运行 {name}"));
                title.spin();
            }
            Event::ToolResult { name, note, failed } => {
                // 成功时没有可打印的内容：只把阶段推回「等待模型」。
                if note.is_empty() {
                    announce_stage(&mut stage, "等待模型");
                    return;
                }
                let half = renderer.flush_line();
                let short: String = note.chars().take(160).collect();
                let line = if failed {
                    render::tool_line(&name, &short, color, &theme)
                } else {
                    render::tool_note(&name, &short, color, &theme)
                };
                print!("{}", band.paint(&format!("{half}{line}\n")));
                // 工具跑完必然是再一次模型往返。
                announce_stage(&mut stage, "等待模型");
                let _ = io::stdout().flush();
            }
        });

        show_cursor();
        draft = yi::cancel::take_draft();
        match &result {
            Ok(usage) => {
                title.ready();
                program_status::done(&format!("完成 · {:.1}s", usage.elapsed_ms as f64 / 1000.0))
            }
            Err(Error::Cancelled) => {
                title.ready();
                program_status::idle()
            }
            Err(err) => {
                title.failed();
                program_status::error(&format!("这一轮失败：{err}"))
            }
        }
        yi::cancel::disarm();
        // 把没换行的半行、没闭合的代码块放出来。
        let tail = renderer.finish();
        print!("{}", band.paint(&tail));
        match &result {
            Ok(usage) => last_usage = usage.clone(),
            Err(err) => {
                print!("{}", band.paint(&format!("\n{err}\n")));
            }
        }
        if bar.enabled() {
            bar.set_content(bar_content(&agent, &cwd, &last_usage, &theme));
            print!("{}", bar.stop(&theme));
        } else if let Ok(usage) = &result {
            // 管道、重定向、NO_COLOR：没有底栏，保留每轮页脚。
            let branch = git_branch(&cwd);
            let line = format!(
                "\n{}\n",
                footer(Footer {
                    usage,
                    window: agent.window(),
                    place: &short_project(&cwd),
                    branch: branch.as_deref(),
                    plan: agent.plan(),
                    provider: agent.provider_display(),
                    model: agent.model_display(),
                    quota: if agent.provider_id() == "opencode-go" {
                        yi::quota::suffix(yi::quota::now_ms())
                    } else {
                        None
                    }
                    .as_deref(),
                    color,
                    theme: &theme,
                })
            );
            print!("{}", band.paint(&line));
        }
        print!("{}", band.close());
        let _ = io::stdout().flush();
    }
    print!("{}", bar.finish());
    let _ = io::stdout().flush();
    // 退出时把还在跑的后台命令整组杀掉，不留孤儿进程。
    yi::jobs::kill_all();
    title.ready();

    Ok(())
}

/// 从一句话里找出要附给模型的图片：整行就是一个图片路径，或用 `@路径` 提及。
///
/// 只认真正存在的图片文件；路径相对当前项目解析。找不到就当普通文字，不当错误。
fn image_paths(prompt: &str, cwd: &Path) -> Vec<std::path::PathBuf> {
    const EXTENSIONS: [&str; 5] = ["png", "jpg", "jpeg", "gif", "webp"];
    let looks_like_image = |raw: &str| -> Option<std::path::PathBuf> {
        let candidate = raw.trim().trim_matches(['"', '\'', '@']);
        if candidate.is_empty() {
            return None;
        }
        let path = cwd.join(candidate);
        let extension = path
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if EXTENSIONS.contains(&extension.as_str()) && path.is_file() {
            Some(path)
        } else {
            None
        }
    };

    let trimmed = prompt.trim();
    if !trimmed.contains(char::is_whitespace)
        && let Some(path) = looks_like_image(trimmed)
    {
        return vec![path];
    }
    trimmed
        .split_whitespace()
        .filter(|word| word.starts_with('@'))
        .filter_map(looks_like_image)
        .collect()
}

/// 干活期间藏光标：状态行原地刷新，光标停在行尾会被误认成新的输入行。
fn hide_cursor() {
    if io::stdout().is_terminal() {
        print!("\x1b[?25l");
        let _ = io::stdout().flush();
    }
}

/// 把光标交回去。行编辑器会自己再管一次，这里负责两轮之间那段空档。
fn show_cursor() {
    if io::stdout().is_terminal() {
        print!("\x1b[?25h");
        let _ = io::stdout().flush();
    }
}

fn handle_command(line: &str, agent: &mut Agent, cfg: &Config) -> Option<String> {
    let mut parts = line.splitn(2, char::is_whitespace);
    let command = parts.next().unwrap_or("");
    let argument = parts.next().unwrap_or("").trim();

    match command {
        "/help" => print_help(),
        "/new" => match agent.new_session() {
            Ok(archived) => println!("已归档到 {}，开始新会话。\n", archived.display()),
            Err(err) => println!("{err}\n"),
        },
        "/plan" => {
            let planned = !agent.plan();
            match agent.set_plan(planned) {
                Ok(()) if planned => println!(
                    "计划模式 开：工作树只读，bash 只放行只读命令。\n把计划想清楚再敲 /plan 退出。\n"
                ),
                Ok(()) => println!("计划模式 关：可以改文件了。\n"),
                Err(err) => println!("{err}\n"),
            }
        }
        "/effort" => match config::parse_effort(argument) {
            Ok(level) => match agent.set_effort(level.clone()) {
                Ok(()) => println!("推理强度 → {}\n", level.as_deref().unwrap_or("auto")),
                Err(err) => println!("{err}\n"),
            },
            Err(err) => println!("{err}\n"),
        },
        "/switch" => {
            if argument.is_empty() {
                let known: Vec<&str> = config::PRESETS.iter().map(|p| p.id).collect();
                println!(
                    "当前模型：{}/{}\n可选：{}\n",
                    agent.provider_id(),
                    agent.model_display(),
                    known.join(" / ")
                );
                return None;
            }
            if argument == agent.provider_id() {
                println!("已经是 {argument}\n");
                return None;
            }
            match cfg
                .with_provider(argument)
                .and_then(|next| agent.switch(&next))
            {
                Ok(()) => println!(
                    "模型 → {}/{}，下一句生效；重开会话仍然用它\n",
                    agent.provider_id(),
                    agent.model_display()
                ),
                Err(err) => println!("{err}\n"),
            }
        }
        "/tree" => return tree_command(argument, agent),
        other => println!("未知命令 {other}；用 /help 查看\n"),
    }
    None
}

/// `/tree`：不带参数列树；带序号回退到那条用户消息之前。
fn tree_command(argument: &str, agent: &mut Agent) -> Option<String> {
    if argument.is_empty() {
        let nodes = agent.tree();
        if nodes.is_empty() {
            println!("会话里还没有用户消息。\n");
            return None;
        }
        println!("会话树（● 当前路径 · ○ 其它分支 · ⑂ 分支点）：");
        for node in &nodes {
            let mark = if node.on_path { '●' } else { '○' };
            let branch = if node.branch_point { '⑂' } else { ' ' };
            let blocked = node
                .blocked
                .map(|reason| format!("（{reason}）"))
                .unwrap_or_default();
            println!(
                "{:>3}  {mark}{branch} {}  {}{blocked}",
                node.ordinal,
                clock(node.timestamp),
                node.preview
            );
        }
        println!("/tree <序号> 回到那条消息之前；旧路径保留，可以再切回。\n");
        return None;
    }
    let Ok(ordinal) = argument.parse::<usize>() else {
        println!("序号要是数字，例如 /tree 3\n");
        return None;
    };
    match agent.rewind(ordinal) {
        Ok(text) => {
            println!("已回到第 {ordinal} 条之前；原来的路径还在，/tree 可以切回。\n");
            Some(text)
        }
        Err(err) => {
            println!("{err}\n");
            None
        }
    }
}

/// 毫秒时间戳 → 本地 `HH:MM`；取不到时给占位，不让列表断掉。
fn clock(ms: u64) -> String {
    let seconds = (ms / 1000) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let filled = unsafe { libc::localtime_r(&seconds, &mut tm) };
    if filled.is_null() {
        return "--:--".to_string();
    }
    format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
}

fn print_help() {
    println!(
        "\
用法：yi [-h] [-v]

  -h, --help    显示这份帮助
  -v, --version 显示版本

斜杠命令：
  /new                      归档当前会话，开始新的一条
  /plan                     切换计划模式：只读调查，不改文件
  /effort <档位>            设置推理强度：auto / low / high / max
  /switch <供应商>          切换供应商与模型：opencode-go / deepseek（记在会话里）
  /tree [序号]              查看会话岔路；带序号回到那条消息之前（旧路径保留）
  /skill:<名字> [要求]      把某个技能的正文注入这一轮
  /help                     显示这份帮助

按键：
  Ctrl-G                    把剪贴板里的图片挂到这一轮
                            （Cmd-V 仍是终端自己的文本粘贴，两者互不影响）

环境变量（密钥只从这里读）：
  OPENCODE_API_KEY     OpenCode Go 的密钥（默认供应商）
  DEEPSEEK_API_KEY     DeepSeek 官方的密钥（provider 设为 deepseek 时）
  YI_HOME              数据目录，默认 ~/.yi

配置文件 ~/.yi/config.json 可选字段：provider、base_url、model、effort。
  provider 选预置：opencode-go（默认）或 deepseek。
"
    );
}

/// 启动时把上次的对话放出来：最近三轮，最多两百行。
///
/// 只放模型当前还记得的部分（压缩边界之后），免得它「忘了」屏幕上却还写着。
fn print_replay(agent: &Agent, color: bool, theme: &render::Theme) {
    use yi::session::Replay;

    let items = agent.replay(3);
    if items.is_empty() {
        return;
    }
    println!("{}", render::dim_line("—— 上次的对话 ——", color, theme));
    if agent.compacted() {
        println!(
            "{}",
            render::dim_line("早前对话已压缩，更早的内容不再显示", color, theme)
        );
    }

    // 行数预算：从后往前留，超出的只丢前面的。
    const BUDGET: usize = 200;
    let mut used = 0;
    let mut keep_from = 0;
    for (index, item) in items.iter().enumerate().rev() {
        used += match item {
            // 用户那一条还要上下各留一行底色，按多算两行。
            Replay::User(text) => text.lines().count() + 4,
            Replay::Assistant(text) => text.lines().count() + 2,
            Replay::Tool(_) => 1,
        };
        if used > BUDGET {
            keep_from = index + 1;
            break;
        }
    }
    // 一条消息就超过预算时也要留一条，不能什么都不显示。
    keep_from = keep_from.min(items.len().saturating_sub(1));
    if keep_from > 0 {
        println!(
            "{}",
            render::dim_line(&format!("（前面还有 {keep_from} 条没显示）"), color, theme)
        );
    }

    let columns = render::terminal_width().unwrap_or(80);
    for item in &items[keep_from..] {
        match item {
            Replay::User(text) => {
                // 重放的用户消息也铺底色：重启后回看，谁说的仍然一眼可分。
                let mut band = render::Band::new(theme.user_bg, columns, color);
                let mut chunk = band.blank();
                chunk.push_str(&band.paint(&format!("> {text}\n")));
                chunk.push_str(&band.close());
                print!("{chunk}");
                let mut pad = render::Band::new(theme.user_bg, columns, color);
                print!("{}", pad.blank());
            }
            Replay::Assistant(text) => {
                // 每条回答单独一个渲染器：代码块、表格的状态不跨条继承。
                let mut renderer = Renderer::new(color);
                let out = format!("{}{}", renderer.push(text), renderer.finish());
                let mut band = render::Band::new(theme.page_bg, columns, color);
                print!("{}", band.paint(&out));
                if !out.ends_with('\n') {
                    print!("{}", band.paint("\n"));
                }
                print!("{}", band.close());
            }
            // 工具调用也不重放：与实时输出一样，只看人和模型的对话。
            Replay::Tool(_) => {}
        }
    }
    println!();
}

/// 页脚一行：项目、分支、上下文占比、供应商、模型。
///
/// 缓存与本轮用量是内部数据，只写进会话文件，不占屏幕。
struct Footer<'a> {
    usage: &'a Usage,
    window: u64,
    place: &'a str,
    branch: Option<&'a str>,
    plan: bool,
    provider: &'a str,
    model: &'a str,
    /// opencode-go 的额度后缀；没有数据时为 `None`。
    quota: Option<&'a str>,
    color: bool,
    theme: &'a render::Theme,
}

/// 底栏内容：去掉页脚方括号的纯文本（底栏自己上底色，不再嵌套前景色）。
fn bar_content(agent: &Agent, cwd: &str, usage: &Usage, theme: &render::Theme) -> String {
    let branch = git_branch(cwd);
    let quota = if agent.provider_id() == "opencode-go" {
        yi::quota::suffix(yi::quota::now_ms())
    } else {
        None
    };
    let text = footer(Footer {
        usage,
        window: agent.window(),
        place: &short_project(cwd),
        branch: branch.as_deref(),
        plan: agent.plan(),
        provider: agent.provider_display(),
        model: agent.model_display(),
        quota: quota.as_deref(),
        color: false,
        theme,
    });
    text.trim_start_matches('[')
        .trim_end_matches(']')
        .to_string()
}

/// 阶段只播报一次：OSC 7501 是给终端看的，重复同一条没有意义。
fn announce_stage(current: &mut String, label: &str) {
    if current != label {
        current.clear();
        current.push_str(label);
        program_status::working(label);
    }
}

fn footer(f: Footer<'_>) -> String {
    let Footer {
        usage,
        window,
        place,
        branch,
        plan,
        provider,
        model,
        quota,
        color,
        theme,
    } = f;
    // 百分比用最后一次请求的输入量：那才是「上下文现在多大」。
    // 整轮累加的 prompt 会随步数增长，和多轮工具调用的实际上下文无关。
    let percent = usage.context_prompt * 100 / window.max(1);
    let mut out = String::from("[");
    out.push_str(place);
    if let Some(branch) = branch {
        out.push(' ');
        out.push_str(branch);
    }
    // 计划模式是个持续状态，页脚常驻提示，免得忘了自己还在只读里。
    if plan {
        if color {
            out.push_str(&format!(" · {}plan{}", theme.warning, render::RESET));
        } else {
            out.push_str(" · plan");
        }
    }
    // 缓存命中率按本轮累计的输入算：命中多少、未命中多少，一眼看得出前缀有没有被保住。
    let input = usage.cache_hit + usage.input_uncached;
    match (usage.cache_hit * 100).checked_div(input) {
        Some(cached) => out.push_str(&format!(" · {percent}% · 缓存 {cached}%")),
        None => out.push_str(&format!(" · {percent}%")),
    }
    out.push_str(&format!(" · {provider} · {model}"));
    if let Some(quota) = quota {
        out.push_str(quota);
    }
    out.push(']');
    out
}

/// 项目路径缩写：家目录换成 `~`，其余原样。
fn short_project(cwd: &str) -> String {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    shorten(cwd, home.as_deref())
}

fn shorten(cwd: &str, home: Option<&Path>) -> String {
    let Some(home) = home else {
        return cwd.to_string();
    };
    match Path::new(cwd).strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => cwd.to_string(),
    }
}

/// 当前分支；不是 git 仓库、或处在游离 HEAD 时返回 `None`，页脚就省掉这一段。
fn git_branch(cwd: &str) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(cwd)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let branch = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if branch.is_empty() || branch == "HEAD" {
        return None;
    }
    Some(branch)
}

/// 终端标题里工作状态的转圈字符，和 omp 用同一套盲文点。
const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// 把运行状态写进终端标题：干活时转圈，轮到你时 `>`，出错时 `!`。
///
/// 与 OSC 7501 是两条路：那条交给终端自己画图标，这条是文本，标签页和标题栏直接看得到。
struct Title {
    enabled: bool,
    project: String,
    working: bool,
    failed: bool,
    frame: usize,
    last_draw: std::time::Instant,
}

impl Title {
    fn new(enabled: bool, project: String) -> Self {
        let mut title = Self {
            enabled,
            project,
            working: false,
            failed: false,
            frame: 0,
            last_draw: std::time::Instant::now(),
        };
        title.draw();
        title
    }

    /// 一轮开始：从第一帧转起。
    fn start_working(&mut self) {
        self.working = true;
        self.failed = false;
        self.frame = 0;
        self.draw();
    }

    /// 干活期间每 100 毫秒换一帧；再快只是白写字节。
    fn spin(&mut self) {
        if !self.working || self.last_draw.elapsed().as_millis() < 100 {
            return;
        }
        self.frame = self.frame.wrapping_add(1);
        self.draw();
    }

    /// 轮到你说话。
    fn ready(&mut self) {
        if !self.working && !self.failed {
            return;
        }
        self.working = false;
        self.failed = false;
        self.draw();
    }

    /// 这一轮失败了。
    fn failed(&mut self) {
        if self.failed && !self.working {
            return;
        }
        self.working = false;
        self.failed = true;
        self.draw();
    }

    fn draw(&mut self) {
        if !self.enabled {
            return;
        }
        let mark = if self.working {
            SPINNER[self.frame % SPINNER.len()]
        } else if self.failed {
            '!'
        } else {
            '>'
        };
        print!("{}", title_sequence(mark, &self.project));
        let _ = io::stdout().flush();
        self.last_draw = std::time::Instant::now();
    }
}

/// 一条设标题的 OSC 0 序列（以 BEL 结尾，老终端也认）。
fn title_sequence(mark: char, project: &str) -> String {
    format!("\x1b]0;yi {mark} {project}\x07")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(context_prompt: u64, input_uncached: u64, cache_hit: u64) -> Usage {
        Usage {
            input_uncached,
            cache_hit,
            output: 0,
            reasoning: 0,
            elapsed_ms: 0,
            context_prompt,
        }
    }

    #[test]
    fn the_title_carries_the_state_glyph() {
        assert_eq!(
            title_sequence('>', "fm-openapi"),
            "\x1b]0;yi > fm-openapi\x07"
        );
        assert_eq!(
            title_sequence('\u{280b}', "fm-openapi"),
            "\x1b]0;yi \u{280b} fm-openapi\x07"
        );
    }

    #[test]
    fn a_bare_image_path_is_attached() {
        let dir = std::env::temp_dir().join(format!("yi-img-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pic = dir.join("shot.png");
        std::fs::write(&pic, b"x").unwrap();

        assert_eq!(image_paths("shot.png", &dir), vec![pic.clone()]);
        assert_eq!(image_paths("  shot.png  ", &dir), vec![pic]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_at_mention_is_attached_and_the_rest_is_ignored() {
        let dir = std::env::temp_dir().join(format!("yi-img2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pic = dir.join("a.jpg");
        std::fs::write(&pic, b"x").unwrap();

        assert_eq!(image_paths("@a.jpg 看看这个", &dir), vec![pic]);
        // 不是图片、不存在、没有 @ 的都不算。
        assert!(image_paths("@a.go 看看这个", &dir).is_empty());
        assert!(image_paths("@nope.png", &dir).is_empty());
        assert!(image_paths("看看这个", &dir).is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn footer_percent_uses_the_last_request_not_the_whole_turn() {
        // 这一轮累计输入 1,000,000，但最后一次请求只有窗口的一半。
        let line = footer(Footer {
            usage: &usage(524_288, 500_000, 500_000),
            window: 1_048_576,
            place: "~/gp/yi",
            branch: Some("main"),
            plan: false,
            provider: "OpenCode Go",
            model: "DeepSeek V4.1 Flash",
            quota: None,
            color: false,
            theme: &render::DRACULA,
        });
        assert_eq!(
            line,
            "[~/gp/yi main · 50% · 缓存 50% · OpenCode Go · DeepSeek V4.1 Flash]"
        );
    }

    #[test]
    fn footer_appends_the_quota_windows_after_the_model() {
        let line = footer(Footer {
            usage: &usage(100, 9_000, 1_000),
            window: 1_048_576,
            place: "~/gp/yi",
            branch: Some("main"),
            plan: false,
            provider: "OpenCode Go",
            model: "DeepSeek V4.1 Flash",
            quota: Some(" · 5h 4% (2h 57m) · 7d 16% (2d 8h) · mo 44% (14d 19h)"),
            color: false,
            theme: &render::DRACULA,
        });
        assert!(
            line.ends_with(
                " · OpenCode Go · DeepSeek V4.1 Flash · 5h 4% (2h 57m) · 7d 16% (2d 8h) · mo 44% (14d 19h)]"
            ),
            "{line}"
        );
    }

    #[test]
    fn footer_shows_the_cache_hit_rate_of_the_turn() {
        let line = footer(Footer {
            usage: &usage(100, 9_000, 1_000),
            window: 1_048_576,
            place: "~/gp/yi",
            branch: None,
            plan: false,
            provider: "DeepSeek",
            model: "DeepSeek Flash",
            quota: None,
            color: false,
            theme: &render::DRACULA,
        });
        assert!(line.contains("缓存 10%"), "命中 1000 / 输入 10000：{line}");
    }

    #[test]
    fn footer_omits_the_branch_when_there_is_none() {
        let line = footer(Footer {
            usage: &usage(0, 0, 0),
            window: 1_048_576,
            place: "~/gp/yi",
            branch: None,
            plan: false,
            provider: "DeepSeek",
            model: "DeepSeek Flash",
            quota: None,
            color: false,
            theme: &render::DRACULA,
        });
        assert_eq!(line, "[~/gp/yi · 0% · DeepSeek · DeepSeek Flash]");
    }

    #[test]
    fn project_paths_under_home_get_a_tilde() {
        let home = Path::new("/Users/xsh");
        assert_eq!(shorten("/Users/xsh/gp/yi", Some(home)), "~/gp/yi");
        assert_eq!(shorten("/Users/xsh", Some(home)), "~");
        assert_eq!(shorten("/opt/tmp", Some(home)), "/opt/tmp");
        assert_eq!(shorten("/opt/tmp", None), "/opt/tmp");
    }
}
