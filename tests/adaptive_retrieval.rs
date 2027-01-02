use serde_json::{json, Value};
use tokensave_mcp::hooks::evaluate_claude_pre_tool_use;

#[test]
fn explicit_strict_grep_takes_priority() -> Result<(), Box<dyn std::error::Error>> {
    // Keep process-wide environment changes out of concurrent tests.
    if std::env::var_os("TEST_ADAPTIVE_CHILD").is_none() {
        let output = std::process::Command::new(std::env::current_exe()?)
            .env("TEST_ADAPTIVE_CHILD", "1")
            .env("TOKENSAVE_ADAPTIVE_RETRIEVAL", "1")
            .env("TOKENSAVE_CLAUDE_STRICT_GREP", "1")
            .env_remove("TOKENSAVE_DISABLE_GREP_HOOK")
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        return Ok(());
    }
    let tmp = tempfile::tempdir()?;
    std::fs::write(tmp.path().join("lib.rs"), "pub fn run_job() {}")?;
    tokio::runtime::Runtime::new()?.block_on(async {
        let graph = tokensave_mcp::tokensave::TokenSave::init(tmp.path()).await?;
        graph.index_all().await
    })?;
    let run =
        |name, input| {
            evaluate_claude_pre_tool_use(&json!({
        "cwd":tmp.path(),"hook_event_name":"PreToolUse","tool_name":name,"tool_input":input
    }).to_string())
        };
    let deny: Value = serde_json::from_str(&run(
        "Grep",
        json!({"pattern":"run_job","output_mode":"content"}),
    ))?;
    assert_eq!(deny["permission"], "deny");
    assert_eq!(run("Bash", json!({"command":"rg -F run_job ."})), "");
    // A cold probe on a busy runner may legitimately fail open at 50 ms.
    // Retry only neutral replies and still require valid, non-blocking advice.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    let hint: Value = loop {
        let reply = run("Agent", json!({"prompt":"definition of run_job"}));
        if !reply.is_empty() {
            break serde_json::from_str(&reply)?;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no adaptive advice received"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert!(hint["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .is_some_and(|s| s.contains("tokensave_search") && s.contains("graph_root=")));
    assert!(hint["hookSpecificOutput"]
        .get("permissionDecision")
        .is_none());
    Ok(())
}
