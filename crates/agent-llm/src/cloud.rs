//! Claude on Amazon Bedrock and Google Cloud Vertex AI: endpoints and authentication.
//!
//! - **Bedrock** (`llm.provider: bedrock`): the Messages API at
//!   `https://bedrock-mantle.{region}.api.aws/anthropic/v1/messages`, model IDs with an
//!   `anthropic.` prefix (added if missing). Auth: a Bedrock API key (`AWS_BEARER_TOKEN_BEDROCK`
//!   or `llm.api_key`) as a bearer token, else SigV4 (service `bedrock-mantle`) with
//!   `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` / `AWS_SESSION_TOKEN`. Region:
//!   `llm.bedrock.region`, `AWS_REGION` or `AWS_DEFAULT_REGION`.
//! - **Vertex** (`llm.provider: vertex`): `…/publishers/anthropic/models/{model}:streamRawPredict`
//!   on the `global` endpoint by default (`us`/`eu` multi-region and single regions too); the
//!   body names the API version instead of the model. Auth: an OAuth access token from
//!   `GOOGLE_OAUTH_ACCESS_TOKEN`, the configured command (default
//!   `gcloud auth application-default print-access-token`), or the GCP metadata server
//!   (GKE/Cloud Run/GCE).
//!
//! Neither platform supports server-side refusal fallbacks; they are never sent there.
//! Credentials are read from the environment and never logged.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use aws_lc_rs::{digest, hmac};
use serde::Deserialize;

use crate::LlmError;

/// `llm.bedrock` options.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct BedrockOptions {
    /// AWS region (default: `AWS_REGION`, then `AWS_DEFAULT_REGION`).
    pub region: Option<String>,
}

/// `llm.vertex` options.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct VertexOptions {
    /// GCP project (default: `GOOGLE_CLOUD_PROJECT`, then `ANTHROPIC_VERTEX_PROJECT_ID`).
    pub project: Option<String>,
    /// `global` (recommended), `us`, `eu`, or a region like `us-east5` (default:
    /// `CLOUD_ML_REGION`, then `global`).
    pub region: Option<String>,
    /// Command printing an access token. Empty: no command.
    pub token_command: Vec<String>,
    /// Also try the GCP metadata server for a token.
    pub metadata_server: bool,
}

impl Default for VertexOptions {
    fn default() -> Self {
        Self {
            project: None,
            region: None,
            token_command: vec![
                "gcloud".into(),
                "auth".into(),
                "application-default".into(),
                "print-access-token".into(),
            ],
            metadata_server: true,
        }
    }
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

// ---- Bedrock ----------------------------------------------------------------------------------

/// How requests to Bedrock are authenticated.
pub(crate) enum BedrockAuth {
    Bearer(String),
    SigV4(AwsCredentials),
}

pub(crate) struct AwsCredentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
}

pub(crate) struct Bedrock {
    pub region: String,
    pub host: String,
    pub auth: BedrockAuth,
}

impl Bedrock {
    pub(crate) fn from_env(opts: &BedrockOptions, api_key: Option<&str>) -> Result<Self, LlmError> {
        let region = opts
            .region
            .clone()
            .or_else(|| env("AWS_REGION"))
            .or_else(|| env("AWS_DEFAULT_REGION"))
            .ok_or_else(|| {
                LlmError::Config("bedrock: set llm.bedrock.region or AWS_REGION".into())
            })?;
        let auth = match api_key
            .map(str::to_owned)
            .or_else(|| env("AWS_BEARER_TOKEN_BEDROCK"))
        {
            Some(token) => BedrockAuth::Bearer(token),
            None => match (env("AWS_ACCESS_KEY_ID"), env("AWS_SECRET_ACCESS_KEY")) {
                (Some(access_key_id), Some(secret_access_key)) => {
                    BedrockAuth::SigV4(AwsCredentials {
                        access_key_id,
                        secret_access_key,
                        session_token: env("AWS_SESSION_TOKEN"),
                    })
                }
                _ => {
                    return Err(LlmError::Config(
                        "bedrock: set AWS_BEARER_TOKEN_BEDROCK, or AWS_ACCESS_KEY_ID and \
                         AWS_SECRET_ACCESS_KEY"
                            .into(),
                    ));
                }
            },
        };
        Ok(Self {
            host: format!("bedrock-mantle.{region}.api.aws"),
            region,
            auth,
        })
    }

