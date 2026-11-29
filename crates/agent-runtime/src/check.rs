//! `agent check`, `agent doctor` and `agent schema`: catch configuration mistakes before the
//! agent runs, with paths and fix hints (and JSON output for coding assistants).

use std::io::Write;
use std::path::Path;

use agent_core::{Agent, Check, CheckStatus};
use figment::Figment;
use figment::providers::{Env, Format, Yaml};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::config::{self, Config, ENV_PREFIX};

/// JSON Schema of the whole config file for agent `A` (the `agent:` section from
/// [`Agent::config_schema`], open if the agent provides none).
pub fn config_schema<A: Agent>() -> Value {
    let mut root = schemars::schema_for!(Config<Value>).to_value();
    if let Some(mut agent) = A::config_schema() {
        // Move the agent schema's definitions to the root, where its `$ref`s point.
        if let Some(defs) = agent.as_object_mut().and_then(|o| o.remove("$defs"))
            && let Some(defs) = defs.as_object()
        {
            let root_defs = root.as_object_mut().map(|o| {
                o.entry("$defs")
                    .or_insert_with(|| Value::Object(Map::new()))
            });
            if let Some(Value::Object(root_defs)) = root_defs {
                for (k, v) in defs {
                    root_defs.entry(k.clone()).or_insert_with(|| v.clone());
                }
            }
        }
        if let Some(obj) = agent.as_object_mut() {
            obj.remove("$schema");
            obj.remove("title");
        }
        root["properties"]["agent"] = agent;
    }
    root
}

/// Unknown keys in `value` according to `schema`, as checks with a "did you mean" hint.
pub fn unknown_keys(value: &Value, schema: &Value) -> Vec<Check> {
    let mut out = Vec::new();
    walk(value, schema, schema, "", &mut out);
    out
}

/// Follow a local `$ref` (`#/$defs/Name`).
fn resolve<'a>(node: &'a Value, root: &'a Value) -> &'a Value {
    match node.get("$ref").and_then(Value::as_str) {
        Some(r) => r
            .strip_prefix("#/")
            .map(|p| p.split('/').fold(root, |v, seg| &v[seg]))
            .unwrap_or(node),
        None => node,
    }
}

/// Properties of an object schema (merging `allOf`/`anyOf`/`oneOf` members), whether the object
/// is closed (unknown keys are mistakes), and the schema of extra map values, if it is a map.
fn shape<'a>(node: &'a Value, root: &'a Value) -> (Map<String, Value>, bool, Option<&'a Value>) {
    let node = resolve(node, root);
    let mut props = node["properties"].as_object().cloned().unwrap_or_default();
    let mut has_props = !props.is_empty() || node.get("properties").is_some();
    let mut open = false;
    for key in ["allOf", "anyOf", "oneOf"] {
        for member in node[key].as_array().into_iter().flatten() {
            let (p, closed, extra) = shape(member, root);
            if !p.is_empty() || closed {
                has_props = true;
            }
            if extra.is_some() {
                open = true;
            }
            props.extend(p);
        }
    }
    let extra = match node.get("additionalProperties") {
        Some(Value::Bool(true)) => {
            open = true;
            None
        }
        Some(v @ Value::Object(_)) => Some(v),
        _ => None,
    };
    (props, has_props && !open && extra.is_none(), extra)
}

fn walk(value: &Value, node: &Value, root: &Value, path: &str, out: &mut Vec<Check>) {
    let node = resolve(node, root);
    match value {
        Value::Object(map) => {
            let (props, closed, extra) = shape(node, root);
            for (key, child) in map {
                let child_path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                if let Some(schema) = props.get(key) {
                    walk(child, schema, root, &child_path, out);
                } else if let Some(schema) = extra {
                    walk(child, schema, root, &child_path, out);
                } else if closed {
                    let mut check = Check::warning(&child_path, "unknown key: it is ignored");
                    if let Some(s) = suggest(key, props.keys()) {
                        check = check.hint(format!("did you mean `{s}`?"));
                    }
                    out.push(check);
                }
            }
        }
        Value::Array(items) => {
            let item = resolve(&node["items"], root);
            for (i, child) in items.iter().enumerate() {
                walk(child, item, root, &format!("{path}[{i}]"), out);
            }
        }
        _ => {}
    }
}

