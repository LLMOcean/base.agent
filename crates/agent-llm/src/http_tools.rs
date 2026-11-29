//! HTTP API tools from config: each entry becomes a typed tool calling one endpoint.
//!
//! ```yaml
//! agent:
//!   http_tools:
//!     - name: get_order
//!       description: Look up an order by its number.
//!       method: GET
//!       url: "https://shop.internal/api/orders/{order_id}"   # host fixed; {x} from the input
//!       query: { expand: "{expand}" }                         # omitted when not given
//!       headers: { Authorization: "Bearer ${env:SHOP_TOKEN}" }
//!       input_schema:
//!         type: object
//!         properties:
//!           order_id: { type: string, description: The order number. }
//!           expand: { type: string, enum: [items, shipping] }
//!         required: [order_id]
//!     - name: create_ticket
//!       description: Open a support ticket.
//!       method: POST
//!       url: "https://tickets.internal/api/tickets"
//!       body: { title: "{title}", priority: "{priority}" }    # "{x}" alone keeps x's JSON type
//! ```
//!
//! The scheme and host are fixed in config (the model only fills placeholders, percent-encoded
//! in the path and query), so internal hosts are fine here, unlike `web_fetch`. `${env:NAME}`
//! values are read at startup and never logged. Calls go through the tool policy like any tool
//! (roles, approvals, limits).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::{Tool, ToolContext, ToolOutput};

/// One `http_tools` entry.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct HttpToolConfig {
    pub name: String,
    pub description: String,
    pub method: String,
    /// `scheme://host[:port]/path` with `{placeholders}` in the path only.
    pub url: String,
    /// Query parameters (values may be templates); a parameter whose placeholder isn't in the
    /// input is left out.
    pub query: BTreeMap<String, String>,
    /// Header values may contain `${env:NAME}`.
    pub headers: BTreeMap<String, String>,
    /// JSON body template.
    pub body: Option<Value>,
    /// JSON Schema of the input. Default: every placeholder as a string; path ones required.
    pub input_schema: Option<Value>,
    pub timeout_secs: u64,
    /// Characters of the response returned to the model at most.
    pub max_chars: usize,
}

impl Default for HttpToolConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            description: String::new(),
            method: "GET".into(),
            url: String::new(),
            query: BTreeMap::new(),
            headers: BTreeMap::new(),
            body: None,
            input_schema: None,
            timeout_secs: 20,
            max_chars: 20_000,
        }
    }
}

/// Build the tools for `configs` (fails on invalid URLs or missing `${env:}` variables).
pub fn build(configs: &[HttpToolConfig]) -> Result<Vec<Arc<dyn Tool>>, String> {
    configs
        .iter()
        .map(|c| HttpTool::new(c).map(|t| Arc::new(t) as Arc<dyn Tool>))
        .collect()
}

struct HttpTool {
    cfg: HttpToolConfig,
    method: reqwest::Method,
    /// `scheme://authority` (never from input).
    origin: String,
    /// Path template.
    path: String,
    headers: Vec<(String, String)>,
    schema: Value,
    http: reqwest::Client,
}

/// `{name}` placeholders in `s`, in order.
fn placeholders(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(start) = rest.find('{') {
        let Some(len) = rest[start + 1..].find('}') else {
            break;
        };
        let name = &rest[start + 1..start + 1 + len];
        if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            out.push(name.to_owned());
        }
        rest = &rest[start + 1 + len..];
    }
    out
}

/// Replace `${env:NAME}` with the variable's value (`${env:NAME:-fallback}`: the fallback when
/// it isn't set).
fn resolve_env(value: &str, tool: &str) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = value;
    while let Some(start) = rest.find("${env:") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 6..];
        let end = after
            .find('}')
            .ok_or_else(|| format!("http_tools.{tool}: unclosed ${{env:…}}"))?;
        let (var, fallback) = match after[..end].split_once(":-") {
            Some((v, f)) => (v, Some(f)),
            None => (&after[..end], None),
        };
        let val = match (std::env::var(var).ok().filter(|v| !v.is_empty()), fallback) {
            (Some(v), _) => v,
            (None, Some(f)) => f.to_owned(),
            (None, None) => {
                return Err(format!(
                    "http_tools.{tool}: environment variable {var} is not set"
                ));
            }
        };
        out.push_str(&val);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Percent-encode everything but RFC 3986 unreserved characters (so `/`, `?`, `#` can't
/// change the URL's structure).
fn encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn as_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Fill `{x}` in a string; `None` if a placeholder has no value in `input`.
fn fill(template: &str, input: &Map<String, Value>, enc: bool) -> Option<String> {
    let mut out = template.to_owned();
    for name in placeholders(template) {
        let v = input.get(&name).filter(|v| !v.is_null())?;
        let text = as_text(v);
        out = out.replace(
            &format!("{{{name}}}"),
            &if enc { encode(&text) } else { text },
        );
    }
    Some(out)
}

/// Fill a JSON body template: a string that is exactly `"{x}"` becomes x's value (any type).
fn fill_json(template: &Value, input: &Map<String, Value>) -> Value {
    match template {
        Value::String(s) => {
            let names = placeholders(s);
            if names.len() == 1 && s == &format!("{{{}}}", names[0]) {
                return input.get(&names[0]).cloned().unwrap_or(Value::Null);
            }
            Value::String(fill(s, input, false).unwrap_or_else(|| s.clone()))
        }
        Value::Array(items) => Value::Array(items.iter().map(|v| fill_json(v, input)).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), fill_json(v, input)))
                .collect(),
        ),
        other => other.clone(),
    }
}