    /// Bedrock model ID: `anthropic.` prefix unless the ID already names a provider (e.g. an
    /// inference profile like `us.anthropic.…`).
    pub(crate) fn model_id(model: &str) -> String {
        if model.contains("anthropic.") {
            model.to_owned()
        } else {
            format!("anthropic.{model}")
        }
    }

    /// Headers to add for a POST of `body` to `path` on `host`.
    pub(crate) fn auth_headers(
        &self,
        host: &str,
        path: &str,
        body: &[u8],
    ) -> Vec<(String, String)> {
        match &self.auth {
            BedrockAuth::Bearer(token) => vec![("authorization".into(), format!("Bearer {token}"))],
            BedrockAuth::SigV4(creds) => {
                let now = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
                sigv4(&SigV4Request {
                    method: "POST",
                    host,
                    path,
                    query: "",
                    headers: &[("content-type", "application/json")],
                    payload: body,
                    service: "bedrock-mantle",
                    region: &self.region,
                    amz_date: &now,
                    creds,
                })
            }
        }
    }
}

/// A request to sign with AWS Signature Version 4.
pub(crate) struct SigV4Request<'a> {
    pub method: &'a str,
    pub host: &'a str,
    /// URI-encoded path, e.g. `/anthropic/v1/messages`.
    pub path: &'a str,
    /// Canonical query string (already sorted and encoded), or empty.
    pub query: &'a str,
    /// Extra headers to sign (lowercase names), besides `host` and `x-amz-date`.
    pub headers: &'a [(&'a str, &'a str)],
    pub payload: &'a [u8],
    pub service: &'a str,
    pub region: &'a str,
    /// `YYYYMMDDTHHMMSSZ`.
    pub amz_date: &'a str,
    pub creds: &'a AwsCredentials,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256_hex(data: &[u8]) -> String {
    hex(digest::digest(&digest::SHA256, data).as_ref())
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), data)
        .as_ref()
        .to_vec()
}

/// SigV4-sign `r`; returns the headers to send (`x-amz-date`, optional
/// `x-amz-security-token`, `x-amz-content-sha256`, `authorization`).
pub(crate) fn sigv4(r: &SigV4Request<'_>) -> Vec<(String, String)> {
    let date = &r.amz_date[..8];
    let payload_hash = sha256_hex(r.payload);
    let mut headers: Vec<(String, String)> = r
        .headers
        .iter()
        .map(|(k, v)| ((*k).to_owned(), v.trim().to_owned()))
        .collect();
    headers.push(("host".into(), r.host.to_owned()));
    headers.push(("x-amz-date".into(), r.amz_date.to_owned()));
    if let Some(token) = &r.creds.session_token {
        headers.push(("x-amz-security-token".into(), token.clone()));
    }
    headers.sort();
    let canonical_headers: String = headers.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let signed_headers = headers
        .iter()
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let canonical = format!(
        "{}\n{}\n{}\n{canonical_headers}\n{signed_headers}\n{payload_hash}",
        r.method, r.path, r.query
    );
    let scope = format!("{date}/{}/{}/aws4_request", r.region, r.service);
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{}\n{scope}\n{}",
        r.amz_date,
        sha256_hex(canonical.as_bytes())
    );
    let k_date = hmac_sha256(
        format!("AWS4{}", r.creds.secret_access_key).as_bytes(),
        date.as_bytes(),
    );
    let k_region = hmac_sha256(&k_date, r.region.as_bytes());
    let k_service = hmac_sha256(&k_region, r.service.as_bytes());
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let signature = hex(&hmac_sha256(&k_signing, to_sign.as_bytes()));

    let mut out = vec![("x-amz-date".to_owned(), r.amz_date.to_owned())];
    if let Some(token) = &r.creds.session_token {
        out.push(("x-amz-security-token".into(), token.clone()));
    }
    out.push(("x-amz-content-sha256".into(), payload_hash));
    out.push((
        "authorization".into(),
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, \
             Signature={signature}",
            r.creds.access_key_id
        ),
    ));
    out
}

