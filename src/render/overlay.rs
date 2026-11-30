//! Cached geometry for GFA path, walk and containment overlays.
//!
//! Resolving steps to view nodes needs a hash lookup per step, so the
//! resolved topology is cached per selected overlay. Steps are grouped in
//! chunks with world-space bounds, refreshed whenever layout geometry changes,
//! so a frame only visits chunks that intersect the viewport.

use egui::{Color32, Pos2};

use super::spatial::{Bounds, EMPTY_BOUNDS, intersects, union};
use crate::gfa::{GfaGraph, PathConnection, Strand};
use crate::graph::ViewGraph;
use crate::layout::Layout;

const CHUNK: usize = 64;

#[derive(Clone, Copy)]
pub(crate) struct Step {
    pub(crate) node: u32,
    pub(crate) reverse: bool,
    /// The connection to the next step is a GFA2/jump (drawn dashed).
    pub(crate) jump_next: bool,
    /// One or more steps before this one are filtered out of the view.
    pub(crate) gap_before: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct Containment {
    pub(crate) container: u32,
    pub(crate) fraction: f32,
    pub(crate) contained: u32,
    pub(crate) strand: Strand,
}

#[derive(Default)]
pub(crate) struct Track {
    pub(crate) steps: Vec<Step>,
    pub(crate) chunks: Vec<Bounds>,
}

#[derive(Default)]
pub(crate) struct OverlayCache {
    key: Option<(Option<usize>, Option<usize>, bool)>,
    geometry_generation: Option<u64>,
    pub(crate) path: Track,
    pub(crate) walk: Track,
    pub(crate) containments: Vec<Containment>,
}

fn resolve<I>(graph: &ViewGraph, layout: &Layout, steps: I) -> Vec<Step>
where
    I: Iterator<Item = (usize, Strand, bool)>,
{
    let mut resolved = Vec::new();
    let mut gap = false;
    for (segment, strand, jump_next) in steps {
        match graph.seg_to_node.get(&segment) {
            Some(&node) if node < layout.num_nodes() => {
                resolved.push(Step {
                    node: node as u32,
                    reverse: strand == Strand::Reverse,
                    jump_next,
                    gap_before: gap,
                });
                gap = false;
            }
            _ => gap = true,
        }
    }
    resolved
}

fn points_bounds(points: &[[f32; 2]]) -> Bounds {
    points.iter().fold(EMPTY_BOUNDS, |acc, p| {
        [
            acc[0].min(p[0]),
            acc[1].min(p[1]),
            acc[2].max(p[0]),
            acc[3].max(p[1]),
        ]
    })
}

pub(crate) fn entry(layout: &Layout, step: Step) -> [f32; 2] {
    if step.reverse {
        layout.end(step.node as usize)
    } else {
        layout.start(step.node as usize)
    }
}

impl Track {
    fn refresh_chunks(&mut self, layout: &Layout) {
        self.chunks.clear();
        for (index, chunk) in self.steps.chunks(CHUNK).enumerate() {
            let mut bounds = chunk.iter().fold(EMPTY_BOUNDS, |acc, step| {
                union(acc, points_bounds(layout.pts(step.node as usize)))
            });
            // Include the connector into the first step of the next chunk.
            if let Some(&next) = self.steps.get((index + 1) * CHUNK) {
                let point = entry(layout, next);
                bounds = union(bounds, [point[0], point[1], point[0], point[1]]);
            }
            self.chunks.push(bounds);
        }
    }

    /// Indices of steps in chunks intersecting `view`, in order.
    pub(crate) fn visible_ranges(
        &self,
        view: &Bounds,
    ) -> impl Iterator<Item = std::ops::Range<usize>> + '_ {
        let view = *view;
        self.chunks
            .iter()
            .enumerate()
            .filter(move |(_, bounds)| intersects(bounds, &view))
            .map(|(index, _)| index * CHUNK..((index + 1) * CHUNK).min(self.steps.len()))
    }
}

impl OverlayCache {
    /// Resolve the selected overlays (once per selection) and refresh chunk
    /// bounds when the layout geometry generation changes.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn update(
        &mut self,
        gfa: &GfaGraph,
        graph: &ViewGraph,
        layout: &Layout,
        selected_path: Option<usize>,
        selected_walk: Option<usize>,
        show_containments: bool,
        generation: u64,
    ) {
        let key = (selected_path, selected_walk, show_containments);
        let resolved = self.key != Some(key);
        if resolved {
            self.key = Some(key);
            self.path.steps = selected_path
                .and_then(|index| gfa.paths.get(index))
                .map(|path| {
                    resolve(
                        graph,
                        layout,
                        gfa.path_steps(path).iter().map(|step| {
                            (
                                step.segment,
                                step.strand,
                                matches!(step.connection_to_next, Some(PathConnection::Jump)),
                            )
                        }),
                    )
                })
                .unwrap_or_default();
            self.walk.steps = selected_walk
                .and_then(|index| gfa.walks.get(index))
                .map(|walk| {
                    resolve(
                        graph,
                        layout,
                        gfa.walk_steps(walk)
                            .iter()
                            .map(|step| (step.segment, step.strand, false)),
                    )
                })
                .unwrap_or_default();
            self.containments.clear();
            if show_containments {
                for containment in &gfa.containments {
                    let (Some(&container), Some(&contained)) = (
                        graph.seg_to_node.get(&containment.container),
                        graph.seg_to_node.get(&containment.contained),
                    ) else {
                        continue;
                    };
                    if container >= layout.num_nodes() || contained >= layout.num_nodes() {
                        continue;
                    }
                    let container_len = gfa
                        .segments
                        .get(containment.container)
                        .map_or(1, |segment| segment.length.max(1));
                    // GFA1 defines C.Pos on the container in its forward
                    // sequence orientation, before ContainerOrient is applied.
                    self.containments.push(Containment {
                        container: container as u32,
                        fraction: (containment.position as f32 / container_len as f32)
                            .clamp(0.0, 1.0),
                        contained: contained as u32,
                        strand: containment.contained_strand,
                    });
                }
            }
        }
        if resolved || self.geometry_generation != Some(generation) {
            self.geometry_generation = Some(generation);
            self.path.refresh_chunks(layout);
            self.walk.refresh_chunks(layout);
        }
    }
}

pub(crate) const PATH_COLOR: Color32 = Color32::from_rgb(245, 170, 55);
pub(crate) const WALK_COLOR: Color32 = Color32::from_rgb(65, 205, 220);
pub(crate) const CONTAINMENT_COLOR: Color32 = Color32::from_rgb(190, 125, 235);

/// Screen-space points of a step in traversal order.
pub(crate) fn step_points(
    layout: &Layout,
    step: Step,
    to_screen: impl Fn([f32; 2]) -> Pos2,
    out: &mut Vec<Pos2>,
) {
    let points = layout.pts(step.node as usize);
    if step.reverse {
        out.extend(points.iter().rev().map(|&p| to_screen(p)));
    } else {
        out.extend(points.iter().map(|&p| to_screen(p)));
    }
}
