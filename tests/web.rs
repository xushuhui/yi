//! 网页服务的认证、列表和命令队列；不启动模型，也不碰网络供应商。

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use serde_json::Value;
use yi::session::{Session, Usage};
use yi::web::{self, Status};

fn home(tag: &str) -> std::path::PathBuf {
    let home = std::env::temp_dir().join(format!("yi-web-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(home.join("sessions/proj")).expect("建目录");
    home
}

fn cookie(response: &ureq::http::Response<ureq::Body>) -> String {
    response
        .headers()
        .get("set-cookie")
        .and_then(|value| value.to_str().ok())
        .and_then(|raw| raw.split(';').next())
        .unwrap_or("")
        .to_string()
}

fn json(response: &mut ureq::http::Response<ureq::Body>) -> Value {
    let text = response.body_mut().read_to_string().expect("读响应");
    serde_json::from_str(&text).expect("JSON")
}

#[test]
fn the_web_api_requires_the_token_and_lists_sessions() {
    let home = home("api");
    let path = home.join("sessions/proj/session.jsonl");
    let mut session = Session::open(&path, "/tmp/proj", "m", "auto").expect("建会话");
    session.append_user("手机上看这条").expect("记用户");
    session
        .append_assistant("收到".into(), None, vec![], Usage::default())
        .expect("记回答");
    drop(session);

    let server = web::start(&home, 0, Arc::new(AtomicBool::new(false))).expect("起网页");
    let base = format!("http://127.0.0.1:{}", server.port());
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into();

    let unauth = agent
        .get(format!("{base}/api/sessions"))
        .call()
        .expect("请求");
    assert_eq!(unauth.status(), 401);

    let auth = agent
        .post(format!("{base}/api/auth"))
        .header("Content-Type", "application/json")
        .send(format!("{{\"token\":\"{}\"}}", server.token()))
        .expect("认证");
    assert_eq!(auth.status(), 200);
    let header = cookie(&auth);

    let mut list = agent
        .get(format!("{base}/api/sessions"))
        .header("Cookie", &header)
        .call()
        .expect("列表");
    assert_eq!(list.status(), 200);
    let body = json(&mut list);
    let sessions = body["sessions"].as_array().expect("会话数组");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["title"], "手机上看这条");
    assert_eq!(sessions[0]["current"], false);
}

#[test]
fn a_prompt_goes_into_the_main_thread_queue() {
    let home = home("queue");
    let path = home.join("sessions/proj/session.jsonl");
    let mut session = Session::open(&path, "/tmp/proj", "m", "auto").expect("建会话");
    session.append_user("先有一句").expect("记用户");
    drop(session);

    let server = web::start(&home, 0, Arc::new(AtomicBool::new(false))).expect("起网页");
    server
        .hub
        .set_snapshot(&path, "/tmp/proj", Vec::new(), Status::default());
    let base = format!("http://127.0.0.1:{}", server.port());
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into();
    let auth = agent
        .post(format!("{base}/api/auth"))
        .header("Content-Type", "application/json")
        .send(format!("{{\"token\":\"{}\"}}", server.token()))
        .expect("认证");
    let header = cookie(&auth);
    let id = yi::web::session_id(&path);

    let mut state = agent
        .get(format!("{base}/api/sessions/{id}/state"))
        .header("Cookie", &header)
        .call()
        .expect("状态");
    assert_eq!(state.status(), 200);
    let body = json(&mut state);
    assert!(body["version"].as_u64().is_some());
    assert_eq!(body["view"]["id"], id);

    let prompt = agent
        .post(format!("{base}/api/sessions/{id}/prompt"))
        .header("Cookie", &header)
        .header("Content-Type", "application/json")
        .send("{\"text\":\"手机发来的\"}".to_string())
        .expect("发消息");
    assert_eq!(prompt.status(), 202);
    match server.hub.take_command() {
        Some(yi::web::WebCommand::Prompt { path: queued, text }) => {
            assert_eq!(
                queued.canonicalize().expect("规范化"),
                path.canonicalize().expect("规范化")
            );
            assert_eq!(text, "手机发来的");
        }
        _ => panic!("没有拿到网页命令"),
    }
}
