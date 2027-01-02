//! Optional advice on research requests. An explicit native operation already
//! specifies its required match semantics, so never probe or redirect it.
use super::{build_search_advice, fallback_allowed, is_pure_identifier, HookEnv, Value};
use crate::{
    branch, branch_meta,
    context::read_cache::file_mtime_ns,
    db::Database,
    types::{EdgeKind, NodeKind},
};
use std::time::{Duration, Instant};

static BUSY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
use std::sync::atomic::Ordering;
struct Permit;
impl Drop for Permit {
    fn drop(&mut self) {
        BUSY.store(false, Ordering::Release);
    }
}

pub(super) fn enabled() -> bool {
    std::env::var("TOKENSAVE_ADAPTIVE_RETRIEVAL").is_ok_and(|v| v == "1")
}

pub(super) fn evaluate(event: &Value, input: &Value, env: &HookEnv) -> String {
    let outcome = advice(event, input, env);
    crate::debug_log::event(
        crate::debug_log::Level::Debug,
        "hook",
        "retrieval_route",
        || {
            serde_json::json!({"reason": outcome.as_ref().copied().unwrap_or_else(|reason| reason),
            "decision": if outcome.is_ok() {"advise"} else {"allow"}})
        },
    );
    match outcome {
        Ok(tool) => {
            let Some(root) = env.project_root.as_deref().and_then(super::display_root) else {
                return String::new();
            };
            let root = serde_json::json!(root);
            let tool = match tool {
                "tokensave_impact" => "tokensave_impact (first pass: max_depth 1, limit 8)",
                other => other,
            };
            build_search_advice(&format!(
                "If available, try {tool} for the requested symbol with graph_root={root}. Keep native results for exact or incomplete matches."
            ))
        }
        Err(_) => String::new(),
    }
}

type Route = Result<&'static str, &'static str>;

fn advice(event: &Value, input: &Value, env: &HookEnv) -> Route {
    if env.disable_grep_hook || !env.in_tokensave_project {
        return Err("disabled_or_missing");
    }
    if !matches!(event["tool_name"].as_str(), Some("Agent" | "Task"))
        || !matches!(&input["subagent_type"], Value::Null) && input["subagent_type"] != "Explore"
    {
        return Err("explicit_tool");
    }
    let prompt = input["prompt"].as_str().ok_or("unknown")?;
    // Only a short, single-purpose request can be answered cheaply enough
    // to warrant a hint. Extra qualifiers (paths, regexes, counts) stay native.
    if prompt.len() > super::MAX_PATTERN_LEN {
        return Err("complex");
    }
    let words: Vec<_> = prompt
        .trim()
        .trim_end_matches(['?', '.'])
        .split_whitespace()
        .collect();
    let (intent, symbol) = words
        .split_last()
        .map(|(last, rest)| (rest, *last))
        .ok_or("unknown")?;
    let tool = match intent.join(" ").to_ascii_lowercase().as_str() {
        "definition of" | "find definition of" | "where is" => "tokensave_search (limit 3)",
        "callers of" | "find callers of" | "who calls" => "tokensave_callers",
        "callees of" | "find callees of" => "tokensave_callees",
        "impact of" | "analyze impact of" => "tokensave_impact",
        "explore implementation of" | "trace data flow through" => {
            "tokensave_context (max_nodes 8, no snippets)"
        }
        _ => return Err("unknown"),
    };
    if !is_pure_identifier(symbol) || symbol.contains(':') {
        return Err("unknown");
    }
    let env = env.clone();
    let symbol = symbol.to_owned();
    // Unit fixtures exercise many successful routes on a contended CI runner.
    // They test expiry separately with an expired deadline. Integration tests
    // and all deployed hooks keep the real 50 ms budget.
    let budget = if cfg!(test) {
        Duration::from_secs(5)
    } else {
        Duration::from_millis(50)
    };
    let deadline = Instant::now() + budget;
    // libSQL and the grant lock can block synchronously. Don't wait for
    // a slow filesystem, or let a stuck probe spawn unbounded successors.
    if BUSY.swap(true, Ordering::Acquire) {
        return Err("busy");
    }
    let permit = Permit;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .spawn(move || {
            let result = check(&env, &symbol, tool, deadline);
            drop(permit);
            let _ = tx.send(result);
        })
        .map_err(|_| "unavailable")?;
    rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| "timeout")?
}

