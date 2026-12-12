# Architecture

## Component boundary

This repository, [`atef01/texoryn-pdf-text-parser`](https://github.com/atef01/texoryn-pdf-text-parser), is an independent Rust PDF extraction component. The separate [`atef01/Texoryn`](https://github.com/atef01/Texoryn) repository is the main Python application. This parser does not include that application's API, storage, ingestion, retrieval, or user interface.

The parser accepts a PDF path and command-line options. It uses PDFium to open the document and enumerate pages. For each page it reads the text layer, selects an extractor according to `--ocr`, obtains the text from the layer or (when selected) renders the page for Tesseract, then builds a page record. It accumulates records in memory before writing JSONL. It can also write a plain-text output with page separators.

## Execution flow

1. Parse the first positional argument as the PDF path and validate the file, language option, positive DPI and OCR timeout, and output destinations.
2. Read the PDF bytes to calculate a 64-bit FNV-1a hash for the page OCR cache.
3. Create the configured cache directory and an exclusively created, uniquely named invocation directory below the operating system's temporary directory. On Unix it has mode `0700`; an ownership guard removes it on ordinary returns and errors.
4. Bind PDFium: try the library in `--pdfium-dir` when supplied, then try the system library. Load the PDF and enumerate its pages.
5. For each page, extract its text layer. `--ocr never` uses that layer; `--ocr always` selects OCR; `--ocr auto` selects OCR when the trimmed text layer is fewer than 20 UTF-8 bytes.
6. When OCR is selected, run a bounded Tesseract preflight and check that the required language data are available. Read a matching cached OCR result if present; otherwise render the page, save a PNG inside the invocation directory, run Tesseract under a per-page deadline, and remove the image using an ownership guard on success or ordinary failure.
7. Build a record containing source information, page metadata, language, extraction method, raw text, and normalized text.
8. Remove the invocation directory, then fully stage JSONL and (if requested) TXT in unique sibling files. Flush and synchronize both staging files before publishing either. Rename JSONL first and TXT second.
9. Unless `--keep-cache` was specified, attempt to remove the cache entries for this document.

Errors returned by PDFium, page text extraction, OCR, serialization, or file operations stop the run. There is no per-page error record or fallback after a selected OCR operation fails.

## Tesseract process supervision

The parser launches Tesseract directly without a shell. `--ocr-timeout SECONDS` sets the positive, per-page OCR timeout; the initial default is 120 seconds and is configurable because no benchmark-derived default has been established. The `--list-langs` preflight has a separate fixed 10-second timeout. These deadlines bound each subprocess, not total document processing.

The runner drains stdout and stderr concurrently with separate 16 MiB and 1 MiB capture limits. Reaching either limit terminates the operation and returns an error; OCR stdout is never silently truncated and accepted. Nonzero-exit diagnostics include a bounded stderr excerpt. Process spawn, monitoring, timeout, output-limit, and nonzero-exit errors are distinguished; OCR errors include the source PDF and 1-based page.

On Unix the child is placed in a new process group, which is signaled on timeout or output-limit failure, then the direct child is waited for and reaped. This normally also stops descendants in that group, but descendants that deliberately detach may escape. On platforms without process-group termination only the direct child can be killed; a descendant retaining inherited output pipes may remain, and reader shutdown is bounded. The timeout default and output limits need validation against representative production documents and runtimes.

The JSONL and TXT renames are independent: if JSONL publication succeeds but TXT publication fails, the JSONL file is new while the prior TXT file remains. The parser reports this partial publication explicitly; two filesystem renames cannot provide a cross-file atomic transaction.

## Extraction and language selection

Text-layer extraction reads the page text and trims its outer whitespace. It does not need Tesseract, but still requires PDFium. `--ocr auto` is based only on the trimmed text layer's UTF-8 byte length; it does not assess whether the text is legible or accurate.

The parser does not infer a single language from text-layer character counts. Explicit `--lang ar`, `fr`, and `en` select Tesseract's `ara`, `fra`, and `eng` models respectively. `--lang auto` selects `ara+fra+eng` for every OCR page, providing a multilingual mode for Arabic/French/English mixtures rather than claiming that one language has been identified. Its JSONL `language` label remains `auto`; Latin text is not automatically classified as French.

Before the first OCR page, preflight checks that every requested model is listed by Tesseract in the active tessdata directory. Missing model names are reported together. The parser does not download data or fall back to a subset of installed models.

## Future Texoryn application integration

The planned main Python application will manage compatible parser releases: detect a supported OS and architecture, download a compatible release, verify its checksum, install it into a managed runtime directory, execute it through a Python parser adapter, and validate and normalize the JSONL records. This managed runtime and adapter are **future capabilities and are not implemented in this repository or in the current main application setup**.

The adapter is expected to own subprocess timeouts, strict JSONL validation, and conversion into application-level normalized models. The Rust executable currently emits JSONL but does not implement that adapter contract.

## Cache and temporary data

The cache stores only OCR results as JSON tuples. Its key is derived from the PDF's 64-bit hash, a settings hash, and the 1-based page number. The versioned settings hash includes the requested language, selected Tesseract model names, DPI, and tessdata path string, so different language/model selections do not reuse each other's cache entries. It does not fingerprint the Tesseract binary or trained-data contents; replacing models at the same path can still reuse stale OCR output. The hash is not cryptographic, and malformed cache JSON can fail the run. A follow-up should include the managed model-set identity or verified model checksums.

OCR page images are named `page-<number>.png` inside the unique invocation directory and are removed after the Tesseract attempt, including ordinary spawn and nonzero-exit errors. The directory is removed by RAII on ordinary returns; this does not cover `SIGKILL` or power loss. JSONL and TXT each use a unique, exclusively created sibling staging file, which is flushed and synchronized before rename. No automatic stale-temp sweep is performed because a filename prefix alone does not establish safe ownership. The default cache is relative to the process working directory; existing stale entries for other keys are not globally pruned.

See [known limitations](known-limitations.md) for security and resource-management implications and [runtime dependencies](runtime-dependencies.md) for PDFium and OCR requirements.