// ---- Vertex -----------------------------------------------------------------------------------

pub(crate) struct Vertex {
    pub project: String,
    pub region: String,
    opts: VertexOptions,
    http: reqwest::Client,
    token: Mutex<Option<(String, Instant)>>,
}

impl Vertex {
    pub(crate) fn from_env(opts: &VertexOptions, http: reqwest::Client) -> Result<Self, LlmError> {
        let project = opts
            .project
            .clone()
            .or_else(|| env("GOOGLE_CLOUD_PROJECT"))
            .or_else(|| env("ANTHROPIC_VERTEX_PROJECT_ID"))
            .ok_or_else(|| {
                LlmError::Config("vertex: set llm.vertex.project or GOOGLE_CLOUD_PROJECT".into())
            })?;
        let region = opts
            .region
            .clone()
            .or_else(|| env("CLOUD_ML_REGION"))
            .unwrap_or_else(|| "global".into());
        Ok(Self {
            project,
            region,
            opts: opts.clone(),
            http,
            token: Mutex::default(),
        })
    }

    /// Base URL of the Vertex API for the region (overridable with `llm.base_url`).
    pub(crate) fn base_url(&self) -> String {
        match self.region.as_str() {
            "global" => "https://aiplatform.googleapis.com".into(),
            multi @ ("us" | "eu") => format!("https://aiplatform.{multi}.rep.googleapis.com"),
            region => format!("https://{region}-aiplatform.googleapis.com"),
        }
    }

    /// Streaming endpoint for `model`.
    pub(crate) fn url(&self, base: &str, model: &str) -> String {
        format!(
            "{}/v1/projects/{}/locations/{}/publishers/anthropic/models/{model}:streamRawPredict",
            base.trim_end_matches('/'),
            self.project,
            self.region
        )
    }

