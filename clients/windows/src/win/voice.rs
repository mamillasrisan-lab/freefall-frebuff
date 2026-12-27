//! The real Windows voice parts: microphone through cpal, offline
//! speech-to-text through Vosk (`libvosk.dll`, loaded at run time), speech
//! through SAPI (`ISpVoice`), and the first-use model download through
//! WinHTTP. Everything that decides something is in `crate::voice`.

use std::collections::VecDeque;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, SampleFormat, Stream, StreamConfig};
use windows::Win32::Foundation::{GetLastError, HMODULE, WAIT_OBJECT_0};
use windows::Win32::Media::Speech::{ISpVoice, SPF_ASYNC, SPF_IS_NOT_XML, SPF_PURGEBEFORESPEAK};
use windows::Win32::Networking::WinHttp::{
    INTERNET_DEFAULT_HTTPS_PORT, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE,
    WINHTTP_OPTION_REDIRECT_POLICY, WINHTTP_OPTION_REDIRECT_POLICY_DEFAULT, WINHTTP_QUERY_FLAG_NUMBER,
    WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest,
    WinHttpQueryDataAvailable, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetOption, WinHttpSetTimeouts,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LoadLibraryExW, LoadLibraryW,
};
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::core::{GUID, PCSTR, PCWSTR};

use crate::voice::{self, Asr, Mic, ModelSpec, Resampler, Speaker};
use crate::win::indicator::Indicator;

/// CLSID_SpVoice (SAPI 5): the built-in Windows speech voice.
const CLSID_SP_VOICE: GUID = GUID::from_u128(0x96749377_3391_11d2_9ee3_00c04f797396);
/// Model download cap so a broken server cannot fill the disk.
const MAX_DOWNLOAD_BYTES: u64 = 128 * 1024 * 1024;

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

// --- microphone (cpal) -----------------------------------------------------

enum MicMsg {
    Samples(Vec<f32>),
    Error(String),
}

fn build_mic_stream<T>(
    device: &Device,
    config: &StreamConfig,
    channels: u16,
    rate: u32,
    to_f32: fn(T) -> f32,
    tx: Sender<MicMsg>,
) -> Result<Stream, String>
where
    T: cpal::SizedSample + Send + 'static,
{
    let channels = channels.max(1) as usize;
    let mut resampler = Resampler::new(rate);
    let mut mono = Vec::new();
    let mut out = Vec::new();
    let err_tx = tx.clone();
    // SAFETY: cpal's typed builder checks the sample type against the format.
    device
        .build_input_stream::<T, _, _>(
            *config,
            move |data: &[T], _: &cpal::InputCallbackInfo| {
                mono.clear();
                for frame in data.chunks_exact(channels) {
                    let sum: f32 = frame.iter().map(|s| to_f32(*s)).sum();
                    mono.push(sum / channels as f32);
                }
                out.clear();
                resampler.push(&mono, &mut out);
                if !out.is_empty() {
                    let _ = tx.send(MicMsg::Samples(out.clone()));
                }
            },
            move |err| {
                // A dropout is not fatal; a lost or refused device ends the run.
                if matches!(err.kind(), cpal::ErrorKind::Xrun | cpal::ErrorKind::RealtimeDenied) {
                    return;
                }
                let _ = err_tx.send(MicMsg::Error(format!("voice: microphone: {err}")));
            },
            None,
        )
        .map_err(|e| format!("voice: cannot open the microphone: {e}"))
}

/// The default microphone through cpal, resampled to 16 kHz mono. `new`
/// checks a device exists but does not open the stream (no capture until
/// voice mode listens).
pub struct CpalMic {
    device: Device,
    config: StreamConfig,
    format: SampleFormat,
    channels: u16,
    rate: u32,
    rx: Option<Receiver<MicMsg>>,
    stream: Option<Stream>,
}

impl CpalMic {
    pub fn new() -> Result<CpalMic, String> {
        let device = cpal::default_host()
            .default_input_device()
            .ok_or("voice: no microphone found (no default input device)")?;
        let supported = device
            .default_input_config()
            .map_err(|e| format!("voice: microphone: {e}"))?;
        Ok(CpalMic {
            device,
            config: supported.config(),
            format: supported.sample_format(),
            channels: supported.channels(),
            rate: supported.sample_rate(),
            rx: None,
            stream: None,
        })
    }
}

