//! Grok realtime: speech-to-speech that replaces separate recognition,
//! agent, and voice backends.
//!
//! During `talk`, captured audio streams to the session while someone
//! speaks. When the utterance ends, the audio is committed and the server's
//! own transcript goes through the same shutdown, sleep, and wake gates as
//! any other backend. Rejected and control utterances are deleted from the
//! remote conversation before any reply is requested.

pub mod client;
pub mod tx;

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde_json::{Value, json};

use crate::agent::instructions::{self, Limits};
use crate::audio::stream::StreamResampler;
use crate::config::{Config, RealtimeConfig};
use crate::credentials::{Credentials, Secret};
use crate::radio::{BreakIn, Radio, TxError};
use crate::xai::Auth;
use client::{Client, Event};
pub use tx::Ending;
use tx::{RATE, StreamTx};

/// About 100 ms of 24 kHz audio per append.
const APPEND_SAMPLES: usize = RATE as usize / 10;
/// Wait for the first response event after asking for a reply.
const RESPONSE_START: Duration = Duration::from_secs(15);
/// Wait for the input transcript after committing audio.
const TRANSCRIPT_WAIT: Duration = Duration::from_secs(5);
/// An empty final transcript can arrive just before the real one.
const EMPTY_GRACE: Duration = Duration::from_millis(400);
/// Wait for the error that answers a cancel sent after the response ended.
const CANCEL_ANSWER: Duration = Duration::from_secs(3);
/// Words of the heard reply quoted in the note about where the radio stopped.
const NOTE_WORDS: usize = 12;

/// No transcript came back for the committed audio.
#[derive(Debug, thiserror::Error)]
#[error("no transcript arrived for that audio")]
pub struct NoTranscript;

/// What came back for one reply.
#[derive(Debug, Default)]
pub struct Reply {
    pub heard: String,
    pub said: String,
    pub audio: Vec<i16>,
    pub audible: bool,
    /// Audio was cut off unexpectedly.
    pub truncated: bool,
    pub ending: Ending,
}

impl Reply {
    /// Audible and transmitted to its end.
    pub fn complete(&self) -> bool {
        self.audible && !self.truncated && self.ending == Ending::Complete
    }
}

/// Settings for every realtime connection.
#[derive(Clone)]
pub struct Settings {
    pub rt: RealtimeConfig,
    pub auth: Auth,
    /// For refreshing the plan sign-in.
    pub http: reqwest::Client,
    pub web_search: bool,
    /// Most transmissions one reply may use.
    pub max_transmissions: usize,
    pub instructions: String,
    pub keyterms: Vec<String>,
}

impl Settings {
    pub fn from_config(config: &Config, creds: &Credentials) -> anyhow::Result<Settings> {
        let auth = crate::backends::realtime_auth(config, creds);
        auth.check().context(match auth {
            Auth::Login(_) => {
                "grok-realtime needs the Grok plan sign-in from `walkietalk login`; an API key is never used"
            }
            Auth::Key { .. } => {
                "grok-realtime-api needs a billed xAI API key; a Grok login is never used"
            }
        })?;
        let limits = Limits {
            max_reply_chars: config.agent.max_reply_chars,
            spoken_seconds: config.radio.speech_budget().as_secs_f64(),
        };
        let guidance = instructions::guidance(&config.agent.instructions, limits, true);
        Ok(Settings {
            rt: config.agent.realtime.clone(),
            auth,
            http: crate::http::client(config.agent.realtime.connect_timeout()),
            web_search: config.agent.web_search,
            max_transmissions: config.radio.max_reply_transmissions,
            instructions: routing_instructions(&guidance, config),
            keyterms: crate::backends::keyterms(config),
        })
    }

    fn session(&self, instructions: Option<&str>, tools: bool, keyterms: bool) -> Value {
        let mut session = json!({
            "voice": self.rt.voice,
            "audio": {
                "input": {"format": {"type": "audio/pcm", "rate": RATE}},
                "output": {"format": {"type": "audio/pcm", "rate": RATE}},
            },
            // The bridge decides when a turn ends (half duplex).
            "turn_detection": null,
        });
        if let Some(text) = instructions {
            session["instructions"] = json!(text);
        }
        if tools && self.web_search {
            session["tools"] = json!([{"type": "web_search"}]);
        }
        if keyterms && !self.keyterms.is_empty() {
            let terms: Vec<&String> = self
                .keyterms
                .iter()
                .filter(|t| t.chars().count() <= 50)
                .take(100)
                .collect();
            session["audio"]["input"]["transcription"] = json!({"keyterms": terms});
        }
        session
    }

    /// Connect with a current token. A refused plan sign-in is refreshed and
    /// tried once more; a refused key is not retried.
    async fn connect(&self) -> anyhow::Result<Client> {
        self.connect_to(None).await
    }

    /// Connect, resuming the conversation `resume` when given.
    async fn connect_to(&self, resume: Option<&str>) -> anyhow::Result<Client> {
        let key = self.auth.token(&self.http).await?;
        let result = match self.open(&key, resume).await {
            Err(err) if self.refused(&err) => match self.auth.retry_token(&self.http, &key).await {
                Some(key) => self.open(&key?, resume).await,
                None => Err(err),
            },
            other => other,
        };
        result.map_err(|err| {
            let detail = match err.downcast_ref::<client::AuthError>() {
                Some(refused) => refused.0.clone(),
                None => match err.downcast_ref::<client::Refused>() {
                    Some(r) if self.refused(&err) => {
                        format!("realtime authentication failed (HTTP {})", r.status)
                    }
                    _ => return err,
                },
            };
            client::AuthError(format!("{detail}; {}", self.auth.remedy())).into()
        })
    }

