use rayon::prelude::*;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

fn check_cancel(cancel: &AtomicBool) -> Result<(), &'static str> {
    if cancel.load(Ordering::Relaxed) {
        Err("Layout cancelled")
    } else {
        Ok(())
    }
}

pub type Pos2 = [f32; 2];

const COARSE_TARGET: usize = 50;
const EXACT_REPULSION_LIMIT: usize = 175;
const MAX_LEVELS: usize = 30;
const THETA: f32 = 0.72;
const MORTON_BITS: usize = 28;
const LEAF_CAPACITY: usize = 8;
const DIRECT_LEAF_LIMIT: u32 = 32;
const EPSILON: f32 = 1.0e-5;
const FORCE_SCALING: f32 = 0.05;
const WAGGLE_FACTOR: f32 = 0.05;

/// Fixed work-split granularity for parallel prefix sums, CSR fills and
/// floating-point reductions. It never depends on the Rayon thread count, so
/// every reduction groups its terms identically on 1 or 48 threads.
const PAR_BLOCK: usize = 4096;
/// Smallest per-item batch handed to Rayon in per-node passes.
const MIN_PAR_ITEMS: usize = 1024;

// Determinism contract: every floating-point value is either computed per
// item from thread-independent inputs, or reduced over a fixed `PAR_BLOCK`
// decomposition or in a fixed sequential order. Parallel sorts either use
// unique keys or are stable over input that is already in a fixed order.

#[derive(Clone, Copy, Debug)]
pub(crate) struct Edge {
    pub(crate) a: u32,
    pub(crate) b: u32,
    pub(crate) desired: f32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Constraint {
    /// Adjacent coarse sun for an inter-solar-system constraint.
    neighbour_parent: u32,
    /// Fraction from own sun toward the neighbour sun.
    lambda: f32,
}

#[derive(Clone)]
struct Prolongation {
    /// Fine node -> coarse solar-system node.
    parent: Vec<u32>,
    /// True for the fine node chosen as the sun/representative.
    is_sun: Vec<bool>,
    /// Metric distance from a fine node to its dedicated sun.
    distance_to_sun: Vec<f32>,
    /// CSR offsets into `constraints`.
    constraint_offsets: Vec<usize>,
    constraints: Vec<Constraint>,
}

#[derive(Clone)]
struct Level {
    node_count: usize,
    /// Simple graph edges sorted by `(a, b)` with `a < b`.
    edges: Vec<Edge>,
    adjacency: Adjacency,
    mean_edge_length: f32,
    /// Used only to choose low-mass solar-system representatives.
    hierarchy_mass: Vec<u32>,
    /// Present on a fine level when a coarser level exists.
    prolongation: Option<Prolongation>,
}

impl Level {
    fn new(node_count: usize, edges: Vec<Edge>, hierarchy_mass: Vec<u32>) -> Self {
        let adjacency = Adjacency::build(node_count, &edges);
        let mean_edge_length = mean_edge_length(&edges);
        Self {
            node_count,
            edges,
            adjacency,
            mean_edge_length,
            hierarchy_mass,
            prolongation: None,
        }
    }
}

struct ComponentWork {
    global_nodes: Vec<usize>,
    edges: Vec<Edge>,
}

struct ComponentResult {
    global_nodes: Vec<usize>,
    positions: Vec<Pos2>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Incident {
    node: u32,
    desired: f32,
}

/// Undirected CSR adjacency of a simple graph. Every row lists neighbours in
/// increasing node order. For edges sorted by `(a, b)` with `a < b` that is
/// exactly the order in which the edges appear, so per-node sums gathered
/// over a row add their terms in edge order.
#[derive(Clone)]
struct Adjacency {
    offsets: Vec<usize>,
    entries: Vec<Incident>,
}

impl Adjacency {
    fn build(node_count: usize, edges: &[Edge]) -> Self {
        debug_assert!(edges.iter().all(|edge| edge.a < edge.b));
        debug_assert!(edges.iter().all(|edge| (edge.b as usize) < node_count));
        debug_assert!(
            edges
                .windows(2)
                .all(|pair| (pair[0].a, pair[0].b) < (pair[1].a, pair[1].b))
        );
        // Rows are "lower neighbours, then higher neighbours". Higher
        // neighbours are contiguous in the sorted edge list; lower neighbours
        // need the transposed list. Keys are unique, so the unstable parallel
        // sort is deterministic.
        let mut incoming: Vec<(u64, f32)> = edges
            .par_iter()
            .map(|edge| ((u64::from(edge.b) << 32) | u64::from(edge.a), edge.desired))
            .collect();
        incoming.par_sort_unstable_by_key(|entry| entry.0);
        let outgoing_starts =
            sorted_row_starts(node_count, edges.len(), |index| edges[index].a as usize);
        let incoming_starts = sorted_row_starts(node_count, incoming.len(), |index| {
            (incoming[index].0 >> 32) as usize
        });

        let mut offsets = Vec::new();
        prefix_offsets_into(&mut offsets, node_count, |node| {
            outgoing_starts[node + 1] - outgoing_starts[node] + incoming_starts[node + 1]
                - incoming_starts[node]
        });
        let mut entries = vec![Incident::default(); offsets[node_count]];
        par_fill_rows(&offsets, &mut entries, |node, row| {
            let lower = &incoming[incoming_starts[node]..incoming_starts[node + 1]];
            let higher = &edges[outgoing_starts[node]..outgoing_starts[node + 1]];
            let (lower_slots, higher_slots) = row.split_at_mut(lower.len());
            for (slot, &(key, desired)) in lower_slots.iter_mut().zip(lower) {
                *slot = Incident {
                    node: key as u32,
                    desired,
                };
            }
            for (slot, edge) in higher_slots.iter_mut().zip(higher) {
                *slot = Incident {
                    node: edge.b,
                    desired: edge.desired,
                };
            }
        });
        Self { offsets, entries }
    }

    fn row(&self, node: usize) -> &[Incident] {
        &self.entries[self.offsets[node]..self.offsets[node + 1]]
    }

    fn degree(&self, node: usize) -> usize {
        self.offsets[node + 1] - self.offsets[node]
    }
}

// ── Deterministic parallel building blocks ───────────────────────────────────

/// Writes CSR offsets (`count + 1` entries) for rows of length `row_len`.
fn prefix_offsets_into(
    offsets: &mut Vec<usize>,
    count: usize,
    row_len: impl Fn(usize) -> usize + Sync,
) {
    offsets.clear();
    if count <= PAR_BLOCK {
        // One block: the parallel path would only add scheduling overhead.
        offsets.reserve(count + 1);
        offsets.push(0);
        let mut running = 0usize;
        for row in 0..count {
            running += row_len(row);
            offsets.push(running);
        }
        return;
    }
    offsets.par_extend(rayon::iter::repeat_n(0, count + 1).with_min_len(PAR_BLOCK));
    offsets[1..]
        .par_chunks_mut(PAR_BLOCK)
        .enumerate()
        .for_each(|(block, chunk)| {
            let base = block * PAR_BLOCK;
            let mut running = 0usize;
            for (index, slot) in chunk.iter_mut().enumerate() {
                running += row_len(base + index);
                *slot = running;
            }
        });
    // Serial scan over the block totals only, then a parallel carry add.
    let carries: Vec<usize> = offsets[1..]
        .chunks(PAR_BLOCK)
        .scan(0usize, |carry, chunk| {
            let base = *carry;
            *carry += chunk[chunk.len() - 1];
            Some(base)
        })
        .collect();
    offsets[1..]
        .par_chunks_mut(PAR_BLOCK)
        .zip(carries)
        .for_each(|(chunk, carry)| {
            for value in chunk {
                *value += carry;
            }
        });
}

/// Calls `fill(row, slots)` for every CSR row in parallel. Rows are disjoint,
/// so the result does not depend on how Rayon schedules the blocks.
fn par_fill_rows<T: Send>(
    offsets: &[usize],
    data: &mut [T],
    fill: impl Fn(usize, &mut [T]) + Sync,
) {
    let rows = offsets.len() - 1;
    let mut blocks = Vec::with_capacity(rows.div_ceil(PAR_BLOCK));
    let mut rest = data;
    for first in (0..rows).step_by(PAR_BLOCK) {
        let last = (first + PAR_BLOCK).min(rows);
        let (head, tail) = std::mem::take(&mut rest).split_at_mut(offsets[last] - offsets[first]);
        blocks.push((first, last, head));
        rest = tail;
    }
    blocks.into_par_iter().for_each(|(first, last, mut block)| {
        for row in first..last {
            let (head, tail) =
                std::mem::take(&mut block).split_at_mut(offsets[row + 1] - offsets[row]);
            fill(row, head);
            block = tail;
        }
    });
}

/// For `len` items sorted by `key`, returns `rows + 1` starts such that row
/// `r` owns items `starts[r]..starts[r + 1]`.
fn sorted_row_starts(rows: usize, len: usize, key: impl Fn(usize) -> usize + Sync) -> Vec<usize> {
    let mut starts = vec![0usize; rows + 1];
    starts
        .par_chunks_mut(PAR_BLOCK)
        .enumerate()
        .for_each(|(block, chunk)| {
            let first_row = block * PAR_BLOCK;
            let mut index = partition_point(len, |index| key(index) < first_row);
            for (offset, start) in chunk.iter_mut().enumerate() {
                let row = first_row + offset;
                while index < len && key(index) < row {
                    index += 1;
                }
                *start = index;
            }
        });
    starts
}

/// First index in `0..len` for which `before` is false; `before` must be
/// monotone (true, then false).
fn partition_point(len: usize, before: impl Fn(usize) -> bool) -> usize {
    let mut low = 0;
    let mut high = len;
    while low < high {
        let middle = low + (high - low) / 2;
        if before(middle) {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    low
}

/// Collapses `(key, length)` pairs into edges with averaged lengths. The input
/// must be in a fixed order; the stable sort keeps that order within each key,
/// so the f64 sums are bitwise identical to sequential accumulation.
fn merge_keyed_lengths(mut keyed: Vec<(u64, f32)>) -> Vec<Edge> {
    keyed.par_sort_by_key(|entry| entry.0);
    keyed
        .par_chunk_by(|left, right| left.0 == right.0)
        .map(|group| {
            let mut sum = 0.0f64;
            for &(_, length) in group {
                sum += length as f64;
            }
            let count = group.len() as u32;
            Edge {
                a: (group[0].0 >> 32) as u32,
                b: group[0].0 as u32,
                desired: (sum / count.max(1) as f64) as f32,
            }
        })
        .collect()
}

fn edge_key(a: u32, b: u32) -> u64 {
    let (low, high) = if a < b { (a, b) } else { (b, a) };
    (u64::from(low) << 32) | u64::from(high)
}

/// Graphite-specific Rust implementation of the important FM^3 ideas used by
/// Bandage/OGDF. Long-range repulsion is Barnes-Hut rather than OGDF's NMM,
/// while the multilevel hierarchy follows the solar-system strategy.
#[cfg(test)]
pub fn initial_layout(
    node_count: usize,
    from: &[u32],
    to: &[u32],
    lengths: &[f32],
    initial_positions: &[Pos2],
    output: &mut [Pos2],
) -> Result<(), &'static str> {
    initial_layout_cancellable(
        node_count,
        from,
        to,
        lengths,
        initial_positions,
        output,
        &AtomicBool::new(false),
    )
}

#[cfg(test)]
pub fn initial_layout_cancellable(
    node_count: usize,
    from: &[u32],
    to: &[u32],
    lengths: &[f32],
    initial_positions: &[Pos2],
    output: &mut [Pos2],
    cancel: &AtomicBool,
) -> Result<(), &'static str> {
    if node_count != initial_positions.len() || node_count != output.len() {
        return Err("layout input buffers have inconsistent lengths");
    }
    let edges = layout_edges(from, to, lengths)?;
    initial_layout_cancellable_with_gpu(edges, None, output, cancel, None)
}

pub fn initial_layout_cancellable_with_gpu(
    edges: Vec<Edge>,
    component_offsets: Option<&[usize]>,
    output: &mut [Pos2],
    cancel: &AtomicBool,
    gpu: Option<&crate::gpu_layout::GpuRepulsion>,
) -> Result<(), &'static str> {
    check_cancel(cancel)?;
    let node_count = output.len();
    if node_count == 0 {
        return Ok(());
    }

