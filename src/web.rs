//! 手机网页：会话列表、详情、SSE 事件和命令队列。
//!
//! 网页只是另一个入口，不是第二个 Agent：所有模型调用和工具执行仍然发生在
//! 主线程。网页线程只做三件事——认证、把命令放进队列、把主线程广播的事件
//! 写给浏览器。这样就不需要异步运行时，也不会出现两个线程同时写会话。
//!
//! 绑定地址是 `0.0.0.0`；外网靠 Cloudflare Tunnel 之类把 HTTPS 终止在隧道
//! 层。令牌每次启动随机生成，只放内存；网页用 URL 片段换 HttpOnly Cookie。
//! 设计取舍见 `docs/adr/0022-phone-web-session.md`。

use std::collections::VecDeque;
use std::io::{IsTerminal, Read};
use std::net::UdpSocket;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use qrcodegen::{QrCode, QrCodeEcc};
use serde::Serialize;
use serde_json::{Value, json};
use tiny_http::{Header, Request, Response, Server, StatusCode};

use crate::session::{self, WebMessage};
use crate::{Error, Result};

const COOKIE: &str = "yi_web";
const MAX_BODY: usize = 64 * 1024;

/// 网页线程看到的状态快照。
#[derive(Serialize, Clone, Default)]
pub struct Status {
    pub busy: bool,
    pub plan: bool,
    pub provider: String,
    pub model: String,
    pub context_percent: u64,
}

/// 主线程要处理的网页命令。`Prompt` 可以是一句话，也可以是以 `/` 开头的命令。
pub enum WebCommand {
    Activate {
        path: PathBuf,
        reply: SyncSender<std::result::Result<(), String>>,
    },
    Prompt {
        path: PathBuf,
        text: String,
    },
}

struct State {
    active: Option<PathBuf>,
    cwd: String,
    messages: Vec<WebMessage>,
    /// 当前轮已经输出、但还没落进会话文件的正文；重连时补在快照末尾。
    live: String,
    status: Status,
    /// `/tree <序号>` 产生的预填文字与它对应的版本。
    draft: Option<(String, u64)>,
    /// 每次状态变化加一，网页据此判断要不要重画。
    version: u64,
}

pub struct WebHub {
    home: PathBuf,
    token: String,
    wake: Arc<AtomicBool>,
    state: Mutex<State>,
    commands: Mutex<VecDeque<WebCommand>>,
}

pub struct WebServer {
    pub hub: Arc<WebHub>,
    token: String,
    url: String,
    port: u16,
}

impl WebServer {
    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// 启动时把网址、令牌、隧道命令和二维码打到终端。
    pub fn print_ready(&self) {
        println!("\n网页已开启：{}", self.url);
        println!("令牌：{}", self.token);
        println!(
            "外网（可选）：cloudflared tunnel --url http://127.0.0.1:{}",
            self.port
        );
        match QrCode::encode_text(&self.url, QrCodeEcc::Medium) {
            Ok(qr) => {
                let rows = qr_rows(&qr);
                if std::io::stdout().is_terminal() {
                    // 二维码要深色模块、浅色底；终端默认是浅字深底，整体反色才扫得动。
                    // 每行补一个重置和 `ESC[K`：只写二维码宽度会留下这一行右侧的旧文字。
                    println!();
                    for row in rows {
                        // 先清整行再画：否则二维码只覆盖左侧，行尾会露出上一屏的文字。
                        println!("\x1b[2K\x1b[30;47m{row}\x1b[0m\x1b[K");
                    }
                    println!();
                } else {
                    for row in rows {
                        println!("{row}");
                    }
                }
            }
            Err(err) => println!("（二维码生成失败：{err}；直接打开上面的网址即可）"),
        }
    }
}

