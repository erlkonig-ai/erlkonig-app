use super::*;
use faculties::mcp::http;
use std::collections::HashMap;
use std::fs;
use std::os::fd::AsRawFd;
use tokio::io::{AsyncReadExt, DuplexStream};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":"init\nquoted","method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}}}"#;
const INITIALIZED: &str = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
const CANCELLED: &str = r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2,"reason":"test"}}"#;
const INIT_RESPONSE: &str = r#"{"jsonrpc":"2.0","id":"init\nquoted","result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}}}"#;

fn scratch() -> (tempfile::TempDir, Layout) {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::new(dir.path());
    credentials::load_or_create(&layout.dir.join("mcp.token")).unwrap();
    (dir, layout)
}

fn bridge(
    layout: Layout,
    url: String,
) -> (
    DuplexStream,
    BufReader<DuplexStream>,
    tokio::task::JoinHandle<Result<()>>,
) {
    let (client, input) = tokio::io::duplex(2 * 1024 * 1024);
    let (output, result) = tokio::io::duplex(16 * 1024 * 1024);
    let task = tokio::spawn(async move { forward(&layout, &url, input, output).await });
    (client, BufReader::new(result), task)
}

async fn send(client: &mut DuplexStream, frame: &str) {
    client.write_all(frame.as_bytes()).await.unwrap();
    client.write_all(b"\n").await.unwrap();
}

async fn line(output: &mut BufReader<DuplexStream>) -> serde_json::Value {
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(2), output.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    serde_json::from_str(&line).expect("stdout contains only complete JSON-RPC lines")
}

async fn finished(task: tokio::task::JoinHandle<Result<()>>) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
}

struct Post {
    method: String,
    headers: HashMap<String, String>,
    body: String,
}

async fn post(socket: &mut BufReader<TcpStream>) -> Post {
    let mut first = String::new();
    socket.read_line(&mut first).await.unwrap();
    let method = first.split_whitespace().next().unwrap().to_owned();
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        socket.read_line(&mut line).await.unwrap();
        if line == "\r\n" {
            break;
        }
        let (name, value) = line.split_once(':').unwrap();
        headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
    }
    let length: usize = headers
        .get("content-length")
        .map_or(0, |n| n.parse().unwrap());
    let mut body = vec![0; length];
    socket.read_exact(&mut body).await.unwrap();
    Post {
        method,
        headers,
        body: String::from_utf8(body).unwrap(),
    }
}

async fn reply(socket: &mut BufReader<TcpStream>, status: &str, extra: &str, body: &str) {
    socket
        .get_mut()
        .write_all(
            format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{extra}\r\n{body}",
                body.len(),
            )
            .as_bytes(),
        )
        .await
        .unwrap();
}

async fn initialize(socket: &mut BufReader<TcpStream>) {
    assert_eq!(post(socket).await.body, INITIALIZE);
    reply(
        socket,
        "200 OK",
        "Content-Type: application/json\r\nMcp-Session-Id: fixture\r\n",
        INIT_RESPONSE,
    )
    .await;
}

#[test]
fn only_exact_loopback_destinations() {
    assert!(destination("http://127.0.0.1:1234/").is_ok());
    assert!(destination("http://[::1]:1234/").is_ok());
    for url in [
        "https://127.0.0.1:1234/",
        "http://localhost:1234/",
        "http://example.com/",
        "http://192.168.1.1:1234/",
        "http://0.0.0.0:1234/",
        "http://127.0.0.1:0/",
        "http://user:secret@127.0.0.1:1234/",
        "http://127.0.0.1:1234/redirect",
        "http://127.0.0.1:1234/?token=secret",
        "http://127.0.0.1:1234/#fragment",
        "http://127.0.0.1:1234",
        "http://[::ffff:127.0.0.1]:1234/",
    ] {
        assert!(destination(url).is_err(), "accepted {url}");
    }
}

#[test]
fn newline_framing_preserves_escaped_strings_and_exact_numbers() {
    let body = b"{\n \"jsonrpc\": \"2.0\", \"id\": 1234567890123456789012345678901234567890,\n \"result\": {\"text\":\"two\\nlines \\\"quoted\\\" \\\\ end\"}}\n";
    let compact = response_line(body).unwrap();
    assert!(!compact.contains(&b'\n'));
    assert!(
        compact
            .windows(40)
            .any(|b| b == b"1234567890123456789012345678901234567890")
    );
    assert!(compact.windows(10).any(|b| b == b"two\\nlines"));
    assert!(response_line(b"not json").is_err());
    assert!(response_line(b"[]").is_err());
}

#[tokio::test]
async fn real_native_protocol_session_and_eof_delete_without_pile() {
    let (_dir, layout) = scratch();
    let token = credentials::load(&layout.dir.join("mcp.token")).unwrap();
    let mut config = http::Config::new(
        "127.0.0.1:0".parse().unwrap(),
        http::BearerToken::new(&token).unwrap(),
    );
    config.max_sessions = 1;
    let endpoint = http::Endpoint::bind(config).unwrap();
    let url = format!("http://{}/", endpoint.local_addr().unwrap());
    let (stop, stopped) = oneshot::channel();
    let native = std::thread::spawn(move || {
        endpoint.serve_until(&[], async {
            let _ = stopped.await;
        })
    });
    let (mut client, mut output, task) = bridge(layout.clone(), url.clone());
    send(&mut client, INITIALIZE).await;
    assert_eq!(line(&mut output).await["id"], "init\nquoted");
    send(&mut client, INITIALIZED).await;
    send(&mut client, CANCELLED).await;
    send(
        &mut client,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
    )
    .await;
    let tools = line(&mut output).await;
    assert_eq!(tools["id"], 2); // Neither notification produced a stdout line.
    assert_eq!(tools["result"]["tools"], serde_json::json!([]));
    send(&mut client, r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"missing","arguments":{}}}"#).await;
    assert_eq!(line(&mut output).await["error"]["code"], -32602);
    send(&mut client, "{broken").await;
    assert_eq!(line(&mut output).await["error"]["code"], -32700);
    drop(client);
    finished(task).await.unwrap();
    // max_sessions=1: a new initialization succeeds only if EOF DELETE freed
    // the old session. No fresh session is created behind the first client.
    let (mut client, mut output, task) = bridge(layout.clone(), url);
    send(&mut client, INITIALIZE).await;
    assert!(line(&mut output).await.get("result").is_some());
    drop(client);
    finished(task).await.unwrap();
    stop.send(()).unwrap();
    native.join().unwrap().unwrap();
    assert!(!layout.default_pile().exists());
    assert!(!layout.default_key().exists());
    assert!(!layout.lock().exists());
}