fn check(env: &HookEnv, symbol: &str, tool: &'static str, deadline: Instant) -> Route {
    let root = env.project_root.as_deref().ok_or("missing")?;
    if Instant::now() >= deadline {
        return Err("timeout");
    }
    if crate::tokensave::sync_in_progress(root) {
        return Err("syncing");
    }
    let dir = crate::config::get_tokensave_dir(root);
    let path = if dir
        .join("branch-meta.json")
        .try_exists()
        .map_err(|_| "missing")?
    {
        let meta = branch_meta::load_branch_meta(&dir).ok_or("missing")?;
        let current = if root
            .join(".git")
            .try_exists()
            .map_err(|_| "unknown_branch")?
        {
            branch::current_branch(root).ok_or("unknown_branch")?
        } else {
            meta.default_branch.clone()
        };
        branch::resolve_branch_db_path(&dir, &current, &meta).ok_or("untracked")?
    } else {
        dir.join("tokensave.db")
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "unavailable")?;
    runtime.block_on(async {
        let db = Database::open_read_only(&path)
            .await
            .map_err(|_| "unavailable")?;
        let nodes = db
            .search_nodes_by_exact_name(&[symbol.to_owned()], 2)
            .await
            .map_err(|_| "unavailable")?;
        let [node] = nodes.as_slice() else {
            return Err("low_confidence");
        };
        if node.name != symbol
            || !matches!(
                node.kind,
                NodeKind::Function
                    | NodeKind::Method
                    | NodeKind::Struct
                    | NodeKind::Class
                    | NodeKind::Enum
                    | NodeKind::Trait
            )
        {
            return Err("low_confidence");
        }
        let config = crate::config::load_config(root).map_err(|_| "unavailable")?;
        fresh(&db, root, &node.file_path, &config).await?;
        if matches!(
            tool,
            "tokensave_callers" | "tokensave_impact" | "tokensave_callees"
        ) {
            let incoming = tool != "tokensave_callees";
            // Avoid materializing large fan-ins or recommending a large answer.
            let edges = if incoming {
                let counts = db
                    .batch_incoming_call_counts(std::slice::from_ref(&node.id))
                    .await
                    .map_err(|_| "unavailable")?;
                match counts.get(&node.id) {
                    None | Some(0) => return Err("low_confidence"),
                    Some(1..=8) => (),
                    _ => return Err("high_cost"),
                }
                db.get_incoming_edges(&node.id, &[EdgeKind::Calls]).await
            } else {
                db.get_outgoing_edges(&node.id, &[EdgeKind::Calls]).await
            }
            .map_err(|_| "unavailable")?;
            if edges.is_empty()
                || edges
                    .iter()
                    .any(|e| e.resolved_by.is_some_and(|r| !r.is_exact()))
            {
                return Err("low_confidence");
            }
            if edges.len() > 8 {
                return Err("high_cost");
            }
            // Several call sites can share a symbol or a source file. Check
            // each distinct endpoint and file once within the probe budget.
            let mut ids: Vec<_> = edges
                .into_iter()
                .map(|edge| if incoming { edge.source } else { edge.target })
                .collect();
            ids.sort_unstable();
            ids.dedup();
            let neighbors = db.get_nodes_by_ids(&ids).await.map_err(|_| "unavailable")?;
            if neighbors.len() != ids.len() {
                return Err("low_confidence");
            }
            let mut checked = vec![node.file_path.as_str()];
            for other in &neighbors {
                if Instant::now() >= deadline {
                    return Err("timeout");
                }
                if !checked.contains(&other.file_path.as_str()) {
                    fresh(&db, root, &other.file_path, &config).await?;
                    checked.push(&other.file_path);
                }
            }
        }
        if Instant::now() >= deadline {
            return Err("timeout");
        }
        if fallback_allowed(env, symbol, true) {
            return Err("native_fallback");
        }
        Ok(tool)
    })
}

