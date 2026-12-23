//! Client-owned stdio framing for the already-running native application.
//!
//! This is deliberately the adapter for `faculties::mcp::http`, not a generic
//! MCP proxy. That backend has sequential dispatch, JSON POST responses, empty
//! 202 responses for notifications, and opt-in `GET` SSE streams for
//! `notifications/tools/list_changed` when `initialize` advertises
//! `capabilities.tools.listChanged: true`. All input messages, including
//! cancellation notifications, are forwarded unchanged. The backend currently
//! ignores cancellation; disconnecting never undoes an admitted call. An
//! unexpected streaming POST response fails closed instead of dropping events.
//!
//! One primary TCP connection pins one owner for RPC; when `initialize`
//! advertises `capabilities.tools.listChanged: true`, one companion `GET /` SSE
//! connection to the same pinned loopback address carries
//! `notifications/tools/list_changed` (reconnecting automatically after an
//! unexpected stream EOF while the session stays live, emitting one synthetic
//! `notifications/tools/list_changed` on reconnect to cover changes inside the
//! disconnect gap without server replay, and stopping immediately on
//! `401`/`403`/`404`/`405` refusal). There is no DNS, proxy, redirect, RPC
//! retry, app launch, token creation, pile access, or service ownership.
//! An explicit HTTP 404 for an established session renews only that protocol
//! session on the pinned connection. The rejected request receives an error;
//! it is never replayed. Future requests may use the renewed session.
//! Its connection driver is polled even while stdin/stdout or a call is idle.
//! App shutdown drains admitted work and closes this connection; Force Quit
//! closes it immediately. A replacement owner cannot inherit this transport.

mod unix_io;
pub mod client;
pub mod client_cli;
pub mod channel;

use crate::{credentials, paths::Layout};
use anyhow::{Result, anyhow, bail};
use faculties::mcp::{Limits, PROTOCOL_VERSION};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Bytes;
use hyper::client::conn::http1::{self, SendRequest};
use hyper::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HOST, HeaderValue};
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use serde_json::value::RawValue;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};

const SESSION_HEADER: &str = "mcp-session-id";
const VERSION_HEADER: &str = "mcp-protocol-version";
const EOF_DRAIN: Duration = Duration::from_millis(250);
const CLOSE_DRAIN: Duration = Duration::from_millis(25);

/// Shared by the desktop and headless executable.
pub fn stdio_command(args: &[std::ffi::OsString]) -> Result<(), String> {
    let usage = "usage: erlkonig mcp-stdio (--data-dir ABSOLUTE_PATH [--delivery-credential-file PRIVATE_ABSOLUTE_PATH] | --credential PRIVATE_ABSOLUTE_PATH) --url http://127.0.0.1:PORT/";
    if args.len() == 5 && args[0] == "mcp-stdio" && args[1] == "--credential" && args[3] == "--url"
    {
        let credential = std::path::PathBuf::from(&args[2]);
        if !credential.is_absolute() {
            return Err(usage.into());
        }
        let url = args[4].to_str().ok_or(usage)?;
        return stdio_with_credential(&credential, url).map_err(|error| error.to_string());
    }
    if !matches!(args.len(), 5 | 7)
        || args[0] != "mcp-stdio"
        || args[1] != "--data-dir"
        || args[3] != "--url"
        || (args.len() == 7 && args[5] != "--delivery-credential-file")
    {
        return Err(usage.into());
    }
    let dir = std::path::PathBuf::from(&args[2]);
    if !dir.is_absolute() {
        return Err(usage.into());
    }
    let url = args[4].to_str().ok_or(usage)?;
    if args.len() == 7 {
        let credential = std::path::PathBuf::from(&args[6]);
        if !credential.is_absolute() {
            return Err(usage.into());
        }
        return channel::stdio(&Layout::new(dir), url, &credential)
            .map_err(|error| error.to_string());
    }
    stdio(&Layout::new(dir), url).map_err(|error| error.to_string())
}

/// The command-line entrypoint. Only inherited stdio and the existing private
/// credential are opened; in particular, this never calls `Runtime::start`.
pub fn stdio(layout: &Layout, url: &str) -> Result<()> {
    stdio_with_credential(&layout.dir.join("mcp.token"), url)
}

/// Hosted stdio bridge using one explicit per-run credential file; never reads
/// a data directory or the node-wide `mcp.token`.
pub fn stdio_with_credential(credential: &std::path::Path, url: &str) -> Result<()> {
    let _ = destination(url)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        // Tokio's io::stdin uses an uncancellable blocking thread, which can
        // prevent runtime shutdown after the application disappears.
        let input = unix_io::Stdio::duplicate(libc::STDIN_FILENO)?;
        let output = unix_io::Stdio::duplicate(libc::STDOUT_FILENO)?;
        forward_with_credential(credential, url, input, output).await
    })
}

