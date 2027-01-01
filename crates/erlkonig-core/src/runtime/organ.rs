//! The owner's organ: a body's senses arriving over `organ-live/1`.
//!
//! The node's one endpoint serves this protocol beside pile sync
//! ([`triblespace_net::peer::ServedProtocol`]), so a body (Soma's `organ`
//! sender) reaches the owner under the same post-quantum transport and the
//! same endpoint identity as everything else. A connection is admitted only
//! from a configured sender's endpoint id. Each unidirectional stream is one
//! sense session: the hello `sense-live <label>\n`, then a framed stream
//! (`framed_stream`) of records, then END.
//!
//! Microphone sessions (Soma's capture records in unit samples) are handed to
//! room hearing as [`MicSession`]s, record by record, in the bytes Soma's HTTP
//! capture serves, with the body's speaker changes ([`soma_client::speaker`])
//! forwarded in order between them. Each stream is numbered when it is
//! accepted, across reconnects, and one microphone session is current: a newer
//! one cancels the older stream (even a stalled one), and an older one that
//! finishes its hello late is refused. Other senses are read to their end and
//! not kept: nothing in the owner consumes a camera stream from the organ yet.
//!
//! The same connection carries the owner's voice the other way
//! ([`OrganIntake::speak`]): a bidirectional stream with the hello
//! `speak-live <label>` (and ` preempt` to cut what the body is playing), a
//! framed stream of 24 kHz mono PCM in unit samples, END, and the body's
//! [`SpeakReceipt`] back on the other half once the speech drained. The body
//! plays it through its one playback slot, so its speaker log, and with it the
//! speaker changes on the microphone stream, cover the owner's voice too: room
//! hearing holds it out by capture coordinates. Dropping the speech cuts it.

use std::collections::VecDeque;
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use anyhow::{Context, Result, bail, ensure};
use faculties::hear::room::live::{MicRecord, MicSession};
use framed_stream::{EndStatus, Frame, FramedReader, FramedWriter, UNIT_SAMPLES};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh_base::EndpointId;
pub use soma_client::speaker::SpeakReceipt;
use triblespace_net::peer::ServedProtocol;

/// The ephemeral live organ protocol.
pub const LIVE_ALPN: &[u8] = b"organ-live/1";
/// The longest hello line accepted.
const MAX_HELLO: usize = 256;
/// Records buffered between the stream and room hearing before the stream
/// waits: about ten seconds of capture.
const MIC_BACKLOG: usize = 128;

/// Who may push senses into this owner, and where microphone sessions go.
#[derive(Clone)]
pub struct OrganIntake {
    senders: Arc<Vec<EndpointId>>,
    mic: mpsc::Sender<MicSession>,
    /// The order the next accepted stream gets, across reconnects.
    next_order: Arc<AtomicU64>,
    /// The current microphone session: its order and how to cancel its stream.
    current_mic: Arc<Mutex<Option<(u64, tokio::sync::watch::Sender<bool>)>>>,
    /// The bodies connected now, the newest connection of each sender.
    bodies: Arc<Mutex<Vec<(EndpointId, Connection)>>>,
}

impl OrganIntake {
    pub fn new(senders: Vec<EndpointId>, mic: mpsc::Sender<MicSession>) -> Result<Self> {
        ensure!(!senders.is_empty(), "an organ needs at least one sender");
        Ok(Self {
            senders: Arc::new(senders),
            mic,
            next_order: Arc::default(),
            current_mic: Arc::default(),
            bodies: Arc::default(),
        })
    }

