//! Explicitly opted-in conversation channel over the existing local MCP owner.
//! No polling, selection, receipt writes or owner startup happens in this client.
//! The one output writer confirms only a complete line followed by a flush.

use super::*;
use anyhow::{Context, ensure};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinSet;

const CREDENTIAL: &str = "erlkonig-delivery-credential";
const CAPABILITY: &str = "erlkonig/delivery";

/// Same command lifetime as ordinary stdio, with an explicit private scoped
/// credential file. The file is read, never generated or modified here.
pub fn stdio(layout: &Layout, url: &str, credential_file: &Path) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let input = unix_io::Stdio::duplicate(libc::STDIN_FILENO)?;
        let output = unix_io::Stdio::duplicate(libc::STDOUT_FILENO)?;
        let secret = zeroize::Zeroizing::new(
            credentials::load(credential_file).map_err(anyhow::Error::msg)?,
        );
        forward(layout, url, &secret, input, output).await
    })
}

/// The caller supplies an already issued launch credential. Unknown/revoked
/// credentials cannot opt a tools-only session into channel delivery.
pub async fn forward(
    layout: &Layout,
    url: &str,
    credential: &str,
    input: impl AsyncRead + Unpin,
    output: impl AsyncWrite + Unpin,
) -> Result<()> {
    let address = destination(url)?;
    let token = zeroize::Zeroizing::new(
        credentials::load(&layout.dir.join("mcp.token")).map_err(anyhow::Error::msg)?,
    );
    let mut authorization = HeaderValue::from_str(&format!("Bearer {}", &*token))?;
    authorization.set_sensitive(true);
    let mut credential =
        HeaderValue::from_str(credential).map_err(|_| anyhow!("invalid delivery credential"))?;
    credential.set_sensitive(true);
    let mut drivers = JoinSet::new();
    let post_sender = connect(address, &mut drivers).await?;
    let get_sender = connect(address, &mut drivers).await?;
    let confirm_sender = connect(address, &mut drivers).await?;
    let (frames, incoming) = mpsc::channel(16);
    // At most two complete reports/replies can be queued; TCP backpressure
    // bounds producers while stdout is blocked. Only writer owns stdout.
    let (out, outgoing) = mpsc::channel(2);
    let (ready, session) = watch::channel(None);
    // This client's EOF-triggered DELETE may end SSE before its HTTP reply.
    // Only that deliberate close can defer a clean SSE EOF to the DELETE.
    let deleting_session = AtomicBool::new(false);
    let reader = read_input(input, frames);
    let tools = tool_exchange(
        post_sender,
        incoming,
        out.clone(),
        ready,
        address,
        &authorization,
        &credential,
        &deleting_session,
    );
    let news = receive(
        get_sender,
        confirm_sender,
        session,
        out,
        address,
        &authorization,
        &credential,
        &deleting_session,
    );
    let writer = write_output(output, outgoing);
    tokio::pin!(reader, tools, news, writer);
    let result = tokio::select! {
        result = &mut tools => result,
        result = &mut news => result,
        result = &mut writer => result,
        result = &mut reader => {
            result?;
            // Same bounded EOF drain as the ordinary bridge. Dropping a
            // delivery before its confirmation leaves the server's claim held.
            tokio::select! {
                result = &mut tools => result,
                result = &mut writer => result,
                result = &mut news => result,
                _ = tokio::time::sleep(EOF_DRAIN) => Ok(()),
            }
        },
        _ = drivers.join_next() => Err(anyhow!("Erlkonig connection ended; delivery may be held; nothing was replayed")),
    };
    drivers.abort_all();
    while drivers.join_next().await.is_some() {}
    result
}

async fn connect(
    address: SocketAddr,
    drivers: &mut JoinSet<()>,
) -> Result<SendRequest<Full<Bytes>>> {
    let socket = tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(address))
        .await
        .map_err(|_| anyhow!("Erlkonig is unavailable"))??;
    let (sender, connection) = http1::Builder::new()
        .max_headers(32)
        .max_buf_size(32 * 1024)
        .handshake(TokioIo::new(socket))
        .await?;
    drivers.spawn(async move {
        let _ = connection.await;
    });
    Ok(sender)
}

