//! Offline live voice mode: everything that decides something, pure and tested
//! on any OS, plus fakes for tests.
//!
//! The loop records from the microphone until silence (`EndpointDetector`),
//! transcribes the utterance (Vosk on Windows, fake in tests), sends the text
//! through the existing session (`Client::send_text`, same brain connection,
//! dry-run and safety rules), and speaks each `say` line. `Ctrl+Alt+Space`
//! pauses or resumes listening; Esc twice still stops everything.
//!
//! The real Windows parts live in `win::voice` (cpal, Vosk, SAPI) and
//! `win::indicator` (the small on-screen indicator). No network service and
//! no API key: the Vosk model is downloaded once, checked by size and
//! SHA-256 and extracted here, and speech stays on this computer.

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use freefall_client_core::protocol::BrainEvent;
use freefall_client_core::runner;
use freefall_client_core::session::Client;
use freefall_client_core::transport::Transport;
use sha2::{Digest, Sha256};

/// Sample rate of the audio sent to Vosk: 16 kHz mono, 16-bit signed.
pub const SAMPLE_RATE: u32 = 16_000;
/// One analysis frame: 20 ms.
pub const FRAME_MS: usize = 20;
pub const FRAME_SAMPLES: usize = (SAMPLE_RATE as usize * FRAME_MS) / 1000;
/// RMS above this counts as speech (normalized f32 samples).
pub const VAD_RMS: f32 = 0.02;
/// Audio kept from before the first speech frame: 200 ms.
pub const VAD_PREROLL_FRAMES: usize = 10;
/// Trailing silence that ends an utterance: 800 ms.
pub const VAD_SILENCE_FRAMES: usize = 40;
/// Shorter bursts are clicks, not speech: 200 ms.
pub const VAD_MIN_SPEECH_FRAMES: usize = 10;
/// Longest utterance: 12 s.
pub const VAD_MAX_FRAMES: usize = 600;

/// Brain errors that refuse the request itself (same list as the core runner):
/// no task will end, so a voice run ends with the brain's words.
const REFUSED_REQUEST: [&str; 3] = ["missing_key", "dry_run_only", "bad_config"];
const TASK_TIMEOUT: &str = "timed out before the task ended";

/// The Vosk model downloaded on first use: model, URL, zip size in bytes and
/// SHA-256. The zip has one top folder named `id`.
#[derive(Debug, Clone, Copy)]
pub struct ModelSpec<'a> {
    pub id: &'a str,
    pub url: &'a str,
    pub bytes: u64,
    pub sha256: &'a str,
}

pub const MODEL: ModelSpec<'static> = ModelSpec {
    id: "vosk-model-small-en-us-0.15",
    url: "https://alphacephei.com/vosk/models/vosk-model-small-en-us-0.15.zip",
    bytes: 41_205_931,
    sha256: "30f26242c4eb449f948e42cb302dd7a686cb29a3423a8367f99ff41780942498",
};

/// Directory that overrides the model location (the model directory itself).
pub const MODEL_DIR_ENV: &str = "FREEFALL_VOSK_MODEL";
/// Cap on what a model archive may unpack to (zip bomb guard).
const MAX_EXTRACTED_BYTES: u64 = 512 * 1024 * 1024;
/// Files that make a directory a usable Vosk model.
const MODEL_FILES: [&str; 5] = [
    "conf/model.conf",
    "conf/mfcc.conf",
    "am/final.mdl",
    "graph/HCLr.fst",
    "graph/Gr.fst",
];

/// A frame that ends an utterance: speech plus silence around it.
#[derive(Debug, Default)]
pub struct EndpointDetector {
    preroll: VecDeque<Vec<f32>>,
    current: Vec<f32>,
    pending: Vec<f32>,
    silence: usize,
    speech_frames: usize,
    in_speech: bool,
}

impl EndpointDetector {
    pub fn new() -> Self {
        Self::default()
    }

    /// Drop half-collected audio (voice paused, or an utterance was taken).
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Feed any number of 16 kHz mono f32 samples. Returns one utterance as
    /// soon as its end is known: speech followed by [`VAD_SILENCE_FRAMES`] of
    /// silence, or [`VAD_MAX_FRAMES`] in total.
    pub fn push(&mut self, samples: &[f32]) -> Option<Vec<f32>> {
        self.pending.extend_from_slice(samples);
        while self.pending.len() >= FRAME_SAMPLES {
            let frame: Vec<f32> = self.pending.drain(..FRAME_SAMPLES).collect();
            if let Some(utterance) = self.frame(frame) {
                return Some(utterance);
            }
        }
        None
    }

    fn frame(&mut self, frame: Vec<f32>) -> Option<Vec<f32>> {
        let energy = frame.iter().map(|s| s * s).sum::<f32>() / frame.len() as f32;
        let voiced = energy.sqrt() >= VAD_RMS;
        if !self.in_speech {
            if !voiced {
                if self.preroll.len() == VAD_PREROLL_FRAMES {
                    self.preroll.pop_front();
                }
                self.preroll.push_back(frame);
                return None;
            }
            self.in_speech = true;
            self.silence = 0;
            self.speech_frames = 1;
            self.current.clear();
            for kept in self.preroll.drain(..) {
                self.current.extend(kept);
            }
            self.current.extend(frame);
            return None;
        }
        self.current.extend(frame);
        if voiced {
            self.silence = 0;
            self.speech_frames += 1;
        } else {
            self.silence += 1;
        }
        let frames = self.current.len() / FRAME_SAMPLES;
        let ended = self.silence >= VAD_SILENCE_FRAMES;
        let capped = frames >= VAD_MAX_FRAMES;
        if !ended && !capped {
            return None;
        }
        let utterance = std::mem::take(&mut self.current);
        let speech = self.speech_frames;
        self.in_speech = false;
        self.silence = 0;
        self.speech_frames = 0;
        self.preroll.clear();
        (speech >= VAD_MIN_SPEECH_FRAMES).then_some(utterance)
    }
}

/// Microphone input, 16 kHz mono f32 samples (real: cpal).
pub trait Mic {
    fn start(&mut self) -> Result<(), String>;
    /// The next samples, or None when `timeout` ran out.
    fn read(&mut self, timeout: Duration) -> Result<Option<Vec<f32>>, String>;
    fn stop(&mut self);
}

/// Offline speech-to-text (real: Vosk).
pub trait Asr {
    /// 16 kHz mono signed 16-bit PCM to text; empty text means nothing heard.
    fn transcribe(&mut self, pcm: &[i16]) -> Result<String, String>;
}

