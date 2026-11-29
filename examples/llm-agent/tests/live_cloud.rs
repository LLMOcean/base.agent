#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Claude on Amazon Bedrock and Google Cloud Vertex AI, for real (costs a little per run).
//!
//! ```bash
//! # Bedrock: an API key (or AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY) and a region
//! AWS_BEARER_TOKEN_BEDROCK=... AWS_REGION=us-east-1 \
//!   cargo test -p llm-agent --test live_cloud bedrock -- --ignored --nocapture
//! # Vertex: a project with Claude enabled; token from gcloud ADC (or GOOGLE_OAUTH_ACCESS_TOKEN)
//! GOOGLE_CLOUD_PROJECT=my-project \
//!   cargo test -p llm-agent --test live_cloud vertex -- --ignored --nocapture
//! ```
//!
//! `LLM_MODEL` overrides the model (default `claude-opus-5-5`; Bedrock adds `anthropic.`).

use agent_llm::{Llm, LlmConfig, ProviderKind};

async fn ask(provider: ProviderKind) {
    let cfg = LlmConfig {
        provider,
        model: std::env::var("LLM_MODEL").unwrap_or_else(|_| "claude-opus-5-5".into()),
        effort: Some("low".into()),
        max_tokens: 2000,
        ..LlmConfig::default()
    };
    let llm = Llm::new(cfg.build_provider().expect("credentials"));
    let answer = llm
        .ask("Answer with one word.", "What is the capital of France?")
        .await
        .unwrap();
    eprintln!("{provider:?}: {answer}");
    assert!(answer.to_lowercase().contains("paris"), "{answer}");
    #[derive(serde::Deserialize, schemars::JsonSchema)]
    struct City {
        name: String,
        country: String,
    }
    let city: City = llm
        .extract("Extract the city.", "I flew to Lyon, in France, last week.")
        .await
        .unwrap();
    assert_eq!(
        (city.name.as_str(), city.country.as_str()),
        ("Lyon", "France")
    );
}

#[tokio::test]
#[ignore = "calls Claude on Amazon Bedrock: needs AWS credentials and AWS_REGION"]
async fn bedrock_answers_and_extracts() {
    ask(ProviderKind::Bedrock).await;
}

#[tokio::test]
#[ignore = "calls Claude on Vertex AI: needs GOOGLE_CLOUD_PROJECT and a gcloud/ADC token"]
async fn vertex_answers_and_extracts() {
    ask(ProviderKind::Vertex).await;
}
