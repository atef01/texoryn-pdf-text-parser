# Texoryn

Texoryn is a generic Arabic/French PDF full-text extractor inspired by the OCR/rendering pipeline in `rag-parse-pdfium`.

It deliberately does **not** implement JORT logic. It does not split announcements, detect JORT IDs, classify categories, infer titles, extract entities, or apply JORT-specific footer/header rules. It writes one JSONL record per PDF page and can also write one plain-text document.

## Requirements

- Rust/Cargo
- PDFium (system library or `--pdfium-dir`)
- Tesseract for scanned pages
- `tesseract-ocr-ara` for Arabic and `tesseract-ocr-fra` for French

## Usage

```bash
cargo run --release -- input.pdf \
  --lang ar \
  --out output.jsonl \
  --txt-out output.txt
```

French:

```bash
cargo run --release -- input.pdf --lang fr --out output.jsonl
```

Useful options:

- `--lang ar|fr|auto`
- `--ocr auto|always|never`
- `--dpi 300`
- `--tessdata DIR`
- `--pdfium-dir DIR`
- `--cache DIR`
- `--keep-cache`

The output contains `source_filename`, page information, selected language, extraction method, OCR confidence when available, original page text, and whitespace-normalized text.

