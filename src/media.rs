//! Permission-gated speech/state bridge for binary packages. No volume protocol:
//! that belongs to the existing station-volume package, not a second YAM copy.
use super::*;
use std::collections::VecDeque;
use std::io::ErrorKind;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex as StdMutex, Weak};

const SPEECH_HUB_CAPACITY: usize = 256;
const SPEECH_HUB_HISTORY: usize = 64;
const SPEECH_POLL_TIMEOUT: Duration = Duration::from_millis(800);

#[derive(Clone)]
struct HubEvent {
    seq: u64,
    speech: Option<serde_json::Value>,
    raw: Option<serde_json::Value>,
    received: Instant,
    connection: u64,
}

struct SpeechHubInner {
    service: &'static str,
    tx: tokio::sync::broadcast::Sender<HubEvent>,
    state: StdMutex<SpeechState>,
    started: AtomicBool,
    stop: AtomicBool,
}

// Subscription boundaries, history and the broadcast tail move atomically.
// The first state belongs to a connection, not to each new listener.
#[derive(Default)]
struct SpeechState {
    phase: Option<String>,
    history: VecDeque<HubEvent>,
    seq: u64,
    connection: u64,
    seen_state: bool,
    last_final: Option<String>,
    partial: bool,
}

impl SpeechHubInner {
    fn state(&self) -> std::sync::MutexGuard<'_, SpeechState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn disconnected(&self) {
        let mut state = self.state();
        state.phase = None;
        state.history.clear();
        state.seen_state = false;
        state.last_final = None;
        state.partial = false;
        state.connection += 1;
    }
}

#[derive(Clone)]
pub(crate) struct SpeechHub {
    inner: Arc<SpeechHubInner>,
}

static GLOBAL_HUB: StdMutex<Option<SpeechHub>> = StdMutex::new(None);

/// Shared aliced connection. The internal /api/alice reader always uses this
/// service, including on Mango where plugin phases come from IOHub.
pub(crate) fn global_hub() -> SpeechHub {
    let mut hub = GLOBAL_HUB.lock().unwrap_or_else(|e| e.into_inner());
    hub.get_or_insert_with(SpeechHub::local).clone()
}

#[cfg(test)]
pub(crate) fn reset_global_hub() {
    let mut hub = GLOBAL_HUB.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(old) = hub.take() {
        old.inner.stop.store(true, Ordering::SeqCst);
    }
    *hub = Some(SpeechHub::local());
}

impl Default for SpeechHub {
    fn default() -> Self {
        global_hub()
    }
}

impl Drop for SpeechHub {
    fn drop(&mut self) {
        if Arc::strong_count(&self.inner) == 1 {
            self.inner.stop.store(true, Ordering::SeqCst);
        }
    }
}

impl SpeechHub {
    pub(super) fn for_model(model: &str) -> Self {
        if model == "mango" {
            // On Street, aliced only publishes EnvironmentMessage. Keep
            // one IOHub connection for all runtime and preview readers.
            Self::new("iohub_clients")
        } else {
            global_hub()
        }
    }

