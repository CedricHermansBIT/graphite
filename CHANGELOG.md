# Changelog

## Unreleased

- Parallel, single-pass GFA parsing (3–9× faster; HPRC chr22 4.7 s → 0.6 s) with
  identical results, and coverage from `KC`/`FC` tags and SPAdes/MEGAHIT-style
  `_cov_` segment names after `DP` and `RD`.
- Parallel Rust layout solver: attraction, tree build, coarsening and prolongation
  no longer run serially; ~30% faster at 48 threads with bitwise-identical output.
- Shared layout topology and compact indices: a 1M-segment graph uses ~0.9 GB
  instead of ~2.4 GB in the desktop app.
- Filter changes reuse existing component geometry (1M segments: 10.7 s → 1.6 s),
  keep the previous graph visible while rebuilding, and preserve selection,
  overlays and zoom.
- Canvas: spatial index and batched meshes (1M-segment detail frames ~10 ms →
  ~1 ms), anti-aliased segments with clear strand arrows, zoom-scaled links,
  non-overlapping labels with halos, viridis depth and amber length colormaps,
  neutral colour for missing values, on-canvas legend, hover details, cached
  minimap that no longer hides the graph, and cached path/walk overlays.
- Figure exports gain the colour legend, decluttered labels and anti-aliasing.
- Interface: legend shows the effective range; percentile-based colour scaling;
  Shift/Ctrl/Cmd add to selections; `#N` component search; wheel-forward zooms in
  (with an invert option); collapsible panels and `H` to hide side panels;
  checkbox-based optional filters and unit-aware length entry; sortable component
  table; cached selection summaries; higher-contrast hint text; new empty, error
  and loading screens; web drag-and-drop and `wasm-opt` builds.
- Moving segments in very large components updates at most the nearest ~16k
  layout points and their links. The minimap refresh waits until release, and
  movement history records only the points that moved.
- Long drags preserve segment lengths and put any excess stretch into links.
- Multi-million-segment assemblies build component summaries in one pass,
  index the desktop canvas off the UI thread, and draw fewer overlapping
  segments and links in dense views. The Rust solver uses fewer final
  refinement passes on its largest components.
- The Rust layout solver reuses component groups from the assembly view.
  The canvas limits mesh uploads and clips off-screen link geometry during zoom.
- The Rust solver preprocesses very large components into a compact spring
  graph and reconstructs strand-oriented segments after the solve.
- The Move tool grabs on press, follows even small pointer movements, and
  keeps the displayed placement on release. It picks within 6 px of a
  segment, shows grab cursors, and pans when the press starts on empty canvas.
- Smoother panning and zooming in dense views of large graphs: finer overview
  representatives up to 4× fit zoom, and hidden dots and tiny overlapping links
  are skipped early (HPRC chr22 dense area at 2× fit: 129 ms → 6 ms per
  frame; 15–34 ms from 4.5× fit inwards, previously 30–57 ms).

## 0.1.0 — unreleased

- Rust multilevel layout, GFA1.0–1.2 records and optional Bandage/OGDF backend.
- Faster shape-aware packing with equivalent placement order and tie-breaking.
- Cancellable loading, visible parser diagnostics, strict parsing option and gzip input.
- Saved graph sessions, recent files, remembered appearance, drag-and-drop opening,
  and bounded undo/redo for movement.
- Background, atomic SVG/PNG/FASTA/CSV exports, configurable figure size and viewport
  cropping; PNG labels and consistent segment thickness/direction indicators.
- Corrected N50/L50 for odd totals, quoted CSV fields, deterministic FASTA order,
  and keyboard shortcuts that respect text editing.
- Cached colour ranges and debounced filtering to reduce repeated UI work.
- Build/test workflows, release packaging, GPLv3 license and third-party notices.
