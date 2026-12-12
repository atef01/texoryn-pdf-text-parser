# Runtime dependencies

This document separates tools needed to develop/build the parser from components needed to run it. The runtime assets currently present on a development machine are not necessarily part of a clone or release.

## Development and build dependencies

| Component | Purpose |
|---|---|
| Rust 2021 toolchain and Cargo | Compile and run the Rust application. |
| `pdfium-render` 0.8 | Rust PDFium bindings; configured with `pdfium_latest` and `image` features in `Cargo.toml`. |
| `image` 0.25 with `png` | Encode and decode rendered OCR pages as PNG; the renderer's JPEG feature remains enabled through feature unification. |
| `serde` with `derive`, and `serde_json` | Serialize page records and validate OCR cache entries. |
| `sha2` | Stream SHA-256 fingerprints of input PDFs, OCR settings, and selected trained-data files. |
| `Cargo.lock` | Records the dependency resolution used by Cargo. |

The crate manifest specifies compatible version ranges; the lockfile records the resolved versions. The parser does not expose a library API; its current integration surface is the CLI and its files.

## Required at runtime

### PDFium

PDFium is required for all PDF processing, including text-layer-only extraction. `--pdfium-dir DIR` directs the parser to try a library in that directory. If that binding attempt fails, the code also attempts to bind to a system PDFium library. If neither works, the parser returns an error.

The local asset snapshot contains `pdfium/lib/libpdfium.so`, reports PDFium version 160.0 (build 8193.0), and is an ELF 64-bit Linux x86-64 library. The `pdfium/` directory is ignored by Git, so it is not included in the repository's tracked files. A clean clone therefore needs a separately provisioned compatible PDFium library.

The bundled runtime currently targets **Linux x86-64 only**. The Rust crate may support other targets with suitable external runtimes, but this repository does not currently provide or document a verified PDFium binary/runtime matrix for them. The system PDFium fallback is environment-dependent.

The local library's dynamic dependencies resolve on the audit host. Deployment systems must still provide compatible system libraries and a compatible loader; the host result does not guarantee portability to another Linux distribution.

## Optional OCR runtime

Tesseract is only needed when the selected OCR policy actually uses OCR. Its executable must be available on `PATH`; the parser resolves it once and reuses the same executable for preflight, version identification, and OCR. When OCR is selected, the parser calls `--list-langs` and checks that every requested language is listed before processing the OCR page.

The required trained data depends on the selected language:

| Parser language | Tesseract languages requested |
|---|---|
| `ar` | `ara` |
| `fr` | `fra` |
| `en` | `eng` |
| `auto` | `ara+fra+eng` |

`--tessdata DIR` supplies an explicit trained-data directory to Tesseract. Otherwise the Tesseract installation's configured/default data location is used. Every model in the selection must be available in that active directory; preflight reports all missing model names (for example, `Tesseract language models not installed: ara, fra, eng`) and does not silently select a subset. OCR also depends on PDFium rendering the page and the image being saved before Tesseract is invoked.

The local `tessdata_best/` snapshot contains `ara.traineddata` and `eng.traineddata`, but not `fra.traineddata`. The parser supports explicit `--lang en` when `eng.traineddata` is available. The local bundle therefore supports `ar` and `en`, but not `fr` or `auto` (which requires all three models). Like `pdfium/`, `tessdata_best/` is ignored by Git and absent from the tracked repository.

The parser requests Tesseract TSV output so it can recover word-level confidence. For cache identity it hashes the actual selected `.traineddata` contents. An explicit `--tessdata` directory is passed to preflight and OCR and takes precedence over `TESSDATA_PREFIX`. Otherwise, a directory reported by the resolved executable's `--list-langs` output is authoritative. If that output omits the path, a configured `TESSDATA_PREFIX` is accepted only when exactly one supported prefix location contains every requested model. Without an explicit or authoritative directory, caching is disabled; the parser does not infer active data from conventional paths. OCR can still proceed after preflight.

## Runtime provisioning status

This parser repository does not currently download, checksum-verify, or install PDFium or Tesseract assets. Nor does it publish a verified multi-platform parser/runtime matrix here.

The future main Python application (`atef01/Texoryn`) is intended to detect OS and architecture, download a compatible parser release, verify the release checksum, install the executable into a managed runtime directory, and invoke it through an adapter. That managed runtime system is **not implemented yet**. Tesseract and its trained data remain separate optional OCR runtime requirements in the current design.
