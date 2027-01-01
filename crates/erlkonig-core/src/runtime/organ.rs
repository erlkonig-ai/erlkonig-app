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
//! finishes its hello late is refused. Each body has an independent camera
//! session with the same ordering rule. Its latest complete capture is shared
//! by local readers, including readers joining after publication.
//!
//! Each body also has an independent power session
//! ([`soma_client::power`]) under the same rule. The owner keeps the latest
//! sample with its own monotonic receipt time and takes a record only for a
//! newer sample, so a replay after a reconnect, a duplicate, or a stream the
//! replacement already cancelled never makes an old observation current again
//! ([`OrganIntake::powers`]: `Unknown` before any record, then `Current` or
//! `Stale` by the sample's age at send plus the time since receipt).
//!
//! The same connection carries the owner's voice the other way
//! ([`OrganIntake::speak`]): a bidirectional stream with the hello
//! `speak-live <label>` (and ` preempt` to cut what the body is playing), a
//! framed stream of 24 kHz mono PCM in unit samples, END, and the body's
//! [`SpeakReceipt`] back on the other half once the speech drained. The body
//! plays it through its one playback slot, so its speaker log, and with it the
//! speaker changes on the microphone stream, cover the owner's voice too: room
//! hearing holds it out by capture coordinates. Dropping the speech cuts it.

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use faculties::hear::room::live::{MicRecord, MicSession};
use framed_stream::{EndStatus, Frame, FramedReader, FramedWriter, UNIT_SAMPLES};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh_base::EndpointId;
use soma_client::camera::{self, CameraRecord};
use soma_client::power::{self, PowerState, Received};
pub use soma_client::speaker::SpeakReceipt;
use tokio::sync::watch;
use triblespace_net::peer::ServedProtocol;

/// The ephemeral live organ protocol.
pub const LIVE_ALPN: &[u8] = b"organ-live/1";
/// The longest hello line accepted.
const MAX_HELLO: usize = 256;
/// Records buffered between the stream and room hearing before the stream
/// waits: about ten seconds of capture.
const MIC_BACKLOG: usize = 128;

type Session = Mutex<Option<(u64, watch::Sender<bool>)>>;

fn claim(slot: &Session, order: u64, cancel: watch::Sender<bool>) -> bool {
    let mut current = slot.lock().unwrap();
    if let Some((previous_order, previous)) = current.as_ref() {
        if *previous_order >= order {
            return false;
        }
        let _ = previous.send(true);
    }
    *current = Some((order, cancel));
    true
}

/// One sense of one body: its current session and its latest value, which
/// outlives the session that published it.
struct Slot<T> {
    current: Session,
    latest: watch::Sender<Option<T>>,
}

impl<T> Slot<T> {
    fn new() -> Self {
        Self {
            current: Mutex::default(),
            latest: watch::Sender::new(None),
        }
    }

    /// `update` the latest value for the session numbered `order`.
    /// Cancellation stops the network pump, but its queued bytes can still
    /// arrive here. Serialize publication with replacement, even across epochs.
    fn publish(&self, order: u64, update: impl FnOnce(&mut Option<T>) -> bool) -> Result<()> {
        let current = self.current.lock().unwrap();
        ensure!(
            current.as_ref().is_some_and(|(n, _)| *n == order),
            "session replaced"
        );
        self.latest.send_if_modified(update);
        Ok(())
    }
}

impl Slot<Arc<CameraRecord>> {
    fn frame(&self, order: u64, frame: CameraRecord) -> Result<()> {
        self.publish(order, |slot| {
            if let Some(last) = slot {
                if last.header.epoch == frame.header.epoch && last.header.seq >= frame.header.seq {
                    return false;
                }
            }
            *slot = Some(Arc::new(frame));
            true
        })
    }
}

/// What one configured sender may push.
struct Senses {
    eye: Slot<Arc<CameraRecord>>,
    power: Slot<Received>,
}

fn camera_record(mut payload: &[u8]) -> Result<CameraRecord> {
    let (frame, _) = camera::CameraDecoder::new(&mut payload)
        .next_record()?
        .context("empty camera record")?;
    ensure!(payload.is_empty(), "trailing bytes in camera record");
    Ok(frame)
}