fn destination(url: &str) -> Result<SocketAddr> {
    let address = url
        .strip_prefix("http://")
        .and_then(|s| s.strip_suffix('/'))
        .and_then(|s| s.parse::<SocketAddr>().ok())
        .filter(|a| a.ip().is_loopback() && a.port() != 0)
        .filter(|a| format!("http://{a}/") == url)
        .ok_or_else(|| {
            anyhow!("transport requires an exact HTTP loopback IP URL with a port and root path")
        })?;
    Ok(address)
}

/// Forward one client lifetime; generic I/O permits isolated fixture tests.
/// An orderly stdin EOF gets a bounded opportunity to flush pending replies
/// and DELETE its session. Neither EOF nor any network fault retries work.
pub async fn forward(
    layout: &Layout,
    url: &str,
    input: impl AsyncRead + Unpin,
    output: impl AsyncWrite + Unpin,
) -> Result<()> {
    forward_with_credential(&layout.dir.join("mcp.token"), url, input, output).await
}

pub async fn forward_with_credential(
    credential: &std::path::Path,
    url: &str,
    input: impl AsyncRead + Unpin,
    output: impl AsyncWrite + Unpin,
) -> Result<()> {
    let address = destination(url)?;
    let token = credentials::load(credential).map_err(anyhow::Error::msg)?;
    let mut authorization = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| anyhow!("invalid local credential"))?;
    authorization.set_sensitive(true);
    drop(token);
    let socket = tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(address))
        .await
        .map_err(|_| anyhow!("Erlkonig is unavailable; open the app first"))?
        .map_err(|_| anyhow!("Erlkonig is unavailable; open the app first"))?;
    let (sender, connection) = http1::Builder::new()
        .max_headers(32)
        .max_buf_size(32 * 1024)
        .handshake(TokioIo::new(socket))
        .await
        .map_err(|_| anyhow!("cannot establish the application connection"))?;
    let (frames, incoming) = mpsc::channel(16);
    let (out_tx, out_rx) = mpsc::channel::<Vec<u8>>(16);
    let notify_out_tx = out_tx.clone();
    let (notify_tx, notify_rx) = watch::channel::<Option<Session>>(None);
    let reader = read_input(input, frames);
    let notify_auth = authorization.clone();
    let relay = async move {
        let exchange_fut = exchange(sender, incoming, out_tx, notify_tx, address, authorization);
        let notify_fut = receive_notifications(notify_rx, notify_out_tx, address, notify_auth);
        let write_fut = write_output(output, out_rx);
        tokio::pin!(exchange_fut, notify_fut, write_fut);
        let mut notify_done = false;
        let exchange_res = loop {
            if notify_done {
                tokio::select! {
                    biased;
                    res = &mut write_fut => return res.and(Err(anyhow!("MCP stdout writer stopped"))),
                    res = &mut exchange_fut => break res,
                }
            } else {
                tokio::select! {
                    biased;
                    res = &mut write_fut => return res.and(Err(anyhow!("MCP stdout writer stopped"))),
                    res = &mut exchange_fut => break res,
                    _ = &mut notify_fut => {
                        notify_done = true;
                    }
                }
            }
        };
        if !notify_done {
            let _ = notify_fut.await;
        }
        let write_res = write_fut.await;
        exchange_res?;
        write_res
    };
    tokio::pin!(reader, relay, connection);

    tokio::select! {
        biased;
        result = &mut relay => result,
        result = &mut reader => {
            result?;
            // Reader EOF closes the queue. Do not leave a transport hanging
            // behind an admitted native call after its client has gone away.
            tokio::select! {
                biased;
                result = &mut relay => result,
                _ = &mut connection => {
                    let _ = tokio::time::timeout(CLOSE_DRAIN, &mut relay).await;
                    Ok(())
                }
                _ = tokio::time::sleep(EOF_DRAIN) => Ok(()),
            }
        }
        _ = &mut connection => {
            // The driver may just have delivered a final complete response.
            // Give that response a bounded chance to reach stdout, but never
            // wait for another client message after the pinned owner closes.
            let _ = tokio::time::timeout(CLOSE_DRAIN, &mut relay).await;
            bail!("Erlkonig's connection closed; an admitted operation may have completed; nothing was retried")
        }
    }
}