fn bound_request(
    method: Method,
    body: Vec<u8>,
    address: SocketAddr,
    authorization: &HeaderValue,
    credential: &HeaderValue,
    session: Option<&Session>,
) -> Result<Request<Full<Bytes>>> {
    let mut result = request(method.clone(), body, address, authorization, session)?;
    result.headers_mut().insert(CREDENTIAL, credential.clone());
    if method == Method::GET {
        result
            .headers_mut()
            .insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
    }
    Ok(result)
}

async fn post_bound(
    sender: &mut SendRequest<Full<Bytes>>,
    frame: Vec<u8>,
    address: SocketAddr,
    authorization: &HeaderValue,
    credential: &HeaderValue,
    session: Option<&Session>,
) -> Result<(hyper::http::response::Parts, Bytes)> {
    let response = sender
        .send_request(bound_request(
            Method::POST,
            frame,
            address,
            authorization,
            credential,
            session,
        )?)
        .await
        .map_err(|_| anyhow!("MCP request outcome is unknown; no retry"))?;
    let (parts, body) = response.into_parts();
    ensure!(
        matches!(parts.status, StatusCode::OK | StatusCode::ACCEPTED),
        "bound MCP request refused; no retry"
    );
    if parts.status == StatusCode::OK {
        ensure!(
            parts
                .headers
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.split(';').next())
                == Some("application/json"),
            "bound POST requires JSON"
        );
    }
    let bytes = Limited::new(body, Limits::default().response_bytes)
        .collect()
        .await
        .map_err(|_| anyhow!("MCP response interrupted or oversized; outcome unknown"))?
        .to_bytes();
    ensure!(
        parts.status != StatusCode::ACCEPTED || bytes.is_empty(),
        "notification acknowledgement has a body"
    );
    Ok((parts, bytes))
}

// Ephemeral JSON syntax objects, not retained collection/catalogue state.
type Object = BTreeMap<String, Box<RawValue>>;

fn request_capability(frame: Vec<u8>) -> Result<Vec<u8>> {
    let mut object: Object = serde_json::from_slice(&frame)?;
    if object
        .get("method")
        .is_none_or(|m| m.get() != "\"initialize\"")
    {
        return Ok(frame);
    }
    let mut params: Object =
        serde_json::from_str(object.get("params").context("initialize params")?.get())?;
    let mut capabilities: Value = serde_json::from_str(
        params
            .get("capabilities")
            .context("initialize capabilities")?
            .get(),
    )?;
    let capabilities = capabilities
        .as_object_mut()
        .context("initialize capabilities object")?;
    let experimental = capabilities
        .entry("experimental")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("experimental capabilities object")?;
    experimental.insert(CAPABILITY.into(), json!({}));
    params.insert(
        "capabilities".into(),
        serde_json::value::to_raw_value(&capabilities)?,
    );
    object.insert("params".into(), serde_json::value::to_raw_value(&params)?);
    Ok(serde_json::to_vec(&object)?)
}

fn channel_capability(body: &[u8]) -> Result<(Vec<u8>, bool)> {
    let mut object: Object = serde_json::from_slice(body)?;
    let Some(result) = object.get("result") else {
        return Ok((body.to_vec(), false));
    };
    let mut result: Value = serde_json::from_str(result.get())?;
    let enabled =
        result.pointer("/capabilities/experimental/erlkonig~1delivery") == Some(&json!({}));
    if enabled {
        result["capabilities"]["experimental"]["claude/channel"] = json!({});
        object.insert("result".into(), serde_json::value::to_raw_value(&result)?);
    }
    Ok((serde_json::to_vec(&object)?, enabled))
}

struct Output {
    bytes: Vec<u8>,
    flushed: Option<oneshot::Sender<()>>,
}

async fn write_output(
    mut output: impl AsyncWrite + Unpin,
    mut queue: mpsc::Receiver<Output>,
) -> Result<()> {
    while let Some(frame) = queue.recv().await {
        output.write_all(&frame.bytes).await?;
        output.write_all(b"\n").await?;
        output.flush().await?;
        if let Some(done) = frame.flushed {
            let _ = done.send(());
        }
    }
    Ok(())
}

