# Architecture

## Component boundary

This repository, [`atef01/texoryn-pdf-text-parser`](https://github.com/atef01/texoryn-pdf-text-parser), is an independent Rust PDF extraction component. The separate [`atef01/Texoryn`](https://github.com/atef01/Texoryn) repository is the main Python application. This parser does not include that application's API, storage, ingestion, retrieval, or user interface.

The parser accepts a PDF path and command-line options. It uses PDFium to open the document and enumerate pages. For each page it reads the text layer, selects an extractor according to `--ocr`, obtains the text from the layer or (when selected) renders the page for Tesseract, then serializes that page record directly into a staging JSONL file. Optional plain text is staged page by page; neither all page records nor a second document-wide text copy is accumulated in memory.

## Execution flow

1. Parse options and validate the input/output paths and configured limits. The defaults are 512 MiB input, 2,000 pages, 36–600 DPI, 20,000 pixels per dimension, 40 million pixels per rendered page, and a 1,800-second overall deadline.
2. Stream the input through SHA-256, enforcing the input-size cap without retaining a second in-memory copy. A file can still be replaced after fingerprinting and before PDFium opens it; this TOCTOU race is not eliminated.
3. Create an exclusively named invocation temp directory. On Unix it has mode `0700`; an ownership guard removes it on ordinary returns and errors.
4. Bind PDFium: try `--pdfium-dir` when supplied, then the system library. Load the PDF, check the page count before application-level iteration/output accumulation, and start exclusive sibling staging files.
5. For each page, check the overall deadline and extract its text layer. `--ocr never` uses that layer; `--ocr always` selects OCR; `--ocr auto` selects OCR when the trimmed text layer is fewer than 20 UTF-8 bytes.
6. When OCR is selected, resolve the Tesseract executable once and reuse it with the same captured `TESSDATA_PREFIX` and `--tessdata` configuration for preflight, version identification, and OCR. Preflight also resolves the active trained-data directory: explicit `--tessdata` takes precedence; otherwise, the directory reported by `--list-langs` is authoritative, or a configured `TESSDATA_PREFIX` is accepted only when exactly one supported location matches all requested models. A conventional default path is never treated as proof of the active directory. If the directory cannot be confirmed or its model files cannot be read, caching is disabled for the invocation.
7. Read and validate a bounded cache record, or render the page after checked dimension/pixel calculations, save a PNG in the private invocation directory, run TSV OCR within the smaller of `--ocr-timeout` and the overall time remaining, and remove the image after the attempt.
8. Serialize each record immediately to the JSONL stage and append eligible page text to the TXT stage. Both stages are flushed and synchronized before either is published. Rename JSONL first and TXT second.
9. Keep immutable-content-keyed cache entries. No automatic cleanup runs because a process cannot safely infer that another concurrent invocation is not using an entry.

Errors returned by PDFium, page text extraction, OCR, serialization, or file operations stop the run. There is no per-page error record or fallback after a selected OCR operation fails.

## Tesseract process supervision

The parser launches Tesseract directly without a shell. `--ocr-timeout SECONDS` sets the positive, per-page OCR timeout; the initial default is 120 seconds and is configurable because no benchmark-derived default has been established. The `--list-langs` preflight has a separate fixed 10-second timeout. `--max-duration` is a separate cooperative deadline for the complete document operation. Immediately after page rendering/PNG encoding, the parser recalculates the remaining duration and uses the smaller of it and `--ocr-timeout`; if the deadline has expired, Tesseract is not started. PDFium calls and blocking filesystem operations cannot be safely interrupted and may overrun until control returns.

The runner drains stdout and stderr concurrently with separate 16 MiB and 1 MiB capture limits. Reaching either limit terminates the operation and returns an error; OCR stdout is never silently truncated and accepted. OCR requests TSV output, from which text and word confidence are derived. Nonzero-exit diagnostics include a bounded stderr excerpt. Process spawn, monitoring, timeout, output-limit, and nonzero-exit errors are distinguished; OCR errors include the source PDF and 1-based page. The Tesseract version query for cache identity is also bounded.

On Unix the child is placed in a new process group, which is signaled on timeout or output-limit failure, then the direct child is waited for and reaped. This normally also stops descendants in that group, but descendants that deliberately detach may escape. On platforms without process-group termination only the direct child can be killed; a descendant retaining inherited output pipes may remain, and reader shutdown is bounded. The timeout default and output limits need validation against representative production documents and runtimes.

The JSONL and TXT renames are independent: if JSONL publication succeeds but TXT publication fails, the JSONL file is new while the prior TXT file remains. The parser reports this partial publication explicitly; two filesystem renames cannot provide a cross-file atomic transaction.

## Extraction and language selection

Text-layer extraction reads the page text and trims its outer whitespace. It does not need Tesseract, but still requires PDFium. `--ocr auto` is based only on the trimmed text layer's UTF-8 byte length; it does not assess whether the text is legible or accurate.

The parser does not infer a single language from text-layer character counts. Explicit `--lang ar`, `fr`, and `en` select Tesseract's `ara`, `fra`, and `eng` models respectively. `--lang auto` selects `ara+fra+eng` for every OCR page, providing a multilingual mode for Arabic/French/English mixtures rather than claiming that one language has been identified. Its JSONL `language` label remains `auto`; Latin text is not automatically classified as French. OCR word confidences are averaged arithmetically per page on Tesseract's 0–100 scale; this is a heuristic score, not a calibrated probability. Text-layer and blank pages have null confidence.

Before the first OCR page, preflight checks that every requested model is listed by Tesseract in the active tessdata directory. Missing model names are reported together. The parser does not download data or fall back to a subset of installed models.

## Future Texoryn application integration

The planned main Python application will manage compatible parser releases: detect a supported OS and architecture, download a compatible release, verify its checksum, install it into a managed runtime directory, execute it through a Python parser adapter, and validate and normalize the JSONL records. This managed runtime and adapter are **future capabilities and are not implemented in this repository or in the current main application setup**.

The adapter is expected to own subprocess timeouts, strict JSONL validation, and conversion into application-level normalized models. The Rust executable currently emits JSONL but does not implement that adapter contract.

## Cache and temporary data

The cache uses SHA-256 of PDF content, settings, Tesseract version, and the contents of each selected trained-data file, plus page number. Settings include cache/parser version, OCR-enabled state, language and model selection, DPI, and Tesseract PSM/OEM options. Cache identity uses the trained-data directory confirmed by preflight; it does not guess from conventional paths. Missing, ambiguous, or unreadable model files disable cache use; OCR itself remains available if Tesseract preflight succeeded. Cache entries are capped, parsed, version-checked, and confidence-validated; malformed/truncated entries are cache misses. Newly created cache directories use mode `0700` on Unix; existing permissions are preserved. Writes use unique sibling staging files, flush/sync, then atomic replacement on supported local filesystems. Concurrent readers see a complete old or new record; concurrent writers may duplicate OCR but cannot publish partial JSON. Parent-directory synchronization and remote-filesystem guarantees are platform-dependent.

OCR page images are named `page-<number>.png` inside the unique invocation directory and are removed after the Tesseract attempt, including ordinary spawn and nonzero-exit errors. The directory is removed by RAII on ordinary returns; this does not cover `SIGKILL` or power loss. JSONL and TXT use exclusive sibling staging and are synchronized before publication. No automatic stale-temp or cache sweep runs. The default cache is relative to the process working directory; `--keep-cache` remains accepted for compatibility, but entries are now always retained.

The default resource caps are initial operational safeguards rather than benchmark-derived requirements. The overall deadline is checked between stages/pages and passed as a remaining-time cap to Tesseract. PDFium calls and filesystem operations are not safely interruptible by this implementation; they may overrun the deadline while in progress, after which the parser reports the deadline error at the next check. If it expires during final renames, the parser reports that outputs may already have been published. Page text and PDFium's internal document/page structures can also consume memory beyond the limits imposed on rendered images.

See [known limitations](known-limitations.md) for security and resource-management implications and [runtime dependencies](runtime-dependencies.md) for PDFium and OCR requirements.