async fn read_input(input: impl AsyncRead + Unpin, frames: mpsc::Sender<Vec<u8>>) -> Result<()> {
    let mut input = BufReader::new(input);
    let limit = Limits::default().request_bytes;
    loop {
        let mut frame = Vec::new();
        loop {
            let bytes = input.fill_buf().await?;
            if bytes.is_empty() {
                if !frame.is_empty() {
                    let _ = frames.send(frame).await;
                }
                return Ok(());
            }
            let newline = bytes.iter().position(|b| *b == b'\n');
            let count = newline.unwrap_or(bytes.len());
            if frame.len() + count > limit {
                bail!("stdio request exceeds the native MCP input limit");
            }
            frame.extend_from_slice(&bytes[..count]);
            input.consume(count + usize::from(newline.is_some()));
            if newline.is_some() {
                if frame.last() == Some(&b'\r') {
                    frame.pop();
                }
                break;
            }
        }
        if frames.send(frame).await.is_err() {
            return Ok(());
        }
    }
}

#[derive(Clone)]
struct Session {
    id: HeaderValue,
    version: HeaderValue,
    initialize: Vec<u8>,
    initialized: bool,
    pending_initialized: bool,
    tools_list_changed: bool,
}

struct PendingRenewal {
    initialize: Vec<u8>,
    needs_initialized: bool,
}

impl Session {
    fn from_initialize(
        parts: &hyper::http::response::Parts,
        body: &[u8],
        initialize: Vec<u8>,
    ) -> Result<Self> {
        #[derive(Deserialize)]
        struct Initialized {
            result: Protocol,
        }
        #[derive(Deserialize)]
        struct Protocol {
            #[serde(rename = "protocolVersion")]
            version: String,
            #[serde(default)]
            capabilities: Capabilities,
        }
        #[derive(Default, Deserialize)]
        struct Capabilities {
            #[serde(default)]
            tools: ToolsCapability,
        }
        #[derive(Default, Deserialize)]
        struct ToolsCapability {
            #[serde(rename = "listChanged", default)]
            list_changed: bool,
        }
        let initialization: Initialized = serde_json::from_slice(body)
            .map_err(|_| anyhow!("invalid local MCP initialization response"))?;
        let id = parts
            .headers
            .get(SESSION_HEADER)
            .ok_or_else(|| anyhow!("local MCP initialization omitted its session"))?;
        if parts.status != StatusCode::OK
            || initialization.result.version != PROTOCOL_VERSION
            || id.is_empty()
            || id.as_bytes().len() > 128
            || !id.as_bytes().iter().all(|b| (0x21..=0x7e).contains(b))
        {
            bail!("unsupported native MCP session or protocol version");
        }
        Ok(Self {
            id: id.clone(),
            version: HeaderValue::from_static(PROTOCOL_VERSION),
            initialize,
            initialized: false,
            pending_initialized: false,
            tools_list_changed: initialization.result.capabilities.tools.list_changed,
        })
    }
}

#[derive(Deserialize)]
struct Message<'a> {
    jsonrpc: String,
    method: Option<String>,
    #[serde(borrow, default, deserialize_with = "present")]
    id: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "present")]
    params: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "present")]
    result: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "present")]
    error: Option<&'a RawValue>,
}

// JSON null is present, not an omitted ID/params/result/error. In particular,
// an invalid initialized notification with params:null must not make us ready.
fn present<'de, D: serde::Deserializer<'de>>(
    value: D,
) -> std::result::Result<Option<&'de RawValue>, D::Error> {
    <&RawValue>::deserialize(value).map(Some)
}

impl Message<'_> {
    fn initialized(&self) -> bool {
        self.jsonrpc == "2.0"
            && self.method.as_deref() == Some("notifications/initialized")
            && self.id.is_none()
            && self.result.is_none()
            && self.error.is_none()
            && self
                .params
                .is_none_or(|params| params.get().starts_with('{'))
    }
}

const EXPIRED_ERROR_MESSAGE: &str =
    "MCP session expired; this request was not executed. The session has been renewed for future requests.";
const EXPIRED_RENEWAL_DEFERRED_MESSAGE: &str =
    "MCP session expired; this request was not executed. Session renewal is temporarily unavailable and will be attempted on the next request.";
const UNAVAILABLE_ERROR_MESSAGE: &str =
    "Local MCP is temporarily unavailable; operation outcome may be unknown and nothing was retried.";

fn is_initialized_notification(frame: &[u8]) -> bool {
    serde_json::from_slice::<Message<'_>>(frame).is_ok_and(|message| message.initialized())
}