    pub(super) fn service(&self) -> &'static str {
        self.inner.service
    }

    fn local() -> Self {
        Self::new("aliced")
    }

    fn new(service: &'static str) -> Self {
        let (tx, _) = tokio::sync::broadcast::channel(SPEECH_HUB_CAPACITY);
        Self {
            inner: Arc::new(SpeechHubInner {
                service,
                tx,
                state: StdMutex::new(SpeechState::default()),
                started: AtomicBool::new(false),
                stop: AtomicBool::new(false),
            }),
        }
    }

    pub(crate) fn subscribe(&self) -> SpeechSubscription {
        self.subscription(SpeechMode::Runtime)
    }

    pub(crate) fn subscribe_internal(&self) -> SpeechSubscription {
        self.subscription(SpeechMode::Internal)
    }

    fn subscription(&self, mode: SpeechMode) -> SpeechSubscription {
        let (rx, last_seq) = {
            let state = self.inner.state();
            (self.inner.tx.subscribe(), state.seq)
        };
        self.ensure_reader();
        SpeechSubscription {
            rx,
            hub: Arc::clone(&self.inner),
            mode,
            last_seq,
            pending: VecDeque::new(),
        }
    }

    fn ensure_reader(&self) {
        if self.inner.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let hub = Arc::downgrade(&self.inner);
        let spawned = std::thread::Builder::new()
            .name(format!("{}-hub", self.service()))
            .spawn(move || speech_hub_reader(hub));
        if spawned.is_err() {
            self.inner.started.store(false, Ordering::SeqCst);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SpeechMode {
    Runtime,
    Internal,
}

pub(crate) struct SpeechSubscription {
    rx: tokio::sync::broadcast::Receiver<HubEvent>,
    hub: Arc<SpeechHubInner>,
    mode: SpeechMode,
    last_seq: u64,
    pending: VecDeque<HubEvent>,
}

impl SpeechSubscription {
    pub(crate) async fn next(&mut self) -> Result<Option<serde_json::Value>> {
        let deadline = tokio::time::Instant::now() + SPEECH_POLL_TIMEOUT;
        loop {
            while let Some(event) = self.pending.pop_front() {
                if let Some(value) = self.event_for(&event, false) {
                    return Ok(Some(value));
                }
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return Ok(self.phase_snapshot());
            }
            match tokio::time::timeout(left, self.rx.recv()).await {
                Ok(Ok(event)) => {
                    self.last_seq = event.seq;
                    if let Some(value) = self.event_for(&event, false) {
                        return Ok(Some(value));
                    }
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {
                    self.recover_lagged()
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => return Ok(None),
                Err(_) => return Ok(self.phase_snapshot()),
            }
        }
    }

    pub(crate) fn next_blocking(
        &mut self,
        timeout: Duration,
        final_only: bool,
    ) -> Result<Option<serde_json::Value>> {
        let deadline = Instant::now() + timeout;
        loop {
            while let Some(event) = self.pending.pop_front() {
                if let Some(value) = self.event_for(&event, final_only) {
                    return Ok(Some(value));
                }
            }
            match self.rx.try_recv() {
                Ok(event) => {
                    self.last_seq = event.seq;
                    if let Some(value) = self.event_for(&event, final_only) {
                        return Ok(Some(value));
                    }
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {
                    self.recover_lagged()
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Closed) => return Ok(None),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {}
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            std::thread::sleep(left.min(Duration::from_millis(10)));
        }
    }

    fn event_for(&self, event: &HubEvent, final_only: bool) -> Option<serde_json::Value> {
        if event.received.elapsed() > ALICE_STREAM_LEASE
            || event.connection != self.hub.state().connection
        {
            return None;
        }
        match self.mode {
            SpeechMode::Runtime => event.speech.clone(),
            SpeechMode::Internal => {
                let raw = event.raw.clone()?;
                if final_only && raw["final"].as_bool() != Some(true) {
                    return None;
                }
                Some(raw)
            }
        }
    }

    fn recover_lagged(&mut self) {
        // Tokio positions a lagged receiver at the *oldest retained* item.
        // Move to the tail under the publisher lock so the same final cannot
        // arrive once from history and again from the broadcast queue.
        let state = self.hub.state();
        self.rx = self.hub.tx.subscribe();
        self.pending.extend(
            state
                .history
                .iter()
                .filter(|e| e.seq > self.last_seq && e.received.elapsed() <= ALICE_STREAM_LEASE)
                .cloned(),
        );
        self.last_seq = state.seq;
        if self.mode == SpeechMode::Runtime && !state.partial {
            if let Some(phase) = state.phase.as_ref() {
                self.pending.push_back(HubEvent {
                    seq: state.seq,
                    received: Instant::now(),
                    connection: state.connection,
                    speech: Some(Self::snapshot(phase)),
                    raw: None,
                });
            }
        }
    }

    fn phase_snapshot(&self) -> Option<serde_json::Value> {
        let state = self.hub.state();
        if state.partial || self.mode != SpeechMode::Runtime {
            return None;
        }
        state.phase.as_deref().map(Self::snapshot)
    }

    fn snapshot(phase: &str) -> serde_json::Value {
        serde_json::json!({
            "phase": phase,
            "request_id": "",
            "transcript": "",
            "final": false,
            "initial_snapshot": false
        })
    }
}

fn hub_stopped(hub: &Weak<SpeechHubInner>) -> bool {
    match hub.upgrade() {
        Some(hub) => hub.stop.load(Ordering::SeqCst),
        None => true,
    }
}

fn sleep_hub_backoff(hub: &Weak<SpeechHubInner>, backoff: &mut Duration) {
    let until = Instant::now() + *backoff;
    while Instant::now() < until {
        if hub_stopped(hub) {
            return;
        }
        std::thread::sleep(
            Duration::from_millis(50).min(until.saturating_duration_since(Instant::now())),
        );
    }
    *backoff = (*backoff * 2).min(Duration::from_secs(5));
}

fn speech_hub_reader(hub: Weak<SpeechHubInner>) {
    let Some(service) = hub.upgrade().map(|inner| inner.service) else {
        return;
    };
    let mut backoff = Duration::from_millis(250);
    loop {
        if hub_stopped(&hub) {
            return;
        }
        let deadline = Instant::now() + Duration::from_millis(800);
        let stream =
            match ipc_endpoint(service).and_then(|endpoint| connect_ipc(endpoint, deadline)) {
                Ok(Some(stream)) => stream,
                _ => {
                    sleep_hub_backoff(&hub, &mut backoff);
                    continue;
                }
            };
        backoff = Duration::from_millis(250);
        // EOF is a clean read but invalidates the last phase just like a reset.
        read_connection(stream, &hub);
        sleep_hub_backoff(&hub, &mut backoff);
    }
}

fn read_connection(stream: TcpStream, hub: &Weak<SpeechHubInner>) {
    let _ = drain_speech_hub(stream, hub);
    if let Some(hub) = hub.upgrade() {
        hub.disconnected();
    }
}

fn drain_speech_hub(mut stream: TcpStream, hub: &Weak<SpeechHubInner>) -> Result<()> {
    let mut buffered = Vec::new();
    loop {
        if hub_stopped(hub) {
            return Ok(());
        }
        while buffered.len() >= 4 {
            let size = ipc_frame_length(buffered[..4].try_into()?)?;
            if buffered.len() < size + 4 {
                break;
            }
            let frame = buffered[4..size + 4].to_vec();
            buffered.drain(..size + 4);
            publish_speech_frame(hub, &frame);
        }
        if let Some(inner) = hub.upgrade() {
            if inner.service == "iohub_clients" {
                // A partial frame may supersede the last idle phase.
                inner.state().partial = !buffered.is_empty();
            }
        }
        stream.set_read_timeout(Some(Duration::from_millis(250)))?;
        let mut bytes = [0; 4096];
        match stream.read(&mut bytes) {
            Ok(0) => return Ok(()),
            Ok(n) => buffered.extend_from_slice(&bytes[..n]),
            Err(error) if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                if let Some(inner) = hub.upgrade() {
                    inner
                        .state()
                        .history
                        .retain(|e| e.received.elapsed() <= ALICE_STREAM_LEASE);
                }
            }
            Err(error) => return Err(error.into()),
        }
        if buffered.len() > IPC_MAX_FRAME_SIZE + 4 {
            bail!("speech IPC buffer exceeded");
        }
    }
}

fn publish_speech_frame(hub: &Weak<SpeechHubInner>, frame: &[u8]) {
    let Some(hub) = hub.upgrade() else {
        return;
    };
    let iohub = hub.service == "iohub_clients";
    let (mut speech, raw) = if iohub {
        (iohub_speech(frame).ok().flatten(), None)
    } else {
        (
            speech_event(frame).ok().flatten(),
            decode_ipc_event("aliced", frame).ok().flatten(),
        )
    };
    if speech.is_none() && raw.is_none() {
        return;
    }
    let mut state = hub.state();
    if let Some(event) = &mut speech {
        if iohub {
            state.observe_snapshot(event);
        } else {
            let is_state = event["phase"] != "recognition";
            event["initial_snapshot"] = serde_json::json!(is_state && !state.seen_state);
            if is_state {
                state.seen_state = true;
                state.phase = event["phase"].as_str().map(str::to_owned);
            }
        }
    }
    let final_event = raw.as_ref().and_then(|e| e["final"].as_bool()) == Some(true)
        || speech.as_ref().and_then(|e| e["final"].as_bool()) == Some(true);
    state.seq += 1;
    let event = HubEvent {
        seq: state.seq,
        received: Instant::now(),
        connection: state.connection,
        speech,
        raw,
    };
    if final_event {
        state.history.push_back(event.clone());
        while state.history.len() > SPEECH_HUB_HISTORY {
            state.history.pop_front();
        }
    }
    let _ = hub.tx.send(event);
}

impl SpeechState {
    // IOHub can repeat the entire SDK state on unrelated updates. A client
    // joining mid-dialog must not execute a retained command, even when
    // the same final result is repeated after the first snapshot.
    fn observe_snapshot(&mut self, event: &mut serde_json::Value) {
        let phase = event["phase"].as_str().unwrap_or("unknown");
        let idle = phase == "idle";
        self.phase = Some(phase.to_owned());
        let initial = !self.seen_state;
        let id = event["request_id"].as_str().unwrap_or_default();
        let repeated = event["final"] == true && self.last_final.as_deref() == Some(id);
        if idle {
            self.seen_state = true;
            self.last_final = None;
        } else if !initial && event["final"] == true && !repeated {
            self.last_final = Some(id.to_owned());
        }
        if initial || idle || repeated || phase == "unknown" {
            event["transcript"] = serde_json::json!("");
            event["final"] = serde_json::json!(false);
        }
        event["initial_snapshot"] = serde_json::json!(initial);
    }
}

// quasar-protos: QuasarMessage.TYPE_IO_EVENT -> IOEvent.sdk_state ->
// SDKState.alice_state. Discard all other SDK fields before decoding.
fn iohub_speech(frame: &[u8]) -> Result<Option<serde_json::Value>> {
    let message = normalize_ipc_message(frame)?;
    let Some(event) = nested_field(&message, 85)? else {
        return Ok(None);
    };
    let Some(sdk) = nested_field(&event, 34)? else {
        return Ok(None);
    };
    let Some(state) = nested_field(&sdk, 2)? else {
        return Ok(None);
    };
    let mut alice = Vec::new();
    push_bytes(&mut alice, 3, &state);
    speech_event(&alice)
}

fn speech_event(frame: &[u8]) -> Result<Option<serde_json::Value>> {
    let frame = normalize_ipc_message(frame)?;
    // Local command spotters do not emit AliceState. They send a separate
    // CommandSpotterCapability remoting event, already decoded by the
    // gateway's common aliced decoder.
    if let Some(event) = decode_ipc_event("aliced", &frame)? {
        if event["source"].as_str() == Some("command") {
            return Ok(Some(serde_json::json!({
                "phase": "recognition",
                "request_id": "",
                "transcript": event["transcript"].as_str().unwrap_or_default(),
                "final": true,
                "source": "command"
            })));
        }
    }
    let Some(state) = nested_field(&frame, 3)? else {
        return Ok(None);
    };
    // Existing public schema, not a guessed mapping:
    // v3rt3p/quasar-protos/yandex_io/protos/alice_state.proto, State field1.
    let phase = match varint_field(&state, 1)? {
        Some(0) => "idle",
        Some(1) => "listening",
        Some(2) => "speaking",
        Some(3) => "busy",
        Some(5) => "shazam",
        Some(6) => "unknown",
        Some(_) => "unknown",
        None => "recognition",
    };
    let request_id = text_field(&state, 7)?.unwrap_or_default();
    let (transcript, final_result) = match nested_field(&state, 15)? {
        Some(asr) => (
            text_field(&asr, 1)?.unwrap_or_default(),
            varint_field(&asr, 2)? == Some(1),
        ),
        None => (String::new(), false),
    };
    if transcript.len() > 4096 {
        bail!("speech transcript exceeds limit");
    }
    // Do not expose response text, cards, account info or arbitrary raw frames.
    Ok(Some(
        serde_json::json!({"phase":phase,"request_id":request_id,
        "transcript":transcript,"final":final_result}),
    ))
}

pub async fn capabilities(
    State(a): State<App>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    runtime_permission(&a, &id, &headers, "exec").await?;
    let manifest = a.plugins.lock().await.manifest(&id)?;
    let has = |name: &str| manifest.permissions.iter().any(|p| p == name);
    let led_count = a.led.settings.lock().await.count;
    let play_pause =
        has("input.play_pause") && play_pause::available(&id, &a.device.lock().await.model);
    Ok(Json(
        serde_json::json!({"version":1,"speech":has("ipc.speech"),
        "commands":has("commands"),"led":has("led"),"led_count":led_count,
        "native_player":has("media.native") && native_player::available(),
        "play_pause_filtered":play_pause,"play_pause_button":play_pause,
        "alice_button":has("input.alice") && alice_input::available()}),
    ))
}
pub async fn speech(
    State(a): State<App>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Option<serde_json::Value>>, ApiError> {
    runtime_permission(&a, &id, &headers, "ipc.speech").await?;
    let token = runtime_token(&headers)?.to_owned();
    let subscription = {
        let mut readers = a.speech_readers.lock().await;
        let entry = readers.entry(id.clone()).or_insert_with(|| {
            (
                token.clone(),
                Arc::new(Mutex::new(a.speech_hub.subscribe())),
            )
        });
        if entry.0 != token {
            *entry = (
                token.clone(),
                Arc::new(Mutex::new(a.speech_hub.subscribe())),
            );
        }
        entry.1.clone()
    };
    let event = {
        let mut guard = subscription
            .try_lock()
            .map_err(|_| anyhow!("speech poll already in flight"))?;
        guard.next().await
    };
    // Stop/token rotation may have happened while the blocking poll was running.
    // An old request must not return speech or mutate a new invocation's claim.
    runtime_permission(&a, &id, &headers, "ipc.speech").await?;
    let event = match event {
        Ok(event) => event,
        Err(error) => {
            a.speech_claims.lock().await.remove(&id);
            return Err(ApiError(error));
        }
    };
    if let Some(ref event) = event {
        let mut claims = a.speech_claims.lock().await;
        let request = event["request_id"].as_str().unwrap_or("");
        if claims.get(&id).is_some_and(|old| old.0 != token) {
            claims.remove(&id);
        }
        if !request.is_empty()
            && (event["initial_snapshot"] == true
                || !claims.get(&id).is_some_and(|old| old.1 == request))
        {
            claims.insert(
                id.clone(),
                (
                    token.clone(),
                    request.to_owned(),
                    String::new(),
                    Instant::now(),
                    event["initial_snapshot"] == true,
                ),
            );
        }
        if let Some(old) = claims.get_mut(&id) {
            if matches!(event["phase"].as_str(), Some("idle" | "unknown")) {
                old.4 = true;
                old.2.clear();
            } else if event["final"] == true && old.1 == request && !old.4 && old.2.is_empty() {
                old.2 = event["transcript"].as_str().unwrap_or("").to_owned();
                old.3 = Instant::now();
            }
        }
    }
    Ok(Json(event))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Claim {
    request_id: String,
}
pub async fn cancel_command(
    State(a): State<App>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(claim): Json<Claim>,
) -> Result<StatusCode, ApiError> {
    runtime_permission(&a, &id, &headers, "commands").await?;
    runtime_permission(&a, &id, &headers, "ipc.speech").await?;
    let policy = a.plugins.lock().await.manifest(&id)?.commands.phrases;
    let observed = {
        let mut claims = a.speech_claims.lock().await;
        let record = claims.get_mut(&id).context("no unclaimed final speech")?;
        let observed = record.clone();
        record.4 = true;
        record.2.clear();
        observed
    };
    let token = runtime_token(&headers)?;
    if observed.4
        || observed.0 != token
        || observed.1 != claim.request_id
        || observed.3.elapsed() > Duration::from_millis(1500)
        || !policy
            .iter()
            .any(|phrase| command_matches(phrase, &observed.2))
    {
        return Err(ApiError(anyhow!("speech claim expired or not declared")));
    }
    // Reuse Luna's fixed CANCEL_DIALOG implementation, not arbitrary raw IPC.
    task::spawn_blocking(cancel_alice_dialog).await??;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn io_frame(phase: u8, envelope: bool, final_asr: bool) -> Vec<u8> {
        let mut state = vec![8, phase];
        push_bytes(&mut state, 14, b"private reply");
        if final_asr {
            push_bytes(&mut state, 7, b"request-1");
            let mut asr = vec![16, 1];
            push_bytes(&mut asr, 1, b"next");
            push_bytes(&mut state, 15, &asr);
        }
        let mut sdk = Vec::new();
        push_bytes(&mut sdk, 2, &state);
        push_bytes(&mut sdk, 14, b"private sdk data");
        let mut io = Vec::new();
        push_bytes(&mut io, 34, &sdk);
        let mut msg = Vec::new();
        if envelope {
            push_bytes(&mut msg, 252, &io);
            push_varint(&mut msg, 253 << 3);
            push_varint(&mut msg, 85);
        } else {
            push_bytes(&mut msg, 85, &io);
        }
        msg
    }

    #[test]
    fn mango_iohub_filters_envelope_and_private_fields() {
        assert_eq!(SpeechHub::for_model("mango").service(), "iohub_clients");
        assert_eq!(SpeechHub::for_model("mango-test").service(), "aliced");
        for envelope in [true, false] {
            let frame = io_frame(3, envelope, true);
            let event = iohub_speech(&frame).unwrap().unwrap();
            assert_eq!(event["phase"], "busy");
            assert_eq!(event["request_id"], "request-1");
            assert_eq!(event["transcript"], "next");
            assert_eq!(event["final"], true);
            assert!(!event.to_string().contains("private"));
            assert!(speech_event(&frame).unwrap().is_none());
            assert!(iohub_speech(&frame[..frame.len() - 1]).is_err());
        }
        for kind in [3, 85, 207] {
            let mut msg = Vec::new();
            push_bytes(&mut msg, kind, &[8, 0]);
            assert!(iohub_speech(&msg).unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn mango_stream_keeps_phases_and_rejects_replayed_commands() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let hub = SpeechHub::for_model("mango");
        hub.inner.started.store(true, Ordering::SeqCst);
        let mut reader = hub.subscribe();
        let mut second = hub.subscribe();
        let mut tx = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (stream, _) = listener.accept().unwrap();
        let weak = Arc::downgrade(&hub.inner);
        let task = std::thread::spawn(move || read_connection(stream, &weak));
        let mut unrelated = Vec::new();
        push_bytes(&mut unrelated, 85, &[42, 0]);
        write_ipc_frame(&mut tx, &unrelated).unwrap();
        for (phase, expected, initial, deliver) in [
            (3, "busy", true, false),
            (3, "busy", true, false),
            (0, "idle", true, false),
            (1, "listening", false, false),
            (3, "busy", false, true),
            (3, "busy", false, false),
            (2, "speaking", false, false),
            (0, "idle", false, false),
            (6, "unknown", false, false),
        ] {
            write_ipc_frame(&mut tx, &io_frame(phase, true, phase != 1)).unwrap();
            let event = reader.next().await.unwrap().unwrap();
            assert_eq!(second.next().await.unwrap().unwrap(), event);
            assert_eq!(event["phase"], expected);
            assert_eq!(event["initial_snapshot"], initial);
            assert_eq!(event["final"], deliver);
            assert_eq!(event["transcript"], if deliver { "next" } else { "" });
        }
        write_ipc_frame(&mut tx, &io_frame(0, false, false)).unwrap();
        assert_eq!(reader.next().await.unwrap().unwrap()["phase"], "idle");
        tx.write_all(&[20, 0]).unwrap();
        assert!(reader.next().await.unwrap().is_none());
        drop(tx);
        task.join().unwrap();
        assert!(reader.phase_snapshot().is_none());
        assert!(hub.inner.state().history.is_empty());
        let weak = Arc::downgrade(&hub.inner);
        publish_speech_frame(&weak, &io_frame(3, false, true));
        let event = second.next().await.unwrap().unwrap();
        assert_eq!(event["initial_snapshot"], true);
        assert_eq!(event["final"], false);
    }

    #[tokio::test]
    async fn mango_late_subscriber_cannot_replay_retained_final() {
        let hub = SpeechHub::for_model("mango");
        hub.inner.started.store(true, Ordering::SeqCst);
        let weak = Arc::downgrade(&hub.inner);
        let mut first = hub.subscribe();
        publish_speech_frame(&weak, &io_frame(0, true, false));
        publish_speech_frame(&weak, &io_frame(3, true, true));
        let mut late = hub.subscribe();
        for _ in 0..SPEECH_HUB_CAPACITY + 1 {
            publish_speech_frame(&weak, &io_frame(3, false, true));
        }
        assert_eq!(first.next().await.unwrap().unwrap()["final"], true);
        for reader in [&mut first, &mut late] {
            let snapshot = reader.next().await.unwrap().unwrap();
            assert_eq!(snapshot["phase"], "busy");
            assert_eq!(snapshot["final"], false);
            assert_eq!(snapshot["transcript"], "");
            assert!(reader.pending.is_empty() && reader.rx.is_empty());
        }
        let state = hub.inner.state();
        assert_eq!(state.history.len(), 1);
        assert!(state.history[0].raw.is_none());
    }

    #[test]
    fn schema_states_final_and_private_reply() {
        for (state, phase) in [
            (0, "idle"),
            (1, "listening"),
            (2, "speaking"),
            (3, "busy"),
            (5, "shazam"),
            (6, "unknown"),
            (99, "unknown"),
        ] {
            let mut body = vec![8, state];
            let mut asr = Vec::new();
            push_bytes(&mut asr, 1, "следующий трек".as_bytes());
            asr.extend_from_slice(&[16, 1]);
            push_bytes(&mut body, 15, &asr);
            push_bytes(&mut body, 7, b"request-1");
            push_bytes(&mut body, 14, b"private reply");
            let mut frame = Vec::new();
            push_bytes(&mut frame, 3, &body);
            let event = speech_event(&frame).unwrap().unwrap();
            assert_eq!(event["phase"], phase);
            assert_eq!(event["final"], true);
            assert!(!event.to_string().contains("private reply"));
        }
        assert!(speech_event(&[255]).is_err());
    }

    #[test]
    fn schema_decodes_local_command_spotter() {
        let mut command = Vec::new();
        push_varint(&mut command, 1 << 3);
        push_varint(&mut command, 2);
        push_bytes(&mut command, 3, "громче".as_bytes());
        let mut remoting = Vec::new();
        push_bytes(&mut remoting, 7, b"CommandSpotterCapability");
        push_bytes(&mut remoting, 15, &command);
        let mut frame = Vec::new();
        push_bytes(&mut frame, 210, &remoting);
        let event = speech_event(&frame).unwrap().unwrap();
        assert_eq!(event["source"], "command");
        assert_eq!(event["transcript"], "громче");
        assert_eq!(event["final"], true);
    }
}

// A targeted stock-player operation. The provider broker is deliberately not
// consulted, so selecting AirPlay cannot redirect this pause back to AirPlay.
pub async fn native_pause(
    State(a): State<App>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    native_action(a, id, headers, false).await
}
pub async fn native_release(
    State(a): State<App>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    native_action(a, id, headers, true).await
}
async fn native_action(
    a: App,
    id: String,
    headers: HeaderMap,
    release: bool,
) -> Result<Json<serde_json::Value>, ApiError> {
    runtime_permission(&a, &id, &headers, "exec").await?;
    runtime_permission(&a, &id, &headers, "media.native").await?;
    let token = runtime_token(&headers)?;
    let owner = format!("{}:{:x}", id, Sha256::digest(token.as_bytes()));
    task::spawn_blocking(move || {
        if release {
            native_player::release(owner)
        } else {
            native_player::pause(owner)
        }
    })
    .await??;
    Ok(Json(serde_json::json!({"submitted":true})))
}

#[cfg(test)]
mod speech_hub_tests {
    use super::*;
    use std::net::TcpListener;
    fn frame(phase: u8, final_event: bool) -> Vec<u8> {
        let mut state = vec![8, phase];
        if final_event {
            push_bytes(&mut state, 2, "хватит".as_bytes());
            push_bytes(&mut state, 7, b"test-id");
            let mut asr = vec![16, 1];
            push_bytes(&mut asr, 1, "хватит".as_bytes());
            push_bytes(&mut state, 15, &asr);
        }
        let mut msg = vec![];
        push_bytes(&mut msg, 3, &state);
        msg
    }
    fn send(sock: &mut TcpStream, p: &[u8]) {
        sock.write_all(&(p.len() as i32).to_le_bytes()).unwrap();
        sock.write_all(p).unwrap();
    }
    #[tokio::test]
    async fn clean_eof_invalidates_phase_for_all_listeners() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let h = SpeechHub::local();
        h.inner.started.store(true, Ordering::SeqCst);
        let mut a = h.subscribe();
        let mut m = h.subscribe();
        let mut client = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (stream, _) = l.accept().unwrap();
        let reader = Arc::downgrade(&h.inner);
        let task = std::thread::spawn(move || {
            read_connection(stream, &reader);
        });
        send(&mut client, &frame(2, true));
        let first = a.next().await.unwrap().unwrap();
        let second = m.next().await.unwrap().unwrap();
        assert_eq!(first, second);
        assert_eq!(first["final"], true);
        assert_eq!(first["initial_snapshot"], true);
        drop(client);
        task.join().unwrap();
        assert!(a.phase_snapshot().is_none());
        assert!(m.phase_snapshot().is_none());
    }
    #[tokio::test]
    async fn initial_state_is_marked_once_per_connection() {
        let h = SpeechHub::local();
        h.inner.started.store(true, Ordering::SeqCst);
        let mut a = h.subscribe();
        publish_speech_frame(&Arc::downgrade(&h.inner), &frame(3, true));
        let event = a.next().await.unwrap().unwrap();
        assert_eq!(event["initial_snapshot"], true);
        let mut late = h.subscribe();
        publish_speech_frame(&Arc::downgrade(&h.inner), &frame(2, true));
        assert_eq!(
            late.next().await.unwrap().unwrap()["initial_snapshot"],
            false
        );
        h.inner.disconnected();
        publish_speech_frame(&Arc::downgrade(&h.inner), &frame(3, true));
        assert_eq!(a.next().await.unwrap().unwrap()["initial_snapshot"], true);
    }
    #[tokio::test]
    async fn lag_delivers_a_final_only_once() {
        let h = SpeechHub::local();
        h.inner.started.store(true, Ordering::SeqCst);
        let mut a = h.subscribe();
        for i in 0..260 {
            publish_speech_frame(&Arc::downgrade(&h.inner), &frame(3, i == 259));
        }
        let event = a.next().await.unwrap().unwrap();
        assert_eq!(event["final"], true);
        assert_eq!(event["initial_snapshot"], false);
        let snapshot = a.next().await.unwrap().unwrap();
        assert_eq!(snapshot["final"], false);
        assert_eq!(snapshot["phase"], "busy");
        assert!(a.rx.is_empty());
        assert!(a.pending.is_empty());
    }
    #[tokio::test]
    async fn history_starts_at_subscription() {
        let h = SpeechHub::local();
        h.inner.started.store(true, Ordering::SeqCst);
        let _old = h.subscribe();
        let w = Arc::downgrade(&h.inner);
        publish_speech_frame(&w, &frame(0, false));
        publish_speech_frame(&w, &frame(3, true));
        let mut a = h.subscribe_internal();
        for _ in 0..257 {
            publish_speech_frame(&w, &frame(0, false));
        }
        let got = a.next_blocking(Duration::from_millis(100), true).unwrap();
        assert!(got.is_none());
    }
}