    /// Speak through a connected body's speaker. `body` names the sender; with
    /// `None` the one body connected now is meant, and several are an error.
    /// `pcm` is 24 kHz mono in chunks of any length; the speech ends when its
    /// sender is dropped, and the body answers once it drained (`played`), or
    /// at once when it cannot play (`busy` unless `preempt`, `refused`).
    /// Dropping the returned future cuts the speech (barge-in): before its END
    /// by resetting the stream, after it by stopping the receipt.
    pub async fn speak(
        &self,
        body: Option<EndpointId>,
        label: &str,
        preempt: bool,
        pcm: tokio::sync::mpsc::Receiver<Vec<i16>>,
    ) -> Result<SpeakReceipt> {
        check_label(label)?;
        let connection = {
            let bodies = self.bodies.lock().unwrap();
            let mut matching = bodies
                .iter()
                .filter(|(sender, _)| body.is_none_or(|body| *sender == body));
            match (matching.next(), matching.next()) {
                (Some((_, connection)), None) => connection.clone(),
                (None, _) => bail!("no body is connected to speak through"),
                (Some(_), Some(_)) => {
                    bail!("several bodies are connected; name the one to speak through")
                }
            }
        };
        speak_over(&connection, label, preempt, pcm).await
    }

    fn connected(&self, sender: EndpointId, connection: &Connection) {
        let mut bodies = self.bodies.lock().unwrap();
        bodies.retain(|(known, _)| *known != sender);
        bodies.push((sender, connection.clone()));
    }

    fn gone(&self, connection: &Connection) {
        let id = connection.stable_id();
        self.bodies
            .lock()
            .unwrap()
            .retain(|(_, known)| known.stable_id() != id);
    }

    /// Make the stream numbered `order` the current microphone session,
    /// cancelling the one before it, unless a newer one already is.
    fn claim_mic(&self, order: u64, cancel: tokio::sync::watch::Sender<bool>) -> bool {
        let mut current = self.current_mic.lock().unwrap();
        if let Some((current_order, previous)) = current.as_ref() {
            if *current_order > order {
                return false;
            }
            let _ = previous.send(true);
        }
        *current = Some((order, cancel));
        true
    }

    /// The protocol the node's endpoint serves for this intake.
    pub fn protocol(&self) -> ServedProtocol {
        let intake = self.clone();
        ServedProtocol {
            alpn: LIVE_ALPN.to_vec(),
            accept: Arc::new(move |connection| {
                tokio::spawn(serve(connection, intake.clone()));
            }),
        }
    }
}

/// A room's body for the room speaker ([`faculties::discord::room`]): its
/// speaker, reached through this intake's connection to the configured sender,
/// never to whichever body happens to be connected.
pub struct OrganBody {
    pub intake: OrganIntake,
    pub sender: EndpointId,
}