    /// Forget the cached token (after a 401).
    pub(crate) fn invalidate(&self) {
        *self
            .token
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// A valid access token, cached until shortly before it expires.
    pub(crate) async fn token(&self) -> Result<String, LlmError> {
        if let Some((t, until)) = self
            .token
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            && Instant::now() < until
        {
            return Ok(t);
        }
        let (token, lifetime) = self.fetch_token().await?;
        let until = Instant::now() + lifetime.saturating_sub(Duration::from_secs(300));
        *self
            .token
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((token.clone(), until));
        Ok(token)
    }

    async fn fetch_token(&self) -> Result<(String, Duration), LlmError> {
        if let Some(t) = env("GOOGLE_OAUTH_ACCESS_TOKEN") {
            return Ok((t, Duration::from_secs(600)));
        }
        let mut problems = Vec::new();
        if let Some((program, args)) = self.opts.token_command.split_first() {
            match tokio::process::Command::new(program)
                .args(args)
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .output()
                .await
            {
                Ok(out) if out.status.success() => {
                    let token = String::from_utf8_lossy(&out.stdout).trim().to_owned();
                    if !token.is_empty() {
                        // gcloud tokens live about an hour.
                        return Ok((token, Duration::from_secs(3000)));
                    }
                    problems.push(format!("`{program}` printed no token"));
                }
                Ok(out) => problems.push(format!("`{program}` failed ({})", out.status)),
                Err(e) => problems.push(format!("`{program}`: {e}")),
            }
        }
        if self.opts.metadata_server {
            #[derive(Deserialize)]
            struct MetadataToken {
                access_token: String,
                expires_in: u64,
            }
            let url = "http://metadata.google.internal/computeMetadata/v1/instance/\
                       service-accounts/default/token";
            match self
                .http
                .get(url)
                .header("Metadata-Flavor", "Google")
                .timeout(Duration::from_secs(3))
                .send()
                .await
            {
                Ok(r) if r.status().is_success() => {
                    let t: MetadataToken = r.json().await?;
                    return Ok((t.access_token, Duration::from_secs(t.expires_in)));
                }
                Ok(r) => problems.push(format!("metadata server: HTTP {}", r.status())),
                Err(_) => problems.push("metadata server unreachable".into()),
            }
        }
        Err(LlmError::Config(format!(
            "vertex: no access token (set GOOGLE_OAUTH_ACCESS_TOKEN, or log in with \
             `gcloud auth application-default login`): {}",
            problems.join("; ")
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AWS's published SigV4 example (IAM ListUsers, 2015-08-30).
    #[test]
    fn sigv4_matches_the_aws_test_vector() {
        let creds = AwsCredentials {
            access_key_id: "AKIDEXAMPLE".into(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
            session_token: None,
        };
        let headers = sigv4(&SigV4Request {
            method: "GET",
            host: "iam.amazonaws.com",
            path: "/",
            query: "Action=ListUsers&Version=2010-05-08",
            headers: &[(
                "content-type",
                "application/x-www-form-urlencoded; charset=utf-8",
            )],
            payload: b"",
            service: "iam",
            region: "us-east-1",
            amz_date: "20150830T123600Z",
            creds: &creds,
        });
        let auth = &headers
            .iter()
            .find(|(k, _)| k == "authorization")
            .unwrap()
            .1;
        assert_eq!(
            auth,
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/iam/aws4_request, \
             SignedHeaders=content-type;host;x-amz-date, \
             Signature=5d672d79c15b13162d9279b0855cfba6789a8edb4c82c400e06b5924a6f2b5d7"
        );
    }

    #[test]
    fn session_tokens_are_signed_and_sent() {
        let creds = AwsCredentials {
            access_key_id: "AKID".into(),
            secret_access_key: "secret".into(),
            session_token: Some("tok".into()),
        };
        let h = sigv4(&SigV4Request {
            method: "POST",
            host: "bedrock-mantle.us-east-1.api.aws",
            path: "/anthropic/v1/messages",
            query: "",
            headers: &[("content-type", "application/json")],
            payload: b"{}",
            service: "bedrock-mantle",
            region: "us-east-1",
            amz_date: "20261129T120000Z",
            creds: &creds,
        });
        let get = |k: &str| h.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        assert_eq!(get("x-amz-security-token"), Some("tok"));
        assert!(get("authorization").unwrap().contains(
            "/20261129/us-east-1/bedrock-mantle/aws4_request, \
             SignedHeaders=content-type;host;x-amz-date;x-amz-security-token,"
        ));
    }

    #[test]
    fn bedrock_model_ids_and_vertex_urls() {
        assert_eq!(
            Bedrock::model_id("claude-opus-5-5"),
            "anthropic.claude-opus-5-5"
        );
        assert_eq!(
            Bedrock::model_id("anthropic.claude-haiku-5-5"),
            "anthropic.claude-haiku-5-5"
        );
        assert_eq!(
            Bedrock::model_id("us.anthropic.claude-opus-5-5"),
            "us.anthropic.claude-opus-5-5"
        );
        let mk = |region: &str| Vertex {
            project: "p".into(),
            region: region.into(),
            opts: VertexOptions::default(),
            http: reqwest::Client::new(),
            token: Mutex::default(),
        };
        let v = mk("global");
        assert_eq!(
            v.url(&v.base_url(), "claude-opus-5-5"),
            "https://aiplatform.googleapis.com/v1/projects/p/locations/global/publishers/anthropic/models/claude-opus-5-5:streamRawPredict"
        );
        assert_eq!(
            mk("eu").base_url(),
            "https://aiplatform.eu.rep.googleapis.com"
        );
        assert_eq!(
            mk("us-east5").base_url(),
            "https://us-east5-aiplatform.googleapis.com"
        );
    }
}