fn rejected_response(frame: &[u8], error_message: &str) -> Result<Option<Vec<u8>>> {
    let message: Message<'_> = serde_json::from_slice(frame)
        .map_err(|_| anyhow!("rejected MCP session received an invalid MCP envelope"))?;
    // No responses to notifications or to unsolicited responses. The native
    // backend cannot dispatch an operation for either of those message kinds.
    if message.method.is_none() || message.id.is_none() {
        return Ok(None);
    }
    let id = message.id.unwrap().get();
    if message.jsonrpc != "2.0"
        || message.result.is_some()
        || message.error.is_some()
        || !(id.starts_with('"') || id.starts_with('-') || id.as_bytes()[0].is_ascii_digit())
    {
        bail!("rejected MCP session received an invalid MCP request");
    }
    // RawValue preserves request IDs, including large integers, exactly.
    response_line(
        format!(
            r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32000,"message":{:?}}}}}"#,
            error_message
        )
        .as_bytes(),
    )
    .map(Some)
}

fn expired_response(frame: &[u8]) -> Result<Option<Vec<u8>>> {
    rejected_response(frame, EXPIRED_ERROR_MESSAGE)
}

fn expired_response_for(frame: &[u8], renewed: bool) -> Result<Option<Vec<u8>>> {
    if renewed {
        expired_response(frame)
    } else {
        rejected_response(frame, EXPIRED_RENEWAL_DEFERRED_MESSAGE)
    }
}

fn unavailable_response(frame: &[u8]) -> Result<Option<Vec<u8>>> {
    rejected_response(frame, UNAVAILABLE_ERROR_MESSAGE)
}

fn request(
    method: Method,
    body: Vec<u8>,
    address: SocketAddr,
    authorization: &HeaderValue,
    session: Option<&Session>,
) -> Result<Request<Full<Bytes>>> {
    let mut request = Request::builder()
        .method(method)
        .uri("/")
        .header(HOST, address.to_string())
        .header(AUTHORIZATION, authorization)
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "application/json, text/event-stream");
    if let Some(session) = session {
        request = request
            .header(SESSION_HEADER, &session.id)
            .header(VERSION_HEADER, &session.version);
    }
    request
        .body(Full::new(Bytes::from(body)))
        .map_err(|_| anyhow!("cannot construct the local MCP request"))
}

async fn write_output(
    mut output: impl AsyncWrite + Unpin,
    mut outgoing: mpsc::Receiver<Vec<u8>>,
) -> Result<()> {
    while let Some(line) = outgoing.recv().await {
        output.write_all(&line).await?;
        output.write_all(b"\n").await?;
        output.flush().await?;
    }
    Ok(())
}

async fn exchange(
    sender: SendRequest<Full<Bytes>>,
    incoming: mpsc::Receiver<Vec<u8>>,
    output: mpsc::Sender<Vec<u8>>,
    notify: watch::Sender<Option<Session>>,
    address: SocketAddr,
    authorization: HeaderValue,
) -> Result<()> {
    // Move `output` and `notify` into the inner future so they are dropped the
    // moment `exchange_inner` finishes, unblocking `receive_notifications` and
    // letting `write_output` drain cleanly.
    exchange_inner(sender, incoming, output, notify, address, authorization).await
}

enum RenewalOutcome {
    Active(Session),
    DeferredRenewal(PendingRenewal),
}

async fn attempt_renewal(
    sender: &mut SendRequest<Full<Bytes>>,
    address: SocketAddr,
    authorization: &HeaderValue,
    renewal: PendingRenewal,
    notify: &watch::Sender<Option<Session>>,
) -> Result<RenewalOutcome> {
    let (parts, body) = post(
        sender,
        renewal.initialize.clone(),
        address,
        authorization,
        None,
    )
    .await?;
    if parts.status == StatusCode::SERVICE_UNAVAILABLE {
        let _ = notify.send(None);
        return Ok(RenewalOutcome::DeferredRenewal(renewal));
    }
    let mut renewed = Session::from_initialize(&parts, &body, renewal.initialize)?;
    if renewal.needs_initialized {
        let (parts, _) = post(
            sender,
            br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_vec(),
            address,
            authorization,
            Some(&renewed),
        )
        .await?;
        match parts.status {
            StatusCode::ACCEPTED => {
                renewed.initialized = true;
            }
            StatusCode::SERVICE_UNAVAILABLE => {
                renewed.pending_initialized = true;
                let _ = notify.send(None);
                return Ok(RenewalOutcome::Active(renewed));
            }
            StatusCode::NOT_FOUND => {
                let _ = notify.send(None);
                return Ok(RenewalOutcome::DeferredRenewal(PendingRenewal {
                    initialize: renewed.initialize,
                    needs_initialized: true,
                }));
            }
            _ => bail!("local MCP session renewal was not acknowledged"),
        }
    }
    if renewed.initialized && renewed.tools_list_changed {
        let _ = notify.send(Some(renewed.clone()));
    } else {
        let _ = notify.send(None);
    }
    Ok(RenewalOutcome::Active(renewed))
}