impl Mic for CpalMic {
    fn start(&mut self) -> Result<(), String> {
        self.stop();
        let (tx, rx) = channel::<MicMsg>();
        let (device, config, channels, rate) = (&self.device, &self.config, self.channels, self.rate);
        let stream = match self.format {
            SampleFormat::F32 => build_mic_stream::<f32>(device, config, channels, rate, |s| s, tx)?,
            SampleFormat::I16 => build_mic_stream::<i16>(device, config, channels, rate, |s| s as f32 / 32768.0, tx)?,
            SampleFormat::U16 => {
                build_mic_stream::<u16>(device, config, channels, rate, |s| (s as f32 - 32768.0) / 32768.0, tx)?
            }
            SampleFormat::I32 => {
                build_mic_stream::<i32>(device, config, channels, rate, |s| s as f32 / 2_147_483_648.0, tx)?
            }
            SampleFormat::U32 => build_mic_stream::<u32>(
                device,
                config,
                channels,
                rate,
                |s| (s as f32 - 2_147_483_648.0) / 2_147_483_648.0,
                tx,
            )?,
            SampleFormat::F64 => build_mic_stream::<f64>(device, config, channels, rate, |s| s as f32, tx)?,
            SampleFormat::I8 => build_mic_stream::<i8>(device, config, channels, rate, |s| s as f32 / 128.0, tx)?,
            SampleFormat::U8 => {
                build_mic_stream::<u8>(device, config, channels, rate, |s| (s as f32 - 128.0) / 128.0, tx)?
            }
            other => return Err(format!("voice: unsupported microphone sample format {other:?}")),
        };
        stream
            .play()
            .map_err(|e| format!("voice: cannot start the microphone: {e}"))?;
        self.rx = Some(rx);
        self.stream = Some(stream);
        Ok(())
    }

    fn read(&mut self, timeout: Duration) -> Result<Option<Vec<f32>>, String> {
        let Some(rx) = &self.rx else {
            std::thread::sleep(timeout.min(Duration::from_millis(10)));
            return Ok(None);
        };
        match rx.recv_timeout(timeout) {
            Ok(MicMsg::Samples(samples)) => Ok(Some(samples)),
            Ok(MicMsg::Error(e)) => Err(e),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err("voice: the microphone stream ended".into()),
        }
    }

    fn stop(&mut self) {
        self.stream = None;
        self.rx = None;
    }
}

// --- speech to text (Vosk, loaded at run time) ------------------------------

type VoskModel = c_void;
type VoskRecognizer = c_void;

struct VoskApi {
    lib: HMODULE,
    set_log_level: unsafe extern "C" fn(c_int),
    model_new: unsafe extern "C" fn(*const c_char) -> *mut VoskModel,
    model_free: unsafe extern "C" fn(*mut VoskModel),
    recognizer_new: unsafe extern "C" fn(*mut VoskModel, f32) -> *mut VoskRecognizer,
    recognizer_accept_waveform: unsafe extern "C" fn(*mut VoskRecognizer, *const c_char, c_int) -> c_int,
    recognizer_final_result: unsafe extern "C" fn(*mut VoskRecognizer) -> *const c_char,
    recognizer_free: unsafe extern "C" fn(*mut VoskRecognizer),
}

/// SAFETY: `lib` is a loaded module and `name` is a NUL-terminated symbol
/// name; the caller names the exact Vosk C signature for `T`.
unsafe fn symbol<T: Copy>(lib: HMODULE, name: &[u8], what: &str) -> Result<T, String> {
    // SAFETY: GetProcAddress reads the NUL-terminated name and returns the
    // symbol pointer or null.
    let proc = unsafe { GetProcAddress(lib, PCSTR(name.as_ptr())) }.ok_or_else(|| {
        format!(
            "voice: {what} has no {}",
            String::from_utf8_lossy(&name[..name.len() - 1])
        )
    })?;
    if std::mem::size_of::<T>() != std::mem::size_of::<usize>() {
        return Err("voice: bad Vosk symbol type".into());
    }
    // SAFETY: function pointers and FARPROC are one pointer wide; T is the
    // documented C signature of this symbol (x64 has one calling convention).
    Ok(unsafe { std::mem::transmute_copy(&proc) })
}

