# Texoryn PDF Text Parser

Texoryn PDF Text Parser is an independent Rust component in the Texoryn ecosystem. It extracts generic PDF page text from an existing text layer and can use Tesseract OCR for pages selected for OCR. It emits one JSONL record per page and can optionally write a plain-text document.

It does not implement application APIs, ingestion workflows, document classification, JORT-specific parsing, or a frontend. In particular, it does not split announcements, identify JORT IDs, classify categories, infer titles, extract entities, or apply JORT-specific header/footer rules.

## Repository relationship

- [`atef01/Texoryn`](https://github.com/atef01/Texoryn) is the main Python application.
- [`atef01/texoryn-pdf-text-parser`](https://github.com/atef01/texoryn-pdf-text-parser) is this independent Rust parser.

The future Python application is intended to detect the supported operating system and architecture, download a compatible parser release, verify its checksum, install it in a managed runtime directory, invoke it through a Python parser adapter, and validate and normalize its JSONL output. **That managed runtime and adapter are not implemented yet.** The parser must currently be built or otherwise provided and invoked separately.

## Current status

Text-layer extraction is implemented. OCR is conditional on Tesseract and compatible trained data, and should not be considered fully functional in the current repository snapshot:

- The local bundled PDFium library is Linux x86-64 specific, and the `pdfium/` and `tessdata_best/` asset directories are ignored by Git rather than included in a clone.
- The CLI accepts `--lang ar`, `fr`, `en`, and `auto`. `auto` uses `ara+fra+eng` for OCR and leaves the JSONL language label as `auto`; it does not claim single-language detection.
- The local `tessdata_best/` directory contains Arabic and English trained data but no French `fra.traineddata`; therefore `fr` and `auto` require other suitable data.
- PNG encoding is enabled and covered by a rendered-image round-trip test. Arabic OCR has been manually verified when its model is available.
- Input size, page count, DPI, rendered dimensions, rendered pixels, and overall processing time have configurable limits. Defaults are conservative starting values and have not yet been benchmarked against a representative corpus.
- OCR output is read from Tesseract TSV; `ocr_confidence` is the arithmetic mean of valid word confidences (0–100), not a calibrated probability. Blank OCR pages retain empty text and null confidence.
- OCR cache keys use SHA-256 for the PDF, settings, and actual selected trained-data files, and include the Tesseract version. Caching is disabled when the active trained-data directory cannot be confirmed; entries are atomically staged and retained.

See [known limitations](docs/known-limitations.md) for the full status.

## Development requirements

- Rust 2021 toolchain and Cargo.
- Cargo dependencies declared in `Cargo.toml` and locked in `Cargo.lock`.

The parser uses `pdfium-render` with the `pdfium_latest` and `image` features, `image` with PNG support, `serde`, `serde_json`, and `sha2` for cryptographic cache identity. These are development/build dependencies; they do not bundle the PDFium runtime library or Tesseract OCR language data into a Git clone.

## Runtime requirements

- A compatible PDFium library is required for all parsing, including text-layer extraction. The parser first tries `--pdfium-dir` when provided and then falls back to a system PDFium library.
- Tesseract is required only when a page is selected for OCR. The requested trained data must be available to Tesseract.
- The only currently observed bundled PDFium runtime targets Linux x86-64. No verified runtime assets for other operating systems or architectures are tracked.

See [runtime dependencies](docs/runtime-dependencies.md) for details and the distinction between development dependencies, required runtime components, and optional OCR components.

## Usage

```bash
texoryn input.pdf \
  --lang ar \
  --out output.jsonl \
  --txt-out output.txt
```

During development, the executable can be run with Cargo:

```bash
cargo run --release -- input.pdf --lang fr --out output.jsonl
```

The complete argument and exit contract is in the [CLI reference](docs/cli-reference.md). The [output schema](docs/output-schema.md) documents JSONL fields and normalization.

## Documentation

- [Architecture](docs/architecture.md)
- [CLI reference](docs/cli-reference.md)
- [Output schema](docs/output-schema.md)
- [Runtime dependencies](docs/runtime-dependencies.md)
- [Known limitations](docs/known-limitations.md)
