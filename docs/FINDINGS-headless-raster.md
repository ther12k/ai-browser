# FINDINGS: headless raster capture (headless PNG sequence)

Known limits of the deterministic CPU capture path,
recorded honestly instead of papered over:

- **One pinned typeface**: DejaVu Sans only. `font-family`
  is a recognized no-op; no italic/mono/emoji faces.
  Glyphs are lighter than FreeType stem-darkened output.
- **No complex shaping**: no RTL/Indic shaping, no
  ligatures; fontdue rasterizes per-glyph. Parley/
  rustybuzz evaluation is deferred past this PR.
- **Faux-bold**: bold is the same glyph drawn twice with
  a 1px offset, not a real bold face.
- **Text metrics are estimates in layout** (0.55em
  advance, greedy wrap in the taffy measure function);
  paint wraps with real fontdue metrics. Line counts can
  differ by one from a real browser on borderline widths.
  Wrapped text now reserves multi-line height (taffy
  measure), so painted text no longer overlaps siblings.
- **No UA stylesheet**: heading sizes/margins come only
  from author CSS; paint defaults cover heading bold,
  link color/underline, and control appearance. An
  unstyled `<h1>` paints at 16px bold. This is the main
  visible delta vs example.com in a real browser.
- **Canvas background propagation** covers html/body
  backgrounds only (depth-limited), not positioned
  ancestors.
- **Chromium oracle is non-blocking** and was skipped
  locally (no chromium binary on the VM); golden gates
  are the blocking signal. Promote the oracle only after
  it proves stable in CI.
- **Occlusion**: display-list paint order covers occluded
  text with later ops; there is no per-pixel occlusion
  proof. The semantic snapshot's visibility classifier
  remains the authority for what the agent may read.
- **line-height px** values are stored as a ratio against
  the 16px default font size (approximation).
