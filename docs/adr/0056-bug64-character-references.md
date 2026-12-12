# ADR-0056: Decode character references in text and attributes (issue #64)

- Status: Accepted (implementation complete, 2026-12-12)
- Date: 2026-12-12
- Deciders: Rizky, Muse (Dot static audit of main `46af1c7`)
- Related: issue #64

## Context

Text nodes, `<title>`, and attribute values kept the raw
source spelling, so `Tea &amp; Coffee` displayed literally.

## Decision

- `decode_character_references` handles common named
  references (small built-in table, not the full WHATWG
  list), decimal `&#169;`, and hex `&#x201C;` references.
  Unknown/malformed references and bare `&` stay literal.
- Applied to normal text, `<title>`, and attribute values.
  Raw `<script>` / `<style>` bodies are never decoded.

## Tests

- Tier 1 `character_references_decode_in_text_and_attributes_not_raw_text`
  (named, decimal, hex, quoted attribute, raw-text guard;
  fails pre-fix). Workspace 192 → 193 tests, 0 warnings.
