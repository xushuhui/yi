//! 仓库的硬约束：工具顺序、不能引入异步运行时。
//!
//! 工具顺序变了会打掉供应商的前缀缓存；异步运行时会改变整个执行模型。

use serde_json::Value;

fn tool_names(definitions: &Value) -> Vec<String> {
    definitions
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn the_tool_order_stays_stable_for_the_prefix_cache() {
    let without_search = tool_names(&yi::tools::Tools::definitions(false));
    assert_eq!(
        without_search,
        [
            "read", "write", "edit", "bash", "grep", "lsp", "glob", "task"
        ],
        "工具顺序变化会让每次请求的前缀失效；顺序是有意固定的"
    );
    let with_search = tool_names(&yi::tools::Tools::definitions(true));
    assert_eq!(
        with_search,
        [
            "read",
            "write",
            "edit",
            "bash",
            "grep",
            "lsp",
            "glob",
            "task",
            "web_search"
        ],
        "web_search 只在有密钥时出现，并且永远追加在最后"
    );
}

#[test]
fn no_async_runtime_is_added_without_changing_the_execution_model() {
    const MANIFEST: &str = include_str!("../Cargo.toml");
    for forbidden in ["tokio", "async-std", "smol", "futures"] {
        assert!(
            !MANIFEST.lines().any(|line| {
                let line = line.trim();
                !line.starts_with('#') && line.starts_with(forbidden)
            }),
            "执行模型是线程 + mpsc；不要引入 {forbidden}"
        );
    }
}
