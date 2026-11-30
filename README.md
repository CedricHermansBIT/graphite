# Graphite

<p align="center">
  <img src="assets/graphite-icon.png" width="128" alt="Graphite graph icon">
</p>

Graphite is a fast desktop viewer for large assembly graphs. It is designed around memory-mapped parsing, compact graph structures, asynchronous layout and level-of-detail rendering so navigation remains practical as assemblies grow.

![Graphite desktop showing the example assembly graph](assets/screenshot.png)

Graphite uses its Graphite-specific multilevel Rust implementation as the default initial-layout backend for connected, non-circular components. The bundled Bandage/OGDF FMMM implementation remains available as a reference backend for validation and benchmarking. Circular components are arranged as rings and components are packed with spacing so they do not overlap.

For settled large graphs, panning reuses cached segment bounds and edge geometry. A fitted overview draws representative dots for subpixel groups while retaining long segments and selected nodes; zooming in returns to the individual graph elements. At distant zoom levels, subpixel edges can be skipped without scanning them individually.

## Highlights

- Memory-mapped, byte-level GFA parsing that does not copy embedded sequences until needed.
- Scalable Rust multilevel layout with Barnes-Hut repulsion, plus a Bandage/OGDF reference backend for comparison.
- Asynchronous refinement, pan, zoom, rubber-band selection, and direct contig dragging.
- Circular, linear, and branched component classification.
- Filters for segment name, length, depth/coverage, topology, and minimum/maximum segments per component.
- Component sorting by length, segment count, coverage, or read count, with ascending/descending order and a top-N limit.
- A component browser with topology, segment count, total length, mean coverage, and read count. Click a row to select and focus that component.
- A minimap for navigation in large assemblies.
- Depth/coverage and read-count support from common GFA tags (Flye `dp:i`, hifiasm `rd:i`, SPAdes `KC:i`) and from SPAdes/MEGAHIT/Velvet `_cov_` segment names.
- Graph colour modes for coverage, length, read count, or a uniform colour.
- Graphite, Midnight, Light, and Paper interface themes under **Settings → Theme**.
- Selectable GFA path and haplotype-walk overlays, plus internal-position containment visualization.
- SVG and PNG figure export using the selected UI theme and active GFA overlays.
- Plain or gzip-compressed GFA loading with cancellation, stage progress, and visible parser diagnostics.
- Saved sessions with verified source identity, remembered appearance, recent files, and drag-and-drop opening.
- Undo/redo for manual movement, plus background exports with configurable size and viewport cropping.

Try the synthetic [`examples/example.gfa`](examples/example.gfa), or choose **File → Open example graph…** to save and open a copy.

## GFA support

Graphite currently targets GFA1. Header version tags are parsed and genuine GFA2 input is rejected explicitly rather than being misinterpreted as GFA1.

| Record | Support |
| --- | --- |
| `H` header | Parsed, including `VN` version detection and generic optional tags |
| `S` segment | Parsed and visualized; `LN`, `DP`, `RD`, `KC`, `FC` and `RC` are interpreted directly. Depth comes from `DP`, else `RD`, else `KC`/length, else `FC`/length, else a `_cov_<depth>` name such as `NODE_1_length_205_cov_4.5` |
| `L` link | Parsed and visualized; overlap CIGAR and optional tags are preserved |
| `J` jump (GFA1.2) | Parsed and visualized as a dashed graph connection; distance and `SC:i:1` are preserved |
| `P` path | Parsed into oriented path steps, including comma/link and semicolon/jump transitions |
| `W` walk (GFA1.1) | Parsed with sample, haplotype, sequence coordinates and oriented steps |
| `C` containment | Parsed and preserved, including position, orientation, CIGAR and tags |

Optional fields are stored in a generic zero-copy tag table, so standard or producer-specific tags can be retained even when Graphite does not assign them dedicated UI behavior.

`P` paths and `W` walks can be selected from the GFA overlays panel, drawn as oriented overlays on the current graph, focused in the viewport, or converted directly into a segment selection. `C` containments can be shown as dotted connectors attached at their recorded internal container position. Active overlays are preserved in interactive SVG/PNG figure exports. Containments are deliberately not converted to ordinary endpoint links because their attachment position may lie inside the container segment.

GFA2 `S/E/F/G/O/U` records are not implemented yet.

## Requirements

- Python 3.11 or newer for development, compatibility, and packaging scripts.
- Rust 1.95 or newer (required by egui/eframe). Update with `rustup update stable`.
- The default Rust-only build does **not** require the Bandage submodule or a C++ compiler.
- The optional Bandage/OGDF reference backend requires the `Bandage` submodule and a C++14 compiler.