/// 绑定 0.0.0.0，返回实际端口、网址和令牌。
pub fn start(home: &Path, port: u16, wake: Arc<AtomicBool>) -> Result<WebServer> {
    let token = random_token()?;
    let hub = Arc::new(WebHub {
        home: home.to_path_buf(),
        token: token.clone(),
        wake,
        state: Mutex::new(State {
            active: None,
            cwd: String::new(),
            messages: Vec::new(),
            live: String::new(),
            status: Status::default(),
            draft: None,
            version: 0,
        }),
        commands: Mutex::new(VecDeque::new()),
    });
    let server = Server::http(("0.0.0.0", port))
        .map_err(|err| Error::Config(format!("网页端口 {port} 打不开：{err}")))?;
    let actual = server
        .server_addr()
        .to_ip()
        .map(|addr| addr.port())
        .unwrap_or(port);
    let serving = Arc::clone(&hub);
    thread::spawn(move || serve(server, serving));
    let url = format!("http://{}:{}/#{}", lan_ip(), actual, token);
    Ok(WebServer {
        hub,
        token,
        url,
        port: actual,
    })
}

impl WebHub {
    /// 切换或启动后替换整份快照；当前轮的临时正文同时清空。
    pub fn set_snapshot(&self, path: &Path, cwd: &str, messages: Vec<WebMessage>, status: Status) {
        let mut state = lock(&self.state);
        state.active = Some(path.to_path_buf());
        state.cwd = cwd.to_string();
        state.messages = messages;
        state.live.clear();
        state.status = status;
        state.draft = None;
        state.version = state.version.wrapping_add(1);
    }

    /// 一轮结束或命令执行完：用会话里的正式消息替换临时状态。
    pub fn refresh(&self, messages: Vec<WebMessage>, status: Status) {
        let mut state = lock(&self.state);
        state.messages = messages;
        state.live.clear();
        state.status = status;
        state.draft = None;
        state.version = state.version.wrapping_add(1);
    }

    /// 只改状态栏，不动消息。
    pub fn set_status(&self, status: Status) {
        let mut state = lock(&self.state);
        state.status = status;
        state.version = state.version.wrapping_add(1);
    }

    /// 新的一轮开始：把用户消息放进快照。
    pub fn turn_started(&self, _source: &str, text: &str) {
        let mut state = lock(&self.state);
        state.messages.push(WebMessage::User {
            text: text.to_string(),
        });
        state.live.clear();
        state.status.busy = true;
        state.version = state.version.wrapping_add(1);
    }

    pub fn text(&self, text: &str) {
        let mut state = lock(&self.state);
        state.live.push_str(text);
        state.version = state.version.wrapping_add(1);
    }

    pub fn tool_call(&self, name: &str, summary: &str) {
        let mut state = lock(&self.state);
        state.messages.push(WebMessage::Tool {
            name: name.to_string(),
            detail: summary.to_string(),
        });
        state.version = state.version.wrapping_add(1);
    }

    pub fn tool_result(&self, name: &str, note: &str, failed: bool) {
        if note.is_empty() {
            return;
        }
        let mut state = lock(&self.state);
        state.messages.push(WebMessage::Notice {
            text: format!("{name}：{note}{}", if failed { "（失败）" } else { "" }),
        });
        state.version = state.version.wrapping_add(1);
    }

    pub fn notice(&self, text: &str) {
        let mut state = lock(&self.state);
        state.messages.push(WebMessage::Notice {
            text: text.to_string(),
        });
        state.version = state.version.wrapping_add(1);
    }

    /// 列表页自己轮询；这里只让详情页重新取一次快照。
    pub fn sessions_changed(&self) {
        let mut state = lock(&self.state);
        state.version = state.version.wrapping_add(1);
    }

    /// 把 `/tree <序号>` 的预填文字交给网页输入框；网页只应用一次。
    pub fn draft(&self, text: &str) {
        let mut state = lock(&self.state);
        state.version = state.version.wrapping_add(1);
        state.draft = Some((text.to_string(), state.version));
    }

    pub fn take_command(&self) -> Option<WebCommand> {
        lock(&self.commands).pop_front()
    }

    fn active_path(&self) -> Option<PathBuf> {
        lock(&self.state).active.clone()
    }

    fn enqueue(&self, command: WebCommand) {
        lock(&self.commands).push_back(command);
        // 空闲时让 reedline 带着缓冲区返回主循环；干活时这个标志留到轮末。
        self.wake.store(true, Ordering::Relaxed);
    }

