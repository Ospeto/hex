//! Persistent Python sidecar for offline Nara SAR Burmese/English speech
//! recognition (`YeeNyunn/nara-sar`, Apache-2.0).

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use color_eyre::eyre::{Result, WrapErr, bail, eyre};
use serde::{Deserialize, Serialize};

use crate::personal_commands::process::{ProcessTree, isolate_process_group};
use crate::transcription::models::TranscriptionSelection;

const EMBEDDED_WORKER: &str = include_str!("../../scripts/nara_sar_worker.py");
const DEFAULT_THREADS: usize = 2;
const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_TRANSCRIBE_TIMEOUT_BASE: Duration = Duration::from_secs(30);
const TRANSCRIBE_SECONDS_PER_AUDIO_SECOND: u64 = 6;
const PING_TIMEOUT: Duration = Duration::from_secs(5);
const SHUTDOWN_GRACE: Duration = Duration::from_millis(500);
const STDERR_TAIL_LINES: usize = 20;
const CHUNK_FLOATS: usize = 4096;

pub const REQUIRED_MODEL_FILES: &[&str] = &[
    "onnx/acoustic.onnx",
    "language.lm",
    "tokenizer.model",
    "sar.json",
    "config.json",
    "sar_decoder.py",
    "sar_syllables.py",
    "transcribe.py",
    "LICENSE",
    "NOTICE",
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WorkerSource {
    Explicit(PathBuf),
    Resolved(PathBuf),
    Embedded(PathBuf),
}

impl WorkerSource {
    pub fn path(&self) -> &Path {
        match self {
            Self::Explicit(path) | Self::Resolved(path) | Self::Embedded(path) => path,
        }
    }
}

#[derive(Clone, Debug)]
pub struct NaraSarConfig {
    pub model_dir: PathBuf,
    pub python: PathBuf,
    pub worker: WorkerSource,
    pub threads: usize,
    pub startup_timeout: Duration,
    pub transcribe_timeout_base: Duration,
}

impl NaraSarConfig {
    pub fn resolve() -> Result<Self> {
        let default_models_dir = crate::transcription::models::models_dir()?;
        Self::resolve_with(&default_models_dir, |key| {
            std::env::var(key)
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
    }

    fn resolve_with(models_root: &Path, env: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let model_dir = env("HEX_NARA_SAR_MODEL_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| models_root.join("nara-sar"));
        let python = env("HEX_NARA_SAR_PYTHON")
            .map(PathBuf::from)
            .unwrap_or_else(|| default_python_path(&model_dir));
        let worker = if let Some(explicit) = env("HEX_NARA_SAR_WORKER") {
            WorkerSource::Explicit(PathBuf::from(explicit))
        } else if let Some(found) = resolve_existing_worker_script() {
            WorkerSource::Resolved(found)
        } else {
            WorkerSource::Embedded(model_dir.join("nara_sar_worker.py"))
        };
        let threads = env("HEX_NARA_SAR_THREADS")
            .and_then(|value| value.parse::<usize>().ok())
            .map_or(DEFAULT_THREADS, |count| count.clamp(1, 32));
        let startup_timeout = env("HEX_NARA_SAR_STARTUP_TIMEOUT_MS")
            .and_then(|value| value.parse::<u64>().ok())
            .map_or(DEFAULT_STARTUP_TIMEOUT, Duration::from_millis);
        let transcribe_timeout_base = env("HEX_NARA_SAR_TRANSCRIBE_TIMEOUT_MS")
            .and_then(|value| value.parse::<u64>().ok())
            .map_or(DEFAULT_TRANSCRIBE_TIMEOUT_BASE, Duration::from_millis);
        Ok(Self {
            model_dir,
            python,
            worker,
            threads,
            startup_timeout,
            transcribe_timeout_base,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NaraSarReadiness {
    Ready {
        model_dir: PathBuf,
        python: PathBuf,
        worker: PathBuf,
    },
    MissingModelFiles {
        model_dir: PathBuf,
        missing: Vec<&'static str>,
    },
    MissingPython {
        model_dir: PathBuf,
        expected_python: PathBuf,
    },
    MissingWorker {
        expected_worker: PathBuf,
    },
}

impl NaraSarReadiness {
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }

    pub fn actionable_message(&self) -> Option<String> {
        match self {
            Self::Ready { .. } => None,
            Self::MissingModelFiles { model_dir, missing } => Some(format!(
                "Nara SAR model files are missing in {} ({}). Run ./scripts/setup-nara-sar.sh to download the weights and set up the Python environment.",
                model_dir.display(),
                missing.join(", ")
            )),
            Self::MissingPython {
                model_dir,
                expected_python,
            } => Some(format!(
                "Nara SAR Python environment not found at {} (expected in {}). Run ./scripts/setup-nara-sar.sh to create the Python 3.11 venv and install onnxruntime.",
                expected_python.display(),
                model_dir.display()
            )),
            Self::MissingWorker { expected_worker } => Some(format!(
                "Nara SAR worker script not found at {}.",
                expected_worker.display()
            )),
        }
    }
}

pub fn readiness() -> NaraSarReadiness {
    match NaraSarConfig::resolve() {
        Ok(config) => readiness_in(&config),
        Err(_) => NaraSarReadiness::MissingModelFiles {
            model_dir: PathBuf::from("models/nara-sar"),
            missing: REQUIRED_MODEL_FILES.to_vec(),
        },
    }
}

pub fn readiness_in(config: &NaraSarConfig) -> NaraSarReadiness {
    let missing: Vec<&'static str> = REQUIRED_MODEL_FILES
        .iter()
        .copied()
        .filter(|rel| !config.model_dir.join(rel).is_file())
        .collect();
    if !missing.is_empty() {
        return NaraSarReadiness::MissingModelFiles {
            model_dir: config.model_dir.clone(),
            missing,
        };
    }
    if !python_exists(&config.python) {
        return NaraSarReadiness::MissingPython {
            model_dir: config.model_dir.clone(),
            expected_python: config.python.clone(),
        };
    }
    if let WorkerSource::Explicit(path) | WorkerSource::Resolved(path) = &config.worker
        && !path.is_file()
    {
        return NaraSarReadiness::MissingWorker {
            expected_worker: path.clone(),
        };
    }
    NaraSarReadiness::Ready {
        model_dir: config.model_dir.clone(),
        python: config.python.clone(),
        worker: config.worker.path().to_path_buf(),
    }
}

pub fn is_ready() -> bool {
    readiness().is_ready()
}

pub fn require_ready() -> Result<NaraSarConfig> {
    let config = NaraSarConfig::resolve()?;
    require_ready_with(&config)?;
    Ok(config)
}

pub fn require_ready_with(config: &NaraSarConfig) -> Result<()> {
    if let Some(message) = readiness_in(config).actionable_message() {
        bail!("{message}");
    }
    Ok(())
}

pub fn model_dir() -> Result<PathBuf> {
    Ok(NaraSarConfig::resolve()?.model_dir)
}

fn default_python_path(model_dir: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        model_dir.join(".venv").join("Scripts").join("python.exe")
    }
    #[cfg(not(windows))]
    {
        let bin = model_dir.join(".venv").join("bin");
        let python = bin.join("python");
        if python.is_file() {
            python
        } else {
            let python3 = bin.join("python3");
            if python3.is_file() { python3 } else { python }
        }
    }
}

fn python_exists(python: &Path) -> bool {
    if python.is_file() {
        return true;
    }
    // Allow an explicit bare executable name (such as `python3`) via PATH lookup.
    if python.components().count() == 1
        && let Some(path_var) = std::env::var_os("PATH")
    {
        return std::env::split_paths(&path_var).any(|dir| {
            let candidate = dir.join(python);
            #[cfg(windows)]
            {
                candidate.is_file()
                    || (python.extension().is_none() && candidate.with_extension("exe").is_file())
            }
            #[cfg(not(windows))]
            {
                candidate.is_file()
            }
        });
    }
    false
}

fn resolve_existing_worker_script() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        let beside = exe_dir.join("nara_sar_worker.py");
        if beside.is_file() {
            return Some(beside);
        }
        let in_scripts = exe_dir.join("scripts").join("nara_sar_worker.py");
        if in_scripts.is_file() {
            return Some(in_scripts);
        }
        if let Some(contents_dir) = exe_dir.parent() {
            let resources = contents_dir.join("Resources").join("nara_sar_worker.py");
            if resources.is_file() {
                return Some(resources);
            }
        }
    }
    let manifest_worker = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("scripts")
        .join("nara_sar_worker.py");
    manifest_worker.is_file().then_some(manifest_worker)
}

fn ensure_worker_script(source: &WorkerSource) -> Result<PathBuf> {
    match source {
        WorkerSource::Explicit(path) | WorkerSource::Resolved(path) => {
            if !path.is_file() {
                bail!("Nara SAR worker script not found at {}", path.display());
            }
            Ok(path.clone())
        }
        WorkerSource::Embedded(path) => {
            let needs_write = match std::fs::read_to_string(path) {
                Ok(existing) => existing != EMBEDDED_WORKER,
                Err(_) => true,
            };
            if needs_write {
                crate::durable::write(path, EMBEDDED_WORKER.as_bytes()).wrap_err_with(|| {
                    format!("could not write Nara SAR worker to {}", path.display())
                })?;
            }
            Ok(path.clone())
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum WorkerRequest {
    Ping { id: u64 },
    Transcribe { id: u64, samples: usize },
    Shutdown { id: u64 },
}

#[derive(Debug, Deserialize)]
struct WorkerMessage {
    event: Option<String>,
    id: Option<u64>,
    ok: Option<bool>,
    text: Option<String>,
    error: Option<String>,
}

enum RequestError {
    Crashed(String),
    TimedOut(String),
    Failed(String),
}

struct SidecarProcess {
    child: Child,
    tree: ProcessTree,
    stdin: Option<ChildStdin>,
    stdout_rx: Receiver<Result<WorkerMessage, String>>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    stdout_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
    next_id: u64,
}

impl SidecarProcess {
    fn spawn(config: &NaraSarConfig) -> Result<Self> {
        let worker_path = ensure_worker_script(&config.worker)?;
        let mut command = crate::desktop::background_process::command(&config.python);
        command
            .arg(&worker_path)
            .arg("--model-dir")
            .arg(&config.model_dir)
            .arg("--threads")
            .arg(config.threads.to_string())
            .env("PYTHONUNBUFFERED", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        isolate_process_group(&mut command);

        let mut child = command.spawn().wrap_err_with(|| {
            format!(
                "could not start Nara SAR Python worker ({} {})",
                config.python.display(),
                worker_path.display()
            )
        })?;
        let tree = match ProcessTree::of(&child) {
            Ok(tree) => tree,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error).wrap_err("could not attach process tree to Nara SAR worker");
            }
        };
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| eyre!("Nara SAR worker stdin pipe unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| eyre!("Nara SAR worker stdout pipe unavailable"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| eyre!("Nara SAR worker stderr pipe unavailable"))?;

        let (stdout_tx, stdout_rx) = mpsc::channel();
        let stdout_thread = thread::Builder::new()
            .name("nara-sar-stdout".into())
            .spawn(move || read_stdout(stdout, stdout_tx))
            .wrap_err("could not start Nara SAR stdout reader")?;

        let stderr_tail = Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_TAIL_LINES)));
        let stderr_tail_writer = stderr_tail.clone();
        let stderr_thread = thread::Builder::new()
            .name("nara-sar-stderr".into())
            .spawn(move || read_stderr(stderr, stderr_tail_writer))
            .wrap_err("could not start Nara SAR stderr reader")?;

        let mut process = Self {
            child,
            tree,
            stdin: Some(stdin),
            stdout_rx,
            stderr_tail,
            stdout_thread: Some(stdout_thread),
            stderr_thread: Some(stderr_thread),
            next_id: 1,
        };
        process.wait_ready(config.startup_timeout)?;
        Ok(process)
    }

    fn wait_ready(&mut self, timeout: Duration) -> Result<()> {
        match self.stdout_rx.recv_timeout(timeout) {
            Ok(Ok(msg)) if msg.event.as_deref() == Some("ready") => Ok(()),
            Ok(Ok(msg)) if msg.event.as_deref() == Some("error") => {
                let detail = msg.error.unwrap_or_else(|| "unknown startup error".into());
                let suffix = self.stderr_summary();
                bail!("Nara SAR worker failed to start: {detail}{suffix}");
            }
            Ok(Ok(other)) => {
                let suffix = self.stderr_summary();
                bail!("Nara SAR worker sent unexpected startup message: {other:?}{suffix}");
            }
            Ok(Err(error)) => {
                let suffix = self.stderr_summary();
                bail!("Nara SAR worker failed during startup: {error}{suffix}");
            }
            Err(RecvTimeoutError::Timeout) => {
                self.force_kill();
                let suffix = self.stderr_summary();
                bail!(
                    "Nara SAR worker timed out waiting for ready handshake after {} ms{suffix}",
                    timeout.as_millis()
                );
            }
            Err(RecvTimeoutError::Disconnected) => {
                let status = self
                    .child
                    .try_wait()
                    .ok()
                    .flatten()
                    .map(|status| format!(" ({status})"))
                    .unwrap_or_default();
                let suffix = self.stderr_summary();
                bail!("Nara SAR worker exited before becoming ready{status}{suffix}");
            }
        }
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn ping(&mut self, timeout: Duration) -> std::result::Result<(), RequestError> {
        let id = self.next_id;
        self.next_id += 1;
        let line = serde_json::to_string(&WorkerRequest::Ping { id })
            .map_err(|error| RequestError::Failed(error.to_string()))?;
        self.write_line(&line)?;
        let msg = self.recv_reply(id, timeout)?;
        if msg.ok == Some(true) {
            Ok(())
        } else {
            Err(RequestError::Failed(
                msg.error
                    .unwrap_or_else(|| "Nara SAR ping failed".to_owned()),
            ))
        }
    }

    fn transcribe(
        &mut self,
        samples: &[f32],
        timeout: Duration,
    ) -> std::result::Result<String, RequestError> {
        let id = self.next_id;
        self.next_id += 1;
        let header = serde_json::to_string(&WorkerRequest::Transcribe {
            id,
            samples: samples.len(),
        })
        .map_err(|error| RequestError::Failed(error.to_string()))?;
        self.write_line(&header)?;
        self.write_f32_le(samples)?;
        let msg = self.recv_reply(id, timeout)?;
        if msg.ok == Some(true) {
            Ok(msg.text.unwrap_or_default())
        } else {
            Err(RequestError::Failed(msg.error.unwrap_or_else(|| {
                "Nara SAR transcription failed".to_owned()
            })))
        }
    }

    fn write_line(&mut self, line: &str) -> std::result::Result<(), RequestError> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(RequestError::Crashed("worker stdin closed".into()));
        };
        if let Err(error) = stdin
            .write_all(line.as_bytes())
            .and_then(|()| stdin.write_all(b"\n"))
            .and_then(|()| stdin.flush())
        {
            return Err(RequestError::Crashed(format!(
                "could not send command to Nara SAR worker: {error}{}",
                self.stderr_summary()
            )));
        }
        Ok(())
    }

    fn write_f32_le(&mut self, samples: &[f32]) -> std::result::Result<(), RequestError> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(RequestError::Crashed("worker stdin closed".into()));
        };
        let mut bytes = Vec::with_capacity(CHUNK_FLOATS * 4);
        for chunk in samples.chunks(CHUNK_FLOATS) {
            bytes.clear();
            for &sample in chunk {
                bytes.extend_from_slice(&sample.to_le_bytes());
            }
            if let Err(error) = stdin.write_all(&bytes) {
                return Err(RequestError::Crashed(format!(
                    "could not send audio to Nara SAR worker: {error}{}",
                    self.stderr_summary()
                )));
            }
        }
        if let Err(error) = stdin.flush() {
            return Err(RequestError::Crashed(format!(
                "could not flush audio to Nara SAR worker: {error}{}",
                self.stderr_summary()
            )));
        }
        Ok(())
    }

    fn recv_reply(
        &mut self,
        expected_id: u64,
        timeout: Duration,
    ) -> std::result::Result<WorkerMessage, RequestError> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.force_kill();
                return Err(RequestError::TimedOut(format!(
                    "Nara SAR transcription timed out after {} ms{}",
                    timeout.as_millis(),
                    self.stderr_summary()
                )));
            }
            match self.stdout_rx.recv_timeout(remaining) {
                Ok(Ok(msg)) if msg.id == Some(expected_id) => return Ok(msg),
                Ok(Ok(msg)) => {
                    tracing::debug!(?msg, expected_id, "ignoring out-of-band Nara SAR message");
                }
                Ok(Err(error)) => {
                    return Err(RequestError::Crashed(format!(
                        "Nara SAR worker protocol failure: {error}{}",
                        self.stderr_summary()
                    )));
                }
                Err(RecvTimeoutError::Timeout) => {
                    self.force_kill();
                    return Err(RequestError::TimedOut(format!(
                        "Nara SAR transcription timed out after {} ms{}",
                        timeout.as_millis(),
                        self.stderr_summary()
                    )));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(RequestError::Crashed(format!(
                        "Nara SAR worker exited unexpectedly{}",
                        self.stderr_summary()
                    )));
                }
            }
        }
    }

    fn stderr_summary(&self) -> String {
        let lines = self
            .stderr_tail
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if lines.is_empty() {
            return String::new();
        }
        let joined = lines.iter().cloned().collect::<Vec<_>>().join(" | ");
        format!(" (stderr: {joined})")
    }

    fn force_kill(&mut self) {
        self.stdin.take();
        self.tree.kill();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for SidecarProcess {
    fn drop(&mut self) {
        if self.is_alive() {
            let id = self.next_id;
            if let Ok(line) = serde_json::to_string(&WorkerRequest::Shutdown { id })
                && let Some(stdin) = self.stdin.as_mut()
            {
                let _ = stdin.write_all(line.as_bytes());
                let _ = stdin.write_all(b"\n");
                let _ = stdin.flush();
            }
            self.stdin.take();
            let deadline = Instant::now() + SHUTDOWN_GRACE;
            while Instant::now() < deadline {
                if !self.is_alive() {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            if self.is_alive() {
                self.force_kill();
            }
        } else {
            self.stdin.take();
            let _ = self.child.wait();
        }
        if let Some(handle) = self.stdout_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }
}

fn read_stdout(
    stdout: std::process::ChildStdout,
    sender: mpsc::Sender<Result<WorkerMessage, String>>,
) {
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let parsed = serde_json::from_str::<WorkerMessage>(trimmed)
                    .map_err(|error| format!("invalid JSON from worker ({error}): {trimmed}"));
                if sender.send(parsed).is_err() {
                    break;
                }
            }
            Err(error) => {
                let _ = sender.send(Err(format!("stdout read error: {error}")));
                break;
            }
        }
    }
}