impl HttpTool {
    fn new(cfg: &HttpToolConfig) -> Result<Self, String> {
        let n = &cfg.name;
        let method = reqwest::Method::from_bytes(cfg.method.to_ascii_uppercase().as_bytes())
            .map_err(|_| format!("http_tools.{n}: bad method `{}`", cfg.method))?;
        let (scheme, rest) = cfg
            .url
            .split_once("://")
            .ok_or_else(|| format!("http_tools.{n}: url needs a scheme"))?;
        if !matches!(scheme, "http" | "https") {
            return Err(format!("http_tools.{n}: only http(s) URLs"));
        }
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        if authority.is_empty() || authority.contains('{') {
            return Err(format!(
                "http_tools.{n}: the host must be fixed (no placeholders)"
            ));
        }
        if path.contains('?') || path.contains('#') {
            return Err(format!(
                "http_tools.{n}: put query parameters under `query`"
            ));
        }
        reqwest::Url::parse(&format!("{scheme}://{authority}/"))
            .map_err(|e| format!("http_tools.{n}: bad url: {e}"))?;
        let headers = cfg
            .headers
            .iter()
            .map(|(k, v)| Ok((k.clone(), resolve_env(v, n)?)))
            .collect::<Result<Vec<_>, String>>()?;
        let schema = cfg.input_schema.clone().unwrap_or_else(|| {
            let path_params = placeholders(path);
            let mut all = path_params.clone();
            for v in cfg.query.values() {
                all.extend(placeholders(v));
            }
            if let Some(body) = &cfg.body {
                all.extend(placeholders(&body.to_string()));
            }
            all.dedup();
            let props: Map<String, Value> = all
                .iter()
                .map(|p| (p.clone(), json!({"type": "string"})))
                .collect();
            json!({"type": "object", "properties": props, "required": path_params})
        });
        Ok(Self {
            method,
            origin: format!("{scheme}://{authority}"),
            path: path.to_owned(),
            headers,
            schema,
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(cfg.timeout_secs.max(1)))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| format!("http_tools.{n}: {e}"))?,
            cfg: cfg.clone(),
        })
    }

    fn url(&self, input: &Map<String, Value>) -> Result<reqwest::Url, String> {
        let path = fill(&self.path, input, true).ok_or("a path parameter is missing")?;
        let mut url = reqwest::Url::parse(&format!("{}{path}", self.origin))
            .map_err(|e| format!("bad URL: {e}"))?;
        let pairs: Vec<(String, String)> = self
            .cfg
            .query
            .iter()
            .filter_map(|(k, v)| fill(v, input, false).map(|v| (k.clone(), v)))
            .collect();
        if !pairs.is_empty() {
            url.query_pairs_mut().extend_pairs(pairs);
        }
        Ok(url)
    }
}

#[async_trait]
impl Tool for HttpTool {
    fn name(&self) -> &str {
        &self.cfg.name
    }

    fn description(&self) -> &str {
        &self.cfg.description
    }

    fn input_schema(&self) -> Value {
        self.schema.clone()
    }