async fn tool_exchange(
    mut sender: SendRequest<Full<Bytes>>,
    mut incoming: mpsc::Receiver<Vec<u8>>,
    output: mpsc::Sender<Output>,
    ready: watch::Sender<Option<Session>>,
    address: SocketAddr,
    authorization: &HeaderValue,
    credential: &HeaderValue,
    deleting_session: &AtomicBool,
) -> Result<()> {
    let mut session = None;
    let mut enabled = false;
    while let Some(frame) = incoming.recv().await {
        let frame = request_capability(frame)?;
        let (parts, body) = post_bound(
            &mut sender,
            frame.clone(),
            address,
            authorization,
            credential,
            session.as_ref(),
        )
        .await?;
        if parts.status == StatusCode::ACCEPTED {
            if enabled
                && serde_json::from_slice::<Message<'_>>(&frame).is_ok_and(|m| m.initialized())
            {
                let mut selected = session.clone().context("initialized without a session")?;
                selected.initialized = true;
                ready
                    .send(Some(selected))
                    .map_err(|_| anyhow!("delivery receiver stopped"))?;
            }
            continue;
        }
        let bytes = if parts.headers.contains_key(SESSION_HEADER) {
            ensure!(session.is_none(), "bound session replacement refused");
            session = Some(Session::from_initialize(&parts, &body, frame)?);
            let (body, negotiated) = channel_capability(&body)?;
            enabled = negotiated;
            body
        } else {
            body.to_vec()
        };
        output
            .send(Output {
                bytes: response_line(&bytes)?,
                flushed: None,
            })
            .await
            .map_err(|_| anyhow!("stdout writer stopped"))?;
    }
    if let Some(session) = session {
        deleting_session.store(true, Ordering::SeqCst);
        let response = sender
            .send_request(bound_request(
                Method::DELETE,
                vec![],
                address,
                authorization,
                credential,
                Some(&session),
            )?)
            .await
            .context("session DELETE outcome unknown; no retry")?;
        ensure!(
            response.status() == StatusCode::NO_CONTENT,
            "session DELETE refused; no retry"
        );
    }
    Ok(())
}

async fn receive(
    mut get: SendRequest<Full<Bytes>>,
    mut confirm: SendRequest<Full<Bytes>>,
    mut ready: watch::Receiver<Option<Session>>,
    output: mpsc::Sender<Output>,
    address: SocketAddr,
    authorization: &HeaderValue,
    credential: &HeaderValue,
    deleting_session: &AtomicBool,
) -> Result<()> {
    let session = loop {
        if let Some(session) = ready.borrow().clone() {
            break session;
        }
        ready
            .changed()
            .await
            .context("no negotiated delivery session")?;
    };
    let response = get
        .send_request(bound_request(
            Method::GET,
            vec![],
            address,
            authorization,
            credential,
            Some(&session),
        )?)
        .await?;
    ensure!(
        response.status() == StatusCode::OK,
        "delivery stream refused"
    );
    ensure!(
        response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            == Some("text/event-stream"),
        "delivery stream must be SSE"
    );
    let mut body = response.into_body();
    let mut decoder = Decoder::new(Limits::default().response_bytes);
    while let Some(frame) = body.frame().await {
        let frame = frame.context("delivery stream interrupted; pending delivery is held")?;
        let Ok(bytes) = frame.into_data() else {
            continue;
        };
        for byte in bytes {
            let Some(event) = decoder.byte(byte)? else {
                continue;
            };
            let (report, delivery) = event.channel()?;
            let (flushed, accepted) = oneshot::channel();
            output
                .send(Output {
                    bytes: report,
                    flushed: Some(flushed),
                })
                .await
                .map_err(|_| anyhow!("stdout writer stopped; delivery held"))?;
            accepted
                .await
                .context("stdout not completely flushed; delivery held")?;
            if let Some(delivery) = delivery {
                let request = serde_json::to_vec(
                    &json!({"jsonrpc":"2.0","id":"erlkonig-confirm","method":"erlkonig/delivery/confirm","params":{"delivery":delivery}}),
                )?;
                let (parts, body) = post_bound(
                    &mut confirm,
                    request,
                    address,
                    authorization,
                    credential,
                    Some(&session),
                )
                .await?;
                let answer: Value = serde_json::from_slice(&body)?;
                ensure!(
                    parts.status == StatusCode::OK
                        && answer["id"] == "erlkonig-confirm"
                        && answer["result"]["settled"] == true
                        && answer["result"]["already"].is_boolean()
                        && answer.get("error").is_none(),
                    "delivery confirmation failed; outcome remains held or requires reconciliation"
                );
            }
        }
    }
    if deleting_session.load(Ordering::SeqCst) {
        // Do not race the session DELETE's result with an expected EOF. The
        // tools future checks its response; the existing bounded EOF drain
        // still applies. No report is confirmed or replayed by this branch.
        std::future::pending::<()>().await;
    }
    bail!("delivery stream ended; no reconnect or replay")
}

