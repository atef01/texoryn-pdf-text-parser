# JSONL output schema

The parser writes one JSON object followed by a newline for each PDF page. There is no document-level record or schema-version field. Records are emitted in page order, and page numbers are 1-based.

## Fields

| Field | JSON type | Meaning |
|---|---|---|
| `source_filename` | string | Basename of the input path when it can be represented as UTF-8. The implementation uses an empty string if the basename is not UTF-8. |
| `source_path` | string | Input path as supplied, using the path's display representation. It is not canonicalized and may be relative. |
| `page` | integer | 1-based page number. |
| `page_count` | integer | Total number of pages in the loaded document; repeated on every record. |
| `language` | string | Requested parser label: `ar`, `fr`, `en`, or `auto`. `auto` denotes multilingual OCR mode and does not claim that a single language was identified. |
| `extractor` | string | `"text_layer"` or `"ocr"`. |
| `ocr` | boolean | `true` exactly when `extractor` is `"ocr"`; otherwise `false`. |
| `ocr_confidence` | number or `null` | For OCR pages with valid recognized-word confidence values, the arithmetic mean of Tesseract TSV word confidences on the 0–100 scale. It is not a calibrated probability. Text-layer pages and blank/no-valid-word OCR pages use `null`. |
| `text` | string | Page text from the text layer or Tesseract. Outer whitespace is trimmed; text-layer CRLF line endings are converted to LF. |
| `text_norm` | string | Normalized text formed by trimming each line, dropping empty lines, and joining remaining lines with one ASCII space. |

`page` and `page_count` are Rust `u32` values serialized as JSON numbers. `ocr_confidence` is `Option<f32>` and remains nullable. TSV structural rows are excluded; malformed/negative/non-finite/out-of-range word confidence values are ignored. If no valid word scores remain, the value is `null`. A successful Tesseract TSV response with no words is treated as an empty/blank OCR result (`text` and `text_norm` empty, confidence `null`), not as an execution failure. Process errors and malformed TSV are invocation failures rather than empty page records.

## Examples

Text-layer page:

```json
{"source_filename":"report.pdf","source_path":"inputs/report.pdf","page":1,"page_count":2,"language":"fr","extractor":"text_layer","ocr":false,"ocr_confidence":null,"text":"Exemple\n de texte","text_norm":"Exemple de texte"}
```

OCR page:

```json
{"source_filename":"scan.pdf","source_path":"inputs/scan.pdf","page":1,"page_count":1,"language":"ar","extractor":"ocr","ocr":true,"ocr_confidence":null,"text":"نص مستخرج","text_norm":"نص مستخرج"}
```

These examples show the serialized field types and relationships. Actual text, language labels, and paths depend on the input and runtime. A non-null OCR confidence is a descriptive average, not a probability that the complete page transcription is correct.

## Normalization and optional plain text

The original `text` retains internal line breaks and spacing after its outer whitespace is trimmed. `text_norm` processes each line independently: it trims the line, removes empty lines, and joins the rest with a single space. It does not perform Unicode normalization, remove punctuation, or standardize internal whitespace within a nonempty line.

When `--txt-out PATH` is supplied, the parser writes one plain-text file with `--- page N ---` separators for pages whose normalized text is nonempty. This is separate from the JSONL contract and is not a document-level JSONL record.

## Consumer considerations

- Expect exactly one record per successfully processed page, but the parser does not write partial output records when processing fails before final serialization.
- Validate record count, page sequence, consistent `page_count`, field types, and the `extractor`/`ocr` relationship in any downstream adapter.
- Do not infer OCR success from `ocr: true` alone; OCR may be blocked by missing runtime support or fail the overall invocation.
- Treat source paths and extracted text as untrusted input. The output is JSON-escaped by `serde_json`, but the parser does not impose application-specific content validation.
