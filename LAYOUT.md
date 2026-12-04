# Layout and interaction

## Rust initial layout backend

Graphite uses a Graphite-specific Rust implementation as its default initial-layout backend. The native Bandage/OGDF FMMM bridge is an optional Cargo feature used as a reference backend for validation, benchmarking and reproducibility.

Both backends receive the same reduced Graphite representation. For graphs above 100,000 active physics points, each contig is represented by its two endpoints and full visual length; intermediate render points are interpolated after layout. Circular components and isolated contigs bypass the general solver.

The Rust backend now follows the important multilevel and force-scheduling ideas used by Bandage's bundled OGDF FMMM implementation, while replacing OGDF's New Multipole Method with a Rust Barnes-Hut implementation:

- loop-free simple-graph preprocessing with parallel-edge length averaging;
- deterministic solar-system coarsening with low-mass sun selection;
- path-aware coarse edge lengths that include distances from fine nodes to their dedicated suns;
- hierarchy mass used only for multilevel selection, not as force charge or inertia;
- topology-aware coarse-to-fine placement using dedicated-sun distances and inter-solar lambda constraints with a 5% deterministic waggle;
- exact repulsion for levels below 175 nodes and Barnes-Hut repulsion above that threshold;
- unit-charge repulsive forces and Bandage/OGDF's `fmNew` attractive force shape;
- coarse-heavy iteration scheduling, including at least 100 iterations for levels with 500 nodes or fewer;
- force scaling based on current drawing size and oscillation damping;
- Bandage-style postprocessing with rescaling and low-repulsion/high-spring fine tuning;
- Bandage's simple split/merge untangling pass;
- Rayon-parallel attraction (per-node gather over a cached adjacency), Barnes-Hut tree
  construction, Morton-ordered repulsion, edge simplification, component splitting,
  coarsening and prolongation, plus independent connected-component solves. Every
  parallel reduction uses a fixed order, so layouts are bitwise identical at any
  thread count;
- Graphite's existing component packing after the solver completes.

This is a clean Graphite-specific implementation of the algorithmic ideas, not a source translation of OGDF's FMMM/NMM code.

For headless comparison:

```bash
./target/release/graphite --benchmark --layout-backend bandage graph.gfa
./target/release/graphite --benchmark --layout-backend rust graph.gfa
```

The same selector works in the GUI:

```bash
./target/release/graphite --layout-backend bandage graph.gfa
./target/release/graphite --layout-backend rust graph.gfa
```

The benchmark JSON includes `layout_backend`.

Initial layout uses the actual OGDF FMMM implementation bundled in `Bandage/ogdf`.
The native wrapper follows `Bandage/program/graphlayoutworker.cpp` with Graphite-specific speed settings: normally 12 fixed iterations and 8 fine-tuning iterations, reduced to 3 and 1 respectively when the native layout receives more than 50,000 nodes; multipole precision is 2 and component rotation uses 50 steps. A fixed random seed makes repeated loads reproducible.
Contigs are represented by chains of points connected at their strand-correct
endpoints, as in `Bandage/graph/debruijnnode.cpp` and `debruijnedge.cpp`.
For graphs above 100,000 active physics points, FMMM receives the two contig
endpoints and the full contig length; intermediate render points are interpolated
afterward. This preserves the Bandage topology while keeping very large layouts
practical.

For components with at least four million segments, the Rust solver uses a
single center particle for short segments (up to four layout-point spacings)
and keeps endpoint particles for longer segments. A spring attached to a center
includes the distance from that center to the segment end. After solving,
Graphite orients short segments using their GFA links and restores their lengths
and full interaction geometry. This reduces the size of the force solve and
changes the initial placement of these very large components.

Isolated contigs and unambiguous circular components bypass the native solver.
This avoids running FMMM on hundreds of thousands of already-settled components.
Their solved geometry is packed with the remaining components using a fast
shape-aware skyline packer. Graphite reduces each component to coarse per-column
bottom/top profiles and places those profiles directly against a skyline, avoiding
iterative per-cell collision searches. Linear and branched components derive their
profiles from the actual PBD topology, including GFA links. Circular assemblies
use an analytical filled-ellipse profile, so ring interiors remain protected while
unrelated components can occupy the otherwise wasted corners of the circle's
bounding square. Packing targets a modest landscape aspect ratio before the view
is fitted to the window.
The finished FMMM placement stays settled until the user drags something.
Parsing and initialization run in a background loading thread.

Components with exactly one unique external link at each segment endpoint are
laid out as circles. This includes single-contig self-loops, two-contig rings,
reverse-oriented segments, and reciprocal duplicate links. Ambiguous and
branching cyclic components are handled by FMMM rather than forced into one ring.

