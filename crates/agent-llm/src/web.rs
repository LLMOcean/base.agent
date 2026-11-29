//! Web tools: `web_fetch` (a URL → readable text) and `web_search`.
//!
//! ```yaml
//! agent:
//!   web:
//!     fetch:
//!       enabled: true
//!       allow_domains: []            # globs; empty = any public host
//!       deny_domains: ["*.internal.example.com"]
//!       native: false                # Claude API: use Claude's server-side web_fetch instead
//!     search:
//!       backend: claude              # claude | brave | tavily | searxng | none
//!       max_results: 5
//!       # brave: BRAVE_API_KEY, tavily: TAVILY_API_KEY, searxng: base_url (self-hosted)
//! ```
//!
//! `web_fetch` only reaches public addresses: the host is resolved first, every address is
//! checked (no loopback, private, link-local/metadata, CGNAT, multicast, ...), the connection is
//! pinned to the checked address (no DNS rebinding), and every redirect is checked again. Page
//! content is untrusted input for the model, never logged.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::knowledge::glob_match;
use crate::model::ProviderCapabilities;
use crate::{Tool, ToolContext, tool};

/// `web:` config section.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct WebConfig {
    pub fetch: FetchConfig,
    pub search: SearchConfig,
}

/// `web.fetch` options.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct FetchConfig {
    pub enabled: bool,
    /// Host globs that may be fetched (empty: any public host).
    pub allow_domains: Vec<String>,
    /// Host globs that may never be fetched.
    pub deny_domains: Vec<String>,
    /// Response bytes read at most.
    pub max_bytes: usize,
    /// Characters of text returned to the model at most.
    pub max_chars: usize,
    pub timeout_secs: u64,
    pub max_redirects: usize,
    /// Allow private and loopback addresses (tests, trusted intranets only).
    pub allow_private: bool,
    /// Use Claude's server-side `web_fetch` (Claude API only) instead of fetching locally.
    pub native: bool,
}

impl Default for FetchConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            allow_domains: Vec::new(),
            deny_domains: Vec::new(),
            max_bytes: 2_000_000,
            max_chars: 20_000,
            timeout_secs: 20,
            max_redirects: 5,
            allow_private: false,
            native: false,
        }
    }
}

/// Search backend.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum SearchBackend {
    #[default]
    None,
    /// Claude's server-side web search (Claude API; basic version on Vertex; not Bedrock).
    Claude,
    /// Brave Search API (`BRAVE_API_KEY`).
    Brave,
    /// Tavily (`TAVILY_API_KEY`).
    Tavily,
    /// A SearXNG instance (`base_url`), e.g. self-hosted.
    Searxng,
}

/// `web.search` options.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct SearchConfig {
    pub backend: SearchBackend,
    pub max_results: usize,
    /// Backend URL (required for SearXNG; overrides the Brave/Tavily API URL).
    pub base_url: Option<String>,
    /// Environment variable with the API key (default: `BRAVE_API_KEY` / `TAVILY_API_KEY`).
    pub api_key_env: Option<String>,
    /// Claude backend: searches per request.
    pub max_uses: Option<u32>,
    /// Claude backend: only these domains / never these domains.
    pub allowed_domains: Vec<String>,
    pub blocked_domains: Vec<String>,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            backend: SearchBackend::None,
            max_results: 5,
            base_url: None,
            api_key_env: None,
            max_uses: Some(5),
            allowed_domains: Vec::new(),
            blocked_domains: Vec::new(),
        }
    }
}

/// Client tools and Claude server tools for a [`WebConfig`].
#[derive(Default)]
pub struct WebTools {
    pub tools: Vec<Arc<dyn Tool>>,
    /// Server-side tool definitions for the request (`ModelRequest::server_tools`).
    pub server_tools: Vec<Value>,
}