On Debian/Ubuntu, install the native windowing libraries before building:

```bash
sudo apt install libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev libxkbcommon-dev
```

## Build and run

```bash
cargo build --release
./target/release/graphite path/to/assembly.gfa
```

The file argument is optional: without it, use **File → Open GFA…**.

The file argument and drag-and-drop also accept `.gfa.gz` and `.graphite.json`
sessions. Run `graphite --version` to include the version in a bug report.

The release workflow prepares archives for Linux x86-64, Windows x86-64, and
macOS Apple Silicon, with checksums, licenses, a sample graph, and a matching
source archive. Download them from [Releases](https://github.com/CedricHermansBIT/graphite/releases)
when available; these are portable executables, not installers. Windows and macOS
packages are currently unsigned. Builds and tests for each platform run in CI;
the release draft should be reviewed and the GUI tried on each target before publication.

The Rust backend is the default and is the only backend in a normal build.

To include the Bandage/OGDF reference backend for validation or benchmarking, initialize the submodule and enable the `ogdf` feature:

```bash
git submodule update --init Bandage
cargo build --release --features ogdf
```

The resulting binary supports both selectors:

```bash
./target/release/graphite --layout-backend rust path/to/assembly.gfa
./target/release/graphite --layout-backend bandage path/to/assembly.gfa
```

Requesting `--layout-backend bandage` from a Rust-only build prints an error explaining that Graphite must be rebuilt with `--features ogdf`.

### Experimental GPU layout

On the `experiment/gpu-layout` branch, build with `--features gpu` and select
`--layout-backend gpu` to run Barnes–Hut repulsion on a compute device. The
backend uses `wgpu` through Vulkan, Metal, or Direct3D 12. The optional `cuda`
feature tries CUDA first, then `wgpu`. A working compute device and driver are
required. The UI renderer is independent of layout compute; GPU layout uses
eframe's OpenGL renderer.

```bash
cargo build --release --features gpu
./target/release/graphite --layout-backend gpu path/to/assembly.gfa
```

For NVIDIA CUDA devices, build with `--features cuda` instead. CUDA kernels are
compiled at startup with NVRTC. The NVRTC toolkit must be compatible with the
installed driver; if the system default is newer, put a compatible toolkit's
library directory first in `LD_LIBRARY_PATH`. Graphite logs the CUDA error and
tries the portable GPU backend when CUDA initialization fails.

This is a correctness prototype. Tree construction, attraction, and integration
still run on the CPU; each repulsion pass uploads the tree and positions, then
reads forces back. Performance depends on the dataset and device. Software
Vulkan adapters are rejected unless `GRAPHITE_ALLOW_SOFTWARE_GPU=1` is set for
testing.

For SSH/X11 forwarding, `--remote-ui` reduces continuous layout snapshot and repaint traffic:

```bash
./target/release/graphite --remote-ui --layout-backend rust path/to/assembly.gfa
```

To create the default Rust-only Windows release executable from Linux/WSL:

```bash
cargo xwin build --release --target x86_64-pc-windows-msvc
./target/x86_64-pc-windows-msvc/release/graphite.exe path/to/assembly.gfa
```

The optional OGDF-enabled Windows build uses:

```bash
cargo xwin build --release --features ogdf --target x86_64-pc-windows-msvc
```

For the OGDF-enabled target, `build.rs` supplies an `llvm-lib` compatibility wrapper for `cargo-xwin`, so a separately installed `llvm-lib` is not required.

The standalone source release already includes the pinned Bandage submodule
and vendored Rust dependencies, so it can build the optional backend offline.

## Benchmarking

The benchmark framework is part of the main repository under `benchmarks/`. It supports synthetic dataset generation, Graphite/Bandage/BandageNG command configuration, publication-mode serial runs, exploratory parallel runs, JSONL/CSV output, summary statistics, and SVG scaling plots.

Generate the default synthetic datasets:

```bash
python3 benchmarks/generate_synthetic.py
```

This creates the original topology-scaling suite plus dedicated 10k-segment cases for optional tags, `J` jumps, `P` paths, `W` walks, `C` containments and a mixed GFA1.2 case.

Run a serial publication benchmark:

```bash
python3 benchmarks/run_benchmarks.py benchmarks/config.local.json --mode publication
```

For development, individual tools and datasets can be selected, for example:

```bash
python3 benchmarks/run_benchmarks.py benchmarks/config.local.json \
  --mode exploratory --jobs 4 \
  --tool graphite-rust \
  --output benchmarks/results-rust
```

See `benchmarks/README.md` for the complete benchmark workflow.

For parser/layout regression testing against public third-party GFA files, Graphite also includes a compatibility corpus manifest and fetch/run harness under `tests/compatibility/`:

```bash
python3 tests/compatibility/run_compatibility.py all --tier smoke
python3 tests/compatibility/run_compatibility.py all --tier standard
```

The corpus includes commit-pinned Bandage/vg fixtures and real assembler-produced graphs from SPAdes, Flye, MEGAHIT and myloasm, with optional HPRC chr22 and current-hifiasm cases. Downloaded datasets and local SHA-256 lock/results files are gitignored. See `tests/compatibility/README.md`.


## Navigation and selection

| Action | Input |
| --- | --- |
| Pan | Middle-mouse drag, or `P` then left drag |
| Zoom | Scroll wheel (forward zooms in) or touchpad pinch; **Settings → Invert scroll zoom** reverses the wheel |
| Select a segment | `S` then left click |
| Add to selection | `Shift` or `Ctrl`/`Cmd` + click or drag |
| Rubber-band select | `S` then left drag |
| Move a segment | `G` then drag it |
| Fit the graph | `F` |
| Switch modes | `P` pan, `S` select, `G` move |
| Hide/show both side panels | `H` or **View → Hide side panels** |
| Focus a component | Click its row in the Components browser |
| Focus a path/walk | Select it in **GFA overlays**, then click **Focus** |
| Select path/walk segments | Select it in **GFA overlays**, then click **Select segments** |
| Navigate the overview | Click or drag in the minimap |
| Copy selected sequence(s) | `Ctrl+C` or **Copy sequence** |
| Undo movement | `Ctrl+Z` / `Cmd+Z` or **Edit → Undo movement** |
| Redo movement | `Ctrl+Shift+Z` / `Cmd+Shift+Z` or **Edit → Redo movement** |

`Ctrl+C` leaves ordinary text copying alone while a text field is focused. For one selected segment it copies a single FASTA record; for multiple selected segments it copies one FASTA record per segment. Segments without embedded sequence are skipped. When a `.noseq.gfa` file is loaded, sequence copy and FASTA export controls are disabled and explain why.

Mode/fit and undo shortcuts also leave text editing alone. Movement history is
limited to 20 actions and 64 MiB, and resets when a graph or filter is loaded.

## Loading, diagnostics, and sessions

Loading runs in the background and reports parsing, statistics, filtering, and
layout stages. **Cancel loading** restores the previous graph; an unsuccessful
load also keeps it available. Rust parsing, decompression, and initial layout
cooperate with cancellation. A currently executing native OGDF call cannot be
interrupted and finishes in the background after cancellation.

Empty sequence fields used by some myloasm exports are treated as missing
sequences with a warning. Malformed supported records and unresolved references appear in a diagnostics
window with line numbers. Duplicate segment names are rejected because their
references are ambiguous. **Settings → Reject graphs with parser warnings**
enables strict loading; leave it off to inspect partially valid graphs. Diagnostic
storage is bounded to 1,000 entries plus a suppression message. Producer-specific
unsupported record types are ignored. GFA2 remains unsupported.

Gzip is detected from its contents and decompressed to a temporary file, which
is then memory-mapped. It requires temporary disk space for the decompressed
input and currently permits at most 64 GiB of decompressed data.

**File → Save session…** records layout coordinates, filters, selection, overlays,
appearance and viewport. **File → Open session…** restores them without rerunning
the layout solver. Sessions reference the original GFA; they do not embed its
sequences. Keep that file at its recorded path. A SHA-256 check rejects changed
source contents; incompatible geometry or session versions are also rejected.
Sessions are limited to 512 MiB. Closing the window remembers appearance and
recent file paths separately; it does not automatically save a graph session.

## Filters, display, and components

The left sidebar is a stack of collapsible blocks (their open state is remembered):

- **Appearance** controls colours, labels, edge opacity and scale, and shows the colour legend. Depth and read-count colours use a log scale; **Fit scale to visible data** maps the 2nd–98th percentile of the visible segments onto the colour ramp so a few outliers do not flatten it, and the legend prints the range actually used. If the visible graph has no values for the chosen colour mode (for example depth in a graph without depth tags), segments are drawn in a uniform colour and the panel says so; the choice is kept for other graphs.
- **Filters → Segments** filters names, length and depth/coverage range. Every optional limit is a checkbox plus a value. Length fields accept units (`1500`, `1.5k`, `2 Mbp`, `3G`) and drag in proportional steps.
- **Filters → Components** filters topology (**circular**, **linear**, or **branched**) and component size.
- **Filters → Top N components** ranks components and can keep only the first N; this rebuilds the graph.
- **GFA overlays** and **Assembly** statistics follow.

The right sidebar contains the Components browser and selected-segment details. Click a column heading to sort the table instantly (this does not change the graph); type `#12` or `12` to find the component ranked 12, or `circular`/`linear`/`branched`. Selecting a component row selects every segment in it and centers the canvas on that component. Press `H` to hide both sidebars for a full-width canvas.

With no graph loaded, the canvas offers **Open GFA…**, **Open example graph** and (on desktop) recent files. Graph and session files can also be dropped onto the window.

## Export

The top-level **Export** menu provides all output formats in one place:

- **Figure as SVG…** creates a scalable vector graph figure.
- **Figure as PNG…** creates a raster graph figure.
- **Selected segments as FASTA…** exports every selected segment with embedded sequence.
- **Graph statistics as CSV…** exports selected segments, or the full current graph when nothing is selected.

SVG and PNG exports use the active graph colours, UI theme background and active GFA overlays, making them suitable starting points for publication figures.

Set dimensions in the Export menu (2400 × 1600 by default), and choose whether
to export the whole filtered graph or the current viewport. Both figure formats
include labels when enabled for views with at most 2,000 segments, segment
direction indicators, and the selected segment thickness. They render the graph,
not the interface controls or selection highlight. The viewport crop preserves
aspect ratio, adding background margins if the chosen dimensions differ.

Exports run in the background from a stable snapshot and replace the destination
only after writing succeeds. The loaded source file cannot be used as an output.
Figure sizes are limited to 64–16,384 pixels per side and 64 million pixels total.
An export already in progress must finish before the application closes.

## Development and release

See [CONTRIBUTING.md](CONTRIBUTING.md) for checks and [CHANGELOG.md](CHANGELOG.md)
for changes. CI covers formatting, Clippy, tests, builds, the minimum Rust version,
the optional OGDF backend, and a small public compatibility corpus.

`python3 benchmarks/benchmark_packing.py` compares the production skyline packer
against its exhaustive reference and verifies identical placements. This measures
the packing search only, not total graph-loading performance.

`python3 scripts/package_release.py --binary target/release/graphite` prepares a
local binary archive. `python3 scripts/package_release.py --source` packages the
matching sources with vendored dependencies for `cargo build --release --locked
--offline`. The tag workflow creates a draft release with all platform archives
and the source bundle; it does not publish the draft automatically.

Graphite is licensed under [GPLv3](LICENSE). This permits reuse and commercial
distribution under its terms, including source-sharing requirements; it is not a
noncommercial license. See [THIRD_PARTY.md](THIRD_PARTY.md) for bundled code and
dependency notices.

## Project structure

```text
src/
  main.rs       application entry point and command-line argument
  app.rs        application state, interaction, panels, minimap
  gfa.rs        memory-mapped GFA parser and metadata extraction
  graph.rs      filtered graph and component summaries
  layout.rs     layout representation, backend dispatch and background refinement
  rust_layout.rs Rust multilevel/Barnes-Hut initial layout backend
  render.rs     canvas rendering, colours, hit testing
  filter.rs     filtering and sorting parameters
  selection.rs  selection and rubber-band logic
  export.rs     FASTA, CSV, SVG, and PNG export
  ui.rs         filter, display, component, stats, and selection UI
  tasks.rs      cancellable background graph preparation
  session.rs    versioned sessions and preference data
  history.rs    bounded movement undo/redo
native/
  bandage_layout.cpp  bridge to bundled Bandage OGDF layout code
Bandage/
  optional submodule: Bandage and OGDF source used only with --features ogdf
benchmarks/
  benchmark runner, synthetic datasets, summaries and plotting utilities
assets/
  graphite-icon.png  application and README icon
  graphite-icon.ico  multi-resolution Windows icon
```

## Browser build (experimental)

Graphite includes a browser viewer sharing the GFA parser, view graph, renderer, Rust
layout, native control panels, themes, minimap, and exporters. It opens
local `.gfa`, `.gfa1`, and `.gz` files. It supports filtering, coloring, paths and walks,
component browsing, statistics, selection, Pan/Select/Move modes, undo/redo, and SVG,
PNG, FASTA, CSV, and session downloads. When opening a session, choose its source GFA
file next so Graphite can verify its hash. Files stay in the browser; the browser build
keeps input bytes in WebAssembly memory. Native Graphite continues to memory-map plain
GFA files and decompressed gzip temporary files.

The browser build uses `wasm-bindgen-rayon` Web Workers for Rayon operations. The
web toolchain is pinned to `nightly-2026-09-20`; install it with `rust-src` and the
`wasm32-unknown-unknown` target, plus `wasm-bindgen-cli 0.2.128`. Then run:

```sh
./scripts/build-web.sh
python3 scripts/serve-web.py
```

If `wasm-opt` from [binaryen](https://github.com/WebAssembly/binaryen) is on `PATH`, the build
script also runs `wasm-opt -O3` with the threads and bulk-memory features (about 17% smaller);
otherwise it prints a notice and skips that step. The page shows a loading indicator with download
progress while the WebAssembly module downloads and compiles.

Open <http://localhost:8080>. The server sends `Cross-Origin-Opener-Policy: same-origin`
and `Cross-Origin-Embedder-Policy: require-corp`; production hosting needs those same
headers because the worker pool uses shared WebAssembly memory. The build script uses
nightly Cargo with `-Z build-std=std,panic_abort`, and `.cargo/config.toml` enables
WebAssembly atomics, bulk memory, and imported shared memory. Parsing, statistics,
view construction, and the initial layout run on the Rayon worker pool so graph
loading does not block the browser UI.
The browser refuses GFA inputs above 256 MiB, gzip streams that expand beyond
256 MiB, graphs above 500,000 segments or 1,000,000 connections, paths/walks above
2,000,000 total steps, layouts above 3,000,000 physics points, sessions above 128 MiB,
and PNG exports above 16 million pixels. The desktop app remains preferable for very
large GFA files.

### Open a hosted GFA through a link

Another tool or website can link directly to Graphite Web with a `gfa` query
parameter. Graphite downloads that GFA (or gzip-compressed GFA), loads it, computes
the layout, and displays it automatically. For example:

```text
https://cedrichermansbit.github.io/graphite/?gfa=https%3A%2F%2Fexample.org%2Fassembly.gfa
```

Build the link with URL encoding so the dataset URL can contain its own query
parameters:

```js
const viewer = new URL('https://cedrichermansbit.github.io/graphite/');
viewer.searchParams.set('gfa', datasetUrl);
window.open(viewer.href, '_blank', 'noopener');
```

The dataset must be reachable through HTTP or HTTPS. Files on another origin must
be served with CORS permission for the viewer (for example,
`Access-Control-Allow-Origin: *` for public datasets). Requests omit cookies and
HTTP authentication credentials; a direct signed download URL can be used when
needed. Relative dataset URLs resolve against the viewer's URL. A local filesystem
path cannot be opened through a link; local files use the file picker.

The same browser graph and memory limits apply to linked files. Downloads stop at
256 MiB even when the server omits or misreports `Content-Length`, and time out
after two minutes. Download, parsing, and layout errors are displayed in Graphite.
The file is downloaded directly from its host to the browser.

For private analysis results, the submitting platform should check the user's
authorization and generate a temporary signed URL granting download access to
that one GFA. Its authenticated API can use POST to create the link; Graphite
downloads the file with GET. The platform must also permit CORS requests from
the Graphite viewer origin. Graphite itself does not need an upload server.

The file URL can also be passed in the fragment (`#gfa=...`), which is recommended
for signed URLs because fragments are not sent to the viewer's hosting server:

```js
const viewer = new URL('https://cedrichermansbit.github.io/graphite/');
viewer.hash = new URLSearchParams({ gfa: signedDownloadUrl }).toString();
window.open(viewer.href, '_blank', 'noopener');
```

Supply `gfa` once, in either the query or the fragment.

### GitHub Pages

`.github/workflows/pages.yml` builds the `main` branch and deploys `web/` to
GitHub Pages. The expected project URL is
<https://cedrichermansbit.github.io/graphite/>.

Enable Pages once in **Settings → Pages → Build and deployment → Source → GitHub
Actions**. After that, pushes to `main` deploy automatically.

GitHub Pages does not expose custom per-response COOP/COEP headers. Graphite therefore
ships a small same-origin service worker that injects the headers before the threaded
WebAssembly app starts. The first visit reloads once; after that
`crossOriginIsolated` is available and the Rayon worker pool can start. The local
development server still sends the headers directly and does not need the reload.
