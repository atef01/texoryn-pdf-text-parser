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
| `--lang ar\|fr\|auto` | `auto` | Language hint/selection used by OCR and placed in each record. Only these values are accepted. `auto` uses the parser's character-count heuristic. |
| `--ocr auto\|always\|never` | `auto` | OCR policy. `auto` selects OCR when the trimmed page text layer is fewer than 20 UTF-8 bytes; `always` selects it for every page; `never` always uses the text layer. |
| `--dpi N` | `300` | OCR render resolution. It must parse as an unsigned integer greater than zero. No upper bound is enforced. |
| `--tessdata DIR` | Tesseract's configured/default data location | Optional trained-data directory passed to Tesseract. |
| `--pdfium-dir DIR` | No explicit directory | Directory in which to look for PDFium. If binding there fails, the parser still tries the system PDFium library. |
| `--cache DIR` | `.texoryn-cache` | OCR cache directory, relative to the process working directory unless an absolute path is supplied. |
| `--keep-cache` | Disabled | Preserve this run's matching OCR cache entries after successful completion. |
| `-h`, `--help` | N/A | Print usage and exit with status 0. |

Every option except `--keep-cache` and help requires a following value. Unknown options, missing values, invalid language or OCR policy, invalid DPI, and a missing/non-file PDF produce an error.

## OCR mode details

- **`auto`** checks `layer.trim().len()`, where Rust string length is measured in UTF-8 bytes. A value below 20 selects OCR. This is not a count of Unicode characters and is not an OCR confidence or quality check.
- **`always`** invokes or uses cached OCR for every page.
- **`never`** bypasses Tesseract and uses the extracted text layer, even if it is empty.
- `--lang auto` counts characters in the Arabic block and ASCII/Latin-1 ranges. It selects `ar` when Arabic count is greater than the Latin count and greater than three; otherwise it selects `fr` when Latin count is greater than three; otherwise it remains `auto`.
- Tesseract language mapping is `ar` → `ara`, `fr` → `fra`, and unresolved `auto` → `ara+fra`.

The program checks Tesseract and required trained data on the first page that needs OCR. Therefore `--ocr auto` may require Tesseract depending on the input pages. Current local assets lack `fra.traineddata`, so French OCR and unresolved `auto` OCR are blocked unless suitable data is supplied separately. See [known limitations](known-limitations.md).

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
texoryn input.pdf --lang fr --ocr always --dpi 300 \
  --tessdata /opt/tesseract/tessdata --pdfium-dir /opt/pdfium
```

These are CLI syntax examples, not guarantees that OCR or the supplied runtime assets are available on a given host. The current OCR and platform constraints are listed in [known limitations](known-limitations.md).