impl WebConfig {
    /// Build the configured tools for a provider with `caps`.
    pub fn build(&self, caps: &ProviderCapabilities) -> Result<WebTools, String> {
        let mut out = WebTools::default();
        if self.fetch.enabled {
            if self.fetch.native {
                let version = caps
                    .server_web_fetch
                    .ok_or("web.fetch.native: this provider has no server-side web fetch")?;
                out.server_tools
                    .push(json!({ "type": version, "name": "web_fetch" }));
            } else {
                out.tools.push(fetch_tool(self.fetch.clone())?);
            }
        }
        match self.search.backend {
            SearchBackend::None => {}
            SearchBackend::Claude => {
                let version = caps.server_web_search.ok_or(
                    "web.search.backend claude: this provider has no server-side web search; \
                     use brave, tavily or searxng",
                )?;
                let mut def = json!({ "type": version, "name": "web_search" });
                if let Some(n) = self.search.max_uses {
                    def["max_uses"] = json!(n);
                }
                if !self.search.allowed_domains.is_empty() {
                    def["allowed_domains"] = json!(self.search.allowed_domains);
                }
                if !self.search.blocked_domains.is_empty() {
                    def["blocked_domains"] = json!(self.search.blocked_domains);
                }
                out.server_tools.push(def);
            }
            _ => out.tools.push(search_tool(self.search.clone())?),
        }
        Ok(out)
    }
}

// ---- fetch ------------------------------------------------------------------------------------

/// Whether `ip` is a public unicast address.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_v4(v4);
            }
            let s = v6.segments();
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00 // unique local
                || (s[0] & 0xffc0) == 0xfe80 // link-local
                || (s[0] == 0x2001 && s[1] == 0x0db8) // documentation
                || (s[0] == 0x0064 && s[1] == 0xff9b) // NAT64 (embeds IPv4)
                || (s[0] == 0x2002)) // 6to4 (embeds IPv4)
        }
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local() // incl. 169.254.169.254 cloud metadata
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || o[0] == 0
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // CGNAT 100.64/10
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // IETF protocol assignments
        || (o[0] == 198 && (o[1] & 0xfe) == 18) // benchmarking 198.18/15
        || o[0] >= 240) // reserved
}

#[derive(Deserialize, JsonSchema)]
struct FetchArgs {
    /// The http(s) URL to read.
    url: String,
}

fn fetch_tool(cfg: FetchConfig) -> Result<Arc<dyn Tool>, String> {
    let cfg = Arc::new(cfg);
    Ok(tool(
        "web_fetch",
        "Fetch a web page or text document by URL and return its readable text. Only public \
         http(s) URLs; content may be truncated.",
        move |args: FetchArgs, _ctx: ToolContext| {
            let cfg = Arc::clone(&cfg);
            async move { fetch(&cfg, &args.url).await }
        },
    ))
}

/// Fetch `url` under `cfg`'s rules; returns text for the model.
pub async fn fetch(cfg: &FetchConfig, url: &str) -> Result<String, String> {
    let mut url = reqwest::Url::parse(url).map_err(|e| format!("invalid URL: {e}"))?;
    for _ in 0..=cfg.max_redirects {
        let addr = vet(cfg, &url).await?;
        let host = url.host_str().unwrap_or_default().to_owned();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(cfg.timeout_secs.max(1)))
            .resolve(&host, addr) // pin the vetted address: no DNS rebinding
            .user_agent(concat!("base-agent-web-fetch/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| format!("http client: {e}"))?;
        let response = client
            .get(url.clone())
            .header(
                "accept",
                "text/html, text/plain, application/json, */*;q=0.5",
            )
            .send()
            .await
            .map_err(|e| format!("request failed: {}", e.without_url()))?;
        if response.status().is_redirection() {
            let location = response
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or("redirect without a location")?;
            url = url
                .join(location)
                .map_err(|e| format!("bad redirect: {e}"))?;
            continue;
        }
        if !response.status().is_success() {
            return Err(format!("HTTP {}", response.status()));
        }
        let mime = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let bytes = read_limited(response, cfg.max_bytes).await?;
        let text = if mime.contains("html") {
            html2text::from_read(bytes.as_slice(), 100).map_err(|e| format!("html: {e}"))?
        } else if mime.starts_with("text/")
            || mime.contains("json")
            || mime.contains("xml")
            || mime.is_empty()
        {
            String::from_utf8_lossy(&bytes).into_owned()
        } else {
            return Err(format!("unsupported content type `{mime}`"));
        };
        let mut text: String = text.chars().take(cfg.max_chars).collect();
        if text.chars().count() >= cfg.max_chars {
            text.push_str("\n…(truncated)");
        }
        return Ok(format!("Source: {url}\n\n{}", text.trim()));
    }
    Err(format!("more than {} redirects", cfg.max_redirects))
}

/// Check scheme, host lists and resolved addresses; returns the address to connect to.
async fn vet(cfg: &FetchConfig, url: &reqwest::Url) -> Result<SocketAddr, String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err("only http and https URLs".into());
    }
    let host = url
        .host_str()
        .ok_or("URL has no host")?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if cfg.deny_domains.iter().any(|p| glob_match(p, &host)) {
        return Err(format!("host `{host}` is blocked"));
    }
    if !cfg.allow_domains.is_empty() && !cfg.allow_domains.iter().any(|p| glob_match(p, &host)) {
        return Err(format!("host `{host}` is not on the allow list"));
    }
    let port = url.port_or_known_default().unwrap_or(443);
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let addrs: Vec<SocketAddr> = match bare.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => tokio::net::lookup_host((bare, port))
            .await
            .map_err(|_| format!("cannot resolve `{host}`"))?
            .collect(),
    };
    if addrs.is_empty() {
        return Err(format!("cannot resolve `{host}`"));
    }
    if !cfg.allow_private && addrs.iter().any(|a| !is_public(a.ip())) {
        tracing::info!(target: "audit", event = "web_fetch_blocked", "non-public address");
        return Err(format!("`{host}` is not a public address"));
    }
    Ok(addrs[0])
}

