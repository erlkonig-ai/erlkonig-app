use super::*;
use std::pin::Pin;
use std::task::{Context as TaskContext, Poll};
use tokio::io::AsyncReadExt;
use triblespace::core::id::genid;

fn news(report: &str) -> (String, Vec<u8>) {
    let id = format!("{:x}", *genid());
    let event = format!("{:x}", *genid());
    let data = serde_json::to_vec(
        &json!({"jsonrpc":"2.0","method":"notifications/erlkonig/news",
        "params":{"delivery":id,"report":report,"events":[event]}}),
    )
    .unwrap();
    (id, data)
}

#[test]
fn channel_sse_counts_json_bytes_not_framing_or_utf8_characters() {
    let report = "A complete report: \"quoted\"\nλ🙂";
    let (id, data) = news(report);
    let wire = format!(
        "id: {id}\ndata: {}\n\n",
        String::from_utf8(data.clone()).unwrap()
    );
    for chunk_size in [1, 2, 3, 7, 31, 4096] {
        let mut decoder = Decoder::new(data.len());
        let mut decoded = Vec::new();
        for chunk in wire.as_bytes().chunks(chunk_size) {
            for byte in chunk {
                if let Some(event) = decoder.byte(*byte).unwrap() {
                    decoded.push(event);
                }
            }
        }
        assert_eq!(decoded.len(), 1);
        let (frame, confirm) = decoded.pop().unwrap().channel().unwrap();
        assert_eq!(confirm.as_deref(), Some(id.as_str()));
        let frame: Value = serde_json::from_slice(&frame).unwrap();
        assert_eq!(frame["params"]["content"], report);
        assert_eq!(frame["params"]["meta"], json!({"source":"erlkonig","delivery":id}));
        assert_eq!(frame["method"], "notifications/claude/channel");
    }
    let mut too_small = Decoder::new(data.len() - 1);
    assert!(
        wire.bytes()
            .try_for_each(|byte| too_small.byte(byte).map(drop))
            .is_err()
    );
}

#[test]
fn channel_partial_sse_and_wrong_delivery_id_never_offer_a_report() {
    let (id, data) = news("complete");
    let partial = format!(
        "id: {id}\ndata: {}\n",
        String::from_utf8(data.clone()).unwrap()
    );
    let mut decoder = Decoder::new(data.len());
    for byte in partial.bytes() {
        assert!(decoder.byte(byte).unwrap().is_none());
    }
    let wrong = Event {
        id: Some(format!("{:x}", *genid())),
        data,
    };
    assert!(wrong.channel().is_err());
}

#[test]
fn channel_foreign_hold_is_generic_and_never_acknowledged() {
    let held = json!({"jsonrpc":"2.0","method":"notifications/erlkonig/held",
        "params":{"deliveries":[],"blocked":true}});
    let event = Event {
        id: None,
        data: serde_json::to_vec(&held).unwrap(),
    };
    let (frame, confirm) = event.channel().unwrap();
    assert!(confirm.is_none());
    let frame: Value = serde_json::from_slice(&frame).unwrap();
    assert_eq!(frame["params"]["meta"], json!({"source":"erlkonig"}));
    assert!(
        frame["params"]["content"]
            .as_str()
            .unwrap()
            .contains("held")
    );
    let mut leaky = held;
    leaky["params"]["deliveries"] =
        json!([{"delivery":format!("{:x}", *genid()),"claimed_at":"time","foreign":true}]);
    assert!(
        Event {
            id: None,
            data: serde_json::to_vec(&leaky).unwrap()
        }
        .channel()
        .is_err()
    );
    let mut leaky = json!({"jsonrpc":"2.0","method":"notifications/erlkonig/held",
        "params":{"deliveries":[],"blocked":true,"foreign_count":1}});
    assert!(
        Event {
            id: None,
            data: serde_json::to_vec(&leaky).unwrap()
        }
        .channel()
        .is_err()
    );
    leaky["params"]
        .as_object_mut()
        .unwrap()
        .remove("foreign_count");
    assert!(
        Event {
            id: Some(format!("{:x}", *genid())),
            data: serde_json::to_vec(&leaky).unwrap()
        }
        .channel()
        .is_err()
    );
}

