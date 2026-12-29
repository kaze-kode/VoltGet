// SPDX-License-Identifier: AGPL-3.0-only
//! Telegram, through the Bot API: the file sent as a document to a chat,
//! group or channel the user's bot can post in.
//!
//! This is a delivery, not storage: the Bot API takes a document of at most
//! 50 MB from a bot (`ProviderKind::max_file_bytes`), in one request, so an
//! interrupted send starts again. A self-hosted Bot API server raises that
//! limit; it is a target option, and the same limit is applied until such a
//! server is shown to work. Telegram's "slow down" (`429` with
//! `parameters.retry_after`) is honoured. Done means the message Telegram
//! returns carries a document of the local file's size.
//!
//! The bot token is part of the request path (`/bot<token>/...`), so the
//! URL is never logged: errors go through `redact`, which cuts every URL to
//! its host.

use serde::Deserialize;

use crate::http::{CloudRequest, CloudResponse, CloudTransport, Method};
use crate::upload::{Export, Finished, Progress, RemoteHash};
use crate::{CloudError, Credentials, RemoteFile};

#[derive(Deserialize)]
struct Answer {
    ok: bool,
    result: Option<Message>,
    description: Option<String>,
    parameters: Option<Parameters>,
}

#[derive(Deserialize)]
struct Parameters {
    retry_after: Option<u64>,
}

#[derive(Deserialize)]
struct Message {
    message_id: i64,
    chat: Option<Chat>,
    document: Option<Document>,
}

#[derive(Deserialize)]
struct Chat {
    id: i64,
}

#[derive(Deserialize)]
struct Document {
    file_name: Option<String>,
    file_size: Option<u64>,
}

/// Test hook: the wait a 429 naming `retry_after` in its JSON is read as.
#[cfg(test)]
pub(crate) fn tests_status_for_retry_after(retry_after: u64) -> Option<u64> {
    let body = format!(r#"{{"ok":false,"error_code":429,"description":"Too Many Requests","parameters":{{"retry_after":{retry_after}}}}}"#);
    match classify(&CloudResponse { status: 429, body: bytes::Bytes::from(body), ..Default::default() }) {
        Some(CloudError::RateLimited { retry_after_secs }) => retry_after_secs,
        _ => None,
    }
}

fn classify(r: &CloudResponse) -> Option<CloudError> {
    if r.ok() {
        return None;
    }
    let a: Option<Answer> = serde_json::from_slice(&r.body).ok();
    let description = a.as_ref().and_then(|a| a.description.clone()).unwrap_or_default().to_ascii_lowercase();
    Some(match r.status {
        429 => CloudError::RateLimited { retry_after_secs: a.and_then(|a| a.parameters).and_then(|p| p.retry_after).map(crate::http::cap_retry_after).or(r.retry_after()) },
        // A token Telegram does not know: 401, or 404 for the whole path.
        401 => CloudError::AuthRequired,
        404 if !description.contains("chat") => CloudError::AuthRequired,
        400 if description.contains("chat not found") => CloudError::InvalidDestination("the chat was not found".into()),
        403 => CloudError::InvalidDestination("the bot may not post in that chat".into()),
        413 => CloudError::TooLarge { provider: "telegram", limit: 50 * 1000 * 1000 },
        s if s >= 500 => CloudError::Temporary(format!("Telegram answered {s}")),
        s => CloudError::Permanent(format!("Telegram answered {s}: {}", crate::redact(&description))),
    })
}

/// A random multipart boundary that cannot occur in the parts' headers.
fn boundary() -> String {
    format!("voltget-{}", hex::encode(rand::random::<[u8; 12]>()))
}

/// The file name for a `Content-Disposition`: quotes and line breaks
/// dropped, as a header value cannot carry them.
fn disposition_name(name: &str) -> String {
    name.chars().filter(|c| !matches!(c, '"' | '\r' | '\n' | '\\')).collect()
}

pub(crate) async fn upload(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress, chat_id: &str, api_base: Option<&str>) -> Result<Finished, CloudError> {
    let total = x.identity.size;
    let data = x.read_chunk(0, total).await?;
    let b = boundary();
    let mut body = Vec::with_capacity(data.len() + 512);
    let field = |body: &mut Vec<u8>, name: &str, value: &str| {
        body.extend_from_slice(format!("--{b}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes());
    };
    field(&mut body, "chat_id", chat_id.trim());
    field(&mut body, "disable_content_type_detection", "true");
    body.extend_from_slice(
        format!("--{b}\r\nContent-Disposition: form-data; name=\"document\"; filename=\"{}\"\r\nContent-Type: application/octet-stream\r\n\r\n", disposition_name(&x.name)).as_bytes(),
    );
    body.extend_from_slice(&data);
    body.extend_from_slice(format!("\r\n--{b}--\r\n").as_bytes());
    let body = bytes::Bytes::from(body);
    let base = api_base.unwrap_or(&x.endpoints.telegram).trim_end_matches('/').to_string();
    let content_type = format!("multipart/form-data; boundary={b}");
    let r = x
        .call(
            t,
            p,
            &|c| {
                let token = match c {
                    Credentials::Telegram { bot_token } => bot_token.as_str(),
                    _ => "",
                };
                CloudRequest::new(Method::Post, format!("{base}/bot{token}/sendDocument")).header("Content-Type", content_type.clone()).body(body.clone()).timeout(std::time::Duration::from_secs(600))
            },
            &classify,
        )
        .await?;
    x.committed = total;
    p.committed(total, &x.session);
    // One request carries the whole file, so it cannot be paced as it goes.
    // It is counted (not waited for: the message is already posted), so the
    // other exports keep to the shared limit.
    x.count_sent(total);
    let a: Answer = r.json("the sent document")?;
    let m = a.result.filter(|_| a.ok).ok_or_else(|| CloudError::Permanent("Telegram did not confirm the message".into()))?;
    let d = m.document.ok_or_else(|| CloudError::Mismatch("Telegram's message carries no document".into()))?;
    let size = d.file_size.ok_or_else(|| CloudError::Mismatch("Telegram reported no size".into()))?;
    let id = format!("{}:{}", m.chat.map_or(0, |c| c.id), m.message_id);
    Ok(Finished { remote: RemoteFile { id, name: d.file_name.unwrap_or_default(), size, checked_by: None }, hash: RemoteHash::None })
}