    // FMMM starts from a simple loop-free graph. Parallel/reversed edges are
    // collapsed and their ideal lengths are averaged.
    let edges = simplify_layout_edges(node_count, edges, cancel)?;
    let components = if let Some(offsets) = component_offsets {
        debug_assert_eq!(offsets.last().copied(), Some(node_count));
        split_at_component_offsets(edges, offsets, cancel)?
    } else {
        split_components(node_count, edges, cancel)?
    };

    let solved: Vec<ComponentResult> = components
        .into_par_iter()
        .map(|work| solve_component(work, cancel, gpu))
        .collect::<Result<_, _>>()?;
    check_cancel(cancel)?;

    for result in solved {
        for (local, global) in result.global_nodes.into_iter().enumerate() {
            output[global] = result.positions[local];
        }
    }

    if output
        .par_iter()
        .all(|point| point.iter().all(|value| value.is_finite()))
    {
        Ok(())
    } else {
        Err("Rust layout produced non-finite coordinates")
    }
}

/// The assembly view already groups connected components. Sorted simple
/// edges fall into the same contiguous ranges, so no connectivity scan or
/// component-local lookup table is needed.
fn split_at_component_offsets(
    mut edges: Vec<Edge>,
    offsets: &[usize],
    cancel: &AtomicBool,
) -> Result<Vec<ComponentWork>, &'static str> {
    let mut components = Vec::with_capacity(offsets.len().saturating_sub(1));
    for pair in offsets.windows(2).rev() {
        check_cancel(cancel)?;
        let (start, end) = (pair[0], pair[1]);
        let mut local = if start == 0 {
            std::mem::take(&mut edges)
        } else {
            let split = edges.partition_point(|edge| (edge.a as usize) < start);
            edges.split_off(split)
        };
        debug_assert!(local.last().is_none_or(|edge| (edge.a as usize) < end));
        if start != 0 {
            local
                .par_iter_mut()
                .with_min_len(PAR_BLOCK)
                .for_each(|edge| {
                    debug_assert!((edge.b as usize) < end);
                    edge.a -= start as u32;
                    edge.b -= start as u32;
                });
        }
        components.push(ComponentWork {
            global_nodes: (start..end).collect(),
            edges: local,
        });
    }
    components.reverse();
    Ok(components)
}

#[cfg(test)]
fn layout_edges(from: &[u32], to: &[u32], lengths: &[f32]) -> Result<Vec<Edge>, &'static str> {
    if from.len() != to.len() || from.len() != lengths.len() {
        return Err("layout input buffers have inconsistent lengths");
    }
    Ok(from
        .iter()
        .zip(to)
        .zip(lengths)
        .map(|((&a, &b), &desired)| Edge { a, b, desired })
        .collect())
}

#[cfg(test)]
fn simplify_edges(
    node_count: usize,
    from: &[u32],
    to: &[u32],
    lengths: &[f32],
    cancel: &AtomicBool,
) -> Result<Vec<Edge>, &'static str> {
    simplify_layout_edges(node_count, layout_edges(from, to, lengths)?, cancel)
}

fn simplify_layout_edges(
    node_count: usize,
    mut edges: Vec<Edge>,
    cancel: &AtomicBool,
) -> Result<Vec<Edge>, &'static str> {
    check_cancel(cancel)?;
    if edges
        .par_iter()
        .any(|edge| edge.a as usize >= node_count || edge.b as usize >= node_count)
    {
        return Err("layout edge endpoint is out of range");
    }
    edges.retain(|edge| edge.a != edge.b);
    edges.par_iter_mut().for_each(|edge| {
        if edge.a > edge.b {
            std::mem::swap(&mut edge.a, &mut edge.b);
        }
    });
    check_cancel(cancel)?;
    // Keep reciprocal links in input order for deterministic averaging.
    // Sorting the packed springs directly avoids another edge-sized key table.
    edges.par_sort_by_key(|edge| (edge.a, edge.b));
    let edges = edges
        .par_chunk_by(|a, b| a.a == b.a && a.b == b.b)
        .map(|group| {
            let sum = group
                .iter()
                .map(|edge| edge.desired.max(1.0) as f64)
                .sum::<f64>();
            Edge {
                desired: (sum / group.len() as f64) as f32,
                ..group[0]
            }
        })
        .collect();
    check_cancel(cancel)?;
    Ok(edges)
}

fn split_components(
    node_count: usize,
    edges: Vec<Edge>,
    cancel: &AtomicBool,
) -> Result<Vec<ComponentWork>, &'static str> {
    check_cancel(cancel)?;
    // Concurrent union-find that always links the larger root below the
    // smaller one. Whatever the interleaving, each final root is the smallest
    // node of its component, which is also the sequential numbering order.
    let parent: Vec<AtomicU32> = (0..node_count as u32)
        .into_par_iter()
        .map(AtomicU32::new)
        .collect();
    edges
        .par_iter()
        .for_each(|edge| concurrent_union(&parent, edge.a, edge.b));
    check_cancel(cancel)?;
    let root: Vec<u32> = (0..node_count as u32)
        .into_par_iter()
        .map(|node| concurrent_find(&parent, node))
        .collect();
    drop(parent);

    let mut root_rank = Vec::new();
    prefix_offsets_into(&mut root_rank, node_count, |node| {
        usize::from(root[node] as usize == node)
    });
    let component_count = root_rank[node_count];
    if component_count == 1 {
        return Ok(vec![ComponentWork {
            global_nodes: (0..node_count).collect(),
            edges,
        }]);
    }
    let component_of = |node: usize| root_rank[root[node] as usize] as u32;

    // Group nodes by component, keeping increasing node order inside each.
    let mut members: Vec<u64> = (0..node_count)
        .into_par_iter()
        .map(|node| (u64::from(component_of(node)) << 32) | node as u64)
        .collect();
    members.par_sort_unstable();
    let member_starts = sorted_row_starts(component_count, members.len(), |index| {
        (members[index] >> 32) as usize
    });
    let local_index: Vec<u32> = (0..node_count)
        .into_par_iter()
        .map(|node| {
            let component = component_of(node) as usize;
            let slice = &members[member_starts[component]..member_starts[component + 1]];
            let key = (u64::from(component as u32) << 32) | node as u64;
            partition_point(slice.len(), |index| slice[index] < key) as u32
        })
        .collect();
    check_cancel(cancel)?;

    // Group edges by component; the stable sort keeps the global edge order.
    let mut component_edges: Vec<(u32, Edge)> = edges
        .par_iter()
        .map(|edge| {
            debug_assert_eq!(component_of(edge.a as usize), component_of(edge.b as usize));
            (
                component_of(edge.a as usize),
                Edge {
                    a: local_index[edge.a as usize],
                    b: local_index[edge.b as usize],
                    desired: edge.desired,
                },
            )
        })
        .collect();
    drop(edges);
    component_edges.par_sort_by_key(|entry| entry.0);
    let edge_starts = sorted_row_starts(component_count, component_edges.len(), |index| {
        component_edges[index].0 as usize
    });
    check_cancel(cancel)?;

    Ok((0..component_count)
        .into_par_iter()
        .map(|component| ComponentWork {
            global_nodes: members[member_starts[component]..member_starts[component + 1]]
                .iter()
                .map(|&member| (member & u64::from(u32::MAX)) as usize)
                .collect(),
            edges: component_edges[edge_starts[component]..edge_starts[component + 1]]
                .iter()
                .map(|entry| entry.1)
                .collect(),
        })
        .collect())
}

fn solve_component(
    work: ComponentWork,
    cancel: &AtomicBool,
    gpu: Option<&crate::gpu_layout::GpuRepulsion>,
) -> Result<ComponentResult, &'static str> {
    check_cancel(cancel)?;
    let node_count = work.global_nodes.len();
    // Keep runs reproducible while ensuring isomorphic components do not all
    // start from the exact same local random state.
    let component_seed = work
        .global_nodes
        .iter()
        .fold(0xA076_1D64_78BD_642Fu64, |seed, &node| {
            splitmix64(seed ^ (node as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15))
        });
    let positions = match node_count {
        0 => Vec::new(),
        1 => vec![[0.0, 0.0]],
        2 => {
            let length = work.edges.first().map_or(100.0, |edge| edge.desired);
            vec![[-0.5 * length, 0.0], [0.5 * length, 0.0]]
        }
        _ => solve_multilevel(node_count, work.edges, component_seed, cancel, gpu)?,
    };

    Ok(ComponentResult {
        global_nodes: work.global_nodes,
        positions,
    })
}