fn load_vosk() -> Result<VoskApi, String> {
    let path: Option<PathBuf> = if let Some(p) = std::env::var_os("FREEFALL_VOSK_DLL").filter(|p| !p.is_empty()) {
        Some(PathBuf::from(p))
    } else {
        std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|dir| dir.join("libvosk.dll")))
            .filter(|p| p.is_file())
    };
    // SAFETY: LoadLibrary* loads a DLL by name; the strings outlive the call.
    let (loaded, what) = unsafe {
        match &path {
            Some(p) => {
                let w = wide(&p.to_string_lossy());
                (
                    LoadLibraryExW(
                        PCWSTR(w.as_ptr()),
                        None,
                        LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
                    ),
                    p.display().to_string(),
                )
            }
            None => {
                let w = wide("libvosk.dll");
                (LoadLibraryW(PCWSTR(w.as_ptr())), "libvosk.dll".to_string())
            }
        }
    };
    let lib = loaded.map_err(|e| {
        format!(
            "voice: cannot load the Vosk library {what}: {e} (put libvosk.dll next to freefall-windows.exe, \
             on PATH, or set FREEFALL_VOSK_DLL; the MSI ships it in bin\\)"
        )
    })?;
    // SAFETY: every symbol below has the signature of the Vosk C API.
    let api = (|| -> Result<VoskApi, String> {
        unsafe {
            Ok(VoskApi {
                lib,
                set_log_level: symbol(lib, b"vosk_set_log_level\0", &what)?,
                model_new: symbol(lib, b"vosk_model_new\0", &what)?,
                model_free: symbol(lib, b"vosk_model_free\0", &what)?,
                recognizer_new: symbol(lib, b"vosk_recognizer_new\0", &what)?,
                recognizer_accept_waveform: symbol(lib, b"vosk_recognizer_accept_waveform\0", &what)?,
                recognizer_final_result: symbol(lib, b"vosk_recognizer_final_result\0", &what)?,
                recognizer_free: symbol(lib, b"vosk_recognizer_free\0", &what)?,
            })
        }
    })();
    if api.is_err() {
        // SAFETY: the library was loaded above and no Vosk object exists yet.
        unsafe {
            let _ = windows::Win32::Foundation::FreeLibrary(lib);
        }
    }
    api
}

/// Vosk, offline on the CPU, through the DLL's C API loaded at run time (no
/// import table entry; the DLL is in `bin\` of the MSI).
pub struct VoskAsr {
    api: VoskApi,
    model: *mut VoskModel,
}

// SAFETY: the Vosk model is only used from the one thread that owns VoskAsr.
unsafe impl Send for VoskAsr {}

impl VoskAsr {
    pub fn new(model_dir: &Path) -> Result<VoskAsr, String> {
        let api = load_vosk()?;
        // SAFETY: plain C API calls on the freshly loaded DLL.
        unsafe {
            (api.set_log_level)(-1);
            let path = CString::new(model_dir.to_string_lossy().as_bytes())
                .map_err(|_| "voice: the model path has a NUL byte".to_string())?;
            let model = (api.model_new)(path.as_ptr());
            if model.is_null() {
                let _ = windows::Win32::Foundation::FreeLibrary(api.lib);
                return Err(format!(
                    "voice: Vosk could not load the model at {} (is FREEFALL_VOSK_MODEL or the cache complete?)",
                    model_dir.display()
                ));
            }
            Ok(VoskAsr { api, model })
        }
    }
}