async fn read_limited(mut response: reqwest::Response, max: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| format!("read: {}", e.without_url()))?
    {
        let room = max.saturating_sub(out.len());
        out.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if out.len() >= max {
            break;
        }
    }
    Ok(out)
}

// ---- search -----------------------------------------------------------------------------------

#[derive(Deserialize, JsonSchema)]
struct SearchArgs {
    /// What to search the web for.
    query: String,
}

struct Hit {
    title: String,
    url: String,
    snippet: String,
}

fn search_tool(cfg: SearchConfig) -> Result<Arc<dyn Tool>, String> {
    let key_env = cfg.api_key_env.clone().or(match cfg.backend {
        SearchBackend::Brave => Some("BRAVE_API_KEY".into()),
        SearchBackend::Tavily => Some("TAVILY_API_KEY".into()),
        _ => None,
    });
    let key = match &key_env {
        Some(var) => Some(
            std::env::var(var)
                .ok()
                .filter(|k| !k.is_empty())
                .ok_or(format!("web.search: set {var}"))?,
        ),
        None => None,
    };
    if cfg.backend == SearchBackend::Searxng && cfg.base_url.is_none() {
        return Err("web.search.backend searxng needs base_url".into());
    }
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| format!("http client: {e}"))?;
    let state = Arc::new((cfg, key, http));
    Ok(tool(
        "web_search",
        "Search the web. Returns titles, URLs and snippets; fetch a URL for the full page.",
        move |args: SearchArgs, _ctx: ToolContext| {
            let state = Arc::clone(&state);
            async move {
                let (cfg, key, http) = &*state;
                let hits = search(cfg, key.as_deref(), http, &args.query).await?;
                if hits.is_empty() {
                    return Ok::<_, String>("No results.".to_owned());
                }
                Ok(hits
                    .iter()
                    .enumerate()
                    .map(|(i, h)| format!("{}. {} — {}\n   {}", i + 1, h.title, h.url, h.snippet))
                    .collect::<Vec<_>>()
                    .join("\n"))
            }
        },
    ))
}

