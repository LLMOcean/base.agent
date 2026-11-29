//! A tiny MCP server (stdio) with canned data, for the example agent and tests.
//!
//! Tools: `lookup_order` (status of an order) and `roll_dice`.

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{ServerCapabilities, ServerConfig};
use rmcp::{ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use serde::Deserialize;

#[derive(Clone)]
struct Demo {
    #[allow(dead_code)] // used by the tool_handler macro
    tool_router: ToolRouter<Self>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct OrderRequest {
    #[schemars(description = "Order number, e.g. 4711")]
    order_id: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct DiceRequest {
    #[schemars(description = "Number of sides (2-100)")]
    sides: u32,
}

#[tool_router]
impl Demo {
    fn new() -> Self {
        Self {
            tool_router: Self::tool_router(),
        }
    }

    #[tool(description = "Look up the shipping status of an order by its order number.")]
    async fn lookup_order(
        &self,
        Parameters(OrderRequest { order_id }): Parameters<OrderRequest>,
    ) -> Result<String, rmcp::ErrorData> {
        match order_id.trim() {
            "4711" => Ok(
                r#"{"order_id":"4711","status":"shipped","carrier":"DHL","eta":"2026-12-02"}"#
                    .into(),
            ),
            "1234" => Ok(r#"{"order_id":"1234","status":"processing"}"#.into()),
            other => Err(rmcp::ErrorData::invalid_params(
                format!("no order with id {other}"),
                None,
            )),
        }
    }

    #[tool(description = "Roll a die with the given number of sides; returns the result.")]
    async fn roll_dice(
        &self,
        Parameters(DiceRequest { sides }): Parameters<DiceRequest>,
    ) -> Result<String, rmcp::ErrorData> {
        if !(2..=100).contains(&sides) {
            return Err(rmcp::ErrorData::invalid_params("sides must be 2-100", None));
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or_default();
        Ok(format!("{}", nanos % sides + 1))
    }
}

#[tool_handler]
impl ServerHandler for Demo {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let service = Demo::new().serve(rmcp::transport::stdio()).await?;
    service.waiting().await?;
    Ok(())
}