fn read_stderr(stderr: std::process::ChildStderr, tail: Arc<Mutex<VecDeque<String>>>) {
    let mut reader = BufReader::new(stderr);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                tracing::debug!(target: "nara_sar_worker", "{trimmed}");
                let mut guard = tail.lock().unwrap_or_else(|error| error.into_inner());
                if guard.len() >= STDERR_TAIL_LINES {
                    guard.pop_front();
                }
                guard.push_back(trimmed.to_owned());
            }
        }
    }
}

pub struct NaraSar {
    selection: TranscriptionSelection,
    config: NaraSarConfig,
    worker: Option<SidecarProcess>,
}

impl NaraSar {
    pub fn load(selection: &TranscriptionSelection) -> Result<Self> {
        let config = require_ready()?;
        Self::load_with(selection, config)
    }

    pub fn load_with(selection: &TranscriptionSelection, config: NaraSarConfig) -> Result<Self> {
        require_ready_with(&config)?;
        let worker = SidecarProcess::spawn(&config)?;
        Ok(Self {
            selection: selection.clone(),
            config,
            worker: Some(worker),
        })
    }

    pub fn selection(&self) -> &TranscriptionSelection {
        &self.selection
    }

    pub fn matches_selection(&self, selection: &TranscriptionSelection) -> bool {
        &self.selection == selection
    }