async fn exchange_inner(
    mut sender: SendRequest<Full<Bytes>>,
    mut incoming: mpsc::Receiver<Vec<u8>>,
    output: mpsc::Sender<Vec<u8>>,
    notify: watch::Sender<Option<Session>>,
    address: SocketAddr,
    authorization: HeaderValue,
) -> Result<()> {
    let mut session: Option<Session> = None;
    let mut pending_renewal: Option<PendingRenewal> = None;
    while let Some(frame) = incoming.recv().await {
        let frame_is_initialized = is_initialized_notification(&frame);

        if let Some(mut renewal) = pending_renewal.take() {
            if frame_is_initialized {
                renewal.needs_initialized = true;
            }
            match attempt_renewal(&mut sender, address, &authorization, renewal, &notify).await? {
                RenewalOutcome::DeferredRenewal(still_pending) => {
                    pending_renewal = Some(still_pending);
                    if let Some(line) = unavailable_response(&frame)? {
                        output
                            .send(line)
                            .await
                            .map_err(|_| anyhow!("MCP stdout writer stopped"))?;
                    }
                    continue;
                }
                RenewalOutcome::Active(renewed) => {
                    let still_uninitialized = renewed.pending_initialized;
                    session = Some(renewed);
                    if frame_is_initialized {
                        continue;
                    }
                    if still_uninitialized {
                        if let Some(line) = unavailable_response(&frame)? {
                            output
                                .send(line)
                                .await
                                .map_err(|_| anyhow!("MCP stdout writer stopped"))?;
                        }
                        continue;
                    }
                }
            }
        }

        if let Some(active) = session.as_mut()
            && active.pending_initialized
            && !frame_is_initialized
        {
            let (parts, _) = post(
                &mut sender,
                br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_vec(),
                address,
                &authorization,
                Some(active),
            )
            .await?;
            match parts.status {
                StatusCode::ACCEPTED => {
                    active.initialized = true;
                    active.pending_initialized = false;
                    if active.tools_list_changed {
                        let _ = notify.send(Some(active.clone()));
                    }
                }
                StatusCode::SERVICE_UNAVAILABLE => {
                    if let Some(line) = unavailable_response(&frame)? {
                        output
                            .send(line)
                            .await
                            .map_err(|_| anyhow!("MCP stdout writer stopped"))?;
                    }
                    continue;
                }
                StatusCode::NOT_FOUND => {
                    let old = session.take().expect("active session present");
                    let renewed = match attempt_renewal(
                        &mut sender,
                        address,
                        &authorization,
                        PendingRenewal {
                            initialize: old.initialize,
                            needs_initialized: true,
                        },
                        &notify,
                    )
                    .await?
                    {
                        RenewalOutcome::Active(renewed) => {
                            let ready = !renewed.pending_initialized;
                            session = Some(renewed);
                            ready
                        }
                        RenewalOutcome::DeferredRenewal(deferred) => {
                            pending_renewal = Some(deferred);
                            false
                        }
                    };
                    if let Some(line) = expired_response_for(&frame, renewed)? {
                        output
                            .send(line)
                            .await
                            .map_err(|_| anyhow!("MCP stdout writer stopped"))?;
                    }
                    continue;
                }
                _ => bail!("local MCP session initialization was not acknowledged"),
            }
        }

        let (parts, body) = post(
            &mut sender,
            frame.clone(),
            address,
            &authorization,
            session.as_ref(),
        )
        .await?;
        if parts.status == StatusCode::SERVICE_UNAVAILABLE {
            // Keep handshake state truthful: a 503 on notifications/initialized
            // never marks the session ready or opens tools/list_changed, and a
            // 503 on any user frame never replays it.
            if frame_is_initialized
                && let Some(active) = session.as_mut()
                && !active.initialized
            {
                active.pending_initialized = true;
            }
            if let Some(line) = unavailable_response(&frame)? {
                output
                    .send(line)
                    .await
                    .map_err(|_| anyhow!("MCP stdout writer stopped"))?;
            }
            continue;
        }
        if parts.status == StatusCode::NOT_FOUND {
            // This exact backend rejects a missing/expired session before RPC
            // dispatch. Consume that bounded response, renew on the SAME socket,
            // and reject the request to our client. Never resubmit the frame.
            let old = session
                .take()
                .expect("post accepts 404 only with a session");
            let needs_initialized =
                old.initialized || old.pending_initialized || frame_is_initialized;
            let renewed = match attempt_renewal(
                &mut sender,
                address,
                &authorization,
                PendingRenewal {
                    initialize: old.initialize,
                    needs_initialized,
                },
                &notify,
            )
            .await?
            {
                RenewalOutcome::Active(renewed) => {
                    let ready = !renewed.pending_initialized;
                    session = Some(renewed);
                    ready
                }
                RenewalOutcome::DeferredRenewal(deferred) => {
                    pending_renewal = Some(deferred);
                    false
                }
            };
            if let Some(line) = expired_response_for(&frame, renewed)? {
                output
                    .send(line)
                    .await
                    .map_err(|_| anyhow!("MCP stdout writer stopped"))?;
            }
            continue;
        }
        if parts.status == StatusCode::ACCEPTED {
            if let Some(session) = session.as_mut() {
                let became_initialized = !session.initialized && frame_is_initialized;
                if became_initialized {
                    session.initialized = true;
                    session.pending_initialized = false;
                    if session.tools_list_changed {
                        let _ = notify.send(Some(session.clone()));
                    }
                }
            }
            continue;
        }
        if let Some(id) = parts.headers.get(SESSION_HEADER) {
            if session.as_ref().is_some_and(|s| s.id != *id) {
                bail!("application changed MCP session; refusing replacement owner");
            }
            if session.is_none() {
                session = Some(Session::from_initialize(&parts, &body, frame)?);
            }
        }
        let line = response_line(&body)?;
        output
            .send(line)
            .await
            .map_err(|_| anyhow!("MCP stdout writer stopped"))?;
    }
    let _ = notify.send(None);
    if session.is_some() {
        // The outer EOF deadline also bounds this best-effort DELETE. Session
        // cleanup is not cancellation, and must never reconnect after a fault.
        if sender.ready().await.is_ok() {
            if let Ok(response) = sender
                .send_request(request(
                    Method::DELETE,
                    Vec::new(),
                    address,
                    &authorization,
                    session.as_ref(),
                )?)
                .await
            {
                let _ = Limited::new(response.into_body(), Limits::default().response_bytes)
                    .collect()
                    .await;
            }
        }
    }
    Ok(())
}