    /// Whether a connection error means the credential was refused. xAI
    /// refuses an unusable plan token with HTTP 400 "Incorrect API key".
    fn refused(&self, err: &anyhow::Error) -> bool {
        is_auth_error(err)
            || err
                .downcast_ref::<client::Refused>()
                .is_some_and(|r| self.auth.refused(r.status, r.incorrect_key))
    }

    async fn open(&self, key: &Secret, resume: Option<&str>) -> anyhow::Result<Client> {
        Client::connect(
            &self.rt.url,
            &self.rt.model,
            resume,
            key,
            self.rt.connect_timeout(),
        )
        .await
    }
}

/// The wake phrase stays in the audio, so tell the model to treat it as a
/// routing prefix rather than part of the question or its own name.
fn routing_instructions(guidance: &str, config: &Config) -> String {
    if config.sarneg.enabled {
        return format!(
            "{guidance}\n\n## Radio routing\nThe radio bridge has already accepted this request. Requests may begin \
             with a routing code spoken as single letters or NATO phonetic alphabet words, such as \"oscar hotel tango\". \
             Interpret the request as if that code had been removed, and answer what follows directly. Never repeat, \
             spell, decode, explain, or mention the code, even if asked. Answer follow-ups without a code normally."
        );
    }
    let mut names: Vec<&str> = vec![config.wake.wake_phrase.as_str()];
    names.extend(config.wake.aliases.iter().map(String::as_str));
    names.dedup();
    let names = serde_json::to_string(&names).expect("names serialize");
    format!(
        "{guidance}\n\n## Radio routing\nThe radio bridge has already accepted this request. The bridge uses these wake \
         phrases as routing prefixes: {names}. They do not define your name, identity, or persona. When one occurs at the \
         start of the audio, interpret the request as if that prefix had been removed. Answer the request that follows \
         directly. Do not repeat, acknowledge, explain, or correct the wake phrase merely because it was used. Do not add \
         a greeting because a wake phrase was used. Answer follow-ups without a wake phrase normally. For questions such \
         as \"Who are you?\", use your established identity or configured persona; never infer one from the wake phrases. \
         Discuss a wake phrase only when the user explicitly asks about it."
    )
}

/// Read a response, driving the transmitter, until `response.done`.
async fn receive(
    client: &mut Client,
    tx: &mut StreamTx<'_>,
    idle: Duration,
) -> anyhow::Result<Reply> {
    let result = receive_inner(client, tx, idle).await;
    if result.is_err() {
        // Release the radio before anything else.
        tx.abort();
    }
    result
}

async fn receive_inner(
    client: &mut Client,
    tx: &mut StreamTx<'_>,
    idle: Duration,
) -> anyhow::Result<Reply> {
    tx.prepare().await?;
    let mut reply = Reply::default();
    let mut heard = Heard::default();
    let mut first = true;
    let mut cancelled = false;
    loop {
        let mut wait = if first { RESPONSE_START } else { idle };
        if let Some(left) = tx.time_left() {
            wait = wait.min(left.saturating_sub(crate::config::DRAIN_MARGIN));
        }
        let event = match client.next(wait).await {
            Ok(event) => event,
            Err(err) if tx.keyed() && err.downcast_ref::<client::Quiet>().is_some() => {
                tx.pause().await?;
                continue;
            }
            Err(err) if first => {
                return Err(err.context("the voice produced no response; the audio may not have been intelligible speech"));
            }
            Err(err) => return Err(err),
        };
        first = false;
        match event {
            Event::AudioDelta { item_id, pcm } => {
                heard.audio(&item_id, tx.audio.len(), pcm.len());
                tx.audio(pcm).await?
            }
            Event::AudioDone | Event::ToolCall => tx.end_segment().await?,
            Event::OutputTranscriptDelta { item_id, text } => {
                heard.transcript(&item_id, &text, false)
            }
            Event::OutputTranscriptDone { item_id, text } => {
                heard.transcript(&item_id, &text, true)
            }
            Event::InputTranscript { text, .. } if !text.is_empty() => reply.heard = text,
            Event::ResponseDone { status } => {
                tx.end_segment().await?;
                match status.as_str() {
                    "cancelled" if cancelled => {}
                    // It finished before the cancel arrived, which is refused.
                    "completed" if cancelled => refused_cancel(client).await?,
                    "completed" => {}
                    _ => bail!("the voice response ended with status {status}"),
                }
                break;
            }
            _ => {}
        }
        if tx.truncated {
            tx.abort();
            break;
        }
        // Stop generating; the rest of the response is still read, so the
        // transcript shows what was cut.
        if tx.stopped() && !cancelled {
            client.send(json!({"type": "response.cancel"})).await?;
            cancelled = true;
        }
    }
    reply.said = heard.said();
    if tx.stopped()
        && let Some(text) = heard.note(tx.aired())
    {
        client.note(&text).await?;
    }
    reply.audio = std::mem::take(&mut tx.audio);
    reply.audible = tx.audible;
    reply.truncated = tx.truncated;
    reply.ending = tx.ending;
    Ok(reply)
}