fn solve_multilevel(
    node_count: usize,
    edges: Vec<Edge>,
    component_seed: u64,
    cancel: &AtomicBool,
    gpu: Option<&crate::gpu_layout::GpuRepulsion>,
) -> Result<Vec<Pos2>, &'static str> {
    check_cancel(cancel)?;
    let mut levels = vec![Level::new(node_count, edges, vec![1; node_count])];

    while levels
        .last()
        .is_some_and(|level| level.node_count > COARSE_TARGET)
        && levels.len() < MAX_LEVELS
    {
        let level_index = levels.len() - 1;
        let (coarse, prolongation) = solar_coarsen(
            &levels[level_index],
            component_seed ^ level_index as u64,
            cancel,
        )?;
        if coarse.node_count >= levels[level_index].node_count {
            break;
        }
        levels[level_index].prolongation = Some(prolongation);
        levels.push(coarse);
    }

    let max_level = levels.len() - 1;
    let base_iterations = if node_count > 50_000 { 3 } else { 12 };
    let fine_tuning_iterations = if node_count > 50_000 { 1 } else { 8 };

    let coarsest = &levels[max_level];
    let natural = coarsest.mean_edge_length.max(5.0);
    let mut positions = deterministic_random_seed(coarsest.node_count, natural, component_seed);
    let iterations =
        multilevel_iterations(max_level, max_level, coarsest.node_count, base_iterations);
    run_force_iterations_with_gpu(
        coarsest,
        &mut positions,
        iterations,
        ForcePhase::Normal,
        cancel,
        gpu,
    )?;

    for level_index in (0..max_level).rev() {
        let level = &levels[level_index];
        let prolongation = level
            .prolongation
            .as_ref()
            .expect("fine level must contain prolongation metadata");
        positions = prolong_positions(
            level,
            prolongation,
            &positions,
            component_seed ^ (level_index as u64).rotate_left(17),
        );
        let iterations =
            multilevel_iterations(level_index, max_level, level.node_count, base_iterations);
        run_force_iterations_with_gpu(
            level,
            &mut positions,
            iterations,
            ForcePhase::Normal,
            cancel,
            gpu,
        )?;
    }

    // Bandage adds this assembly-graph-specific cleanup before FMMM's normal
    // postprocessing. It untwists simple equal-length split/merge bubbles.
    fix_twisted_splits(&levels[0], &mut positions);

    // Large graphs already receive fewer normal iterations. Limit the costly
    // full-resolution post phase too, while retaining the original ten
    // iterations for smaller graphs where they are inexpensive.
    let post_iterations = match node_count {
        4_000_000.. => 2,
        50_001.. => 5,
        _ => 10,
    };
    run_force_iterations_with_gpu(
        &levels[0],
        &mut positions,
        post_iterations,
        ForcePhase::Post,
        cancel,
        gpu,
    )?;
    rescale_to_ideal_edge_length(&levels[0], &mut positions);

    if fine_tuning_iterations > 0 {
        run_force_iterations_with_gpu(
            &levels[0],
            &mut positions,
            fine_tuning_iterations,
            ForcePhase::Fine {
                total: fine_tuning_iterations,
            },
            cancel,
            gpu,
        )?;
        rescale_to_ideal_edge_length(&levels[0], &mut positions);
    }

    center(&mut positions);
    check_cancel(cancel)?;
    Ok(positions)
}

fn solar_coarsen(
    level: &Level,
    salt: u64,
    cancel: &AtomicBool,
) -> Result<(Level, Prolongation), &'static str> {
    check_cancel(cancel)?;
    let node_count = level.node_count;
    let adjacency = &level.adjacency;

    // OGDF's gcNonUniformProbLowerMass favours low star-mass nodes as suns.
    // We make the selection deterministic by sorting on star mass and a hash.
    // splitmix64 is a bijection, so the keys are unique and the unstable
    // parallel sort has exactly one possible result.
    let mut candidates: Vec<(u64, u64, u32)> = (0..node_count)
        .into_par_iter()
        .map(|node| {
            let mut mass = level.hierarchy_mass[node] as u64;
            for entry in adjacency.row(node) {
                mass += level.hierarchy_mass[entry.node as usize] as u64;
            }
            (
                mass,
                splitmix64(node as u64 ^ salt ^ 0x31D0_8C59_EA22_4A9B),
                node as u32,
            )
        })
        .collect();
    candidates.par_sort_unstable_by_key(|&(mass, hash, _)| (mass, hash));
    check_cancel(cancel)?;

    // Greedy selection in candidate order (inherently sequential). A sun
    // blocks its planets and possible moons from the future-sun candidate
    // set, matching OGDF's solar-system partitioning.
    let mut blocked = vec![false; node_count];
    let mut sun_index = vec![u32::MAX; node_count];
    let mut sun_count = 0u32;
    for (position, &(_, _, node)) in candidates.iter().enumerate() {
        if position & 1023 == 0 {
            check_cancel(cancel)?;
        }
        let node = node as usize;
        if blocked[node] {
            continue;
        }
        sun_index[node] = sun_count;
        sun_count += 1;
        blocked[node] = true;
        for planet in adjacency.row(node) {
            blocked[planet.node as usize] = true;
            for moon in adjacency.row(planet.node as usize) {
                blocked[moon.node as usize] = true;
            }
        }
    }
    drop(candidates);
    drop(blocked);
    if sun_count == 0 {
        sun_index[0] = 0;
        sun_count = 1;
    }
    let coarse_count = sun_count as usize;

    // Direct neighbours of suns are planets. Sequentially, suns are visited
    // in coarse order and a node switches sun only for a strictly shorter
    // edge, so the winner is the shortest edge with the lowest coarse index.
    let planets: Vec<(u32, f32)> = (0..node_count)
        .into_par_iter()
        .with_min_len(MIN_PAR_ITEMS)
        .map(|node| {
            let own = sun_index[node];
            if own != u32::MAX {
                return (own, 0.0);
            }
            let mut best = (u32::MAX, f32::INFINITY);
            for entry in adjacency.row(node) {
                let coarse = sun_index[entry.node as usize];
                if coarse == u32::MAX {
                    continue;
                }
                if entry.desired < best.1
                    || (best.0 != u32::MAX && entry.desired == best.1 && coarse < best.0)
                {
                    best = (coarse, entry.desired);
                }
            }
            best
        })
        .collect();
    check_cancel(cancel)?;

    // Remaining moon nodes inherit a solar system through an already assigned
    // neighbour. A breadth-first queue seeded with all assigned nodes in node
    // order gives each moon to its lowest-index assigned neighbour, which this
    // parallel gather reproduces. Every non-sun lies within two hops of a sun,
    // so one round normally finishes; otherwise fall back to the queue.
    let mut assignment: Vec<(u32, f32)> = (0..node_count)
        .into_par_iter()
        .with_min_len(MIN_PAR_ITEMS)
        .map(|node| {
            let own = planets[node];
            if own.0 != u32::MAX {
                return own;
            }
            for entry in adjacency.row(node) {
                let neighbour = planets[entry.node as usize];
                if neighbour.0 != u32::MAX {
                    return (neighbour.0, neighbour.1 + entry.desired);
                }
            }
            own
        })
        .collect();
    if assignment.par_iter().any(|entry| entry.0 == u32::MAX) {
        assignment = planets;
        assign_moons_sequentially(adjacency, &mut assignment, cancel)?;
    } else {
        drop(planets);
    }
    check_cancel(cancel)?;

    let (parent, distance_to_sun): (Vec<u32>, Vec<f32>) = assignment
        .into_par_iter()
        .map(|(parent, distance)| {
            if parent == u32::MAX {
                (0, 0.0)
            } else {
                (parent, distance)
            }
        })
        .unzip();
    let is_sun: Vec<bool> = sun_index
        .par_iter()
        .map(|&index| index != u32::MAX)
        .collect();
    drop(sun_index);

    // OGDF mass is hierarchy metadata, not a physical charge. At the new level
    // it is the number of lower-level graph nodes represented by each sun.
    let counts: Vec<AtomicU32> = (0..coarse_count)
        .into_par_iter()
        .map(|_| AtomicU32::new(0))
        .collect();
    parent.par_iter().for_each(|&coarse| {
        counts[coarse as usize].fetch_add(1, Ordering::Relaxed);
    });
    let hierarchy_mass: Vec<u32> = counts.into_iter().map(AtomicU32::into_inner).collect();
    check_cancel(cancel)?;

    // The coarse edge between two solar systems is measured through both
    // dedicated suns. Endpoints are combined as (lower node, higher node) so
    // both constraint directions share the same rounded length.
    let path_length = |node: usize, other: usize, desired: f32| {
        let (low, high) = if node < other {
            (node, other)
        } else {
            (other, node)
        };
        (distance_to_sun[low] + desired + distance_to_sun[high]).max(1.0)
    };

    let mut constraint_offsets = Vec::new();
    prefix_offsets_into(&mut constraint_offsets, node_count, |node| {
        let own = parent[node];
        adjacency
            .row(node)
            .iter()
            .filter(|entry| parent[entry.node as usize] != own)
            .count()
    });
    let mut constraints = vec![Constraint::default(); constraint_offsets[node_count]];
    par_fill_rows(&constraint_offsets, &mut constraints, |node, row| {
        let own = parent[node];
        let mut slots = row.iter_mut();
        for entry in adjacency.row(node) {
            let other = entry.node as usize;
            let other_parent = parent[other];
            if other_parent == own {
                continue;
            }
            let new_length = path_length(node, other, entry.desired);
            if let Some(slot) = slots.next() {
                *slot = Constraint {
                    neighbour_parent: other_parent,
                    lambda: (distance_to_sun[node] / new_length).clamp(0.0, 1.0),
                };
            }
        }
    });
    check_cancel(cancel)?;

    // Parallel coarse edges are reduced to one edge whose ideal length is the
    // average. Multiplicity is deliberately not converted into spring weight.
    let keyed: Vec<(u64, f32)> = level
        .edges
        .par_iter()
        .filter_map(|edge| {
            let a = edge.a as usize;
            let b = edge.b as usize;
            let (pa, pb) = (parent[a], parent[b]);
            (pa != pb).then(|| (edge_key(pa, pb), path_length(a, b, edge.desired)))
        })
        .collect();
    let edges = merge_keyed_lengths(keyed);
    check_cancel(cancel)?;

    Ok((
        Level::new(coarse_count, edges, hierarchy_mass),
        Prolongation {
            parent,
            is_sun,
            distance_to_sun,
            constraint_offsets,
            constraints,
        },
    ))
}

/// Sequential breadth-first moon assignment. Only needed when degenerate edge
/// lengths (NaN or infinite) leave nodes more than one hop from any assigned
/// node after the planet phase.
fn assign_moons_sequentially(
    adjacency: &Adjacency,
    assignment: &mut [(u32, f32)],
    cancel: &AtomicBool,
) -> Result<(), &'static str> {
    let mut queue: VecDeque<usize> = assignment
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.0 != u32::MAX)
        .map(|(node, _)| node)
        .collect();
    let mut processed = 0usize;
    while let Some(node) = queue.pop_front() {
        processed += 1;
        if processed & 1023 == 0 {
            check_cancel(cancel)?;
        }
        let (parent, base_distance) = assignment[node];
        for entry in adjacency.row(node) {
            let neighbour = entry.node as usize;
            if assignment[neighbour].0 != u32::MAX {
                continue;
            }
            assignment[neighbour] = (parent, base_distance + entry.desired);
            queue.push_back(neighbour);
        }
    }
    Ok(())
}

