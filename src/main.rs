//! Texoryn: generic Arabic/French/English PDF full-text extraction.
//!
//! This tool intentionally has no JORT-specific logic. It extracts one JSONL
//! record per PDF page, using the PDF text layer when usable and Tesseract OCR
//! when needed. It also writes a plain-text document when requested.

use pdfium_render::prelude::*;
use serde::Serialize;
use std::env;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::fs::{DirBuilder, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static OUTPUT_STAGING_ID: AtomicU64 = AtomicU64::new(0);
static TEMP_DIRECTORY_ID: AtomicU64 = AtomicU64::new(0);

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

fn run_with_image_cleanup<T>(
    image: TempImage,
    run: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    let result = run();
    let cleanup = image.cleanup();
    match (result, cleanup) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(run_error), Ok(())) => Err(run_error),
        (Ok(_), Err(cleanup_error)) => Err(cleanup_error),
        (Err(run_error), Err(cleanup_error)) => Err(io::Error::other(format!(
            "{run_error}; also failed to remove OCR image: {cleanup_error}"
        ))),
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

fn usage() -> &'static str {
    "texoryn <file.pdf> [options]\n\
Options:\n\
  --out PATH             JSONL output (default: <pdf-stem>.jsonl)\n\
  --txt-out PATH         optional plain-text output\n\
  --lang ar|fr|en|auto   OCR language (default: auto)\n\
  --ocr auto|always|never OCR policy (default: auto)\n\
  --dpi N                OCR render DPI (default: 300)\n\
  --tessdata DIR         Tesseract traineddata directory\n\
  --pdfium-dir DIR       directory containing PDFium\n\
  --cache DIR             page OCR cache (default: .texoryn-cache)\n\
  --keep-cache            keep page cache after successful parsing\n\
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
        fs::rename(&self.path, output)?;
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

fn stage_text(text: &str, output: &Path) -> Result<OutputStaging, Box<dyn Error>> {
    stage_output(output, |writer| {
        writer.write_all(text.as_bytes())?;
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
    validate_output_paths(&pdf, &out, txt_out.as_deref())?;
    Ok(Args {
        pdf,
        out,
        txt_out,
        lang,
        ocr,
        dpi,
        tessdata,
        pdfium_dir,
        keep_cache,
        cache_dir,
    })
}

fn hash64(bytes: &[u8]) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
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

fn check_tesseract(lang: OcrLanguage, tessdata: Option<&Path>) -> Result<(), Box<dyn Error>> {
    let mut cmd = Command::new("tesseract");
    cmd.arg("--list-langs");
    if let Some(dir) = tessdata {
        cmd.args([
            "--tessdata-dir",
            dir.to_str().ok_or("invalid tessdata path")?,
        ]);
    }
    let output = cmd.output().map_err(|_| "tesseract is required for OCR")?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).to_string().into());
    }
    let listed = String::from_utf8_lossy(&output.stdout);
    let missing = missing_tesseract_models(lang.tesseract_models(), &listed);
    if !missing.is_empty() {
        return Err(missing_tesseract_models_error(&missing).into());
    }
    Ok(())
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
    page: &PdfPage,
    page_number: u32,
    dpi: u32,
    lang: OcrLanguage,
    tessdata: Option<&Path>,
    tmp: &Path,
) -> Result<(String, Option<f32>), Box<dyn Error>> {
    let width = (page.width().value * dpi as f32 / 72.0).round() as i32;
    let image = page
        .render_with_config(&PdfRenderConfig::new().set_target_width(width))?
        .as_image();
    let image_file = TempImage::new(tmp.join(format!("page-{page_number}.png")));
    image.save(image_file.path())?;
    let mut cmd = Command::new("tesseract");
    cmd.arg(image_file.path()).arg("stdout").args([
        "-l",
        lang.tesseract_models(),
        "--psm",
        "3",
        "--oem",
        "1",
    ]);
    if let Some(dir) = tessdata {
        cmd.args([
            "--tessdata-dir",
            dir.to_str().ok_or("invalid tessdata path")?,
        ]);
    }
    let output = run_with_image_cleanup(image_file, || cmd.output())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).to_string().into());
    }
    Ok((
        String::from_utf8_lossy(&output.stdout).trim().to_string(),
        None,
    ))
}

fn cache_path(cache: &Path, pdf_hash: &str, settings_hash: &str, page: u32) -> PathBuf {
    cache.join(format!("{pdf_hash}_{settings_hash}_p{page}.json"))
}

fn cache_settings(lang: OcrLanguage, dpi: u32, tessdata: Option<&Path>) -> String {
    format!(
        "ocr-cache-v2:{}:{}:{}:{}",
        lang.as_str(),
        lang.tesseract_models(),
        dpi,
        tessdata
            .map(|path| path.display().to_string())
            .unwrap_or_default()
    )
}