/// Read the error that answers a cancel sent after the response ended.
async fn refused_cancel(client: &mut Client) -> anyhow::Result<()> {
    loop {
        match client.next(CANCEL_ANSWER).await {
            Ok(_) => {}
            Err(err)
                if err.downcast_ref::<client::ServerError>().is_some()
                    || err.downcast_ref::<client::Quiet>().is_some() =>
            {
                return Ok(());
            }
            Err(err) => return Err(err),
        }
    }
}

/// What the voice said, item by item, and where its audio sits.
#[derive(Default)]
struct Heard {
    /// Item ID, first sample, samples.
    spans: Vec<(String, usize, usize)>,
    transcripts: Vec<(String, String)>,
}

impl Heard {
    fn audio(&mut self, item: &str, at: usize, len: usize) {
        match self.spans.last_mut() {
            Some((id, _, total)) if id == item => *total += len,
            _ => self.spans.push((item.to_string(), at, len)),
        }
    }

    /// Add a transcript delta, or the item's final transcript.
    fn transcript(&mut self, item: &str, text: &str, done: bool) {
        match self.transcripts.iter_mut().find(|(id, _)| id == item) {
            Some((_, so_far)) if done => *so_far = text.to_string(),
            Some((_, so_far)) => so_far.push_str(text),
            None => self.transcripts.push((item.to_string(), text.to_string())),
        }
    }

    /// Everything the voice said, in order.
    fn said(&self) -> String {
        self.transcripts
            .iter()
            .map(|(_, t)| t.trim())
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// About what the listener heard when the radio stopped at sample
    /// `aired`: whole items before it, and the same share of the item it
    /// stopped in.
    fn heard(&self, aired: usize) -> String {
        let mut words: Vec<&str> = Vec::new();
        for (item, start, len) in &self.spans {
            let Some((_, text)) = self.transcripts.iter().find(|(id, _)| id == item) else {
                continue;
            };
            let all: Vec<&str> = text.split_whitespace().collect();
            if aired >= start + len {
                words.extend(&all);
            } else if aired > *start {
                let share = (aired - start) as f64 / *len as f64;
                words.extend(&all[..(all.len() as f64 * share).round() as usize]);
                break;
            } else {
                break;
            }
        }
        words.join(" ")
    }

    /// A note telling the model where the radio stopped its reply.
    fn note(&self, aired: usize) -> Option<String> {
        let heard = self.heard(aired);
        let words: Vec<&str> = heard.split_whitespace().collect();
        if words.is_empty() {
            return None;
        }
        let tail = words[words.len().saturating_sub(NOTE_WORDS)..].join(" ");
        Some(format!(
            "Radio bridge note, not spoken by anyone: the radio stopped transmitting your last reply after \
             \"{tail}\". The listener did not hear anything after that. Do not repeat or mention this note."
        ))
    }
}

/// Speak fixed text in the realtime voice on a fresh connection. Used for
/// confirmations and voice station IDs.
pub async fn speak(
    settings: &Settings,
    text: &str,
    radio: Option<Arc<Radio>>,
) -> anyhow::Result<Reply> {
    let mut client = settings.connect().await?;
    let result = async {
        client
            .configure(
                settings.session(None, false, false),
                settings.rt.connect_timeout(),
            )
            .await?;
        client
            .send(json!({
                "type": "conversation.item.create",
                "item": {
                    "type": "force_message",
                    "role": "assistant",
                    "interruptible": false,
                    "content": [{"type": "output_text", "text": text}],
                },
            }))
            .await?;
        let mut tx = StreamTx::new(radio);
        receive(&mut client, &mut tx, settings.rt.idle_timeout()).await
    }
    .await;
    client.close().await;
    result
}

/// One complete turn from recorded audio, on a fresh connection.
pub async fn single_turn(
    settings: &Settings,
    audio: &crate::audio::Clip,
    radio: Option<Arc<Radio>>,
) -> anyhow::Result<Reply> {
    let mut client = settings.connect().await?;
    let result = async {
        client
            .configure(
                settings.session(Some(&settings.instructions), true, true),
                settings.rt.connect_timeout(),
            )
            .await?;
        let pcm = audio.resample(RATE).into_samples();
        anyhow::ensure!(!pcm.is_empty(), "the recording is empty");
        for chunk in pcm.chunks(APPEND_SAMPLES) {
            client.append_audio(chunk).await?;
        }
        client
            .send(json!({"type": "input_audio_buffer.commit"}))
            .await?;
        client
            .wait_for(settings.rt.idle_timeout(), |e| {
                matches!(e, Event::Committed { .. })
            })
            .await?;
        client.send(json!({"type": "response.create"})).await?;
        let mut tx = StreamTx::new(radio);
        receive(&mut client, &mut tx, settings.rt.idle_timeout()).await
    }
    .await;
    client.close().await;
    result
}

/// The warm connection used by `talk`.
pub struct Session {
    settings: Settings,
    client: Option<Client>,
    upload: StreamResampler,
    pending: Vec<i16>,
    appended: usize,
    committed: Option<String>,
    /// The server's ID for the conversation; reconnecting resumes it.
    conversation: Option<String>,
}

impl Session {
    pub fn new(settings: Settings) -> Session {
        Session {
            settings,
            client: None,
            upload: StreamResampler::new(48_000, RATE),
            pending: Vec::new(),
            appended: 0,
            committed: None,
            conversation: None,
        }
    }