/// The closest known key within edit distance 2.
fn suggest<'a>(key: &str, known: impl Iterator<Item = &'a String>) -> Option<&'a str> {
    known
        .map(|k| (distance(key, k), k))
        .filter(|(d, _)| *d <= 2)
        .min_by_key(|(d, _)| *d)
        .map(|(_, k)| k.as_str())
}

fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            cur.push(
                (prev[j] + usize::from(ca != *cb))
                    .min(prev[j + 1] + 1)
                    .min(cur[j] + 1),
            );
        }
        prev = cur;
    }
    prev[b.len()]
}

/// The merged raw config (file + `BASE_AGENT__*` environment), as JSON.
pub(crate) fn raw_config(path: &Path) -> Result<Value, String> {
    Figment::new()
        .merge(Yaml::file(path))
        .merge(Env::prefixed(ENV_PREFIX).split("__"))
        .extract()
        .map_err(|e| e.to_string())
}

#[cfg(any(feature = "matrix", feature = "mattermost"))]
fn secret_set(value: Option<&String>) -> bool {
    value.is_some_and(|v| !v.is_empty())
}

/// Offline checks of the runtime config (secrets of enabled channels).
fn channel_checks(cfg: &config::ChannelsConfig) -> Vec<Check> {
    #[allow(unused_mut)] // only pushed to when channel features are enabled
    let mut out = Vec::new();
    #[cfg(feature = "matrix")]
    if cfg.matrix.enabled {
        let m = &cfg.matrix;
        out.push(
            if secret_set(m.password.as_ref()) || secret_set(m.access_token.as_ref()) {
                Check::ok("channels.matrix", "login credentials set")
            } else {
                Check::error("channels.matrix", "no password or access token")
                    .hint("set BASE_AGENT__CHANNELS__MATRIX__PASSWORD in .env")
            },
        );
        if !secret_set(m.store_passphrase.as_ref()) {
            out.push(
                Check::error("channels.matrix.store_passphrase", "not set")
                    .hint("set BASE_AGENT__CHANNELS__MATRIX__STORE_PASSPHRASE (e.g. `openssl rand -hex 32`) and keep it"),
            );
        }
    }
    #[cfg(feature = "mattermost")]
    if cfg.mattermost.enabled && !secret_set(cfg.mattermost.token.as_ref()) {
        out.push(
            Check::error("channels.mattermost", "no bot token")
                .hint("set BASE_AGENT__CHANNELS__MATTERMOST__TOKEN"),
        );
    }
    let _ = cfg;
    out
}

/// Offline checks: the config parses, has no unknown keys, enabled channels have their secrets,
/// and the agent's own offline checks pass.
pub async fn check<A: Agent>(path: &Path, live: bool) -> (Vec<Check>, Option<Config<A::Config>>) {
    let mut checks = Vec::new();
    if !path.exists() {
        checks.push(
            Check::error("config", format!("{} not found", path.display()))
                .hint("pass --config <file> or set BASE_AGENT_CONFIG"),
        );
        return (checks, None);
    }
    match raw_config(path) {
        Ok(raw) => checks.extend(unknown_keys(&raw, &config_schema::<A>())),
        Err(e) => checks.push(Check::error("config", format!("invalid YAML: {e}"))),
    }
    let cfg = match config::load::<A::Config>(path) {
        Ok(cfg) => {
            checks.insert(0, Check::ok("config", format!("{} parses", path.display())));
            cfg
        }
        Err(e) => {
            checks.insert(0, Check::error("config", format!("{e:#}")));
            return (checks, None);
        }
    };
    checks.extend(channel_checks(&cfg.channels));
    // `doctor` takes the agent config by value: load another copy for it.
    if let Ok(copy) = config::load::<A::Config>(path) {
        checks.extend(A::doctor(copy.agent, live).await);
    }
    (checks, Some(cfg))
}

