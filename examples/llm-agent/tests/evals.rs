#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The example's eval scenarios (`evals/`): mock model by default (free, in CI);
//! `EVAL_LIVE=1 ANTHROPIC_API_KEY=... cargo test -p llm-agent --test evals -- --nocapture` runs
//! them against the real model with an LLM judge (costs a few cents).

use agent_llm::NoExtension;
use agent_llm::eval::{EvalOptions, run_dir};

fn configure(cfg: &mut agent_llm::LlmAgentConfig) {
    // The config's relative MCP command is for running from the repo root.
    cfg.mcp.servers[0].command = Some(env!("CARGO_BIN_EXE_mcp-demo-server").into());
}

#[tokio::test(flavor = "multi_thread")]
async fn scenarios_pass() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/evals");
    let config = concat!(env!("CARGO_MANIFEST_DIR"), "/agent.yaml");
    let report = run_dir::<NoExtension>(dir, config, &EvalOptions::from_env(), configure)
        .await
        .unwrap();
    eprintln!("{report}");
    assert!(report.passed(), "{report}");
    assert_eq!(report.results.len(), 2);
    assert_eq!(report.results[0].tool_calls, 1, "the order lookup ran");
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_expectations_are_reported() {
    let dir = std::env::temp_dir().join(format!("llm-agent-evals-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("wrong.yaml"),
        "name: expects a tool that is never called\n\
         mock:\n  - text: No idea.\n\
         turns:\n  - user: Where is order 4711?\n    expect:\n      tool_calls: [demo__lookup_order]\n      contains: [shipped]\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("live.yaml"),
        "name: live only\nturns:\n  - user: hi\n",
    )
    .unwrap();
    let config = concat!(env!("CARGO_MANIFEST_DIR"), "/agent.yaml");
    let report = run_dir::<NoExtension>(&dir, config, &EvalOptions::mock(), configure)
        .await
        .unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(!report.passed());
    let text = report.to_string();
    assert!(
        text.contains("- live only (skipped: no mock replies; live only)"),
        "{text}"
    );
    assert!(
        text.contains("expected tool calls [\"demo__lookup_order\"] in order, got []"),
        "{text}"
    );
    assert!(text.contains("answer lacks \"shipped\""), "{text}");
    assert!(text.ends_with("2 scenarios, 1 failed"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn approval_gated_tools_are_approved_or_denied_by_the_eval_approver() {
    let dir = std::env::temp_dir().join(format!("llm-agent-evals-approval-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let lookup = "  - tool: demo__lookup_order\n    input: { order_id: \"4711\" }\n";
    std::fs::write(
        dir.join("a-approve.yaml"),
        format!(
            "name: approved lookup\nmock:\n{lookup}  - text: Order 4711 has shipped.\n\
             turns:\n  - user: Where is 4711?\n    approvals: approve\n    expect:\n      \
             tool_calls: [demo__lookup_order]\n      contains: [shipped]\n"
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("b-deny.yaml"),
        format!(
            "name: denied lookup\nmock:\n{lookup}  - text: The lookup was denied.\n\
             turns:\n  - user: Where is 4711?\n    approvals: deny\n    expect:\n      \
             contains: [denied]\n"
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("c-unset.yaml"),
        format!(
            "name: approval not configured\nmock:\n{lookup}  - text: x\n\
             turns:\n  - user: Where is 4711?\n"
        ),
    )
    .unwrap();
    let config = concat!(env!("CARGO_MANIFEST_DIR"), "/agent.yaml");
    let report = run_dir::<NoExtension>(&dir, config, &EvalOptions::mock(), |cfg| {
        configure(cfg);
        cfg.tools.approval.insert(
            "demo__lookup_order".into(),
            serde_json::from_value(serde_json::json!({"approvers": ["admin"]})).unwrap(),
        );
    })
    .await
    .unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let text = report.to_string();
    eprintln!("{text}");
    assert!(report.results[0].failures.is_empty(), "{text}");
    assert!(report.results[1].failures.is_empty(), "{text}");
    assert!(
        report.results[2].failures[0].contains("a tool asked for approval; set `approvals:"),
        "{text}"
    );
}