#[test]
fn channel_negotiation_preserves_exact_rpc_ids_and_only_advertises_when_authorized() {
    let id = "184467440737095516160001";
    let request = format!(
        r#"{{"jsonrpc":"2.0","id":{id},"method":"initialize","params":{{"protocolVersion":"2025-06-18","capabilities":{{}},"clientInfo":{{"name":"scratch","version":"1"}}}}}}"#
    );
    let patched = request_capability(request.into_bytes()).unwrap();
    let parsed: Object = serde_json::from_slice(&patched).unwrap();
    assert_eq!(parsed["id"].get(), id);
    assert!(String::from_utf8(patched).unwrap().contains(CAPABILITY));
    for enabled in [false, true] {
        let mut result = json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}}});
        if enabled {
            result["capabilities"]["experimental"][CAPABILITY] = json!({});
        }
        let body = format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{result}}}"#);
        let (patched, negotiated) = channel_capability(body.as_bytes()).unwrap();
        assert_eq!(negotiated, enabled);
        let parsed: Object = serde_json::from_slice(&patched).unwrap();
        assert_eq!(parsed["id"].get(), id);
        assert_eq!(
            String::from_utf8(patched)
                .unwrap()
                .contains("claude/channel"),
            enabled
        );
    }
}

struct RefuseFlush(Vec<u8>);
impl AsyncWrite for RefuseFlush {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _: &mut TaskContext<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.0.extend_from_slice(bytes);
        Poll::Ready(Ok(bytes.len()))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Err(std::io::Error::other("scratch flush refusal")))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn channel_failed_flush_cannot_authorize_confirmation() {
    let (tx, rx) = mpsc::channel(2);
    let (flushed, accepted) = oneshot::channel();
    tx.send(Output {
        bytes: b"{}".to_vec(),
        flushed: Some(flushed),
    })
    .await
    .unwrap();
    drop(tx);
    assert!(write_output(RefuseFlush(vec![]), rx).await.is_err());
    assert!(accepted.await.is_err());
}

#[tokio::test]
async fn channel_one_writer_preserves_complete_tool_and_news_frames() {
    let (tx, rx) = mpsc::channel(2);
    let (output, mut reader) = tokio::io::duplex(8192);
    let tool = br#"{"jsonrpc":"2.0","id":9,"result":{}}"#.to_vec();
    let (_, data) = news("whole report\nsecond line");
    let delivery: Value = serde_json::from_slice(&data).unwrap();
    let (news, _) = Event {
        id: Some(delivery["params"]["delivery"].as_str().unwrap().into()),
        data,
    }
    .channel()
    .unwrap();
    let (flushed, accepted) = oneshot::channel();
    tx.send(Output {
        bytes: tool.clone(),
        flushed: None,
    })
    .await
    .unwrap();
    tx.send(Output {
        bytes: news.clone(),
        flushed: Some(flushed),
    })
    .await
    .unwrap();
    drop(tx);
    write_output(output, rx).await.unwrap();
    accepted.await.unwrap();
    let mut bytes = vec![];
    reader.read_to_end(&mut bytes).await.unwrap();
    assert_eq!(bytes, [tool, vec![b'\n'], news, vec![b'\n']].concat());
}

async fn mock_request(
    socket: &mut BufReader<TcpStream>,
) -> (String, BTreeMap<String, String>, Vec<u8>) {
    let mut first = String::new();
    socket.read_line(&mut first).await.unwrap();
    let mut headers = BTreeMap::new();
    loop {
        let mut line = String::new();
        socket.read_line(&mut line).await.unwrap();
        if line == "\r\n" {
            break;
        }
        let (key, value) = line.split_once(':').unwrap();
        headers.insert(key.to_ascii_lowercase(), value.trim().to_owned());
    }
    let length = headers
        .get("content-length")
        .map_or(0, |v| v.parse::<usize>().unwrap());
    let mut body = vec![0; length];
    socket.read_exact(&mut body).await.unwrap();
    (first, headers, body)
}

