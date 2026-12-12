//! Texoryn: generic Arabic/French PDF full-text extraction.
//!
//! This tool intentionally has no JORT-specific logic. It extracts one JSONL
//! record per PDF page, using the PDF text layer when usable and Tesseract OCR
//! when needed. It also writes a plain-text document when requested.

use pdfium_render::prelude::*;
use serde::Serialize;
use std::env;
use std::error::Error;
use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OcrMode {
    Auto,
    Always,
    Never,
}

#[derive(Debug)]
struct Args {
    pdf: PathBuf,
    out: PathBuf,
    txt_out: Option<PathBuf>,
    lang: String,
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
  --lang ar|fr|auto      OCR language (default: auto)\n\
  --ocr auto|always|never OCR policy (default: auto)\n\
  --dpi N                OCR render DPI (default: 300)\n\
  --tessdata DIR         Tesseract traineddata directory\n\
  --pdfium-dir DIR       directory containing PDFium\n\
  --cache DIR             page OCR cache (default: .texoryn-cache)\n\
  --keep-cache            keep page cache after successful parsing\n\
  -h, --help              show this help"
}

fn parse_args() -> Result<Args, Box<dyn Error>> {
    let mut values = env::args().skip(1).collect::<Vec<_>>();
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
    let mut lang = "auto".to_string();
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
            "--lang" => lang = next(&mut i)?,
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
    if !matches!(lang.as_str(), "ar" | "fr" | "auto") {
        return Err(format!("invalid --lang value: {}", lang).into());
    }
    if dpi == 0 {
        return Err("--dpi must be greater than zero".into());
    }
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

fn language_for_text(text: &str) -> String {
    let arabic = text
        .chars()
        .filter(|c| ('\u{0600}'..='\u{06ff}').contains(c))
        .count();
    let latin = text
        .chars()
        .filter(|c| c.is_ascii_alphabetic() || ('À'..='ÿ').contains(c))
        .count();
    if arabic > latin && arabic > 3 {
        "ar".into()
    } else if latin > 3 {
        "fr".into()
    } else {
        "auto".into()
    }
}

fn tesseract_lang(lang: &str) -> &str {
    match lang {
        "ar" => "ara",
        "fr" => "fra",
        _ => "ara+fra",
    }
}

fn check_tesseract(lang: &str, tessdata: Option<&Path>) -> Result<(), Box<dyn Error>> {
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
    for required in lang.split('+') {
        if !listed.lines().any(|line| line.trim() == required) {
            return Err(format!("Tesseract language '{}' is not installed", required).into());
        }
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
    lang: &str,
    tessdata: Option<&Path>,
    tmp: &Path,
) -> Result<(String, Option<f32>), Box<dyn Error>> {
    let width = (page.width().value * dpi as f32 / 72.0).round() as i32;
    let image = page
        .render_with_config(&PdfRenderConfig::new().set_target_width(width))?
        .as_image();
    let image_path = tmp.join(format!("page-{page_number}.png"));
    image.save(&image_path)?;
    let mut cmd = Command::new("tesseract");
    cmd.arg(&image_path).arg("stdout").args([
        "-l",
        tesseract_lang(lang),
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
    let output = cmd.output()?;
    let _ = fs::remove_file(&image_path);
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

fn main() -> Result<(), Box<dyn Error>> {
    let args = parse_args()?;
    let pdf_hash = hash64(&fs::read(&args.pdf)?);
    let settings = format!(
        "{}:{}:{}",
        args.lang,
        args.dpi,
        args.tessdata
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    );
    let settings_hash = hash64(settings.as_bytes());
    let tmp = env::temp_dir().join(format!("texoryn-{}", std::process::id()));
    fs::create_dir_all(&tmp)?;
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
        let selected_lang = if args.lang == "auto" {
            language_for_text(&layer)
        } else {
            args.lang.clone()
        };
        let use_ocr = match args.ocr {
            OcrMode::Always => true,
            OcrMode::Never => false,
            OcrMode::Auto => layer.trim().len() < 20,
        };
        let (text, confidence, extractor) = if use_ocr {
            if !ocr_checked {
                check_tesseract(tesseract_lang(&selected_lang), args.tessdata.as_deref())?;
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
                    &selected_lang,
                    args.tessdata.as_deref(),
                    &tmp,
                )?;
                fs::write(&path, serde_json::to_vec(&result)?)?;
                let (text, confidence) = result;
                (text, confidence, "ocr")
            }
        } else {
            (layer.trim().to_string(), None, "text_layer")
        };
        let language = if args.lang == "auto" {
            if selected_lang == "auto" {
                language_for_text(&text)
            } else {
                selected_lang
            }
        } else {
            args.lang.clone()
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
            language,
            extractor: extractor.to_string(),
            ocr: extractor == "ocr",
            ocr_confidence: confidence,
            text,
            text_norm: normalized,
        });
        eprintln!("page {}/{} ({})", page_number, page_count, extractor);
    }

    if let Some(parent) = args.out.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp_out = args.out.with_extension("jsonl.tmp");
    let file = fs::File::create(&tmp_out)?;
    let mut writer = BufWriter::new(file);
    for record in &records {
        serde_json::to_writer(&mut writer, record)?;
        writer.write_all(b"\n")?;
    }
    writer.flush()?;
    fs::rename(&tmp_out, &args.out)?;
    if let Some(path) = args.txt_out {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, full_text.trim_start())?;
    }
    if !args.keep_cache {
        for page in 1..=page_count {
            let _ = fs::remove_file(cache_path(&args.cache_dir, &pdf_hash, &settings_hash, page));
        }
    }
    let _ = fs::remove_dir_all(&tmp);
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
        Mutex,
    };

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
}
