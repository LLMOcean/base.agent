#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Eval scenarios in `agent/evals/`. Mock model by default; `EVAL_LIVE=1` uses the real one.

use agent_llm::eval::{EvalOptions, run_dir};

#[tokio::test(flavor = "multi_thread")]
async fn scenarios_pass() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/evals");
    let config = concat!(env!("CARGO_MANIFEST_DIR"), "/../config/agent.yaml");
    let report = run_dir::<agent::Extension>(dir, config, &EvalOptions::from_env(), |_| {})
        .await
        .unwrap();
    eprintln!("{report}");
    assert!(report.passed(), "{report}");
}