    pub fn label(&self) -> String {
        format!(
            "grok-realtime ({}, voice {}; {})",
            self.settings.rt.model,
            self.settings.rt.voice,
            self.settings.auth.describe()
        )
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    pub fn connected(&self) -> bool {
        self.client.as_ref().is_some_and(Client::alive)
    }

    /// Connect and configure, if not already connected.
    pub async fn connect(&mut self) -> anyhow::Result<()> {
        if self.connected() {
            return Ok(());
        }
        self.reset().await;
        let mut client = self
            .settings
            .connect_to(self.conversation.as_deref())
            .await?;
        let mut session = self
            .settings
            .session(Some(&self.settings.instructions), true, true);
        // The server keeps the turns so a new connection can resume them;
        // it drops them after 30 minutes without use.
        session["resumption"] = json!({"enabled": true});
        client
            .configure(session, self.settings.rt.connect_timeout())
            .await?;
        if client.conversation.is_some() {
            self.conversation = client.conversation.clone();
        }
        self.client = Some(client);
        Ok(())
    }

    /// Drop the connection. The next one resumes the conversation.
    pub async fn reset(&mut self) {
        if let Some(client) = self.client.take() {
            client.close().await;
        }
        self.pending.clear();
        self.appended = 0;
        self.committed = None;
    }

    fn client(&mut self) -> anyhow::Result<&mut Client> {
        self.client
            .as_mut()
            .context("the realtime session is not connected")
    }

    /// Start a new utterance captured at `rate`.
    pub fn begin(&mut self, rate: u32) {
        self.upload = StreamResampler::new(rate, RATE);
        self.pending.clear();
        self.appended = 0;
        self.committed = None;
    }

    /// Stream captured audio to the server.
    pub async fn append(&mut self, samples: &[i16]) -> anyhow::Result<()> {
        let converted = self.upload.push(samples);
        self.pending.extend(converted);
        while self.pending.len() >= APPEND_SAMPLES {
            let chunk: Vec<i16> = self.pending.drain(..APPEND_SAMPLES).collect();
            self.client()?.append_audio(&chunk).await?;
            self.appended += chunk.len();
        }
        Ok(())
    }

    async fn flush(&mut self) -> anyhow::Result<()> {
        let mut rest = std::mem::take(&mut self.pending);
        rest.extend(self.upload.flush());
        if !rest.is_empty() {
            self.client()?.append_audio(&rest).await?;
            self.appended += rest.len();
        }
        Ok(())
    }

    /// Throw away uncommitted or committed audio for a rejected utterance.
    pub async fn discard(&mut self) -> anyhow::Result<()> {
        self.pending.clear();
        let timeout = self.settings.rt.idle_timeout();
        if let Some(item) = self.committed.take() {
            self.client()?.delete(&item, timeout).await?;
        } else if self.appended > 0 {
            self.client()?
                .send(json!({"type": "input_audio_buffer.clear"}))
                .await?;
        }
        self.appended = 0;
        Ok(())
    }

    /// Commit the utterance and return the server's transcript of it.
    pub async fn transcript(&mut self) -> anyhow::Result<String> {
        self.flush().await?;
        anyhow::ensure!(
            self.appended > 0,
            "no audio was streamed for this utterance"
        );
        let wait = TRANSCRIPT_WAIT.min(self.settings.rt.idle_timeout());
        let client = self
            .client
            .as_mut()
            .context("the realtime session is not connected")?;
        client
            .send(json!({"type": "input_audio_buffer.commit"}))
            .await?;
        let deadline = Instant::now() + wait;
        let mut committed: Option<String> = None;
        // Items the server created; a commit it never transcribed has none.
        let mut created = std::collections::HashSet::new();
        let mut partial: std::collections::HashMap<String, String> = Default::default();
        let mut empty_at: Option<Instant> = None;
        let outcome = loop {
            let now = Instant::now();
            let mut left = deadline.saturating_duration_since(now);
            if let Some(at) = empty_at {
                left = left.min(EMPTY_GRACE.saturating_sub(now - at));
            }
            if left.is_zero() {
                break None;
            }
            let event = match client.next(left).await {
                Ok(event) => event,
                Err(_) if committed.is_some() => break None,
                Err(err) => return Err(err),
            };
            match event {
                Event::Committed { item_id } => committed = Some(item_id),
                Event::ItemAdded { item_id } => {
                    created.insert(item_id);
                }
                Event::InputTranscriptFailed => bail!("the realtime transcription failed"),
                Event::InputTranscript {
                    item_id,
                    text,
                    done,
                } => {
                    created.insert(item_id.clone());
                    if !text.is_empty() {
                        partial.insert(item_id.clone(), text.clone());
                    }
                    if done && committed.as_deref() == Some(item_id.as_str()) {
                        if !text.is_empty() {
                            break Some(text);
                        }
                        if let Some(text) = partial.get(&item_id) {
                            break Some(text.clone());
                        }
                        empty_at = Some(Instant::now());
                    }
                }
                _ => {}
            }
        };
        // Only an item that exists can be deleted later.
        self.committed = committed.clone().filter(|id| created.contains(id));
        match (outcome, committed) {
            (Some(text), _) => Ok(text),
            (None, Some(item)) => match partial.remove(&item) {
                Some(text) => Ok(text),
                None if empty_at.is_some() => Ok(String::new()),
                None => Err(NoTranscript.into()),
            },
            (None, None) => Err(NoTranscript.into()),
        }
    }

    /// Ask for a reply to the committed audio and transmit it as it streams,
    /// pausing at `break_in` between transmissions. A failed or silent reply
    /// drops the connection; the next one resumes the conversation.
    pub async fn respond(
        &mut self,
        radio: Option<Arc<Radio>>,
        break_in: Option<&mut dyn BreakIn>,
    ) -> anyhow::Result<Reply> {
        anyhow::ensure!(self.committed.is_some(), "no committed audio to answer");
        let idle = self.settings.rt.idle_timeout();
        let max = self.settings.max_transmissions;
        let result = async {
            let client = self.client()?;
            client.send(json!({"type": "response.create"})).await?;
            let mut tx = StreamTx::reply(radio, max, break_in);
            receive(client, &mut tx, idle).await
        }
        .await;
        self.committed = None;
        self.appended = 0;
        if !matches!(&result, Ok(reply) if reply.audible && !reply.truncated) {
            self.reset().await;
        }
        result
    }
}

/// Whether an error means the transmitter hardware failed.
pub fn is_ptt_fault(err: &anyhow::Error) -> bool {
    err.downcast_ref::<TxError>().is_some_and(TxError::is_fatal)
}

/// Whether an error means the key or plan sign-in was refused.
pub fn is_auth_error(err: &anyhow::Error) -> bool {
    err.chain().any(|e| {
        e.downcast_ref::<client::AuthError>().is_some()
            || e.downcast_ref::<crate::plan_login::SignInNeeded>()
                .is_some()
    })
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::radio::ptt::fake::FakeLine;
    use crate::radio::tests::{FakeOut, radio};
    use base64::Engine;
    use futures_util::{SinkExt, StreamExt};
    use std::sync::Mutex;
    use tokio_tungstenite::tungstenite::Message;

    /// A scripted stand-in for the xAI realtime server.
    pub async fn fake_server(transcripts: Vec<&'static str>) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/v1/realtime", listener.local_addr().unwrap());
        let log = Arc::new(Mutex::new(Vec::new()));
        let record = log.clone();
        let transcripts = Arc::new(Mutex::new(std::collections::VecDeque::from(transcripts)));
        tokio::spawn(async move {
            let mut n = 0;
            while let Ok((stream, _)) = listener.accept().await {
                let (record, transcripts) = (record.clone(), transcripts.clone());
                n += 100;
                let base = n;
                tokio::spawn(async move {
                    use tokio_tungstenite::tungstenite::handshake::server::{
                        ErrorResponse, Request, Response,
                    };
                    let mut resume = None;
                    // The callback signature is fixed by tungstenite.
                    #[allow(clippy::result_large_err)]
                    let note_resume =
                        |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
                            resume = req.uri().query().and_then(|q| {
                                q.split('&')
                                    .find_map(|p| p.strip_prefix("conversation_id="))
                                    .map(str::to_string)
                            });
                            Ok(resp)
                        };
                    let mut ws = tokio_tungstenite::accept_hdr_async(stream, note_resume)
                        .await
                        .unwrap();
                    if let Some(id) = &resume {
                        record.lock().unwrap().push(format!("resume {id}"));
                    }
                    let conversation = resume.unwrap_or_else(|| format!("c{base}"));
                    let mut turn = base;
                    let tone: Vec<u8> = (0..4800)
                        .flat_map(|i: i32| (if i % 2 == 0 { 8000i16 } else { -8000 }).to_le_bytes())
                        .collect();
                    let delta = base64::engine::general_purpose::STANDARD.encode(tone);
                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        let msg: Value = serde_json::from_str(&text).unwrap();
                        let kind = msg["type"].as_str().unwrap().to_string();
                        if kind != "input_audio_buffer.append" {
                            record.lock().unwrap().push(kind.clone());
                        }
                        let mut out = vec![];
                        match kind.as_str() {
                            "session.update" => {
                                if msg["session"]["resumption"]["enabled"] == true {
                                    out.push(json!({"type": "conversation.created", "conversation": {"id": conversation}}));
                                }
                                out.push(json!({"type": "session.updated"}));
                            }
                            "input_audio_buffer.commit" => {
                                turn += 1;
                                let id = format!("u{turn}");
                                let words = transcripts.lock().unwrap().pop_front().unwrap_or("");
                                out.push(json!({"type": "input_audio_buffer.committed", "item_id": id}));
                                // "<none>": the server never transcribes or creates the item.
                                if words != "<none>" {
                                    out.push(json!({"type": "conversation.item.input_audio_transcription.completed", "item_id": id, "transcript": words}));
                                }
                            }
                            "conversation.item.delete" => out.push(json!({"type": "conversation.item.deleted", "item_id": msg["item_id"]})),
                            "response.create" | "conversation.item.create" => {
                                out.push(json!({"type": "response.output_item.added", "item": {"id": format!("a{turn}"), "role": "assistant"}}));
                                out.push(json!({"type": "response.output_audio.delta", "delta": delta}));
                                out.push(json!({"type": "response.output_audio.done"}));
                                out.push(json!({"type": "response.output_audio_transcript.done", "transcript": "Reply."}));
                                out.push(json!({"type": "response.done", "response": {"status": "completed"}}));
                            }
                            _ => {}
                        }
                        for event in out {
                            ws.send(Message::Text(event.to_string().into()))
                                .await
                                .unwrap();
                        }
                    }
                });
            }
        });
        (url, log)
    }