/// Exact v1 framing. The cap applies to serialized JSON bytes, excluding the
/// `data: ` and `id: ` overhead. Arbitrary network chunk boundaries are allowed.
struct Decoder {
    line: Vec<u8>,
    id: Option<String>,
    data: Option<Vec<u8>>,
    limit: usize,
}
struct Event {
    id: Option<String>,
    data: Vec<u8>,
}

impl Decoder {
    fn new(limit: usize) -> Self {
        Self {
            line: vec![],
            id: None,
            data: None,
            limit,
        }
    }
    fn byte(&mut self, byte: u8) -> Result<Option<Event>> {
        if byte != b'\n' {
            ensure!(
                self.line.len() < self.limit.saturating_add(6).max(38),
                "oversized SSE line"
            );
            self.line.push(byte);
            return Ok(None);
        }
        let mut line = std::mem::take(&mut self.line);
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        if line.is_empty() {
            let data = self.data.take().context("empty delivery SSE event")?;
            return Ok(Some(Event {
                id: self.id.take(),
                data,
            }));
        }
        if let Some(id) = line.strip_prefix(b"id: ") {
            ensure!(
                self.id.is_none() && valid_id(id),
                "invalid SSE delivery identity"
            );
            self.id = Some(String::from_utf8(id.to_vec())?);
        } else if let Some(data) = line.strip_prefix(b"data: ") {
            ensure!(
                self.data.is_none() && data.len() <= self.limit,
                "invalid or oversized delivery data"
            );
            self.data = Some(data.to_vec());
        } else {
            bail!("unsupported delivery SSE field");
        }
        Ok(None)
    }
}

fn valid_id(id: &[u8]) -> bool {
    id.len() == 32
        && id
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Notification {
    jsonrpc: String,
    method: String,
    params: Value,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct News {
    delivery: String,
    report: String,
    events: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Held {
    deliveries: Vec<HeldEntry>,
    blocked: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HeldEntry {
    delivery: String,
    events: Vec<String>,
    claimed_at: String,
}

impl Event {
    fn channel(self) -> Result<(Vec<u8>, Option<String>)> {
        let notification: Notification = serde_json::from_slice(&self.data)?;
        ensure!(notification.jsonrpc == "2.0", "invalid delivery protocol");
        let (content, delivery) = match notification.method.as_str() {
            "notifications/erlkonig/news" => {
                let news: News = serde_json::from_value(notification.params)?;
                ensure!(
                    valid_id(news.delivery.as_bytes())
                        && self.id.as_ref() == Some(&news.delivery)
                        && news.events.iter().all(|event| valid_id(event.as_bytes())),
                    "invalid delivery identity"
                );
                (news.report, Some(news.delivery))
            }
            "notifications/erlkonig/held" => {
                let held: Held = serde_json::from_value(notification.params)?;
                ensure!(
                    self.id.is_none() && (held.blocked || !held.deliveries.is_empty()),
                    "invalid held status"
                );
                for entry in held.deliveries {
                    ensure!(
                        valid_id(entry.delivery.as_bytes())
                            && entry.events.iter().all(|id| valid_id(id.as_bytes()))
                            && !entry.claimed_at.is_empty(),
                        "invalid held delivery"
                    );
                }
                ("Erlkönig news delivery is held for authorized reconciliation. Nothing was replayed or automatically confirmed.".into(), None)
            }
            _ => bail!("unsupported delivery notification"),
        };
        let mut meta = json!({"source":"erlkonig"});
        if let Some(id) = &delivery { meta["delivery"] = json!(id); }
        Ok((
            serde_json::to_vec(
                &json!({"jsonrpc":"2.0","method":"notifications/claude/channel","params":{"content":content,"meta":meta}}),
            )?,
            delivery,
        ))
    }
}

#[cfg(test)]
mod tests;