impl Asr for VoskAsr {
    fn transcribe(&mut self, pcm: &[i16]) -> Result<String, String> {
        if pcm.is_empty() {
            return Ok(String::new());
        }
        // SAFETY: model and recognizer are live Vosk objects; the PCM slice is
        // 16-bit samples sent as little-endian bytes with its exact length.
        unsafe {
            let rec = (self.api.recognizer_new)(self.model, voice::SAMPLE_RATE as f32);
            if rec.is_null() {
                return Err("voice: Vosk could not create a recognizer".into());
            }
            let ptr = pcm.as_ptr() as *const c_char;
            let bytes = std::mem::size_of_val(pcm);
            let mut offset = 0usize;
            while offset < bytes {
                let chunk = (bytes - offset).min(4096);
                let _ = (self.api.recognizer_accept_waveform)(rec, ptr.add(offset), chunk as c_int);
                offset += chunk;
            }
            let raw = (self.api.recognizer_final_result)(rec);
            let json = if raw.is_null() {
                String::new()
            } else {
                CStr::from_ptr(raw).to_string_lossy().into_owned()
            };
            (self.api.recognizer_free)(rec);
            let value: serde_json::Value =
                serde_json::from_str(&json).map_err(|e| format!("voice: bad Vosk result: {e}"))?;
            Ok(value["text"].as_str().unwrap_or_default().trim().to_string())
        }
    }
}

impl Drop for VoskAsr {
    fn drop(&mut self) {
        // SAFETY: frees the model, then unloads the DLL that owns it.
        unsafe {
            if !self.model.is_null() {
                (self.api.model_free)(self.model);
            }
            let _ = windows::Win32::Foundation::FreeLibrary(self.api.lib);
        }
    }
}

/// Where downloaded models are cached: `%LOCALAPPDATA%\Freefall\models`.
pub fn model_cache_dir() -> Result<PathBuf, String> {
    if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(local).join("Freefall").join("models"));
    }
    if let Some(profile) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(profile)
            .join("AppData")
            .join("Local")
            .join("Freefall")
            .join("models"));
    }
    Err("voice: cannot find LOCALAPPDATA for the Vosk model cache".into())
}

/// Fetch `url` (https) to `dest` with WinHTTP. The caller checks size and
/// SHA-256 before using the file.
fn download(url: &str, dest: &Path) -> Result<(), String> {
    let rest = url
        .strip_prefix("https://")
        .ok_or("voice: the model URL must use https://")?;
    let (host, path) = match rest.split_once('/') {
        Some((host, rest)) => (host, format!("/{rest}")),
        None => (rest, "/".to_string()),
    };
    if host.is_empty() {
        return Err("voice: the model URL has no host".into());
    }
    let host_w = wide(host);
    let path_w = wide(&path);
    let agent_w = wide("Freefall voice model download");
    let get_w = wide("GET");

    struct Handle(*mut c_void);
    impl Drop for Handle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: closes a WinHTTP handle created by this function.
                unsafe {
                    let _ = WinHttpCloseHandle(self.0);
                }
            }
        }
    }

    // SAFETY: every WinHTTP handle is closed by Handle's Drop; the wide
    // strings and buffers outlive each call.
    unsafe {
        let session = Handle(WinHttpOpen(
            PCWSTR(agent_w.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        ));
        if session.0.is_null() {
            return Err(format!("WinHttpOpen: Windows error {}", GetLastError().0));
        }
        let _ = WinHttpSetTimeouts(session.0, 15_000, 15_000, 30_000, 60_000);
        let connect = Handle(WinHttpConnect(
            session.0,
            PCWSTR(host_w.as_ptr()),
            INTERNET_DEFAULT_HTTPS_PORT,
            0,
        ));
        if connect.0.is_null() {
            return Err(format!("WinHttpConnect: Windows error {}", GetLastError().0));
        }
        let request = Handle(WinHttpOpenRequest(
            connect.0,
            PCWSTR(get_w.as_ptr()),
            PCWSTR(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        ));
        if request.0.is_null() {
            return Err(format!("WinHttpOpenRequest: Windows error {}", GetLastError().0));
        }
        // Follow redirects under the default policy (no https -> http); the
        // pinned SHA-256 is what trusts the downloaded bytes.
        let policy: u32 = WINHTTP_OPTION_REDIRECT_POLICY_DEFAULT;
        let _ = WinHttpSetOption(
            Some(request.0 as *const c_void),
            WINHTTP_OPTION_REDIRECT_POLICY,
            Some(std::slice::from_raw_parts(
                (&policy as *const u32).cast::<u8>(),
                std::mem::size_of::<u32>(),
            )),
        );
        WinHttpSendRequest(request.0, None, None, 0, 0, 0).map_err(|e| format!("WinHttpSendRequest: {e}"))?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut()).map_err(|e| format!("WinHttpReceiveResponse: {e}"))?;
        let mut status: u32 = 0;
        let mut len = std::mem::size_of::<u32>() as u32;
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&mut status as *mut u32).cast::<c_void>()),
            &mut len,
            std::ptr::null_mut(),
        )
        .map_err(|e| format!("WinHttpQueryHeaders: {e}"))?;
        if status != 200 {
            return Err(format!("server answered HTTP {status} for {url}"));
        }
        let mut file = File::create(dest).map_err(|e| format!("cannot create {}: {e}", dest.display()))?;
        let mut buf = vec![0u8; 65_536];
        let mut total: u64 = 0;
        loop {
            let mut available: u32 = 0;
            WinHttpQueryDataAvailable(request.0, &mut available)
                .map_err(|e| format!("WinHttpQueryDataAvailable: {e}"))?;
            if available == 0 {
                break;
            }
            let want = available.min(buf.len() as u32) as usize;
            let mut read: u32 = 0;
            WinHttpReadData(request.0, buf.as_mut_ptr().cast::<c_void>(), want as u32, &mut read)
                .map_err(|e| format!("WinHttpReadData: {e}"))?;
            if read == 0 {
                break;
            }
            file.write_all(&buf[..read as usize])
                .map_err(|e| format!("cannot write {}: {e}", dest.display()))?;
            total += read as u64;
            if total > MAX_DOWNLOAD_BYTES {
                return Err(format!("download of {url} is larger than {MAX_DOWNLOAD_BYTES} bytes"));
            }
        }
        file.flush()
            .map_err(|e| format!("cannot write {}: {e}", dest.display()))?;
    }
    Ok(())
}