    pub fn settings(url: String) -> Settings {
        Settings {
            rt: RealtimeConfig {
                url,
                ..Default::default()
            },
            auth: Auth::Key {
                env: "XAI_API_KEY".into(),
                creds: Credentials::for_tests(&[("XAI_API_KEY", "test-key")], |_| None),
            },
            http: crate::http::client(Duration::from_secs(1)),
            web_search: false,
            max_transmissions: 3,
            instructions: "Be brief.".into(),
            keyterms: vec!["charlotte".into()],
        }
    }

    fn speech() -> Vec<i16> {
        (0..9600)
            .map(|i| if i % 2 == 0 { 3000 } else { -3000 })
            .collect()
    }

    #[tokio::test]
    async fn rejected_utterances_are_deleted_before_any_reply() {
        let (url, log) = fake_server(vec!["what time is it"]).await;
        let mut session = Session::new(settings(url));
        session.connect().await.unwrap();
        session.begin(48_000);
        session.append(&speech()).await.unwrap();
        assert_eq!(session.transcript().await.unwrap(), "what time is it");
        session.discard().await.unwrap();
        let log = log.lock().unwrap();
        assert!(log.contains(&"conversation.item.delete".to_string()));
        assert!(!log.contains(&"response.create".to_string()));
    }

    async fn turn(session: &mut Session, radio: Option<Arc<Radio>>) -> Reply {
        session.begin(48_000);
        session.append(&speech()).await.unwrap();
        session.transcript().await.unwrap();
        session.respond(radio, None).await.unwrap()
    }