async fn mock_reply(socket: &mut BufReader<TcpStream>, status: &str, headers: &str, body: &[u8]) {
    socket
        .get_mut()
        .write_all(
            format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{headers}\r\n",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    socket.get_mut().write_all(body).await.unwrap();
    socket.get_mut().flush().await.unwrap();
}

async fn mock_chunk(socket: &mut BufReader<TcpStream>, bytes: &[u8]) {
    socket
        .get_mut()
        .write_all(format!("{:x}\r\n", bytes.len()).as_bytes())
        .await
        .unwrap();
    socket.get_mut().write_all(bytes).await.unwrap();
    socket.get_mut().write_all(b"\r\n").await.unwrap();
    socket.get_mut().flush().await.unwrap();
}

#[tokio::test]
async fn channel_idle_news_and_tool_reply_share_stdout_without_early_confirmation() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path());
        credentials::load_or_create(&layout.dir.join("mcp.token")).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let (mut client, input) = tokio::io::duplex(8192);
        let (output, read) = tokio::io::duplex(8192);
        let mut stdout = BufReader::new(read);
        let bridge = tokio::spawn(async move { forward(&layout, &url, "scratch-scoped-secret", input, output).await });
        let (post, _) = listener.accept().await.unwrap();
        let (get, _) = listener.accept().await.unwrap();
        let (confirm, _) = listener.accept().await.unwrap();
        let (finish_tx, finish_rx) = oneshot::channel();
        let posts = tokio::spawn(async move {
            let mut socket = BufReader::new(post);
            let (_, headers, body) = mock_request(&mut socket).await;
            assert_eq!(headers[CREDENTIAL], "scratch-scoped-secret");
            assert!(headers.contains_key("authorization"));
            let init: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(init["params"]["capabilities"]["experimental"][CAPABILITY], json!({}));
            mock_reply(&mut socket, "200 OK", "Content-Type: application/json\r\nMcp-Session-Id: scratch-session\r\n",
                br#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{},"experimental":{"erlkonig/delivery":{}}}}}"#).await;
            let (_, _, body) = mock_request(&mut socket).await;
            assert_eq!(serde_json::from_slice::<Value>(&body).unwrap()["method"], "notifications/initialized");
            mock_reply(&mut socket, "202 Accepted", "", b"").await;
            let (_, _, body) = mock_request(&mut socket).await;
            assert_eq!(serde_json::from_slice::<Value>(&body).unwrap()["method"], "tools/list");
            mock_reply(&mut socket, "200 OK", "Content-Type: application/json\r\n", br#"{"jsonrpc":"2.0","id":2,"result":{"tools":[]}}"#).await;
            let (method, _, _) = mock_request(&mut socket).await;
            assert!(method.starts_with("DELETE "));
            mock_reply(&mut socket, "204 No Content", "", b"").await;
            let _ = finish_rx.await;
        });
        let (delivery, data) = news("one complete scratch report");
        let wire = format!("id: {delivery}\ndata: {}\n\n", String::from_utf8(data).unwrap());
        let (partial_tx, partial_rx) = oneshot::channel();
        let (complete_tx, complete_rx) = oneshot::channel();
        let stream = tokio::spawn(async move {
            let mut socket = BufReader::new(get);
            let (method, headers, _) = mock_request(&mut socket).await;
            assert!(method.starts_with("GET / "));
            assert_eq!(headers[CREDENTIAL], "scratch-scoped-secret");
            assert_eq!(headers[SESSION_HEADER], "scratch-session");
            socket.get_mut().write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n").await.unwrap();
            let cut = wire.len() / 2;
            mock_chunk(&mut socket, &wire.as_bytes()[..cut]).await;
            partial_tx.send(()).unwrap();
            complete_rx.await.unwrap();
            mock_chunk(&mut socket, &wire.as_bytes()[cut..]).await;
            let mut byte = [0];
            let _ = socket.read(&mut byte).await;
        });
        let (confirmed_tx, mut confirmed_rx) = oneshot::channel();
        let confirmations = tokio::spawn(async move {
            let mut socket = BufReader::new(confirm);
            let (_, headers, body) = mock_request(&mut socket).await;
            assert_eq!(headers[CREDENTIAL], "scratch-scoped-secret");
            let request: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(request["method"], "erlkonig/delivery/confirm");
            assert_eq!(request["params"]["delivery"], delivery);
            confirmed_tx.send(()).unwrap();
            mock_reply(&mut socket, "200 OK", "Content-Type: application/json\r\n", br#"{"jsonrpc":"2.0","id":"erlkonig-confirm","result":{"settled":true,"already":false}}"#).await;
            let mut byte = [0];
            let _ = socket.read(&mut byte).await;
        });
        client.write_all(br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"scratch","version":"1"}}}
"#).await.unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).await.unwrap();
        assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["result"]["capabilities"]["experimental"]["claude/channel"], json!({}));
        client.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n").await.unwrap();
        partial_rx.await.unwrap();
        assert!(confirmed_rx.try_recv().is_err());
        client.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n").await.unwrap();
        line.clear();
        stdout.read_line(&mut line).await.unwrap();
        assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["id"], 2);
        assert!(confirmed_rx.try_recv().is_err());
        complete_tx.send(()).unwrap();
        line.clear();
        stdout.read_line(&mut line).await.unwrap();
        assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["params"]["content"], "one complete scratch report");
        confirmed_rx.await.unwrap();
        drop(client);
        bridge.await.unwrap().unwrap();
        finish_tx.send(()).unwrap();
        posts.await.unwrap();
        stream.await.unwrap();
        confirmations.await.unwrap();
        line.clear();
        assert_eq!(stdout.read_line(&mut line).await.unwrap(), 0, "internal confirmation never reaches stdout");
    }).await.unwrap();
}

