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

use std::collections::VecDeque;
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use anyhow::{Context, Result, bail, ensure};
use faculties::hear::room::live::{MicRecord, MicSession};
use framed_stream::{Frame, FramedReader, UNIT_SAMPLES};
use iroh::endpoint::{Connection, RecvStream};
use iroh_base::EndpointId;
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
}

impl OrganIntake {
    pub fn new(senders: Vec<EndpointId>, mic: mpsc::Sender<MicSession>) -> Result<Self> {
        ensure!(!senders.is_empty(), "an organ needs at least one sender");
        Ok(Self {
            senders: Arc::new(senders),
            mic,
            next_order: Arc::default(),
            current_mic: Arc::default(),
        })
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
    ensure!(
        !label.is_empty()
            && label
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.:".contains(c)),
        "the sense label {label:?} is not a plain name"
    );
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
    use framed_stream::{EndStatus, FramedWriter};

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
}