fn prolong_positions(
    level: &Level,
    prolongation: &Prolongation,
    coarse_positions: &[Pos2],
    salt: u64,
) -> Vec<Pos2> {
    (0..level.node_count)
        .into_par_iter()
        .with_min_len(MIN_PAR_ITEMS)
        .map(|node| {
            let own_parent = prolongation.parent[node] as usize;
            let own_sun = coarse_positions[own_parent];
            if prolongation.is_sun[node] {
                return own_sun;
            }

            let start = prolongation.constraint_offsets[node];
            let end = prolongation.constraint_offsets[node + 1];

            if start < end {
                let mut sum = [0.0f32; 2];
                let mut count = 0.0f32;
                for (constraint, entry) in (start..).zip(&prolongation.constraints[start..end]) {
                    let Constraint {
                        neighbour_parent,
                        lambda,
                    } = *entry;
                    let other = coarse_positions[neighbour_parent as usize];
                    let base = [
                        own_sun[0] + lambda * (other[0] - own_sun[0]),
                        own_sun[1] + lambda * (other[1] - own_sun[1]),
                    ];
                    let span = distance(own_sun, other);
                    let wiggle = deterministic_waggle(
                        node as u64 ^ (constraint as u64).rotate_left(19) ^ salt.rotate_left(7),
                        span * WAGGLE_FACTOR,
                    );
                    sum[0] += base[0] + wiggle[0];
                    sum[1] += base[1] + wiggle[1];
                    count += 1.0;
                }
                [sum[0] / count, sum[1] / count]
            } else {
                let radius = prolongation.distance_to_sun[node].max(1.0);
                let offset = deterministic_radius_position(
                    node as u64 ^ salt ^ 0xA24B_AED4_963E_E407,
                    radius,
                );
                [own_sun[0] + offset[0], own_sun[1] + offset[1]]
            }
        })
        .collect()
}

fn multilevel_iterations(
    act_level: usize,
    max_level: usize,
    node_count: usize,
    fixed_iterations: usize,
) -> usize {
    let iterations = if max_level == 0 {
        fixed_iterations * 10
    } else {
        let ratio = act_level as f32 / max_level as f32;
        fixed_iterations + (ratio * (9 * fixed_iterations) as f32).round() as usize
    };
    if node_count <= 500 {
        iterations.max(100)
    } else {
        iterations
    }
}

#[derive(Clone, Copy)]
enum ForcePhase {
    Normal,
    Post,
    Fine { total: usize },
}

#[cfg(test)]
fn run_force_iterations(
    level: &Level,
    positions: &mut [Pos2],
    iterations: usize,
    phase: ForcePhase,
    cancel: &AtomicBool,
) -> Result<(), &'static str> {
    run_force_iterations_with_gpu(level, positions, iterations, phase, cancel, None)
}

fn run_force_iterations_with_gpu(
    level: &Level,
    positions: &mut [Pos2],
    iterations: usize,
    phase: ForcePhase,
    cancel: &AtomicBool,
    gpu: Option<&crate::gpu_layout::GpuRepulsion>,
) -> Result<(), &'static str> {
    check_cancel(cancel)?;
    if positions.len() <= 1 || iterations == 0 {
        return Ok(());
    }

    let average_ideal = level.mean_edge_length.max(1.0);
    let mut attraction = vec![[0.0f32; 2]; positions.len()];
    let mut repulsion = vec![[0.0f32; 2]; positions.len()];
    let mut previous_movement = vec![[0.0f32; 2]; positions.len()];
    let mut movement_sums = vec![0.0f64; positions.len().div_ceil(PAR_BLOCK)];
    let mut tree = BarnesHutTree::default();

    for iteration in 0..iterations {
        check_cancel(cancel)?;
        compute_attraction(&level.adjacency, positions, &mut attraction, cancel);
        check_cancel(cancel)?;

        let box_length = if positions.len() < EXACT_REPULSION_LIMIT {
            repulsion
                .par_iter_mut()
                .enumerate()
                .for_each(|(target, force)| {
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    let mut total = [0.0f32; 2];
                    for source in 0..positions.len() {
                        if source == target {
                            continue;
                        }
                        let pair = repulsive_force(positions[target], positions[source], 1.0);
                        total[0] += pair[0];
                        total[1] += pair[1];
                    }
                    *force = total;
                });
            current_box_length(positions)
        } else {
            tree.rebuild(positions, cancel)?;
            if let Some(gpu) = gpu {
                gpu.evaluate(&tree.nodes, &tree.ordered, positions, THETA, &mut repulsion)?;
            } else {
                tree.evaluate(THETA, &mut repulsion, cancel);
            }
            tree.box_length
        };
        check_cancel(cancel)?;

        let (spring_strength, repulsion_strength, cool_factor) = match phase {
            ForcePhase::Normal => (1.0, 1.0, 1.0),
            ForcePhase::Post => (1.0, 1.0, 0.1),
            ForcePhase::Fine { total } => {
                let cool = if iteration < total.saturating_sub(5) {
                    0.2
                } else {
                    0.02
                };
                (2.0, (400.0 / positions.len() as f32).min(0.2), cool)
            }
        };

        let scale = average_ideal * average_ideal;
        let max_radius = if iteration == 0 {
            box_length / 1000.0
        } else {
            box_length / 5.0
        }
        .max(0.01);

        positions
            .par_chunks_mut(PAR_BLOCK)
            .zip(previous_movement.par_chunks_mut(PAR_BLOCK))
            .zip(attraction.par_chunks(PAR_BLOCK))
            .zip(repulsion.par_chunks(PAR_BLOCK))
            .zip(movement_sums.par_iter_mut())
            .for_each(|((((positions, previous), attraction), repulsion), sum)| {
                let mut block_sum = 0.0f64;
                for (((position, previous), attraction), repulsion) in positions
                    .iter_mut()
                    .zip(previous.iter_mut())
                    .zip(attraction)
                    .zip(repulsion)
                {
                    let fx = scale
                        * (spring_strength * attraction[0] + repulsion_strength * repulsion[0]);
                    let fy = scale
                        * (spring_strength * attraction[1] + repulsion_strength * repulsion[1]);
                    let norm = (fx * fx + fy * fy).sqrt();
                    let mut delta = if norm <= EPSILON {
                        [0.0, 0.0]
                    } else {
                        let allowed = (norm * cool_factor * FORCE_SCALING).min(max_radius);
                        [fx / norm * allowed, fy / norm * allowed]
                    };
                    if iteration > 0 {
                        prevent_oscillation(&mut delta, *previous);
                    }
                    position[0] += delta[0];
                    position[1] += delta[1];
                    *previous = delta;
                    block_sum += (delta[0] * delta[0] + delta[1] * delta[1]).sqrt() as f64;
                }
                *sum = block_sum;
            });
        // Fixed block partial sums keep the convergence test independent of
        // the thread count.
        let average_move = (movement_sums.iter().sum::<f64>() / positions.len() as f64) as f32;

        if iteration % 8 == 7 {
            center(positions);
        }
        if iteration >= 4 && average_move < 0.01 {
            break;
        }
    }
    check_cancel(cancel)
}

/// Spring forces gathered per node over the CSR adjacency. Reversing an edge
/// negates `dx`/`dy` exactly, so every node receives bitwise the same terms,
/// in the same edge order, as a sequential per-edge scatter would add.
fn compute_attraction(
    adjacency: &Adjacency,
    positions: &[Pos2],
    attraction: &mut [Pos2],
    cancel: &AtomicBool,
) {
    attraction
        .par_chunks_mut(PAR_BLOCK)
        .enumerate()
        .for_each(|(block, forces)| {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let base = block * PAR_BLOCK;
            for (offset, force) in forces.iter_mut().enumerate() {
                let node = base + offset;
                let own = positions[node];
                let mut total = [0.0f32; 2];
                for entry in adjacency.row(node) {
                    let other = positions[entry.node as usize];
                    let dx = other[0] - own[0];
                    let dy = other[1] - own[1];
                    let d = (dx * dx + dy * dy).sqrt();
                    if d <= EPSILON {
                        continue;
                    }
                    let ideal = entry.desired.max(1.0);
                    let scalar = (d / ideal).max(EPSILON).log2() * d * d / (ideal * ideal * ideal);
                    total[0] += dx / d * scalar;
                    total[1] += dy / d * scalar;
                }
                *force = total;
            }
        });
}

fn prevent_oscillation(new: &mut Pos2, old: Pos2) {
    let new_norm = (new[0] * new[0] + new[1] * new[1]).sqrt();
    let old_norm = (old[0] * old[0] + old[1] * old[1]).sqrt();
    if new_norm <= EPSILON || old_norm <= EPSILON {
        return;
    }

    let cos_angle = ((new[0] * old[0] + new[1] * old[1]) / (new_norm * old_norm)).clamp(-1.0, 1.0);
    // acos is monotone decreasing on [-1, 1], so the angle bands can be
    // compared directly in cosine space without a transcendental per node.
    let max_factor = if cos_angle >= 0.866_025_4 {
        2.0
    } else if cos_angle >= 0.5 {
        1.5
    } else if cos_angle >= 0.0 {
        1.0
    } else if cos_angle >= -0.5 {
        2.0 / 3.0
    } else if cos_angle >= -0.866_025_4 {
        0.5
    } else {
        1.0 / 3.0
    };

    let max_norm = old_norm * max_factor;
    if new_norm > max_norm {
        let scale = max_norm / new_norm;
        new[0] *= scale;
        new[1] *= scale;
    }
}

type Bounds = ([f32; 2], [f32; 2]);

fn empty_bounds() -> Bounds {
    ([f32::INFINITY; 2], [f32::NEG_INFINITY; 2])
}

fn include_point((mut min, mut max): Bounds, point: &Pos2) -> Bounds {
    min[0] = min[0].min(point[0]);
    min[1] = min[1].min(point[1]);
    max[0] = max[0].max(point[0]);
    max[1] = max[1].max(point[1]);
    (min, max)
}

fn merge_bounds(left: Bounds, right: Bounds) -> Bounds {
    (
        [left.0[0].min(right.0[0]), left.0[1].min(right.0[1])],
        [left.1[0].max(right.1[0]), left.1[1].max(right.1[1])],
    )
}

fn box_length_from_span(span: f32, count: usize) -> f32 {
    if span <= 0.0 {
        count as f32 * 20.0
    } else {
        span * 1.01 + 2.0
    }
}

fn current_box_length(positions: &[Pos2]) -> f32 {
    let (min, max) = positions.iter().fold(empty_bounds(), include_point);
    let span = (max[0] - min[0]).max(max[1] - min[1]);
    box_length_from_span(span, positions.len())
}