/// Companion `GET /` SSE listener for `notifications/tools/list_changed`.
/// Opens zero TCP connections unless `initialize` advertised
/// `capabilities.tools.listChanged == true`.
async fn receive_notifications(
    mut ready: watch::Receiver<Option<Session>>,
    output: mpsc::Sender<Vec<u8>>,
    address: SocketAddr,
    authorization: HeaderValue,
) {
    const INITIAL_BACKOFF: Duration = Duration::from_millis(200);
    const MAX_BACKOFF: Duration = Duration::from_secs(2);
    const SYNTHETIC_LIST_CHANGED: &[u8] =
        b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}";
    let mut retry_delay = INITIAL_BACKOFF;
    // True after an established SSE stream drops unexpectedly on the current
    // live session. Re-opening `GET /` on the same session then emits one
    // synthetic `notifications/tools/list_changed` so any catalog change that
    // occurred entirely inside the disconnect gap is still observed without
    // server-side replay. Never emitted on initial connect or session renewal.
    let mut needs_reconnect_invalidation = false;
    loop {
        let session = { ready.borrow_and_update().clone() };
        let Some(session) = session else {
            retry_delay = INITIAL_BACKOFF;
            needs_reconnect_invalidation = false;
            if ready.changed().await.is_err() {
                return;
            }
            continue;
        };
        let connected = tokio::select! {
            biased;
            changed = ready.changed() => {
                if changed.is_err() {
                    return;
                }
                retry_delay = INITIAL_BACKOFF;
                needs_reconnect_invalidation = false;
                continue;
            }
            res = open_notification_stream(address, &authorization, &session) => res,
        };
        let (_sender, mut body, conn_task) = match connected {
            OpenNotification::Connected(sender, body, conn_task) => (sender, body, conn_task),
            OpenNotification::Retryable => {
                let delay = retry_delay;
                retry_delay = retry_delay.saturating_mul(2).min(MAX_BACKOFF);
                tokio::select! {
                    biased;
                    changed = ready.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        retry_delay = INITIAL_BACKOFF;
                        needs_reconnect_invalidation = false;
                    }
                    _ = tokio::time::sleep(delay) => {}
                }
                continue;
            }
            OpenNotification::Refused => {
                retry_delay = INITIAL_BACKOFF;
                needs_reconnect_invalidation = false;
                if ready.changed().await.is_err() {
                    return;
                }
                continue;
            }
        };
        if needs_reconnect_invalidation {
            needs_reconnect_invalidation = false;
            if output.send(SYNTHETIC_LIST_CHANGED.to_vec()).await.is_err() {
                conn_task.abort();
                return;
            }
        }
        let mut sse = SseNotificationDecoder::new(Limits::default().response_bytes);
        let mut session_changed = false;
        let mut received_frame = false;
        'stream: loop {
            let next = tokio::select! {
                biased;
                changed = ready.changed() => {
                    session_changed = changed.is_ok();
                    if !session_changed {
                        conn_task.abort();
                        return;
                    }
                    retry_delay = INITIAL_BACKOFF;
                    needs_reconnect_invalidation = false;
                    break 'stream;
                }
                frame = body.frame() => frame,
            };
            let Some(Ok(frame)) = next else {
                break 'stream;
            };
            let Ok(bytes) = frame.into_data() else {
                continue;
            };
            for &byte in bytes.as_ref() {
                match sse.byte(byte) {
                    Ok(Some(payload)) => {
                        received_frame = true;
                        retry_delay = INITIAL_BACKOFF;
                        if let Ok(line) = validate_tools_list_changed(&payload) {
                            if output.send(line).await.is_err() {
                                conn_task.abort();
                                return;
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(_) => {
                        conn_task.abort();
                        retry_delay = INITIAL_BACKOFF;
                        needs_reconnect_invalidation = false;
                        if ready.changed().await.is_err() {
                            return;
                        }
                        session_changed = true;
                        break 'stream;
                    }
                }
            }
        }
        conn_task.abort();
        if !session_changed {
            // An established SSE stream dropped unexpectedly while the session
            // is still live: wait briefly (capped backoff, raced against
            // session renewal / EOF) and re-open `GET /` on the same session.
            // Permanent refusals (`401`/`403`/`404`/`405`) return
            // `OpenNotification::Refused` and park cleanly without looping.
            needs_reconnect_invalidation = true;
            let delay = if received_frame {
                INITIAL_BACKOFF
            } else {
                let d = retry_delay;
                retry_delay = retry_delay.saturating_mul(2).min(MAX_BACKOFF);
                d
            };
            tokio::select! {
                biased;
                changed = ready.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    retry_delay = INITIAL_BACKOFF;
                    needs_reconnect_invalidation = false;
                }
                _ = tokio::time::sleep(delay) => {}
            }
        }
    }
}