    fn snapshot(&self) -> Value {
        let state = lock(&self.state);
        snapshot_value(&state)
    }
}

fn serve(server: Server, hub: Arc<WebHub>) {
    for request in server.incoming_requests() {
        let hub = Arc::clone(&hub);
        thread::spawn(move || handle(request, hub));
    }
}

fn handle(request: Request, hub: Arc<WebHub>) {
    let method = request.method().as_str().to_string();
    let url = request.url().split('?').next().unwrap_or("/").to_string();

    if method == "POST" && !same_origin(&request) {
        respond_json(request, 403, json!({ "error": "跨站请求被拒绝" }));
        return;
    }

    if url == "/api/auth" && method == "POST" {
        handle_auth(request, &hub);
        return;
    }
    if !url.starts_with("/api/") {
        // 页面本身可以公开加载；真正的数据接口要 Cookie。
        let body = include_str!("web.html");
        let mut response = Response::from_string(body);
        if let Ok(header) = Header::from_bytes("Content-Type", "text/html; charset=utf-8") {
            response.add_header(header);
        }
        let _ = request.respond(response);
        return;
    }
    if !authorized(&request, &hub) {
        respond_json(request, 401, json!({ "error": "需要令牌" }));
        return;
    }

    if url == "/api/sessions" && method == "GET" {
        handle_sessions(request, &hub);
        return;
    }
    let Some(rest) = url.strip_prefix("/api/sessions/") else {
        respond_json(request, 404, json!({ "error": "没有这个接口" }));
        return;
    };
    let mut parts = rest.split('/');
    let Some(id) = parts.next() else {
        respond_json(request, 404, json!({ "error": "缺少会话" }));
        return;
    };
    let Some(path) = resolve_session(&hub.home, id) else {
        respond_json(request, 404, json!({ "error": "会话不存在" }));
        return;
    };
    match (method.as_str(), parts.next()) {
        ("GET", Some("state")) => handle_state(request, &hub, &path),
        ("POST", Some("activate")) => handle_activate(request, &hub, &path),
        ("POST", Some("prompt")) => handle_prompt(request, &hub, &path),
        ("POST", Some("cancel")) => handle_cancel(request, &hub, &path),
        _ => respond_json(request, 404, json!({ "error": "没有这个接口" })),
    }
}