    pub(crate) fn set_selection(&mut self, selection: TranscriptionSelection) {
        self.selection = selection;
    }

    pub fn prewarm(&mut self) -> Result<()> {
        let worker = self.ensure_worker()?;
        match worker.ping(PING_TIMEOUT) {
            Ok(()) => Ok(()),
            Err(RequestError::Crashed(reason)) => {
                tracing::warn!(%reason, "Nara SAR worker crashed during prewarm; restarting");
                self.respawn()?;
                self.worker
                    .as_mut()
                    .expect("respawned worker")
                    .ping(PING_TIMEOUT)
                    .map_err(request_error_to_report)
            }
            Err(RequestError::TimedOut(reason)) => {
                self.worker = None;
                Err(eyre!(reason))
            }
            Err(RequestError::Failed(reason)) => Err(eyre!(reason)),
        }
    }

    pub fn transcribe(&mut self, samples: &[f32]) -> Result<String> {
        if samples.is_empty() {
            return Ok(String::new());
        }
        let timeout = self.transcribe_timeout(samples.len());
        let worker = self.ensure_worker()?;
        match worker.transcribe(samples, timeout) {
            Ok(text) => Ok(text),
            Err(RequestError::Crashed(reason)) => {
                tracing::warn!(%reason, "Nara SAR worker crashed during transcription; restarting once");
                self.respawn()?;
                self.worker
                    .as_mut()
                    .expect("respawned worker")
                    .transcribe(samples, timeout)
                    .map_err(request_error_to_report)
            }
            Err(RequestError::TimedOut(reason)) => {
                self.worker = None;
                Err(eyre!(reason))
            }
            Err(RequestError::Failed(reason)) => Err(eyre!(reason)),
        }
    }