enum OpenNotification {
    Connected(
        SendRequest<Full<Bytes>>,
        hyper::body::Incoming,
        tokio::task::JoinHandle<()>,
    ),
    Retryable,
    Refused,
}

async fn open_notification_stream(
    address: SocketAddr,
    authorization: &HeaderValue,
    session: &Session,
) -> OpenNotification {
    let socket = match tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(address))
        .await
    {
        Ok(Ok(socket)) => socket,
        Err(_) => return OpenNotification::Retryable,
        Ok(Err(_)) => return OpenNotification::Refused,
    };
    let Ok((mut sender, connection)) = http1::Builder::new()
        .max_headers(32)
        .max_buf_size(32 * 1024)
        .handshake(TokioIo::new(socket))
        .await
    else {
        return OpenNotification::Retryable;
    };
    let conn_task = tokio::spawn(async move {
        let _ = connection.await;
    });
    let Ok(mut req) = Request::builder()
        .method(Method::GET)
        .uri("/")
        .header(HOST, address.to_string())
        .header(AUTHORIZATION, authorization)
        .header(ACCEPT, "text/event-stream")
        .header(SESSION_HEADER, &session.id)
        .header(VERSION_HEADER, &session.version)
        .body(Full::new(Bytes::new()))
    else {
        conn_task.abort();
        return OpenNotification::Refused;
    };
    req.headers_mut().remove(CONTENT_TYPE);
    let response = match sender.send_request(req).await {
        Ok(response) => response,
        Err(_) => {
            conn_task.abort();
            return OpenNotification::Retryable;
        }
    };
    let (parts, body) = response.into_parts();
    let is_sse = parts.status == StatusCode::OK
        && parts
            .headers
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .map(str::trim)
            == Some("text/event-stream");
    if !is_sse {
        conn_task.abort();
        return if parts.status == StatusCode::SERVICE_UNAVAILABLE {
            OpenNotification::Retryable
        } else {
            OpenNotification::Refused
        };
    }
    OpenNotification::Connected(sender, body, conn_task)
}

struct SseNotificationDecoder {
    line: Vec<u8>,
    data: Vec<u8>,
    has_data: bool,
    limit: usize,
}

impl SseNotificationDecoder {
    fn new(limit: usize) -> Self {
        Self {
            line: Vec::new(),
            data: Vec::new(),
            has_data: false,
            limit,
        }
    }