#[derive(Serialize)]
struct Report<'a> {
    ok: bool,
    checks: &'a [Check],
}

/// Print `checks` (JSON or text) and return whether none failed. With `strict`, warnings fail.
pub fn report(checks: &[Check], json: bool, strict: bool) -> bool {
    let ok = checks.iter().all(|c| match c.status {
        CheckStatus::Ok => true,
        CheckStatus::Warning => !strict,
        CheckStatus::Error => false,
    });
    // Command output for the user (not logging).
    let mut out = std::io::stdout().lock();
    if json {
        let _ = serde_json::to_writer_pretty(&mut out, &Report { ok, checks });
        let _ = writeln!(out);
    } else {
        for c in checks {
            let mark = match c.status {
                CheckStatus::Ok => "✓",
                CheckStatus::Warning => "!",
                CheckStatus::Error => "✗",
            };
            let _ = writeln!(out, "{mark} {}: {}", c.name, c.message);
            if let Some(h) = &c.hint {
                let _ = writeln!(out, "    → {h}");
            }
        }
        let _ = writeln!(out, "{}", if ok { "OK" } else { "problems found" });
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[derive(serde::Deserialize, schemars::JsonSchema, Default)]
    #[allow(dead_code)]
    struct AgentCfg {
        knowledge: Option<Knowledge>,
        tools: std::collections::BTreeMap<String, Vec<String>>,
    }

    #[derive(serde::Deserialize, schemars::JsonSchema, Default)]
    #[allow(dead_code)]
    struct Knowledge {
        path: String,
    }

    #[test]
    fn finds_unknown_keys_at_any_depth_with_suggestions() {
        let schema = schemars::schema_for!(Config<AgentCfg>).to_value();
        let raw = json!({
            "identity": {"id": "a", "name": "A"},
            "chanels": {},
            "http": {"enabled": true, "bnd": "x"},
            "agent": {
                "knowledge": {"pth": "docs"},
                "tools": {"any_tool_name": ["admin"]},
                "knowlege": {}
            },
        });
        #[cfg(feature = "matrix")]
        let raw = {
            let mut raw = raw;
            raw["channels"] = json!({"matrix": {"homserver": "h"}});
            raw
        };
        let mut found: Vec<(String, Option<String>)> = unknown_keys(&raw, &schema)
            .into_iter()
            .map(|c| (c.name, c.hint))
            .collect();
        found.sort();
        let hint = |s: &str| Some(format!("did you mean `{s}`?"));
        #[allow(unused_mut)]
        let mut expected = vec![
            ("agent.knowledge.pth".to_owned(), hint("path")),
            ("agent.knowlege".to_owned(), hint("knowledge")),
            ("chanels".to_owned(), hint("channels")),
            ("http.bnd".to_owned(), hint("bind")),
        ];
        #[cfg(feature = "matrix")]
        expected.insert(
            3,
            ("channels.matrix.homserver".to_owned(), hint("homeserver")),
        );
        assert_eq!(found, expected);
    }

    #[test]
    fn open_sections_are_not_checked() {
        // Config<Value>: an agent without a schema accepts anything under `agent:`.
        let schema = schemars::schema_for!(Config<Value>).to_value();
        let raw = json!({"identity": {"id": "a", "name": "A"}, "agent": {"whatever": 1}});
        assert!(unknown_keys(&raw, &schema).is_empty());
    }

    #[test]
    fn edit_distance() {
        assert_eq!(distance("knowlege", "knowledge"), 1);
        assert_eq!(distance("bnd", "bind"), 1);
        assert_eq!(distance("abc", "xyz"), 3);
    }
}