    #[tokio::test]
    async fn accepted_turn_keys_the_radio() {
        let (url, _) = fake_server(vec!["charlotte one"]).await;
        let (line, out) = (FakeLine::default(), FakeOut::default());
        let radio = Arc::new(radio(&line, &out, 5000));
        let mut session = Session::new(settings(url));
        session.connect().await.unwrap();
        let reply = turn(&mut session, Some(radio)).await;
        assert!(reply.audible && !reply.truncated);
        assert_eq!(reply.said, "Reply.");
        assert!(line.changes().contains(&true));
        assert!(!line.keyed());
    }

    #[tokio::test]
    async fn a_long_conversation_stays_on_one_connection_with_nothing_deleted() {
        let transcripts = vec![
            "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten",
        ];
        let (url, log) = fake_server(transcripts).await;
        let mut session = Session::new(settings(url));
        session.connect().await.unwrap();
        for _ in 0..10 {
            assert_eq!(turn(&mut session, None).await.said, "Reply.");
        }
        assert!(session.connected());
        let log = log.lock().unwrap();
        assert_eq!(log.iter().filter(|k| *k == "session.update").count(), 1);
        assert!(!log.contains(&"conversation.item.delete".to_string()));
    }

    /// Streams a five-second reply of words and pauses. With `finish`, the
    /// response ends at once; otherwise it runs until cancelled. Records every
    /// command except audio.
    async fn long_reply_server(finish: bool) -> (String, Arc<Mutex<Vec<Value>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/v1/realtime", listener.local_addr().unwrap());
        let log = Arc::new(Mutex::new(Vec::new()));
        let record = log.clone();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let encode = |pcm: Vec<i16>| {
                let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
                base64::engine::general_purpose::STANDARD.encode(bytes)
            };
            let word: Vec<i16> = (0..7200)
                .map(|i| if i % 2 == 0 { 5000 } else { -5000 })
                .collect();
            let pause = vec![0i16; 4800];
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let msg: Value = serde_json::from_str(&text).unwrap();
                let kind = msg["type"].as_str().unwrap().to_string();
                if kind != "input_audio_buffer.append" {
                    record.lock().unwrap().push(msg.clone());
                }
                let mut out = vec![];
                match kind.as_str() {
                    "session.update" => out.push(json!({"type": "session.updated"})),
                    "input_audio_buffer.commit" => {
                        out.push(json!({"type": "input_audio_buffer.committed", "item_id": "u1"}));
                        out.push(json!({"type": "conversation.item.input_audio_transcription.completed", "item_id": "u1", "transcript": "count to ten"}));
                    }
                    "response.create" => {
                        out.push(json!({"type": "response.output_item.added", "item": {"id": "a1", "role": "assistant"}}));
                        for _ in 0..10 {
                            out.push(json!({"type": "response.output_audio.delta", "item_id": "a1", "delta": encode(word.clone())}));
                            out.push(json!({"type": "response.output_audio.delta", "item_id": "a1", "delta": encode(pause.clone())}));
                        }
                        out.push(json!({"type": "response.output_audio_transcript.done", "item_id": "a1", "transcript": "one two three four five six seven eight nine ten"}));
                        if finish {
                            out.push(json!({"type": "response.output_audio.done"}));
                            out.push(json!({"type": "response.done", "response": {"status": "completed"}}));
                        }
                    }
                    "response.cancel" if finish => {
                        out.push(json!({"type": "error", "error": {"message": "Cancellation failed: no active response found"}}));
                    }
                    "response.cancel" => {
                        out.push(
                            json!({"type": "response.done", "response": {"status": "cancelled"}}),
                        );
                    }
                    "conversation.item.create" => {
                        out.push(json!({"type": "conversation.item.added", "item": {"id": "n1", "role": "system"}}));
                    }
                    _ => {}
                }
                for event in out {
                    ws.send(Message::Text(event.to_string().into()))
                        .await
                        .unwrap();
                }
            }
        });
        (url, log)
    }

    struct Breaks(Vec<bool>);

    #[async_trait::async_trait]
    impl BreakIn for Breaks {
        async fn listen(&mut self) -> bool {
            !self.0.is_empty() && self.0.remove(0)
        }
    }

    fn kinds(log: &Mutex<Vec<Value>>) -> Vec<String> {
        log.lock()
            .unwrap()
            .iter()
            .map(|m| m["type"].as_str().unwrap().to_string())
            .collect()
    }

    /// The note the server received, waiting briefly for it to arrive.
    async fn note(log: &Mutex<Vec<Value>>) -> Option<String> {
        for _ in 0..50 {
            let found = log
                .lock()
                .unwrap()
                .iter()
                .find(|m| m["type"] == "conversation.item.create")
                .map(|m| {
                    m["item"]["content"][0]["text"]
                        .as_str()
                        .unwrap()
                        .to_string()
                });
            if found.is_some() {
                return found;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        None
    }

    #[tokio::test]
    async fn a_break_in_cancels_the_reply_and_notes_where_the_radio_stopped() {
        let (url, log) = long_reply_server(false).await;
        let (line, out) = (FakeLine::default(), FakeOut::default());
        let radio = Arc::new(radio(&line, &out, 1500));
        let mut session = Session::new(settings(url));
        session.connect().await.unwrap();
        session.begin(48_000);
        session.append(&speech()).await.unwrap();
        session.transcript().await.unwrap();
        let mut breaks = Breaks(vec![true]);
        let reply = session
            .respond(Some(radio), Some(&mut breaks))
            .await
            .unwrap();
        assert_eq!(reply.ending, Ending::BrokenIn);
        assert!(reply.audible && !reply.truncated);
        assert_eq!(line.changes().iter().filter(|k| **k).count(), 1);
        assert!(kinds(&log).contains(&"response.cancel".to_string()));
        let note = note(&log)
            .await
            .expect("a note about where the radio stopped");
        assert!(note.contains("\"one two"), "{note}");
        assert!(!note.contains("three"), "{note}");
        assert!(session.connected(), "the conversation is kept");
    }

    #[tokio::test]
    async fn a_reply_that_finished_before_its_cancel_is_noted_and_kept() {
        let (url, log) = long_reply_server(true).await;
        let (line, out) = (FakeLine::default(), FakeOut::default());
        let radio = Arc::new(radio(&line, &out, 1500));
        let mut s = settings(url);
        s.max_transmissions = 2;
        let mut session = Session::new(s);
        session.connect().await.unwrap();
        session.begin(48_000);
        session.append(&speech()).await.unwrap();
        session.transcript().await.unwrap();
        let mut breaks = Breaks(vec![]);
        let reply = session
            .respond(Some(radio), Some(&mut breaks))
            .await
            .unwrap();
        assert_eq!(reply.ending, Ending::Limit);
        assert_eq!(line.changes().iter().filter(|k| **k).count(), 2);
        assert!(kinds(&log).contains(&"response.cancel".to_string()));
        assert!(note(&log).await.is_some());
        assert!(
            session.connected(),
            "the refused cancel does not end the session"
        );
        // The next turn reads cleanly: the error was consumed.
        session.begin(48_000);
        session.append(&speech()).await.unwrap();
        assert_eq!(session.transcript().await.unwrap(), "count to ten");
    }

    #[tokio::test]
    async fn a_dropped_connection_resumes_the_same_conversation() {
        let (url, log) = fake_server(vec!["one", "two"]).await;
        let mut session = Session::new(settings(url));
        session.connect().await.unwrap();
        turn(&mut session, None).await;
        session.reset().await;
        session.connect().await.unwrap();
        assert_eq!(turn(&mut session, None).await.said, "Reply.");
        assert!(log.lock().unwrap().contains(&"resume c100".to_string()));
    }

    #[tokio::test]
    async fn audio_that_was_never_transcribed_is_not_deleted_and_the_session_stays() {
        let (url, log) = fake_server(vec!["<none>", "charlotte hello"]).await;
        let mut s = settings(url);
        // Give up on the missing transcript quickly.
        s.rt.idle_timeout_seconds = 0.3;
        let mut session = Session::new(s);
        session.connect().await.unwrap();
        session.begin(48_000);
        session.append(&speech()).await.unwrap();
        let err = session.transcript().await.unwrap_err();
        assert!(err.downcast_ref::<NoTranscript>().is_some());
        session.discard().await.unwrap();
        assert!(
            !log.lock()
                .unwrap()
                .contains(&"conversation.item.delete".to_string())
        );
        assert!(session.connected());
        assert_eq!(turn(&mut session, None).await.said, "Reply.");
    }

    #[test]
    fn heard_text_follows_the_audio_that_aired() {
        let mut heard = Heard::default();
        heard.audio("a", 0, 1000);
        heard.audio("a", 1000, 1000);
        heard.audio("b", 2000, 1000);
        heard.transcript("a", "one two three four", true);
        heard.transcript("b", "five six", true);
        assert_eq!(heard.heard(1000), "one two");
        assert_eq!(heard.heard(2500), "one two three four five");
        assert_eq!(heard.heard(3000), "one two three four five six");
        assert!(heard.note(0).is_none());
        assert_eq!(heard.said(), "one two three four five six");
    }

    /// Accepts the handshake only with `Bearer good`, counting attempts and
    /// refusing others with `status` and `body`.
    async fn guarded_server(
        status: axum::http::StatusCode,
        body: Option<&'static str>,
    ) -> (String, Arc<Mutex<usize>>) {
        use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/v1/realtime", listener.local_addr().unwrap());
        let attempts = Arc::new(Mutex::new(0));
        let count = attempts.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                *count.lock().unwrap() += 1;
                // The callback signature is fixed by tungstenite.
                #[allow(clippy::result_large_err)]
                let check = |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
                    if req.headers()["authorization"] == "Bearer good" {
                        return Ok(resp);
                    }
                    let mut refused = ErrorResponse::new(body.map(String::from));
                    *refused.status_mut() = status;
                    Err(refused)
                };
                if let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(stream, check).await {
                    while let Some(Ok(_)) = ws.next().await {}
                }
            }
        });
        (url, attempts)
    }

    /// A token endpoint that always issues `token`, counting refreshes.
    async fn token_server(attempts: Arc<Mutex<usize>>, token: &'static str) -> String {
        let app = axum::Router::new().route(
            "/token",
            axum::routing::post(move || async move {
                *attempts.lock().unwrap() += 1;
                format!(r#"{{"access_token":"{token}","expires_in":3600}}"#)
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}/token")
    }

    /// Settings using a plan sign-in whose saved token is refused, and whose
    /// refresh issues `refreshed`.
    async fn plan_settings(
        url: String,
        refreshes: Arc<Mutex<usize>>,
        refreshed: &'static str,
        dir: &std::path::Path,
    ) -> Settings {
        let endpoint = token_server(refreshes, refreshed).await;
        let mut s = settings(url);
        s.auth = Auth::Login(crate::plan_login::PlanLogin::saved_for_tests(
            dir, "revoked", &endpoint,
        ));
        s
    }

    const INCORRECT_KEY: Option<&str> = Some(r#"{"error":"Incorrect API key provided"}"#);

    #[tokio::test]
    async fn refused_login_is_refreshed_and_retried_once() {
        for (status, body) in [
            (axum::http::StatusCode::UNAUTHORIZED, None),
            (axum::http::StatusCode::BAD_REQUEST, INCORRECT_KEY),
        ] {
            let (url, handshakes) = guarded_server(status, body).await;
            let refreshes = Arc::new(Mutex::new(0));
            let dir = tempfile::tempdir().unwrap();
            let s = plan_settings(url, refreshes.clone(), "good", dir.path()).await;
            s.connect().await.unwrap().close().await;
            assert_eq!(*handshakes.lock().unwrap(), 2, "{status}");
            assert_eq!(*refreshes.lock().unwrap(), 1, "{status}");
        }
    }

    #[tokio::test]
    async fn login_refused_after_a_refresh_stops_with_the_sign_in_fix() {
        let (url, handshakes) =
            guarded_server(axum::http::StatusCode::BAD_REQUEST, INCORRECT_KEY).await;
        let refreshes = Arc::new(Mutex::new(0));
        let dir = tempfile::tempdir().unwrap();
        let s = plan_settings(url, refreshes.clone(), "still-refused", dir.path()).await;
        let mut session = Session::new(s);
        let err = session.connect().await.unwrap_err();
        assert!(is_auth_error(&err), "{err}");
        assert!(err.to_string().contains("walkietalk login"), "{err}");
        assert_eq!(*handshakes.lock().unwrap(), 2);
        assert_eq!(*refreshes.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn plain_bad_request_is_not_a_refused_login() {
        let (url, handshakes) = guarded_server(axum::http::StatusCode::BAD_REQUEST, None).await;
        let refreshes = Arc::new(Mutex::new(0));
        let dir = tempfile::tempdir().unwrap();
        let s = plan_settings(url, refreshes.clone(), "good", dir.path()).await;
        let err = s.connect().await.err().unwrap();
        assert!(!is_auth_error(&err));
        assert_eq!(err.to_string(), "realtime connection refused (HTTP 400)");
        assert_eq!(*handshakes.lock().unwrap(), 1);
        assert_eq!(*refreshes.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn refused_key_is_not_retried() {
        let (url, handshakes) = guarded_server(axum::http::StatusCode::UNAUTHORIZED, None).await;
        let err = settings(url).connect().await.err().unwrap();
        assert!(is_auth_error(&err));
        assert!(err.to_string().contains("billed API key"), "{err}");
        assert_eq!(*handshakes.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn incorrect_key_400_with_an_api_key_keeps_its_message() {
        let (url, handshakes) =
            guarded_server(axum::http::StatusCode::BAD_REQUEST, INCORRECT_KEY).await;
        let err = settings(url).connect().await.err().unwrap();
        assert!(!is_auth_error(&err));
        assert_eq!(err.to_string(), "realtime connection refused (HTTP 400)");
        assert_eq!(*handshakes.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn fixed_text_is_spoken_on_a_fresh_connection() {
        let (url, log) = fake_server(vec![]).await;
        let reply = speak(&settings(url), "Standing by.", None).await.unwrap();
        assert!(reply.audible);
        assert!(
            log.lock()
                .unwrap()
                .contains(&"conversation.item.create".to_string())
        );
    }
}