    fn byte(&mut self, byte: u8) -> Result<Option<Vec<u8>>> {
        if byte != b'\n' {
            if self.line.len() >= self.limit.saturating_add(16) {
                bail!("oversized SSE notification line");
            }
            self.line.push(byte);
            return Ok(None);
        }
        let mut line = std::mem::take(&mut self.line);
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        if line.is_empty() {
            if !self.has_data {
                return Ok(None);
            }
            self.has_data = false;
            return Ok(Some(std::mem::take(&mut self.data)));
        }
        if line.starts_with(b":") {
            return Ok(None);
        }
        if let Some(rest) = line
            .strip_prefix(b"data: ")
            .or_else(|| line.strip_prefix(b"data:"))
        {
            if self.has_data {
                if self.data.len() + 1 + rest.len() > self.limit {
                    bail!("oversized SSE notification payload");
                }
                self.data.push(b'\n');
            } else if rest.len() > self.limit {
                bail!("oversized SSE notification payload");
            }
            self.data.extend_from_slice(rest);
            self.has_data = true;
        }
        Ok(None)
    }
}

fn validate_tools_list_changed(payload: &[u8]) -> Result<Vec<u8>> {
    let msg: Message<'_> = serde_json::from_slice(payload)?;
    if msg.jsonrpc != "2.0"
        || msg.id.is_some()
        || msg.result.is_some()
        || msg.error.is_some()
        || msg.method.as_deref() != Some(faculties::mcp::notifications::TOOLS_LIST_CHANGED_METHOD)
    {
        bail!("unexpected SSE notification method or envelope");
    }
    response_line(payload)
}

// A 404 is meaningful only for a session already established with this pinned
// backend, and a 503 reports temporary unavailability without retiring the
// bridge. Other HTTP errors (including 401/403), all I/O failures, and
// malformed responses remain terminal. No credential, header, or error body is
// written to stdout/stderr.
async fn post(
    sender: &mut SendRequest<Full<Bytes>>,
    frame: Vec<u8>,
    address: SocketAddr,
    authorization: &HeaderValue,
    session: Option<&Session>,
) -> Result<(hyper::http::response::Parts, Bytes)> {
    sender
        .ready()
        .await
        .map_err(|_| anyhow!("application connection closed; request was not retried"))?;
    let response = sender.send_request(request(Method::POST, frame, address, authorization, session)?)
        .await
        .map_err(|_| anyhow!("application connection failed; operation outcome may be unknown; nothing was retried"))?;
    let (parts, body) = response.into_parts();
    if !matches!(
        parts.status,
        StatusCode::OK | StatusCode::ACCEPTED | StatusCode::SERVICE_UNAVAILABLE
    ) && !(parts.status == StatusCode::NOT_FOUND && session.is_some())
    {
        bail!(
            "local MCP returned HTTP {}; transport stopped without retry",
            parts.status.as_u16()
        );
    }
    if parts.status == StatusCode::OK
        && parts
            .headers
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .map(str::trim)
            != Some("application/json")
    {
        bail!("unsupported local MCP response type; this backend must return JSON, not SSE");
    }
    let body = Limited::new(body, Limits::default().response_bytes)
        .collect()
        .await
        .map_err(|_| {
            anyhow!(
                "local MCP response was interrupted or exceeded its byte limit; nothing was retried"
            )
        })?
        .to_bytes();
    if parts.status == StatusCode::ACCEPTED && !body.is_empty() {
        bail!("notification acknowledgement unexpectedly contained a body");
    }
    if parts.headers.get_all(SESSION_HEADER).iter().count() > 1 {
        bail!("ambiguous local MCP session");
    }
    Ok((parts, body))
}

fn response_line(body: &[u8]) -> Result<Vec<u8>> {
    // Validate without decoding/re-encoding IDs or numbers (which could lose
    // precision). Remove only JSON whitespace outside string literals.
    let raw: &RawValue = serde_json::from_slice(body)
        .map_err(|_| anyhow!("local MCP response is not valid JSON"))?;
    if !raw.get().starts_with('{') {
        bail!("local MCP response is not a JSON-RPC object");
    }
    let mut line = Vec::with_capacity(body.len());
    let (mut quoted, mut escaped) = (false, false);
    for &byte in raw.get().as_bytes() {
        if quoted {
            line.push(byte);
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                quoted = false;
            }
        } else if byte == b'"' {
            quoted = true;
            line.push(byte);
        } else if !byte.is_ascii_whitespace() {
            line.push(byte);
        }
    }
    Ok(line)
}

#[cfg(test)]
mod tests;