/// Local text-to-speech (real: Windows SAPI).
pub trait Speaker {
    fn speak(&mut self, text: &str) -> Result<(), String>;
    fn is_speaking(&self) -> bool;
    /// Stop speaking now and drop what is queued.
    fn stop(&mut self);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndicatorState {
    /// Nothing shown (voice paused, or an utterance is being processed).
    Hidden,
    /// Voice mode listens on the microphone.
    Listening,
    /// An answer is being spoken.
    Speaking,
}

impl IndicatorState {
    pub fn label(self) -> &'static str {
        match self {
            IndicatorState::Hidden => "hidden",
            IndicatorState::Listening => "listening",
            IndicatorState::Speaking => "speaking",
        }
    }
}

/// Text drawn on the small indicator window.
pub fn indicator_text(state: IndicatorState) -> &'static str {
    match state {
        IndicatorState::Hidden => "",
        IndicatorState::Listening => "Listening...  Ctrl+Alt+Space to pause",
        IndicatorState::Speaking => "Speaking...  Ctrl+Alt+Space to mute",
    }
}

/// The small on-screen indicator (real: a top-most, no-activate tool window
/// kept out of screen capture).
pub trait Indicator {
    fn show(&mut self, state: IndicatorState);
}

/// Linear resampler to 16 kHz for any microphone rate. Keeps state across
/// callbacks so the stream is continuous.
#[derive(Debug)]
pub struct Resampler {
    from: u32,
    step: f64,
    pos: f64,
    prev: Option<f32>,
}

impl Resampler {
    pub fn new(from_rate: u32) -> Self {
        let from = from_rate.max(1);
        Resampler {
            from,
            step: from as f64 / SAMPLE_RATE as f64,
            pos: 0.0,
            prev: None,
        }
    }

    pub fn push(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if self.from == SAMPLE_RATE {
            out.extend_from_slice(input);
            return;
        }
        for &sample in input {
            let Some(prev) = self.prev else {
                self.prev = Some(sample);
                self.pos = 0.0;
                continue;
            };
            while self.pos < 1.0 {
                let frac = self.pos as f32;
                out.push(prev + (sample - prev) * frac);
                self.pos += self.step;
            }
            self.pos -= 1.0;
            self.prev = Some(sample);
        }
    }
}

/// RMS of a sample buffer (for tests and fakes).
pub fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
}

// --- fakes -----------------------------------------------------------------

const FAKE_TONE_FRAMES: usize = 18; // 360 ms
const FAKE_GAP_FRAMES: usize = 43; // 860 ms: past the 800 ms silence end
const FAKE_LEAD_FRAMES: usize = 5; // 100 ms before each tone

fn silence_frame() -> Vec<f32> {
    vec![0.0; FRAME_SAMPLES]
}

fn tone_frame(start: usize) -> Vec<f32> {
    (0..FRAME_SAMPLES)
        .map(|i| {
            let t = (start + i) as f32 / SAMPLE_RATE as f32;
            (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.25
        })
        .collect()
}

/// A microphone that plays a scripted tone burst per utterance, then silence.
/// With `pace` zero it is immediate (unit tests); with a pace it is real time
/// (the Windows end-to-end test). Stopping freezes the script until `start`.
pub struct FakeMic {
    frames: VecDeque<Vec<f32>>,
    running: bool,
    pace: Duration,
    next: Option<Instant>,
    tone_at: usize,
}

impl FakeMic {
    pub fn scripted(utterances: &[String]) -> Self {
        let mut frames = VecDeque::new();
        let mut tone_at = 0;
        for _ in utterances {
            for _ in 0..FAKE_LEAD_FRAMES {
                frames.push_back(silence_frame());
            }
            for _ in 0..FAKE_TONE_FRAMES {
                frames.push_back(tone_frame(tone_at));
                tone_at += FRAME_SAMPLES;
            }
            for _ in 0..FAKE_GAP_FRAMES {
                frames.push_back(silence_frame());
            }
        }
        FakeMic {
            frames,
            running: false,
            pace: Duration::ZERO,
            next: None,
            tone_at,
        }
    }

    pub fn with_pace(mut self, pace: Duration) -> Self {
        self.pace = pace;
        self
    }
}

impl Mic for FakeMic {
    fn start(&mut self) -> Result<(), String> {
        self.running = true;
        self.next = None;
        Ok(())
    }

    fn read(&mut self, timeout: Duration) -> Result<Option<Vec<f32>>, String> {
        if !self.running {
            std::thread::sleep(timeout.min(Duration::from_millis(5)));
            return Ok(None);
        }
        let now = Instant::now();
        let next = *self.next.get_or_insert(now);
        if now < next {
            let wait = (next - now).min(timeout);
            if !wait.is_zero() {
                std::thread::sleep(wait);
            }
            if Instant::now() < next {
                return Ok(None);
            }
        }
        self.next = Some(Instant::now() + self.pace);
        let frame = self.frames.pop_front().unwrap_or_else(|| {
            self.tone_at += FRAME_SAMPLES;
            silence_frame()
        });
        Ok(Some(frame))
    }

    fn stop(&mut self) {
        self.running = false;
        self.next = None;
    }
}

/// A transcriber that returns scripted text, one per utterance.
pub struct FakeAsr {
    texts: VecDeque<String>,
    pub calls: usize,
}

impl FakeAsr {
    pub fn new(utterances: &[String]) -> Self {
        FakeAsr {
            texts: utterances.iter().cloned().collect(),
            calls: 0,
        }
    }
}

impl Asr for FakeAsr {
    fn transcribe(&mut self, pcm: &[i16]) -> Result<String, String> {
        self.calls += 1;
        if pcm.is_empty() {
            return Err("fake transcriber: empty audio".into());
        }
        self.texts
            .pop_front()
            .ok_or_else(|| "fake transcriber: no scripted utterance left".into())
    }
}

/// A speaker that only remembers what it was asked to say.
pub struct FakeSpeaker {
    pub spoken: Vec<String>,
    pub stops: usize,
    speak_for: Duration,
    until: Option<Instant>,
}

impl FakeSpeaker {
    pub fn new(speak_for: Duration) -> Self {
        FakeSpeaker {
            spoken: Vec::new(),
            stops: 0,
            speak_for,
            until: None,
        }
    }
}

impl Speaker for FakeSpeaker {
    fn speak(&mut self, text: &str) -> Result<(), String> {
        self.spoken.push(text.to_string());
        self.until = Some(Instant::now() + self.speak_for);
        Ok(())
    }

    fn is_speaking(&self) -> bool {
        self.until.is_some_and(|until| Instant::now() < until)
    }

    fn stop(&mut self) {
        self.stops += 1;
        self.until = None;
    }
}

/// An indicator that records the states it was shown.
#[derive(Default)]
pub struct FakeIndicator {
    pub states: Vec<IndicatorState>,
}

impl Indicator for FakeIndicator {
    fn show(&mut self, state: IndicatorState) {
        self.states.push(state);
    }
}

/// Scripted utterances for `--fake --voice`: one non-empty line each.
pub fn parse_voice_script(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

pub const DEFAULT_FAKE_SCRIPT: &str = "hello Freefall";

// --- model download, verification and extraction ---------------------------

pub fn model_ready(dir: &Path) -> bool {
    MODEL_FILES.iter().all(|rel| dir.join(rel).is_file())
}

#[cfg(test)]
fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn sha256_file(path: &Path) -> Result<(u64, String), String> {
    let mut file = File::open(path).map_err(|e| format!("voice: cannot read {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut buf = [0u8; 65_536];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("voice: cannot read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok((total, hex))
}

/// Check the downloaded archive's size and SHA-256 against the pinned spec.
pub fn verify_model_zip(path: &Path, spec: &ModelSpec) -> Result<(), String> {
    let meta = fs::metadata(path).map_err(|e| format!("voice: cannot read {}: {e}", path.display()))?;
    if meta.len() != spec.bytes {
        return Err(format!(
            "voice: {}: size is {} bytes, expected {} for {}",
            path.display(),
            meta.len(),
            spec.bytes,
            spec.id
        ));
    }
    let (_, sha) = sha256_file(path)?;
    if sha != spec.sha256 {
        return Err(format!(
            "voice: {} has SHA-256 {sha}, expected {} for {}",
            path.display(),
            spec.sha256,
            spec.id
        ));
    }
    Ok(())
}

/// Unpack the model archive into `dest` (which must not exist yet), refusing
/// entries outside the model's top folder and paths that climb out of `dest`.
pub fn extract_model_zip(zip_path: &Path, dest: &Path, top: &str) -> Result<(), String> {
    let file = File::open(zip_path).map_err(|e| format!("voice: cannot open {}: {e}", zip_path.display()))?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|e| format!("voice: {} is not a zip archive: {e}", zip_path.display()))?;
    let mut total: u64 = 0;
    let mut files = 0usize;
    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .map_err(|e| format!("voice: bad entry {index} in {}: {e}", zip_path.display()))?;
        let Some(rel) = entry.enclosed_name() else {
            return Err(format!(
                "voice: zip entry {index} in {} has an unsafe path",
                zip_path.display()
            ));
        };
        if entry.is_dir() {
            continue;
        }
        let mut parts = rel.components();
        let first = parts.next();
        if !matches!(first, Some(Component::Normal(name)) if name == OsStr::new(top)) {
            return Err(format!(
                "voice: zip entry {} is outside the model folder {top}",
                rel.display()
            ));
        }
        let inside: PathBuf = parts.collect();
        if inside.as_os_str().is_empty() {
            continue;
        }
        total = total.saturating_add(entry.size());
        if total > MAX_EXTRACTED_BYTES {
            return Err("voice: model archive unpacks to too much data".into());
        }
        let out = dest.join(&inside);
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("voice: cannot create {}: {e}", parent.display()))?;
        }
        let mut f = File::create(&out).map_err(|e| format!("voice: cannot create {}: {e}", out.display()))?;
        std::io::copy(&mut entry, &mut f).map_err(|e| format!("voice: cannot write {}: {e}", out.display()))?;
        files += 1;
    }
    if files == 0 {
        return Err("voice: the model archive is empty".into());
    }
    Ok(())
}

