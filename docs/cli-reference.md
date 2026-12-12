# CLI reference

## Invocation

```text
texoryn <file.pdf> [options]
```

The PDF path is the first positional argument. Options follow it. `-h` or `--help` anywhere in the argument list prints help and exits successfully before normal argument validation.

## Options

| Option | Default | Behavior and validation |
|---|---|---|
| `--out PATH` | Input path with its extension replaced by `.jsonl` | JSONL destination. Its parent directories are created when needed. |
| `--txt-out PATH` | Not written | Optional plain-text document with page separators. |
| `--lang ar\|fr\|en\|auto` | `auto` | OCR language or multilingual mode, also written to each record. Only these values are accepted. |
| `--ocr auto\|always\|never` | `auto` | OCR policy. `auto` selects OCR when the trimmed page text layer is fewer than 20 UTF-8 bytes; `always` selects it for every page; `never` always uses the text layer. |
| `--dpi N` | `300` | OCR render resolution. Must be within the configured `--min-dpi` and `--max-dpi` bounds. |
| `--max-input-mb N` | `512` | Maximum input PDF size in MiB. The input is size-checked and streamed through SHA-256 before PDFium opens it. |
| `--max-pages N` | `2000` | Maximum accepted page count. Checked after PDFium opens the document and before page iteration/output accumulation. |
| `--min-dpi N` | `36` | Lowest permitted value for `--dpi`. |
| `--max-dpi N` | `600` | Highest permitted value for `--dpi`. |
| `--max-render-width N` | `20000` | Maximum predicted rendered width in pixels. |
| `--max-render-height N` | `20000` | Maximum predicted rendered height in pixels. |
| `--max-pixels N` | `40000000` | Maximum predicted total pixels per rendered page. |
| `--max-duration SECONDS` | `1800` | Overall processing deadline, checked between processing stages/pages. Must be a positive unsigned integer. |
| `--ocr-timeout SECONDS` | `120` | Maximum duration for each individual page-level Tesseract OCR invocation. Must be a positive unsigned integer. The timeout is configurable; the initial default has not been benchmark-derived. |
| `--tessdata DIR` | Tesseract's configured/default data location | Optional trained-data directory passed to Tesseract. |
| `--pdfium-dir DIR` | No explicit directory | Directory in which to look for PDFium. If binding there fails, the parser still tries the system PDFium library. |
| `--cache DIR` | `.texoryn-cache` | OCR cache directory, relative to the process working directory unless an absolute path is supplied. |
| `--keep-cache` | Disabled | Accepted for compatibility. Cache entries are always retained; automatic cleanup is disabled to avoid deleting entries another process may be using. |
| `-h`, `--help` | N/A | Print usage and exit with status 0. |

Every option except `--keep-cache` and help requires a following value. Numeric resource limits must be positive; `--min-dpi` cannot exceed `--max-dpi`, and `--dpi` must be within that range. Unknown options, missing values, invalid language or OCR policy, invalid limits, and a missing/non-file PDF produce an error. Initial limits are conservative starting defaults, not benchmark-derived requirements; tune them for the deployment corpus.

Before PDFium opens the file, the parser checks its metadata size and streams it through SHA-256. It rechecks byte count while reading. PDFium's internal document/page structures may still consume memory before the page-count limit can be checked.

Before rendering an OCR page, the parser calculates the target width, conservative expected height, and total pixels with checked bounds. It rejects non-finite, zero, overflowing, or over-limit dimensions before asking PDFium to allocate the rendered image. Defaults permit up to 20,000 pixels per dimension and 40 million pixels per page, subject to all limits.

`--max-duration` starts after argument validation and bounds the complete parser workflow by checking time between stages and pages. The remaining time is also applied to Tesseract processes, capped further by `--ocr-timeout` for each OCR page. PDFium library calls and blocking filesystem operations cannot be interrupted safely; they can exceed the deadline until control returns to a check. Process termination/reaping may also take a short cleanup grace period. If the deadline expires while final renames are completing, an error identifies that outputs may already have been published. This is not a hard real-time limit.

Before processing, the parser resolves the input and output destinations and rejects JSONL or text output that aliases the input PDF, or JSONL and text outputs that alias each other. Relative paths, `.`/`..`, symbolic links, and existing-file identities are checked where the platform exposes them. JSONL and optional TXT are both staged and synchronized before publication. JSONL is renamed first, then TXT; if the second rename fails, JSONL may already be published and the parser reports that partial result. Replacement behavior for existing destinations follows the host platform's `rename` semantics.

## OCR mode details

- **`auto`** checks `layer.trim().len()`, where Rust string length is measured in UTF-8 bytes. A value below 20 selects OCR. This is not a count of Unicode characters and is not an OCR confidence or quality check.
- **`always`** invokes or uses cached OCR for every page.
- **`never`** bypasses Tesseract and uses the extracted text layer, even if it is empty.
- Tesseract language mapping is `ar` → `ara`, `fr` → `fra`, `en` → `eng`, and `auto` → `ara+fra+eng`.
- `auto` always invokes the three-model multilingual selection for OCR pages. It supports mixed Arabic/French/English input but does not identify a single language; the JSONL `language` value remains `auto`.
- Explicit language values are copied to the JSONL `language` field. Latin-script text is not automatically labeled French.

The program checks Tesseract and every required trained-data model on the first page that needs OCR. Preflight (`tesseract --list-langs`) and the Tesseract version query have separate bounded execution. Missing model names are reported together (for example, `Tesseract language model not installed: fra` or `Tesseract language models not installed: ara, fra, eng`); there is no fallback to whichever models happen to be installed. Therefore `--ocr auto` may require Tesseract depending on the input pages, and its three models must all be available in the active tessdata directory. The local bundled assets lack `fra.traineddata`, so `fr` and `auto` cannot use that directory until French data is supplied. See [known limitations](known-limitations.md).

Tesseract OCR requests TSV. Word-level confidence values in the inclusive 0–100 range are averaged arithmetically for the page; negative, non-finite, and out-of-range values are ignored. This is not a calibrated probability. A successful TSV response with no words represents blank/empty recognition (`text: ""`, `ocr_confidence: null`), not a process failure. Missing/malformed TSV headers or rows are processing errors.

All Tesseract invocations use bounded stdout and stderr capture: stdout is limited to 16 MiB and stderr to 1 MiB. Exceeding either limit fails the operation; OCR output is never accepted as complete after truncation. Nonzero-exit diagnostics include at most a 4 KiB stderr excerpt.

## Exit behavior

| Outcome | Exit status |
|---|---:|
| Help requested | `0` |
| Parsing and output complete | `0` |
| Missing argument, invalid option/value, inaccessible input, PDFium/PDF/page error, OCR failure, or output error returned from `main` | `1` |

Errors are reported to standard error by Rust's `Result`-returning `main`. Page progress and the final record count are also written to standard error. JSONL content is written to the selected output path, not standard output.

## Examples

```bash
texoryn input.pdf --out output.jsonl
texoryn input.pdf --lang ar --ocr never --txt-out output.txt
texoryn input.pdf --lang en --ocr always
texoryn input.pdf --lang auto --ocr always
texoryn input.pdf --lang ar --ocr always --ocr-timeout 180
texoryn input.pdf --ocr never --max-input-mb 128 --max-pages 500 --max-duration 600
texoryn input.pdf --lang fr --ocr always --dpi 300 \
  --tessdata /opt/tesseract/tessdata --pdfium-dir /opt/pdfium
```

These are CLI syntax examples, not guarantees that OCR or the supplied runtime assets are available on a given host. The current OCR and platform constraints are listed in [known limitations](known-limitations.md).