fn main() -> Result<(), Box<dyn Error>> {
    let args = parse_args()?;
    let pdf_hash = hash64(&fs::read(&args.pdf)?);
    let settings = cache_settings(args.lang, args.dpi, args.tessdata.as_deref());
    let settings_hash = hash64(settings.as_bytes());
    let tmp = InvocationTempDir::create()?;
    fs::create_dir_all(&args.cache_dir)?;
    let pdfium = bind_pdfium(args.pdfium_dir.as_deref())?;
    let document = pdfium.load_pdf_from_file(&args.pdf, None)?;
    let page_count = document.pages().len() as u32;
    let mut records = Vec::new();
    let mut full_text = String::new();
    let mut ocr_checked = false;

    for (index, page) in document.pages().iter().enumerate() {
        let page_number = index as u32 + 1;
        let layer = page.text()?.all().replace("\r\n", "\n");
        let use_ocr = match args.ocr {
            OcrMode::Always => true,
            OcrMode::Never => false,
            OcrMode::Auto => layer.trim().len() < 20,
        };
        let (text, confidence, extractor) = if use_ocr {
            if !ocr_checked {
                check_tesseract(args.lang, args.tessdata.as_deref())?;
                ocr_checked = true;
            }
            let path = cache_path(&args.cache_dir, &pdf_hash, &settings_hash, page_number);
            if let Ok(raw) = fs::read_to_string(&path) {
                let value: (String, Option<f32>) = serde_json::from_str(&raw)?;
                (value.0, value.1, "ocr")
            } else {
                let result = ocr_page(
                    &page,
                    page_number,
                    args.dpi,
                    args.lang,
                    args.tessdata.as_deref(),
                    tmp.path(),
                )?;
                fs::write(&path, serde_json::to_vec(&result)?)?;
                let (text, confidence) = result;
                (text, confidence, "ocr")
            }
        } else {
            (layer.trim().to_string(), None, "text_layer")
        };
        let normalized = normalize_text(&text);
        if !normalized.is_empty() {
            full_text.push_str(&format!("\n\n--- page {} ---\n{}", page_number, text));
        }
        records.push(PageRecord {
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
        });
        eprintln!("page {}/{} ({})", page_number, page_count, extractor);
    }

    tmp.cleanup().map_err(|error| {
        format!("failed to remove parser temporary directory; outputs were not published: {error}")
    })?;
    let jsonl_staging = stage_jsonl(&records, &args.out).map_err(|error| {
        format!(
            "failed to stage JSONL output {}; no outputs were published: {error}",
            args.out.display()
        )
    })?;
    let txt_staging = args
        .txt_out
        .as_ref()
        .map(|path| {
            stage_text(full_text.trim_start(), path)
                .map(|staging| (staging, path.clone()))
                .map_err(|error| {
                    format!(
                        "failed to stage TXT output {}; no outputs were published: {error}",
                        path.display()
                    )
                })
        })
        .transpose()?;
    publish_outputs(jsonl_staging, &args.out, txt_staging)?;
    if !args.keep_cache {
        for page in 1..=page_count {
            let _ = fs::remove_file(cache_path(&args.cache_dir, &pdf_hash, &settings_hash, page));
        }
    }
    eprintln!(
        "wrote {} page records to {}",
        records.len(),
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

    fn staging_file_count(dir: &Path) -> io::Result<usize> {
        let mut count = 0;
        for entry in fs::read_dir(dir)? {
            if entry?.file_name().to_string_lossy().contains(".texoryn-") {
                count += 1;
            }
        }
        Ok(count)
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
        let run_result = run_with_image_cleanup::<()>(TempImage::new(image_path.clone()), || {
            fs::write(&image_path, b"temporary image")?;
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                "injected Tesseract spawn error",
            ))
        });
        assert!(run_result.is_err());
        assert!(!image_path.exists());

        let image_path = dir.path().join("page-2.png");
        let nonzero_result = run_with_image_cleanup(TempImage::new(image_path.clone()), || {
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

    #[cfg(unix)]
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
    fn cache_settings_separate_language_and_model_selection() {
        let arabic = cache_settings(OcrLanguage::Arabic, 300, None);
        let english = cache_settings(OcrLanguage::English, 300, None);
        let auto = cache_settings(OcrLanguage::Auto, 300, None);
        let auto_other_dir =
            cache_settings(OcrLanguage::Auto, 300, Some(Path::new("/another/tessdata")));

        assert_ne!(arabic, english);
        assert_ne!(english, auto);
        assert_ne!(auto, auto_other_dir);
        assert!(auto.contains("ara+fra+eng"));
        assert!(auto.starts_with("ocr-cache-v2:"));
    }
}