/// Make sure a usable Vosk model is present: `env_dir` when set, else
/// `cache_dir/<id>`; when missing, `fetch` downloads the archive to the given
/// path, then its size and SHA-256 are checked and it is unpacked safely.
/// A failed download or check leaves no partial files behind.
pub fn ensure_model(
    spec: &ModelSpec,
    cache_dir: &Path,
    env_dir: Option<PathBuf>,
    fetch: &mut dyn FnMut(&Path, &ModelSpec) -> Result<(), String>,
    out: &mut dyn FnMut(String),
) -> Result<PathBuf, String> {
    if let Some(dir) = env_dir {
        if model_ready(&dir) {
            return Ok(dir);
        }
        return Err(format!(
            "voice: {MODEL_DIR_ENV} points to {}, but no Vosk model is there (expected conf/model.conf and am/final.mdl)",
            dir.display()
        ));
    }
    let model_dir = cache_dir.join(spec.id);
    if model_ready(&model_dir) {
        return Ok(model_dir);
    }
    fs::create_dir_all(cache_dir).map_err(|e| format!("voice: cannot create {}: {e}", cache_dir.display()))?;
    let part = cache_dir.join(format!("{}.zip.part", spec.id));
    let archive = cache_dir.join(format!("{}.zip", spec.id));
    let extract = cache_dir.join(format!("{}.extract", spec.id));
    let _ = fs::remove_file(&part);
    let _ = fs::remove_dir_all(&extract);
    out(format!(
        "voice: downloading the English Vosk model (~{} MB) from {}",
        spec.bytes / 1_000_000,
        spec.url
    ));
    out(format!("voice: the model is cached at {}", model_dir.display()));
    let result = (|| -> Result<PathBuf, String> {
        fetch(&part, spec).map_err(|e| format!("voice: model download failed: {e}"))?;
        verify_model_zip(&part, spec)?;
        fs::create_dir_all(&extract).map_err(|e| format!("voice: cannot create {}: {e}", extract.display()))?;
        extract_model_zip(&part, &extract, spec.id)?;
        if !model_ready(&extract) {
            return Err(format!(
                "voice: the model archive has no usable model (missing {})",
                MODEL_FILES.join(", ")
            ));
        }
        let _ = fs::remove_file(&part);
        let _ = fs::remove_file(&archive);
        if model_dir.exists() {
            fs::remove_dir_all(&model_dir)
                .map_err(|e| format!("voice: cannot replace {}: {e}", model_dir.display()))?;
        }
        fs::rename(&extract, &model_dir)
            .map_err(|e| format!("voice: cannot move model to {}: {e}", model_dir.display()))?;
        Ok(model_dir.clone())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&part);
        let _ = fs::remove_dir_all(&extract);
    } else {
        out(format!("voice: Vosk model ready at {}", model_dir.display()));
    }
    result
}

// --- the voice loop --------------------------------------------------------

/// Keep one line of text safe to print (no line breaks, bounded length).
pub fn one_line(text: &str) -> String {
    let clean: String = text
        .chars()
        .map(|c| if matches!(c, '\n' | '\r' | '\t') { ' ' } else { c })
        .collect();
    let clean = clean.trim();
    if clean.chars().count() > 240 {
        let mut short: String = clean.chars().take(237).collect();
        short.push_str("...");
        short
    } else {
        clean.to_string()
    }
}

