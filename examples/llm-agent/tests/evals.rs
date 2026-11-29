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
