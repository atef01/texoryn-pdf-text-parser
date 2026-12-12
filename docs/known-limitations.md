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
- Local, unpinned mixed-script smoke checks completed successfully: an Arabic/English sample was recognized, while one Arabic/French sample returned only its Latin line. These small, layout-dependent checks are not a reproducible accuracy benchmark; mixed-language OCR quality remains unverified without pinned model assets and representative fixtures.
- `ocr_confidence` is the arithmetic mean of valid Tesseract word-level TSV confidence values (0–100), not a calibrated probability. Text-layer pages and blank pages without valid word values use `null`.
- Successful TSV with no recognized words produces empty text and null confidence. Missing/malformed TSV headers or rows are processing errors.

## Platform and runtime assets

The local bundled PDFium library is Linux x86-64 specific. The `pdfium/` and `tessdata_best/` directories are Git-ignored, so they are not included in tracked source. A clone or deployment must provide a compatible PDFium runtime; OCR additionally needs Tesseract and the selected trained data.

The repository does not define or verify a complete cross-platform runtime matrix. Do not assume the local binary runs on macOS, Windows, Linux ARM, or a different Linux userspace.

## Cache limitations

- The cache key uses SHA-256 for PDF content and versioned OCR settings, including page number, requested language/models, DPI, Tesseract PSM/OEM, and Tesseract version. It includes SHA-256 of each selected `.traineddata` file's contents, not merely its path.
- The parser resolves the Tesseract executable once and reuses it with the same captured `TESSDATA_PREFIX` and `--tessdata` configuration for preflight, version identification, and OCR. An explicit `--tessdata` directory takes precedence. Otherwise, a directory reported by that executable's `--list-langs` output is authoritative; when that output omits the path, a configured `TESSDATA_PREFIX` is accepted only if exactly one supported prefix location contains every requested model.
- The parser does not infer the active default directory from conventional filesystem paths. If the active directory cannot be confirmed, or any selected model file cannot be located or read, cache use is disabled for that invocation; OCR can still proceed after normal Tesseract preflight.
- Cache entries have a size bound and validate JSON structure, cache version, and confidence range. Corrupt, truncated, unreadable, or invalid entries are treated as misses and recomputed.
- Writers use unique sibling staging files, flush/sync, and atomic rename where supported. Concurrent cache readers observe a complete entry; concurrent writers may duplicate OCR but cannot publish partial JSON records. There is deliberately no lock; duplicate work avoids lock-recovery complexity.
- Cache files are never automatically removed. This avoids deleting entries another active process may be reading or publishing. `--keep-cache` remains accepted for compatibility but is redundant; future cleanup should be an explicit maintenance operation.
- Newly created cache directories are set to mode `0700` on Unix; permissions on an existing cache directory are not changed. Windows uses the inherited directory ACL.
- Rename replacement and parent-directory durability vary by platform. Cache write errors are warnings and do not discard successfully extracted OCR output.
- Cache storage is not encrypted or authenticated. Treat the cache directory as sensitive because entries contain extracted text.

## Temporary files, output, and failures

OCR images are stored as `page-<number>.png` beneath a uniquely named, exclusively created invocation directory in the system temp directory. Dimension and pixel limits are checked before rendering. The directory uses private mode `0700` on Unix; Windows uses the temporary directory's inherited ACL. An RAII guard removes the image after each Tesseract attempt and removes the invocation directory on ordinary returns and errors. Cleanup is best-effort during unwinding and cannot run after `SIGKILL` or power loss.

JSONL records are serialized page by page into a unique, exclusively created sibling staging file; optional TXT is appended page by page, avoiding a document-wide text copy. Both are flushed and synchronized before either output is published. Ordinary processing, serialization, and write errors remove owned staging files and preserve previous final outputs. Abrupt termination or power loss can leave uniquely named staging files; no automatic stale-file sweep is performed because a matching filename prefix alone does not prove ownership.

The two final renames are not a cross-file transaction. JSONL is published first. If its rename fails, neither new output is published. If JSONL succeeds but TXT publication fails, the new JSONL remains published, the previous TXT remains, and the parser returns an error that identifies this partial publication. Atomicity and replacement behavior for each rename depend on the host filesystem and platform. Staging-file data is synchronized, but parent directories are not explicitly synchronized, so power-loss durability of the rename is not guaranteed. Concurrent runs can still race on the same final destinations.

