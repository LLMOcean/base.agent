---
name: add-tool
description: Give an LLM agent in a base-agent fork a new tool — a REST endpoint from config, a typed Rust tool, or an MCP server — with permissions, approval and a test. Use when the agent should be able to look something up or take an action.
---

# Add a tool to an LLM agent

Pick the simplest option that works:

1. **A REST API** → config only (`agent.http_tools` in `config/agent.yaml`):
   ```yaml
   http_tools:
     - name: get_order
       description: Look up an order by its number. Returns status and carrier.
       method: GET
       url: "https://shop.internal/api/orders/{order_id}"   # host is fixed; {x} from the model
       headers: { Authorization: "Bearer ${env:SHOP_TOKEN}" }
       input_schema:
         type: object
         properties: { order_id: { type: string, description: The order number. } }
         required: [order_id]
   ```
   Add `SHOP_TOKEN=` to `.env.example`.
2. **An existing MCP server** → `agent.mcp.servers: [{name, command|url, allowed_tools}]`;
   tools appear as `<server>__<tool>`.
3. **Rust logic** → a typed tool in `LlmExtension::init` (`agent/src/lib.rs`):
   ```rust
   #[derive(Deserialize, JsonSchema)]
   struct Lookup {
       /// The order number, e.g. "4711".
       order_id: String,
   }
   agent.tool(agent_llm::tool("lookup_order", "Look up an order's status.",
       |args: Lookup, ctx| async move { shop::status(&args.order_id, &ctx.sender.id).await }));
   ```
   Return `String`, `serde_json::Value` or `Result<_, E: Display>` (errors go to the model).
   Doc comments become the schema descriptions — write them for the model.

Then:
- Permissions: `agent.tools.roles: {"<tool or glob>": [role]}`; risky actions:
  `agent.tools.approval: {"<tool>": {approvers: [admin]}}` (roles come from `access.roles`).
- Test with `TestAgent` (`agent/tests/`):
  ```rust
  let mut t = TestAgent::<agent::Extension>::new(LlmAgentConfig::default())
      .mock([MockReply::tool("lookup_order", json!({"order_id": "4711"})), MockReply::text("Shipped.")])
      .start().await;
  t.say("Where is 4711?").await.expect_tool("lookup_order").expect_reply_contains("Shipped");
  ```
  For config tools load the real config: `TestAgent::from_config_file("../config/agent.yaml")`.
- Run `cargo run -q -p agent -- check --json` and `cargo test -p agent`.
