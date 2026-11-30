//! 后台命令单独一个测试进程：作业表是进程级全局状态，和别的工具用例并行时，
//! 别的轮次会把这条作业的输出提前取走。

mod common;

use std::path::Path;

use common::*;
use serde_json::json;
use yi::agent::Agent;

fn open_agent(port: u16, home: &Path, workspace: &Path) -> Agent {
    let mut last = String::new();
    for _ in 0..1000 {
        match Agent::new(
            &config(port, home, None),
            &workspace.to_string_lossy(),
            &session_path(home),
        ) {
            Ok(agent) => return agent,
            Err(err) if err.to_string().contains("已经有 yi 在运行") => {
                last = err.to_string();
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(err) => panic!("打开会话：{err}"),
        }
    }
    panic!("打开会话：{last}")
}

fn last_tool_output(home: &Path) -> String {
    session_entries(home)
        .iter()
        .filter(|entry| entry["message"]["role"] == "tool")
        .filter_map(|entry| entry["message"]["content"].as_str())
        .next_back()
        .unwrap_or_default()
        .to_string()
}

#[test]
fn a_background_command_returns_at_once_and_reports_on_the_next_turn() {
    let home = temp_home("bg-home");
    let ws = temp_home("bg-ws");

    let server = start_server(vec![
        tool_response(&[(
            "c1",
            "bash",
            json!({ "command": "sleep 1; echo bg-ok", "background": true }),
        )]),
        plain_response(&["ok1"]),
        plain_response(&["ok2"]),
    ]);
    let mut agent = open_agent(server.port, &home, &ws);

    let (text, _, _) = collect(&mut agent, "后台跑一下");
    assert_eq!(text, "ok1", "后台命令不该拖住这一轮");
    let out = last_tool_output(&home);
    assert!(out.contains("已转入后台"), "{out}");

    std::thread::sleep(std::time::Duration::from_millis(3000));
    let (text2, _, _) = collect(&mut agent, "继续");
    assert_eq!(text2, "ok2");

    let delivered = session_entries(&home).iter().any(|entry| {
        entry["message"]["content"]
            .as_str()
            .is_some_and(|content| content.contains("后台作业") && content.contains("bg-ok"))
    });
    assert!(delivered, "下一轮要把后台输出带进会话");
}