#[tokio::test]
async fn messages_are_forwarded_unchanged_with_auth_session_and_version() {
    let (_dir, layout) = scratch();
    let token = credentials::load(&layout.dir.join("mcp.token")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let native = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        let init = post(&mut socket).await;
        assert!(
            init.headers["authorization"] == format!("Bearer {token}"),
            "missing private authorization"
        );
        assert_eq!(init.body, INITIALIZE);
        reply(
            &mut socket,
            "200 OK",
            "Content-Type: application/json\r\nMcp-Session-Id: fixture\r\n",
            INIT_RESPONSE,
        )
        .await;
        for body in [INITIALIZED, CANCELLED] {
            let request = post(&mut socket).await;
            assert_eq!(request.body, body);
            assert_eq!(request.headers[SESSION_HEADER], "fixture");
            assert_eq!(request.headers[VERSION_HEADER], PROTOCOL_VERSION);
            reply(&mut socket, "202 Accepted", "", "").await;
        }
        let delete = post(&mut socket).await;
        assert_eq!(delete.method, "DELETE");
        assert_eq!(delete.headers[SESSION_HEADER], "fixture");
        reply(&mut socket, "204 No Content", "", "").await;
    });
    let (mut client, mut output, task) = bridge(layout, url);
    send(&mut client, INITIALIZE).await;
    line(&mut output).await;
    send(&mut client, INITIALIZED).await;
    send(&mut client, CANCELLED).await;
    drop(client);
    finished(task).await.unwrap();
    native.await.unwrap();
}

#[tokio::test]
async fn idle_owner_loss_exits_with_stdin_open_and_never_reconnects() {
    let (_dir, layout) = scratch();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let (close, closed) = oneshot::channel();
    let native = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        initialize(&mut socket).await;
        closed.await.unwrap();
        drop(socket);
        // The endpoint remains available to a replacement owner, but the
        // transport must never make a second connection to it.
        assert!(
            tokio::time::timeout(Duration::from_millis(300), listener.accept())
                .await
                .is_err()
        );
    });
    let (mut client, mut output, task) = bridge(layout, url);
    send(&mut client, INITIALIZE).await;
    line(&mut output).await;
    close.send(()).unwrap();
    assert!(finished(task).await.is_err());
    let mut remaining = String::new();
    output.read_to_string(&mut remaining).await.unwrap();
    assert!(remaining.is_empty());
    drop(client);
    native.await.unwrap();
}

#[tokio::test]
async fn inflight_loss_does_not_retry_or_forge_a_response() {
    let (_dir, layout) = scratch();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let native = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        initialize(&mut socket).await;
        assert_eq!(
            post(&mut socket).await.body,
            r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#
        );
        // Drop before the response: effects may exist, but there is no retry.
    });
    let (mut client, mut output, task) = bridge(layout, url);
    send(&mut client, INITIALIZE).await;
    line(&mut output).await;
    send(&mut client, r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#).await;
    assert!(finished(task).await.is_err());
    let mut remaining = String::new();
    output.read_to_string(&mut remaining).await.unwrap();
    assert!(remaining.is_empty());
    drop(client);
    native.await.unwrap();
}