fn show_indicator(
    indicator: &mut dyn Indicator,
    current: &mut IndicatorState,
    state: IndicatorState,
    output: &mut dyn FnMut(String),
) {
    if *current != state {
        *current = state;
        indicator.show(state);
        output(format!("voice: indicator {}", state.label()));
    }
}

fn capture_and_report<T: Transport>(client: &mut Client<T>, output: &mut dyn FnMut(String)) -> Result<(), String> {
    let sent = client.capture_once()?;
    for line in runner::log_lines("capture", client.log.drain(..)) {
        output(line);
    }
    if !sent {
        output("voice: capture sent no frame".into());
    }
    Ok(())
}

fn ensure_mic(mic: &mut dyn Mic, mic_on: &mut bool, vad: &mut EndpointDetector) -> Result<(), String> {
    if !*mic_on {
        vad.reset();
        mic.start()?;
        *mic_on = true;
    }
    Ok(())
}

fn speak_reply(
    text: &str,
    enabled: bool,
    speaker: &mut dyn Speaker,
    indicator: &mut dyn Indicator,
    current: &mut IndicatorState,
    output: &mut dyn FnMut(String),
) -> Result<(), String> {
    if !enabled {
        output(format!("voice: muted reply \"{}\"", one_line(text)));
        return Ok(());
    }
    speaker.speak(text)?;
    output(format!("voice: speaking \"{}\"", one_line(text)));
    show_indicator(indicator, current, IndicatorState::Speaking, output);
    Ok(())
}

/// Read one brain event while no task is active (paused, or still speaking).
fn pump_idle<T: Transport>(
    client: &mut Client<T>,
    enabled: bool,
    speaker: &mut dyn Speaker,
    indicator: &mut dyn Indicator,
    current: &mut IndicatorState,
    output: &mut dyn FnMut(String),
    wait: Duration,
) -> Result<(), String> {
    let event = client.pump(wait)?;
    if client.stopped() {
        return Ok(());
    }
    if let Some(BrainEvent::Say(say)) = event {
        speak_reply(&say.text, enabled, speaker, indicator, current, output)?;
    }
    Ok(())
}

/// The audio, speech, indicator and callback handles one voice loop uses.
pub struct VoiceParts<'a> {
    pub mic: &'a mut dyn Mic,
    pub asr: &'a mut dyn Asr,
    pub speaker: &'a mut dyn Speaker,
    pub indicator: &'a mut dyn Indicator,
    pub hotkey: &'a mut dyn FnMut() -> bool,
    pub output: &'a mut dyn FnMut(String),
    /// Longest one spoken request may take (`--seconds`).
    pub task_budget: Duration,
}