    fn ensure_worker(&mut self) -> Result<&mut SidecarProcess> {
        let alive = self.worker.as_mut().is_some_and(SidecarProcess::is_alive);
        if !alive {
            if self.worker.is_some() {
                tracing::warn!("Nara SAR worker is no longer running; restarting");
            }
            self.respawn()?;
        }
        Ok(self.worker.as_mut().expect("active worker"))
    }

    fn respawn(&mut self) -> Result<()> {
        self.worker = None;
        self.worker = Some(SidecarProcess::spawn(&self.config)?);
        Ok(())
    }

    fn transcribe_timeout(&self, sample_count: usize) -> Duration {
        let audio_secs = (sample_count as u64).div_ceil(16_000);
        self.config.transcribe_timeout_base
            + Duration::from_secs(audio_secs.saturating_mul(TRANSCRIBE_SECONDS_PER_AUDIO_SECOND))
    }

    #[cfg(all(test, unix))]
    fn worker_pid(&self) -> Option<u32> {
        self.worker.as_ref().map(|worker| worker.child.id())
    }
}

fn request_error_to_report(error: RequestError) -> color_eyre::Report {
    match error {
        RequestError::Crashed(msg) | RequestError::TimedOut(msg) | RequestError::Failed(msg) => {
            eyre!(msg)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcription::models::TranscriptionModelId;
    use std::collections::HashMap;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hex-nara-sar-{label}-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn create_stub_model_files(model_dir: &Path) {
        for rel in REQUIRED_MODEL_FILES {
            let path = model_dir.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, b"stub").unwrap();
        }
    }

    fn find_system_python() -> PathBuf {
        #[cfg(windows)]
        let candidates = ["python.exe", "python3.exe"];
        #[cfg(not(windows))]
        let candidates = ["python3", "python"];
        for candidate in candidates {
            if let Some(paths) = std::env::var_os("PATH") {
                for dir in std::env::split_paths(&paths) {
                    let full = dir.join(candidate);
                    if full.is_file() {
                        return full;
                    }
                }
            }
        }
        panic!("python3 is required for mock NaraSar sidecar tests");
    }

    fn mock_config(root: &Path, script_body: &str) -> NaraSarConfig {
        let model_dir = root.join("models").join("nara-sar");
        create_stub_model_files(&model_dir);
        let script = root.join("mock_worker.py");
        fs::write(&script, script_body).unwrap();
        NaraSarConfig {
            model_dir,
            python: find_system_python(),
            worker: WorkerSource::Explicit(script),
            threads: 2,
            startup_timeout: Duration::from_secs(5),
            transcribe_timeout_base: Duration::from_secs(5),
        }
    }

    fn selection() -> TranscriptionSelection {
        TranscriptionSelection {
            model: TranscriptionModelId::NaraSar,
            language: "my".into(),
        }
    }

    #[test]
    fn readiness_reports_missing_model_files_python_and_worker_actionably() {
        let root = temp_dir("readiness");
        let model_dir = root.join("models").join("nara-sar");
        let cfg = NaraSarConfig {
            model_dir: model_dir.clone(),
            python: root.join("missing-python"),
            worker: WorkerSource::Explicit(root.join("missing-worker.py")),
            threads: 2,
            startup_timeout: Duration::from_secs(5),
            transcribe_timeout_base: Duration::from_secs(5),
        };
        let status = readiness_in(&cfg);
        assert!(!status.is_ready());
        let msg = status.actionable_message().unwrap();
        assert!(msg.contains("setup-nara-sar.sh"), "{msg}");
        assert!(msg.contains("onnx/acoustic.onnx"), "{msg}");

        create_stub_model_files(&model_dir);
        let status = readiness_in(&cfg);
        assert!(matches!(status, NaraSarReadiness::MissingPython { .. }));
        assert!(
            status
                .actionable_message()
                .unwrap()
                .contains("setup-nara-sar.sh")
        );

        let cfg = NaraSarConfig {
            python: find_system_python(),
            ..cfg
        };
        let status = readiness_in(&cfg);
        assert!(matches!(status, NaraSarReadiness::MissingWorker { .. }));

        fs::write(cfg.worker.path(), "# stub").unwrap();
        assert!(readiness_in(&cfg).is_ready());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn config_resolve_with_honors_overrides_and_defaults() {
        let models_root = PathBuf::from("/tmp/hex-models");
        let defaults = NaraSarConfig::resolve_with(&models_root, |_| None).unwrap();
        assert_eq!(defaults.model_dir, models_root.join("nara-sar"));
        assert_eq!(defaults.threads, DEFAULT_THREADS);

        let overrides = HashMap::from([
            ("HEX_NARA_SAR_MODEL_DIR", "/custom/nara"),
            ("HEX_NARA_SAR_PYTHON", "/custom/python"),
            ("HEX_NARA_SAR_WORKER", "/custom/worker.py"),
            ("HEX_NARA_SAR_THREADS", "99"),
            ("HEX_NARA_SAR_STARTUP_TIMEOUT_MS", "1234"),
            ("HEX_NARA_SAR_TRANSCRIBE_TIMEOUT_MS", "5678"),
        ]);
        let custom = NaraSarConfig::resolve_with(&models_root, |k| {
            overrides.get(k).map(|v| (*v).to_owned())
        })
        .unwrap();
        assert_eq!(custom.model_dir, PathBuf::from("/custom/nara"));
        assert_eq!(custom.python, PathBuf::from("/custom/python"));
        assert_eq!(
            custom.worker,
            WorkerSource::Explicit(PathBuf::from("/custom/worker.py"))
        );
        assert_eq!(custom.threads, 32);
        assert_eq!(custom.startup_timeout, Duration::from_millis(1234));
        assert_eq!(custom.transcribe_timeout_base, Duration::from_millis(5678));
    }

    const ECHO_MOCK_WORKER: &str = r#"
import json, os, struct, sys

marker = os.path.join(os.path.dirname(__file__), "starts.log")
with open(marker, "a", encoding="utf-8") as f:
    f.write(f"{os.getpid()}\n")

sys.stdout.write(json.dumps({"event": "ready", "checkpoint": "run3-step_6000", "vocab_size": 9865}) + "\n")
sys.stdout.flush()

while True:
    line = sys.stdin.buffer.readline()
    if not line:
        break
    req = json.loads(line.decode("utf-8"))
    cmd = req.get("cmd")
    req_id = req.get("id")
    if cmd == "ping":
        sys.stdout.write(json.dumps({"id": req_id, "ok": True}) + "\n")
        sys.stdout.flush()
    elif cmd == "shutdown":
        sys.stdout.write(json.dumps({"id": req_id, "ok": True}) + "\n")
        sys.stdout.flush()
        break
    elif cmd == "transcribe":
        n = int(req["samples"])
        raw = sys.stdin.buffer.read(n * 4)
        vals = struct.unpack(f"<{n}f", raw) if n else ()
        mean = sum(vals) / n if n else 0.0
        sys.stdout.write(json.dumps({"id": req_id, "ok": True, "text": f"မင်္ဂလာပါ {n}:{mean:.2f}"}) + "\n")
        sys.stdout.flush()
"#;

    #[test]
    fn sidecar_keeps_one_warm_worker_across_requests_and_cleans_up_on_drop() {
        let root = temp_dir("warm");
        let cfg = mock_config(&root, ECHO_MOCK_WORKER);
        let mut nara = NaraSar::load_with(&selection(), cfg).unwrap();
        #[cfg(unix)]
        let pid = nara.worker_pid().expect("spawned pid");
        nara.prewarm().unwrap();

        let first = nara.transcribe(&[0.25_f32; 1_600]).unwrap();
        let second = nara.transcribe(&[0.50_f32; 800]).unwrap();
        assert_eq!(first, "မင်္ဂလာပါ 1600:0.25");
        assert_eq!(second, "မင်္ဂလာပါ 800:0.50");
        assert_eq!(nara.transcribe(&[]).unwrap(), "");

        let starts = fs::read_to_string(root.join("starts.log")).unwrap();
        assert_eq!(starts.lines().count(), 1, "worker must stay warm");

        drop(nara);
        #[cfg(unix)]
        {
            // Give the kernel a brief moment to complete process teardown.
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                // SAFETY: signal 0 only checks process existence.
                let alive = unsafe { libc::kill(pid as libc::pid_t, 0) } == 0;
                if !alive {
                    break;
                }
                assert!(Instant::now() < deadline, "worker pid {pid} survived drop");
                thread::sleep(Duration::from_millis(10));
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sidecar_restarts_automatically_after_worker_crash() {
        let root = temp_dir("crash");
        let script = r#"
import json, os, sys

counter_path = os.path.join(os.path.dirname(__file__), "boot_count.txt")
count = int(open(counter_path).read()) + 1 if os.path.exists(counter_path) else 1
open(counter_path, "w").write(str(count))

sys.stdout.write(json.dumps({"event": "ready"}) + "\n")
sys.stdout.flush()

while True:
    line = sys.stdin.buffer.readline()
    if not line:
        break
    req = json.loads(line.decode("utf-8"))
    if req["cmd"] == "shutdown":
        sys.stdout.write(json.dumps({"id": req["id"], "ok": True}) + "\n")
        sys.stdout.flush()
        break
    if req["cmd"] == "transcribe":
        n = int(req["samples"])
        sys.stdin.buffer.read(n * 4)
        if count == 1:
            sys.stderr.write("simulated crash\n")
            sys.stderr.flush()
            os._exit(42)
        sys.stdout.write(json.dumps({"id": req["id"], "ok": True, "text": "recovered"}) + "\n")
        sys.stdout.flush()
"#;
        let cfg = mock_config(&root, script);
        let mut nara = NaraSar::load_with(&selection(), cfg).unwrap();
        let text = nara.transcribe(&[0.1_f32; 500]).unwrap();
        assert_eq!(text, "recovered");
        assert_eq!(
            fs::read_to_string(root.join("boot_count.txt")).unwrap(),
            "2"
        );
        drop(nara);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sidecar_enforces_startup_and_transcribe_timeouts() {
        let root = temp_dir("timeout");
        let hang_startup = r#"
import time
time.sleep(10)
"#;
        let mut cfg = mock_config(&root, hang_startup);
        cfg.startup_timeout = Duration::from_millis(150);
        let err = NaraSar::load_with(&selection(), cfg.clone())
            .err()
            .expect("startup timeout should error");
        assert!(err.to_string().contains("timed out"), "{err:#}");

        let hang_transcribe = r#"
import json, sys, time
sys.stdout.write(json.dumps({"event": "ready"}) + "\n")
sys.stdout.flush()
line = sys.stdin.buffer.readline()
req = json.loads(line.decode("utf-8"))
n = int(req["samples"])
sys.stdin.buffer.read(n * 4)
time.sleep(10)
"#;
        fs::write(cfg.worker.path(), hang_transcribe).unwrap();
        cfg.startup_timeout = Duration::from_secs(5);
        cfg.transcribe_timeout_base = Duration::from_millis(100);
        let mut nara = NaraSar::load_with(&selection(), cfg).unwrap();
        let err = nara.transcribe(&[0.1_f32; 400]).unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err:#}");
        drop(nara);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn warm_transcriber_reuses_nara_sar_across_language_changes_and_cleans_up() {
        let root = temp_dir("warm-transcriber");
        let starts_path = root.join("starts.txt");
        let script = format!(
            r#"
import json, sys

with open({starts:?}, "a") as fh:
    fh.write("start\n")
sys.stdout.write(json.dumps({{"event": "ready"}}) + "\n")
sys.stdout.flush()

while True:
    line = sys.stdin.buffer.readline()
    if not line:
        break
    req = json.loads(line.decode("utf-8"))
    cmd = req["cmd"]
    if cmd == "ping":
        sys.stdout.write(json.dumps({{"id": req["id"], "ok": True}}) + "\n")
        sys.stdout.flush()
    elif cmd == "shutdown":
        sys.stdout.write(json.dumps({{"id": req["id"], "ok": True}}) + "\n")
        sys.stdout.flush()
        break
    elif cmd == "transcribe":
        n = int(req["samples"])
        sys.stdin.buffer.read(n * 4)
        sys.stdout.write(json.dumps({{"id": req["id"], "ok": True, "text": "မင်္ဂလာပါ"}}) + "\n")
        sys.stdout.flush()
"#,
            starts = starts_path.to_string_lossy()
        );
        let cfg = mock_config(&root, &script);
        let nara = NaraSar::load_with(&selection(), cfg).unwrap();
        let mut warm = crate::transcription::WarmTranscriber::serving(
            crate::transcription::Transcriber::NaraSar(Box::new(nara)),
        );
        assert!(warm.gguf_selection().is_some());

        let english_sel = TranscriptionSelection {
            model: TranscriptionModelId::NaraSar,
            language: "en".into(),
        };
        let transcriber = warm.activate(&english_sel).unwrap();
        assert_eq!(
            transcriber.transcribe(vec![0.2_f32; 400]).unwrap(),
            "မင်္ဂလာပါ"
        );
        assert!(transcriber.matches_selection(&english_sel));
        assert_eq!(fs::read_to_string(&starts_path).unwrap().lines().count(), 1);

        drop(warm);
        fs::remove_dir_all(root).unwrap();
    }
}