#[tokio::test]
async fn client_eof_does_not_leave_transport_waiting_on_admitted_work() {
    let (_dir, layout) = scratch();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let (admitted, admission) = oneshot::channel();
    let native = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        initialize(&mut socket).await;
        post(&mut socket).await;
        admitted.send(()).unwrap();
        // No reply: the admitted operation could still be running. Client EOF
        // ends its transport, not the native operation or the backend owner.
        let mut byte = [0];
        assert_eq!(socket.read(&mut byte).await.unwrap(), 0);
    });
    let (mut client, mut output, task) = bridge(layout, url);
    send(&mut client, INITIALIZE).await;
    line(&mut output).await;
    send(&mut client, r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#).await;
    admission.await.unwrap();
    drop(client);
    finished(task).await.unwrap();
    let mut remaining = String::new();
    output.read_to_string(&mut remaining).await.unwrap();
    assert!(remaining.is_empty());
    tokio::time::timeout(Duration::from_secs(2), native)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn real_native_shutdown_closes_idle_transport_with_stdin_open() {
    let (_dir, layout) = scratch();
    let token = credentials::load(&layout.dir.join("mcp.token")).unwrap();
    let config = http::Config::new(
        "127.0.0.1:0".parse().unwrap(),
        http::BearerToken::new(&token).unwrap(),
    );
    let endpoint = http::Endpoint::bind(config).unwrap();
    let url = format!("http://{}/", endpoint.local_addr().unwrap());
    let (stop, stopped) = oneshot::channel();
    let native = std::thread::spawn(move || {
        endpoint.serve_until(&[], async {
            let _ = stopped.await;
        })
    });
    let (mut client, mut output, task) = bridge(layout, url);
    send(&mut client, INITIALIZE).await;
    line(&mut output).await;
    stop.send(()).unwrap();
    assert!(finished(task).await.is_err());
    drop(client);
    native.join().unwrap().unwrap();
}

#[tokio::test]
async fn expired_native_session_rejects_call_without_replay_then_accepts_future_call() {
    use faculties::mcp::{Faculty, Tool};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    struct Counter(Arc<AtomicUsize>);
    impl Faculty for Counter {
        fn tools(&self) -> &[Tool] {
            &[Tool {
                name: "count",
                description: "Count actual executions",
                input_schema: r#"{"type":"object"}"#,
            }]
        }
        fn call(
            &self,
            _: &str,
            _: faculties::mcp::Bytes,
            out: &mut faculties::out::Out<'_>,
        ) -> Result<()> {
            self.0.fetch_add(1, Ordering::SeqCst);
            out.text("executed")?;
            Ok(())
        }
    }

    let (_dir, layout) = scratch();
    let token = credentials::load(&layout.dir.join("mcp.token")).unwrap();
    let mut config = http::Config::new(
        "127.0.0.1:0".parse().unwrap(),
        http::BearerToken::new(&token).unwrap(),
    );
    config.session_idle_timeout = Duration::from_millis(100);
    let endpoint = http::Endpoint::bind(config).unwrap();
    let url = format!("http://{}/", endpoint.local_addr().unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Counter(calls.clone());
    let (stop, stopped) = oneshot::channel();
    let native = std::thread::spawn(move || {
        endpoint.serve_until(&[&counter], async {
            let _ = stopped.await;
        })
    });
    let (mut client, mut output, task) = bridge(layout, url);
    send(&mut client, INITIALIZE).await;
    line(&mut output).await;
    send(&mut client, INITIALIZED).await;
    send(&mut client, r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#).await;
    line(&mut output).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    send(&mut client, r#"{"jsonrpc":"2.0","id":"expired","method":"tools/call","params":{"name":"count","arguments":{}}}"#).await;
    let rejected = line(&mut output).await;
    assert_eq!(rejected["id"], "expired");
    assert_eq!(rejected["error"]["code"], -32000);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "expired call must never execute or replay"
    );
    send(&mut client, r#"{"jsonrpc":"2.0","id":"future","method":"tools/call","params":{"name":"count","arguments":{}}}"#).await;
    let accepted = line(&mut output).await;
    assert_eq!(accepted["id"], "future");
    assert!(accepted.get("result").is_some(), "{accepted}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    drop(client);
    finished(task).await.unwrap();
    stop.send(()).unwrap();
    native.join().unwrap().unwrap();
}

#[tokio::test]
async fn session_renewal_uses_same_socket_and_never_replays_requests_or_notifications() {
    for (rejected, already_initialized) in [
        (
            r#"{"jsonrpc":"2.0","id":90071992547409931234567890,"method":"tools/call","params":{"name":"side_effect","arguments":{}}}"#,
            true,
        ),
        (CANCELLED, true),
        (INITIALIZED, false),
    ] {
        let (_dir, layout) = scratch();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let native = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            initialize(&mut socket).await;
            if already_initialized {
                assert_eq!(post(&mut socket).await.body, INITIALIZED);
                reply(&mut socket, "202 Accepted", "", "").await;
            }
            let expired = post(&mut socket).await;
            assert_eq!(expired.body, rejected);
            assert_eq!(expired.headers[SESSION_HEADER], "fixture");
            reply(
                &mut socket,
                "404 Not Found",
                "",
                "private error text must not escape",
            )
            .await;
            let initialization = post(&mut socket).await;
            assert_eq!(initialization.body, INITIALIZE);
            assert!(!initialization.headers.contains_key(SESSION_HEADER));
            reply(
                &mut socket,
                "200 OK",
                "Content-Type: application/json\r\nMcp-Session-Id: renewed\r\n",
                INIT_RESPONSE,
            )
            .await;
            let initialized = post(&mut socket).await;
            assert_eq!(initialized.body, INITIALIZED);
            assert_eq!(initialized.headers[SESSION_HEADER], "renewed");
            reply(&mut socket, "202 Accepted", "", "").await;
            // The only next application frame must be the newly submitted ping.
            let future = post(&mut socket).await;
            assert_eq!(future.body, r#"{"jsonrpc":"2.0","id":42,"method":"ping"}"#);
            assert_eq!(future.headers[SESSION_HEADER], "renewed");
            reply(
                &mut socket,
                "200 OK",
                "Content-Type: application/json\r\n",
                r#"{"jsonrpc":"2.0","id":42,"result":{}}"#,
            )
            .await;
            let deletion = post(&mut socket).await;
            assert_eq!(deletion.method, "DELETE");
            assert_eq!(deletion.headers[SESSION_HEADER], "renewed");
            reply(&mut socket, "204 No Content", "", "").await;
            assert!(
                tokio::time::timeout(Duration::from_millis(30), listener.accept())
                    .await
                    .is_err()
            );
        });
        let (mut client, mut output, task) = bridge(layout, url);
        send(&mut client, INITIALIZE).await;
        line(&mut output).await;
        if already_initialized {
            send(&mut client, INITIALIZED).await;
        }
        send(&mut client, rejected).await;
        if rejected != CANCELLED && rejected != INITIALIZED {
            let mut response = String::new();
            tokio::time::timeout(Duration::from_secs(2), output.read_line(&mut response))
                .await
                .unwrap()
                .unwrap();
            assert!(response.contains(r#""id":90071992547409931234567890"#));
            assert!(response.contains(r#""code":-32000"#));
            assert!(!response.contains("private error text"));
        }
        send(&mut client, r#"{"jsonrpc":"2.0","id":42,"method":"ping"}"#).await;
        assert_eq!(
            line(&mut output).await["id"],
            42,
            "no notification response or internal initialization leaks"
        );
        drop(client);
        finished(task).await.unwrap();
        native.await.unwrap();
    }
}

#[tokio::test]
async fn initial_404_and_interrupted_expiry_response_are_terminal() {
    for established in [false, true] {
        let (_dir, layout) = scratch();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let native = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            if established {
                initialize(&mut socket).await;
            }
            post(&mut socket).await;
            if established {
                // The status alone must not trigger recovery before a complete
                // bounded response has been consumed on the pinned connection.
                socket
                    .get_mut()
                    .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 100\r\n\r\nshort")
                    .await
                    .unwrap();
            } else {
                reply(&mut socket, "404 Not Found", "", "unknown endpoint").await;
            }
            drop(socket);
            assert!(
                tokio::time::timeout(Duration::from_millis(100), listener.accept())
                    .await
                    .is_err()
            );
        });
        let (mut client, mut output, task) = bridge(layout, url);
        send(&mut client, INITIALIZE).await;
        if established {
            line(&mut output).await;
            send(&mut client, r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#).await;
        }
        assert!(finished(task).await.is_err());
        let mut remainder = String::new();
        output.read_to_string(&mut remainder).await.unwrap();
        assert!(remainder.is_empty());
        native.await.unwrap();
    }
}

#[test]
fn session_recovery_preserves_invalid_initialization_and_message_boundaries() {
    for frame in [
        r#"{"jsonrpc":"2.0","method":"notifications/initialized","params":null}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized","id":null}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized","result":null}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized","error":null}"#,
    ] {
        assert!(
            !serde_json::from_str::<Message<'_>>(frame)
                .unwrap()
                .initialized()
        );
    }
    assert!(
        expired_response(br#"{"jsonrpc":"2.0","id":2,"result":{}}"#)
            .unwrap()
            .is_none()
    );
    assert!(expired_response(CANCELLED.as_bytes()).unwrap().is_none());
    assert!(expired_response(br#"{"jsonrpc":"2.0","id":true,"method":"ping"}"#).is_err());
    assert!(expired_response(br#"{"jsonrpc":"2.0","id":1,"id":2,"method":"ping"}"#).is_err());
}

#[tokio::test]
async fn failed_session_renewal_is_terminal_without_another_attempt() {
    let (_dir, layout) = scratch();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let native = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        initialize(&mut socket).await;
        post(&mut socket).await;
        reply(&mut socket, "404 Not Found", "", "expired").await;
        let renewal = post(&mut socket).await;
        assert_eq!(renewal.body, INITIALIZE);
        assert!(!renewal.headers.contains_key(SESSION_HEADER));
        reply(&mut socket, "404 Not Found", "", "renewal refused").await;
        let mut remainder = String::new();
        tokio::time::timeout(
            Duration::from_secs(2),
            socket.read_to_string(&mut remainder),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(remainder.is_empty());
        assert!(
            tokio::time::timeout(Duration::from_millis(30), listener.accept())
                .await
                .is_err()
        );
    });
    let (mut client, mut output, task) = bridge(layout, url);
    send(&mut client, INITIALIZE).await;
    line(&mut output).await;
    send(&mut client, r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#).await;
    assert!(finished(task).await.is_err());
    let mut remainder = String::new();
    output.read_to_string(&mut remainder).await.unwrap();
    assert!(remainder.is_empty());
    native.await.unwrap();
}

#[tokio::test]
async fn final_json_response_is_flushed_before_owner_close() {
    let (_dir, layout) = scratch();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let native = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        post(&mut socket).await;
        reply(
            &mut socket,
            "200 OK",
            "Content-Type: application/json\r\nConnection: close\r\n",
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32600,"message":"bad init"}}"#,
        )
        .await;
    });
    let (mut client, mut output, task) = bridge(layout, url);
    send(&mut client, INITIALIZE).await;
    assert_eq!(line(&mut output).await["error"]["code"], -32600);
    assert!(finished(task).await.is_err());
    drop(client);
    native.await.unwrap();
}

#[tokio::test]
async fn redirects_sse_and_auth_errors_never_leak_body_or_follow_urls() {
    for (status, extra, body) in [
        (
            "302 Found",
            "Location: http://192.0.2.1/secret\r\n",
            "secret",
        ),
        (
            "200 OK",
            "Content-Type: text/event-stream\r\n",
            "data: secret\n\n",
        ),
        (
            "401 Unauthorized",
            "Content-Type: application/json\r\n",
            "secret",
        ),
    ] {
        let (_dir, layout) = scratch();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let native = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            post(&mut socket).await;
            reply(&mut socket, status, extra, body).await;
        });
        let (mut client, mut output, task) = bridge(layout, url);
        send(&mut client, INITIALIZE).await;
        let error = finished(task).await.unwrap_err().to_string();
        assert!(!error.contains("secret"));
        let mut stdout = String::new();
        output.read_to_string(&mut stdout).await.unwrap();
        assert!(stdout.is_empty());
        native.await.unwrap();
    }
}

#[tokio::test]
async fn absent_owner_or_token_never_creates_backend_state() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::new(dir.path().join("absent"));
    assert!(
        forward(
            &layout,
            "http://127.0.0.1:1234/",
            tokio::io::empty(),
            tokio::io::sink()
        )
        .await
        .is_err()
    );
    assert!(!layout.dir.exists());
    let (_dir, layout) = scratch();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    drop(listener);
    assert!(
        forward(&layout, &url, tokio::io::empty(), tokio::io::sink())
            .await
            .is_err()
    );
    assert_eq!(fs::read_dir(&layout.dir).unwrap().count(), 1); // Existing token only.
}

#[tokio::test]
async fn frame_limit_is_bounded_before_http_dispatch() {
    let input = vec![b'x'; Limits::default().request_bytes + 1];
    let (tx, mut rx) = mpsc::channel(1);
    assert!(read_input(input.as_slice(), tx).await.is_err());
    assert!(rx.recv().await.is_none());
}

#[tokio::test]
async fn inherited_pipe_readiness_is_cancellable_and_restores_flags() {
    let (reader, mut writer) = std::os::unix::net::UnixStream::pair().unwrap();
    let original = unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_GETFL) };
    let mut input = unix_io::Stdio::duplicate(reader.as_raw_fd()).unwrap();
    let mut byte = [0];
    assert!(
        tokio::time::timeout(Duration::from_millis(10), input.read_exact(&mut byte))
            .await
            .is_err()
    );
    std::io::Write::write_all(&mut writer, b"x").unwrap();
    input.read_exact(&mut byte).await.unwrap();
    assert_eq!(byte, [b'x']);
    drop(input);
    assert_eq!(
        unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_GETFL) },
        original
    );
}

#[tokio::test]
async fn typed_client_uses_one_session_and_never_replays_expired_mutation() {
    tokio::time::timeout(Duration::from_secs(5), async {
    let (_dir, layout) = scratch();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        let request = post(&mut socket).await;
        let request: serde_json::Value = serde_json::from_str(&request.body).unwrap();
        assert_eq!(request["method"], "initialize");
        reply(&mut socket, "200 OK", "Content-Type: application/json\r\nMcp-Session-Id: fixture\r\n",
            r#"{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":"2025-06-18"}}"#).await;
        let request = post(&mut socket).await;
        assert_eq!(request.headers["mcp-session-id"], "fixture");
        reply(&mut socket, "202 Accepted", "", "").await;
        let request = post(&mut socket).await;
        let request: serde_json::Value = serde_json::from_str(&request.body).unwrap();
        assert_eq!(request["method"], "tools/call");
        assert_eq!(request["params"]["arguments"]["workspace"], "revision");
        reply(&mut socket, "404 Not Found", "Content-Type: application/json\r\n", "{}").await;
        let request = post(&mut socket).await;
        assert_eq!(request.method, "DELETE", "no renewal or replay after expired mutation");
        reply(&mut socket, "200 OK", "", "").await;
        assert!(tokio::time::timeout(Duration::from_millis(100), listener.accept()).await.is_err());
    });
    let mut client = client::Client::connect(&layout, &url).await.unwrap();
    let error = client.call("fixture_mutate", serde_json::json!({"workspace":"revision"})).await.unwrap_err();
    assert!(error.to_string().contains("not retried"));
    client.close().await;
    server.await.unwrap();
    }).await.expect("bounded synthetic client fixture");
}

#[tokio::test]
async fn typed_client_preserves_tool_error_and_never_reconnects_after_unknown_outcome() {
    tokio::time::timeout(Duration::from_secs(5), async {
    let (_dir, layout) = scratch();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        post(&mut socket).await;
        reply(&mut socket, "200 OK", "Content-Type: application/json\r\nMcp-Session-Id: fixture\r\n",
            r#"{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":"2025-06-18"}}"#).await;
        post(&mut socket).await;
        reply(&mut socket, "202 Accepted", "", "").await;
        post(&mut socket).await;
        reply(&mut socket, "200 OK", "Content-Type: application/json\r\n",
            r#"{"jsonrpc":"2.0","id":1,"result":{"isError":true,"content":[{"type":"text","text":"failure"}]}}"#).await;
        let request = post(&mut socket).await;
        let request: serde_json::Value = serde_json::from_str(&request.body).unwrap();
        assert_eq!(request["id"], 2);
        drop(socket); // Accepted call, lost reply: outcome unknown.
        assert!(tokio::time::timeout(Duration::from_millis(200), listener.accept()).await.is_err());
    });
    let mut client = client::Client::connect(&layout, &url).await.unwrap();
    let result = client.call("fixture", serde_json::json!({})).await.unwrap();
    assert_eq!(result["isError"], true);
    let error = client.call("fixture_mutate", serde_json::json!({})).await.unwrap_err();
    assert!(error.to_string().contains("nothing was retried"));
    client.close().await;
    server.await.unwrap();
    }).await.expect("bounded synthetic client fixture");
}

#[tokio::test]
async fn typed_client_missing_credential_does_not_create_files_or_start_owner() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::new(dir.path());
    assert!(client::Client::connect(&layout, "http://127.0.0.1:1/").await.is_err());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn sse_stream_reconnects_after_unexpected_eof_on_live_session_and_stops_on_refusal() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_dir, layout) = scratch();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let get_count = Arc::new(AtomicUsize::new(0));
        let get_count_s = Arc::clone(&get_count);
        let (gap_seen_tx, gap_seen_rx) = tokio::sync::oneshot::channel::<()>();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            // Connection 1: primary RPC connection (stays open for entire test!).
            let (rpc_sock, _) = listener.accept().await.unwrap();
            let rpc_task = tokio::spawn(async move {
                let mut socket = BufReader::new(rpc_sock);
                let req = post(&mut socket).await;
                assert_eq!(req.method, "POST");
                reply(
                    &mut socket,
                    "200 OK",
                    "Content-Type: application/json\r\nMcp-Session-Id: live-sess\r\n",
                    r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{"listChanged":true}},"serverInfo":{"name":"fixture","version":"1"}}}"#,
                )
                .await;
                let req = post(&mut socket).await;
                assert_eq!(req.headers["mcp-session-id"], "live-sess");
                reply(&mut socket, "202 Accepted", "", "").await;
                // Ping after SSE reconnect verifies same session stayed alive without renewal.
                let req = post(&mut socket).await;
                assert_eq!(req.headers["mcp-session-id"], "live-sess");
                assert!(req.body.contains(r#""method":"ping""#), "{}", req.body);
                reply(
                    &mut socket,
                    "200 OK",
                    "Content-Type: application/json\r\n",
                    r#"{"jsonrpc":"2.0","id":2,"result":{}}"#,
                )
                .await;
                // Orderly EOF DELETE.
                let req = post(&mut socket).await;
                assert_eq!(req.method, "DELETE");
                reply(&mut socket, "204 No Content", "", "").await;
            });

            // Companion GET #1: emit one notification then drop the SSE socket abruptly!
            let (sse1, _) = listener.accept().await.unwrap();
            let mut sse1 = BufReader::new(sse1);
            let g1 = post(&mut sse1).await;
            assert_eq!(g1.method, "GET");
            assert_eq!(g1.headers["mcp-session-id"], "live-sess");
            get_count_s.fetch_add(1, Ordering::SeqCst);
            let sse_frame = "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n\n";
            sse1.get_mut()
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{sse_frame}"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            sse1.get_mut().flush().await.unwrap();
            drop(sse1); // Unexpected EOF while primary RPC session is still live!

            // Companion GET #2: must automatically reconnect with the EXACT same session id.
            // Send ONLY HTTP headers first and wait for `gap_seen_rx` BEFORE writing any SSE
            // frame, proving the bridge emits one synthetic invalidation immediately upon
            // reconnect to cover changes inside the disconnect gap (zero server replay).
            let (sse2, _) = listener.accept().await.unwrap();
            let mut sse2 = BufReader::new(sse2);
            let g2 = post(&mut sse2).await;
            assert_eq!(g2.method, "GET");
            assert_eq!(g2.headers["mcp-session-id"], "live-sess");
            get_count_s.fetch_add(1, Ordering::SeqCst);
            sse2.get_mut()
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            sse2.get_mut().flush().await.unwrap();
            gap_seen_rx.await.unwrap();
            // Then emit a real post-reconnect SSE frame and drop again to test refusal stop!
            sse2.get_mut().write_all(sse_frame.as_bytes()).await.unwrap();
            sse2.get_mut().flush().await.unwrap();
            drop(sse2);

            // Companion GET #3: return 401 Unauthorized -> bridge must stop retrying immediately!
            let (sse3, _) = listener.accept().await.unwrap();
            let mut sse3 = BufReader::new(sse3);
            let g3 = post(&mut sse3).await;
            assert_eq!(g3.method, "GET");
            assert_eq!(g3.headers["mcp-session-id"], "live-sess");
            get_count_s.fetch_add(1, Ordering::SeqCst);
            reply(
                &mut sse3,
                "401 Unauthorized",
                "Content-Type: application/json\r\n",
                r#"{"error":"revoked"}"#,
            )
            .await;
            drop(sse3);

            // Confirm no GET #4 arrives during a 500ms window (> 2x backoff).
            assert!(
                tokio::time::timeout(Duration::from_millis(500), listener.accept())
                    .await
                    .is_err(),
                "401 refusal on SSE reconnect must stop retries immediately"
            );
            let _ = done_tx.send(());
            rpc_task.await.unwrap();
        });

        let (mut client_in, bridge_in) = tokio::io::duplex(16 * 1024);
        let (bridge_out, client_out) = tokio::io::duplex(16 * 1024);
        let layout_c = layout.clone();
        let url_c = url.clone();
        let bridge = tokio::spawn(async move {
            forward(&layout_c, &url_c, bridge_in, bridge_out).await
        });
        let mut lines = BufReader::new(client_out).lines();

        client_in
            .write_all(
                br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}
{"jsonrpc":"2.0","method":"notifications/initialized"}
"#,
            )
            .await
            .unwrap();
        let init_reply = lines.next_line().await.unwrap().unwrap();
        assert!(init_reply.contains(r#""listChanged":true"#), "{init_reply}");

        // Notification 1: real frame from GET #1 (no synthetic notification on initial connect).
        let n1 = lines.next_line().await.unwrap().unwrap();
        assert!(n1.contains("notifications/tools/list_changed"), "{n1}");
        // Notification 2: synthetic gap invalidation emitted immediately upon GET #2 reconnect,
        // BEFORE the server sends any SSE frame on GET #2!
        let n2 = lines.next_line().await.unwrap().unwrap();
        assert!(n2.contains("notifications/tools/list_changed"), "{n2}");
        gap_seen_tx.send(()).unwrap();
        // Notification 3: real post-reconnect SSE frame from GET #2.
        let n3 = lines.next_line().await.unwrap().unwrap();
        assert!(n3.contains("notifications/tools/list_changed"), "{n3}");

        // Wait for GET #3 (401 refusal) + quiet check.
        done_rx.await.unwrap();
        assert_eq!(get_count.load(Ordering::SeqCst), 3);

        // Primary RPC session still works cleanly, then closes on EOF.
        client_in
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\",\"params\":{}}\n")
            .await
            .unwrap();
        let ping_reply = lines.next_line().await.unwrap().unwrap();
        assert!(ping_reply.contains(r#""id":2"#), "{ping_reply}");

        drop(client_in);
        bridge.await.unwrap().unwrap();
        server.await.unwrap();
    })
    .await
    .expect("SSE reconnect test timed out");
}

