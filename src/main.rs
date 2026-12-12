//! Texoryn: generic Arabic/French/English PDF full-text extraction.
//!
//! This tool intentionally has no JORT-specific logic. It extracts one JSONL
//! record per PDF page, using the PDF text layer when usable and Tesseract OCR
//! when needed. It also writes a plain-text document when requested.

use pdfium_render::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::env;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::fs::{DirBuilder, OpenOptions};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::process::CommandExt;

#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;

#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, signal: i32) -> i32;
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
}

static OUTPUT_STAGING_ID: AtomicU64 = AtomicU64::new(0);
static TEMP_DIRECTORY_ID: AtomicU64 = AtomicU64::new(0);
const DEFAULT_OCR_TIMEOUT_SECS: u64 = 120;
const TESSERACT_PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_TESSERACT_STDOUT_BYTES: usize = 16 * 1024 * 1024;
const MAX_TESSERACT_STDERR_BYTES: usize = 1024 * 1024;
const STDERR_DIAGNOSTIC_BYTES: usize = 4096;
const PROCESS_POLL_INTERVAL: Duration = Duration::from_millis(10);
const PROCESS_REAP_GRACE: Duration = Duration::from_secs(2);
const DEFAULT_MAX_INPUT_MB: u64 = 512;
const DEFAULT_MAX_PAGES: u32 = 2000;
const DEFAULT_MIN_DPI: u32 = 36;
const DEFAULT_MAX_DPI: u32 = 600;
const DEFAULT_MAX_RENDER_WIDTH: u32 = 20_000;
const DEFAULT_MAX_RENDER_HEIGHT: u32 = 20_000;
const DEFAULT_MAX_PIXELS: u64 = 40_000_000;
const DEFAULT_MAX_DURATION_SECS: u64 = 1800;
const CACHE_VERSION: &str = "ocr-cache-v3";
const MAX_CACHE_ENTRY_BYTES: u64 = 16 * 1024 * 1024;

struct InvocationTempDir {
    path: PathBuf,
    active: bool,
}

impl InvocationTempDir {
    fn create() -> io::Result<Self> {
        Self::create_in(&env::temp_dir())
    }

    fn create_in(root: &Path) -> io::Result<Self> {
        for _ in 0..128 {
            let id = TEMP_DIRECTORY_ID.fetch_add(1, Ordering::Relaxed);
            let path = root.join(format!("texoryn-{}-{id}", std::process::id()));
            match Self::create_at(&path) {
                Ok(directory) => return Ok(directory),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate a unique parser temporary directory",
        ))
    }

    fn create_at(path: &Path) -> io::Result<Self> {
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(path)?;
        Ok(Self {
            path: path.to_path_buf(),
            active: true,
        })
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn cleanup(mut self) -> io::Result<()> {
        match fs::remove_dir_all(&self.path) {
            Ok(()) => {
                self.active = false;
                Ok(())
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.active = false;
                Ok(())
            }
            Err(error) => Err(error),
        }
    }
}

impl Drop for InvocationTempDir {
    fn drop(&mut self) {
        if self.active {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

struct TempImage {
    path: PathBuf,
    active: bool,
}

impl TempImage {
    fn new(path: PathBuf) -> Self {
        Self { path, active: true }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn cleanup(mut self) -> io::Result<()> {
        match fs::remove_file(&self.path) {
            Ok(()) => {
                self.active = false;
                Ok(())
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.active = false;
                Ok(())
            }
            Err(error) => Err(error),
        }
    }
}

impl Drop for TempImage {
    fn drop(&mut self) {
        if self.active {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn run_with_image_cleanup<T, E: std::fmt::Display>(
    image: TempImage,
    run: impl FnOnce() -> Result<T, E>,
) -> Result<T, String> {
    let result = run();
    let cleanup = image.cleanup();
    match (result, cleanup) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(run_error), Ok(())) => Err(run_error.to_string()),
        (Ok(_), Err(cleanup_error)) => Err(format!("failed to remove OCR image: {cleanup_error}")),
        (Err(run_error), Err(cleanup_error)) => Err(format!(
            "{run_error}; also failed to remove OCR image: {cleanup_error}"
        )),
    }
}

#[derive(Clone, Copy, Debug)]
enum OutputStream {
    Stdout,
    Stderr,
}

impl std::fmt::Display for OutputStream {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        })
    }
}

#[derive(Debug)]
enum ProcessFailure {
    ExecutableNotFound,
    Spawn(io::Error),
    Timeout(Duration),
    OutputLimit(OutputStream, usize),
    Monitoring(String),
    Termination(String),
}

impl std::fmt::Display for ProcessFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ExecutableNotFound => formatter.write_str("Tesseract executable was not found"),
            Self::Spawn(error) => write!(formatter, "could not spawn Tesseract: {error}"),
            Self::Timeout(timeout) => {
                write!(
                    formatter,
                    "process timed out after {} seconds",
                    timeout.as_secs_f64()
                )
            }
            Self::OutputLimit(stream, limit) => {
                write!(formatter, "{stream} exceeded its {limit}-byte output limit")
            }
            Self::Monitoring(message) => write!(formatter, "process monitoring failed: {message}"),
            Self::Termination(message) => {
                write!(formatter, "child termination or reaping failed: {message}")
            }
        }
    }
}

impl Error for ProcessFailure {}

#[derive(Debug)]
struct ProcessOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

enum ReaderEvent {
    LimitExceeded(OutputStream, usize),
    Finished(OutputStream, io::Result<Vec<u8>>),
}

#[derive(Default)]
struct CapturedStreams {
    stdout: Option<Vec<u8>>,
    stderr: Option<Vec<u8>>,
    stdout_finished: bool,
    stderr_finished: bool,
    failure: Option<ProcessFailure>,
}

impl CapturedStreams {
    fn is_finished(&self) -> bool {
        self.stdout_finished && self.stderr_finished
    }

    fn record(&mut self, event: ReaderEvent) {
        match event {
            ReaderEvent::LimitExceeded(stream, limit) => {
                if self.failure.is_none() {
                    self.failure = Some(ProcessFailure::OutputLimit(stream, limit));
                }
            }
            ReaderEvent::Finished(stream, result) => {
                let (finished, destination) = match stream {
                    OutputStream::Stdout => (&mut self.stdout_finished, &mut self.stdout),
                    OutputStream::Stderr => (&mut self.stderr_finished, &mut self.stderr),
                };
                *finished = true;
                match result {
                    Ok(bytes) => *destination = Some(bytes),
                    Err(error) => {
                        if self.failure.is_none() {
                            self.failure = Some(ProcessFailure::Monitoring(format!(
                                "failed while reading {stream}: {error}"
                            )));
                        }
                    }
                }
            }
        }
    }
}

fn spawn_capture_reader<R: Read + Send + 'static>(
    mut reader: R,
    stream: OutputStream,
    limit: usize,
    sender: Sender<ReaderEvent>,
) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name(format!("tesseract-{stream}-reader"))
        .spawn(move || {
            let result = capture_stream(&mut reader, stream, limit, &sender);
            let _ = sender.send(ReaderEvent::Finished(stream, result));
        })
}

fn capture_stream<R: Read>(
    reader: &mut R,
    stream: OutputStream,
    limit: usize,
    sender: &Sender<ReaderEvent>,
) -> io::Result<Vec<u8>> {
    let mut captured = Vec::new();
    captured
        .try_reserve_exact(limit)
        .map_err(|error| io::Error::other(format!("cannot allocate bounded {stream}: {error}")))?;
    let mut exceeded = false;
    let mut buffer = [0; 8192];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => return Ok(captured),
            Ok(read) => {
                let remaining = limit.saturating_sub(captured.len());
                let kept = read.min(remaining);
                captured.extend_from_slice(&buffer[..kept]);
                if kept < read && !exceeded {
                    exceeded = true;
                    let _ = sender.send(ReaderEvent::LimitExceeded(stream, limit));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

fn terminate_child(child: &mut Child) -> io::Result<()> {
    #[cfg(unix)]
    {
        let process_group = i32::try_from(child.id()).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid child PID: {error}"),
            )
        })?;
        let result = unsafe { kill(-process_group, 9) };
        if result == 0 {
            return Ok(());
        }
        let group_error = io::Error::last_os_error();
        return match child.kill() {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => Ok(()),
            Err(error) => Err(io::Error::other(format!(
                "process-group termination failed ({group_error}); direct-child termination failed ({error})"
            ))),
        };
    }
    #[cfg(not(unix))]
    {
        match child.kill() {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => Ok(()),
            Err(error) => Err(error),
        }
    }
}

fn terminate_and_reap(child: &mut Child) -> Result<(), String> {
    let termination_error = terminate_child(child).err();
    let deadline = Instant::now() + PROCESS_REAP_GRACE;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                return match termination_error {
                    Some(error) => Err(error.to_string()),
                    None => Ok(()),
                };
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(PROCESS_POLL_INTERVAL),
            Ok(None) => return Err("child did not exit after termination".to_string()),
            Err(error) => {
                return Err(format!("could not wait for terminated child: {error}"));
            }
        }
    }
}

fn finish_readers_after_stop(receiver: &Receiver<ReaderEvent>, streams: &mut CapturedStreams) {
    let deadline = Instant::now() + PROCESS_REAP_GRACE;
    while !streams.is_finished() && Instant::now() < deadline {
        match receiver.recv_timeout(PROCESS_POLL_INTERVAL) {
            Ok(event) => streams.record(event),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn join_reader(handle: JoinHandle<()>, finished: bool) -> Result<(), String> {
    if !finished {
        drop(handle);
        return Err("output reader did not stop after child termination".to_string());
    }
    handle
        .join()
        .map_err(|_| "output reader thread panicked".to_string())
}

fn run_bounded(
    mut command: Command,
    timeout: Duration,
    stdout_limit: usize,
    stderr_limit: usize,
) -> Result<ProcessOutput, ProcessFailure> {
    let deadline = Instant::now().checked_add(timeout).ok_or_else(|| {
        ProcessFailure::Monitoring("configured timeout exceeds the platform range".to_string())
    })?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    command.process_group(0);

    let mut child = command.spawn().map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            ProcessFailure::ExecutableNotFound
        } else {
            ProcessFailure::Spawn(error)
        }
    })?;
    let stdout = match child.stdout.take() {
        Some(stdout) => stdout,
        None => {
            let termination = terminate_and_reap(&mut child);
            return Err(ProcessFailure::Monitoring(format!(
                "stdout pipe unavailable{}",
                termination
                    .err()
                    .map(|error| format!("; {error}"))
                    .unwrap_or_default()
            )));
        }
    };
    let stderr = match child.stderr.take() {
        Some(stderr) => stderr,
        None => {
            let termination = terminate_and_reap(&mut child);
            return Err(ProcessFailure::Monitoring(format!(
                "stderr pipe unavailable{}",
                termination
                    .err()
                    .map(|error| format!("; {error}"))
                    .unwrap_or_default()
            )));
        }
    };

    let (sender, receiver) = mpsc::channel();
    let stdout_reader =
        match spawn_capture_reader(stdout, OutputStream::Stdout, stdout_limit, sender.clone()) {
            Ok(reader) => reader,
            Err(error) => {
                let termination = terminate_and_reap(&mut child);
                return Err(ProcessFailure::Monitoring(format!(
                    "could not start stdout reader: {error}{}",
                    termination
                        .err()
                        .map(|error| format!("; {error}"))
                        .unwrap_or_default()
                )));
            }
        };
    let stderr_reader =
        match spawn_capture_reader(stderr, OutputStream::Stderr, stderr_limit, sender.clone()) {
            Ok(reader) => reader,
            Err(error) => {
                let termination = terminate_and_reap(&mut child);
                let mut streams = CapturedStreams::default();
                drop(sender);
                finish_readers_after_stop(&receiver, &mut streams);
                let reader_cleanup = join_reader(stdout_reader, streams.stdout_finished);
                return Err(ProcessFailure::Monitoring(format!(
                    "could not start stderr reader: {error}{}{}",
                    termination
                        .err()
                        .map(|error| format!("; {error}"))
                        .unwrap_or_default(),
                    reader_cleanup
                        .err()
                        .map(|error| format!("; {error}"))
                        .unwrap_or_default()
                )));
            }
        };
    drop(sender);

    let mut streams = CapturedStreams::default();
    let mut status = None;
    let mut failure = None;
    loop {
        loop {
            match receiver.try_recv() {
                Ok(event) => streams.record(event),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) if !streams.is_finished() => {
                    failure = Some(ProcessFailure::Monitoring(
                        "output reader channel closed unexpectedly".to_string(),
                    ));
                    break;
                }
                Err(mpsc::TryRecvError::Disconnected) => break,
            }
        }
        if failure.is_some() {
            break;
        }
        if let Some(reader_failure) = streams.failure.take() {
            failure = Some(reader_failure);
            break;
        }
        if status.is_none() {
            match child.try_wait() {
                Ok(Some(exit_status)) => status = Some(exit_status),
                Ok(None) => {}
                Err(error) => {
                    failure = Some(ProcessFailure::Monitoring(format!(
                        "could not poll Tesseract: {error}"
                    )));
                    break;
                }
            }
        }
        if status.is_some() && streams.is_finished() {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            failure = Some(ProcessFailure::Timeout(timeout));
            break;
        }
        thread::sleep(PROCESS_POLL_INTERVAL.min(deadline - now));
    }

    if let Some(failure) = failure {
        let termination = terminate_and_reap(&mut child);
        finish_readers_after_stop(&receiver, &mut streams);
        let stdout_join = join_reader(stdout_reader, streams.stdout_finished);
        let stderr_join = join_reader(stderr_reader, streams.stderr_finished);
        let cleanup_error = termination
            .err()
            .or_else(|| stdout_join.err())
            .or_else(|| stderr_join.err());
        return match cleanup_error {
            Some(error) => Err(ProcessFailure::Termination(format!("{failure}; {error}"))),
            None => Err(failure),
        };
    }

    let stdout_join = join_reader(stdout_reader, streams.stdout_finished);
    let stderr_join = join_reader(stderr_reader, streams.stderr_finished);
    if let Err(error) = stdout_join.and(stderr_join) {
        return Err(ProcessFailure::Monitoring(error));
    }
    Ok(ProcessOutput {
        status: status.ok_or_else(|| {
            ProcessFailure::Monitoring("child exit status was not recorded".to_string())
        })?,
        stdout: streams.stdout.ok_or_else(|| {
            ProcessFailure::Monitoring("stdout capture was not returned".to_string())
        })?,
        stderr: streams.stderr.ok_or_else(|| {
            ProcessFailure::Monitoring("stderr capture was not returned".to_string())
        })?,
    })
}

fn status_description(status: ExitStatus) -> String {
    status
        .code()
        .map(|code| format!("exit code {code}"))
        .unwrap_or_else(|| "terminated by signal".to_string())
}