async fn search(
    cfg: &SearchConfig,
    key: Option<&str>,
    http: &reqwest::Client,
    query: &str,
) -> Result<Vec<Hit>, String> {
    let n = cfg.max_results.clamp(1, 20);
    let err = |e: reqwest::Error| format!("search failed: {}", e.without_url());
    let field = |v: &Value, k: &str| v[k].as_str().unwrap_or_default().to_owned();
    let (results, snippet_key): (Vec<Value>, &str) = match cfg.backend {
        SearchBackend::Brave => {
            let base = cfg
                .base_url
                .as_deref()
                .unwrap_or("https://api.search.brave.com/res/v1/web/search");
            let body: Value = http
                .get(with_query(
                    base,
                    &[("q", query), ("count", &n.to_string())],
                )?)
                .header("x-subscription-token", key.unwrap_or_default())
                .header("accept", "application/json")
                .send()
                .await
                .and_then(reqwest::Response::error_for_status)
                .map_err(err)?
                .json()
                .await
                .map_err(err)?;
            (
                body["web"]["results"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default(),
                "description",
            )
        }
        SearchBackend::Tavily => {
            let base = cfg
                .base_url
                .as_deref()
                .unwrap_or("https://api.tavily.com/search");
            let body: Value = http
                .post(base)
                .bearer_auth(key.unwrap_or_default())
                .json(&json!({ "query": query, "max_results": n }))
                .send()
                .await
                .and_then(reqwest::Response::error_for_status)
                .map_err(err)?
                .json()
                .await
                .map_err(err)?;
            (
                body["results"].as_array().cloned().unwrap_or_default(),
                "content",
            )
        }
        SearchBackend::Searxng => {
            let base = cfg
                .base_url
                .as_deref()
                .unwrap_or_default()
                .trim_end_matches('/');
            let body: Value = http
                .get(with_query(
                    &format!("{base}/search"),
                    &[("q", query), ("format", "json")],
                )?)
                .send()
                .await
                .and_then(reqwest::Response::error_for_status)
                .map_err(err)?
                .json()
                .await
                .map_err(err)?;
            (
                body["results"].as_array().cloned().unwrap_or_default(),
                "content",
            )
        }
        SearchBackend::None | SearchBackend::Claude => return Ok(Vec::new()),
    };
    Ok(results
        .iter()
        .take(n)
        .map(|r| Hit {
            title: field(r, "title"),
            url: field(r, "url"),
            snippet: field(r, snippet_key).chars().take(400).collect(),
        })
        .collect())
}

/// `base` with `pairs` appended as an encoded query string.
fn with_query(base: &str, pairs: &[(&str, &str)]) -> Result<reqwest::Url, String> {
    let mut url = reqwest::Url::parse(base).map_err(|e| format!("bad search URL: {e}"))?;
    url.query_pairs_mut().extend_pairs(pairs);
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_address_checks() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "198.18.0.1",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "64:ff9b::a00:1",
            "2001:db8::1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip} must be blocked");
        }
        for ip in ["93.184.216.34", "1.1.1.1", "2606:4700:4700::1111"] {
            assert!(is_public(ip.parse().unwrap()), "{ip} is public");
        }
    }

    #[tokio::test]
    async fn vets_scheme_lists_and_private_hosts() {
        let cfg = FetchConfig {
            deny_domains: vec!["*.corp.example".into()],
            ..FetchConfig::default()
        };
        let v = |u: &str| {
            let cfg = cfg.clone();
            let u = reqwest::Url::parse(u).unwrap();
            async move { vet(&cfg, &u).await }
        };
        assert!(v("file:///etc/passwd").await.unwrap_err().contains("http"));
        assert!(
            v("http://wiki.corp.example/")
                .await
                .unwrap_err()
                .contains("blocked")
        );
        assert!(
            v("http://127.0.0.1:8080/")
                .await
                .unwrap_err()
                .contains("not a public")
        );
        assert!(
            v("http://[::1]/")
                .await
                .unwrap_err()
                .contains("not a public")
        );
        assert!(
            v("http://localhost/")
                .await
                .unwrap_err()
                .contains("not a public")
        );
        let allow = FetchConfig {
            allow_domains: vec!["docs.example.org".into()],
            ..FetchConfig::default()
        };
        let u = reqwest::Url::parse("https://other.example.org/").unwrap();
        assert!(vet(&allow, &u).await.unwrap_err().contains("allow list"));
    }

    /// A local site: `/page` (HTML), `/hop` (redirect to `/page`), `/away?to=` (redirect to an
    /// absolute URL), `/bin` (binary), `/search` (SearXNG JSON).
    async fn site() -> String {
        use axum::http::Uri;
        use axum::response::{IntoResponse, Redirect};
        use axum::routing::get;
        // The query value of `key` (axum's `Query` extractor isn't enabled in this workspace).
        fn param(uri: &Uri, key: &str) -> String {
            reqwest::Url::parse(&format!("http://x{uri}"))
                .unwrap()
                .query_pairs()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.into_owned())
                .unwrap_or_default()
        }
        let app = axum::Router::new()
            .route(
                "/page",
                get(|| async {
                    (
                        [("content-type", "text/html; charset=utf-8")],
                        "<html><head><title>T</title><script>evil()</script></head><body>\
                         <h1>Returns</h1><p>Returns are <b>free</b> within 30 days.</p></body></html>",
                    )
                }),
            )
            .route("/hop", get(|| async { Redirect::temporary("/page") }))
            .route(
                "/away",
                get(|uri: Uri| async move { Redirect::temporary(&param(&uri, "to")).into_response() }),
            )
            .route(
                "/bin",
                get(|| async { ([("content-type", "application/octet-stream")], vec![0u8; 10]) }),
            )
            .route(
                "/search",
                get(|uri: Uri| async move {
                    axum::Json(json!({"results": [
                        {"title": "Returns policy", "url": "https://shop.example/returns",
                         "content": format!("About {}", param(&uri, "q"))}
                    ]}))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    fn local(cfg: FetchConfig) -> FetchConfig {
        FetchConfig {
            allow_private: true, // the test site is on loopback
            ..cfg
        }
    }

    #[tokio::test]
    async fn fetches_html_as_text_and_follows_checked_redirects() {
        let base = site().await;
        let cfg = local(FetchConfig::default());
        let page = fetch(&cfg, &format!("{base}/hop")).await.unwrap();
        assert!(page.starts_with(&format!("Source: {base}/page")), "{page}");
        assert!(
            page.contains("# Returns") && page.contains("Returns are **free** within 30 days"),
            "{page}"
        );
        assert!(!page.contains("evil()"), "scripts are dropped: {page}");
        // Every hop is vetted again: a redirect to a denied host fails.
        let port = base.rsplit(':').next().unwrap();
        let deny = local(FetchConfig {
            deny_domains: vec!["127.0.0.2".into()],
            ..FetchConfig::default()
        });
        let err = fetch(
            &deny,
            &format!("{base}/away?to=http://127.0.0.2:{port}/page"),
        )
        .await
        .unwrap_err();
        assert!(err.contains("blocked"), "{err}");
        assert!(
            fetch(&cfg, &format!("{base}/bin"))
                .await
                .unwrap_err()
                .contains("unsupported")
        );
        let short = local(FetchConfig {
            max_chars: 10,
            ..FetchConfig::default()
        });
        assert!(
            fetch(&short, &format!("{base}/page"))
                .await
                .unwrap()
                .ends_with("…(truncated)")
        );
        // Without allow_private the same local site is refused.
        assert!(
            fetch(&FetchConfig::default(), &format!("{base}/page"))
                .await
                .unwrap_err()
                .contains("not a public")
        );
    }

    #[tokio::test]
    async fn searxng_backend_formats_results() {
        let base = site().await;
        let cfg = SearchConfig {
            backend: SearchBackend::Searxng,
            base_url: Some(base),
            ..SearchConfig::default()
        };
        let tools = WebConfig {
            search: cfg,
            ..WebConfig::default()
        }
        .build(&ProviderCapabilities::default())
        .unwrap();
        let out = tools.tools[0]
            .call(json!({"query": "returns"}), &ToolContext::detached())
            .await;
        assert_eq!(
            out.text,
            "1. Returns policy — https://shop.example/returns\n   About returns"
        );
    }

    #[test]
    fn claude_search_needs_provider_support() {
        let cfg = WebConfig {
            search: SearchConfig {
                backend: SearchBackend::Claude,
                allowed_domains: vec!["example.org".into()],
                ..SearchConfig::default()
            },
            ..WebConfig::default()
        };
        assert!(cfg.build(&ProviderCapabilities::default()).is_err());
        let caps = ProviderCapabilities {
            server_web_search: Some("web_search_20260209"),
            ..ProviderCapabilities::default()
        };
        let built = cfg.build(&caps).unwrap();
        assert!(built.tools.is_empty());
        assert_eq!(
            built.server_tools,
            [
                json!({"type": "web_search_20260209", "name": "web_search", "max_uses": 5,
                    "allowed_domains": ["example.org"]})
            ]
        );
    }
}
