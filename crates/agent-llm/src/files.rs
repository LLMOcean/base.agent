//! Files and images sent with a message, passed to the model (in memory; never stored, never
//! logged). Images (PNG, JPEG, GIF, WebP) become image parts, PDFs document parts, text-like
//! files their text; other types are named but not sent.
//!
//! ```yaml
//! agent:
//!   files: { enabled: true, max_bytes: 10000000, max_files: 5 }
//! ```

use agent_core::prelude::*;
use base64::Engine;
use serde::Deserialize;

use crate::model::Part;

/// `files:` config section.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct FilesConfig {
    pub enabled: bool,
    /// Largest file read, in bytes.
    pub max_bytes: u64,
    /// Files per message at most (the rest are named only).
    pub max_files: usize,
    /// Characters of a text file passed on at most.
    pub max_text_chars: usize,
}

impl Default for FilesConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_bytes: 10_000_000,
            max_files: 5,
            max_text_chars: 100_000,
        }
    }
}

const IMAGE_TYPES: &[&str] = &["image/png", "image/jpeg", "image/gif", "image/webp"];

/// The attachment's MIME type, from the platform or the file name.
fn mime_of(a: &Attachment) -> String {
    if let Some(m) = &a.mime {
        return m.split(';').next().unwrap_or(m).trim().to_ascii_lowercase();
    }
    let ext = a
        .name
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "pdf" => "application/pdf",
        "txt" | "log" => "text/plain",
        "md" => "text/markdown",
        "csv" => "text/csv",
        "json" => "application/json",
        _ => "application/octet-stream",
    }
    .into()
}

fn is_text(mime: &str) -> bool {
    mime.starts_with("text/") || matches!(mime, "application/json" | "application/xml")
}

/// Parts for the attachments of `msg`.
pub(crate) async fn attachment_parts(
    ctx: &TurnContext,
    msg: &Envelope,
    cfg: &FilesConfig,
) -> Vec<Part> {
    let mut parts = Vec::new();
    let (mut sent, mut bytes_total) = (0usize, 0usize);
    for (i, a) in msg.content.attachments.iter().enumerate() {
        let mime = mime_of(a);
        let supported =
            IMAGE_TYPES.contains(&mime.as_str()) || mime == "application/pdf" || is_text(&mime);
        if !supported {
            parts.push(Part::Text(format!(
                "\n[file {}: type {mime} can't be read]",
                a.name
            )));
            continue;
        }
        if i >= cfg.max_files {
            parts.push(Part::Text(format!(
                "\n[file {}: not read, too many files]",
                a.name
            )));
            continue;
        }
        // Checked here too, so no channel downloads a file it was told is too large.
        if a.size.is_some_and(|s| s > cfg.max_bytes) {
            parts.push(Part::Text(format!(
                "\n[file {}: too large to read]",
                a.name
            )));
            continue;
        }
        let data = match ctx.fetch_attachment(a, cfg.max_bytes).await {
            Ok(d) => d,
            Err(e) => {
                tracing::info!(error = %e, "attachment not read");
                parts.push(Part::Text(format!("\n[file {}: couldn't be read]", a.name)));
                continue;
            }
        };
        sent += 1;
        bytes_total += data.len();
        let b64 = || base64::engine::general_purpose::STANDARD.encode(&data);
        if IMAGE_TYPES.contains(&mime.as_str()) {
            parts.push(Part::Image {
                media_type: mime,
                data: b64(),
            });
        } else if mime == "application/pdf" {
            parts.push(Part::Document {
                media_type: mime,
                data: b64(),
                name: a.name.clone(),
            });
        } else {
            let text: String = String::from_utf8_lossy(&data)
                .chars()
                .take(cfg.max_text_chars)
                .collect();
            parts.push(Part::Text(format!(
                "\n<file name=\"{}\">\n{text}\n</file>",
                a.name
            )));
        }
    }
    // Metadata only.
    tracing::info!(
        files = msg.content.attachments.len(),
        sent,
        bytes = bytes_total,
        "attachments"
    );
    parts
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn att(name: &str, mime: Option<&str>) -> Attachment {
        Attachment {
            kind: AttachmentKind::File,
            name: name.into(),
            mime: mime.map(Into::into),
            size: None,
            source: json!({}),
        }
    }

    #[test]
    fn mime_from_platform_or_extension() {
        assert_eq!(mime_of(&att("a.PNG", None)), "image/png");
        assert_eq!(mime_of(&att("x", Some("image/jpeg; q=1"))), "image/jpeg");
        assert_eq!(mime_of(&att("doc.pdf", None)), "application/pdf");
        assert_eq!(mime_of(&att("blob", None)), "application/octet-stream");
        assert!(is_text("text/csv") && is_text("application/json") && !is_text("image/png"));
    }
}
