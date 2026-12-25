//! Permission-gated speech/state bridge for binary packages. No volume protocol:
//! that belongs to the existing station-volume package, not a second YAM copy.
use super::*;
use std::collections::VecDeque;
use std::io::ErrorKind;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex as StdMutex, Weak};

const SPEECH_HUB_CAPACITY: usize = 256;
const SPEECH_HUB_HISTORY: usize = 64;
const SPEECH_POLL_TIMEOUT: Duration = Duration::from_millis(800);

#[derive(Clone)]
struct HubEvent {
    seq: u64,
    speech: Option<serde_json::Value>,
    raw: Option<serde_json::Value>,
    final_event: bool,
}

struct SpeechHubInner {
    tx: tokio::sync::broadcast::Sender<HubEvent>,
    phase: StdMutex<Option<String>>,
    history: StdMutex<VecDeque<HubEvent>>,
    next_seq: AtomicU64,
    started: AtomicBool,
    stop: AtomicBool,
}

#[derive(Clone)]
pub(crate) struct SpeechHub {
    inner: Arc<SpeechHubInner>,
}

static GLOBAL_HUB: StdMutex<Option<SpeechHub>> = StdMutex::new(None);

/// The process-wide hub. Every plugin subscription and the internal
/// /api/alice reader share it so aliced sees exactly one client.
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
    fn local() -> Self {
        let (tx, _) = tokio::sync::broadcast::channel(SPEECH_HUB_CAPACITY);
        Self {
            inner: Arc::new(SpeechHubInner {
                tx,
                phase: StdMutex::new(None),
                history: StdMutex::new(VecDeque::new()),
                next_seq: AtomicU64::new(0),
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
        let rx = self.inner.tx.subscribe();
        self.ensure_reader();
        SpeechSubscription {
            rx,
            hub: Arc::clone(&self.inner),
            mode,
            initial: true,
            last_seq: 0,
            pending: VecDeque::new(),
        }
    }

    fn ensure_reader(&self) {
        if self.inner.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let hub = Arc::downgrade(&self.inner);
        let spawned = std::thread::Builder::new()
            .name("aliced-hub".into())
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
    initial: bool,
    last_seq: u64,
    pending: VecDeque<serde_json::Value>,
}

impl SpeechSubscription {
    pub(crate) async fn next(&mut self) -> Result<Option<serde_json::Value>> {
        let deadline = tokio::time::Instant::now() + SPEECH_POLL_TIMEOUT;
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Ok(Some(self.finish(event)));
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
                    self.recover_lagged(false)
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
            if let Some(event) = self.pending.pop_front() {
                return Ok(Some(event));
            }
            match self.rx.try_recv() {
                Ok(event) => {
                    self.last_seq = event.seq;
                    if let Some(value) = self.event_for(&event, final_only) {
                        return Ok(Some(value));
                    }
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {
                    self.recover_lagged(final_only)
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

    fn finish(&mut self, mut event: serde_json::Value) -> serde_json::Value {
        if self.mode == SpeechMode::Runtime
            && self.initial
            && event.get("initial_snapshot").is_none()
        {
            self.initial = false;
            event["initial_snapshot"] = serde_json::json!(true);
        }
        event
    }

    fn recover_lagged(&mut self, final_only: bool) {
        let missed: Vec<HubEvent> = {
            let history = self.hub.history.lock().unwrap_or_else(|e| e.into_inner());
            history
                .iter()
                .filter(|event| event.seq > self.last_seq && event.final_event)
                .cloned()
                .collect()
        };
        for event in missed {
            self.last_seq = self.last_seq.max(event.seq);
            if let Some(value) = self.event_for(&event, final_only) {
                self.pending.push_back(value);
            }
        }
        if self.mode == SpeechMode::Runtime {
            if let Some(snapshot) = self.phase_snapshot() {
                self.pending.push_back(snapshot);
            }
        }
    }

    fn phase_snapshot(&self) -> Option<serde_json::Value> {
        let phase = self
            .hub
            .phase
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()?;
        Some(serde_json::json!({
            "phase": phase,
            "request_id": "",
            "transcript": "",
            "final": false,
            "initial_snapshot": false
        }))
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
    let mut backoff = Duration::from_millis(250);
    loop {
        if hub_stopped(&hub) {
            return;
        }
        let deadline = Instant::now() + Duration::from_millis(800);
        let stream =
            match ipc_endpoint("aliced").and_then(|endpoint| connect_ipc(endpoint, deadline)) {
                Ok(Some(stream)) => stream,
                _ => {
                    sleep_hub_backoff(&hub, &mut backoff);
                    continue;
                }
            };
        backoff = Duration::from_millis(250);
        if drain_speech_hub(stream, &hub).is_err() {
            if let Some(hub) = hub.upgrade() {
                *hub.phase.lock().unwrap_or_else(|e| e.into_inner()) = None;
            }
        }
        sleep_hub_backoff(&hub, &mut backoff);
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
        stream.set_read_timeout(Some(Duration::from_millis(250)))?;
        let mut bytes = [0; 4096];
        match stream.read(&mut bytes) {
            Ok(0) => return Ok(()),
            Ok(n) => buffered.extend_from_slice(&bytes[..n]),
            Err(error) if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {}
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
    let speech = speech_event(frame).ok().flatten();
    let raw = decode_ipc_event("aliced", frame).ok().flatten();
    if speech.is_none() && raw.is_none() {
        return;
    }
    if let Some(event) = &speech {
        if event["phase"] != "recognition" {
            *hub.phase.lock().unwrap_or_else(|e| e.into_inner()) =
                event["phase"].as_str().map(str::to_owned);
        }
    }
    let final_event = raw.as_ref().and_then(|e| e["final"].as_bool()) == Some(true)
        || speech.as_ref().and_then(|e| e["final"].as_bool()) == Some(true);
    let seq = hub.next_seq.fetch_add(1, Ordering::SeqCst);
    if final_event {
        let mut history = hub.history.lock().unwrap_or_else(|e| e.into_inner());
        history.push_back(HubEvent {
            seq,
            speech: speech.clone(),
            raw: raw.clone(),
            final_event,
        });
        while history.len() > SPEECH_HUB_HISTORY {
            history.pop_front();
        }
    }
    let _ = hub.tx.send(HubEvent {
        seq,
        speech,
        raw,
        final_event,
    });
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
    Ok(Json(
        serde_json::json!({"version":1,"speech":has("ipc.speech"),
        "commands":has("commands"),"led":has("led"),"led_count":led_count,
        "native_player":has("media.native") && native_player::available(),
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