Before processing, output paths are resolved and checked so neither output aliases the input PDF and JSONL and text outputs do not alias each other. Canonical paths detect relative, `.`/`..`, and symbolic-link aliases. Existing-file identity checks detect hard links on Unix and Windows where the standard library exposes file identifiers. Case-only aliases between two nonexistent names on a case-insensitive filesystem, and aliases on some remote, virtual, or unusual filesystems, may not be reliably detected. Path validation is not protected against another process replacing paths or links after validation.

PDFium, page text extraction, rendering, Tesseract, serialization, and filesystem errors stop the complete invocation. The parser does not emit per-page error records or implement a partial-result mode.

Tesseract preflight is bounded to 10 seconds. Each individual OCR invocation is bounded by `--ocr-timeout SECONDS` (default 120 seconds); the initial value is configurable but has not been benchmark-derived. Separately, `--max-duration` sets a cooperative deadline for the complete PDF operation. Immediately before starting Tesseract, the parser uses the smaller of the remaining overall time and the per-page timeout, and does not start OCR if the overall deadline has already expired. OCR stdout capture is limited to 16 MiB and stderr to 1 MiB; exceeding either limit fails OCR rather than accepting truncated output. Nonzero-exit stderr diagnostics are limited to a 4 KiB excerpt. The limits should be measured against representative large-page and multilingual workloads.

The overall deadline cannot interrupt PDFium library calls or blocking filesystem operations safely. Those operations can overrun while in progress; the parser checks the deadline when control returns. Tesseract termination and child reaping can also require a short cleanup grace period, so this is not a hard real-time limit.

On Unix, timeout and output-limit handling signals the Tesseract process group and waits for the direct child to be reaped. This is best-effort process-tree cleanup: a descendant that creates a new session or otherwise detaches can survive. On platforms without process-group termination, only the direct child is terminated; a descendant retaining inherited output pipes can outlive the parser, although the parser bounds how long it waits for pipe readers.

## Security and resource management

- Initial configurable defaults are 512 MiB input, 2,000 pages, 36–600 DPI, 20,000 pixels per dimension, 40 million rendered pixels per page, and 1,800 seconds overall. They are conservative starting values, not benchmark-derived requirements; representative workload benchmarking is still needed.
- The PDF is streamed through SHA-256 rather than copied wholly into memory. Observed size is checked while hashing. A file can still be replaced after fingerprinting and before PDFium opens its path.
- Page count is checked after PDFium loads the document. PDFium's internal document/page structures may allocate before this check; there is no process memory limit.
- Render dimensions and pixel multiplication are checked before image rendering. The per-page cap bounds the requested render and temporary image, but PDFium/image-library internal overhead and compressed text expansion are not strictly bounded.
- Page records stream to JSONL; TXT is accumulated only when requested and is also streamed. A single page's extracted and normalized text remains in memory, and there is no separate per-page text-layer byte cap.
- DPI is required to be within configurable minimum/maximum bounds. Increasing limits or DPI may increase CPU, memory, or temporary disk use.
- Temporary page images contain sensitive document content. RAII removes them on ordinary errors, but cleanup is best-effort and cannot run after forced termination or power loss.
- Cache identity uses SHA-256 for the PDF, settings, Tesseract version, and selected trained-data contents. Cache records are structurally and version validated, but are not authenticated or encrypted; writable cache contents are not a security boundary and may contain extracted text.
- Input PDFs and text-layer contents should be treated as untrusted. Deployments should apply process-level resource limits, isolate writable runtime/cache/temp directories, and restrict access to generated files.
- Tesseract is invoked without a shell using one executable resolved from `PATH` for the invocation. Per-process timeouts, captured-output limits, resource caps, and a cooperative overall deadline are enforced. The overall deadline is checked between stages/pages and after rendering; Tesseract is constrained to the time remaining immediately before it starts. PDFium and blocking filesystem operations are not safely interruptible and can overrun until control returns; process termination/reaping also has a cleanup grace. Descendant termination remains platform-dependent.

These are operational cautions for downstream applications, not claims that a particular exploit has been demonstrated.

## Current versus future capabilities

Currently implemented: generic page-level text-layer extraction, heuristic OCR selection, conditional Tesseract invocation, per-page JSONL output, optional plain-text output, and a local OCR cache.

Not implemented here: JORT-specific document parsing, application APIs or persistence, a Python adapter, strict downstream JSONL validation/normalization, managed parser installation, release checksum verification, OCR health probes, reliable French/automatic OCR with the current assets, or a verified cross-platform PDFium distribution.