    async fn call(&self, input: Value, _ctx: &ToolContext) -> ToolOutput {
        let input = input.as_object().cloned().unwrap_or_default();
        let url = match self.url(&input) {
            Ok(u) => u,
            Err(e) => return ToolOutput::error(e),
        };
        let mut request = self.http.request(self.method.clone(), url);
        for (k, v) in &self.headers {
            request = request.header(k, v);
        }
        if let Some(body) = &self.cfg.body {
            request = request.json(&fill_json(body, &input));
        }
        let response = match request.send().await {
            Ok(r) => r,
            Err(e) => return ToolOutput::error(format!("request failed: {}", e.without_url())),
        };
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        let mut text: String = text.chars().take(self.cfg.max_chars).collect();
        if text.chars().count() >= self.cfg.max_chars {
            text.push_str("…(truncated)");
        }
        if status.is_success() {
            ToolOutput::ok(if text.is_empty() {
                format!("HTTP {status}")
            } else {
                text
            })
        } else {
            ToolOutput::error(format!("HTTP {status}: {text}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn templating_and_encoding() {
        assert_eq!(placeholders("/a/{id}/b/{x_1}{"), ["id", "x_1"]);
        assert_eq!(encode("a/b?c d"), "a%2Fb%3Fc%20d");
        let input: Map<String, Value> =
            serde_json::from_value(json!({"id": "4/7", "n": 3, "ok": true})).unwrap();
        assert_eq!(
            fill("/orders/{id}", &input, true).as_deref(),
            Some("/orders/4%2F7")
        );
        assert_eq!(fill("{missing}", &input, true), None);
        assert_eq!(
            fill_json(
                &json!({"n": "{n}", "t": "id={id}", "list": ["{ok}"]}),
                &input
            ),
            json!({"n": 3, "t": "id=4/7", "list": [true]})
        );
    }

    #[test]
    fn rejects_templated_hosts_and_missing_env() {
        let bad = |url: &str| {
            HttpTool::new(&HttpToolConfig {
                name: "t".into(),
                url: url.into(),
                ..Default::default()
            })
            .err()
            .unwrap()
        };
        assert!(bad("https://{host}/x").contains("host must be fixed"));
        assert!(bad("ftp://x/y").contains("http"));
        assert!(bad("https://x/y?a=1").contains("query"));
        let env = HttpTool::new(&HttpToolConfig {
            name: "t".into(),
            url: "https://x/".into(),
            headers: BTreeMap::from([(
                "authorization".into(),
                "Bearer ${env:BASE_AGENT_TEST_SURELY_UNSET}".into(),
            )]),
            ..Default::default()
        })
        .err()
        .unwrap();
        assert!(
            env.contains("BASE_AGENT_TEST_SURELY_UNSET is not set"),
            "{env}"
        );
        assert_eq!(
            resolve_env("Bearer ${env:BASE_AGENT_TEST_SURELY_UNSET:-dev}", "t").unwrap(),
            "Bearer dev"
        );
    }

    #[tokio::test]
    async fn calls_the_endpoint_with_filled_path_query_and_body() {
        use axum::http::{HeaderMap, Method, Uri};
        type Seen = Arc<Mutex<Vec<(String, String, String)>>>;
        let seen: Seen = Arc::default();
        let s = Arc::clone(&seen);
        let app = axum::Router::new().fallback(
            move |method: Method, uri: Uri, _h: HeaderMap, body: String| {
                let s = Arc::clone(&s);
                async move {
                    s.lock()
                        .unwrap()
                        .push((method.to_string(), uri.to_string(), body));
                    if uri.path().ends_with("/missing") {
                        (
                            axum::http::StatusCode::NOT_FOUND,
                            "no such order".to_owned(),
                        )
                    } else {
                        (
                            axum::http::StatusCode::OK,
                            r#"{"status":"shipped"}"#.to_owned(),
                        )
                    }
                }
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let tools = build(&[
            HttpToolConfig {
                name: "get_order".into(),
                url: format!("http://{addr}/api/orders/{{order_id}}"),
                query: BTreeMap::from([("expand".into(), "{expand}".into())]),
                ..Default::default()
            },
            HttpToolConfig {
                name: "create".into(),
                method: "post".into(),
                url: format!("http://{addr}/api/tickets"),
                body: Some(json!({"title": "{title}", "priority": "{priority}"})),
                ..Default::default()
            },
        ])
        .unwrap();
        assert_eq!(tools[0].input_schema()["required"], json!(["order_id"]));
        let ctx = ToolContext::detached();
        let ok = tools[0].call(json!({"order_id": "47/11"}), &ctx).await;
        assert_eq!(ok, ToolOutput::ok(r#"{"status":"shipped"}"#));
        let missing = tools[0]
            .call(json!({"order_id": "missing", "expand": "items"}), &ctx)
            .await;
        assert_eq!(
            missing,
            ToolOutput::error("HTTP 404 Not Found: no such order")
        );
        tools[1]
            .call(json!({"title": "Broken", "priority": 2}), &ctx)
            .await;
        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            seen[0].1, "/api/orders/47%2F11",
            "path values can't add segments"
        );
        assert_eq!(seen[1].1, "/api/orders/missing?expand=items");
        assert_eq!(
            (
                seen[2].0.as_str(),
                serde_json::from_str::<Value>(&seen[2].2).unwrap()
            ),
            ("POST", json!({"title": "Broken", "priority": 2}))
        );
    }
}
