# Known limitations

This document describes current behavior and observed constraints. It does not imply that planned fixes or future application capabilities are available.

## OCR is not fully functional in the current asset snapshot

- The local `tessdata_best/` directory contains `ara.traineddata` and `eng.traineddata`, but no `fra.traineddata`.
- `--lang fr` requests `fra`, so French OCR cannot pass the current Tesseract language check with these assets.
- When `--lang auto` does not resolve to Arabic or French before OCR, the parser requests both `ara+fra`. Automatic OCR therefore cannot pass the current language check without both trained data files.
- The OCR path renders a page, converts it to an image, and saves it with a `.png` filename before invoking Tesseract. A PNG rendering/saving failure with an `UnsupportedError` was previously reported. It was **not reproduced during this documentation work**; the source path confirms that a render/save error aborts the run and provides no fallback.
- Tesseract and language-data availability are checked only after a page is selected for OCR. `--ocr never` does not require Tesseract, but still requires PDFium.

The local trained-data directory is ignored by Git and is not part of a clean clone. Availability in this local checkout is not a guarantee of shipped OCR assets.

## Heuristic selection and language labels

- `--ocr auto` selects OCR when the trimmed text layer has fewer than 20 UTF-8 bytes. Rust's `String::len()` measures bytes, not Unicode characters. The threshold does not assess text quality, reading order, legibility, or extraction accuracy.
- Language detection counts characters in a limited Arabic Unicode block and ASCII/Latin-1 ranges. It labels sufficiently large Latin text as French, even though Latin characters alone cannot establish that the text is French.
- If automatic detection remains unresolved, `auto` is passed to the output and maps to the combined Tesseract language request `ara+fra` for OCR.
- `ocr_confidence` is currently always `null`; no confidence score is computed.

## Platform and runtime assets

The local bundled PDFium library is Linux x86-64 specific. The `pdfium/` and `tessdata_best/` directories are Git-ignored, so they are not included in tracked source. A clone or deployment must provide a compatible PDFium runtime; OCR additionally needs Tesseract and the selected trained data.

The repository does not define or verify a complete cross-platform runtime matrix. Do not assume the local binary runs on macOS, Windows, Linux ARM, or a different Linux userspace.

## Cache limitations

- The cache key uses a non-cryptographic 64-bit FNV-1a hash of the PDF bytes and a settings string containing requested language, DPI, and tessdata path, plus page number.
- The key does not fingerprint the Tesseract executable version or trained-data contents. Replacing those at the same path may reuse old OCR text.
- Cache entries have no schema/version marker. If a matching file can be read but does not deserialize as the expected tuple, the run returns an error rather than recomputing that page.
- The cache is page-level OCR output, stored as JSON under the configured directory. The default `.texoryn-cache` is relative to the working directory.
- By default, the parser attempts to delete matching cache files after successful output. `--keep-cache` preserves them. Cleanup errors are ignored, and stale cache entries for other keys are not globally removed.
- There is no cache locking or coordination between concurrent processes.

## Temporary files, output, and failures

OCR images are stored as `page-<number>.png` beneath a temporary directory named `texoryn-<process-id>` in the system temp directory. The path is predictable, the directory is not created using an exclusive secure-temporary-directory API, and cleanup is attempted only after successful completion. Image or directory cleanup errors are ignored; failures earlier in processing can leave temporary page images behind.

JSONL records are accumulated in memory and written only after all pages have been processed. The output is first written to a sibling path with a `.jsonl.tmp` extension and then renamed. Runs targeting the same output path can conflict; there is no locking. If optional plain-text output fails after JSONL has been written, the command can report failure even though the JSONL file already exists.

PDFium, page text extraction, rendering, Tesseract, serialization, and filesystem errors stop the complete invocation. The parser does not emit per-page error records, impose a subprocess timeout, or implement a partial-result mode.

## Security and resource management

- PDF input and extracted page records are held in memory; PDF bytes are read in full to calculate the cache key. No explicit PDF-size, page-count, render-size, processing-time, or memory limit is enforced.
- DPI is required to be greater than zero, but has no upper bound. Large values may demand excessive rendering resources.
- Temporary page images can contain sensitive document content and may remain after an error.
- The cache uses a fast, non-cryptographic hash and trusts readable cache contents that deserialize to the expected type; it is not designed as a secure integrity boundary.
- Input PDFs and text-layer contents should be treated as untrusted. Deployments should apply process-level resource limits, isolate writable runtime/cache/temp directories, and restrict access to generated files.
- Tesseract is invoked without a shell, but its executable is resolved from `PATH` and subprocess execution has no timeout.

These are operational cautions for downstream applications, not claims that a particular exploit has been demonstrated.

## Current versus future capabilities

Currently implemented: generic page-level text-layer extraction, heuristic OCR selection, conditional Tesseract invocation, per-page JSONL output, optional plain-text output, and a local OCR cache.

Not implemented here: JORT-specific document parsing, application APIs or persistence, a Python adapter, strict downstream JSONL validation/normalization, managed parser installation, release checksum verification, OCR health probes, reliable French/automatic OCR with the current assets, or a verified cross-platform PDFium distribution.
