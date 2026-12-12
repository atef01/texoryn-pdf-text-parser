# Known limitations

This document describes current behavior and observed constraints. It does not imply that planned fixes or future application capabilities are available.

## OCR data availability

- The local `tessdata_best/` directory contains `ara.traineddata` and `eng.traineddata`, but no `fra.traineddata`.
- `--lang fr` requires `fra`; `--lang auto` requires all of `ara`, `fra`, and `eng`. Both fail preflight when the active tessdata directory lacks French data.
- Explicit `--lang en` maps to `eng`; the presence of `eng.traineddata` alone does not satisfy `auto`, which deliberately requires all three models.
- `auto` is multilingual OCR mode, not single-language detection. The JSONL language label remains `auto`, and Latin text is not automatically labeled French.
- The PNG encoding feature is enabled and covered by a rendered-image round-trip test. Arabic OCR has been manually verified with available Arabic data; French and multilingual `auto` are not verified with the local bundle.
- Tesseract and language-data availability are checked only after a page is selected for OCR. `--ocr never` does not require Tesseract, but still requires PDFium.

The local trained-data directory is ignored by Git and is not part of a clean clone. Availability in this local checkout is not a guarantee of shipped OCR assets.

## OCR selection and language labels

- `--ocr auto` selects OCR when the trimmed text layer has fewer than 20 UTF-8 bytes. Rust's `String::len()` measures bytes, not Unicode characters. The threshold does not assess text quality, reading order, legibility, or extraction accuracy.
- `--lang auto` requires the Arabic, French, and English models for every OCR page. Multilingual model selection can increase memory use and latency and is not guaranteed to match a language-specific model's accuracy.
- `ocr_confidence` is currently always `null`; no confidence score is computed.

## Platform and runtime assets

The local bundled PDFium library is Linux x86-64 specific. The `pdfium/` and `tessdata_best/` directories are Git-ignored, so they are not included in tracked source. A clone or deployment must provide a compatible PDFium runtime; OCR additionally needs Tesseract and the selected trained data.

The repository does not define or verify a complete cross-platform runtime matrix. Do not assume the local binary runs on macOS, Windows, Linux ARM, or a different Linux userspace.

## Cache limitations

- The cache key uses a non-cryptographic 64-bit FNV-1a hash of the PDF bytes and a versioned settings string containing requested language, selected Tesseract model names, DPI, and tessdata path, plus page number.
- The key does not fingerprint the Tesseract executable version or trained-data contents. Replacing those at the same path may reuse old OCR text. A future managed runtime should provide a verified model-set identity or checksums and include them in the key; filename presence is not integrity verification.
- If a matching cache file can be read but does not deserialize as the expected tuple, the run returns an error rather than recomputing that page.
- The cache is page-level OCR output, stored as JSON under the configured directory. The default `.texoryn-cache` is relative to the working directory.
- By default, the parser attempts to delete matching cache files after successful output. `--keep-cache` preserves them. Cleanup errors are ignored, and stale cache entries for other keys are not globally removed.
- There is no cache locking or coordination between concurrent processes.

## Temporary files, output, and failures

OCR images are stored as `page-<number>.png` beneath a uniquely named, exclusively created invocation directory in the system temp directory. The directory uses private mode `0700` on Unix; Windows uses the temporary directory's inherited ACL. An RAII guard removes the image after each Tesseract attempt and removes the invocation directory on ordinary returns and errors. Cleanup is best-effort during unwinding and cannot run after `SIGKILL` or power loss.

JSONL records are accumulated in memory and written only after all pages have been processed. JSONL and optional TXT are each written to a unique, exclusively created sibling staging file; each is flushed and synchronized before either output is published. Ordinary processing, serialization, and write errors remove owned staging files and preserve previous final outputs. Abrupt termination or power loss can leave uniquely named staging files; no automatic stale-file sweep is performed because a matching filename prefix alone does not prove ownership.

The two final renames are not a cross-file transaction. JSONL is published first. If its rename fails, neither new output is published. If JSONL succeeds but TXT publication fails, the new JSONL remains published, the previous TXT remains, and the parser returns an error that identifies this partial publication. Atomicity and replacement behavior for each rename depend on the host filesystem and platform. Staging-file data is synchronized, but parent directories are not explicitly synchronized, so power-loss durability of the rename is not guaranteed. Concurrent runs can still race on the same final destinations.

Before processing, output paths are resolved and checked so neither output aliases the input PDF and JSONL and text outputs do not alias each other. Canonical paths detect relative, `.`/`..`, and symbolic-link aliases. Existing-file identity checks detect hard links on Unix and Windows where the standard library exposes file identifiers. Case-only aliases between two nonexistent names on a case-insensitive filesystem, and aliases on some remote, virtual, or unusual filesystems, may not be reliably detected. Path validation is not protected against another process replacing paths or links after validation.

PDFium, page text extraction, rendering, Tesseract, serialization, and filesystem errors stop the complete invocation. The parser does not emit per-page error records or implement a partial-result mode.

Tesseract preflight is bounded to 10 seconds. Each individual OCR invocation is bounded by `--ocr-timeout SECONDS` (default 120 seconds); the initial value is configurable but has not been benchmark-derived. These timeouts do not cap total document-processing duration. OCR stdout capture is limited to 16 MiB and stderr to 1 MiB; exceeding either limit fails OCR rather than accepting truncated output. Nonzero-exit stderr diagnostics are limited to a 4 KiB excerpt. The limits should be measured against representative large-page and multilingual workloads.

On Unix, timeout and output-limit handling signals the Tesseract process group and waits for the direct child to be reaped. This is best-effort process-tree cleanup: a descendant that creates a new session or otherwise detaches can survive. On platforms without process-group termination, only the direct child is terminated; a descendant retaining inherited output pipes can outlive the parser, although the parser bounds how long it waits for pipe readers.

## Security and resource management

- PDF input and extracted page records are held in memory; PDF bytes are read in full to calculate the cache key. No explicit PDF-size, page-count, render-size, processing-time, or memory limit is enforced.
- DPI is required to be greater than zero, but has no upper bound. Large values may demand excessive rendering resources.
- Temporary page images contain sensitive document content. RAII removes them on ordinary errors, but cleanup is best-effort and cannot run after forced termination or power loss.
- The cache uses a fast, non-cryptographic hash and trusts readable cache contents that deserialize to the expected type; it is not designed as a secure integrity boundary.
- Input PDFs and text-layer contents should be treated as untrusted. Deployments should apply process-level resource limits, isolate writable runtime/cache/temp directories, and restrict access to generated files.
- Tesseract is invoked without a shell and its executable is resolved from `PATH`. Per-process timeouts and captured-output limits are enforced, but no overall job deadline, PDF/resource limit, or guaranteed cross-platform descendant termination is provided.

These are operational cautions for downstream applications, not claims that a particular exploit has been demonstrated.

## Current versus future capabilities

Currently implemented: generic page-level text-layer extraction, heuristic OCR selection, conditional Tesseract invocation, per-page JSONL output, optional plain-text output, and a local OCR cache.

Not implemented here: JORT-specific document parsing, application APIs or persistence, a Python adapter, strict downstream JSONL validation/normalization, managed parser installation, release checksum verification, OCR health probes, reliable French/automatic OCR with the current assets, or a verified cross-platform PDFium distribution.
