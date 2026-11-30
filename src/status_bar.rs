//! 终端底栏：用滚动区域（`DECSTBM`）把最后一行划出来，常驻显示状态与页脚。
//!
//! 为什么不是另起一条打印行：行式输出里它会随内容滚走，做不到“常驻”。
//! 这里只占用最后一行，内容仍在上面原生滚动，复制、搜索、滚轮都不受影响。
//!
//! 工作标记照 omp：空闲是 `yi`，一轮进行中是旋转帧（`⠋`），其余字段照常
//! 显示。见 ADR-0021。
//!
//! 行编辑器在每次读一行时会从光标处清到屏幕底部（`ESC[J`），把底栏一起擦掉。
//! 所以底栏状态放在 `Arc<Mutex<..>>` 里，主流程和 reedline 的空闲回调共用一个
//! 句柄：编辑器每次画完提示符，回调都无条件补画一次。不能等「脏了再画」或
//! 定时兜底——打字时每次按键都会擦掉底栏，等下一轮再画就会看见它一阵阵消失。

use std::io::{self, IsTerminal, Write};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::render::{self, Theme};

/// 与标题转圈共用的一套盲文帧，也是 omp 的 activity 帧。
const FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// 常驻底部的一行。克隆出去的句柄与主流程共享同一份状态。
#[derive(Clone)]
pub struct BottomBar {
    state: Arc<Mutex<State>>,
}

struct State {
    enabled: bool,
    rows: usize,
    cols: usize,
    content: String,
    working_since: Option<Instant>,
    last: Option<(u64, u64)>,
    region_set: bool,
    finished: bool,
}

impl BottomBar {
    pub fn new(color: bool) -> BottomBar {
        let (rows, cols) = size().unwrap_or((0, 80));
        BottomBar {
            state: Arc::new(Mutex::new(State {
                enabled: color && io::stdout().is_terminal() && rows >= 3,
                rows,
                cols,
                content: String::new(),
                working_since: None,
                last: None,
                region_set: false,
                finished: false,
            })),
        }
    }

    pub fn enabled(&self) -> bool {
        self.lock().enabled
    }

    pub fn set_content(&self, content: String) {
        self.lock().content = content;
    }

    pub fn setup(&self, theme: &Theme) -> String {
        self.draw(theme)
    }

    pub fn start(&self, theme: &Theme) -> String {
        {
            let mut state = self.lock();
            state.working_since = Some(Instant::now());
            state.last = None;
        }
        self.draw(theme)
    }

    pub fn stop(&self, theme: &Theme) -> String {
        {
            let mut state = self.lock();
            state.working_since = None;
            state.last = None;
        }
        self.draw(theme)
    }

    /// 窗口尺寸变过才重画；主循环每轮/每条命令检查一次。
    pub fn refresh(&self, theme: &Theme) -> String {
        {
            let state = self.lock();
            if !state.enabled {
                return String::new();
            }
            if size().is_some_and(|(rows, cols)| rows == state.rows && cols == state.cols) {
                return String::new();
            }
        }
        self.draw(theme)
    }

    /// reedline 的空闲回调：编辑器每次重画提示符都会从光标处清到屏幕底部，
    /// 底栏因此被擦掉；这里无条件补回来，不能等 300 毫秒兜底，否则打字时
    /// 底栏会一阵一阵地空掉。
    pub fn idle(&self, theme: &Theme) -> String {
        if !self.lock().enabled {
            return String::new();
        }
        self.draw(theme)
    }

    /// 工作中按终端时钟刷新旋转帧；同一帧不重复输出。
    pub fn tick(&self, theme: &Theme) -> String {
        {
            let state = self.lock();
            let Some(since) = state.working_since else {
                return String::new();
            };
            let elapsed = since.elapsed();
            let key = (elapsed.as_millis() as u64 / 100, elapsed.as_secs());
            if state.last == Some(key) {
                return String::new();
            }
            drop(state);
            self.lock().last = Some(key);
        }
        self.draw(theme)
    }

    pub fn finish(&self) -> String {
        let mut state = self.lock();
        if !state.enabled || state.finished {
            return String::new();
        }
        state.finished = true;
        format!(
            "\x1b[r\x1b7\x1b[{};1H\x1b[2K\x1b8\x1b[?25h",
            state.rows.max(1)
        )
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn draw(&self, theme: &Theme) -> String {
        let mut state = self.lock();
        if !state.enabled {
            return String::new();
        }
        let (rows, cols) = match size() {
            Some(size) => size,
            None => return String::new(),
        };
        if rows < 3 {
            state.enabled = false;
            return String::from("\x1b[r");
        }
        let mut out = String::new();
        if rows != state.rows || !state.region_set {
            out.push_str("\x1b[r");
            out.push_str(&format!("\x1b[1;{}r", rows - 1));
            state.region_set = true;
        }
        state.rows = rows;
        state.cols = cols;
        let (marker, color) = marker(&state, theme);
        out.push_str(&format!("\x1b7\x1b[{rows};1H"));
        out.push_str(&render::bar_line(
            &marker,
            color,
            &state.content,
            cols,
            true,
        ));
        out.push_str("\x1b8");
        out
    }
}

impl Drop for State {
    /// 崩溃与提前返回也走这里：至少把边距恢复、底栏清掉，不把终端留在受限区域里。
    fn drop(&mut self) {
        if !self.enabled || self.finished {
            return;
        }
        let out = format!(
            "\x1b[r\x1b7\x1b[{};1H\x1b[2K\x1b8\x1b[?25h",
            self.rows.max(1)
        );
        let mut stdout = io::stdout();
        let _ = stdout.write_all(out.as_bytes());
        let _ = stdout.flush();
    }
}

fn marker(state: &State, theme: &Theme) -> (String, &'static str) {
    match state.working_since {
        None => ("yi".to_string(), theme.muted),
        Some(since) => {
            let frame = FRAMES[(since.elapsed().as_millis() as usize / 100) % FRAMES.len()];
            (frame.to_string(), theme.heading)
        }
    }
}

/// 终端行列（标准输出）；拿不到就是 `None`。
fn size() -> Option<(usize, usize)> {
    unsafe {
        if libc::isatty(libc::STDOUT_FILENO) != 1 {
            return None;
        }
        let mut size: libc::winsize = std::mem::zeroed();
        if libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) != 0 {
            return None;
        }
        if size.ws_row == 0 || size.ws_col == 0 {
            return None;
        }
        Some((size.ws_row as usize, size.ws_col as usize))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_working_marker_is_only_the_spinner() {
        let bar = BottomBar::new(false);
        let mut state = bar.lock();
        assert_eq!(marker(&state, &render::DRACULA).0, "yi");
        state.working_since = Some(Instant::now());
        let working = marker(&state, &render::DRACULA).0;
        assert_eq!(working.chars().count(), 1, "{working:?}");
        assert!(
            FRAMES.contains(&working.chars().next().unwrap()),
            "{working:?}"
        );
    }

    #[test]
    fn a_disabled_bar_writes_nothing() {
        let bar = BottomBar::new(false);
        let theme = render::DRACULA;
        assert!(!bar.enabled());
        assert_eq!(bar.setup(&theme), "");
        assert_eq!(bar.start(&theme), "");
        assert_eq!(bar.tick(&theme), "");
        assert_eq!(bar.finish(), "");
    }
}