/// Who may push senses into this owner, and where microphone sessions go.
#[derive(Clone)]
pub struct OrganIntake {
    senders: Arc<HashMap<EndpointId, Senses>>,
    mic: Option<(EndpointId, mpsc::Sender<MicSession>)>,
    /// The order the next accepted stream gets, across reconnects.
    next_order: Arc<AtomicU64>,
    /// The current microphone session: its order and how to cancel its stream.
    current_mic: Arc<Session>,
    /// The bodies connected now, the newest connection of each sender.
    bodies: Arc<Mutex<Vec<(EndpointId, Connection)>>>,
}

impl OrganIntake {
    pub fn new(
        senders: Vec<EndpointId>,
        mic: Option<(EndpointId, mpsc::Sender<MicSession>)>,
    ) -> Result<Self> {
        let senders: HashMap<_, _> = senders
            .into_iter()
            .chain(mic.as_ref().map(|(peer, _)| *peer))
            .map(|peer| {
                (
                    peer,
                    Senses {
                        eye: Slot::new(),
                        power: Slot::new(),
                    },
                )
            })
            .collect();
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
        claim(&self.current_mic, order, cancel)
    }

    fn claim_eye(
        &self,
        peer: EndpointId,
        order: u64,
        cancel: watch::Sender<bool>,
    ) -> Result<&Slot<Arc<CameraRecord>>> {
        let eye = &self
            .senders
            .get(&peer)
            .context("unconfigured camera sender")?
            .eye;
        ensure!(
            claim(&eye.current, order, cancel),
            "camera session {order} is older than the current one"
        );
        Ok(eye)
    }

    fn claim_power(
        &self,
        peer: EndpointId,
        order: u64,
        cancel: watch::Sender<bool>,
    ) -> Result<&Slot<Received>> {
        let power = &self
            .senders
            .get(&peer)
            .context("unconfigured power sender")?
            .power;
        ensure!(
            claim(&power.current, order, cancel),
            "power session {order} is older than the current one"
        );
        Ok(power)
    }

    /// Every configured sender's power at `now`: `Unknown` until a record
    /// arrives, then `Current` or `Stale` by its age. Only a current record
    /// can say the body is fine ([`PowerState::wants_power`]).
    pub fn powers(&self, now: Instant) -> Vec<(EndpointId, PowerState)> {
        let mut all: Vec<_> = self
            .senders
            .iter()
            .map(|(sender, senses)| {
                (
                    *sender,
                    PowerState::of(senses.power.latest.borrow().as_ref(), now),
                )
            })
            .collect();
        all.sort_by_key(|(sender, _)| *sender);
        all
    }

    /// Every configured sender's power at `now`, for inspection: `state` is
    /// `unknown`, `current` or `stale`, and the facts are those of the latest
    /// record (absent while unknown). `body_uptime_secs` is the body's clock
    /// at the sample; a small one after a silence means it restarted.
    pub fn power_report(&self, now: Instant) -> Vec<serde_json::Value> {
        self.powers(now)
            .into_iter()
            .map(|(sender, state)| {
                let wants = state.wants_power();
                match state {
                    PowerState::Unknown => serde_json::json!({
                        "sender": sender.to_string(), "state": "unknown", "wants_power": wants,
                    }),
                    PowerState::Current { record, age } | PowerState::Stale { record, age } => {
                        let label = if matches!(state, PowerState::Current { .. }) {
                            "current"
                        } else {
                            "stale"
                        };
                        serde_json::json!({
                            "sender": sender.to_string(), "state": label, "wants_power": wants,
                            "age_secs": age.as_secs_f64(),
                            "undervoltage_now": record.undervoltage_now,
                            "undervoltage_since_boot": record.undervoltage_since_boot,
                            "battery": record.battery, "charging": record.charging,
                            "body_uptime_secs": record.sampled_ns / 1_000_000_000,
                        })
                    }
                }
            })
            .collect()
    }