/// Download the model on first use (size and SHA-256 checked), unpack it
/// safely, and open Vosk on it. Announces the download before it starts.
pub fn open_asr(output: &mut dyn FnMut(String)) -> Result<VoskAsr, String> {
    let cache = model_cache_dir()?;
    let env_dir = std::env::var_os(voice::MODEL_DIR_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let mut fetch = |part: &Path, _: &ModelSpec| download(voice::MODEL.url, part);
    let model = voice::ensure_model(&voice::MODEL, &cache, env_dir, &mut fetch, output)?;
    output(format!("voice: loading the Vosk model from {}", model.display()));
    VoskAsr::new(&model)
}

// --- speech (SAPI ISpVoice on a worker thread) ------------------------------

enum SpeechMsg {
    Speak(String),
    Stop,
    Quit,
}

/// Windows SAPI speech on a worker thread that owns the COM voice: queued
/// replies are spoken in order, `stop` purges at once, and `Drop` waits for
/// the thread to end.
pub struct SapiSpeaker {
    tx: Option<Sender<SpeechMsg>>,
    speaking: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl SapiSpeaker {
    pub fn new() -> Result<SapiSpeaker, String> {
        let (tx, rx) = channel::<SpeechMsg>();
        let (ready_tx, ready_rx) = channel::<Result<(), String>>();
        let speaking = Arc::new(AtomicBool::new(false));
        let worker_speaking = speaking.clone();
        let join = std::thread::Builder::new()
            .name("freefall-voice-speech".into())
            .spawn(move || speech_thread(rx, worker_speaking, ready_tx))
            .map_err(|e| format!("voice: speech: {e}"))?;
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(SapiSpeaker {
                tx: Some(tx),
                speaking,
                join: Some(join),
            }),
            Ok(Err(e)) => {
                let _ = join.join();
                Err(e)
            }
            Err(_) => {
                let _ = tx.send(SpeechMsg::Quit);
                let _ = join.join();
                Err("voice: speech: the speech thread did not start".into())
            }
        }
    }
}

impl Speaker for SapiSpeaker {
    fn speak(&mut self, text: &str) -> Result<(), String> {
        if text.trim().is_empty() {
            return Ok(());
        }
        let Some(tx) = &self.tx else {
            return Err("voice: speech is stopped".into());
        };
        tx.send(SpeechMsg::Speak(text.to_string()))
            .map_err(|_| "voice: the speech thread ended".to_string())
    }

    fn is_speaking(&self) -> bool {
        self.speaking.load(Ordering::SeqCst)
    }

    fn stop(&mut self) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(SpeechMsg::Stop);
        }
    }
}