// Model the endpoint ending SSE immediately on DELETE, before replying on
// the independent POST connection. Keep the connections open so this is a
// clean SSE EOF, not a TCP-driver failure.
async fn stream_close_case(delete_status: Option<&'static str>) {
    tokio::time::timeout(Duration::from_secs(5), async {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path());
        credentials::load_or_create(&layout.dir.join("mcp.token")).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let (mut client, input) = tokio::io::duplex(8192);
        let (output, received) = tokio::io::duplex(8192);
        let mut bridge = tokio::spawn(async move {
            forward(&layout, &url, "scratch-scoped-secret", input, output).await
        });
        let (post, _) = listener.accept().await.unwrap();
        let (get, _) = listener.accept().await.unwrap();
        let (_confirm, _) = listener.accept().await.unwrap();
        let stop = std::sync::Arc::new(tokio::sync::Notify::new());
        let post_stop = stop.clone();
        let (reply_tx, reply_rx) = oneshot::channel();
        let (finish_tx, finish_rx) = oneshot::channel();
        let posts = tokio::spawn(async move {
            let mut socket = BufReader::new(post);
            let (_, _, body) = mock_request(&mut socket).await;
            assert_eq!(serde_json::from_slice::<Value>(&body).unwrap()["method"], "initialize");
            mock_reply(&mut socket, "200 OK", "Content-Type: application/json\r\nMcp-Session-Id: scratch-close\r\n",
                br#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{},"experimental":{"erlkonig/delivery":{}}}}}"#).await;
            let (_, _, body) = mock_request(&mut socket).await;
            assert_eq!(serde_json::from_slice::<Value>(&body).unwrap()["method"], "notifications/initialized");
            mock_reply(&mut socket, "202 Accepted", "", b"").await;
            if let Some(status) = delete_status {
                let (method, _, _) = mock_request(&mut socket).await;
                assert!(method.starts_with("DELETE "));
                post_stop.notify_one();
                reply_rx.await.unwrap();
                mock_reply(&mut socket, status, "", b"").await;
            }
            let _ = finish_rx.await;
        });
        let (opened_tx, opened_rx) = oneshot::channel();
        let (closed_tx, closed_rx) = oneshot::channel();
        let stream_stop = stop.clone();
        let stream = tokio::spawn(async move {
            let mut socket = BufReader::new(get);
            let (method, _, _) = mock_request(&mut socket).await;
            assert!(method.starts_with("GET "));
            socket.get_mut().write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n").await.unwrap();
            socket.get_mut().flush().await.unwrap();
            opened_tx.send(()).unwrap();
            stream_stop.notified().await;
            socket.get_mut().write_all(b"0\r\n\r\n").await.unwrap();
            socket.get_mut().flush().await.unwrap();
            closed_tx.send(()).unwrap();
            let mut byte = [0];
            let _ = socket.read(&mut byte).await;
        });
        client.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"clientInfo\":{\"name\":\"scratch\",\"version\":\"1\"}}}\n").await.unwrap();
        let mut stdout = BufReader::new(received);
        let mut line = String::new();
        stdout.read_line(&mut line).await.unwrap();
        assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["id"], 1);
        client.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n").await.unwrap();
        opened_rx.await.unwrap();
        if delete_status.is_some() {
            drop(client);
            closed_rx.await.unwrap();
            // EOF alone must neither fail nor declare success before the
            // pending DELETE reply (well within the existing EOF drain).
            assert!(tokio::time::timeout(Duration::from_millis(25), &mut bridge).await.is_err());
            reply_tx.send(()).unwrap();
        } else {
            // Stdin remains open: unsolicited EOF is still a failure.
            stop.notify_one();
            closed_rx.await.unwrap();
        }
        let result = bridge.await.unwrap();
        match delete_status {
            Some("204 No Content") => result.unwrap(),
            Some(_) => assert!(result.unwrap_err().to_string().contains("session DELETE refused")),
            None => assert!(result.unwrap_err().to_string().contains("delivery stream ended")),
        }
        finish_tx.send(()).unwrap();
        posts.await.unwrap();
        stream.await.unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn channel_session_delete_can_end_sse_before_its_reply() {
    stream_close_case(Some("204 No Content")).await;
}

#[tokio::test]
async fn channel_session_delete_refusal_is_not_hidden_by_sse_eof() {
    stream_close_case(Some("403 Forbidden")).await;
}

#[tokio::test]
async fn channel_unsolicited_sse_eof_with_open_stdin_stays_an_error() {
    stream_close_case(None).await;
}
