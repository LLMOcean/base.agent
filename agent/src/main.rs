#[tokio::main]
async fn main() -> anyhow::Result<()> {
    agent_runtime::run::<agent::EchoAgent>().await
}