fn rescale_to_ideal_edge_length(level: &Level, positions: &mut [Pos2]) {
    if level.edges.is_empty() {
        return;
    }
    // Fixed blocks keep the f64 reduction order independent of thread count.
    let (ideal, actual) = level
        .edges
        .par_chunks(PAR_BLOCK)
        .map(|edges| {
            let mut ideal = 0.0f64;
            let mut actual = 0.0f64;
            for edge in edges {
                ideal += edge.desired as f64;
                actual += distance(positions[edge.a as usize], positions[edge.b as usize]) as f64;
            }
            (ideal, actual)
        })
        .collect::<Vec<_>>()
        .into_iter()
        .fold((0.0f64, 0.0f64), |total, part| {
            (total.0 + part.0, total.1 + part.1)
        });
    if actual <= f64::EPSILON {
        return;
    }
    let factor = (ideal / actual) as f32;
    positions
        .par_iter_mut()
        .with_min_len(PAR_BLOCK)
        .for_each(|position| {
            position[0] *= factor;
            position[1] *= factor;
        });
}

fn mean_edge_length(edges: &[Edge]) -> f32 {
    if edges.is_empty() {
        return 50.0;
    }
    edges.iter().map(|edge| edge.desired).sum::<f32>() / edges.len() as f32
}

fn deterministic_random_seed(node_count: usize, natural: f32, salt: u64) -> Vec<Pos2> {
    // OGDF's zero-sized nodes give an initial box of roughly 11*n. That is
    // excessive for very large coarse edge lengths, so retain the same random
    // square idea while scaling it to graph size and ideal edge length.
    let side = (natural * (node_count as f32).sqrt() * 2.0)
        .max(natural * 4.0)
        .max(20.0);
    (0..node_count)
        .map(|node| {
            let x = unit_from_hash(splitmix64(node as u64 ^ salt ^ 0x69D5_7FC8_A2E4_7301));
            let y = unit_from_hash(splitmix64(
                node as u64 ^ salt.rotate_left(29) ^ 0xD2B7_4407_B1CE_6E93,
            ));
            [(x - 0.5) * side, (y - 0.5) * side]
        })
        .collect()
}

fn deterministic_radius_position(seed: u64, radius: f32) -> Pos2 {
    let angle = unit_from_hash(splitmix64(seed)) * std::f32::consts::TAU;
    [angle.cos() * radius, angle.sin() * radius]
}

fn deterministic_waggle(seed: u64, max_radius: f32) -> Pos2 {
    let h1 = splitmix64(seed);
    let h2 = splitmix64(h1 ^ 0x9FB2_1C65_1E98_DF25);
    let radius = unit_from_hash(h1) * max_radius;
    let angle = unit_from_hash(h2) * std::f32::consts::TAU;
    [angle.cos() * radius, angle.sin() * radius]
}

fn splitmix64(mut value: u64) -> u64 {
    value = value.wrapping_add(0x9E37_79B9_7F4A_7C15);
    value = (value ^ (value >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    value ^ (value >> 31)
}

fn unit_from_hash(value: u64) -> f32 {
    ((value >> 40) as u32) as f32 / 16_777_215.0
}

fn distance(a: Pos2, b: Pos2) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    (dx * dx + dy * dy).sqrt()
}

fn center(positions: &mut [Pos2]) {
    if positions.is_empty() {
        return;
    }
    let mut center = [0.0f64; 2];
    for point in positions.iter() {
        center[0] += point[0] as f64;
        center[1] += point[1] as f64;
    }
    center[0] /= positions.len() as f64;
    center[1] /= positions.len() as f64;
    positions
        .par_iter_mut()
        .with_min_len(PAR_BLOCK)
        .for_each(|point| {
            point[0] -= center[0] as f32;
            point[1] -= center[1] as f32;
        });
}

// ── Bandage split untangling ─────────────────────────────────────────────────

fn fix_twisted_splits(level: &Level, positions: &mut [Pos2]) {
    let adjacency = &level.adjacency;
    // Finding split/merge bubbles only reads topology, so it runs in parallel.
    // The swaps depend on earlier swaps and are applied in node order.
    let bubbles: Vec<(Vec<usize>, Vec<usize>)> = (0..level.node_count)
        .into_par_iter()
        .with_min_len(MIN_PAR_ITEMS)
        .filter_map(|start| twisted_split_paths(start, adjacency))
        .collect();

    for (path_a, path_b) in bubbles {
        for i in 0..path_a.len() - 1 {
            let a1 = path_a[i];
            let a2 = path_a[i + 1];
            let b1 = path_b[i];
            let b2 = path_b[i + 1];
            if segments_cross(positions[a1], positions[a2], positions[b1], positions[b2]) {
                positions.swap(a2, b2);
            }
        }
    }
}

type BubblePaths = (Vec<usize>, Vec<usize>);

fn twisted_split_paths(start: usize, adjacency: &Adjacency) -> Option<BubblePaths> {
    if adjacency.degree(start) != 3 {
        return None;
    }
    let neighbours = adjacency.row(start);
    let ends: [(usize, usize); 3] = std::array::from_fn(|index| {
        follow_until_branch(start, neighbours[index].node as usize, adjacency, |_| {})
    });

    let mut pair = None;
    'search: for i in 0..3 {
        for j in i + 1..3 {
            let k = 3usize - i - j;
            if ends[i].0 == ends[j].0
                && ends[i].1 == ends[j].1
                && ends[i].0 != ends[k].0
                && ends[i].1 > 1
            {
                pair = Some((i, j));
                break 'search;
            }
        }
    }
    let (a_index, b_index) = pair?;
    let collect_path = |index: usize| {
        let mut path = Vec::with_capacity(ends[index].1);
        follow_until_branch(start, neighbours[index].node as usize, adjacency, |node| {
            path.push(node)
        });
        path
    };
    Some((collect_path(a_index), collect_path(b_index)))
}

/// Walks from `previous` through `first` along degree-2 nodes. Returns the
/// branch/end node and the path length; `visit` receives each path node.
fn follow_until_branch(
    previous: usize,
    first: usize,
    adjacency: &Adjacency,
    mut visit: impl FnMut(usize),
) -> (usize, usize) {
    let mut prev = previous;
    let mut current = first;
    visit(first);
    let mut length = 1usize;

    while adjacency.degree(current) == 2 && length < adjacency.offsets.len() {
        let Some(candidate) = adjacency
            .row(current)
            .iter()
            .map(|entry| entry.node as usize)
            .find(|&candidate| candidate != prev)
        else {
            break;
        };
        prev = current;
        current = candidate;
        if adjacency.degree(current) == 2 {
            visit(current);
            length += 1;
        }
    }

    (current, length)
}