fn handle_auth(mut request: Request, hub: &WebHub) {
    let body = read_body(&mut request);
    let given = serde_json::from_str::<Value>(&body).ok().and_then(|value| {
        value
            .get("token")
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    let Some(given) = given else {
        respond_json(request, 400, json!({ "error": "缺少令牌" }));
        return;
    };
    if !same_token(&given, &hub.token) {
        respond_json(request, 401, json!({ "error": "令牌不对" }));
        return;
    }
    let cookie = format!("{COOKIE}={}; HttpOnly; SameSite=Strict; Path=/", hub.token);
    let Ok(header) = Header::from_bytes("Set-Cookie", cookie) else {
        respond_json(request, 500, json!({ "error": "会话 Cookie 生成失败" }));
        return;
    };
    let mut response = Response::from_string("{\"ok\":true}");
    response.add_header(header);
    if let Ok(content) = Header::from_bytes("Content-Type", "application/json") {
        response.add_header(content);
    }
    let _ = request.respond(response);
}

fn handle_sessions(request: Request, hub: &WebHub) {
    let active = hub.active_path();
    let list: Vec<Value> = session::summaries(&hub.home, active.as_deref())
        .into_iter()
        .map(|item| {
            json!({
                "id": session_id(&item.path),
                "title": item.title,
                "cwd": item.cwd,
                "project": project_name(&item.cwd),
                "updated_ms": item.updated_ms,
                "messages": item.messages,
                "locked": item.locked,
                "current": item.current,
            })
        })
        .collect();
    respond_json(request, 200, json!({ "sessions": list }));
}

fn handle_activate(request: Request, hub: &WebHub, path: &Path) {
    if let Some(active) = hub.active_path()
        && same_path(&active, path)
    {
        respond_json(request, 200, json!({ "ok": true }));
        return;
    }
    if lock(&hub.state).status.busy {
        respond_json(request, 409, json!({ "error": "正在跑一轮，结束后再切换" }));
        return;
    }
    let (tx, rx) = mpsc::sync_channel(1);
    hub.enqueue(WebCommand::Activate {
        path: path.to_path_buf(),
        reply: tx,
    });
    match rx.recv_timeout(Duration::from_secs(15)) {
        Ok(Ok(())) => respond_json(request, 200, json!({ "ok": true })),
        Ok(Err(err)) => respond_json(request, 409, json!({ "error": err })),
        Err(_) => respond_json(request, 202, json!({ "ok": true, "pending": true })),
    }
}

fn handle_prompt(mut request: Request, hub: &WebHub, path: &Path) {
    if !active_is(hub, path) {
        respond_json(request, 409, json!({ "error": "先进入这条会话" }));
        return;
    }
    let body = read_body(&mut request);
    let text = serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|value| {
            value
                .get("text")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default();
    let text = text.trim().to_string();
    if text.is_empty() {
        respond_json(request, 400, json!({ "error": "消息是空的" }));
        return;
    }
    if text.chars().count() > 16_000 {
        respond_json(request, 400, json!({ "error": "消息太长" }));
        return;
    }
    let queued = lock(&hub.state).status.busy;
    hub.enqueue(WebCommand::Prompt {
        path: path.to_path_buf(),
        text,
    });
    respond_json(request, 202, json!({ "ok": true, "queued": queued }));
}

fn handle_cancel(request: Request, hub: &WebHub, path: &Path) {
    if !active_is(hub, path) {
        respond_json(request, 409, json!({ "error": "先进入这条会话" }));
        return;
    }
    crate::cancel::request();
    hub.notice("已请求停止当前轮");
    respond_json(request, 202, json!({ "ok": true }));
}

fn handle_state(request: Request, hub: &WebHub, path: &Path) {
    if !active_is(hub, path) {
        respond_json(request, 409, json!({ "error": "先进入这条会话" }));
        return;
    }
    respond_json(request, 200, hub.snapshot());
}

fn active_is(hub: &WebHub, path: &Path) -> bool {
    hub.active_path()
        .is_some_and(|active| same_path(&active, path))
}

fn same_path(a: &Path, b: &Path) -> bool {
    a == b
        || match (a.canonicalize(), b.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
}

fn handle_auth_cookie(request: &Request) -> Option<String> {
    let raw = header_value(request, "cookie")?;
    for part in raw.split(';') {
        let part = part.trim();
        if let Some(value) = part.strip_prefix(&format!("{COOKIE}=")) {
            return Some(value.to_string());
        }
    }
    None
}

fn authorized(request: &Request, hub: &WebHub) -> bool {
    handle_auth_cookie(request).is_some_and(|token| same_token(&token, &hub.token))
}

fn same_origin(request: &Request) -> bool {
    let Some(origin) = header_value(request, "origin") else {
        return true;
    };
    let Some(host) =
        header_value(request, "x-forwarded-host").or_else(|| header_value(request, "host"))
    else {
        return false;
    };
    let host = host.split(':').next().unwrap_or("");
    let origin_host = origin
        .split("://")
        .nth(1)
        .and_then(|rest| rest.split('/').next())
        .and_then(|rest| rest.split(':').next())
        .unwrap_or("");
    host.eq_ignore_ascii_case(origin_host)
}

fn header_value(request: &Request, name: &str) -> Option<String> {
    request
        .headers()
        .iter()
        .find(|header| header.field.as_str().as_str().eq_ignore_ascii_case(name))
        .map(|header| header.value.as_str().to_string())
}

fn read_body(request: &mut Request) -> String {
    let mut body = String::new();
    let _ = request
        .as_reader()
        .take(MAX_BODY as u64)
        .read_to_string(&mut body);
    body
}

fn respond_json(request: Request, status: u16, value: Value) {
    let body = match serde_json::to_vec(&value) {
        Ok(body) => body,
        Err(_) => b"{\"error\":\"json\"}".to_vec(),
    };
    let mut response = Response::from_data(body).with_status_code(StatusCode(status));
    if let Some(value) = header("Content-Type", "application/json; charset=utf-8") {
        response.add_header(value);
    }
    if let Some(value) = header("Cache-Control", "no-store") {
        response.add_header(value);
    }
    if status == 401
        && let Some(value) = header("WWW-Authenticate", "Cookie")
    {
        response.add_header(value);
    }
    let _ = request.respond(response);
}

fn header(name: &str, value: &str) -> Option<Header> {
    Header::from_bytes(name, value).ok()
}

fn snapshot_value(state: &State) -> Value {
    let mut messages = state.messages.clone();
    if !state.live.is_empty() {
        messages.push(WebMessage::Assistant {
            text: state.live.clone(),
        });
    }
    json!({
        "version": state.version,
        "draft": state.draft.as_ref().map(|(text, version)| json!({
            "text": text,
            "version": version,
        })),
        "view": {
            "id": state.active.as_deref().map(session_id).unwrap_or_default(),
            "cwd": state.cwd,
            "project": project_name(&state.cwd),
            "title": title(&state.messages),
            "messages": messages,
            "status": state.status,
        }
    })
}

fn title(messages: &[WebMessage]) -> String {
    for message in messages {
        if let WebMessage::User { text } = message {
            let line = text.lines().next().unwrap_or("").trim();
            if !line.is_empty() {
                let mut out: String = line.chars().take(60).collect();
                if line.chars().count() > 60 {
                    out.push('…');
                }
                return out;
            }
        }
    }
    "（空会话）".to_string()
}

fn project_name(cwd: &str) -> String {
    Path::new(cwd)
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| cwd.to_string())
}

pub fn session_id(path: &Path) -> String {
    let mut out = String::with_capacity(path.as_os_str().as_bytes().len() * 2);
    for byte in path.as_os_str().as_bytes() {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn resolve_session(home: &Path, id: &str) -> Option<PathBuf> {
    if !id.len().is_multiple_of(2) {
        return None;
    }
    let mut bytes = Vec::with_capacity(id.len() / 2);
    for index in (0..id.len()).step_by(2) {
        let pair = &id.as_bytes()[index..index + 2];
        let text = std::str::from_utf8(pair).ok()?;
        bytes.push(u8::from_str_radix(text, 16).ok()?);
    }
    let path = PathBuf::from(std::ffi::OsString::from_vec(bytes));
    let root = home.join("sessions").canonicalize().ok()?;
    let path = path.canonicalize().ok()?;
    if !path.starts_with(&root) || !is_session_path(&path) {
        return None;
    }
    Some(path)
}

fn is_session_path(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    name == "session.jsonl" || (name.starts_with("session-") && name.ends_with(".jsonl"))
}

fn random_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    let mut file = std::fs::File::open("/dev/urandom")?;
    file.read_exact(&mut bytes)?;
    let mut out = String::with_capacity(64);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    Ok(out)
}

fn same_token(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

fn lan_ip() -> String {
    let Ok(socket) = UdpSocket::bind("0.0.0.0:0") else {
        return "127.0.0.1".to_string();
    };
    if socket.connect("192.0.2.1:9").is_err() {
        return "127.0.0.1".to_string();
    }
    socket
        .local_addr()
        .ok()
        .map(|addr| addr.ip().to_string())
        .filter(|ip| ip != "0.0.0.0" && ip != "127.0.0.1")
        .unwrap_or_else(|| "127.0.0.1".to_string())
}

fn qr_rows(qr: &QrCode) -> Vec<String> {
    let border = 2;
    let size = qr.size();
    let mut rows = Vec::new();
    let mut y = -border;
    while y < size + border {
        let mut row = String::new();
        let mut x = -border;
        while x < size + border {
            let top = module(qr, x, y);
            let bottom = module(qr, x, y + 1);
            row.push(match (top, bottom) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            });
            x += 1;
        }
        rows.push(row);
        y += 2;
    }
    rows
}

fn module(qr: &QrCode, x: i32, y: i32) -> bool {
    x >= 0 && y >= 0 && x < qr.size() && y < qr.size() && qr.get_module(x, y)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}