impl Drop for SapiSpeaker {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(SpeechMsg::Quit);
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn speech_thread(rx: Receiver<SpeechMsg>, speaking: Arc<AtomicBool>, ready: Sender<Result<(), String>>) {
    // SAFETY: COM apartment for this worker thread only; paired with CoUninitialize.
    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        if hr.is_err() {
            let _ = ready.send(Err(format!("voice: speech: COM: {}", windows::core::Error::from(hr))));
            return;
        }
        let voice: ISpVoice = match CoCreateInstance(&CLSID_SP_VOICE, None, CLSCTX_INPROC_SERVER) {
            Ok(voice) => voice,
            Err(e) => {
                let _ = ready.send(Err(format!("voice: speech: Windows SAPI voice is not available: {e}")));
                CoUninitialize();
                return;
            }
        };
        let _ = voice.SetVolume(100);
        // The voice owns this event: docs say never CloseHandle it. It is
        // signaled when all queued speech has finished.
        let complete = voice.SpeakCompleteEvent();
        if complete.is_invalid() {
            eprintln!("voice: speech: SAPI returned no completion event; speech state may lag");
        }
        let _ = ready.send(Ok(()));
        let mut queue: VecDeque<String> = VecDeque::new();
        let mut speaking_now = false;
        let purge = || {
            let _ = voice.Speak(PCWSTR::null(), (SPF_PURGEBEFORESPEAK.0 | SPF_ASYNC.0) as u32, None);
        };
        loop {
            let msg = if speaking_now {
                match rx.recv_timeout(Duration::from_millis(20)) {
                    Ok(msg) => Some(msg),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => Some(SpeechMsg::Quit),
                }
            } else {
                match rx.recv() {
                    Ok(msg) => Some(msg),
                    Err(_) => Some(SpeechMsg::Quit),
                }
            };
            match msg {
                Some(SpeechMsg::Speak(text)) => queue.push_back(text),
                Some(SpeechMsg::Stop) => {
                    queue.clear();
                    if speaking_now {
                        purge();
                        speaking_now = false;
                    }
                }
                Some(SpeechMsg::Quit) => {
                    if speaking_now {
                        purge();
                    }
                    break;
                }
                None => {}
            }
            if !speaking_now {
                if let Some(text) = queue.pop_front() {
                    let text_w = wide(&text);
                    let flags = (SPF_ASYNC.0 | SPF_IS_NOT_XML.0) as u32;
                    match voice.Speak(PCWSTR(text_w.as_ptr()), flags, None) {
                        Ok(()) => speaking_now = true,
                        Err(e) => eprintln!("voice: speech: {e}"),
                    }
                }
            }
            if speaking_now && !complete.is_invalid() && WaitForSingleObject(complete, 0) == WAIT_OBJECT_0 {
                speaking_now = false;
            }
            speaking.store(speaking_now || !queue.is_empty(), Ordering::SeqCst);
        }
        speaking.store(false, Ordering::SeqCst);
        drop(voice);
        CoUninitialize();
    }
}

// --- the real voice parts together -----------------------------------------

/// The real microphone, transcriber, speaker and indicator for one run.
pub struct RealVoice {
    pub mic: CpalMic,
    pub asr: VoskAsr,
    pub speaker: SapiSpeaker,
    pub indicator: Indicator,
}

/// Build the real parts after consent: microphone, loaded model, SAPI voice
/// and the indicator window. The microphone stream and the indicator stay
/// off until the voice loop starts listening.
pub fn parts(output: &mut dyn FnMut(String)) -> Result<RealVoice, String> {
    let asr = open_asr(output)?;
    let mic = CpalMic::new()?;
    let speaker = SapiSpeaker::new()?;
    let indicator = Indicator::start()?;
    Ok(RealVoice {
        mic,
        asr,
        speaker,
        indicator,
    })
}