impl faculties::discord::room::RoomBody for OrganBody {
    fn speak(
        &self,
        pcm: tokio::sync::mpsc::Receiver<Vec<i16>>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<SpeakReceipt>> + Send>> {
        let intake = self.intake.clone();
        let sender = self.sender;
        Box::pin(async move { intake.speak(Some(sender), "room-voice", false, pcm).await })
    }
}

/// Parse a configured sender: an endpoint id as iroh prints it.
pub fn parse_sender(text: &str) -> Result<EndpointId> {
    text.trim()
        .parse()
        .map_err(|error| anyhow::anyhow!("organ sender {text:?}: {error}"))
}

async fn serve(connection: Connection, intake: OrganIntake) {
    let peer = connection.remote_id();
    if !intake.senders.contains(&peer) {
        eprintln!("organ: {peer}: refused a sender that is not configured");
        connection.close(1u32.into(), b"not a configured sender");
        return;
    }
    eprintln!("organ: {peer}: sender connected");
    intake.connected(peer, &connection);
    loop {
        match connection.accept_uni().await {
            Ok(stream) => {
                // Numbered now, before any of its bytes are read: "newer"
                // means accepted later, whichever finishes its hello first.
                let order = intake.next_order.fetch_add(1, Ordering::AcqRel);
                tokio::spawn(session(stream, peer, order, intake.clone()));
            }
            Err(error) => {
                eprintln!("organ: {peer}: sender gone: {error}");
                intake.gone(&connection);
                return;
            }
        }
    }
}

/// One sense session. The async stream feeds a blocking reader through a
/// channel: the framed reader is synchronous by design.
async fn session(mut stream: RecvStream, peer: EndpointId, order: u64, intake: OrganIntake) {
    let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(4);
    let (cancel, mut cancelled) = tokio::sync::watch::channel(false);
    let pump = tokio::spawn(async move {
        loop {
            let chunk = tokio::select! {
                chunk = stream.read_chunk(64 * 1024) => chunk,
                _ = cancelled.wait_for(|cancelled| *cancelled) => {
                    // Replaced by a newer session: stop reading, and ask the
                    // sender to stop sending.
                    let _ = stream.stop(0u32.into());
                    return;
                }
            };
            match chunk {
                Ok(Some(chunk)) => {
                    if tx.send(chunk.to_vec()).await.is_err() {
                        return;
                    }
                }
                Ok(None) => return,
                Err(error) => {
                    eprintln!("organ: {peer}: a sense stream broke: {error}");
                    return;
                }
            }
        }
    });
    let sender = peer.to_string();
    let outcome = tokio::task::spawn_blocking(move || {
        read_session(ChunkReader::new(rx), sender, order, &intake, cancel)
    })
    .await;
    pump.abort();
    match outcome {
        Ok(Ok(summary)) => eprintln!("organ: {peer}: {summary}"),
        Ok(Err(error)) => eprintln!("organ: {peer}: sense session refused: {error:#}"),
        Err(error) => eprintln!("organ: {peer}: sense session task failed: {error}"),
    }
}

/// Read one session to its END and hand microphone records to room hearing.
fn read_session(
    mut reader: impl Read,
    sender: String,
    order: u64,
    intake: &OrganIntake,
    cancel: tokio::sync::watch::Sender<bool>,
) -> Result<String> {
    let label = read_hello(&mut reader)?;
    let mut frames = FramedReader::open(reader)?;
    let content_type = frames.content_type().to_string();
    if content_type == soma_client::CONTENT_TYPE {
        ensure!(
            frames.unit() == UNIT_SAMPLES,
            "a microphone stream in unit {:?}",
            frames.unit()
        );
        ensure!(
            intake.claim_mic(order, cancel),
            "microphone session {order} is older than the current one"
        );
        let (records, session_records) = mpsc::sync_channel(MIC_BACKLOG);
        intake
            .mic
            .send(MicSession {
                sender,
                order,
                records: session_records,
            })
            .map_err(|_| anyhow::anyhow!("room hearing is not listening"))?;
        let (mut count, mut changes) = (0u64, 0u64);
        loop {
            match frames.next_frame()? {
                Frame::Record(record) => {
                    let forwarded = if record.content_type() == soma_client::speaker::CONTENT_TYPE {
                        changes += 1;
                        MicRecord::Speaker(soma_client::speaker::decode(&record.payload)?)
                    } else {
                        ensure!(
                            record.extent == soma_client::FRAME_SAMPLES as u64
                                && record.payload.len() == soma_client::RECORD_BYTES,
                            "a microphone record must be one Soma capture frame"
                        );
                        count += 1;
                        MicRecord::Capture(record.payload)
                    };
                    if records.send(forwarded).is_err() {
                        bail!("room hearing stopped reading {label}");
                    }
                }
                Frame::End(status) => {
                    return Ok(format!(
                        "{label}: {count} microphone records, {changes} speaker changes, {status:?}"
                    ));
                }
                _ => {}
            }
        }
    }
    let mut count = 0u64;
    loop {
        match frames.next_frame()? {
            Frame::Record(_) => count += 1,
            Frame::End(status) => {
                return Ok(format!(
                    "{label}: {count} records of {content_type} not kept (no consumer), {status:?}"
                ));
            }
            _ => {}
        }
    }
}

/// One speech on `connection`: hello and framed PCM out, the receipt back.
/// The receipt is read while the speech is sent, so a body that cannot play
/// answers at once and the rest is not sent.
async fn speak_over(
    connection: &Connection,
    label: &str,
    preempt: bool,
    mut pcm: tokio::sync::mpsc::Receiver<Vec<i16>>,
) -> Result<SpeakReceipt> {
    use soma_client::speaker::{SPEAK_CONTENT_TYPE, SPEAK_HELLO};
    let (send, mut recv) = connection.open_bi().await.context("open a speak stream")?;
    let receipt = async {
        let line = recv
            .read_to_end(4096)
            .await
            .context("read the body's speak receipt")?;
        let line = line.strip_suffix(b"\n").unwrap_or(&line);
        serde_json::from_slice::<SpeakReceipt>(line).context("a speak receipt that is not one")
    };
    let sending = async move {
        // Until the speech is finished, dropping it resets the stream.
        let mut send = CutOnDrop(Some(send));
        let stream = send.0.as_mut().expect("armed");
        let spool = Spool::default();
        let hello = if preempt {
            format!("{SPEAK_HELLO} {label} preempt\n")
        } else {
            format!("{SPEAK_HELLO} {label}\n")
        };
        let mut writer = FramedWriter::open(spool.clone(), SPEAK_CONTENT_TYPE, UNIT_SAMPLES)?;
        let mut bytes = hello.into_bytes();
        bytes.extend(spool.take());
        stream.write_all(&bytes).await?;
        while let Some(chunk) = pcm.recv().await {
            if chunk.is_empty() {
                continue;
            }
            let payload: Vec<u8> = chunk
                .iter()
                .flat_map(|sample| sample.to_le_bytes())
                .collect();
            writer.record(&payload, chunk.len() as u64)?;
            stream.write_all(&spool.take()).await?;
        }
        writer.finish(EndStatus::Complete)?;
        stream.write_all(&spool.take()).await?;
        stream.finish()?;
        // Finished: from here the stream must not be reset, or the body loses
        // the end of the speech it has not read yet. A speech dropped after
        // this still cuts: its receipt reader goes with it, and the body
        // takes a stopped receipt as the owner gone (soma organ.rs).
        send.0.take();
        anyhow::Ok(())
    };
    tokio::pin!(receipt, sending);
    let mut sent = false;
    loop {
        tokio::select! {
            receipt = &mut receipt => return receipt,
            outcome = &mut sending, if !sent => {
                sent = true;
                // A body that refused stops reading; its receipt says why.
                if let Err(error) = outcome {
                    eprintln!("organ: speak {label}: sending stopped: {error:#}");
                }
            }
        }
    }
}

/// A speak stream's send half that is reset unless it was finished.
struct CutOnDrop(Option<SendStream>);

impl Drop for CutOnDrop {
    fn drop(&mut self) {
        if let Some(mut stream) = self.0.take() {
            let _ = stream.reset(0u32.into());
        }
    }
}

/// A `Write` the framed writer fills and the async side drains.
#[derive(Clone, Default)]
struct Spool(Arc<Mutex<Vec<u8>>>);

impl Spool {
    fn take(&self) -> Vec<u8> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

impl std::io::Write for Spool {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn check_label(label: &str) -> Result<()> {
    ensure!(
        !label.is_empty()
            && label
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.:".contains(c)),
        "the label {label:?} is not a plain name"
    );
    Ok(())
}

fn read_hello(reader: &mut impl Read) -> Result<String> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        reader.read_exact(&mut byte).context("read the hello")?;
        if byte[0] == b'\n' {
            break;
        }
        line.push(byte[0]);
        ensure!(
            line.len() <= MAX_HELLO,
            "a hello longer than {MAX_HELLO} bytes"
        );
    }
    let line = String::from_utf8(line).context("a hello that is not UTF-8")?;
    let label = line
        .strip_prefix("sense-live ")
        .with_context(|| format!("not an organ-live/1 hello: {line:?}"))?;
    check_label(label)?;
    Ok(label.to_string())
}

/// A blocking `Read` over the chunks the async pump sends.
struct ChunkReader {
    rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
    pending: VecDeque<u8>,
}

impl ChunkReader {
    fn new(rx: tokio::sync::mpsc::Receiver<Vec<u8>>) -> Self {
        Self {
            rx,
            pending: VecDeque::new(),
        }
    }
}

impl Read for ChunkReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while self.pending.is_empty() {
            match self.rx.blocking_recv() {
                Some(chunk) => self.pending.extend(chunk),
                None => return Ok(0),
            }
        }
        let n = buf.len().min(self.pending.len());
        for (slot, byte) in buf.iter_mut().zip(self.pending.drain(..n)) {
            *slot = byte;
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream_bytes(label: &str, content_type: &str, unit: &str, records: &[Vec<u8>]) -> Vec<u8> {
        let mut out = format!("sense-live {label}\n").into_bytes();
        let mut writer = FramedWriter::open(Vec::new(), content_type, unit).unwrap();
        for record in records {
            writer
                .record(record, soma_client::FRAME_SAMPLES as u64)
                .unwrap();
        }
        out.extend(writer.finish(EndStatus::Complete).unwrap());
        out
    }

    fn intake() -> (OrganIntake, mpsc::Receiver<MicSession>) {
        let (mic, sessions) = mpsc::channel();
        let robot = iroh::MlDsa44SecretKey::from_seed(&[5; 32])
            .unwrap()
            .endpoint_id();
        (OrganIntake::new(vec![robot], mic).unwrap(), sessions)
    }

    fn cancel() -> tokio::sync::watch::Sender<bool> {
        tokio::sync::watch::channel(false).0
    }

    fn capture(frame: u64) -> Vec<u8> {
        soma_client::encode_record(
            frame,
            frame * soma_client::FRAME_SAMPLES as u64,
            &vec![frame as i16; soma_client::FRAME_SAMPLES],
        )
    }

    #[test]
    fn a_microphone_session_reaches_room_hearing_record_for_record() {
        let records: Vec<_> = (7..10).map(capture).collect();
        let bytes = stream_bytes(
            "soma-mic",
            soma_client::CONTENT_TYPE,
            UNIT_SAMPLES,
            &records,
        );
        let (intake, sessions) = intake();
        let summary = read_session(&bytes[..], "robot".into(), 0, &intake, cancel()).unwrap();
        assert!(summary.contains("3 microphone records"), "{summary}");
        let session = sessions.try_recv().unwrap();
        assert_eq!(session.sender, "robot");
        let got: Vec<_> = session.records.try_iter().collect();
        assert_eq!(
            got,
            records
                .into_iter()
                .map(MicRecord::Capture)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_session_that_is_not_the_protocol_is_refused() {
        let (intake, sessions) = intake();
        let read = |bytes: &[u8]| read_session(bytes, "robot".into(), 0, &intake, cancel());
        assert!(read(&b"hello there\n"[..]).is_err());
        let bad_label = stream_bytes("soma mic", soma_client::CONTENT_TYPE, UNIT_SAMPLES, &[]);
        assert!(read(&bad_label[..]).is_err());
        let wrong_size = stream_bytes(
            "soma-mic",
            soma_client::CONTENT_TYPE,
            UNIT_SAMPLES,
            &[vec![0u8; 10]],
        );
        assert!(read(&wrong_size[..]).is_err());
        assert!(
            sessions
                .try_iter()
                .all(|s| s.records.try_iter().next().is_none())
        );
    }

    #[test]
    fn a_sense_without_a_consumer_is_read_to_its_end_and_not_kept() {
        let (intake, sessions) = intake();
        let bytes = stream_bytes(
            "soma-camera",
            soma_client::camera::CONTENT_TYPE,
            framed_stream::UNIT_FRAMES,
            &[vec![1, 2, 3]],
        );
        let summary = read_session(&bytes[..], "robot".into(), 0, &intake, cancel()).unwrap();
        assert!(summary.contains("not kept"), "{summary}");
        assert!(sessions.try_recv().is_err());
    }

    #[test]
    fn speaker_changes_are_forwarded_in_order_between_the_capture_records() {
        use soma_client::speaker::{self, SpeakerChange};
        let change = SpeakerChange {
            active: true,
            at_sample: 8 * soma_client::FRAME_SAMPLES as u64,
            played: false,
            initial: false,
        };
        let mut bytes = b"sense-live soma-mic\n".to_vec();
        let mut writer =
            FramedWriter::open(Vec::new(), soma_client::CONTENT_TYPE, UNIT_SAMPLES).unwrap();
        let frame = soma_client::FRAME_SAMPLES as u64;
        writer.record(&capture(7), frame).unwrap();
        writer
            .record_as(speaker::CONTENT_TYPE, &speaker::encode(change), 0)
            .unwrap();
        writer.record(&capture(8), frame).unwrap();
        bytes.extend(writer.finish(EndStatus::Complete).unwrap());
        let (intake, sessions) = intake();
        let summary = read_session(&bytes[..], "robot".into(), 0, &intake, cancel()).unwrap();
        assert!(summary.contains("1 speaker changes"), "{summary}");
        let got: Vec<_> = sessions.try_recv().unwrap().records.try_iter().collect();
        assert_eq!(
            got,
            vec![
                MicRecord::Capture(capture(7)),
                MicRecord::Speaker(change),
                MicRecord::Capture(capture(8)),
            ]
        );
    }

    /// One microphone session is current: a newer one cancels the stream of
    /// the one before it, and an older one that finishes its hello late is
    /// refused, whatever order they reach here in.
    #[test]
    fn a_newer_microphone_session_cancels_the_older_and_a_late_older_one_is_refused() {
        let (intake, sessions) = intake();
        let (older, older_cancelled) = tokio::sync::watch::channel(false);
        assert!(intake.claim_mic(3, older));
        let bytes = stream_bytes("soma-mic", soma_client::CONTENT_TYPE, UNIT_SAMPLES, &[]);
        read_session(&bytes[..], "robot".into(), 5, &intake, cancel()).unwrap();
        assert!(*older_cancelled.borrow(), "the older stream was cancelled");
        assert_eq!(sessions.try_recv().unwrap().order, 5);
        let late = read_session(&bytes[..], "robot".into(), 4, &intake, cancel()).unwrap_err();
        assert!(late.to_string().contains("older"), "{late}");
        assert!(sessions.try_recv().is_err());
    }

    /// An owner endpoint serving the intake, and a body (the configured
    /// robot key) connected to it; returns the body's side once the intake
    /// knows it.
    async fn connected_body(intake: &OrganIntake) -> (iroh::Endpoint, iroh::Endpoint, Connection) {
        let provider = triblespace_net::transport::iroh::transport_crypto_provider;
        let bind = |seed: u8, alpns: Vec<Vec<u8>>| async move {
            iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
                .crypto_provider(provider())
                .relay_mode(iroh::RelayMode::Disabled)
                .identity(iroh::MlDsa44SecretKey::from_seed(&[seed; 32]).unwrap())
                .alpns(alpns)
                .bind_addr("127.0.0.1:0")
                .unwrap()
                .bind()
                .await
                .unwrap()
        };
        let owner = bind(9, vec![LIVE_ALPN.to_vec()]).await;
        let body = bind(5, vec![]).await;
        let port = owner
            .bound_sockets()
            .into_iter()
            .find(|address| address.is_ipv4())
            .unwrap()
            .port();
        let address = iroh_base::EndpointAddr::from(owner.id())
            .with_ip_addr(std::net::SocketAddr::from(([127, 0, 0, 1], port)));
        let accepting = {
            let owner = owner.clone();
            let accept = intake.protocol().accept;
            tokio::spawn(async move {
                let connection = owner.accept().await.unwrap().await.unwrap();
                accept(connection);
            })
        };
        let connection = body.connect(address, LIVE_ALPN).await.unwrap();
        accepting.await.unwrap();
        for _ in 0..200 {
            if !intake.bodies.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(
            intake.bodies.lock().unwrap().len(),
            1,
            "the intake knows the body"
        );
        (owner, body, connection)
    }

    /// The body's half of one speak stream, as Soma answers it: the hello,
    /// the framed speech to its END, and a `played` receipt.
    async fn body_plays(connection: &Connection) -> (String, u64) {
        let (mut send, mut recv) = connection.accept_bi().await.unwrap();
        let bytes = recv.read_to_end(1 << 20).await.unwrap();
        let split = bytes.iter().position(|&b| b == b'\n').unwrap();
        let hello = String::from_utf8(bytes[..split].to_vec()).unwrap();
        let mut frames = FramedReader::open(&bytes[split + 1..]).unwrap();
        frames
            .require_content_type(soma_client::speaker::SPEAK_CONTENT_TYPE)
            .unwrap();
        assert_eq!(frames.unit(), UNIT_SAMPLES);
        let mut samples = 0;
        loop {
            match frames.next_frame().unwrap() {
                Frame::Record(record) => {
                    assert_eq!(record.payload.len() as u64, 2 * record.extent);
                    samples += record.extent;
                }
                Frame::End(status) => {
                    assert_eq!(status, EndStatus::Complete);
                    break;
                }
                _ => {}
            }
        }
        let receipt = SpeakReceipt {
            status: "played".into(),
            samples,
            underrun_samples: 0,
            reason: None,
        };
        let mut line = serde_json::to_vec(&receipt).unwrap();
        line.push(b'\n');
        send.write_all(&line).await.unwrap();
        send.finish().unwrap();
        let _ = send.stopped().await;
        (hello, samples)
    }

    #[tokio::test]
    async fn the_owner_speaks_through_the_connected_body_and_reads_its_receipt() {
        let (intake, _sessions) = intake();
        let (owner, body, connection) = connected_body(&intake).await;
        let playing = {
            let connection = connection.clone();
            tokio::spawn(async move { body_plays(&connection).await })
        };
        let (pcm, speech) = tokio::sync::mpsc::channel(4);
        let speaking = {
            let intake = intake.clone();
            tokio::spawn(async move { intake.speak(None, "owner-voice", true, speech).await })
        };
        for k in 0..3i16 {
            pcm.send(vec![k; 480]).await.unwrap();
        }
        pcm.send(Vec::new()).await.unwrap();
        drop(pcm);
        let receipt = speaking.await.unwrap().unwrap();
        assert_eq!(receipt.status, "played");
        assert_eq!(receipt.samples, 3 * 480);
        let (hello, samples) = playing.await.unwrap();
        assert_eq!(hello, "speak-live owner-voice preempt");
        assert_eq!(samples, 3 * 480);

        // A label that is not a plain name never reaches the body.
        let (_pcm, speech) = tokio::sync::mpsc::channel(1);
        assert!(
            intake
                .speak(None, "owner voice", false, speech)
                .await
                .is_err()
        );

        // A body that is gone cannot be spoken through.
        connection.close(0u32.into(), b"done");
        for _ in 0..200 {
            if intake.bodies.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let (_pcm, speech) = tokio::sync::mpsc::channel(1);
        let gone = intake
            .speak(None, "owner-voice", false, speech)
            .await
            .unwrap_err();
        assert!(gone.to_string().contains("no body"), "{gone}");
        body.close().await;
        owner.close().await;
    }

    /// A room's body speaks through its configured sender only: with another
    /// body as the sole one connected, the room is not spoken through it.
    #[tokio::test]
    async fn a_rooms_body_is_its_configured_sender_and_no_other() {
        use faculties::discord::room::RoomBody;
        let (intake, _sessions) = intake();
        let (owner, body, connection) = connected_body(&intake).await;
        let robot = iroh::MlDsa44SecretKey::from_seed(&[5; 32])
            .unwrap()
            .endpoint_id();
        let stranger = iroh::MlDsa44SecretKey::from_seed(&[6; 32])
            .unwrap()
            .endpoint_id();

        let playing = {
            let connection = connection.clone();
            tokio::spawn(async move { body_plays(&connection).await })
        };
        let (pcm, speech) = tokio::sync::mpsc::channel(4);
        let room = OrganBody {
            intake: intake.clone(),
            sender: robot,
        };
        let speaking = tokio::spawn(room.speak(speech));
        pcm.send(vec![1; 480]).await.unwrap();
        drop(pcm);
        assert_eq!(speaking.await.unwrap().unwrap().status, "played");
        let (hello, samples) = playing.await.unwrap();
        assert_eq!((hello.as_str(), samples), ("speak-live room-voice", 480));

        let (_pcm, speech) = tokio::sync::mpsc::channel(1);
        let elsewhere = OrganBody {
            intake: intake.clone(),
            sender: stranger,
        };
        let refused = elsewhere.speak(speech).await.unwrap_err();
        assert!(refused.to_string().contains("no body"), "{refused}");

        connection.close(0u32.into(), b"done");
        body.close().await;
        owner.close().await;
    }

    #[tokio::test]
    async fn a_busy_body_answers_at_once_and_dropping_the_speech_cuts_it() {
        let (intake, _sessions) = intake();
        let (owner, body, connection) = connected_body(&intake).await;

        // Busy: the body answers without reading the speech, which has not
        // ended, and the owner has the receipt anyway.
        let answering = {
            let connection = connection.clone();
            tokio::spawn(async move {
                let (mut send, recv) = connection.accept_bi().await.unwrap();
                drop(recv);
                let receipt = SpeakReceipt {
                    status: "busy".into(),
                    samples: 0,
                    underrun_samples: 0,
                    reason: Some("another stream is playing".into()),
                };
                let mut line = serde_json::to_vec(&receipt).unwrap();
                line.push(b'\n');
                send.write_all(&line).await.unwrap();
                send.finish().unwrap();
                let _ = send.stopped().await;
            })
        };
        let (pcm, speech) = tokio::sync::mpsc::channel(4);
        pcm.send(vec![1; 480]).await.unwrap();
        let busy = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            intake.speak(None, "owner-voice", false, speech),
        )
        .await
        .expect("the receipt came before the speech ended")
        .unwrap();
        assert_eq!(busy.status, "busy");
        answering.await.unwrap();
        drop(pcm);

        // Barge-in: the owner drops a speech in flight, and the body's read
        // of it ends in a reset, not in an END.
        let (read_some, got_some) = tokio::sync::oneshot::channel();
        let listening = {
            let connection = connection.clone();
            tokio::spawn(async move {
                let (_send, mut recv) = connection.accept_bi().await.unwrap();
                let mut read_some = Some(read_some);
                loop {
                    match recv.read_chunk(1 << 16).await {
                        Ok(Some(_)) => {
                            if let Some(tell) = read_some.take() {
                                let _ = tell.send(());
                            }
                        }
                        Ok(None) => return "finished".to_string(),
                        Err(error) => return error.to_string(),
                    }
                }
            })
        };
        let (pcm, speech) = tokio::sync::mpsc::channel(4);
        let speaking = {
            let intake = intake.clone();
            tokio::spawn(async move { intake.speak(None, "owner-voice", false, speech).await })
        };
        pcm.send(vec![2; 480]).await.unwrap();
        got_some.await.unwrap();
        speaking.abort();
        let ended = listening.await.unwrap();
        assert!(ended.contains("reset"), "{ended}");
        drop(pcm);

        // After its END: the body has all of the speech and is still
        // playing it when the owner drops it, and the receipt the body would
        // send is stopped, which the body takes as a cut (Astra, 82065a08
        // note 9d718639).
        let (all_read, got_all) = tokio::sync::oneshot::channel();
        let draining = {
            let connection = connection.clone();
            tokio::spawn(async move {
                let (mut send, mut recv) = connection.accept_bi().await.unwrap();
                recv.read_to_end(1 << 20).await.unwrap();
                let _ = all_read.send(());
                tokio::time::timeout(std::time::Duration::from_secs(10), send.stopped())
                    .await
                    .expect("the owner stopped the receipt")
                    .map(|code| code.map(u64::from))
                    .map_err(|error| error.to_string())
            })
        };
        let (pcm, speech) = tokio::sync::mpsc::channel(4);
        let speaking = {
            let intake = intake.clone();
            tokio::spawn(async move { intake.speak(None, "owner-voice", false, speech).await })
        };
        pcm.send(vec![3; 480]).await.unwrap();
        drop(pcm);
        got_all.await.unwrap();
        speaking.abort();
        assert_eq!(draining.await.unwrap(), Ok(Some(0)));

        connection.close(0u32.into(), b"done");
        body.close().await;
        owner.close().await;
    }
}