In Grab (`G`) mode, Graphite uses a separate Position-Based Dynamics
interaction layer rather than rerunning FMMM/Rust layout forces. The same PBD
solver handles linear, branched, circular and isolated components. Distance
constraints pull linked segments along, and Long Range Attachment limits from
shortest rest-length paths help the motion propagate. For large components the
grab admits whole segments into a region of at most 16,384 movable points.
A final pass restores the original lengths within each segment, so any remaining
stretch is visible in the links. Skip-one constraints resist bending within
segments, leaving GFA junctions as flexible hinges. Unambiguous circular
components additionally use weak area preservation so a ring can deform without
immediately collapsing flat. Releasing the pointer preserves the manual PBD
placement instead of waking the force-directed layout again.

Interactive repulsion remains part of ordinary Rust-side layout relaxation, but
it is not used while a component is being manipulated. Automatic packing stops
after manual placement, so manually placed components may overlap. Overview
rendering culls offscreen edges, merges indistinguishable dots, and draws visible
contigs as single polylines.

## Packing performance and cancellation

The skyline search minimizes the required vertical placement, with the original
leftmost tie-break. For a fixed shape, minimizing `(resulting height, y, x)` is
equivalent to minimizing `(y, x)`. Graphite therefore avoids rescanning the top
profile for every candidate, stops a candidate scan once it cannot beat the best
height, and stops the search when it finds a zero-height placement. Components
remain in display order, and tests compare every placement with the exhaustive
reference and check that occupied envelopes do not overlap.

Run `python3 benchmarks/benchmark_packing.py` for the isolated packing comparison
at 1,000, 10,000 and 50,000 synthetic profiles. The benchmark checks exact placement
equality and reports median timings; these are not whole-application speedups.

Rust initialization and packing check a shared cancellation flag. The optional
native backend checks before and after the OGDF call, which itself is blocking.
Saved sessions rebuild interaction constraints directly from validated positions,
skipping the initial solver and packing. Restored and manually positioned layouts
stay settled until the next drag.

## Remote UI mode

For X11 forwarding over SSH, use `--remote-ui` to reduce continuous layout traffic without slowing the layout solver itself:

```bash
ssh -YC server
./target/release/graphite --remote-ui --layout-backend rust graph.gfa
```

Normal mode publishes layout snapshots and requests animation repaints about every 16 ms. Remote UI mode changes both cadences to 100 ms (about 10 Hz). Pointer, keyboard and other egui input events can still trigger immediate frames, so the throttle mainly affects continuous background layout animation and the large position-buffer copies associated with it. Once the graph is settled the UI remains event-driven in either mode.

## Building

The default build is Rust-only:

```bash
cargo build --release
```

It does not access the `Bandage` submodule and does not require a C++ compiler.

The Bandage/OGDF reference backend is opt-in:

```bash
git submodule update --init Bandage
cargo build --release --features ogdf
```

Only when the `ogdf` feature is enabled does `build.rs` compile the Bandage
OGDF source into a static library. Qt is not needed:
`native/qt_geometry` supplies only the point and segment-intersection operations
used by Bandage's split untangler. The submodule source and its license notices
remain intact; see `Bandage/ogdf/LICENSE.txt` and the Bandage source headers.

The default Linux-to-Windows build is likewise Rust-only:

```bash
cargo xwin build --release --target x86_64-pc-windows-msvc
```

To include OGDF, add `--features ogdf`. For that target, the build script wraps
Rust's bundled `lld-link` in LLVM librarian mode. A separately installed
`llvm-lib` executable is not required.

## Checks

Run regression tests with `cargo test`. For a real-file benchmark:

```bash
GFA_BENCH_PATH=/path/to/assembly.gfa cargo test benchmark_gfa -- --ignored --nocapture
```

`GFA_BENCH_STEPS` changes the number of Rust relaxation steps (default 20, use 0
to inspect the initial FMMM result). `GFA_BENCH_OUTPUT=/tmp/layout.json` optionally
writes geometry. `GFA_PROFILE=1` prints per-stage iteration timings.
Input GFA files are read-only.

## Component filters

Component filters are evaluated after name, length, and depth predicates, so
their size and topology describe the graph that will actually be displayed.
The topology selector offers all components, circular components, or linear
components. A linear component is an unbranched path with two open ends; an
isolated contig is also linear. Minimum and maximum segment counts filter by
connected-component size, and top-N is applied to the remaining components.
Components and their segments are ordered largest first before layout and
rendering.

Changing a filter does not lay the graph out from scratch. Before a rebuild,
Graphite keeps each segment's current geometry. A component whose segments all
come from one previous layout, with unchanged point counts, keeps its shape
(including manual moves); only components with newly visible segments are laid
out, and then all components are re-packed. Loosening a filter again restores
the earlier shapes. The previous graph stays visible, dimmed, while the rebuild
runs, and the selection, GFA overlays and zoom are kept afterwards.