#[tokio::test]
async fn stdio_bridge_handles_503_across_handshake_requests_notifications_and_renewal_while_401_stays_terminal()
{
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_dir, layout) = scratch();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let sse_connects = Arc::new(AtomicUsize::new(0));
        let sse_connects_s = Arc::clone(&sse_connects);
        let init_list_changed_resp = r#"{"jsonrpc":"2.0","id":"init\nquoted","result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{"listChanged":true}},"serverInfo":{"name":"fixture","version":"1"}}}"#;

        let (done_tx, done_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut rpc = BufReader::new(socket);

            // 1. Initial initialize -> 503 (bridge stays alive, rejects to client).
            let p1 = post(&mut rpc).await;
            assert!(p1.body.contains("\"initialize\""), "{}", p1.body);
            reply(
                &mut rpc,
                "503 Service Unavailable",
                "Content-Type: text/plain\r\n",
                "temporarily unavailable",
            )
            .await;

            // 2. Retry initialize from client -> 200 OK with sess-1 + listChanged: true.
            let p2 = post(&mut rpc).await;
            assert!(p2.body.contains("\"initialize\""), "{}", p2.body);
            reply(
                &mut rpc,
                "200 OK",
                "Content-Type: application/json\r\nMcp-Session-Id: sess-1\r\n",
                init_list_changed_resp,
            )
            .await;

            // 3. notifications/initialized -> 503 (must NOT open SSE yet, must NOT emit id:null reply).
            let p3 = post(&mut rpc).await;
            assert!(
                p3.body.contains("\"notifications/initialized\""),
                "{}",
                p3.body
            );
            assert_eq!(p3.headers["mcp-session-id"], "sess-1");
            reply(
                &mut rpc,
                "503 Service Unavailable",
                "Content-Type: text/plain\r\n",
                "temporarily unavailable",
            )
            .await;

            // 4. Next client request (large integer ID) triggers bridge to finish notifications/initialized first.
            let p4 = post(&mut rpc).await;
            assert!(
                p4.body.contains("\"notifications/initialized\""),
                "bridge must finish rejected notifications/initialized before next request: {}",
                p4.body
            );
            assert_eq!(p4.headers["mcp-session-id"], "sess-1");
            reply(&mut rpc, "202 Accepted", "", "").await;

            // Companion GET SSE opens now (and only now) on sess-1; return 503 once then keep open briefly.
            let sse_task = tokio::spawn(async move {
                let (s1, _) = listener.accept().await.unwrap();
                let mut s1 = BufReader::new(s1);
                let g1 = post(&mut s1).await;
                assert_eq!(g1.method, "GET");
                assert_eq!(g1.headers["mcp-session-id"], "sess-1");
                sse_connects_s.fetch_add(1, Ordering::SeqCst);
                reply(
                    &mut s1,
                    "503 Service Unavailable",
                    "Content-Type: text/plain\r\n",
                    "retryable",
                )
                .await;
                // Keep listener alive for optional reconnects until server task finishes.
                let _ = tokio::time::timeout(Duration::from_secs(4), async {
                    loop {
                        let Ok((s, _)) = listener.accept().await else {
                            break;
                        };
                        let mut s = BufReader::new(s);
                        let _ = post(&mut s).await;
                        sse_connects_s.fetch_add(1, Ordering::SeqCst);
                        reply(
                            &mut s,
                            "200 OK",
                            "Content-Type: text/event-stream\r\n",
                            "",
                        )
                        .await;
                        tokio::time::sleep(Duration::from_secs(4)).await;
                    }
                })
                .await;
            });

            // 5. Large-ID request executes cleanly on sess-1.
            let p5 = post(&mut rpc).await;
            assert!(p5.body.contains("9007199254740993"), "{}", p5.body);
            assert_eq!(p5.headers["mcp-session-id"], "sess-1");
            reply(
                &mut rpc,
                "200 OK",
                "Content-Type: application/json\r\n",
                r#"{"jsonrpc":"2.0","id":9007199254740993,"result":{"ok":1}}"#,
            )
            .await;

            // 6. Normal request (large ID) -> 503 (single-shot, never replayed).
            let p6 = post(&mut rpc).await;
            assert!(p6.body.contains("9007199254740995"), "{}", p6.body);
            assert_eq!(p6.headers["mcp-session-id"], "sess-1");
            reply(
                &mut rpc,
                "503 Service Unavailable",
                "Content-Type: text/plain\r\n",
                "temporarily unavailable",
            )
            .await;

            // 7. Normal notification -> 503 (no synthetic reply!).
            let p7 = post(&mut rpc).await;
            assert!(p7.body.contains("notifications/cancelled"), "{}", p7.body);
            assert_eq!(p7.headers["mcp-session-id"], "sess-1");
            reply(
                &mut rpc,
                "503 Service Unavailable",
                "Content-Type: text/plain\r\n",
                "temporarily unavailable",
            )
            .await;

            // 8. Fresh request on the exact same session succeeds immediately after 503s.
            let p8 = post(&mut rpc).await;
            assert!(p8.body.contains("\"id\":4"), "{}", p8.body);
            assert_eq!(p8.headers["mcp-session-id"], "sess-1");
            reply(
                &mut rpc,
                "200 OK",
                "Content-Type: application/json\r\n",
                r#"{"jsonrpc":"2.0","id":4,"result":{"ok":4}}"#,
            )
            .await;

            // 9. Session expires (404) on id:5, renewal initialize gets 503 -> bridge stays alive!
            let p9 = post(&mut rpc).await;
            assert!(p9.body.contains("\"id\":5"), "{}", p9.body);
            reply(&mut rpc, "404 Not Found", "", "expired").await;
            let p9_init = post(&mut rpc).await;
            assert!(p9_init.body.contains("\"initialize\""), "{}", p9_init.body);
            reply(
                &mut rpc,
                "503 Service Unavailable",
                "Content-Type: text/plain\r\n",
                "temporarily unavailable",
            )
            .await;

            // 10. Next request id:6 retries renewal initialize -> 200 (sess-2), then notifications/initialized -> 503.
            let p10_init = post(&mut rpc).await;
            assert!(p10_init.body.contains("\"initialize\""), "{}", p10_init.body);
            reply(
                &mut rpc,
                "200 OK",
                "Content-Type: application/json\r\nMcp-Session-Id: sess-2\r\n",
                init_list_changed_resp,
            )
            .await;
            let p10_ready = post(&mut rpc).await;
            assert!(
                p10_ready.body.contains("\"notifications/initialized\""),
                "{}",
                p10_ready.body
            );
            assert_eq!(p10_ready.headers["mcp-session-id"], "sess-2");
            reply(
                &mut rpc,
                "503 Service Unavailable",
                "Content-Type: text/plain\r\n",
                "temporarily unavailable",
            )
            .await;

            // 11. Next request id:7 finishes notifications/initialized -> 202 on sess-2, then executes id:7 -> 200!
            let p11_ready = post(&mut rpc).await;
            assert!(
                p11_ready.body.contains("\"notifications/initialized\""),
                "{}",
                p11_ready.body
            );
            assert_eq!(p11_ready.headers["mcp-session-id"], "sess-2");
            reply(&mut rpc, "202 Accepted", "", "").await;
            let p11_req = post(&mut rpc).await;
            assert!(p11_req.body.contains("\"id\":7"), "{}", p11_req.body);
            assert_eq!(p11_req.headers["mcp-session-id"], "sess-2");
            reply(
                &mut rpc,
                "200 OK",
                "Content-Type: application/json\r\n",
                r#"{"jsonrpc":"2.0","id":7,"result":{"ok":7}}"#,
            )
            .await;

            // 12. Terminal 401 on id:8 must stop the bridge immediately.
            let p12 = post(&mut rpc).await;
            assert!(p12.body.contains("\"id\":8"), "{}", p12.body);
            reply(&mut rpc, "401 Unauthorized", "", "revoked").await;
            let _ = done_rx.await;

            sse_task.abort();
        });

        let (mut client, mut output, task) = bridge(layout, url);

        // 1. Initial initialize -> 503 yields -32000 error with exact id.
        send(&mut client, INITIALIZE).await;
        let r1 = line(&mut output).await;
        assert_eq!(r1["id"], "init\nquoted");
        assert_eq!(r1["error"]["code"], -32000);
        assert!(
            r1["error"]["message"]
                .as_str()
                .unwrap()
                .contains("outcome may be unknown and nothing was retried")
                && !r1["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("not admitted"),
            "{r1}"
        );

        // 2. Client retries initialize -> 200, then sends notifications/initialized (gets 503, NO reply).
        send(&mut client, INITIALIZE).await;
        let r2 = line(&mut output).await;
        assert_eq!(r2["id"], "init\nquoted");
        assert!(r2["result"].is_object(), "{r2}");
        send(&mut client, INITIALIZED).await;

        // 3. Large integer ID request triggers deferred notifications/initialized -> 202 and executes.
        send(
            &mut client,
            r#"{"jsonrpc":"2.0","id":9007199254740993,"method":"ping","params":{}}"#,
        )
        .await;
        let mut raw_r3 = String::new();
        tokio::time::timeout(Duration::from_secs(2), output.read_line(&mut raw_r3))
            .await
            .unwrap()
            .unwrap();
        assert!(
            raw_r3.contains(r#""id":9007199254740993"#) && raw_r3.contains(r#""ok":1"#),
            "expected exact large-int id reply (no synthetic id:null from rejected initialized), got: {raw_r3}"
        );

        // 4. Large-ID request -> 503 preserves exact raw ID; notification -> 503 emits NO reply; id:4 succeeds.
        send(
            &mut client,
            r#"{"jsonrpc":"2.0","id":9007199254740995,"method":"ping","params":{}}"#,
        )
        .await;
        let mut raw_r4 = String::new();
        tokio::time::timeout(Duration::from_secs(2), output.read_line(&mut raw_r4))
            .await
            .unwrap()
            .unwrap();
        assert!(
            raw_r4.contains(r#""id":9007199254740995"#) && raw_r4.contains("-32000"),
            "503 error must preserve exact large raw ID: {raw_r4}"
        );
        send(&mut client, CANCELLED).await;
        send(
            &mut client,
            r#"{"jsonrpc":"2.0","id":4,"method":"ping","params":{}}"#,
        )
        .await;
        let r4_ok = line(&mut output).await;
        assert_eq!(
            r4_ok["id"], 4,
            "notification 503 must emit no synthetic reply before id:4: {r4_ok}"
        );
        assert_eq!(r4_ok["result"]["ok"], 4);

        // 5. 404 with 503 renewal initialize -> id:5 gets expired -32000; id:6 gets unavailable -32000; id:7 succeeds on sess-2.
        send(
            &mut client,
            r#"{"jsonrpc":"2.0","id":5,"method":"ping","params":{}}"#,
        )
        .await;
        let r5 = line(&mut output).await;
        assert_eq!(r5["id"], 5);
        assert_eq!(r5["error"]["code"], -32000);
        let r5_msg = r5["error"]["message"].as_str().unwrap();
        assert!(
            r5_msg.contains("expired")
                && r5_msg.contains("temporarily unavailable")
                && !r5_msg.contains("has been renewed"),
            "404 followed by 503 renewal must not claim session has been renewed: {r5}"
        );

        send(
            &mut client,
            r#"{"jsonrpc":"2.0","id":6,"method":"ping","params":{}}"#,
        )
        .await;
        let r6 = line(&mut output).await;
        assert_eq!(r6["id"], 6);
        assert_eq!(r6["error"]["code"], -32000);
        assert!(
            r6["error"]["message"]
                .as_str()
                .unwrap()
                .contains("temporarily unavailable"),
            "{r6}"
        );

        send(
            &mut client,
            r#"{"jsonrpc":"2.0","id":7,"method":"ping","params":{}}"#,
        )
        .await;
        let r7 = line(&mut output).await;
        assert_eq!(r7["id"], 7);
        assert_eq!(r7["result"]["ok"], 7);

        // 6. Terminal 401 on id:8 stops the bridge immediately.
        send(
            &mut client,
            r#"{"jsonrpc":"2.0","id":8,"method":"ping","params":{}}"#,
        )
        .await;
        let err = finished(task).await.unwrap_err();
        let _ = done_tx.send(());
        assert!(
            err.to_string().contains("HTTP 401"),
            "401 must remain immediately terminal, got: {err:#}"
        );
        assert!(
            sse_connects.load(Ordering::SeqCst) >= 1,
            "SSE should open once notifications/initialized succeeds"
        );
        server.await.unwrap();
    })
    .await
    .expect("503 bridge test timed out");
}