    /// The latest capture stays available across stream ends, like an unread
    /// HTTP frame. Only a newer capture can replace it.
    #[cfg(any(test, feature = "embedded-drive"))]
    pub fn camera_watch(
        &self,
        sender: EndpointId,
    ) -> Result<watch::Receiver<Option<Arc<CameraRecord>>>> {
        Ok(self
            .senders
            .get(&sender)
            .context("unconfigured camera sender")?
            .eye
            .latest
            .subscribe())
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
    if !intake.senders.contains_key(&peer) {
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
    let outcome = tokio::task::spawn_blocking(move || {
        read_session(ChunkReader::new(rx), peer, order, &intake, cancel)
    })
    .await;
    pump.abort();
    match outcome {
        Ok(Ok(summary)) => eprintln!("organ: {peer}: {summary}"),
        Ok(Err(error)) => eprintln!("organ: {peer}: sense session refused: {error:#}"),
        Err(error) => eprintln!("organ: {peer}: sense session task failed: {error}"),
    }
}

/// Dispatch one session by content type and authenticated peer.
fn read_session(
    mut reader: impl Read,
    peer: EndpointId,
    order: u64,
    intake: &OrganIntake,
    cancel: tokio::sync::watch::Sender<bool>,
) -> Result<String> {
    let label = read_hello(&mut reader)?;
    let mut frames = FramedReader::open(reader)?;
    let content_type = frames.content_type().to_string();
    if content_type == camera::CONTENT_TYPE {
        ensure!(
            frames.unit() == framed_stream::UNIT_FRAMES,
            "camera unit must be frames"
        );
        let eye = intake.claim_eye(peer, order, cancel)?;
        loop {
            match frames.next_frame()? {
                Frame::Record(record) => {
                    ensure!(
                        record.extent == 1 && record.content_type() == camera::CONTENT_TYPE,
                        "expected one Soma camera frame"
                    );
                    eye.frame(order, camera_record(&record.payload)?)?;
                }
                Frame::End(status) => return Ok(format!("{label}: camera {status:?}")),
                _ => {}
            }
        }
    }
    if content_type == power::CONTENT_TYPE {
        ensure!(
            frames.unit() == power::UNIT,
            "power unit must be {}",
            power::UNIT
        );
        let slot = intake.claim_power(peer, order, cancel)?;
        let mut count = 0u64;
        loop {
            match frames.next_frame()? {
                Frame::Record(record) => {
                    ensure!(
                        record.extent == 1 && record.content_type() == power::CONTENT_TYPE,
                        "expected one Soma power record"
                    );
                    let sample = power::decode(&record.payload)?;
                    slot.publish(order, |latest| {
                        Received::accept(latest, sample, Instant::now())
                    })?;
                    count += 1;
                }
                Frame::End(status) => {
                    return Ok(format!("{label}: {count} power records, {status:?}"));
                }
                _ => {}
            }
        }
    }
    // A peer admitted for vision must never claim another body's microphone.
    if content_type == soma_client::CONTENT_TYPE
        && let Some((sender, mic)) = &intake.mic
        && *sender == peer
    {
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
        mic.send(MicSession {
            sender: peer.to_string(),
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

    fn peer(seed: u8) -> EndpointId {
        iroh::MlDsa44SecretKey::from_seed(&[seed; 32])
            .unwrap()
            .endpoint_id()
    }

    fn intake() -> (OrganIntake, mpsc::Receiver<MicSession>) {
        let (mic, sessions) = mpsc::channel();
        let robot = iroh::MlDsa44SecretKey::from_seed(&[5; 32])
            .unwrap()
            .endpoint_id();
        (
            OrganIntake::new(vec![robot], Some((robot, mic))).unwrap(),
            sessions,
        )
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
        let summary = read_session(&bytes[..], peer(5), 0, &intake, cancel()).unwrap();
        assert!(summary.contains("3 microphone records"), "{summary}");
        let session = sessions.try_recv().unwrap();
        assert_eq!(session.sender, peer(5).to_string());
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
        let read = |bytes: &[u8]| read_session(bytes, peer(5), 0, &intake, cancel());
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
            "other",
            "application/octet-stream",
            framed_stream::UNIT_FRAMES,
            &[vec![1, 2, 3]],
        );
        let summary = read_session(&bytes[..], peer(5), 0, &intake, cancel()).unwrap();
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
        let summary = read_session(&bytes[..], peer(5), 0, &intake, cancel()).unwrap();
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
        read_session(&bytes[..], peer(5), 5, &intake, cancel()).unwrap();
        assert!(*older_cancelled.borrow(), "the older stream was cancelled");
        assert_eq!(sessions.try_recv().unwrap().order, 5);
        let late = read_session(&bytes[..], peer(5), 4, &intake, cancel()).unwrap_err();
        assert!(late.to_string().contains("older"), "{late}");
        assert!(sessions.try_recv().is_err());
    }

    fn jpeg(epoch: u64, seq: u64) -> Vec<u8> {
        camera::encode_record(
            &camera::CameraHeader {
                epoch,
                seq,
                width: 8,
                height: 8,
                flags: 0,
                capture_unix_ns: 55,
                capture_mono_ns: 44,
            },
            include_bytes!("../tests/fixtures/camera-first.jpg"),
        )
    }

    fn eye_bytes(payload: &[u8], unit: &str, extent: u64) -> Vec<u8> {
        let mut bytes = b"sense-live eye\n".to_vec();
        let mut writer = FramedWriter::open(&mut bytes, camera::CONTENT_TYPE, unit).unwrap();
        writer.record(payload, extent).unwrap();
        writer.finish(EndStatus::Complete).unwrap();
        bytes
    }

    #[test]
    fn only_one_complete_capture_per_frame() {
        let intake = OrganIntake::new(vec![peer(5)], None).unwrap();
        let good = jpeg(5, 6);
        for (i, invalid) in [
            eye_bytes(&good, UNIT_SAMPLES, 1),
            eye_bytes(&good, framed_stream::UNIT_FRAMES, 2),
            eye_bytes(b"bad", framed_stream::UNIT_FRAMES, 1),
            eye_bytes(&good[..good.len() - 1], framed_stream::UNIT_FRAMES, 1),
            eye_bytes(
                &[good.clone(), good].concat(),
                framed_stream::UNIT_FRAMES,
                1,
            ),
        ]
        .iter()
        .enumerate()
        {
            assert!(read_session(&invalid[..], peer(5), i as u64, &intake, cancel()).is_err());
        }
        let watch = intake.camera_watch(peer(5)).unwrap();
        assert!(watch.borrow().is_none());
        let valid = eye_bytes(&jpeg(5, 6), framed_stream::UNIT_FRAMES, 1);
        read_session(&valid[..], peer(5), 5, &intake, cancel()).unwrap();
        assert_eq!(watch.borrow().as_ref().unwrap().header.seq, 6);
    }

    #[test]
    fn independent_eyes_reject_late_hello_and_queued_old_epoch() {
        let (mic, sessions) = mpsc::channel();
        let intake =
            OrganIntake::new(vec![peer(5), peer(6), peer(6)], Some((peer(5), mic))).unwrap();
        assert_eq!(intake.senders.len(), 2);
        let mut a = intake.camera_watch(peer(5)).unwrap();
        let b = intake.camera_watch(peer(6)).unwrap();
        assert!(intake.camera_watch(peer(7)).is_err());
        let push = |sender, order, epoch, seq| {
            let bytes = eye_bytes(&jpeg(epoch, seq), framed_stream::UNIT_FRAMES, 1);
            read_session(&bytes[..], sender, order, &intake, cancel())
        };
        let (old, cancelled) = watch::channel(false);
        let eye = intake.claim_eye(peer(5), 1, old).unwrap();
        eye.frame(1, camera_record(&jpeg(7, 100)).unwrap()).unwrap();
        push(peer(6), 2, 1, 1).unwrap();
        assert!(!*cancelled.borrow());
        assert_eq!(b.borrow().as_ref().unwrap().header.epoch, 1);
        assert_eq!(a.borrow_and_update().as_ref().unwrap().header.seq, 100);
        for (order, seq) in [(3, 100), (4, 99)] {
            push(peer(5), order, 7, seq).unwrap();
            assert!(!a.has_changed().unwrap());
        }
        assert!(*cancelled.borrow());
        push(peer(5), 6, 8, 1).unwrap();
        assert!(push(peer(5), 5, 7, 101).is_err());
        assert!(eye.frame(1, camera_record(&jpeg(7, 101)).unwrap()).is_err());
        assert_eq!(a.borrow().as_ref().unwrap().header.epoch, 8);
        let second = intake.camera_watch(peer(5)).unwrap();
        assert!(Arc::ptr_eq(
            a.borrow().as_ref().unwrap(),
            second.borrow().as_ref().unwrap()
        ));
        let (active, replaced) = watch::channel(false);
        assert!(intake.claim_mic(1, active));
        let ear = stream_bytes(
            "ear",
            soma_client::CONTENT_TYPE,
            UNIT_SAMPLES,
            &[capture(1)],
        );
        read_session(&ear[..], peer(6), 7, &intake, cancel()).unwrap();
        assert!(!*replaced.borrow());
        assert!(sessions.try_recv().is_err());
    }

    async fn bind(seed: u8, alpns: Vec<Vec<u8>>) -> iroh::Endpoint {
        iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .crypto_provider(triblespace_net::transport::iroh::transport_crypto_provider())
            .relay_mode(iroh::RelayMode::Disabled)
            .identity(iroh::MlDsa44SecretKey::from_seed(&[seed; 32]).unwrap())
            .alpns(alpns)
            .bind_addr("127.0.0.1:0")
            .unwrap()
            .bind()
            .await
            .unwrap()
    }

    async fn dial(
        intake: &OrganIntake,
        owner: &iroh::Endpoint,
        seed: u8,
    ) -> (iroh::Endpoint, Connection) {
        let body = bind(seed, vec![]).await;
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
        (body, connection)
    }

    #[tokio::test]
    async fn live_eyes_share_transport_with_audio_and_replace_stalled_streams() {
        tokio::time::timeout(std::time::Duration::from_secs(12), async {
            let (mic, sessions) = mpsc::channel();
            let intake = OrganIntake::new(vec![peer(6)], Some((peer(5), mic))).unwrap();
            let owner = bind(9, vec![LIVE_ALPN.to_vec()]).await;
            let (_outsider, refused) = dial(&intake, &owner, 7).await;
            assert!(
                refused
                    .closed()
                    .await
                    .to_string()
                    .contains("not a configured sender")
            );
            let (_body, conn) = dial(&intake, &owner, 5).await;
            let (_other, other) = dial(&intake, &owner, 6).await;
            let mut a = intake.camera_watch(peer(5)).unwrap();
            let mut b = intake.camera_watch(peer(6)).unwrap();
            let mut stalled = conn.open_uni().await.unwrap();
            let bytes = eye_bytes(&jpeg(1, 9), framed_stream::UNIT_FRAMES, 1);
            stalled.write_all(&bytes[..bytes.len() - 1]).await.unwrap();
            a.changed().await.unwrap();
            let mut ear = conn.open_uni().await.unwrap();
            ear.write_all(&stream_bytes(
                "ear",
                soma_client::CONTENT_TYPE,
                UNIT_SAMPLES,
                &[capture(1)],
            ))
            .await
            .unwrap();
            ear.finish().unwrap();
            let mut eye = other.open_uni().await.unwrap();
            eye.write_all(&eye_bytes(&jpeg(2, 1), framed_stream::UNIT_FRAMES, 1))
                .await
                .unwrap();
            eye.finish().unwrap();
            b.changed().await.unwrap();
            assert_eq!(b.borrow().as_ref().unwrap().header.epoch, 2);
            assert_eq!(a.borrow().as_ref().unwrap().header.epoch, 1);
            let mut replacement = conn.open_uni().await.unwrap();
            replacement
                .write_all(&eye_bytes(&jpeg(3, 0), framed_stream::UNIT_FRAMES, 1))
                .await
                .unwrap();
            replacement.finish().unwrap();
            a.changed().await.unwrap();
            assert_eq!(a.borrow().as_ref().unwrap().header.epoch, 3);
            assert!(stalled.stopped().await.unwrap().is_some());
            let session = loop {
                if let Ok(session) = sessions.try_recv() {
                    break session;
                }
                tokio::task::yield_now().await;
            };
            assert_eq!(session.sender, peer(5).to_string());
            owner.close().await;
        })
        .await
        .unwrap();
    }

    fn power_sample(clock: u8, sampled_ns: u64, age_s: u64) -> power::PowerRecord {
        power::PowerRecord {
            clock: [clock; 16],
            sampled_ns,
            age_ns: age_s * 1_000_000_000,
            undervoltage_now: power::Flag::No,
            undervoltage_since_boot: power::Flag::Yes,
            battery: power::Level::Unknown,
            charging: power::Flag::Unknown,
        }
    }

    fn power_of(intake: &OrganIntake, sender: EndpointId, now: Instant) -> PowerState {
        intake
            .powers(now)
            .into_iter()
            .find_map(|(known, state)| (known == sender).then_some(state))
            .expect("a configured sender")
    }

    fn power_watch(intake: &OrganIntake, sender: EndpointId) -> watch::Receiver<Option<Received>> {
        intake.senders[&sender].power.latest.subscribe()
    }

    fn power_bytes(records: &[power::PowerRecord]) -> Vec<u8> {
        power_stream_of(records.iter().map(|r| power::encode(r).to_vec()))
    }

    fn power_stream_of(records: impl IntoIterator<Item = Vec<u8>>) -> Vec<u8> {
        let mut out = b"sense-live soma-power\n".to_vec();
        let mut writer = FramedWriter::open(Vec::new(), power::CONTENT_TYPE, power::UNIT).unwrap();
        for record in records {
            writer.record(&record, 1).unwrap();
        }
        out.extend(writer.finish(EndStatus::Complete).unwrap());
        out
    }

    /// Per sender: Unknown before any record, then Current, then Stale by the
    /// sender's age at send plus local time since receipt. A later session
    /// that replays the same sample (with a smaller claimed age) refreshes
    /// nothing; a newer sample, or a restarted body's first, does.
    #[test]
    fn power_is_unknown_then_current_and_a_replay_never_refreshes_it() {
        use std::time::Duration;
        let (mic, sessions) = mpsc::channel();
        let intake = OrganIntake::new(vec![peer(6)], Some((peer(5), mic))).unwrap();
        let soon = |s| Instant::now() + Duration::from_secs(s);
        assert_eq!(power_of(&intake, peer(5), soon(0)), PowerState::Unknown);
        assert!(
            intake
                .powers(soon(0))
                .iter()
                .all(|(sender, _)| *sender != peer(7))
        );
        let camera = intake.camera_watch(peer(5)).unwrap();
        let mut watch = power_watch(&intake, peer(5));

        read_session(
            &power_bytes(&[power_sample(1, 100, 9)])[..],
            peer(5),
            1,
            &intake,
            cancel(),
        )
        .unwrap();
        assert!(watch.has_changed().unwrap());
        watch.borrow_and_update();
        let state = power_of(&intake, peer(5), soon(0));
        assert!(matches!(state, PowerState::Current { age, .. } if age >= Duration::from_secs(9)));
        assert_eq!(state.wants_power(), power::Flag::Yes);
        assert!(matches!(
            power_of(&intake, peer(5), soon(2)),
            PowerState::Stale { .. }
        ));
        // The other body knows nothing yet.
        assert_eq!(power_of(&intake, peer(6), soon(0)), PowerState::Unknown);

        // A reconnect replays the same sample, claiming it is fresh.
        read_session(
            &power_bytes(&[power_sample(1, 100, 0)])[..],
            peer(5),
            2,
            &intake,
            cancel(),
        )
        .unwrap();
        assert!(!watch.has_changed().unwrap());
        assert!(matches!(
            power_of(&intake, peer(5), soon(2)),
            PowerState::Stale { .. }
        ));
        // A newer sample, then a restarted body's first, do count.
        read_session(
            &power_bytes(&[power_sample(1, 101, 0)])[..],
            peer(5),
            3,
            &intake,
            cancel(),
        )
        .unwrap();
        assert!(matches!(
            power_of(&intake, peer(5), soon(2)),
            PowerState::Current { .. }
        ));
        read_session(
            &power_bytes(&[power_sample(2, 1, 0)])[..],
            peer(5),
            4,
            &intake,
            cancel(),
        )
        .unwrap();
        let PowerState::Current { record, .. } = power_of(&intake, peer(5), soon(0)) else {
            panic!("expected current");
        };
        assert_eq!(record.clock, [2; 16]);
        let report = intake.power_report(soon(0));
        assert_eq!(report.len(), 2);
        let body = report
            .iter()
            .find(|r| r["sender"] == peer(5).to_string())
            .unwrap();
        assert_eq!(body["state"], "current");
        assert_eq!(body["wants_power"], "yes");
        assert_eq!(body["battery"], "unknown");
        let other = report
            .iter()
            .find(|r| r["sender"] == peer(6).to_string())
            .unwrap();
        assert_eq!(
            (&other["state"], &other["wants_power"]),
            (&"unknown".into(), &"unknown".into())
        );
        // Power touches neither the camera nor the microphone.
        assert!(!camera.has_changed().unwrap());
        assert!(sessions.try_recv().is_err());
    }

    /// A cancelled power stream's queued record, and a late hello, are refused
    /// once a newer power session is current.
    #[test]
    fn a_replaced_power_session_cannot_publish() {
        let intake = OrganIntake::new(vec![peer(5)], None).unwrap();
        let (old, cancelled) = watch::channel(false);
        let slot = intake.claim_power(peer(5), 1, old).unwrap();
        read_session(
            &power_bytes(&[power_sample(1, 5, 0)])[..],
            peer(5),
            3,
            &intake,
            cancel(),
        )
        .unwrap();
        assert!(*cancelled.borrow());
        assert!(
            slot.publish(1, |latest| Received::accept(
                latest,
                power_sample(1, 9, 0),
                Instant::now()
            ))
            .is_err()
        );
        assert!(
            read_session(
                &power_bytes(&[power_sample(1, 9, 0)])[..],
                peer(5),
                2,
                &intake,
                cancel()
            )
            .is_err()
        );
        let PowerState::Current { record, .. } = power_of(&intake, peer(5), Instant::now()) else {
            panic!("expected current");
        };
        assert_eq!(record.sampled_ns, 5);
        // A malformed record ends its session loudly and publishes nothing.
        let mut bad = power::encode(&power_sample(1, 50, 0)).to_vec();
        bad[40] = 1;
        let bytes = power_stream_of([bad]);
        assert!(read_session(&bytes[..], peer(5), 4, &intake, cancel()).is_err());
        let PowerState::Current { record, .. } = power_of(&intake, peer(5), Instant::now()) else {
            panic!("expected current");
        };
        assert_eq!(record.sampled_ns, 5);
    }

    /// Inspection reads power through the intake the controller hands over
    /// after the MCP server started: nothing before, the live state after.
    #[test]
    fn inspection_reads_power_through_the_late_intake() {
        let (services, _retries) = super::super::ServiceControl::new(
            Arc::new(Mutex::new(crate::status::Status::default())),
            watch::channel(false).0,
        );
        assert!(services.organ_power().is_empty());
        let intake = OrganIntake::new(vec![peer(5)], None).unwrap();
        assert!(services.organ.set(intake.clone()).is_ok());
        assert_eq!(services.organ_power()[0]["state"], "unknown");
        read_session(
            &power_bytes(&[power_sample(1, 5, 0)])[..],
            peer(5),
            1,
            &intake,
            cancel(),
        )
        .unwrap();
        let report = services.organ_power();
        assert_eq!(report[0]["state"], "current");
        assert_eq!(report[0]["undervoltage_since_boot"], "yes");
    }

    /// Over the node's endpoint: a body's power stream reaches its slot, and
    /// the latest stays readable after the stream ends.
    #[tokio::test]
    async fn live_power_reaches_the_owner_and_outlives_its_stream() {
        tokio::time::timeout(std::time::Duration::from_secs(12), async {
            let intake = OrganIntake::new(vec![peer(5)], None).unwrap();
            let owner = bind(9, vec![LIVE_ALPN.to_vec()]).await;
            let (_body, conn) = dial(&intake, &owner, 5).await;
            let mut watch = power_watch(&intake, peer(5));
            let mut stream = conn.open_uni().await.unwrap();
            stream
                .write_all(&power_bytes(&[
                    power_sample(3, 7, 0),
                    power_sample(3, 8, 0),
                ]))
                .await
                .unwrap();
            stream.finish().unwrap();
            while watch
                .borrow_and_update()
                .as_ref()
                .is_none_or(|r| r.record.sampled_ns < 8)
            {
                watch.changed().await.unwrap();
            }
            stream.stopped().await.unwrap();
            let PowerState::Current { record, .. } = power_of(&intake, peer(5), Instant::now())
            else {
                panic!("expected current");
            };
            assert_eq!((record.clock, record.sampled_ns), ([3; 16], 8));
            owner.close().await;
        })
        .await
        .unwrap();
    }

    /// An owner endpoint serving the intake, and a body (the configured
    /// robot key) connected to it; returns the body's side once the intake
    /// knows it.
    async fn connected_body(intake: &OrganIntake) -> (iroh::Endpoint, iroh::Endpoint, Connection) {
        let owner = bind(9, vec![LIVE_ALPN.to_vec()]).await;
        let (body, connection) = dial(intake, &owner, 5).await;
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
