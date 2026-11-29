---
name: add-eval
description: Add or update an eval scenario for an LLM agent in a base-agent fork, so a behavior (tool use, answer content, approvals) is checked in CI with a mock model and optionally against the real model. Use after changing prompts, tools or models.
---

# Add an eval scenario

Scenarios live in `agent/evals/*.yaml` and run with `cargo test -p agent --test evals`
(mock model, free, in CI). `EVAL_LIVE=1` (+ API key) runs them against the real model and
grades `judge` rubrics.

```yaml
name: looks up an order before answering
roles: { admin: ["@admin:eval"] }        # optional extra access roles
mock:                                    # the model's replies in mock mode, in order
  - tool: get_order
    input: { order_id: "4711" }
  - text: Order 4711 has shipped.
turns:
  - user: Where is my order 4711?
    from: "@alice:eval"                  # optional
    approvals: approve                   # if a tool needs approval: approve | deny
    expect:
      tool_calls: [get_order]            # in this order (others may happen)
      contains: [shipped]                # case-insensitive
      not_contains: [sorry]
      max_rounds: 3
      judge: States the shipping status from the tool result and invents nothing.
```

Write the `mock` replies as the model would answer; the checks run against the real agent
(config, tools, policy). Keep one behavior per scenario. Run
`cargo test -p agent --test evals -- --nocapture` and read the report.