/// Run the live voice loop on a started session until Esc twice stops it
/// (returns Ok) or the run fails (bad task, timeout, closed brain, audio
/// error). `task_budget` is the longest one spoken request may take, like
/// `--seconds` for a typed one. The microphone is off while the brain works
/// and while an answer is spoken, so the client never hears itself.
///
/// Before returning, the microphone and speech are stopped and the indicator
/// is hidden. Printing results, `say:` lines and released input is the
/// caller's job (as with the core runner).
pub fn run<T: Transport>(client: &mut Client<T>, parts: VoiceParts) -> Result<(), String> {
    let VoiceParts {
        mic,
        asr,
        speaker,
        indicator,
        hotkey,
        output,
        task_budget,
    } = parts;
    let tick = Duration::from_millis(50);
    let mut vad = EndpointDetector::new();
    let mut indicator_state = IndicatorState::Hidden;
    let mut enabled = true;
    let mut mic_on = false;
    let mut task_active = false;
    let mut task_started: Option<Instant> = None;
    let mut last_frame = Instant::now();
    let mut result: Result<(), String> = capture_and_report(client, output);

    'voices: while result.is_ok() {
        if let Err(e) = client.poll_user() {
            result = Err(e);
            break;
        }
        if client.stopped() {
            break;
        }
        if hotkey() {
            enabled = !enabled;
            if enabled {
                if task_active {
                    show_indicator(indicator, &mut indicator_state, IndicatorState::Hidden, output);
                } else if !speaker.is_speaking() {
                    if let Err(e) = ensure_mic(mic, &mut mic_on, &mut vad) {
                        result = Err(e);
                        break;
                    }
                    show_indicator(indicator, &mut indicator_state, IndicatorState::Listening, output);
                }
                output("voice: voice on (Ctrl+Alt+Space to pause)".into());
            } else {
                if mic_on {
                    mic.stop();
                    mic_on = false;
                }
                vad.reset();
                speaker.stop();
                show_indicator(indicator, &mut indicator_state, IndicatorState::Hidden, output);
                output("voice: voice off (Ctrl+Alt+Space to listen)".into());
            }
        }
        if task_active {
            let started = task_started.expect("active task has a start time");
            let left = task_budget.saturating_sub(started.elapsed());
            if left.is_zero() {
                result = Err(TASK_TIMEOUT.into());
                break;
            }
            let event = match client.pump(left.min(tick)) {
                Ok(event) => event,
                Err(e) => {
                    result = Err(e);
                    break;
                }
            };
            if client.stopped() {
                break; // Esc twice while a command batch ran
            }
            match event {
                Some(BrainEvent::Say(say)) => {
                    if let Err(e) = speak_reply(&say.text, enabled, speaker, indicator, &mut indicator_state, output) {
                        result = Err(e);
                        break;
                    }
                }
                Some(BrainEvent::Error(err)) if REFUSED_REQUEST.contains(&err.code.as_str()) => {
                    result = Err(err.message);
                    break;
                }
                Some(BrainEvent::TaskUpdated(task)) => match task.state.as_str() {
                    "done" => {
                        task_active = false;
                        task_started = None;
                        output("voice: task done".into());
                        if !speaker.is_speaking() {
                            if enabled {
                                if let Err(e) = ensure_mic(mic, &mut mic_on, &mut vad) {
                                    result = Err(e);
                                    break;
                                }
                                show_indicator(indicator, &mut indicator_state, IndicatorState::Listening, output);
                            } else {
                                show_indicator(indicator, &mut indicator_state, IndicatorState::Hidden, output);
                            }
                        }
                    }
                    "stopped" => {
                        result = Err("task stopped".into());
                        break;
                    }
                    _ => {}
                },
                _ => {}
            }
            if task_active {
                if task_started.is_some_and(|s| s.elapsed() >= task_budget) {
                    result = Err(TASK_TIMEOUT.into());
                    break;
                }
                if last_frame.elapsed() >= Duration::from_secs(1) {
                    match capture_and_report(client, output) {
                        Ok(()) => last_frame = Instant::now(),
                        Err(e) => {
                            result = Err(e);
                            break;
                        }
                    }
                }
                if indicator_state == IndicatorState::Speaking && (!enabled || !speaker.is_speaking()) {
                    show_indicator(indicator, &mut indicator_state, IndicatorState::Hidden, output);
                }
                continue;
            }
        }
        // No task active: listen, wait for the reply to finish, or stay paused.
        if !enabled {
            if let Err(e) = pump_idle(client, enabled, speaker, indicator, &mut indicator_state, output, tick) {
                result = Err(e);
                break;
            }
            continue;
        }
        if speaker.is_speaking() {
            if let Err(e) = pump_idle(client, enabled, speaker, indicator, &mut indicator_state, output, tick) {
                result = Err(e);
                break;
            }
            continue;
        }
        if indicator_state == IndicatorState::Speaking {
            show_indicator(indicator, &mut indicator_state, IndicatorState::Listening, output);
        }
        if let Err(e) = ensure_mic(mic, &mut mic_on, &mut vad) {
            result = Err(e);
            break;
        }
        show_indicator(indicator, &mut indicator_state, IndicatorState::Listening, output);
        let chunk = match mic.read(tick) {
            Ok(Some(chunk)) => chunk,
            Ok(None) => continue,
            Err(e) => {
                result = Err(e);
                break;
            }
        };
        let Some(utterance) = vad.push(&chunk) else {
            continue;
        };
        mic.stop();
        mic_on = false;
        vad.reset();
        show_indicator(indicator, &mut indicator_state, IndicatorState::Hidden, output);
        let pcm: Vec<i16> = utterance
            .iter()
            .map(|s| (s.clamp(-1.0, 1.0) * 32767.0).round() as i16)
            .collect();
        let text = match asr.transcribe(&pcm) {
            Ok(text) => text.trim().to_string(),
            Err(e) => {
                output(format!("voice: could not transcribe: {e}"));
                continue;
            }
        };
        if text.is_empty() {
            output("voice: heard nothing".into());
            continue;
        }
        output(format!("voice: heard \"{}\"", one_line(&text)));
        if let Err(e) = capture_and_report(client, output) {
            result = Err(e);
            break;
        }
        last_frame = Instant::now();
        if let Err(e) = client.send_text(&text) {
            result = Err(e);
            break;
        }
        output(format!("voice: sent \"{}\"", one_line(&text)));
        task_active = true;
        task_started = Some(Instant::now());
        continue 'voices;
    }
    if mic_on {
        mic.stop();
    }
    speaker.stop();
    show_indicator(indicator, &mut indicator_state, IndicatorState::Hidden, output);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::io::{Cursor, Write};
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use freefall_client_core::ClientConfig;
    use freefall_client_core::fakes::{self, FakeHandles};
    use freefall_client_core::protocol::Mode;
    use freefall_client_core::safety::{UserEvent, UserEventKind};
    use freefall_client_core::transport::{Incoming, MemTransport, mem_pair};
    use serde_json::{Value, json};

    fn speech(frames: usize) -> Vec<f32> {
        let mut out = Vec::with_capacity(frames * FRAME_SAMPLES);
        for f in 0..frames {
            for s in tone_frame(f * FRAME_SAMPLES) {
                out.push(s);
            }
        }
        out
    }

    fn silence(frames: usize) -> Vec<f32> {
        vec![0.0; frames * FRAME_SAMPLES]
    }

    #[test]
    fn vad_ends_an_utterance_after_silence_and_keeps_the_preroll() {
        let mut vad = EndpointDetector::new();
        assert!(vad.push(&silence(30)).is_none(), "silence is not speech");
        let speech_start = 30;
        assert!(
            vad.push(&speech(speech_start)).is_none(),
            "speech alone does not end an utterance"
        );
        // 800 ms silence ends it; the last frame still fills the count.
        assert!(vad.push(&silence(VAD_SILENCE_FRAMES - 1)).is_none());
        let utterance = vad.push(&silence(1)).expect("silence ends the utterance");
        let frames = utterance.len() / FRAME_SAMPLES;
        assert!(
            (VAD_PREROLL_FRAMES + speech_start + VAD_SILENCE_FRAMES
                ..=VAD_PREROLL_FRAMES + speech_start + VAD_SILENCE_FRAMES + 1)
                .contains(&frames),
            "frames={frames}"
        );
        // Pre-roll keeps the 200 ms before the speech, not just the speech.
        let mut expected = silence(VAD_PREROLL_FRAMES);
        expected.extend(speech(speech_start));
        assert_eq!(&utterance[..expected.len()], &expected[..]);
        assert_eq!(rms(&utterance[..FRAME_SAMPLES]), 0.0, "pre-roll is silence first");
        assert!(vad.push(&silence(100)).is_none(), "silence after it stays quiet");
    }

    #[test]
    fn vad_ignores_a_click_and_cuts_very_long_speech() {
        let mut vad = EndpointDetector::new();
        // One 20 ms frame above the threshold: too short to be speech.
        assert!(vad.push(&speech(1)).is_none());
        assert!(vad.push(&silence(VAD_SILENCE_FRAMES + 2)).is_none());
        // Continuous speech is returned when it reaches the cap.
        let mut got = None;
        for _ in 0..VAD_MAX_FRAMES {
            if got.is_none() {
                got = vad.push(&speech(1));
            }
        }
        let utterance = got.expect("max length ends the utterance");
        assert!(utterance.len() <= VAD_MAX_FRAMES * FRAME_SAMPLES);
        assert!(utterance.len() > (VAD_MAX_FRAMES - 2) * FRAME_SAMPLES);
    }

    #[test]
    fn vad_works_on_unaligned_chunks() {
        let mut vad = EndpointDetector::new();
        let mut audio = speech(12);
        audio.extend(silence(VAD_SILENCE_FRAMES));
        let mut found = None;
        for chunk in audio.chunks(111) {
            found = vad.push(chunk);
            if found.is_some() {
                break;
            }
        }
        assert!(found.is_some(), "unaligned chunks still find the utterance");
    }

    #[test]
    fn resampler_converts_microphone_rates_to_16_khz() {
        // 48 kHz to 16 kHz: one in three samples, a ramp keeps its shape.
        let ramp: Vec<f32> = (0..4800).map(|i| i as f32 / 4800.0).collect();
        let mut out = Vec::new();
        Resampler::new(48_000).push(&ramp, &mut out);
        assert!((out.len() as i32 - 1600).abs() <= 2, "len={}", out.len());
        assert!(out[0].abs() < 1e-6);
        assert!(out[800] > 0.45 && out[800] < 0.55, "{}", out[800]);
        // 16 kHz passes through unchanged.
        let mut same = Vec::new();
        Resampler::new(16_000).push(&[0.1, -0.2, 0.3], &mut same);
        assert_eq!(same, [0.1, -0.2, 0.3]);
        // 8 kHz doubles the samples.
        let mut up = Vec::new();
        Resampler::new(8_000).push(&[0.0, 1.0, 0.0, 1.0], &mut up);
        assert!(up.len() >= 6, "len={}", up.len());
        assert!(up.contains(&0.5), "{up:?}");
    }

    #[test]
    fn indicator_text_names_the_state_and_shortcut() {
        assert_eq!(indicator_text(IndicatorState::Hidden), "");
        assert!(indicator_text(IndicatorState::Listening).contains("Listening"));
        assert!(indicator_text(IndicatorState::Listening).contains("Ctrl+Alt+Space"));
        assert!(indicator_text(IndicatorState::Speaking).contains("Speaking"));
        assert_eq!(IndicatorState::Listening.label(), "listening");
    }

    #[test]
    fn fake_mic_script_makes_one_utterance_per_line() {
        let lines = vec!["one".to_string(), "two".to_string()];
        let mut mic = FakeMic::scripted(&lines);
        assert!(mic.read(Duration::from_millis(1)).unwrap().is_none(), "not started");
        mic.start().unwrap();
        let mut vad = EndpointDetector::new();
        let mut utterances = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(30);
        while utterances.len() < 2 && Instant::now() < deadline {
            let chunk = mic.read(Duration::from_millis(10)).unwrap().expect("a frame");
            if let Some(u) = vad.push(&chunk) {
                utterances.push(u);
            }
        }
        assert_eq!(utterances.len(), 2, "two tones make two utterances");
        assert!(utterances.iter().all(|u| rms(u) > VAD_RMS));
        let mut asr = FakeAsr::new(&lines);
        assert_eq!(asr.transcribe(&[1, 2, 3]).unwrap(), "one");
        assert_eq!(asr.transcribe(&[1, 2, 3]).unwrap(), "two");
        assert!(asr.transcribe(&[1, 2, 3]).is_err(), "no scripted line left");
        mic.stop();
        assert!(mic.read(Duration::from_millis(1)).unwrap().is_none());
    }

    #[test]
    fn fake_script_skips_blank_lines_and_trims() {
        assert_eq!(
            parse_voice_script("\n  hello there \n\n second line\n"),
            ["hello there", "second line"]
        );
        assert!(parse_voice_script(" \n\t\n").is_empty());
    }

    #[test]
    fn one_line_strips_line_breaks_and_bounds_length() {
        assert_eq!(one_line("  a\nb\r\nc\td "), "a b  c d");
        let long = "x".repeat(500);
        let short = one_line(&long);
        assert_eq!(short.chars().count(), 240);
        assert!(short.ends_with("..."));
    }

    // --- model archive tests ---

    struct Temp(PathBuf);

    impl Temp {
        fn new(name: &str) -> Temp {
            let dir = std::env::temp_dir().join(format!("freefall-voice-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Temp(dir)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const TOP: &str = "vosk-model-small-en-us-0.15";

    fn fixture_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut cursor);
            let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            for (name, data) in entries {
                writer.start_file(*name, options).unwrap();
                writer.write_all(data).unwrap();
            }
            writer.finish().unwrap();
        }
        cursor.into_inner()
    }

    fn model_entries() -> Vec<(String, Vec<u8>)> {
        MODEL_FILES
            .iter()
            .map(|rel| (format!("{TOP}/{rel}"), b"test".to_vec()))
            .collect()
    }

    fn model_zip_from(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
        let refs: Vec<(&str, &[u8])> = entries.iter().map(|(n, d)| (n.as_str(), d.as_slice())).collect();
        fixture_zip(&refs)
    }

    #[test]
    fn a_model_archive_is_checked_by_size_and_sha256_then_extracted() {
        let dir = Temp::new("model-ok");
        let zip = model_zip_from(&model_entries());
        let sha = sha256_hex(&zip);
        let spec = ModelSpec {
            id: TOP,
            url: "https://example.invalid/model.zip",
            bytes: zip.len() as u64,
            sha256: &sha,
        };
        let fetched = std::sync::atomic::AtomicUsize::new(0);
        let count = |fetched: &std::sync::atomic::AtomicUsize| fetched.load(std::sync::atomic::Ordering::SeqCst);
        let mut fetch = |part: &Path, _: &ModelSpec| {
            fetched.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            fs::write(part, &zip).map_err(|e| e.to_string())
        };
        let mut lines = Vec::new();
        let cache = dir.0.join("cache");
        let model = ensure_model(&spec, &cache, None, &mut fetch, &mut |l| lines.push(l)).unwrap();
        assert_eq!(model, cache.join(TOP));
        assert!(model_ready(&model));
        assert_eq!(count(&fetched), 1);
        assert!(lines.iter().any(|l| l.contains("downloading")));
        assert!(lines.iter().any(|l| l.contains("SHA-256") || l.contains("ready")));
        assert!(!cache.join(format!("{TOP}.zip")).exists(), "archive removed");
        assert!(!cache.join(format!("{TOP}.zip.part")).exists(), "part removed");
        // Second run reuses the model without downloading again.
        let model2 = ensure_model(&spec, &cache, None, &mut fetch, &mut |_| {}).unwrap();
        assert_eq!(model2, model);
        assert_eq!(count(&fetched), 1);
    }

    #[test]
    fn a_wrong_size_or_hash_is_refused_and_leaves_no_files() {
        let dir = Temp::new("model-bad");
        let zip = model_zip_from(&model_entries());
        let good_sha = sha256_hex(&zip);
        for (bytes, sha, needle) in [
            (zip.len() as u64 + 1, good_sha.clone(), "size"),
            (zip.len() as u64, "0".repeat(64), "SHA-256"),
        ] {
            let spec = ModelSpec {
                id: TOP,
                url: "https://example.invalid/model.zip",
                bytes,
                sha256: &sha,
            };
            let cache = dir.0.join(format!("cache-{bytes}-{}", &sha[..4]));
            let mut fetch = |part: &Path, _: &ModelSpec| fs::write(part, &zip).map_err(|e| e.to_string());
            let err = ensure_model(&spec, &cache, None, &mut fetch, &mut |_| {}).unwrap_err();
            assert!(err.contains(needle), "{err}");
            assert!(!cache.join(TOP).exists());
            assert!(!cache.join(format!("{TOP}.zip.part")).exists());
        }
    }

    #[test]
    fn a_failed_download_leaves_nothing_behind() {
        let dir = Temp::new("model-fetch-fail");
        let cache = dir.0.join("cache");
        let spec = ModelSpec {
            id: TOP,
            url: "https://example.invalid/model.zip",
            bytes: 1,
            sha256: "00",
        };
        let mut fetch = |part: &Path, _: &ModelSpec| {
            fs::write(part, b"partial").unwrap();
            Err("connection reset".to_string())
        };
        let err = ensure_model(&spec, &cache, None, &mut fetch, &mut |_| {}).unwrap_err();
        assert!(err.contains("connection reset"), "{err}");
        assert!(!cache.join(format!("{TOP}.zip.part")).exists());
    }

    #[test]
    fn an_archive_with_unsafe_or_foreign_paths_is_refused() {
        let dir = Temp::new("model-zip-slip");
        for (name, needle) in [
            ("../escape.txt".to_string(), "unsafe"),
            (format!("{TOP}/../escape.txt"), "outside"),
            ("other/conf/model.conf".to_string(), "outside"),
        ] {
            let zip = fixture_zip(&[(name.as_str(), b"x")]);
            let archive = dir.0.join("bad.zip");
            fs::write(&archive, &zip).unwrap();
            let dest = dir.0.join("out");
            let _ = fs::remove_dir_all(&dest);
            fs::create_dir_all(&dest).unwrap();
            let err = extract_model_zip(&archive, &dest, TOP).unwrap_err();
            assert!(err.contains(needle), "{err}");
            assert!(!dir.0.join("escape.txt").exists());
            assert!(!dest.join("conf").exists());
        }
    }

    #[test]
    fn an_archive_without_the_model_files_is_refused() {
        let dir = Temp::new("model-incomplete");
        let zip = fixture_zip(&[(&format!("{TOP}/conf/model.conf"), b"x")]);
        let sha = sha256_hex(&zip);
        let spec = ModelSpec {
            id: TOP,
            url: "https://example.invalid/model.zip",
            bytes: zip.len() as u64,
            sha256: &sha,
        };
        let mut fetch = |part: &Path, _: &ModelSpec| fs::write(part, &zip).map_err(|e| e.to_string());
        let err = ensure_model(&spec, &dir.0.join("cache"), None, &mut fetch, &mut |_| {}).unwrap_err();
        assert!(err.contains("no usable model"), "{err}");
    }

    #[test]
    fn an_explicit_model_folder_is_used_only_when_complete() {
        let dir = Temp::new("model-env");
        let good = dir.0.join("good");
        for rel in MODEL_FILES {
            let p = good.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, b"x").unwrap();
        }
        let mut download = |_: &Path, _: &ModelSpec| panic!("must not download with a usable FREEFALL_VOSK_MODEL");
        assert_eq!(
            ensure_model(
                &MODEL,
                &dir.0.join("cache"),
                Some(good.clone()),
                &mut download,
                &mut |_| {}
            )
            .unwrap(),
            good
        );
        let bad = dir.0.join("empty");
        fs::create_dir_all(&bad).unwrap();
        let err = ensure_model(&MODEL, &dir.0.join("cache"), Some(bad), &mut download, &mut |_| {}).unwrap_err();
        assert!(err.contains("FREEFALL_VOSK_MODEL"), "{err}");
        assert!(!dir.0.join("cache").exists(), "no download attempted");
    }

    #[test]
    fn the_pinned_model_constants_name_the_small_english_model() {
        assert_eq!(MODEL.id, "vosk-model-small-en-us-0.15");
        assert!(MODEL.url.ends_with("/vosk-model-small-en-us-0.15.zip"));
        assert!(MODEL.url.starts_with("https://"));
        assert_eq!(MODEL.bytes, 41_205_931);
        assert_eq!(MODEL.sha256.len(), 64);
        assert!(
            MODEL
                .sha256
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
    }

    // --- voice loop tests against a scripted brain in memory ---

    struct Brain(MemTransport);

    impl Brain {
        fn say(&mut self, kind: &str, data: Value) {
            let env = json!({"type": kind, "id": "evt_b", "session": "s_1", "ts": 1.0, "data": data});
            // The client can stop (Esc twice) right after the reply; a later
            // event of the same burst then has no reader, which is expected.
            let _ = self.0.send_text(env.to_string());
        }
        fn next(&mut self) -> (String, Value) {
            match self
                .0
                .recv(Duration::from_millis(500))
                .unwrap()
                .expect("client sent nothing")
            {
                Incoming::Text(t) => {
                    let v: Value = serde_json::from_str(&t).unwrap();
                    (v["type"].as_str().unwrap().to_string(), v["data"].clone())
                }
                Incoming::Closed => panic!("closed"),
                Incoming::Binary(_) => ("binary".into(), json!(null)),
            }
        }
        fn expect(&mut self, kind: &str) -> Value {
            let (k, d) = self.next();
            assert_eq!(k, kind, "{d}");
            d
        }
    }

    fn started(mode: Mode) -> (Client<MemTransport>, Brain, FakeHandles) {
        let (client_end, brain_end) = mem_pair();
        let (backends, handles) = fakes::backends(None);
        let mut cfg = ClientConfig::new("freefall-windows/0.3");
        cfg.mode = mode;
        let mut brain = Brain(brain_end);
        brain.say("session.created", json!({"session": "s_1", "brain": "freefall/0.2"}));
        let mut client = Client::new(cfg, client_end, backends);
        client.start(Duration::from_secs(1)).unwrap();
        brain.expect("session.create");
        (client, brain, handles)
    }

    struct NotingSpeaker {
        inner: FakeSpeaker,
        spoke: Rc<Cell<bool>>,
    }

    impl Speaker for NotingSpeaker {
        fn speak(&mut self, text: &str) -> Result<(), String> {
            let r = self.inner.speak(text);
            self.spoke.set(true);
            r
        }
        fn is_speaking(&self) -> bool {
            self.inner.is_speaking()
        }
        fn stop(&mut self) {
            self.inner.stop();
        }
    }

    #[test]
    fn voice_loop_sends_the_transcript_speaks_the_answer_and_keeps_dry_run() {
        let (mut client, mut brain, handles) = started(Mode::DryRun);
        let transcript = "hello voice".to_string();
        let reply = "Hello from the brain".to_string();
        let transcript_brain = transcript.clone();
        let reply_brain = reply.clone();
        let seen: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_brain = seen.clone();
        let brain_handle = std::thread::spawn(move || {
            let mut recorded = Vec::new();
            loop {
                let incoming = match brain.0.recv(Duration::from_millis(200)) {
                    Ok(Some(Incoming::Text(t))) => t,
                    Ok(Some(Incoming::Closed)) | Err(_) => break,
                    Ok(Some(Incoming::Binary(_))) | Ok(None) => continue,
                };
                let v: Value = serde_json::from_str(&incoming).unwrap();
                let kind = v["type"].as_str().unwrap().to_string();
                let data = v["data"].clone();
                recorded.push((kind.clone(), data.clone()));
                if kind == "input.text.append" {
                    assert_eq!(data["text"], json!(transcript_brain));
                    brain.say(
                        "computer.commands",
                        json!({"cmds": [{"cmd_id": "c1", "line": "click 10 20", "frame_seq": 1, "mode": "dry-run"}]}),
                    );
                    brain.say(
                        "confirm.request",
                        json!({"confirm_id": "q1", "summary": "click 10 20", "countdown_s": 5.0}),
                    );
                    brain.say("say", json!({"text": reply_brain}));
                    brain.say(
                        "task.updated",
                        json!({"task_id": 1, "state": "in_progress", "title": "t"}),
                    );
                    brain.say("task.updated", json!({"task_id": 1, "state": "done", "title": "t"}));
                }
            }
            *seen_brain.lock().unwrap() = recorded;
        });

        let spoke = Rc::new(Cell::new(false));
        let spoke_flag = spoke.clone();
        let mut speaker = NotingSpeaker {
            inner: FakeSpeaker::new(Duration::from_millis(20)),
            spoke: spoke.clone(),
        };
        let mut mic = FakeMic::scripted(std::slice::from_ref(&transcript));
        let mut asr = FakeAsr::new(std::slice::from_ref(&transcript));
        let mut indicator = FakeIndicator::default();
        let mut hotkey = || false;
        let mut output = Vec::new();
        client.set_user_monitor(Box::new(move || {
            if !spoke_flag.get() {
                return Vec::new();
            }
            vec![
                UserEvent {
                    kind: UserEventKind::KeyDown { escape: true },
                    tag: 0,
                    t: 1.0,
                },
                UserEvent {
                    kind: UserEventKind::KeyDown { escape: true },
                    tag: 0,
                    t: 1.05,
                },
            ]
        }));
        let result = run(
            &mut client,
            VoiceParts {
                mic: &mut mic,
                asr: &mut asr,
                speaker: &mut speaker,
                indicator: &mut indicator,
                hotkey: &mut hotkey,
                output: &mut |l| output.push(l),
                task_budget: Duration::from_secs(30),
            },
        );
        assert!(result.is_ok(), "{result:?} {:?}", output);
        assert!(client.stopped(), "Esc twice stopped the loop");

        assert_eq!(speaker.inner.spoken.as_slice(), std::slice::from_ref(&reply));
        assert!(speaker.inner.stops >= 1, "speech is stopped on exit");
        assert_eq!(asr.calls, 1);
        assert_eq!(
            indicator.states,
            [
                IndicatorState::Listening,
                IndicatorState::Hidden,
                IndicatorState::Speaking,
                IndicatorState::Hidden
            ]
        );
        assert!(output.iter().any(|l| l == "voice: heard \"hello voice\""), "{output:?}");
        assert!(
            output.iter().any(|l| l == "voice: speaking \"Hello from the brain\""),
            "{output:?}"
        );
        assert!(output.iter().any(|l| l == "voice: indicator listening"), "{output:?}");
        assert!(output.iter().any(|l| l == "voice: indicator speaking"), "{output:?}");
        // Dry-run kept: the click is planned, never posted; the confirmation is denied.
        assert!(
            handles.posted.borrow().is_empty(),
            "dry-run posted input: {:?}",
            handles.posted.borrow()
        );
        assert_eq!(client.results.len(), 1, "{:?}", client.results);
        assert!(client.results[0].ok, "{:?}", client.results);
        let observed = client.results[0].observed.as_ref().unwrap();
        assert_eq!(observed["via"], json!("dry-run"));
        drop(client);
        brain_handle.join().unwrap();
        let recorded = seen.lock().unwrap();
        let kinds: Vec<&str> = recorded.iter().map(|(k, _)| k.as_str()).collect();
        assert!(kinds.contains(&"computer.command.results"), "{kinds:?}");
        let confirm = recorded
            .iter()
            .find(|(k, _)| k == "confirm.reply")
            .expect("confirm.reply sent");
        assert_eq!(
            confirm.1["approved"],
            json!(false),
            "headless client denies confirmations"
        );
    }

    #[test]
    fn hotkey_pauses_and_resumes_listening_without_sending_audio() {
        let (mut client, _brain, _handles) = started(Mode::DryRun);
        let lines: Vec<String> = Vec::new();
        let mut mic = FakeMic::scripted(&lines);
        let mut asr = FakeAsr::new(&lines);
        let mut speaker = FakeSpeaker::new(Duration::from_millis(10));
        let mut indicator = FakeIndicator::default();
        let mut calls = 0;
        let mut hotkey = move || {
            calls += 1;
            calls == 2 || calls == 6
        };
        let mut polls = 0;
        client.set_user_monitor(Box::new(move || {
            polls += 1;
            if polls >= 12 {
                vec![
                    UserEvent {
                        kind: UserEventKind::KeyDown { escape: true },
                        tag: 0,
                        t: 1.0,
                    },
                    UserEvent {
                        kind: UserEventKind::KeyDown { escape: true },
                        tag: 0,
                        t: 1.05,
                    },
                ]
            } else {
                Vec::new()
            }
        }));
        let mut output = Vec::new();
        let result = run(
            &mut client,
            VoiceParts {
                mic: &mut mic,
                asr: &mut asr,
                speaker: &mut speaker,
                indicator: &mut indicator,
                hotkey: &mut hotkey,
                output: &mut |l| output.push(l),
                task_budget: Duration::from_secs(30),
            },
        );
        assert!(result.is_ok(), "{result:?} {output:?}");
        assert!(client.stopped());
        assert!(speaker.spoken.is_empty());
        assert_eq!(asr.calls, 0, "no utterance reaches the transcriber while paused");
        assert_eq!(
            indicator.states,
            [
                IndicatorState::Listening,
                IndicatorState::Hidden,
                IndicatorState::Listening,
                IndicatorState::Hidden
            ],
            "{output:?}"
        );
        assert!(output.iter().any(|l| l.contains("voice: voice off")), "{output:?}");
        assert!(output.iter().any(|l| l.contains("voice: voice on")), "{output:?}");
    }
}