fn stderr_excerpt(stderr: &[u8]) -> String {
    let length = stderr.len().min(STDERR_DIAGNOSTIC_BYTES);
    let excerpt = String::from_utf8_lossy(&stderr[..length])
        .trim()
        .to_string();
    if stderr.len() > length {
        format!("{excerpt} [diagnostic excerpt truncated]")
    } else if excerpt.is_empty() {
        "no diagnostic output".to_string()
    } else {
        excerpt
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OcrMode {
    Auto,
    Always,
    Never,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OcrLanguage {
    Arabic,
    French,
    English,
    Auto,
}

impl OcrLanguage {
    fn parse(value: &str) -> Result<Self, Box<dyn Error>> {
        match value {
            "ar" => Ok(Self::Arabic),
            "fr" => Ok(Self::French),
            "en" => Ok(Self::English),
            "auto" => Ok(Self::Auto),
            other => Err(format!("invalid --lang value: {}", other).into()),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Arabic => "ar",
            Self::French => "fr",
            Self::English => "en",
            Self::Auto => "auto",
        }
    }

    fn tesseract_models(self) -> &'static str {
        match self {
            Self::Arabic => "ara",
            Self::French => "fra",
            Self::English => "eng",
            Self::Auto => "ara+fra+eng",
        }
    }
}

#[derive(Debug)]
struct Args {
    pdf: PathBuf,
    out: PathBuf,
    txt_out: Option<PathBuf>,
    lang: OcrLanguage,
    ocr: OcrMode,
    dpi: u32,
    ocr_timeout: Duration,
    max_input_bytes: u64,
    max_pages: u32,
    max_render_width: u32,
    max_render_height: u32,
    max_pixels: u64,
    max_duration: Duration,
    tessdata: Option<PathBuf>,
    pdfium_dir: Option<PathBuf>,
    keep_cache: bool,
    cache_dir: PathBuf,
}

#[derive(Serialize)]
struct PageRecord {
    source_filename: String,
    source_path: String,
    page: u32,
    page_count: u32,
    language: String,
    extractor: String,
    ocr: bool,
    ocr_confidence: Option<f32>,
    text: String,
    text_norm: String,
}

#[derive(Clone, Copy)]
struct RenderLimits {
    max_width: u32,
    max_height: u32,
    max_pixels: u64,
}

#[derive(Debug)]
struct RenderDimensions {
    width: i32,
    height: u32,
    pixels: u64,
}

struct ProcessingDeadline {
    expires_at: Instant,
}

impl ProcessingDeadline {
    fn new(duration: Duration) -> Result<Self, Box<dyn Error>> {
        let expires_at = Instant::now()
            .checked_add(duration)
            .ok_or("--max-duration is too large")?;
        Ok(Self { expires_at })
    }

    fn check(&self, operation: &str) -> Result<(), String> {
        if Instant::now() >= self.expires_at {
            Err(format!(
                "overall processing deadline exceeded during {operation}"
            ))
        } else {
            Ok(())
        }
    }

    fn remaining(&self, operation: &str) -> Result<Duration, String> {
        self.remaining_at(Instant::now(), operation)
    }

    fn remaining_at(&self, now: Instant, operation: &str) -> Result<Duration, String> {
        self.expires_at
            .checked_duration_since(now)
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(|| format!("overall processing deadline exceeded during {operation}"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OcrTimeoutCause {
    OverallDeadline,
    PerPage,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OcrTimeoutBudget {
    duration: Duration,
    cause: OcrTimeoutCause,
}

fn ocr_timeout_budget_at(
    per_page_timeout: Duration,
    expires_at: Instant,
    now: Instant,
    operation: &str,
) -> Result<OcrTimeoutBudget, String> {
    let remaining = expires_at
        .checked_duration_since(now)
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(|| format!("overall processing deadline exceeded during {operation}"))?;
    if remaining <= per_page_timeout {
        Ok(OcrTimeoutBudget {
            duration: remaining,
            cause: OcrTimeoutCause::OverallDeadline,
        })
    } else {
        Ok(OcrTimeoutBudget {
            duration: per_page_timeout,
            cause: OcrTimeoutCause::PerPage,
        })
    }
}

fn run_ocr_with_deadline_at<T>(
    per_page_timeout: Duration,
    expires_at: Instant,
    now: Instant,
    operation: &str,
    run: impl FnOnce(OcrTimeoutBudget) -> Result<T, String>,
) -> Result<T, String> {
    let budget = ocr_timeout_budget_at(per_page_timeout, expires_at, now, operation)?;
    run(budget)
}

fn bounded_timeout(
    configured: Duration,
    deadline: &ProcessingDeadline,
    operation: &str,
) -> Result<Duration, String> {
    Ok(configured.min(deadline.remaining(operation)?))
}

#[derive(Serialize, Deserialize)]
struct CacheEntry {
    version: String,
    text: String,
    confidence: Option<f32>,
}

impl CacheEntry {
    fn is_valid(&self) -> bool {
        self.version == CACHE_VERSION
            && self.confidence.map_or(true, |value| {
                value.is_finite() && (0.0..=100.0).contains(&value)
            })
    }
}

fn checked_render_dimensions(
    width_points: f32,
    height_points: f32,
    dpi: u32,
    limits: RenderLimits,
) -> Result<RenderDimensions, String> {
    let scaled_width = |points: f32| -> Result<u32, String> {
        let pixels = (f64::from(points) * f64::from(dpi) / 72.0).round();
        if !pixels.is_finite() || pixels <= 0.0 || pixels > f64::from(u32::MAX) {
            return Err("invalid or overflowing rendered width".to_string());
        }
        Ok(pixels as u32)
    };

    if !height_points.is_finite() || height_points <= 0.0 {
        return Err("invalid rendered page height".to_string());
    }
    let width = scaled_width(width_points)?;
    let height_pixels =
        (f64::from(width) * f64::from(height_points) / f64::from(width_points)).ceil();
    if !height_pixels.is_finite() || height_pixels <= 0.0 || height_pixels > f64::from(u32::MAX) {
        return Err("invalid or overflowing rendered height".to_string());
    }
    let height = height_pixels as u32;
    if width > limits.max_width {
        return Err(format!(
            "rendered width {width}px exceeds the {}px limit",
            limits.max_width
        ));
    }
    if height > limits.max_height {
        return Err(format!(
            "rendered height {height}px exceeds the {}px limit",
            limits.max_height
        ));
    }
    let pixels = checked_pixel_count(u64::from(width), u64::from(height))?;
    if pixels > limits.max_pixels {
        return Err(format!(
            "rendered pixel count {pixels} exceeds the {}-pixel limit",
            limits.max_pixels
        ));
    }
    let target_width = i32::try_from(width)
        .map_err(|_| format!("rendered width {width}px exceeds PDFium's supported range"))?;
    Ok(RenderDimensions {
        width: target_width,
        height,
        pixels,
    })
}

fn validate_rendered_image(width: u32, height: u32, limits: RenderLimits) -> Result<(), String> {
    if width == 0 || height == 0 {
        return Err("PDFium returned an empty rendered image".to_string());
    }
    if width > limits.max_width {
        return Err(format!(
            "actual rendered width {width}px exceeds the {}px limit",
            limits.max_width
        ));
    }
    if height > limits.max_height {
        return Err(format!(
            "actual rendered height {height}px exceeds the {}px limit",
            limits.max_height
        ));
    }
    let pixels = checked_pixel_count(u64::from(width), u64::from(height))?;
    if pixels > limits.max_pixels {
        return Err(format!(
            "actual rendered pixel count {pixels} exceeds the {}-pixel limit",
            limits.max_pixels
        ));
    }
    Ok(())
}

fn checked_pixel_count(width: u64, height: u64) -> Result<u64, String> {
    width
        .checked_mul(height)
        .ok_or_else(|| "rendered pixel count overflow".to_string())
}

fn checked_page_count(page_count: usize, maximum: u32) -> Result<u32, String> {
    let count = u32::try_from(page_count)
        .map_err(|_| format!("PDF page count {page_count} exceeds the supported range"))?;
    if count > maximum {
        return Err(format!(
            "PDF page count {count} exceeds the configured limit of {maximum}"
        ));
    }
    Ok(count)
}

fn sha256_file(
    path: &Path,
    maximum_bytes: u64,
    deadline: Option<&ProcessingDeadline>,
) -> Result<String, Box<dyn Error>> {
    let mut file = fs::File::open(path)?;
    let initial_size = file.metadata()?.len();
    if initial_size > maximum_bytes {
        return Err(format!(
            "input PDF size {initial_size} bytes exceeds the configured limit of {maximum_bytes} bytes"
        )
        .into());
    }

    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        if let Some(deadline) = deadline {
            deadline.check("streaming file fingerprint")?;
        }
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        total = total
            .checked_add(u64::try_from(read)?)
            .ok_or("input PDF size overflow while hashing")?;
        if total > maximum_bytes {
            return Err(format!(
                "input PDF grew beyond the configured limit of {maximum_bytes} bytes while hashing"
            )
            .into());
        }
        hasher.update(&buffer[..read]);
    }
    let final_size = file.metadata()?.len();
    if total != initial_size || final_size != initial_size {
        return Err("input PDF changed while it was being fingerprinted".into());
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn usage() -> &'static str {
    "texoryn <file.pdf> [options]\n\
Options:\n\
  --out PATH             JSONL output (default: <pdf-stem>.jsonl)\n\
  --txt-out PATH         optional plain-text output\n\
  --lang ar|fr|en|auto   OCR language (default: auto)\n\
  --ocr auto|always|never OCR policy (default: auto)\n\
  --dpi N                OCR render DPI (default: 300)\n\
  --max-input-mb N       maximum input size (default: 512 MiB)\n\
  --max-pages N          maximum PDF pages (default: 2000)\n\
  --min-dpi N            minimum render DPI (default: 36)\n\
  --max-dpi N            maximum render DPI (default: 600)\n\
  --max-render-width N   maximum rendered width (default: 20000 px)\n\
  --max-render-height N  maximum rendered height (default: 20000 px)\n\
  --max-pixels N         maximum pixels per rendered page (default: 40000000)\n\
  --max-duration SECONDS overall PDF processing deadline (default: 1800)\n\
  --ocr-timeout SECONDS  per-page Tesseract timeout (default: 120)\n\
  --tessdata DIR         Tesseract traineddata directory\n\
  --pdfium-dir DIR       directory containing PDFium\n\
  --cache DIR             page OCR cache (default: .texoryn-cache)\n\
  --keep-cache            accepted for compatibility; cache entries are always retained\n\
  -h, --help              show this help"
}

fn append_missing_components(mut base: PathBuf, components: &[OsString]) -> io::Result<PathBuf> {
    for component in components.iter().rev() {
        if component == OsStr::new(".") {
            continue;
        }
        if component == OsStr::new("..") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot resolve a parent component below a nonexistent path",
            ));
        }
        base.push(component);
    }
    Ok(base)
}

fn resolve_destination(path: &Path) -> io::Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()?.join(path)
    };
    resolve_absolute_destination(&absolute, 0)
}

fn resolve_absolute_destination(path: &Path, symlink_depth: u8) -> io::Result<PathBuf> {
    let mut candidate = path.to_path_buf();
    let mut missing_components = Vec::new();

    loop {
        match fs::canonicalize(&candidate) {
            Ok(canonical) => {
                return append_missing_components(canonical, &missing_components);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match fs::symlink_metadata(&candidate) {
                    Ok(metadata) if metadata.file_type().is_symlink() => {
                        if symlink_depth >= 40 {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidInput,
                                "too many symbolic links in output path",
                            ));
                        }
                        let target = fs::read_link(&candidate)?;
                        let target = if target.is_absolute() {
                            target
                        } else {
                            candidate
                                .parent()
                                .unwrap_or_else(|| Path::new("/"))
                                .join(target)
                        };
                        let resolved_target =
                            resolve_absolute_destination(&target, symlink_depth + 1)?;
                        return append_missing_components(resolved_target, &missing_components);
                    }
                    Ok(_) => {}
                    Err(metadata_error) if metadata_error.kind() == io::ErrorKind::NotFound => {}
                    Err(metadata_error) => return Err(metadata_error),
                }

                let name = candidate.file_name().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "output path has no resolvable filename",
                    )
                })?;
                missing_components.push(name.to_os_string());
                candidate = candidate
                    .parent()
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "output path has no existing ancestor",
                        )
                    })?
                    .to_path_buf();
            }
            Err(error) => return Err(error),
        }
    }
}