async fn fresh(
    db: &Database,
    root: &std::path::Path,
    path: &str,
    config: &crate::config::TokenSaveConfig,
) -> Result<(), &'static str> {
    let file = db
        .get_file(path)
        .await
        .map_err(|_| "unavailable")?
        .ok_or("missing")?;
    let source = root
        .join(&file.path)
        .canonicalize()
        .map_err(|_| "missing")?;
    if !source.starts_with(root.canonicalize().map_err(|_| "missing")?)
        || crate::config::is_excluded(&file.path, config)
        || file
            .path
            .match_indices('/')
            .any(|(i, _)| crate::config::is_excluded_dir(&file.path[..i], config))
        || file_mtime_ns(&source).ok() != Some(file.modified_at)
        || source.metadata().map_or(true, |m| m.len() != file.size)
    {
        return Err("stale_or_excluded");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search_fallback::SearchOutcome;
    use serde_json::json;

    #[test]
    fn native_and_ambiguous_requests_skip_probe() {
        let env = HookEnv {
            in_tokensave_project: true,
            ..HookEnv::default()
        };
        for (name, input) in [
            ("Grep", json!({"pattern":"foo","output_mode":"count"})),
            (
                "Grep",
                json!({"pattern":"foo|bar","path":"generated/x.xyz"}),
            ),
            ("Read", json!({"file_path":"lib.rs","offset":40,"limit":8})),
            ("Glob", json!({"pattern":"**/*.rs"})),
            ("Bash", json!({"command":"rg -F foo . | head"})),
            (
                "Task",
                json!({"subagent_type":"implementer","prompt":"callers of foo"}),
            ),
        ] {
            assert_eq!(
                advice(&json!({"tool_name":name}), &input, &env),
                Err("explicit_tool")
            );
        }
        for prompt in [
            "foo",
            "find foo in lib.rs",
            "callers of foo or bar",
            "impact of foo.*",
        ] {
            assert_eq!(
                advice(
                    &json!({"tool_name":"Agent"}),
                    &json!({"prompt":prompt}),
                    &env
                ),
                Err("unknown")
            );
        }
    }

    #[test]
    fn scoped_recovery_and_freshness() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        std::fs::create_dir(root.join("src"))?;
        let path = root.join("src/lib.rs");
        let callers = root.join("src/callers.rs");
        std::fs::write(
            &callers,
            "fn first() { send_message(); }\nfn second() { send_message(); }",
        )?;
        std::fs::write(
            &path,
            "pub fn send_message() {}\nfn deliver(){ send_message(); }\npub fn duplicate() {}",
        )?;
        std::fs::write(root.join("other.rs"), "pub fn duplicate() {}")?;
        tokio::runtime::Runtime::new()?.block_on(async {
            let graph = crate::tokensave::TokenSave::init(root).await?;
            graph.index_all().await
        })?;
        let mut env = HookEnv::from_runtime_at(Some(root));
        env.session_id = Some("b".into());
        let event = json!({"tool_name":"Agent"});
        let route = |env: &HookEnv, prompt: &str| advice(&event, &json!({"prompt":prompt}), env);
        let fallback = super::super::search_fallback(&env).ok_or("missing fallback")?;
        fallback.record(
            Some("a"),
            "send_message",
            SearchOutcome::Empty,
            std::time::SystemTime::now(),
        )?;
        assert_eq!(
            route(&env, "Who calls send_message?"),
            Ok("tokensave_callers")
        );
        env.session_id = Some("a".into());
        assert_eq!(
            route(&env, "impact of send_message"),
            Err("native_fallback")
        );
        assert_eq!(
            route(&env, "impact of send_message"),
            Ok("tokensave_impact")
        );
        assert_eq!(
            route(&env, "definition of send_message"),
            Ok("tokensave_search (limit 3)")
        );
        assert_eq!(
            route(&env, "callees of missing_symbol"),
            Err("low_confidence")
        );
        assert_eq!(
            check(&env, "send_message", "test", Instant::now()),
            Err("timeout")
        );
        assert_eq!(
            route(&env, "definition of duplicate"),
            Err("low_confidence")
        );
        assert_eq!(route(&env, "callers of deliver"), Err("low_confidence"));
        assert_eq!(route(&env, "callees of deliver"), Ok("tokensave_callees"));
        let output = evaluate(&event, &json!({"prompt":"callers of send_message"}), &env);
        let parsed: Value = serde_json::from_str(&output)?;
        assert!(parsed["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .is_some_and(|s| s.contains("graph_root=")));
        assert!(parsed.get("permission").is_none());
        let impact = evaluate(&event, &json!({"prompt":"impact of send_message"}), &env);
        assert!(impact.contains("max_depth 1, limit 8"));
        let config = crate::config::get_tokensave_dir(root).join("config.json");
        let saved = std::fs::read(&config)?;
        let mut settings: Value = serde_json::from_slice(&saved)?;
        settings["exclude"] = json!(["src"]);
        std::fs::write(&config, settings.to_string())?;
        assert_eq!(
            route(&env, "definition of send_message"),
            Err("stale_or_excluded")
        );
        std::fs::write(&config, saved)?;
        std::fs::write(&callers, "// removed callers")?;
        assert_eq!(
            route(&env, "callers of send_message"),
            Err("stale_or_excluded")
        );
        assert_eq!(
            route(&env, "definition of send_message"),
            Ok("tokensave_search (limit 3)")
        );
        std::fs::write(&path, "// removed")?;
        assert_eq!(
            route(&env, "callers of send_message"),
            Err("stale_or_excluded")
        );
        Ok(())
    }
}