fn segments_cross(a: Pos2, b: Pos2, c: Pos2, d: Pos2) -> bool {
    fn orient(a: Pos2, b: Pos2, c: Pos2) -> f32 {
        (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
    }
    let ab_c = orient(a, b, c);
    let ab_d = orient(a, b, d);
    let cd_a = orient(c, d, a);
    let cd_b = orient(c, d, b);
    ab_c * ab_d < 0.0 && cd_a * cd_b < 0.0
}

// ── Barnes-Hut repulsion ─────────────────────────────────────────────────────

/// Quadtree node shared with the GPU backends. Nodes are stored breadth
/// first: the root is node 0 and the children of every node are contiguous.
#[derive(Clone, Copy)]
pub(crate) struct QuadNode {
    pub(crate) center: Pos2,
    pub(crate) half: f32,
    pub(crate) charge: f32,
    pub(crate) center_of_charge: Pos2,
    /// Morton-order slot range `first..end` covered by this node.
    pub(crate) first: u32,
    pub(crate) end: u32,
    pub(crate) children: [i32; 4],
}

impl QuadNode {
    fn empty(center: Pos2, half: f32, first: usize, end: usize) -> Self {
        Self {
            center,
            half,
            charge: 0.0,
            center_of_charge: [0.0, 0.0],
            first: first as u32,
            end: end as u32,
            children: [-1; 4],
        }
    }

    fn is_leaf(&self) -> bool {
        self.children == [-1; 4]
    }

    fn contains(&self, point: Pos2) -> bool {
        (point[0] - self.center[0]).abs() <= self.half
            && (point[1] - self.center[1]).abs() <= self.half
    }

    /// Leaf test applied while building.
    fn stops_at(&self, depth: usize) -> bool {
        (self.end - self.first) as usize <= LEAF_CAPACITY
            || depth == MORTON_BITS
            || self.half <= EPSILON
    }

    fn child(&self, quadrant: usize, first: u32, end: u32) -> Self {
        let child_half = self.half * 0.5;
        let child_center = [
            self.center[0]
                + if quadrant & 1 == 0 {
                    -child_half
                } else {
                    child_half
                },
            self.center[1]
                + if quadrant & 2 == 0 {
                    -child_half
                } else {
                    child_half
                },
        ];
        Self::empty(child_center, child_half, first as usize, end as usize)
    }
}

/// A particle in Morton order: `ordered[slot].index` is the node index.
#[derive(Clone, Copy)]
pub(crate) struct MortonPoint {
    pub(crate) code: u64,
    pub(crate) index: u32,
}

/// Quadrant boundaries `[first, q1, q2, q3, end]` of a node's slot range.
type QuadrantSplit = [u32; 5];

#[derive(Default)]
struct BarnesHutTree {
    nodes: Vec<QuadNode>,
    ordered: Vec<MortonPoint>,
    /// Positions permuted into Morton order: `sorted[slot]` is
    /// `positions[ordered[slot].index]`.
    sorted: Vec<Pos2>,
    /// Inverse of `ordered`: the Morton slot of every node index.
    slot_of: Vec<AtomicU32>,
    /// Repulsion per Morton slot before it is gathered back to node order.
    sorted_forces: Vec<Pos2>,
    /// Breadth-first level boundaries into `nodes`.
    level_starts: Vec<usize>,
    /// Per-level scratch: quadrant split and a copy of each node.
    splits: Vec<(QuadrantSplit, QuadNode)>,
    child_offsets: Vec<usize>,
    box_length: f32,
}

impl BarnesHutTree {
    fn rebuild(&mut self, positions: &[Pos2], cancel: &AtomicBool) -> Result<(), &'static str> {
        let count = positions.len();
        // min/max are exact, so any reduction tree gives the same box.
        let (min, max) = positions
            .par_iter()
            .with_min_len(PAR_BLOCK)
            .fold(empty_bounds, include_point)
            .reduce(empty_bounds, merge_bounds);
        let span = (max[0] - min[0]).max(max[1] - min[1]);
        self.box_length = box_length_from_span(span, count);
        let center = [(min[0] + max[0]) * 0.5, (min[1] + max[1]) * 0.5];
        let half = (span * 0.5).max(1.0) * 1.0001;
        let side = 2.0 * half as f64;
        let low = [
            center[0] as f64 - half as f64,
            center[1] as f64 - half as f64,
        ];
        const GRID: f64 = (1u64 << MORTON_BITS) as f64;
        let morton = |point: Pos2| {
            let x = (((point[0] as f64 - low[0]) * GRID / side).floor() as i64)
                .clamp(0, GRID as i64 - 1) as u32;
            let y = (((point[1] as f64 - low[1]) * GRID / side).floor() as i64)
                .clamp(0, GRID as i64 - 1) as u32;
            Self::spread_bits(x) | (Self::spread_bits(y) << 1)
        };
        if self.ordered.len() == count {
            // Positions move little between iterations, so the previous
            // Morton order is nearly sorted and makes a cheap starting point.
            self.ordered
                .par_iter_mut()
                .with_min_len(PAR_BLOCK)
                .for_each(|point| point.code = morton(positions[point.index as usize]));
        } else {
            self.ordered.clear();
            self.ordered.par_extend(
                positions
                    .par_iter()
                    .with_min_len(PAR_BLOCK)
                    .enumerate()
                    .map(|(index, &point)| MortonPoint {
                        code: morton(point),
                        index: index as u32,
                    }),
            );
        }
        check_cancel(cancel)?;
        // (code, index) keys are unique, so the sorted order, and with it the
        // tree, is the same whatever the input order or thread count.
        self.ordered
            .par_sort_unstable_by_key(|point| (point.code, point.index));
        check_cancel(cancel)?;

        self.sorted.resize(count, [0.0; 2]);
        self.sorted
            .par_iter_mut()
            .with_min_len(PAR_BLOCK)
            .zip(self.ordered.par_iter())
            .for_each(|(sorted, point)| *sorted = positions[point.index as usize]);
        if self.slot_of.len() != count {
            self.slot_of = (0..count).map(|_| AtomicU32::new(0)).collect();
        }
        let slot_of = &self.slot_of;
        // `ordered` is a permutation, so every store hits a distinct entry.
        self.ordered
            .par_iter()
            .with_min_len(PAR_BLOCK)
            .enumerate()
            .for_each(|(slot, point)| {
                slot_of[point.index as usize].store(slot as u32, Ordering::Relaxed);
            });
        self.build_nodes(center, half, cancel)
    }

    /// Builds the quadtree level by level. Each node is split exactly as a
    /// depth-first recursion would split it (same ranges, centres, halves and
    /// charge sums), so every node holds bitwise the same data; the storage
    /// order is fixed by the Morton order alone, not by the thread count.
    fn build_nodes(
        &mut self,
        center: Pos2,
        half: f32,
        cancel: &AtomicBool,
    ) -> Result<(), &'static str> {
        let Self {
            nodes,
            ordered,
            sorted,
            level_starts,
            splits,
            child_offsets,
            ..
        } = self;
        let ordered = &ordered[..];
        let sorted = &sorted[..];
        nodes.clear();
        level_starts.clear();
        nodes.push(QuadNode::empty(center, half, 0, ordered.len()));
        level_starts.push(0);

        let mut depth = 0;
        loop {
            check_cancel(cancel)?;
            let start = level_starts[depth];
            let end = nodes.len();
            level_starts.push(end);

            // Every per-level buffer is filled with `par_extend`, which
            // writes indexed results straight into reserved capacity.
            splits.clear();
            splits.par_extend(
                nodes[start..end]
                    .par_iter()
                    .with_min_len(MIN_PAR_ITEMS)
                    .map(|node| (Self::split_node(node, depth, ordered), *node)),
            );
            let splits = &splits[..];
            prefix_offsets_into(child_offsets, end - start, |index| {
                splits[index]
                    .0
                    .windows(2)
                    .filter(|range| range[0] < range[1])
                    .count()
            });
            let child_offsets = &child_offsets[..];
            let child_count = child_offsets[end - start];

            // Create the next level: child `j` belongs to the parent whose
            // child-offset range contains it, at that parent's k-th
            // non-empty quadrant.
            nodes.par_extend(
                (0..child_count)
                    .into_par_iter()
                    .with_min_len(MIN_PAR_ITEMS)
                    .map(|child| {
                        let parent = partition_point(splits.len(), |index| {
                            child_offsets[index + 1] <= child
                        });
                        let (split, node) = &splits[parent];
                        let mut skip = child - child_offsets[parent];
                        let mut quadrant = 0;
                        loop {
                            if split[quadrant] < split[quadrant + 1] {
                                if skip == 0 {
                                    break;
                                }
                                skip -= 1;
                            }
                            quadrant += 1;
                        }
                        node.child(quadrant, split[quadrant], split[quadrant + 1])
                    }),
            );
            let level = &mut nodes[start..end];

            // Link parents to their children and finish leaves.
            level
                .par_iter_mut()
                .with_min_len(MIN_PAR_ITEMS)
                .enumerate()
                .for_each(|(index, node)| {
                    let split = splits[index].0;
                    let mut child = end + child_offsets[index];
                    for quadrant in 0..4 {
                        if split[quadrant] < split[quadrant + 1] {
                            node.children[quadrant] = child as i32;
                            child += 1;
                        }
                    }
                    if node.is_leaf() {
                        let mut sum = [0.0f64; 2];
                        for position in &sorted[node.first as usize..node.end as usize] {
                            sum[0] += position[0] as f64;
                            sum[1] += position[1] as f64;
                        }
                        node.charge = (node.end - node.first) as f32;
                        node.center_of_charge = [
                            (sum[0] / node.charge as f64) as f32,
                            (sum[1] / node.charge as f64) as f32,
                        ];
                    }
                });

            if child_count == 0 {
                break;
            }
            depth += 1;
        }

        // Aggregate charges bottom-up; children always live one level deeper.
        for level_index in (0..depth).rev() {
            check_cancel(cancel)?;
            let start = level_starts[level_index];
            let end = level_starts[level_index + 1];
            let (upper, lower) = nodes.split_at_mut(end);
            upper[start..]
                .par_iter_mut()
                .with_min_len(MIN_PAR_ITEMS)
                .for_each(|node| {
                    if node.is_leaf() {
                        return;
                    }
                    let mut sum = [0.0f64; 2];
                    for child in node.children.into_iter().filter(|&child| child >= 0) {
                        let part = &lower[child as usize - end];
                        node.charge += part.charge;
                        sum[0] += part.center_of_charge[0] as f64 * part.charge as f64;
                        sum[1] += part.center_of_charge[1] as f64 * part.charge as f64;
                    }
                    node.center_of_charge = [
                        (sum[0] / node.charge as f64) as f32,
                        (sum[1] / node.charge as f64) as f32,
                    ];
                });
        }
        Ok(())
    }

    fn split_node(node: &QuadNode, depth: usize, ordered: &[MortonPoint]) -> QuadrantSplit {
        let first = node.first;
        let end = node.end;
        if node.stops_at(depth) {
            return [first; 5];
        }
        let range = &ordered[first as usize..end as usize];
        let shift = 2 * (MORTON_BITS - 1 - depth);
        // Codes inside a node share all higher digits, so this digit is sorted.
        let boundary = |quadrant: u64| {
            first
                + partition_point(range.len(), |index| {
                    (range[index].code >> shift) & 3 < quadrant
                }) as u32
        };
        [first, boundary(1), boundary(2), boundary(3), end]
    }

    fn spread_bits(value: u32) -> u64 {
        let mut bits = value as u64;
        bits = (bits | bits << 16) & 0x0000_ffff_0000_ffff;
        bits = (bits | bits << 8) & 0x00ff_00ff_00ff_00ff;
        bits = (bits | bits << 4) & 0x0f0f_0f0f_0f0f_0f0f;
        bits = (bits | bits << 2) & 0x3333_3333_3333_3333;
        bits = (bits | bits << 1) & 0x5555_5555_5555_5555;
        bits
    }

    /// Evaluates repulsion for every particle. Targets are visited in Morton
    /// order so neighbouring work items traverse the same tree region and
    /// read contiguous sorted positions; results are gathered back to node
    /// order afterwards.
    fn evaluate(&mut self, theta: f32, output: &mut [Pos2], cancel: &AtomicBool) {
        self.sorted_forces.resize(self.sorted.len(), [0.0; 2]);
        let nodes = &self.nodes[..];
        let sorted = &self.sorted[..];
        self.sorted_forces
            .par_iter_mut()
            .with_min_len(64)
            .enumerate()
            .for_each(|(slot, force)| {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                *force = Self::repulsion_from(nodes, sorted, 0, slot, sorted[slot], theta);
            });
        let sorted_forces = &self.sorted_forces[..];
        output
            .par_iter_mut()
            .with_min_len(PAR_BLOCK)
            .zip(self.slot_of.par_iter())
            .for_each(|(force, slot)| {
                *force = sorted_forces[slot.load(Ordering::Relaxed) as usize];
            });
    }

    #[cfg(test)]
    fn repulsion(&self, target: usize, positions: &[Pos2], theta: f32) -> Pos2 {
        let slot = self.slot_of[target].load(Ordering::Relaxed) as usize;
        Self::repulsion_from(&self.nodes, &self.sorted, 0, slot, positions[target], theta)
    }

    fn repulsion_from(
        nodes: &[QuadNode],
        sorted: &[Pos2],
        node_index: usize,
        target_slot: usize,
        target_point: Pos2,
        theta: f32,
    ) -> Pos2 {
        let node = &nodes[node_index];
        if node.charge <= EPSILON {
            return [0.0, 0.0];
        }

        if node.is_leaf() {
            if node.end - node.first <= DIRECT_LEAF_LIMIT {
                let first = node.first as usize;
                let mut force = [0.0, 0.0];
                for (offset, &source) in sorted[first..node.end as usize].iter().enumerate() {
                    if first + offset != target_slot {
                        let pair = repulsive_force(target_point, source, 1.0);
                        force[0] += pair[0];
                        force[1] += pair[1];
                    }
                }
                return force;
            }
            // At maximum depth, many coincident particles can share one code.
            // Avoid quadratic work while excluding the target's own charge.
            let mut charge = node.charge;
            let mut source = node.center_of_charge;
            if node.contains(target_point) {
                charge -= 1.0;
                if charge <= EPSILON {
                    return [0.0, 0.0];
                }
                source = [
                    (source[0] * node.charge - target_point[0]) / charge,
                    (source[1] * node.charge - target_point[1]) / charge,
                ];
            }
            return repulsive_force(target_point, source, charge);
        }

        let dx = target_point[0] - node.center_of_charge[0];
        let dy = target_point[1] - node.center_of_charge[1];
        let dist2 = (dx * dx + dy * dy).max(EPSILON);
        let width = node.half * 2.0;

        if !node.contains(target_point) && width * width < theta * theta * dist2 {
            return repulsive_force(target_point, node.center_of_charge, node.charge);
        }

        let mut force = [0.0, 0.0];
        for child in node.children {
            if child >= 0 {
                let child_force = Self::repulsion_from(
                    nodes,
                    sorted,
                    child as usize,
                    target_slot,
                    target_point,
                    theta,
                );
                force[0] += child_force[0];
                force[1] += child_force[1];
            }
        }
        force
    }
}