fn metadata_if_exists(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn same_file_identity(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    left.dev() == right.dev() && left.ino() == right.ino()
}

#[cfg(windows)]
fn same_file_identity(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    matches!(
        (
            left.volume_serial_number(),
            left.file_index(),
            right.volume_serial_number(),
            right.file_index()
        ),
        (Some(left_volume), Some(left_index), Some(right_volume), Some(right_index))
            if left_volume == right_volume && left_index == right_index
    )
}

#[cfg(not(any(unix, windows)))]
fn same_file_identity(_left: &fs::Metadata, _right: &fs::Metadata) -> bool {
    false
}

fn paths_alias(
    left: &Path,
    left_resolved: &Path,
    right: &Path,
    right_resolved: &Path,
) -> io::Result<bool> {
    if left_resolved == right_resolved {
        return Ok(true);
    }
    match (metadata_if_exists(left)?, metadata_if_exists(right)?) {
        (Some(left_metadata), Some(right_metadata)) => {
            Ok(same_file_identity(&left_metadata, &right_metadata))
        }
        _ => Ok(false),
    }
}

fn replace_file_atomic(source: &Path, destination: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
        const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
        let source = source
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>();
        let destination = destination
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>();
        let result = unsafe {
            MoveFileExW(
                source.as_ptr(),
                destination.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if result == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        fs::rename(source, destination)
    }
}

fn validate_output_paths(
    pdf: &Path,
    out: &Path,
    txt_out: Option<&Path>,
) -> Result<(), Box<dyn Error>> {
    let pdf_resolved = resolve_destination(pdf)?;
    let out_resolved = resolve_destination(out)
        .map_err(|error| format!("could not resolve --out path {}: {error}", out.display()))?;
    if paths_alias(pdf, &pdf_resolved, out, &out_resolved)? {
        return Err("--out must not overwrite the input PDF.".into());
    }

    if let Some(txt_out) = txt_out {
        let txt_resolved = resolve_destination(txt_out).map_err(|error| {
            format!(
                "could not resolve --txt-out path {}: {error}",
                txt_out.display()
            )
        })?;
        if paths_alias(pdf, &pdf_resolved, txt_out, &txt_resolved)? {
            return Err("--txt-out must not overwrite the input PDF.".into());
        }
        if paths_alias(out, &out_resolved, txt_out, &txt_resolved)? {
            return Err("--out and --txt-out must refer to different files.".into());
        }
    }
    Ok(())
}

struct OutputStaging {
    path: PathBuf,
    file: Option<fs::File>,
    committed: bool,
}

impl OutputStaging {
    fn create(output: &Path) -> io::Result<Self> {
        let parent = output
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let output_name = output.file_name().unwrap_or_else(|| OsStr::new("output"));

        for _ in 0..128 {
            let id = OUTPUT_STAGING_ID.fetch_add(1, Ordering::Relaxed);
            let mut staging_name = OsString::from(".");
            staging_name.push(output_name);
            staging_name.push(format!(".texoryn-{}-{id}.tmp", std::process::id()));
            let path = parent.join(staging_name);
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => {
                    return Ok(Self {
                        path,
                        file: Some(file),
                        committed: false,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate a unique JSONL staging file",
        ))
    }

    fn take_file(&mut self) -> Option<fs::File> {
        self.file.take()
    }

    fn publish(mut self, output: &Path) -> io::Result<()> {
        self.file.take();
        replace_file_atomic(&self.path, output)?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for OutputStaging {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn output_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn stage_output(
    output: &Path,
    write: impl FnOnce(&mut BufWriter<fs::File>) -> Result<(), Box<dyn Error>>,
) -> Result<OutputStaging, Box<dyn Error>> {
    fs::create_dir_all(output_parent(output))?;
    let mut staging = OutputStaging::create(output)?;
    let file = staging
        .take_file()
        .ok_or("output staging file was already consumed")?;
    let mut writer = BufWriter::new(file);
    write(&mut writer)?;
    writer.flush()?;
    writer.get_ref().sync_all()?;
    drop(writer);
    Ok(staging)
}

struct StreamingOutput {
    staging: OutputStaging,
    writer: Option<BufWriter<fs::File>>,
    wrote_text_page: bool,
}

impl StreamingOutput {
    fn create(output: &Path) -> Result<Self, Box<dyn Error>> {
        fs::create_dir_all(output_parent(output))?;
        let mut staging = OutputStaging::create(output)?;
        let file = staging
            .take_file()
            .ok_or("output staging file was already consumed")?;
        Ok(Self {
            staging,
            writer: Some(BufWriter::new(file)),
            wrote_text_page: false,
        })
    }

    fn write_record<T: Serialize>(&mut self, record: &T) -> Result<(), Box<dyn Error>> {
        let writer = self.writer.as_mut().ok_or("output writer is closed")?;
        serde_json::to_writer(&mut *writer, record)?;
        writer.write_all(b"\n")?;
        Ok(())
    }

    fn write_text_page(&mut self, page_number: u32, text: &str) -> Result<(), Box<dyn Error>> {
        let writer = self.writer.as_mut().ok_or("output writer is closed")?;
        if self.wrote_text_page {
            writer.write_all(b"\n\n")?;
        }
        write!(writer, "--- page {page_number} ---\n{text}")?;
        self.wrote_text_page = true;
        Ok(())
    }

    fn finish(mut self) -> Result<OutputStaging, Box<dyn Error>> {
        let mut writer = self.writer.take().ok_or("output writer is closed")?;
        writer.flush()?;
        writer.get_ref().sync_all()?;
        drop(writer);
        Ok(self.staging)
    }
}

#[cfg(test)]
fn stage_jsonl<T: Serialize>(
    records: &[T],
    output: &Path,
) -> Result<OutputStaging, Box<dyn Error>> {
    stage_output(output, |writer| {
        for record in records {
            serde_json::to_writer(&mut *writer, record)?;
            writer.write_all(b"\n")?;
        }
        Ok(())
    })
}

fn publish_outputs(
    jsonl_staging: OutputStaging,
    jsonl_path: &Path,
    txt_staging: Option<(OutputStaging, PathBuf)>,
) -> Result<(), Box<dyn Error>> {
    if let Err(error) = jsonl_staging.publish(jsonl_path) {
        let detail = if txt_staging.is_some() {
            format!("neither output was published")
        } else {
            "JSONL output was not published".to_string()
        };
        return Err(format!(
            "failed to publish JSONL output {} ({detail}): {error}",
            jsonl_path.display()
        )
        .into());
    }

    if let Some((staging, txt_path)) = txt_staging {
        staging.publish(&txt_path).map_err(|error| {
            format!(
                "JSONL output was published to {}, but TXT output {} was not published: {error}",
                jsonl_path.display(),
                txt_path.display()
            )
        })?;
    }
    Ok(())
}

fn parse_args() -> Result<Args, Box<dyn Error>> {
    parse_args_from(env::args().skip(1).collect())
}

fn parse_args_from(mut values: Vec<String>) -> Result<Args, Box<dyn Error>> {
    if values.iter().any(|v| v == "-h" || v == "--help") {
        println!("{}", usage());
        std::process::exit(0);
    }
    if values.is_empty() {
        return Err(format!("missing PDF path\n\n{}", usage()).into());
    }
    let pdf = PathBuf::from(values.remove(0));
    let mut out = pdf.with_extension("jsonl");
    let mut txt_out = None;
    let mut lang = OcrLanguage::Auto;
    let mut ocr = OcrMode::Auto;
    let mut dpi = 300;
    let mut ocr_timeout = Duration::from_secs(DEFAULT_OCR_TIMEOUT_SECS);
    let mut max_input_mb = DEFAULT_MAX_INPUT_MB;
    let mut max_pages = DEFAULT_MAX_PAGES;
    let mut min_dpi = DEFAULT_MIN_DPI;
    let mut max_dpi = DEFAULT_MAX_DPI;
    let mut max_render_width = DEFAULT_MAX_RENDER_WIDTH;
    let mut max_render_height = DEFAULT_MAX_RENDER_HEIGHT;
    let mut max_pixels = DEFAULT_MAX_PIXELS;
    let mut max_duration = Duration::from_secs(DEFAULT_MAX_DURATION_SECS);
    let mut tessdata = None;
    let mut pdfium_dir = None;
    let mut keep_cache = false;
    let mut cache_dir = PathBuf::from(".texoryn-cache");

    let mut i = 0;
    while i < values.len() {
        let flag = &values[i];
        let next = |i: &mut usize| -> Result<String, Box<dyn Error>> {
            *i += 1;
            values
                .get(*i)
                .cloned()
                .ok_or_else(|| format!("missing value for {}", flag).into())
        };
        match flag.as_str() {
            "--out" => out = PathBuf::from(next(&mut i)?),
            "--txt-out" => txt_out = Some(PathBuf::from(next(&mut i)?)),
            "--lang" => lang = OcrLanguage::parse(&next(&mut i)?)?,
            "--ocr" => {
                ocr = match next(&mut i)?.as_str() {
                    "auto" => OcrMode::Auto,
                    "always" => OcrMode::Always,
                    "never" => OcrMode::Never,
                    other => return Err(format!("invalid --ocr value: {}", other).into()),
                }
            }
            "--dpi" => dpi = next(&mut i)?.parse().map_err(|_| "invalid --dpi value")?,
            "--ocr-timeout" => {
                let seconds: u64 = next(&mut i)?
                    .parse()
                    .map_err(|_| "invalid --ocr-timeout value")?;
                if seconds == 0 {
                    return Err("--ocr-timeout must be greater than zero".into());
                }
                ocr_timeout = Duration::from_secs(seconds);
                if Instant::now().checked_add(ocr_timeout).is_none() {
                    return Err("--ocr-timeout is too large".into());
                }
            }
            "--max-input-mb" => {
                max_input_mb = next(&mut i)?
                    .parse()
                    .map_err(|_| "invalid --max-input-mb value")?;
            }
            "--max-pages" => {
                max_pages = next(&mut i)?
                    .parse()
                    .map_err(|_| "invalid --max-pages value")?;
            }
            "--min-dpi" => {
                min_dpi = next(&mut i)?
                    .parse()
                    .map_err(|_| "invalid --min-dpi value")?;
            }
            "--max-dpi" => {
                max_dpi = next(&mut i)?
                    .parse()
                    .map_err(|_| "invalid --max-dpi value")?;
            }
            "--max-render-width" => {
                max_render_width = next(&mut i)?
                    .parse()
                    .map_err(|_| "invalid --max-render-width value")?;
            }
            "--max-render-height" => {
                max_render_height = next(&mut i)?
                    .parse()
                    .map_err(|_| "invalid --max-render-height value")?;
            }
            "--max-pixels" => {
                max_pixels = next(&mut i)?
                    .parse()
                    .map_err(|_| "invalid --max-pixels value")?;
            }
            "--max-duration" => {
                let seconds: u64 = next(&mut i)?
                    .parse()
                    .map_err(|_| "invalid --max-duration value")?;
                if seconds == 0 {
                    return Err("--max-duration must be greater than zero".into());
                }
                max_duration = Duration::from_secs(seconds);
                if Instant::now().checked_add(max_duration).is_none() {
                    return Err("--max-duration is too large".into());
                }
            }
            "--tessdata" => tessdata = Some(PathBuf::from(next(&mut i)?)),
            "--pdfium-dir" => pdfium_dir = Some(PathBuf::from(next(&mut i)?)),
            "--cache" => cache_dir = PathBuf::from(next(&mut i)?),
            "--keep-cache" => keep_cache = true,
            other => return Err(format!("unknown option: {}\n\n{}", other, usage()).into()),
        }
        i += 1;
    }
    if !pdf.is_file() {
        return Err(format!("PDF does not exist: {}", pdf.display()).into());
    }
    if dpi == 0 {
        return Err("--dpi must be greater than zero".into());
    }
    if max_input_mb == 0
        || max_pages == 0
        || min_dpi == 0
        || max_dpi == 0
        || max_render_width == 0
        || max_render_height == 0
        || max_pixels == 0
    {
        return Err("resource limits must be greater than zero".into());
    }
    if min_dpi > max_dpi {
        return Err("--min-dpi must not exceed --max-dpi".into());
    }
    if dpi < min_dpi || dpi > max_dpi {
        return Err(format!("--dpi must be between {min_dpi} and {max_dpi}").into());
    }
    let max_input_bytes = max_input_mb
        .checked_mul(1024 * 1024)
        .ok_or("--max-input-mb exceeds the supported byte range")?;
    validate_output_paths(&pdf, &out, txt_out.as_deref())?;
    Ok(Args {
        pdf,
        out,
        txt_out,
        lang,
        ocr,
        dpi,
        ocr_timeout,
        max_input_bytes,
        max_pages,
        max_render_width,
        max_render_height,
        max_pixels,
        max_duration,
        tessdata,
        pdfium_dir,
        keep_cache,
        cache_dir,
    })
}

fn normalize_text(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn missing_tesseract_models(required: &str, listed: &str) -> Vec<String> {
    required
        .split('+')
        .filter(|required| !listed.lines().any(|line| line.trim() == *required))
        .map(str::to_string)
        .collect()
}

fn missing_tesseract_models_error(missing: &[String]) -> String {
    let noun = if missing.len() == 1 {
        "language model"
    } else {
        "language models"
    };
    format!("Tesseract {} not installed: {}", noun, missing.join(", "))
}

fn output_language(lang: OcrLanguage) -> &'static str {
    lang.as_str()
}

#[cfg(test)]
fn check_tesseract(lang: OcrLanguage, tessdata: Option<&Path>) -> Result<(), Box<dyn Error>> {
    check_tesseract_with_timeout(lang, tessdata, TESSERACT_PREFLIGHT_TIMEOUT)
}

#[derive(Clone, Debug)]
struct TesseractRuntime {
    executable: PathBuf,
    tessdata: Option<PathBuf>,
    tessdata_prefix: Option<OsString>,
}

impl TesseractRuntime {
    fn resolve(tessdata: Option<PathBuf>) -> Result<Self, Box<dyn Error>> {
        Ok(Self {
            executable: resolve_tesseract_executable()?,
            tessdata,
            tessdata_prefix: env::var_os("TESSDATA_PREFIX"),
        })
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.executable);
        match &self.tessdata_prefix {
            Some(prefix) => {
                command.env("TESSDATA_PREFIX", prefix);
            }
            None => {
                command.env_remove("TESSDATA_PREFIX");
            }
        }
        command
    }

    fn add_tessdata_argument(&self, command: &mut Command) {
        if let Some(directory) = &self.tessdata {
            command.args([OsStr::new("--tessdata-dir"), directory.as_os_str()]);
        }
    }
}

fn resolve_tesseract_executable() -> Result<PathBuf, Box<dyn Error>> {
    let path = env::var_os("PATH").unwrap_or_default();
    for directory in env::split_paths(&path) {
        let candidate = directory.join("tesseract");
        #[cfg(windows)]
        let candidates = {
            let mut candidates = vec![candidate.clone()];
            let extensions =
                env::var_os("PATHEXT").unwrap_or_else(|| OsString::from(".COM;.EXE;.BAT;.CMD"));
            candidates.extend(
                extensions
                    .to_string_lossy()
                    .split(';')
                    .filter(|extension| {
                        extension.eq_ignore_ascii_case(".COM")
                            || extension.eq_ignore_ascii_case(".EXE")
                    })
                    .map(|extension| directory.join(format!("tesseract{extension}"))),
            );
            candidates
        };
        #[cfg(not(windows))]
        let candidates = vec![candidate];

        for candidate in candidates {
            if !candidate.is_file() || !is_executable_file(&candidate) {
                continue;
            }
            if let Ok(executable) = fs::canonicalize(&candidate) {
                return Ok(executable);
            }
        }
    }
    Err("Tesseract executable was not found on PATH".into())
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    fs::metadata(path)
        .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
fn check_tesseract_with_timeout(
    lang: OcrLanguage,
    tessdata: Option<&Path>,
    timeout: Duration,
) -> Result<(), Box<dyn Error>> {
    let runtime = TesseractRuntime::resolve(tessdata.map(Path::to_path_buf))
        .map_err(|error| format!("Tesseract preflight (--list-langs) failed: {error}"))?;
    preflight_tesseract(&runtime, lang, timeout).map(|_| ())
}

fn preflight_tesseract(
    runtime: &TesseractRuntime,
    lang: OcrLanguage,
    timeout: Duration,
) -> Result<Option<PathBuf>, Box<dyn Error>> {
    let mut cmd = runtime.command();
    cmd.arg("--list-langs");
    runtime.add_tessdata_argument(&mut cmd);
    let output = run_bounded(
        cmd,
        timeout,
        MAX_TESSERACT_STDOUT_BYTES,
        MAX_TESSERACT_STDERR_BYTES,
    )
    .map_err(|error| format!("Tesseract preflight (--list-langs) failed: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "Tesseract preflight (--list-langs) failed with {}: {}",
            status_description(output.status),
            stderr_excerpt(&output.stderr)
        )
        .into());
    }
    let listed = String::from_utf8_lossy(&output.stdout);
    let missing = missing_tesseract_models(lang.tesseract_models(), &listed);
    if !missing.is_empty() {
        return Err(missing_tesseract_models_error(&missing).into());
    }
    let prefix = runtime.tessdata_prefix.as_deref().map(Path::new);
    Ok(resolve_model_directory(
        runtime.tessdata.as_deref(),
        prefix,
        &listed,
        lang.tesseract_models(),
    ))
}

fn parse_listed_tessdata_directory(output: &str) -> Option<PathBuf> {
    let header = output.lines().next()?;
    let (_, directory) = header.split_once(" in ")?;
    let directory = directory.trim();
    let (path, closing_quote) = match directory.chars().next()? {
        '"' => (&directory[1..], '"'),
        '\'' => (&directory[1..], '\''),
        _ => return None,
    };
    let end = path.find(closing_quote)?;
    let path = PathBuf::from(&path[..end]);
    path.is_absolute().then_some(path)
}

fn resolve_model_directory(
    explicit_tessdata: Option<&Path>,
    tessdata_prefix: Option<&Path>,
    listed_languages: &str,
    models: &str,
) -> Option<PathBuf> {
    let reported = parse_listed_tessdata_directory(listed_languages);
    if let (Some(explicit), Some(reported)) = (explicit_tessdata, reported.as_deref()) {
        let explicit = fs::canonicalize(explicit).ok()?;
        let reported = fs::canonicalize(reported).ok()?;
        if explicit != reported {
            return None;
        }
    }

    let candidates = if let Some(explicit) = explicit_tessdata {
        vec![explicit.to_path_buf()]
    } else if let Some(reported) = reported {
        vec![reported]
    } else if let Some(prefix) = tessdata_prefix {
        vec![prefix.to_path_buf(), prefix.join("tessdata")]
    } else {
        return None;
    };

    let mut matching_directories = Vec::new();
    for candidate in candidates {
        let Ok(canonical) = fs::canonicalize(&candidate) else {
            continue;
        };
        if !canonical.is_dir() {
            continue;
        }
        if models
            .split('+')
            .all(|model| canonical.join(format!("{model}.traineddata")).is_file())
            && !matching_directories.contains(&canonical)
        {
            matching_directories.push(canonical);
        }
    }
    (matching_directories.len() == 1).then(|| matching_directories.remove(0))
}

#[derive(Clone, Debug, PartialEq)]
struct OcrResult {
    text: String,
    confidence: Option<f32>,
}

const TESSERACT_TSV_HEADER: &str =
    "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext";

fn parse_tesseract_tsv(tsv: &str) -> Result<OcrResult, String> {
    let mut rows = tsv.lines();
    let header = rows.next().ok_or("Tesseract TSV output is empty")?;
    if header != TESSERACT_TSV_HEADER {
        return Err("malformed Tesseract TSV header: expected the 12 standard columns".to_string());
    }

    let mut text_lines = Vec::new();
    let mut current_key: Option<(String, String, String)> = None;
    let mut current_line = String::new();
    let mut confidence_sum = 0.0f64;
    let mut confidence_count = 0u64;

    for (index, row) in rows.enumerate() {
        if row.is_empty() {
            continue;
        }
        let fields = row.splitn(12, '\t').collect::<Vec<_>>();
        if fields.len() != 12 {
            return Err(format!("malformed Tesseract TSV row {}", index + 2));
        }
        let level = fields[0]
            .parse::<u8>()
            .map_err(|_| format!("invalid Tesseract TSV level on row {}", index + 2))?;
        if level != 5 {
            continue;
        }

        let word = fields[11];
        if word.is_empty() {
            continue;
        }
        let key = (
            fields[2].to_string(),
            fields[3].to_string(),
            fields[4].to_string(),
        );
        if current_key.as_ref() != Some(&key) {
            if !current_line.is_empty() {
                text_lines.push(std::mem::take(&mut current_line));
            }
            current_key = Some(key);
        }
        if !current_line.is_empty() {
            current_line.push(' ');
        }
        current_line.push_str(word);

        if let Ok(value) = fields[10].parse::<f32>() {
            if value.is_finite() && (0.0..=100.0).contains(&value) {
                confidence_sum += f64::from(value);
                confidence_count += 1;
            }
        }
    }
    if !current_line.is_empty() {
        text_lines.push(current_line);
    }

    let text = text_lines.join("\n").trim().to_string();
    let confidence = (!text.is_empty() && confidence_count > 0)
        .then(|| (confidence_sum / confidence_count as f64) as f32);
    Ok(OcrResult { text, confidence })
}

#[cfg(test)]
fn run_ocr_command(
    source_pdf: &Path,
    page_number: u32,
    command: Command,
    timeout: Duration,
) -> Result<OcrResult, String> {
    run_ocr_command_with_budget(
        source_pdf,
        page_number,
        command,
        OcrTimeoutBudget {
            duration: timeout,
            cause: OcrTimeoutCause::PerPage,
        },
    )
}

fn run_ocr_command_with_budget(
    source_pdf: &Path,
    page_number: u32,
    command: Command,
    budget: OcrTimeoutBudget,
) -> Result<OcrResult, String> {
    let output = run_bounded(
        command,
        budget.duration,
        MAX_TESSERACT_STDOUT_BYTES,
        MAX_TESSERACT_STDERR_BYTES,
    )
    .map_err(|error| {
        let is_timeout = match &error {
            ProcessFailure::Timeout(_) => true,
            ProcessFailure::Termination(message) => message.contains("process timed out"),
            _ => false,
        };
        let detail = if is_timeout {
            format!("{}: {error}", timeout_cause_message(budget.cause))
        } else {
            error.to_string()
        };
        format!(
            "OCR failed for {} page {}: {}",
            source_pdf.display(),
            page_number,
            detail
        )
    })?;
    if !output.status.success() {
        return Err(format!(
            "OCR failed for {} page {}: Tesseract exited with {}: {}",
            source_pdf.display(),
            page_number,
            status_description(output.status),
            stderr_excerpt(&output.stderr)
        ));
    }
    parse_tesseract_tsv(&String::from_utf8_lossy(&output.stdout))
        .map_err(|error| ocr_page_error(source_pdf, page_number, "TSV parsing", error))
}

fn timeout_cause_message(cause: OcrTimeoutCause) -> &'static str {
    match cause {
        OcrTimeoutCause::OverallDeadline => "overall processing deadline reached",
        OcrTimeoutCause::PerPage => "per-page --ocr-timeout reached",
    }
}

fn ocr_page_error(
    source_pdf: &Path,
    page_number: u32,
    operation: &str,
    error: impl std::fmt::Display,
) -> String {
    format!(
        "OCR failed for {} page {} during {operation}: {error}",
        source_pdf.display(),
        page_number
    )
}

fn bind_pdfium(dir: Option<&Path>) -> Result<Pdfium, Box<dyn Error>> {
    if let Some(dir) = dir {
        if let Ok(binding) =
            Pdfium::bind_to_library(Pdfium::pdfium_platform_library_name_at_path(dir))
        {
            return Ok(Pdfium::new(binding));
        }
    }
    if let Ok(binding) = Pdfium::bind_to_system_library() {
        return Ok(Pdfium::new(binding));
    }
    Err("could not load PDFium; use --pdfium-dir DIR or install a system PDFium library".into())
}

fn ocr_page(
    source_pdf: &Path,
    page: &PdfPage,
    page_number: u32,
    dpi: u32,
    lang: OcrLanguage,
    per_page_timeout: Duration,
    deadline: &ProcessingDeadline,
    runtime: &TesseractRuntime,
    tmp: &Path,
    render_limits: RenderLimits,
) -> Result<OcrResult, Box<dyn Error>> {
    let dimensions =
        checked_render_dimensions(page.width().value, page.height().value, dpi, render_limits)
            .map_err(|error| {
                ocr_page_error(source_pdf, page_number, "render limit validation", error)
            })?;
    debug_assert!(dimensions.height > 0 && dimensions.pixels > 0);
    let image = page
        .render_with_config(&PdfRenderConfig::new().set_target_width(dimensions.width))
        .map_err(|error| ocr_page_error(source_pdf, page_number, "PDFium rendering", error))?
        .as_image();
    deadline.check("PDFium rendering").map_err(|error| {
        ocr_page_error(
            source_pdf,
            page_number,
            "overall deadline check after PDFium rendering",
            error,
        )
    })?;
    validate_rendered_image(image.width(), image.height(), render_limits).map_err(|error| {
        ocr_page_error(source_pdf, page_number, "rendered image validation", error)
    })?;
    let image_file = TempImage::new(tmp.join(format!("page-{page_number}.png")));
    image
        .save(image_file.path())
        .map_err(|error| ocr_page_error(source_pdf, page_number, "PNG encoding", error))?;
    let mut cmd = runtime.command();
    cmd.args([image_file.path().as_os_str(), OsStr::new("stdout")])
        .args([
            "-l",
            lang.tesseract_models(),
            "--psm",
            "3",
            "--oem",
            "1",
            "tsv",
        ]);
    runtime.add_tessdata_argument(&mut cmd);
    run_with_image_cleanup(image_file, || {
        run_ocr_with_deadline_at(
            per_page_timeout,
            deadline.expires_at,
            Instant::now(),
            "Tesseract OCR after rendering",
            |budget| run_ocr_command_with_budget(source_pdf, page_number, cmd, budget),
        )
    })
    .map_err(Into::into)
}

fn cache_path(cache: &Path, pdf_hash: &str, settings_hash: &str, page: u32) -> PathBuf {
    cache.join(format!("{pdf_hash}_{settings_hash}_p{page}.json"))
}

fn sha256_bytes(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn cache_settings(
    cache_version: &str,
    lang: OcrLanguage,
    dpi: u32,
    tessdata: Option<&Path>,
    tesseract_version: &str,
    model_identity: &str,
) -> String {
    let dpi = dpi.to_string();
    let tessdata = tessdata
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    let fields = [
        lang.as_str(),
        lang.tesseract_models(),
        dpi.as_str(),
        tessdata.as_str(),
        "ocr=enabled",
        "psm=3",
        "oem=1",
        tesseract_version,
        model_identity,
    ];
    let mut settings = format!("{cache_version}:");
    for field in fields {
        settings.push_str(&field.len().to_string());
        settings.push(':');
        settings.push_str(field);
    }
    settings
}

fn model_set_identity(
    lang: OcrLanguage,
    model_directory: Option<&Path>,
    deadline: &ProcessingDeadline,
) -> Result<Option<String>, Box<dyn Error>> {
    let Some(directory) = model_directory else {
        return Ok(None);
    };
    let models = lang.tesseract_models().split('+').collect::<Vec<_>>();
    let directory = fs::canonicalize(directory)?;
    if !directory.is_dir()
        || !models
            .iter()
            .all(|model| directory.join(format!("{model}.traineddata")).is_file())
    {
        return Ok(None);
    }

    let mut identity = Sha256::new();
    for model in models {
        deadline.check("hashing Tesseract trained data")?;
        let path = directory.join(format!("{model}.traineddata"));
        let digest = sha256_file(&path, u64::MAX, Some(deadline))?;
        identity.update(model.as_bytes());
        identity.update([0]);
        identity.update(digest.as_bytes());
        identity.update([0]);
    }
    Ok(Some(format!("{:x}", identity.finalize())))
}

fn tesseract_version(
    runtime: &TesseractRuntime,
    timeout: Duration,
) -> Result<String, Box<dyn Error>> {
    let mut command = runtime.command();
    command.arg("--version");
    let output = run_bounded(
        command,
        timeout,
        MAX_TESSERACT_STDOUT_BYTES,
        MAX_TESSERACT_STDERR_BYTES,
    )?;
    if !output.status.success() {
        return Err(format!(
            "Tesseract --version failed with {}: {}",
            status_description(output.status),
            stderr_excerpt(&output.stderr)
        )
        .into());
    }
    let version = String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_string();
    if version.is_empty() {
        return Err("Tesseract --version returned no version string".into());
    }
    Ok(version)
}

fn read_cache(path: &Path) -> Option<OcrResult> {
    let result = (|| -> Result<Option<OcrResult>, Box<dyn Error>> {
        let file = match fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if file.metadata()?.len() > MAX_CACHE_ENTRY_BYTES {
            return Err("cache record exceeds the configured read limit".into());
        }
        let mut bytes = Vec::new();
        file.take(MAX_CACHE_ENTRY_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if u64::try_from(bytes.len())? > MAX_CACHE_ENTRY_BYTES {
            return Err("cache record exceeds the configured read limit".into());
        }
        let entry: CacheEntry = serde_json::from_slice(&bytes)?;
        if !entry.is_valid() {
            return Err("cache record failed validation".into());
        }
        Ok(Some(OcrResult {
            text: entry.text,
            confidence: entry.confidence,
        }))
    })();

    match result {
        Ok(value) => value,
        Err(error) => {
            eprintln!(
                "ignoring unreadable OCR cache entry {}: {error}",
                path.display()
            );
            None
        }
    }
}

fn write_cache(path: &Path, result: &OcrResult) -> Result<(), Box<dyn Error>> {
    let entry = CacheEntry {
        version: CACHE_VERSION.to_string(),
        text: result.text.clone(),
        confidence: result.confidence,
    };
    write_cache_entry(path, &entry, |writer, entry| {
        serde_json::to_writer(&mut *writer, entry)?;
        Ok(())
    })
}

fn write_cache_entry(
    path: &Path,
    entry: &CacheEntry,
    write: impl FnOnce(&mut BufWriter<fs::File>, &CacheEntry) -> Result<(), Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    if !entry.is_valid() {
        return Err("refusing to publish an invalid OCR cache record".into());
    }
    let staging = stage_output(path, |writer| write(writer, entry))?;
    if staging.path.metadata()?.len() > MAX_CACHE_ENTRY_BYTES {
        return Err("serialized OCR cache record exceeds the configured read limit".into());
    }
    staging.publish(path)?;
    Ok(())
}

fn create_cache_directory(path: &Path) -> io::Result<()> {
    let existed = path.exists();
    fs::create_dir_all(path)?;
    if !existed {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        }
    }
    if !path.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "cache path is not a directory",
        ));
    }
    Ok(())
}

fn cache_settings_hash(
    runtime: &TesseractRuntime,
    lang: OcrLanguage,
    dpi: u32,
    tessdata: Option<&Path>,
    model_directory: Option<&Path>,
    deadline: &ProcessingDeadline,
) -> Result<Option<String>, String> {
    if model_directory.is_none() {
        eprintln!(
            "OCR cache disabled: the active trained-data directory for {} could not be confirmed",
            lang.tesseract_models()
        );
        return Ok(None);
    }
    let remaining = deadline.remaining("identifying the OCR runtime")?;
    let version = match tesseract_version(runtime, remaining.min(TESSERACT_PREFLIGHT_TIMEOUT)) {
        Ok(version) => version,
        Err(error) => {
            eprintln!("OCR cache disabled: could not determine Tesseract version: {error}");
            return Ok(None);
        }
    };
    let model_identity = match model_set_identity(lang, model_directory, deadline) {
        Ok(Some(identity)) => identity,
        Ok(None) => {
            eprintln!(
                "OCR cache disabled: trained-data files for {} could not be located",
                lang.tesseract_models()
            );
            return Ok(None);
        }
        Err(error) => {
            eprintln!("OCR cache disabled: could not fingerprint trained data: {error}");
            return Ok(None);
        }
    };
    let settings = cache_settings(
        CACHE_VERSION,
        lang,
        dpi,
        tessdata,
        &version,
        &model_identity,
    );
    Ok(Some(sha256_bytes(settings.as_bytes())))
}

fn main() -> Result<(), Box<dyn Error>> {
    let args = parse_args()?;
    let deadline = ProcessingDeadline::new(args.max_duration)?;
    deadline.check("input validation")?;
    let pdf_hash =
        sha256_file(&args.pdf, args.max_input_bytes, Some(&deadline)).map_err(|error| {
            format!(
                "failed to validate/fingerprint input PDF {}: {error}",
                args.pdf.display()
            )
        })?;
    deadline.check("PDFium initialization")?;
    let tmp = InvocationTempDir::create()?;
    let pdfium = bind_pdfium(args.pdfium_dir.as_deref())
        .map_err(|error| format!("failed to initialize PDFium: {error}"))?;
    let document = pdfium
        .load_pdf_from_file(&args.pdf, None)
        .map_err(|error| format!("failed to open input PDF {}: {error}", args.pdf.display()))?;
    deadline.check("PDF opening")?;
    let pages = document.pages();
    let page_count = checked_page_count(usize::from(pages.len()), args.max_pages)
        .map_err(|error| format!("input PDF {}: {error}", args.pdf.display()))?;
    let render_limits = RenderLimits {
        max_width: args.max_render_width,
        max_height: args.max_render_height,
        max_pixels: args.max_pixels,
    };

    let mut jsonl_output = StreamingOutput::create(&args.out).map_err(|error| {
        format!(
            "failed to create JSONL staging output {}; no outputs were published: {error}",
            args.out.display()
        )
    })?;
    let mut txt_output = args
        .txt_out
        .as_ref()
        .map(|path| {
            StreamingOutput::create(path).map_err(|error| {
                format!(
                    "failed to create TXT staging output {}; no outputs were published: {error}",
                    path.display()
                )
            })
        })
        .transpose()?;

    let mut cache_available = false;
    let mut settings_hash = None;
    let mut ocr_checked = false;
    let mut tesseract_runtime = None;
    for (index, page) in pages.iter().enumerate() {
        deadline.check("page processing")?;
        let page_number = u32::try_from(index)
            .ok()
            .and_then(|value| value.checked_add(1))
            .ok_or("page number exceeds the supported range")?;
        let layer = page
            .text()
            .map_err(|error| {
                format!("text-layer extraction failed for PDF page {page_number}: {error}")
            })?
            .all()
            .replace("\r\n", "\n");
        deadline.check("text-layer extraction")?;
        let use_ocr = match args.ocr {
            OcrMode::Always => true,
            OcrMode::Never => false,
            OcrMode::Auto => layer.trim().len() < 20,
        };
        let (text, confidence, extractor) = if use_ocr {
            if !ocr_checked {
                let runtime =
                    TesseractRuntime::resolve(args.tessdata.clone()).map_err(|error| {
                        format!("Tesseract preflight (--list-langs) failed: {error}")
                    })?;
                let timeout = bounded_timeout(
                    TESSERACT_PREFLIGHT_TIMEOUT,
                    &deadline,
                    "Tesseract preflight",
                )?;
                let preflight = preflight_tesseract(&runtime, args.lang, timeout);
                if let Err(error) = deadline.check("Tesseract preflight") {
                    return Err(error.into());
                }
                let model_directory = preflight?;
                ocr_checked = true;
                match create_cache_directory(&args.cache_dir) {
                    Ok(()) => cache_available = true,
                    Err(error) => eprintln!(
                        "OCR cache disabled: could not prepare cache directory {}: {error}",
                        args.cache_dir.display()
                    ),
                }
                if cache_available {
                    settings_hash = cache_settings_hash(
                        &runtime,
                        args.lang,
                        args.dpi,
                        args.tessdata.as_deref(),
                        model_directory.as_deref(),
                        &deadline,
                    )?;
                    cache_available = settings_hash.is_some();
                }
                tesseract_runtime = Some(runtime);
            }
            let path = settings_hash
                .as_ref()
                .map(|settings| cache_path(&args.cache_dir, &pdf_hash, settings, page_number));
            let cached = path.as_deref().and_then(read_cache);
            let result = if let Some(result) = cached {
                result
            } else {
                let runtime = tesseract_runtime
                    .as_ref()
                    .ok_or("Tesseract runtime was not initialized")?;
                let ocr_result = ocr_page(
                    &args.pdf,
                    &page,
                    page_number,
                    args.dpi,
                    args.lang,
                    args.ocr_timeout,
                    &deadline,
                    runtime,
                    tmp.path(),
                    render_limits,
                );
                if let Err(error) = deadline.check("page rendering or OCR") {
                    return Err(error.into());
                }
                let result = ocr_result?;
                if let Some(path) = path {
                    if let Err(error) = write_cache(&path, &result) {
                        eprintln!(
                            "could not publish OCR cache entry for PDF page {page_number}: {error}"
                        );
                    }
                }
                result
            };
            (result.text, result.confidence, "ocr")
        } else {
            (layer.trim().to_string(), None, "text_layer")
        };
        let normalized = normalize_text(&text);
        let has_normalized_text = !normalized.is_empty();
        let record = PageRecord {
            source_filename: args
                .pdf
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_string(),
            source_path: args.pdf.display().to_string(),
            page: page_number,
            page_count,
            language: output_language(args.lang).to_string(),
            extractor: extractor.to_string(),
            ocr: extractor == "ocr",
            ocr_confidence: confidence,
            text,
            text_norm: normalized,
        };
        if has_normalized_text {
            if let Some(txt_output) = txt_output.as_mut() {
                txt_output
                    .write_text_page(page_number, &record.text)
                    .map_err(|error| {
                        format!("failed to stage TXT output for PDF page {page_number}: {error}")
                    })?;
            }
        }
        jsonl_output.write_record(&record).map_err(|error| {
            format!("failed to serialize or stage JSONL record for PDF page {page_number}: {error}")
        })?;
        deadline.check("page output staging")?;
        eprintln!("page {}/{} ({})", page_number, page_count, extractor);
    }

    deadline.check("output synchronization")?;
    let jsonl_staging = jsonl_output.finish().map_err(|error| {
        format!(
            "failed to stage JSONL output {}; no outputs were published: {error}",
            args.out.display()
        )
    })?;
    let txt_staging = match (txt_output.take(), args.txt_out.as_ref()) {
        (Some(output), Some(path)) => Some((
            output.finish().map_err(|error| {
                format!(
                    "failed to stage TXT output {}; no outputs were published: {error}",
                    path.display()
                )
            })?,
            path.clone(),
        )),
        (None, None) => None,
        _ => return Err("TXT staging state is inconsistent".into()),
    };

    tmp.cleanup().map_err(|error| {
        format!("failed to remove parser temporary directory; outputs were not published: {error}")
    })?;
    deadline.check("output publication")?;
    publish_outputs(jsonl_staging, &args.out, txt_staging)?;
    deadline
        .check("completion after output publication")
        .map_err(|error| {
            format!(
                "{error}; outputs were already published to {}{}",
                args.out.display(),
                args.txt_out
                    .as_ref()
                    .map(|path| format!(" and {}", path.display()))
                    .unwrap_or_default()
            )
        })?;
    if args.keep_cache {
        eprintln!("--keep-cache is retained for compatibility; cache entries are never removed automatically");
    }
    eprintln!(
        "wrote {} page records to {}",
        page_count,
        args.out.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::GenericImageView;
    use std::sync::{
        atomic::{AtomicU64, Ordering},
        Barrier, Mutex,
    };
    use std::{collections::HashSet, sync::Arc, thread};

    static PDFIUM_TEST_LOCK: Mutex<()> = Mutex::new(());
    #[cfg(unix)]
    static MOCK_PATH_LOCK: Mutex<()> = Mutex::new(());

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Result<Self, Box<dyn Error>> {
            static NEXT_ID: AtomicU64 = AtomicU64::new(0);
            let path = env::temp_dir().join(format!(
                "texoryn-test-{}-{}",
                std::process::id(),
                NEXT_ID.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path)?;
            Ok(Self(path))
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn text_pdf() -> Vec<u8> {
        let stream = |content: &str| {
            format!(
                "<< /Length {} >>\nstream\n{}\nendstream",
                content.len(),
                content
            )
        };
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R 5 0 R] /Count 2 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 7 0 R >> >> /Contents 4 0 R >>".to_string(),
            stream("BT /F1 14 Tf 72 700 Td (Alpha baseline line) Tj 0 -25 Td (Second baseline line) Tj ET"),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 7 0 R >> >> /Contents 6 0 R >>".to_string(),
            stream("BT /F1 14 Tf 72 700 Td (Beta page two) Tj ET"),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        ];

        let mut pdf = String::from("%PDF-1.4\n");
        let mut offsets = vec![0];
        for (index, object) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.push_str(&format!("{} 0 obj\n{}\nendobj\n", index + 1, object));
        }

        let xref_offset = pdf.len();
        pdf.push_str(&format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len()));
        for offset in offsets.iter().skip(1) {
            pdf.push_str(&format!("{offset:010} 00000 n \n"));
        }
        pdf.push_str(&format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
            offsets.len(),
            xref_offset
        ));
        pdf.into_bytes()
    }

    fn write_test_pdf(dir: &Path) -> Result<PathBuf, Box<dyn Error>> {
        let pdf_path = dir.join("text-baseline.pdf");
        fs::write(&pdf_path, text_pdf())?;
        Ok(pdf_path)
    }

    fn write_test_models(directory: &Path, models: &[&str]) -> io::Result<()> {
        fs::create_dir_all(directory)?;
        for model in models {
            fs::write(
                directory.join(format!("{model}.traineddata")),
                format!("fixture model {model}"),
            )?;
        }
        Ok(())
    }

    fn staging_file_count(dir: &Path) -> io::Result<usize> {
        let mut count = 0;
        for entry in fs::read_dir(dir)? {
            if entry?.file_name().to_string_lossy().contains(".texoryn-") {
                count += 1;
            }
        }
        Ok(count)
    }

    #[cfg(unix)]
    fn create_mock_tesseract(dir: &Path, body: &str) -> Result<PathBuf, Box<dyn Error>> {
        create_mock_executable(dir, "tesseract", body)
    }

    #[cfg(unix)]
    fn create_mock_executable(
        dir: &Path,
        name: &str,
        body: &str,
    ) -> Result<PathBuf, Box<dyn Error>> {
        use std::os::unix::fs::PermissionsExt;

        let executable = dir.join(name);
        fs::write(&executable, format!("#!/bin/sh\n{body}\n"))?;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;
        Ok(executable)
    }

    #[cfg(unix)]
    struct PathOverride(Option<OsString>);

    #[cfg(unix)]
    impl PathOverride {
        fn set(path: &Path) -> Self {
            let original = env::var_os("PATH");
            let mut value = OsString::from(path.as_os_str());
            if let Some(old) = &original {
                value.push(":");
                value.push(old);
            }
            env::set_var("PATH", value);
            Self(original)
        }

        fn set_only(path: &Path) -> Self {
            let original = env::var_os("PATH");
            env::set_var("PATH", path);
            Self(original)
        }
    }

    #[cfg(unix)]
    impl Drop for PathOverride {
        fn drop(&mut self) {
            if let Some(path) = self.0.take() {
                env::set_var("PATH", path);
            } else {
                env::remove_var("PATH");
            }
        }
    }

    #[cfg(unix)]
    fn with_mock_tesseract_path<T>(dir: &Path, run: impl FnOnce() -> T) -> T {
        let _lock = MOCK_PATH_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _path = PathOverride::set(dir);
        run()
    }

    #[cfg(unix)]
    fn shell_command(executable: &Path) -> Command {
        Command::new(executable)
    }

    #[cfg(unix)]
    #[test]
    fn bounded_runner_captures_mock_tesseract_output() -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let executable = create_mock_tesseract(&dir.0, "printf 'recognized text\\n'")?;
        let command = shell_command(&executable);
        let output = run_bounded(
            command,
            Duration::from_secs(2),
            MAX_TESSERACT_STDOUT_BYTES,
            MAX_TESSERACT_STDERR_BYTES,
        )?;
        assert!(output.status.success());
        assert_eq!(output.stdout, b"recognized text\n");
        assert!(output.stderr.is_empty());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn preflight_uses_mock_on_path_and_accepts_all_requested_models() -> Result<(), Box<dyn Error>>
    {
        let dir = TestDir::new()?;
        create_mock_tesseract(
            dir.path(),
            "if [ \"$1\" = \"--list-langs\" ]; then printf 'List of available languages (3):\\nara\\nfra\\neng\\n'; exit 0; fi\nexit 2",
        )?;
        with_mock_tesseract_path(dir.path(), || check_tesseract(OcrLanguage::Auto, None))?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn preflight_returns_the_tessdata_directory_reported_by_its_resolved_executable(
    ) -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let model_dir = dir.path().join("active tessdata");
        write_test_models(&model_dir, &["eng"])?;
        let executable = create_mock_tesseract(
            dir.path(),
            &format!(
                "if [ \"$1\" = \"--list-langs\" ]; then printf 'List of available languages in \"{}\" (1):\\neng\\n'; exit 0; fi\nexit 2",
                model_dir.display()
            ),
        )?;
        let runtime = TesseractRuntime {
            executable: fs::canonicalize(executable)?,
            tessdata: None,
            tessdata_prefix: None,
        };

        assert_eq!(
            preflight_tesseract(&runtime, OcrLanguage::English, Duration::from_secs(2))?,
            Some(fs::canonicalize(model_dir)?)
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn preflight_reports_missing_executable_and_nonzero_exit() -> Result<(), Box<dyn Error>> {
        let missing_dir = TestDir::new()?;
        let _lock = MOCK_PATH_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _path = PathOverride::set_only(missing_dir.path());
        let missing = check_tesseract(OcrLanguage::Arabic, None)
            .unwrap_err()
            .to_string();
        drop(_path);
        drop(_lock);
        assert!(missing.contains("preflight"));
        assert!(missing.contains("not found"));

        let failing_dir = TestDir::new()?;
        create_mock_tesseract(
            failing_dir.path(),
            "echo 'preflight diagnostic' >&2\nexit 7",
        )?;
        let failure = with_mock_tesseract_path(failing_dir.path(), || {
            check_tesseract(OcrLanguage::Arabic, None)
                .unwrap_err()
                .to_string()
        });
        assert!(failure.contains("exit code 7"));
        assert!(failure.contains("preflight diagnostic"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn preflight_timeout_terminates_and_reaps_mock_process() -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        create_mock_tesseract(dir.path(), "echo $$ > \"$PID_FILE\"\nexec sleep 30")?;
        let pid_file = dir.path().join("mock.pid");
        env::set_var("PID_FILE", &pid_file);
        let result = with_mock_tesseract_path(dir.path(), || {
            check_tesseract_with_timeout(OcrLanguage::Arabic, None, Duration::from_millis(500))
        });
        env::remove_var("PID_FILE");
        let error = result.unwrap_err().to_string();
        assert!(error.contains("preflight"));
        assert!(error.contains("timed out"));
        let pid: i32 = fs::read_to_string(pid_file)?.trim().parse()?;
        assert_eq!(unsafe { kill(pid, 0) }, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(3));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ocr_command_reports_success_nonzero_and_page_context() -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let successful = create_mock_executable(
            dir.path(),
            "tesseract-success",
            "cat <<'EOF'\nlevel\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext\n5\t1\t1\t1\t1\t1\t10\t10\t100\t20\t95.5\trecognized\n5\t1\t1\t1\t1\t2\t115\t10\t70\t20\t90.5\tpage\nEOF",
        )?;
        let result = run_ocr_command(
            Path::new("/tmp/source-document.pdf"),
            4,
            shell_command(&successful),
            Duration::from_secs(2),
        )?;
        assert_eq!(
            result,
            OcrResult {
                text: "recognized page".to_string(),
                confidence: Some(93.0),
            }
        );

        let failing = create_mock_executable(
            dir.path(),
            "tesseract-failure",
            "echo 'mock OCR failure' >&2\nexit 3",
        )?;
        let error = run_ocr_command(
            Path::new("/tmp/source-document.pdf"),
            4,
            shell_command(&failing),
            Duration::from_secs(2),
        )
        .unwrap_err();
        assert!(error.contains("/tmp/source-document.pdf"));
        assert!(error.contains("page 4"));
        assert!(error.contains("exit code 3"));
        assert!(error.contains("mock OCR failure"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ocr_command_reports_timeout_with_source_and_page() -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let executable = create_mock_tesseract(dir.path(), "exec sleep 30")?;
        let error = run_ocr_command(
            Path::new("/tmp/timeout-document.pdf"),
            9,
            shell_command(&executable),
            Duration::from_millis(500),
        )
        .unwrap_err();
        assert!(error.contains("/tmp/timeout-document.pdf"));
        assert!(error.contains("page 9"));
        assert!(error.contains("timed out"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn stdout_and_stderr_limits_fail_explicitly() -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let stdout =
            create_mock_executable(dir.path(), "tesseract-stdout", "printf '0123456789abcdef'")?;
        let output_error = run_bounded(
            shell_command(&stdout),
            Duration::from_secs(2),
            8,
            MAX_TESSERACT_STDERR_BYTES,
        )
        .unwrap_err();
        assert!(matches!(
            output_error,
            ProcessFailure::OutputLimit(OutputStream::Stdout, 8)
        ));

        let stderr = create_mock_executable(
            dir.path(),
            "tesseract-stderr",
            "printf '0123456789abcdef' >&2",
        )?;
        let error = run_bounded(
            shell_command(&stderr),
            Duration::from_secs(2),
            MAX_TESSERACT_STDOUT_BYTES,
            8,
        )
        .unwrap_err();
        assert!(matches!(
            error,
            ProcessFailure::OutputLimit(OutputStream::Stderr, 8)
        ));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn bounded_runner_drains_stdout_and_stderr_concurrently() -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let executable = create_mock_tesseract(
            dir.path(),
            "(dd if=/dev/zero bs=65536 count=2 2>/dev/null | tr '\\000' x) &\n(dd if=/dev/zero bs=65536 count=2 2>/dev/null | tr '\\000' y >&2) &\nwait",
        )?;
        let output = run_bounded(
            shell_command(&executable),
            Duration::from_secs(3),
            256 * 1024,
            256 * 1024,
        )?;
        assert!(output.status.success());
        assert_eq!(output.stdout.len(), 128 * 1024);
        assert_eq!(output.stderr.len(), 128 * 1024);
        Ok(())
    }

    #[test]
    fn ocr_timeout_cli_requires_positive_unsigned_seconds() -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let pdf = write_test_pdf(dir.path())?;
        let defaults = parse_args_from(vec![pdf.to_string_lossy().to_string()])?;
        assert_eq!(
            defaults.ocr_timeout,
            Duration::from_secs(DEFAULT_OCR_TIMEOUT_SECS)
        );
        assert!(usage().contains("--ocr-timeout SECONDS"));
        assert!(usage().contains("cache entries are always retained"));

        let args = parse_args_from(vec![
            pdf.to_string_lossy().to_string(),
            "--ocr-timeout".to_string(),
            "7".to_string(),
        ])?;
        assert_eq!(args.ocr_timeout, Duration::from_secs(7));

        for value in ["0", "-1", "invalid"] {
            let error = parse_args_from(vec![
                pdf.to_string_lossy().to_string(),
                "--ocr-timeout".to_string(),
                value.to_string(),
            ])
            .unwrap_err()
            .to_string();
            assert!(error.contains("--ocr-timeout"));
        }
        Ok(())
    }

    #[test]
    fn invocation_temp_directories_are_unique_and_cleaned_on_drop() -> Result<(), Box<dyn Error>> {
        let root = TestDir::new()?;
        let first = InvocationTempDir::create_in(root.path())?;
        let second = InvocationTempDir::create_in(root.path())?;
        assert_ne!(first.path(), second.path());
        let first_path = first.path().to_path_buf();
        let second_path = second.path().to_path_buf();
        drop(first);
        drop(second);
        assert!(!first_path.exists());
        assert!(!second_path.exists());
        Ok(())
    }

    #[test]
    fn invocation_temp_directory_is_cleaned_after_an_ordinary_error() -> Result<(), Box<dyn Error>>
    {
        let root = TestDir::new()?;
        let mut temp_path = None;
        let result: Result<(), io::Error> = (|| {
            let temp = InvocationTempDir::create_in(root.path())?;
            temp_path = Some(temp.path().to_path_buf());
            Err(io::Error::other("injected processing error"))
        })();
        assert!(result.is_err());
        assert!(!temp_path
            .ok_or("temporary directory was not created")?
            .exists());
        Ok(())
    }

    #[test]
    fn invocation_temp_directory_refuses_existing_files_directories_and_symlinks(
    ) -> Result<(), Box<dyn Error>> {
        let root = TestDir::new()?;
        let existing_file = root.path().join("existing-file");
        fs::write(&existing_file, "keep")?;
        let existing_dir = root.path().join("existing-directory");
        fs::create_dir(&existing_dir)?;

        assert!(matches!(
            InvocationTempDir::create_at(&existing_file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists
        ));
        assert!(matches!(
            InvocationTempDir::create_at(&existing_dir),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists
        ));

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link = root.path().join("existing-symlink");
            symlink(&existing_file, &link)?;
            assert!(matches!(
                InvocationTempDir::create_at(&link),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists
            ));
            assert!(fs::symlink_metadata(&link)?.file_type().is_symlink());
        }

        assert_eq!(fs::read_to_string(existing_file)?, "keep");
        assert!(existing_dir.is_dir());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn invocation_temp_directory_has_private_permissions() -> Result<(), Box<dyn Error>> {
        use std::os::unix::fs::PermissionsExt;

        let root = TestDir::new()?;
        let temp = InvocationTempDir::create_in(root.path())?;
        let mode = fs::metadata(temp.path())?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        Ok(())
    }

    #[test]
    fn temp_image_is_removed_after_spawn_error_and_nonzero_result() -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let image_path = dir.path().join("page-1.png");
        let run_result =
            run_with_image_cleanup::<(), io::Error>(TempImage::new(image_path.clone()), || {
                fs::write(&image_path, b"temporary image")?;
                Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "injected Tesseract spawn error",
                ))
            });
        assert!(run_result.is_err());
        assert!(!image_path.exists());

        let image_path = dir.path().join("page-2.png");
        let nonzero_result =
            run_with_image_cleanup::<bool, io::Error>(TempImage::new(image_path.clone()), || {
                fs::write(&image_path, b"temporary image")?;
                Ok(false)
            })?;
        assert!(!nonzero_result);
        assert!(!image_path.exists());
        Ok(())
    }

    #[test]
    fn jsonl_staging_serialization_error_cleans_stage_and_preserves_previous_output(
    ) -> Result<(), Box<dyn Error>> {
        use serde::ser::SerializeSeq;

        struct FailingSerialize;

        impl serde::Serialize for FailingSerialize {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: serde::Serializer,
            {
                let mut sequence = serializer.serialize_seq(Some(2))?;
                sequence.serialize_element("partial")?;
                Err(serde::ser::Error::custom("injected serialization failure"))
            }
        }

        let dir = TestDir::new()?;
        let output = dir.path().join("result.jsonl");
        fs::write(&output, "previous output")?;

        let result = stage_jsonl(&[FailingSerialize], &output);

        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&output)?, "previous output");
        assert_eq!(staging_file_count(dir.path())?, 0);
        Ok(())
    }

    #[test]
    fn txt_staging_write_error_cleans_stage_and_preserves_previous_output(
    ) -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let output = dir.path().join("result.txt");
        fs::write(&output, "previous text")?;

        let result = stage_output(&output, |writer| {
            writer.write_all(b"partial text")?;
            Err(io::Error::other("injected TXT write failure").into())
        });

        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&output)?, "previous text");
        assert_eq!(staging_file_count(dir.path())?, 0);
        Ok(())
    }

    #[test]
    fn txt_staging_failure_preserves_both_existing_outputs() -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let jsonl = dir.path().join("result.jsonl");
        let text = dir.path().join("result.txt");
        fs::write(&jsonl, "previous JSONL")?;
        fs::write(&text, "previous TXT")?;

        let jsonl_staging = stage_output(&jsonl, |writer| {
            writer.write_all(b"new JSONL")?;
            Ok(())
        })?;
        let txt_result = stage_output(&text, |writer| {
            writer.write_all(b"partial TXT")?;
            Err(io::Error::other("injected TXT staging failure").into())
        });
        assert!(txt_result.is_err());
        drop(jsonl_staging);

        assert_eq!(fs::read_to_string(jsonl)?, "previous JSONL");
        assert_eq!(fs::read_to_string(text)?, "previous TXT");
        assert_eq!(staging_file_count(dir.path())?, 0);
        Ok(())
    }

    #[test]
    fn concurrent_output_staging_paths_are_unique() -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let output = dir.path().join("shared.jsonl");
        let worker_count = 8;
        let barrier = Arc::new(Barrier::new(worker_count));
        let handles = (0..worker_count)
            .map(|_| {
                let output = output.clone();
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || -> io::Result<PathBuf> {
                    barrier.wait();
                    let staging = OutputStaging::create(&output)?;
                    let path = staging.path.clone();
                    drop(staging);
                    Ok(path)
                })
            })
            .collect::<Vec<_>>();
        let paths = handles
            .into_iter()
            .map(|handle| handle.join().expect("staging thread panicked"))
            .collect::<io::Result<Vec<_>>>()?;

        assert_eq!(paths.iter().collect::<HashSet<_>>().len(), worker_count);
        assert_eq!(staging_file_count(dir.path())?, 0);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn txt_publication_failure_reports_jsonl_as_already_published() -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let jsonl = dir.path().join("result.jsonl");
        let txt = dir.path().join("txt-is-a-directory");
        fs::write(&jsonl, "previous JSONL")?;
        fs::create_dir(&txt)?;
        let jsonl_staging = stage_output(&jsonl, |writer| {
            writer.write_all(b"new JSONL")?;
            Ok(())
        })?;
        let txt_staging = stage_output(&txt, |writer| {
            writer.write_all(b"new TXT")?;
            Ok(())
        })?;

        let error = publish_outputs(jsonl_staging, &jsonl, Some((txt_staging, txt.clone())))
            .expect_err("publishing TXT to a directory unexpectedly succeeded");

        assert!(error.to_string().contains("JSONL output was published to"));
        assert!(error.to_string().contains("TXT output"));
        assert_eq!(fs::read_to_string(jsonl)?, "new JSONL");
        assert!(txt.is_dir());
        assert_eq!(staging_file_count(dir.path())?, 0);
        Ok(())
    }

    #[cfg(unix)]
    fn relative_path_from_cwd(target: &Path) -> Result<PathBuf, Box<dyn Error>> {
        use std::path::Component;

        let cwd = fs::canonicalize(env::current_dir()?)?;
        let target = fs::canonicalize(target)?;
        let cwd_components = cwd.components().collect::<Vec<_>>();
        let target_components = target.components().collect::<Vec<_>>();
        let common = cwd_components
            .iter()
            .zip(&target_components)
            .take_while(|(left, right)| left == right)
            .count();

        let mut relative = PathBuf::new();
        for component in cwd_components.iter().skip(common) {
            if matches!(component, Component::Normal(_)) {
                relative.push("..");
            }
        }
        for component in target_components.iter().skip(common) {
            relative.push(component.as_os_str());
        }
        Ok(relative)
    }

    fn assert_validation_error(result: Result<(), Box<dyn Error>>, expected: &str) {
        let error = result.expect_err("validation unexpectedly succeeded");
        assert_eq!(error.to_string(), expected);
    }

    #[test]
    fn rejects_jsonl_output_equal_to_input() -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let pdf = write_test_pdf(dir.path())?;
        let result = parse_args_from(vec![
            pdf.to_string_lossy().to_string(),
            "--out".to_string(),
            pdf.to_string_lossy().to_string(),
        ])
        .map(|_| ());
        assert_validation_error(result, "--out must not overwrite the input PDF.");
        Ok(())
    }

    #[test]
    fn rejects_text_output_equal_to_input() -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let pdf = write_test_pdf(dir.path())?;
        let result = parse_args_from(vec![
            pdf.to_string_lossy().to_string(),
            "--txt-out".to_string(),
            pdf.to_string_lossy().to_string(),
        ])
        .map(|_| ());
        assert_validation_error(result, "--txt-out must not overwrite the input PDF.");
        Ok(())
    }

    #[test]
    fn rejects_jsonl_and_text_outputs_with_the_same_destination() -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let pdf = write_test_pdf(dir.path())?;
        let output = dir.path().join("result.jsonl");
        let text_alias = dir.path().join(".").join("result.jsonl");
        let result = validate_output_paths(&pdf, &output, Some(&text_alias));
        assert_validation_error(result, "--out and --txt-out must refer to different files.");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn resolves_relative_output_alias_of_input() -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let pdf = write_test_pdf(dir.path())?;
        let relative = relative_path_from_cwd(&pdf)?;
        assert!(!relative.is_absolute());
        let result = validate_output_paths(&pdf, &relative, None);
        assert_validation_error(result, "--out must not overwrite the input PDF.");
        Ok(())
    }

    #[test]
    fn resolves_dot_and_dotdot_output_aliases() -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let pdf = write_test_pdf(dir.path())?;
        let nested = dir.path().join("nested");
        fs::create_dir(&nested)?;
        let alias = nested.join("..").join("text-baseline.pdf");
        let result = validate_output_paths(&pdf, &alias, None);
        assert_validation_error(result, "--out must not overwrite the input PDF.");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn rejects_existing_output_symlink_to_input() -> Result<(), Box<dyn Error>> {
        use std::os::unix::fs::symlink;

        let dir = TestDir::new()?;
        let pdf = write_test_pdf(dir.path())?;
        let link = dir.path().join("input-link.jsonl");
        symlink(&pdf, &link)?;
        let result = validate_output_paths(&pdf, &link, None);
        assert_validation_error(result, "--out must not overwrite the input PDF.");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn detects_hard_link_aliases_to_input() -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let pdf = write_test_pdf(dir.path())?;
        let hard_link = dir.path().join("input-hard-link.pdf");
        fs::hard_link(&pdf, &hard_link)?;
        let result = validate_output_paths(&pdf, &hard_link, None);
        assert_validation_error(result, "--out must not overwrite the input PDF.");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn detects_output_symlink_and_target_as_same_destination() -> Result<(), Box<dyn Error>> {
        use std::os::unix::fs::symlink;

        let dir = TestDir::new()?;
        let pdf = write_test_pdf(dir.path())?;
        let target = dir.path().join("separate-output.txt");
        fs::write(&target, "existing output")?;
        let link = dir.path().join("output-link.jsonl");
        symlink(&target, &link)?;
        let result = validate_output_paths(&pdf, &link, Some(&target));
        assert_validation_error(result, "--out and --txt-out must refer to different files.");
        Ok(())
    }

    #[test]
    fn accepts_independent_nonexistent_outputs_without_creating_them() -> Result<(), Box<dyn Error>>
    {
        let dir = TestDir::new()?;
        let pdf = write_test_pdf(dir.path())?;
        let output_dir = dir.path().join("outputs");
        fs::create_dir(&output_dir)?;
        let jsonl = output_dir.join("result.jsonl");
        let text = output_dir.join("result.txt");

        validate_output_paths(&pdf, &jsonl, Some(&text))?;

        assert!(!jsonl.exists());
        assert!(!text.exists());
        Ok(())
    }

    #[test]
    fn allows_existing_independent_output_files_without_touching_them() -> Result<(), Box<dyn Error>>
    {
        let dir = TestDir::new()?;
        let pdf = write_test_pdf(dir.path())?;
        let jsonl = dir.path().join("existing.jsonl");
        let text = dir.path().join("existing.txt");
        fs::write(&jsonl, "existing jsonl")?;
        fs::write(&text, "existing text")?;

        validate_output_paths(&pdf, &jsonl, Some(&text))?;

        assert_eq!(fs::read_to_string(jsonl)?, "existing jsonl");
        assert_eq!(fs::read_to_string(text)?, "existing text");
        Ok(())
    }

    #[test]
    fn output_staging_uses_a_new_sibling_without_overwriting_stale_files(
    ) -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let output = dir.path().join("result.jsonl");
        let stale_stage = dir.path().join("result.jsonl.tmp");
        fs::write(&stale_stage, "leave this file alone")?;

        {
            let staging = OutputStaging::create(&output)?;
            assert_ne!(staging.path, stale_stage);
            assert!(staging.path.exists());
        }

        assert_eq!(fs::read_to_string(stale_stage)?, "leave this file alone");
        Ok(())
    }

    #[test]
    fn output_staging_replaces_an_existing_destination() -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let output = dir.path().join("result.jsonl");
        fs::write(&output, "old output")?;

        let mut staging = OutputStaging::create(&output)?;
        let mut file = staging
            .take_file()
            .ok_or("JSONL staging file was already consumed")?;
        file.write_all(b"new output")?;
        drop(file);
        staging.publish(&output)?;

        assert_eq!(fs::read_to_string(output)?, "new output");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn rejects_hard_linked_jsonl_and_text_destinations() -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let pdf = write_test_pdf(dir.path())?;
        let jsonl = dir.path().join("result.jsonl");
        let text = dir.path().join("result.txt");
        fs::write(&jsonl, "existing output")?;
        fs::hard_link(&jsonl, &text)?;

        let result = validate_output_paths(&pdf, &jsonl, Some(&text));

        assert_validation_error(result, "--out and --txt-out must refer to different files.");
        Ok(())
    }

    #[test]
    fn rendered_page_round_trips_as_png() -> Result<(), Box<dyn Error>> {
        let _guard = PDFIUM_TEST_LOCK.lock().expect("PDFium test lock poisoned");
        let dir = TestDir::new()?;
        let pdf_path = write_test_pdf(dir.path())?;
        let pdfium_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("pdfium/lib");
        let pdfium = bind_pdfium(Some(&pdfium_dir))?;
        let document = pdfium.load_pdf_from_file(&pdf_path, None)?;
        let page = document.pages().iter().next().ok_or("missing first page")?;
        let rendered = page
            .render_with_config(&PdfRenderConfig::new().set_target_width(612))?
            .as_image();
        let expected_pixels = rendered.to_rgba8();
        let png_path = dir.path().join("rendered.png");

        rendered.save(&png_path)?;

        assert!(fs::metadata(&png_path)?.len() > 0);
        let decoded = image::open(&png_path)?;
        assert_eq!(decoded.dimensions(), expected_pixels.dimensions());
        assert_eq!(decoded.to_rgba8(), expected_pixels);
        assert!(expected_pixels.pixels().any(|pixel| pixel[0] < 250));
        Ok(())
    }

    #[test]
    fn text_layer_extraction_and_normalization_are_unchanged() -> Result<(), Box<dyn Error>> {
        let _guard = PDFIUM_TEST_LOCK.lock().expect("PDFium test lock poisoned");
        let dir = TestDir::new()?;
        let pdf_path = write_test_pdf(dir.path())?;
        let pdfium_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("pdfium/lib");
        let pdfium = bind_pdfium(Some(&pdfium_dir))?;
        let document = pdfium.load_pdf_from_file(&pdf_path, None)?;
        let pages = document.pages();

        assert_eq!(pages.len(), 2);
        let text = pages
            .iter()
            .map(|page| page.text().map(|text| text.all().replace("\r\n", "\n")))
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(text[0], "Alpha baseline line\nSecond baseline line");
        assert_eq!(
            normalize_text(&text[0]),
            "Alpha baseline line Second baseline line"
        );
        assert_eq!(text[1], "Beta page two");
        assert_eq!(normalize_text(&text[1]), "Beta page two");
        Ok(())
    }

    #[test]
    fn explicit_languages_map_to_their_tesseract_models() {
        assert_eq!(OcrLanguage::Arabic.tesseract_models(), "ara");
        assert_eq!(OcrLanguage::French.tesseract_models(), "fra");
        assert_eq!(OcrLanguage::English.tesseract_models(), "eng");
    }

    #[test]
    fn auto_maps_to_all_supported_tesseract_models() {
        assert_eq!(OcrLanguage::Auto.tesseract_models(), "ara+fra+eng");
    }

    #[test]
    fn cli_accepts_supported_languages_and_rejects_unsupported_values() -> Result<(), Box<dyn Error>>
    {
        let dir = TestDir::new()?;
        let pdf_path = write_test_pdf(dir.path())?;
        for (value, expected) in [
            ("ar", OcrLanguage::Arabic),
            ("fr", OcrLanguage::French),
            ("en", OcrLanguage::English),
            ("auto", OcrLanguage::Auto),
        ] {
            let args = parse_args_from(vec![
                pdf_path.to_string_lossy().to_string(),
                "--lang".to_string(),
                value.to_string(),
            ])?;
            assert_eq!(args.lang, expected);
        }

        let error = parse_args_from(vec![
            pdf_path.to_string_lossy().to_string(),
            "--lang".to_string(),
            "de".to_string(),
        ])
        .err()
        .ok_or("unsupported language unexpectedly accepted")?;
        assert!(error.to_string().contains("invalid --lang value: de"));
        Ok(())
    }

    #[test]
    fn preflight_reports_one_missing_model() {
        assert_eq!(
            missing_tesseract_models("ara+fra+eng", "List of available languages:\nara\neng\n"),
            vec!["fra"]
        );
    }

    #[test]
    fn preflight_reports_all_missing_models() {
        assert_eq!(
            missing_tesseract_models("ara+fra+eng", "List of available languages:\nara\n"),
            vec!["fra", "eng"]
        );
    }

    #[test]
    fn auto_preflight_requires_all_three_models() {
        let missing = missing_tesseract_models(
            OcrLanguage::Auto.tesseract_models(),
            "List of available languages:\nara\neng\n",
        );
        assert_eq!(missing, vec!["fra"]);
    }

    #[test]
    fn auto_language_label_remains_unclassified() {
        assert_eq!(OcrLanguage::Auto.as_str(), "auto");
        assert_eq!(output_language(OcrLanguage::Auto), "auto");
    }

    #[test]
    fn missing_model_errors_list_all_missing_models() {
        assert_eq!(
            missing_tesseract_models_error(&["fra".to_string()]),
            "Tesseract language model not installed: fra"
        );
        assert_eq!(
            missing_tesseract_models_error(&["fra".to_string(), "eng".to_string()]),
            "Tesseract language models not installed: fra, eng"
        );
    }

    #[test]
    fn explicit_tessdata_directory_takes_precedence_over_prefix() -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let explicit = dir.path().join("explicit");
        let prefix = dir.path().join("prefix");
        write_test_models(&explicit, &["eng"])?;
        write_test_models(&prefix, &["eng"])?;

        assert_eq!(
            resolve_model_directory(
                Some(&explicit),
                Some(&prefix),
                "List of available languages:\neng\n",
                "eng",
            ),
            Some(fs::canonicalize(explicit)?)
        );
        Ok(())
    }

    #[test]
    fn tessdata_prefix_resolves_a_unique_supported_directory() -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let prefix = dir.path().join("prefix");
        let tessdata = prefix.join("tessdata");
        write_test_models(&tessdata, &["eng"])?;

        assert_eq!(
            resolve_model_directory(
                None,
                Some(&prefix),
                "List of available languages:\neng\n",
                "eng",
            ),
            Some(fs::canonicalize(tessdata)?)
        );
        Ok(())
    }

    #[test]
    fn authoritative_tesseract_path_beats_other_matching_directories() -> Result<(), Box<dyn Error>>
    {
        let dir = TestDir::new()?;
        let guessed = dir.path().join("conventional");
        let actual = dir.path().join("active data");
        write_test_models(&guessed, &["eng"])?;
        write_test_models(&actual, &["eng"])?;
        let listing = format!(
            "List of available languages in \"{}\" (1):\neng\n",
            actual.display()
        );

        assert_eq!(
            parse_listed_tessdata_directory(&listing),
            Some(actual.clone())
        );
        assert_eq!(
            resolve_model_directory(None, None, &listing, "eng"),
            Some(fs::canonicalize(actual)?)
        );
        Ok(())
    }

    #[test]
    fn unconfirmed_default_model_directory_disables_cache_even_if_models_exist(
    ) -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        write_test_models(&dir.path().join("conventional"), &["eng"])?;
        assert_eq!(
            resolve_model_directory(None, None, "List of available languages (1):\neng\n", "eng",),
            None
        );
        Ok(())
    }

    #[test]
    fn runtime_pins_tesseract_executable_and_explicit_data_argument() -> Result<(), Box<dyn Error>>
    {
        let dir = TestDir::new()?;
        let executable = dir.path().join("tesseract");
        fs::write(&executable, b"")?;
        let tessdata = dir.path().join("tessdata");
        let runtime = TesseractRuntime {
            executable: fs::canonicalize(executable)?,
            tessdata: Some(tessdata.clone()),
            tessdata_prefix: Some(OsString::from("/captured/prefix")),
        };
        let mut command = runtime.command();
        runtime.add_tessdata_argument(&mut command);

        assert_eq!(command.get_program(), runtime.executable.as_os_str());
        let arguments = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            arguments,
            ["--tessdata-dir", tessdata.to_string_lossy().as_ref()]
        );
        assert_eq!(
            command
                .get_envs()
                .find(|(name, _)| *name == OsStr::new("TESSDATA_PREFIX"))
                .and_then(|(_, value)| value),
            Some(OsStr::new("/captured/prefix"))
        );
        Ok(())
    }

    #[test]
    fn cache_settings_separate_language_and_model_selection() {
        let arabic = cache_settings(
            CACHE_VERSION,
            OcrLanguage::Arabic,
            300,
            None,
            "tesseract 5.3",
            "model-a",
        );
        let english = cache_settings(
            CACHE_VERSION,
            OcrLanguage::English,
            300,
            None,
            "tesseract 5.3",
            "model-a",
        );
        let auto = cache_settings(
            CACHE_VERSION,
            OcrLanguage::Auto,
            300,
            None,
            "tesseract 5.3",
            "model-a",
        );
        let auto_other_dir = cache_settings(
            CACHE_VERSION,
            OcrLanguage::Auto,
            300,
            Some(Path::new("/another/tessdata")),
            "tesseract 5.3",
            "model-a",
        );

        assert_ne!(arabic, english);
        assert_ne!(english, auto);
        assert_ne!(auto, auto_other_dir);
        assert!(auto.contains("ara+fra+eng"));
        assert!(auto.starts_with("ocr-cache-v3:"));
    }

    #[test]
    fn resource_cli_defaults_and_limits_are_validated() -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let pdf = write_test_pdf(dir.path())?;
        let args = parse_args_from(vec![pdf.to_string_lossy().to_string()])?;
        assert_eq!(args.max_input_bytes, DEFAULT_MAX_INPUT_MB * 1024 * 1024);
        assert_eq!(args.max_pages, DEFAULT_MAX_PAGES);
        assert_eq!(args.max_pixels, DEFAULT_MAX_PIXELS);
        assert_eq!(
            args.max_duration,
            Duration::from_secs(DEFAULT_MAX_DURATION_SECS)
        );
        for value in ["0", "-1", "bad"] {
            let error = parse_args_from(vec![
                pdf.to_string_lossy().to_string(),
                "--max-pages".to_string(),
                value.to_string(),
            ])
            .unwrap_err()
            .to_string();
            assert!(error.contains("max-pages") || error.contains("resource limits"));
        }

        let invalid_dpi = parse_args_from(vec![
            pdf.to_string_lossy().to_string(),
            "--dpi".to_string(),
            "601".to_string(),
        ])
        .unwrap_err()
        .to_string();
        assert!(invalid_dpi.contains("--dpi"));
        let inverted_bounds = parse_args_from(vec![
            pdf.to_string_lossy().to_string(),
            "--min-dpi".to_string(),
            "500".to_string(),
            "--max-dpi".to_string(),
            "300".to_string(),
        ])
        .unwrap_err()
        .to_string();
        assert!(inverted_bounds.contains("--min-dpi"));
        Ok(())
    }

    #[test]
    fn resource_cli_accepts_documented_overrides() -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let pdf = write_test_pdf(dir.path())?;
        let args = parse_args_from(vec![
            pdf.to_string_lossy().to_string(),
            "--max-input-mb".to_string(),
            "64".to_string(),
            "--max-pages".to_string(),
            "100".to_string(),
            "--min-dpi".to_string(),
            "72".to_string(),
            "--max-dpi".to_string(),
            "400".to_string(),
            "--dpi".to_string(),
            "300".to_string(),
            "--max-render-width".to_string(),
            "5000".to_string(),
            "--max-render-height".to_string(),
            "6000".to_string(),
            "--max-pixels".to_string(),
            "10000000".to_string(),
            "--max-duration".to_string(),
            "90".to_string(),
        ])?;
        assert_eq!(args.max_input_bytes, 64 * 1024 * 1024);
        assert_eq!(args.max_pages, 100);
        assert_eq!(args.max_render_width, 5000);
        assert_eq!(args.max_render_height, 6000);
        assert_eq!(args.max_pixels, 10_000_000);
        assert_eq!(args.max_duration, Duration::from_secs(90));
        Ok(())
    }

    #[test]
    fn input_pdf_fingerprint_is_streamed_sha256_and_enforces_limit() -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let file = dir.path().join("fingerprint");
        fs::write(&file, b"abc")?;
        assert_eq!(
            sha256_file(&file, 3, None)?,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let error = sha256_file(&file, 2, None).unwrap_err().to_string();
        assert!(error.contains("exceeds the configured limit"));
        Ok(())
    }

    #[test]
    fn page_count_is_bounded_and_checked() {
        assert_eq!(checked_page_count(10, 10), Ok(10));
        assert!(checked_page_count(11, 10)
            .unwrap_err()
            .contains("exceeds the configured limit"));
        if usize::BITS > u32::BITS {
            assert!(checked_page_count(usize::MAX, u32::MAX)
                .unwrap_err()
                .contains("supported range"));
        }
    }

    #[test]
    fn pixel_count_multiplication_detects_overflow() {
        assert_eq!(checked_pixel_count(123, 456), Ok(56_088));
        assert!(checked_pixel_count(u64::MAX, 2)
            .unwrap_err()
            .contains("overflow"));
    }

    #[test]
    fn render_dimensions_enforce_width_height_pixels_and_overflow() {
        let valid = checked_render_dimensions(
            612.0,
            792.0,
            300,
            RenderLimits {
                max_width: 3000,
                max_height: 4000,
                max_pixels: 10_000_000,
            },
        )
        .expect("normal letter page should fit");
        assert_eq!(valid.width, 2550);
        assert_eq!(valid.height, 3300);
        assert_eq!(valid.pixels, 8_415_000);

        let narrow_limits = RenderLimits {
            max_width: 1000,
            max_height: 1000,
            max_pixels: 2_000_000,
        };
        assert!(checked_render_dimensions(612.0, 792.0, 300, narrow_limits)
            .unwrap_err()
            .contains("width"));
        assert!(checked_render_dimensions(
            72.0,
            144.0,
            300,
            RenderLimits {
                max_width: 1000,
                max_height: 500,
                max_pixels: 2_000_000,
            }
        )
        .unwrap_err()
        .contains("height"));
        assert!(checked_render_dimensions(
            612.0,
            792.0,
            300,
            RenderLimits {
                max_width: 3000,
                max_height: 4000,
                max_pixels: 8_000_000,
            }
        )
        .unwrap_err()
        .contains("pixel count"));
        assert!(checked_render_dimensions(
            f32::MAX,
            792.0,
            u32::MAX,
            RenderLimits {
                max_width: u32::MAX,
                max_height: u32::MAX,
                max_pixels: u64::MAX,
            }
        )
        .unwrap_err()
        .contains("width"));
        assert!(checked_render_dimensions(
            f32::NAN,
            792.0,
            300,
            RenderLimits {
                max_width: u32::MAX,
                max_height: u32::MAX,
                max_pixels: u64::MAX,
            }
        )
        .is_err());
        assert!(validate_rendered_image(
            3001,
            100,
            RenderLimits {
                max_width: 3000,
                max_height: 4000,
                max_pixels: u64::MAX,
            }
        )
        .unwrap_err()
        .contains("actual rendered width"));
        assert!(validate_rendered_image(
            100,
            4001,
            RenderLimits {
                max_width: 3000,
                max_height: 4000,
                max_pixels: u64::MAX,
            }
        )
        .unwrap_err()
        .contains("actual rendered height"));
    }

    #[test]
    fn processing_deadline_is_distinct_and_caps_child_timeout() {
        let active = ProcessingDeadline::new(Duration::from_secs(20)).unwrap();
        assert_eq!(
            bounded_timeout(Duration::from_secs(10), &active, "OCR").unwrap(),
            Duration::from_secs(10)
        );
        let remaining = active.remaining("OCR").unwrap();
        assert!(bounded_timeout(Duration::from_secs(60), &active, "OCR").unwrap() <= remaining);

        let expired = ProcessingDeadline {
            expires_at: Instant::now()
                .checked_sub(Duration::from_secs(1))
                .expect("past instant is representable"),
        };
        assert!(expired
            .check("PDF processing")
            .unwrap_err()
            .contains("overall processing deadline exceeded"));
        assert!(bounded_timeout(Duration::from_secs(1), &expired, "OCR")
            .unwrap_err()
            .contains("overall processing deadline exceeded"));
    }

    #[test]
    fn rendered_ocr_uses_deadline_remaining_at_spawn_and_never_starts_after_expiry() {
        let base = Instant::now();
        let expires_at = base + Duration::from_secs(5);
        let mut started = false;
        let expired = run_ocr_with_deadline_at(
            Duration::from_secs(20),
            expires_at,
            expires_at,
            "Tesseract OCR after rendering",
            |_| {
                started = true;
                Ok(())
            },
        );
        assert!(expired
            .unwrap_err()
            .contains("overall processing deadline exceeded"));
        assert!(
            !started,
            "Tesseract must not start after rendering expires the deadline"
        );

        let short_remaining = Duration::from_millis(250);
        let budget = run_ocr_with_deadline_at(
            Duration::from_secs(20),
            base + short_remaining,
            base,
            "Tesseract OCR after rendering",
            Ok,
        )
        .unwrap();
        assert_eq!(budget.duration, short_remaining);
        assert_eq!(budget.cause, OcrTimeoutCause::OverallDeadline);

        let page_limited = run_ocr_with_deadline_at(
            Duration::from_secs(3),
            base + Duration::from_secs(30),
            base,
            "Tesseract OCR after rendering",
            Ok,
        )
        .unwrap();
        assert_eq!(page_limited.duration, Duration::from_secs(3));
        assert_eq!(page_limited.cause, OcrTimeoutCause::PerPage);
    }

    #[test]
    fn timeout_errors_identify_the_limit_that_was_reached() {
        assert_eq!(
            timeout_cause_message(OcrTimeoutCause::OverallDeadline),
            "overall processing deadline reached"
        );
        assert_eq!(
            timeout_cause_message(OcrTimeoutCause::PerPage),
            "per-page --ocr-timeout reached"
        );
    }

    #[test]
    fn cache_settings_fingerprint_language_dpi_version_and_model_identity() {
        let base = cache_settings(
            CACHE_VERSION,
            OcrLanguage::Arabic,
            300,
            None,
            "tesseract 5.3",
            "sha256-a",
        );
        let language = cache_settings(
            CACHE_VERSION,
            OcrLanguage::English,
            300,
            None,
            "tesseract 5.3",
            "sha256-a",
        );
        let dpi = cache_settings(
            CACHE_VERSION,
            OcrLanguage::Arabic,
            400,
            None,
            "tesseract 5.3",
            "sha256-a",
        );
        let version = cache_settings(
            CACHE_VERSION,
            OcrLanguage::Arabic,
            300,
            None,
            "tesseract 5.4",
            "sha256-a",
        );
        let model = cache_settings(
            CACHE_VERSION,
            OcrLanguage::Arabic,
            300,
            None,
            "tesseract 5.3",
            "sha256-b",
        );
        let old_cache = cache_settings(
            "ocr-cache-v2",
            OcrLanguage::Arabic,
            300,
            None,
            "tesseract 5.3",
            "sha256-a",
        );
        let same = cache_settings(
            CACHE_VERSION,
            OcrLanguage::Arabic,
            300,
            None,
            "tesseract 5.3",
            "sha256-a",
        );
        assert_eq!(base, same);
        assert_ne!(
            sha256_bytes(base.as_bytes()),
            sha256_bytes(language.as_bytes())
        );
        assert_ne!(sha256_bytes(base.as_bytes()), sha256_bytes(dpi.as_bytes()));
        assert_ne!(
            sha256_bytes(base.as_bytes()),
            sha256_bytes(version.as_bytes())
        );
        assert_ne!(
            sha256_bytes(base.as_bytes()),
            sha256_bytes(model.as_bytes())
        );
        assert_ne!(
            sha256_bytes(base.as_bytes()),
            sha256_bytes(old_cache.as_bytes())
        );
    }

    #[test]
    fn trained_data_identity_changes_when_model_content_changes() -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let model = dir.path().join("ara.traineddata");
        fs::write(&model, b"model version one")?;
        let deadline = ProcessingDeadline::new(Duration::from_secs(10))?;
        let first = model_set_identity(OcrLanguage::Arabic, Some(dir.path()), &deadline)?
            .ok_or("test model was not found")?;
        let first_key = cache_settings(
            CACHE_VERSION,
            OcrLanguage::Arabic,
            300,
            Some(dir.path()),
            "tesseract 5.3",
            &first,
        );
        fs::write(&model, b"model version two")?;
        let second = model_set_identity(OcrLanguage::Arabic, Some(dir.path()), &deadline)?
            .ok_or("test model was not found")?;
        assert_ne!(first, second);
        let second_key = cache_settings(
            CACHE_VERSION,
            OcrLanguage::Arabic,
            300,
            Some(dir.path()),
            "tesseract 5.3",
            &second,
        );
        assert_ne!(
            sha256_bytes(first_key.as_bytes()),
            sha256_bytes(second_key.as_bytes())
        );
        Ok(())
    }

    #[test]
    fn missing_trained_data_disables_cache_identity() -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        fs::write(dir.path().join("ara.traineddata"), b"Arabic only")?;
        let deadline = ProcessingDeadline::new(Duration::from_secs(10))?;
        assert_eq!(
            model_set_identity(OcrLanguage::Auto, Some(dir.path()), &deadline)?,
            None
        );
        Ok(())
    }

    #[test]
    fn corrupt_truncated_and_invalid_cache_records_are_misses() -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let entry = dir.path().join("entry.json");
        for bytes in [
            b"{".as_slice(),
            br#"{"version":"ocr-cache-v3","text""#.as_slice(),
            br#"{"version":"wrong","text":"old","confidence":null}"#.as_slice(),
            br#"{"version":"ocr-cache-v3","text":"bad","confidence":101}"#.as_slice(),
        ] {
            fs::write(&entry, bytes)?;
            assert!(read_cache(&entry).is_none());
        }
        assert!(read_cache(&dir.path().join("missing.json")).is_none());
        Ok(())
    }

    #[test]
    fn cache_publication_is_atomic_and_replaces_corrupt_entries() -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let entry = dir.path().join("cache.json");
        fs::write(&entry, b"{truncated")?;
        let value = OcrResult {
            text: "complete OCR record".to_string(),
            confidence: Some(87.5),
        };
        write_cache(&entry, &value)?;
        assert_eq!(read_cache(&entry), Some(value));
        assert_eq!(staging_file_count(dir.path())?, 0);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn newly_created_cache_directory_has_private_permissions() -> Result<(), Box<dyn Error>> {
        use std::os::unix::fs::PermissionsExt;

        let dir = TestDir::new()?;
        let cache = dir.path().join("private-cache");
        create_cache_directory(&cache)?;
        assert_eq!(fs::metadata(cache)?.permissions().mode() & 0o777, 0o700);
        Ok(())
    }

    #[test]
    fn failed_cache_serialization_preserves_previous_valid_record() -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let entry_path = dir.path().join("cache.json");
        let prior = OcrResult {
            text: "previous result".to_string(),
            confidence: Some(60.0),
        };
        write_cache(&entry_path, &prior)?;
        let replacement = CacheEntry {
            version: CACHE_VERSION.to_string(),
            text: "new result".to_string(),
            confidence: Some(90.0),
        };
        let result = write_cache_entry(&entry_path, &replacement, |writer, _| {
            writer.write_all(b"{partial")?;
            Err(io::Error::other("injected cache serialization failure").into())
        });
        assert!(result.is_err());
        assert_eq!(read_cache(&entry_path), Some(prior));
        assert_eq!(staging_file_count(dir.path())?, 0);
        Ok(())
    }

    #[test]
    fn concurrent_same_pdf_cache_readers_and_writers_only_observe_complete_records(
    ) -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let pdf = write_test_pdf(dir.path())?;
        let pdf_fingerprint = sha256_file(&pdf, u64::MAX, None)?;
        let settings = cache_settings(
            CACHE_VERSION,
            OcrLanguage::Arabic,
            300,
            None,
            "tesseract 5.3",
            "model-fixture",
        );
        let settings_hash = sha256_bytes(settings.as_bytes());
        let entry_path = cache_path(dir.path(), &pdf_fingerprint, &settings_hash, 1);
        write_cache(
            &entry_path,
            &OcrResult {
                text: "initial".to_string(),
                confidence: None,
            },
        )?;
        let worker_count = 8;
        let barrier = Arc::new(Barrier::new(worker_count));
        let handles = (0..worker_count)
            .map(|worker| {
                let path = entry_path.clone();
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || -> Result<(), String> {
                    barrier.wait();
                    if worker < worker_count / 2 {
                        write_cache(
                            &path,
                            &OcrResult {
                                text: format!("writer {worker}"),
                                confidence: Some(worker as f32 * 10.0),
                            },
                        )
                        .map_err(|error| error.to_string())?;
                    } else {
                        let observed = read_cache(&path)
                            .ok_or_else(|| "reader saw no complete entry".to_string())?;
                        if !(observed.text == "initial" || observed.text.starts_with("writer ")) {
                            return Err("reader observed invalid cache contents".to_string());
                        }
                    }
                    Ok(())
                })
            })
            .collect::<Vec<_>>();
        for handle in handles {
            handle.join().expect("cache worker panicked")?;
        }
        assert!(read_cache(&entry_path).is_some());
        assert_eq!(staging_file_count(dir.path())?, 0);
        Ok(())
    }

    #[test]
    fn tesseract_tsv_aggregates_word_confidence_and_ignores_invalid_values() {
        let tsv = concat!(
            "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext\n",
            "1\t1\t0\t0\t0\t0\t0\t0\t0\t0\t-1\t\n",
            "5\t1\t1\t1\t1\t1\t0\t0\t10\t10\t80.0\tBonjour\n",
            "5\t1\t1\t1\t1\t2\t12\t0\t10\t10\t100\tmonde\n",
            "5\t1\t1\t1\t2\t1\t0\t20\t10\t10\t-1\tarabe\n",
            "5\t1\t1\t1\t2\t2\t12\t20\t10\t10\tNaN\tinvalid\n",
            "5\t1\t1\t1\t2\t3\t24\t20\t10\t10\t101\talso-invalid\n",
        );
        let parsed = parse_tesseract_tsv(tsv).expect("well-formed TSV");
        assert_eq!(parsed.text, "Bonjour monde\narabe invalid also-invalid");
        assert_eq!(parsed.confidence, Some(90.0));
    }

    #[test]
    fn tesseract_tsv_blank_page_has_empty_text_and_null_confidence() {
        let tsv = concat!(
            "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext\n",
            "1\t1\t0\t0\t0\t0\t0\t0\t0\t0\t-1\t\n",
            "2\t1\t0\t0\t0\t0\t0\t0\t0\t0\t-1\t\n",
        );
        assert_eq!(
            parse_tesseract_tsv(tsv).unwrap(),
            OcrResult {
                text: String::new(),
                confidence: None,
            }
        );
    }

    #[test]
    fn tesseract_tsv_whitespace_only_word_has_null_confidence() {
        let tsv = format!("{TESSERACT_TSV_HEADER}\n5\t1\t1\t1\t1\t1\t0\t0\t10\t10\t80\t   \n");
        assert_eq!(
            parse_tesseract_tsv(&tsv).unwrap(),
            OcrResult {
                text: String::new(),
                confidence: None,
            }
        );
    }

    #[test]
    fn tesseract_tsv_requires_the_complete_standard_header() {
        let valid_blank = format!("{TESSERACT_TSV_HEADER}\n");
        assert_eq!(
            parse_tesseract_tsv(&valid_blank).unwrap(),
            OcrResult {
                text: String::new(),
                confidence: None,
            }
        );
        assert!(parse_tesseract_tsv("").unwrap_err().contains("empty"));

        let columns = TESSERACT_TSV_HEADER.split('\t').collect::<Vec<_>>();
        let missing = columns[..columns.len() - 1].join("\t");
        let extra = format!("{TESSERACT_TSV_HEADER}\textra");
        let mut reordered = columns.clone();
        reordered.swap(0, 1);
        let reordered = reordered.join("\t");
        let mut renamed = columns;
        renamed[10] = "confidence";
        let renamed = renamed.join("\t");

        for header in [missing, extra, reordered, renamed, "malformed".to_string()] {
            let error = parse_tesseract_tsv(&header).unwrap_err().to_string();
            assert!(error.contains("malformed Tesseract TSV header"));
        }
    }

    #[test]
    fn tesseract_tsv_preserves_mixed_arabic_latin_words_without_language_claims() {
        let header =
            "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext\n";
        for (first, second) in [("مرحبا", "Bonjour"), ("مرحبا", "Hello")] {
            let rows = format!(
                "{header}5\t1\t1\t1\t1\t1\t0\t0\t10\t10\t91\t{first}\n5\t1\t1\t1\t1\t2\t12\t0\t10\t10\t89\t{second}\n"
            );
            let parsed = parse_tesseract_tsv(&rows).expect("mixed UTF-8 TSV");
            assert_eq!(parsed.text, format!("{first} {second}"));
            assert_eq!(output_language(OcrLanguage::Auto), "auto");
        }
    }

    #[test]
    fn tesseract_tsv_invalid_header_or_row_is_an_error() {
        assert!(parse_tesseract_tsv("not a TSV header\n").is_err());
        assert!(parse_tesseract_tsv("level\tpage_num\tblock_num\n5\t1\t2\n")
            .unwrap_err()
            .contains("malformed"));
    }

    #[test]
    fn jsonl_schema_remains_compatible_and_confidence_is_nullable() -> Result<(), Box<dyn Error>> {
        let record = PageRecord {
            source_filename: "scan.pdf".to_string(),
            source_path: "scan.pdf".to_string(),
            page: 1,
            page_count: 2,
            language: "auto".to_string(),
            extractor: "ocr".to_string(),
            ocr: true,
            ocr_confidence: Some(88.0),
            text: "recognized".to_string(),
            text_norm: "recognized".to_string(),
        };
        let value: serde_json::Value = serde_json::to_value(record)?;
        let object = value.as_object().ok_or("JSONL record was not an object")?;
        let expected = [
            "source_filename",
            "source_path",
            "page",
            "page_count",
            "language",
            "extractor",
            "ocr",
            "ocr_confidence",
            "text",
            "text_norm",
        ];
        assert_eq!(object.len(), expected.len());
        for key in expected {
            assert!(object.contains_key(key), "missing schema field {key}");
        }
        assert_eq!(value["page"], 1);
        assert_eq!(value["page_count"], 2);
        assert_eq!(value["ocr"], true);
        assert_eq!(value["ocr_confidence"], 88.0);
        assert_eq!(value["extractor"], "ocr");
        assert_eq!(
            serde_json::to_value(Option::<f32>::None)?,
            serde_json::Value::Null
        );
        Ok(())
    }

    #[test]
    fn streaming_output_stages_each_record_and_text_page() -> Result<(), Box<dyn Error>> {
        let dir = TestDir::new()?;
        let jsonl_path = dir.path().join("stream.jsonl");
        let txt_path = dir.path().join("stream.txt");
        let mut jsonl = StreamingOutput::create(&jsonl_path)?;
        let mut text = StreamingOutput::create(&txt_path)?;
        for page in 1..=2 {
            let record = PageRecord {
                source_filename: "input.pdf".to_string(),
                source_path: "input.pdf".to_string(),
                page,
                page_count: 2,
                language: "en".to_string(),
                extractor: "text_layer".to_string(),
                ocr: false,
                ocr_confidence: None,
                text: format!("Page {page} text"),
                text_norm: format!("Page {page} text"),
            };
            text.write_text_page(page, &record.text)?;
            jsonl.write_record(&record)?;
        }
        let jsonl_stage = jsonl.finish()?;
        let txt_stage = text.finish()?;
        jsonl_stage.publish(&jsonl_path)?;
        txt_stage.publish(&txt_path)?;

        let records = fs::read_to_string(jsonl_path)?;
        assert_eq!(records.lines().count(), 2);
        assert!(records.contains("\"page\":1"));
        assert!(records.contains("\"page\":2"));
        assert_eq!(
            fs::read_to_string(txt_path)?,
            "--- page 1 ---\nPage 1 text\n\n--- page 2 ---\nPage 2 text"
        );
        Ok(())
    }
}