fn repulsive_force(target: Pos2, source: Pos2, source_charge: f32) -> Pos2 {
    let dx = target[0] - source[0];
    let dy = target[1] - source[1];
    let dist2 = (dx * dx + dy * dy).max(1.0);
    // Magnitude is 1/d, matching OGDF's f_rep_scalar(d)=1/d.
    [source_charge * dx / dist2, source_charge * dy / dist2]
}

// ── Concurrent union-find ────────────────────────────────────────────────────

/// Parent pointers only ever move to smaller node indices, so concurrent
/// path halving cannot create cycles and every root is its component's
/// smallest node.
fn concurrent_find(parent: &[AtomicU32], mut node: u32) -> u32 {
    loop {
        let up = parent[node as usize].load(Ordering::Acquire);
        if up == node {
            return node;
        }
        let grand = parent[up as usize].load(Ordering::Acquire);
        if grand != up {
            // Losing this race is harmless; another thread moved it higher.
            let _ = parent[node as usize].compare_exchange_weak(
                up,
                grand,
                Ordering::AcqRel,
                Ordering::Relaxed,
            );
        }
        node = grand;
    }
}

fn concurrent_union(parent: &[AtomicU32], a: u32, b: u32) {
    let (mut a, mut b) = (a, b);
    loop {
        a = concurrent_find(parent, a);
        b = concurrent_find(parent, b);
        if a == b {
            return;
        }
        let (low, high) = if a < b { (a, b) } else { (b, a) };
        if parent[high as usize]
            .compare_exchange(high, low, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reused_component_offsets_give_the_same_layout_as_connectivity_discovery() {
        let cancel = AtomicBool::new(false);
        let from = [1, 0, 2, 0, 3, 5, 6, 6];
        let to = [2, 1, 0, 2, 4, 4, 5, 3];
        let lengths = [2.0, 3.0, 4.0, 3.0, 7.0, 4.0, 3.0, 6.0];
        let mut discovered = [[0.0; 2]; 7];
        let mut grouped = discovered;
        initial_layout_cancellable_with_gpu(
            layout_edges(&from, &to, &lengths).unwrap(),
            None,
            &mut discovered,
            &cancel,
            None,
        )
        .unwrap();
        initial_layout_cancellable_with_gpu(
            layout_edges(&from, &to, &lengths).unwrap(),
            Some(&[0, 3, 7]),
            &mut grouped,
            &cancel,
            None,
        )
        .unwrap();
        assert_eq!(grouped, discovered);
    }

    fn run(node_count: usize, edges: &[(u32, u32)]) -> Vec<Pos2> {
        let from: Vec<_> = edges.iter().map(|edge| edge.0).collect();
        let to: Vec<_> = edges.iter().map(|edge| edge.1).collect();
        let lengths = vec![100.0; edges.len()];
        let initial: Vec<Pos2> = (0..node_count)
            .map(|index| [index as f32 * 100.0, 0.0])
            .collect();
        let mut output = vec![[0.0; 2]; node_count];
        initial_layout(node_count, &from, &to, &lengths, &initial, &mut output).unwrap();
        output
    }

    fn path_level(node_count: u32) -> Level {
        Level::new(
            node_count as usize,
            (1..node_count)
                .map(|node| Edge {
                    a: node - 1,
                    b: node,
                    desired: 100.0,
                })
                .collect(),
            vec![1; node_count as usize],
        )
    }

    /// Branched assembly-like graph: chains, bubbles, cross links, duplicate
    /// and reversed edges, self loops and several components of mixed sizes.
    fn assembly_like_graph(node_count: u32) -> (Vec<u32>, Vec<u32>, Vec<f32>) {
        let mut from = Vec::new();
        let mut to = Vec::new();
        let mut lengths = Vec::new();
        let mut push = |a: u32, b: u32, length: f32| {
            from.push(a);
            to.push(b);
            lengths.push(length);
        };
        let main = node_count - node_count / 10;
        for node in 1..main {
            push(
                node - 1,
                node,
                20.0 + (splitmix64(node as u64) % 400) as f32,
            );
        }
        for node in (0..main.saturating_sub(40)).step_by(13) {
            let jump = 2 + (splitmix64(node as u64 ^ 7) % 30) as u32;
            push(node, node + jump, 50.0 + (node % 7) as f32 * 30.0);
        }
        for node in (5..main).step_by(97) {
            push(node, node - 1, 75.0);
            push(node, node, 10.0);
        }
        // Small detached components, plus singletons between them.
        let mut node = main;
        while node + 1 < node_count {
            let size = 2 + (splitmix64(node as u64) % 6) as u32;
            let last = (node + size).min(node_count);
            for next in node + 1..last {
                push(next - 1, next, 40.0);
            }
            node = last + 1;
        }
        (from, to, lengths)
    }

    fn layout_in_pool(
        threads: usize,
        node_count: usize,
        from: &[u32],
        to: &[u32],
        lengths: &[f32],
    ) -> Vec<Pos2> {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .unwrap();
        pool.install(|| {
            let initial = vec![[0.0; 2]; node_count];
            let mut output = vec![[0.0; 2]; node_count];
            initial_layout(node_count, from, to, lengths, &initial, &mut output).unwrap();
            output
        })
    }

    #[test]
    fn parallel_edges_are_averaged_and_loops_removed() {
        let edges = simplify_edges(
            3,
            &[0, 1, 0, 2],
            &[1, 0, 1, 2],
            &[10.0, 30.0, 20.0, 50.0],
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!((edges[0].a, edges[0].b), (0, 1));
        assert!((edges[0].desired - 20.0).abs() < 0.001);
    }

    #[test]
    fn simplified_edges_match_sequential_merge() {
        let (from, to, lengths) = assembly_like_graph(5_000);
        let edges = simplify_edges(5_000, &from, &to, &lengths, &AtomicBool::new(false)).unwrap();

        let mut merged: std::collections::BTreeMap<(u32, u32), (f64, u32)> =
            std::collections::BTreeMap::new();
        for ((&a, &b), &length) in from.iter().zip(&to).zip(&lengths) {
            if a != b {
                let entry = merged.entry((a.min(b), a.max(b))).or_insert((0.0, 0));
                entry.0 += length.max(1.0) as f64;
                entry.1 += 1;
            }
        }
        assert_eq!(edges.len(), merged.len());
        for (edge, (&(a, b), &(sum, count))) in edges.iter().zip(&merged) {
            assert_eq!((edge.a, edge.b), (a, b));
            assert_eq!(
                edge.desired.to_bits(),
                ((sum / count as f64) as f32).to_bits()
            );
        }
    }

    #[test]
    fn adjacency_rows_follow_edge_order() {
        let (from, to, lengths) = assembly_like_graph(3_000);
        let edges = simplify_edges(3_000, &from, &to, &lengths, &AtomicBool::new(false)).unwrap();
        let adjacency = Adjacency::build(3_000, &edges);

        let mut expected = vec![Vec::new(); 3_000];
        for edge in &edges {
            expected[edge.a as usize].push(Incident {
                node: edge.b,
                desired: edge.desired,
            });
            expected[edge.b as usize].push(Incident {
                node: edge.a,
                desired: edge.desired,
            });
        }
        for (node, row) in expected.iter().enumerate() {
            assert_eq!(adjacency.row(node), row.as_slice());
        }
    }

    #[test]
    fn components_are_numbered_by_smallest_node() {
        let edge = |a, b| Edge { a, b, desired: 1.0 };
        let edges = vec![edge(0, 4), edge(1, 2), edge(2, 5), edge(4, 6)];
        let components = split_components(8, edges, &AtomicBool::new(false)).unwrap();
        let nodes: Vec<Vec<usize>> = components
            .iter()
            .map(|component| component.global_nodes.clone())
            .collect();
        assert_eq!(nodes, vec![vec![0, 4, 6], vec![1, 2, 5], vec![3], vec![7]]);
        let local: Vec<(u32, u32)> = components[1]
            .edges
            .iter()
            .map(|edge| (edge.a, edge.b))
            .collect();
        assert_eq!(local, vec![(0, 1), (1, 2)]);
    }

    #[test]
    fn layout_is_bitwise_identical_across_thread_counts() {
        let node_count = 60_000;
        let (from, to, lengths) = assembly_like_graph(node_count as u32);
        let serial = layout_in_pool(1, node_count, &from, &to, &lengths);
        assert!(serial.iter().flatten().all(|value| value.is_finite()));
        for threads in [3, 8] {
            let parallel = layout_in_pool(threads, node_count, &from, &to, &lengths);
            assert!(
                serial.iter().zip(&parallel).all(|(a, b)| {
                    a[0].to_bits() == b[0].to_bits() && a[1].to_bits() == b[1].to_bits()
                }),
                "layout differs between 1 and {threads} threads"
            );
        }
    }

    #[test]
    fn path_is_finite_and_deterministic() {
        let edges: Vec<_> = (1..200).map(|node| (node - 1, node)).collect();
        let first = run(200, &edges);
        let second = run(200, &edges);
        assert_eq!(first, second);
        assert!(first.iter().flatten().all(|value| value.is_finite()));
    }

    #[test]
    fn branched_graph_spreads_in_two_dimensions() {
        let mut edges: Vec<(u32, u32)> = (1..1000).map(|node| (node - 1, node)).collect();
        edges.extend((0..997).step_by(17).map(|node| (node, node + 3)));
        let output = run(1000, &edges);

        let min_x = output.iter().map(|p| p[0]).fold(f32::INFINITY, f32::min);
        let max_x = output
            .iter()
            .map(|p| p[0])
            .fold(f32::NEG_INFINITY, f32::max);
        let min_y = output.iter().map(|p| p[1]).fold(f32::INFINITY, f32::min);
        let max_y = output
            .iter()
            .map(|p| p[1])
            .fold(f32::NEG_INFINITY, f32::max);

        assert!(max_x - min_x > 10.0);
        assert!(max_y - min_y > 10.0);
    }

    #[test]
    fn solar_coarse_edges_include_distance_to_suns() {
        let level = path_level(8);
        let (coarse, _) = solar_coarsen(&level, 0, &AtomicBool::new(false)).unwrap();
        assert!(coarse.node_count < level.node_count);
        assert!(coarse.edges.iter().all(|edge| edge.desired >= 100.0));
    }

    #[test]
    fn solar_systems_cover_every_node() {
        let (from, to, lengths) = assembly_like_graph(4_000);
        let edges = simplify_edges(4_000, &from, &to, &lengths, &AtomicBool::new(false)).unwrap();
        let components = split_components(4_000, edges, &AtomicBool::new(false)).unwrap();
        let main = &components[0];
        let level = Level::new(
            main.global_nodes.len(),
            main.edges.clone(),
            vec![1; main.global_nodes.len()],
        );
        let (coarse, prolongation) = solar_coarsen(&level, 3, &AtomicBool::new(false)).unwrap();
        assert_eq!(
            prolongation.is_sun.iter().filter(|&&sun| sun).count(),
            coarse.node_count
        );
        for node in 0..level.node_count {
            assert!((prolongation.parent[node] as usize) < coarse.node_count);
            let sun_distance = prolongation.distance_to_sun[node];
            if prolongation.is_sun[node] {
                assert_eq!(sun_distance, 0.0);
            } else {
                assert!(sun_distance > 0.0 && sun_distance.is_finite());
            }
        }
        assert_eq!(
            coarse
                .hierarchy_mass
                .iter()
                .map(|&mass| mass as usize)
                .sum::<usize>(),
            level.node_count
        );
    }

    #[test]
    fn disconnected_components_are_solved_independently() {
        let output = run(6, &[(0, 1), (1, 2), (3, 4), (4, 5)]);
        assert!(output.iter().flatten().all(|value| value.is_finite()));
    }

    #[test]
    fn cancellation_interrupts_force_iterations() {
        let level = path_level(20_000);
        let mut positions = deterministic_random_seed(level.node_count, 100.0, 17);
        let cancel = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(2));
                cancel.store(true, Ordering::Relaxed);
            });
            assert_eq!(
                run_force_iterations(&level, &mut positions, 10_000, ForcePhase::Normal, &cancel),
                Err("Layout cancelled")
            );
        });
        assert!(positions.iter().flatten().all(|v| v.is_finite()));
    }

    #[test]
    fn exact_repulsion_pushes_apart() {
        let force = repulsive_force([10.0, 0.0], [0.0, 0.0], 1.0);
        assert!(force[0] > 0.0);
        assert!(force[1].abs() < EPSILON);
    }

    #[test]
    fn parallel_tree_matches_serial_repulsion() {
        let positions = deterministic_random_seed(100_001, 100.0, 123);
        let cancel = AtomicBool::new(false);
        let evaluate = |threads: usize| {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap();
            pool.install(|| {
                let mut tree = BarnesHutTree::default();
                tree.rebuild(&positions, &cancel).unwrap();
                let mut forces = vec![[0.0; 2]; positions.len()];
                tree.evaluate(THETA, &mut forces, &cancel);
                (tree, forces)
            })
        };
        let (serial, serial_forces) = evaluate(1);
        let (parallel, parallel_forces) = evaluate(4);
        assert_eq!(serial.nodes.len(), parallel.nodes.len());
        assert_eq!(serial_forces, parallel_forces);
        for target in (0..positions.len()).step_by(1000) {
            assert_eq!(
                serial.repulsion(target, &positions, THETA),
                parallel_forces[target]
            );
        }
    }

    /// The former sequential depth-first tree build, kept as a reference for
    /// the breadth-first parallel build.
    #[allow(clippy::too_many_arguments)]
    fn reference_build(
        nodes: &mut Vec<QuadNode>,
        ordered: &[MortonPoint],
        positions: &[Pos2],
        first: usize,
        end: usize,
        depth: usize,
        center: Pos2,
        half: f32,
    ) -> i32 {
        let node_index = nodes.len();
        let mut node = QuadNode::empty(center, half, first, end);
        nodes.push(node);
        if node.stops_at(depth) {
            let mut sum = [0.0f64; 2];
            for point in &ordered[first..end] {
                let position = positions[point.index as usize];
                sum[0] += position[0] as f64;
                sum[1] += position[1] as f64;
            }
            node.charge = (end - first) as f32;
            node.center_of_charge = [
                (sum[0] / node.charge as f64) as f32,
                (sum[1] / node.charge as f64) as f32,
            ];
        } else {
            let mut cursor = first;
            for quadrant in 0..4 {
                let start = cursor;
                while cursor < end
                    && ((ordered[cursor].code >> (2 * (MORTON_BITS - 1 - depth))) & 3)
                        == quadrant as u64
                {
                    cursor += 1;
                }
                if start == cursor {
                    continue;
                }
                let child = node.child(quadrant, start as u32, cursor as u32);
                node.children[quadrant] = reference_build(
                    nodes,
                    ordered,
                    positions,
                    start,
                    cursor,
                    depth + 1,
                    child.center,
                    child.half,
                );
            }
            let mut sum = [0.0f64; 2];
            for child in node.children.into_iter().filter(|&child| child >= 0) {
                let part = nodes[child as usize];
                node.charge += part.charge;
                sum[0] += part.center_of_charge[0] as f64 * part.charge as f64;
                sum[1] += part.center_of_charge[1] as f64 * part.charge as f64;
            }
            node.center_of_charge = [
                (sum[0] / node.charge as f64) as f32,
                (sum[1] / node.charge as f64) as f32,
            ];
        }
        nodes[node_index] = node;
        node_index as i32
    }

    fn assert_same_subtree(left: &[QuadNode], a: usize, right: &[QuadNode], b: usize) {
        let (x, y) = (left[a], right[b]);
        assert_eq!((x.first, x.end), (y.first, y.end));
        assert_eq!(x.half.to_bits(), y.half.to_bits());
        assert_eq!(x.charge.to_bits(), y.charge.to_bits());
        for axis in 0..2 {
            assert_eq!(x.center[axis].to_bits(), y.center[axis].to_bits());
            assert_eq!(
                x.center_of_charge[axis].to_bits(),
                y.center_of_charge[axis].to_bits()
            );
        }
        for quadrant in 0..4 {
            assert_eq!(x.children[quadrant] >= 0, y.children[quadrant] >= 0);
            if x.children[quadrant] >= 0 {
                assert_same_subtree(
                    left,
                    x.children[quadrant] as usize,
                    right,
                    y.children[quadrant] as usize,
                );
            }
        }
    }

    #[test]
    fn breadth_first_tree_matches_depth_first_reference() {
        let mut positions = deterministic_random_seed(20_000, 100.0, 5);
        // Clusters and exact duplicates exercise deep and depth-capped nodes.
        for (index, position) in positions.iter_mut().enumerate().take(2_000) {
            *position = [3.0 + (index % 7) as f32 * 1.0e-4, -2.0];
        }
        let mut tree = BarnesHutTree::default();
        tree.rebuild(&positions, &AtomicBool::new(false)).unwrap();
        let root = tree.nodes[0];
        let mut reference = Vec::new();
        reference_build(
            &mut reference,
            &tree.ordered,
            &positions,
            0,
            positions.len(),
            0,
            root.center,
            root.half,
        );
        assert_eq!(reference.len(), tree.nodes.len());
        assert_same_subtree(&reference, 0, &tree.nodes, 0);
        for node in &tree.nodes {
            let children: Vec<i32> = node.children.into_iter().filter(|&c| c >= 0).collect();
            assert!(children.windows(2).all(|pair| pair[1] == pair[0] + 1));
        }
    }

    #[test]
    fn morton_tree_matches_direct_repulsion_without_approximation() {
        let mut positions = deterministic_random_seed(513, 100.0, 91);
        positions[17] = positions[18];
        let mut tree = BarnesHutTree::default();
        tree.rebuild(&positions, &AtomicBool::new(false)).unwrap();
        assert_eq!(tree.nodes[0].charge, positions.len() as f32);
        assert!(
            tree.ordered
                .windows(2)
                .all(|pair| { (pair[0].code, pair[0].index) <= (pair[1].code, pair[1].index) })
        );
        for target in (0..positions.len()).step_by(11) {
            let mut direct = [0.0, 0.0];
            for source in 0..positions.len() {
                if source != target {
                    let force = repulsive_force(positions[target], positions[source], 1.0);
                    direct[0] += force[0];
                    direct[1] += force[1];
                }
            }
            let tree_force = tree.repulsion(target, &positions, 0.0);
            for axis in 0..2 {
                let tolerance = 0.0005 * direct[axis].abs().max(1.0);
                assert!((tree_force[axis] - direct[axis]).abs() < tolerance);
            }
        }
    }

    #[test]
    fn morton_tree_handles_many_coincident_particles() {
        let positions = vec![[17.0, -9.0]; 10_000];
        let mut tree = BarnesHutTree::default();
        tree.rebuild(&positions, &AtomicBool::new(false)).unwrap();
        assert!(tree.nodes.len() <= MORTON_BITS + 1);
        assert_eq!(tree.nodes[0].charge, 10_000.0);
        assert_eq!(tree.repulsion(0, &positions, THETA), [0.0, 0.0]);
    }

    #[cfg(feature = "gpu")]
    #[test]
    fn gpu_repulsion_agrees_with_cpu_on_small_tree() {
        let mut positions = deterministic_random_seed(513, 100.0, 91);
        positions[17] = positions[18];
        let mut tree = BarnesHutTree::default();
        tree.rebuild(&positions, &AtomicBool::new(false)).unwrap();
        let Ok(gpu) = crate::gpu_layout::GpuRepulsion::new() else {
            eprintln!("skipping GPU test: no working compute adapter");
            return;
        };
        let mut forces = vec![[0.0; 2]; positions.len()];
        gpu.evaluate(&tree.nodes, &tree.ordered, &positions, THETA, &mut forces)
            .unwrap();
        for (target, gpu_force) in forces.iter().enumerate() {
            let cpu = tree.repulsion(target, &positions, THETA);
            for axis in 0..2 {
                let tolerance = 0.002 * cpu[axis].abs().max(1.0);
                assert!(
                    (gpu_force[axis] - cpu[axis]).abs() <= tolerance,
                    "target={target} axis={axis} gpu={} cpu={}",
                    gpu_force[axis],
                    cpu[axis]
                );
            }
        }
    }

    #[cfg(feature = "gpu")]
    #[test]
    fn gpu_backend_solves_small_connected_graph() {
        let count = 256;
        let from: Vec<u32> = (0..count - 1).collect();
        let to: Vec<u32> = (1..count).collect();
        let lengths = vec![100.0; from.len()];
        let mut output = vec![[0.0; 2]; count as usize];
        let Ok(gpu) = crate::gpu_layout::GpuRepulsion::new() else {
            eprintln!("skipping GPU test: no working compute adapter");
            return;
        };
        initial_layout_cancellable_with_gpu(
            layout_edges(&from, &to, &lengths).unwrap(),
            None,
            &mut output,
            &AtomicBool::new(false),
            Some(&gpu),
        )
        .unwrap();
        assert!(
            output
                .iter()
                .flatten()
                .all(|coordinate| coordinate.is_finite())
        );
        assert!(output[0] != output[count as usize - 1]);
    }
}
