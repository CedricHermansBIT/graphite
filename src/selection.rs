//! Selection: tracks which nodes and edges are selected.
//!
//! `nodes` and `edges` stay public for read access (the renderer tests
//! membership every frame). Mutate them through the methods below so the
//! revision counter advances; UI summaries are cached against it.

use egui::{Pos2, Rect, Vec2};
use std::collections::HashSet;

use crate::gfa::GfaGraph;
use crate::graph::ViewGraph;
use crate::layout::Layout;

#[derive(Default, Clone)]
pub struct Selection {
    pub nodes: HashSet<usize>,
    pub edges: HashSet<(usize, usize)>,
    /// In-progress rubber-band selection.
    #[allow(dead_code)]
    pub drag_start: Option<Pos2>,
    /// Advances on every mutation made through a method.
    revision: u64,
}

impl Selection {
    /// Monotonic counter that changes whenever the selection changes.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    fn bump(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn clear(&mut self) {
        self.nodes.clear();
        self.edges.clear();
        self.bump();
    }

    #[allow(dead_code)]
    pub fn toggle_node(&mut self, idx: usize) {
        if !self.nodes.remove(&idx) {
            self.nodes.insert(idx);
        }
        self.bump();
    }

    pub fn select_node(&mut self, idx: usize, add: bool) {
        if !add {
            self.clear();
        }
        self.nodes.insert(idx);
        self.bump();
    }

    /// Replace the node selection with `nodes`.
    pub fn set_nodes(&mut self, nodes: impl IntoIterator<Item = usize>) {
        self.clear();
        self.nodes.extend(nodes);
    }

    /// Add `nodes` to the current selection.
    pub fn extend_nodes(&mut self, nodes: impl IntoIterator<Item = usize>) {
        self.nodes.extend(nodes);
        self.bump();
    }

    /// Add `edges` (as `(from, to)` node pairs) to the current selection.
    pub fn extend_edges(&mut self, edges: impl IntoIterator<Item = (usize, usize)>) {
        self.edges.extend(edges);
        self.bump();
    }

    /// Select every node index below `node_count`.
    pub fn select_all(&mut self, node_count: usize) {
        self.set_nodes(0..node_count);
    }

    /// Select exactly the node indices below `node_count` that were not selected.
    pub fn invert(&mut self, node_count: usize) {
        let old = std::mem::take(&mut self.nodes);
        self.set_nodes((0..node_count).filter(|index| !old.contains(index)));
    }

    /// Select all nodes within a screen rectangle.
    #[allow(clippy::too_many_arguments)]
    pub fn rubber_band_select(
        &mut self,
        rect: Rect,
        graph: &ViewGraph,
        layout: &Layout,
        zoom: f32,
        pan: Vec2,
        viewport_center: Pos2,
        add: bool,
    ) {
        if !add {
            self.clear();
        }
        let num_nodes = layout.num_nodes().min(graph.nodes.len());
        for ni in 0..num_nodes {
            // Calculate the screen position using the node's segment center
            let c = layout.center(ni);
            let sp = Pos2::new(
                c[0] * zoom + pan.x + viewport_center.x,
                c[1] * zoom + pan.y + viewport_center.y,
            );
            if rect.contains(sp) {
                self.nodes.insert(ni);
            }
        }
        self.bump();
    }

    /// Select all nodes in the same connected component as `start`.
    pub fn select_component(&mut self, start: usize, graph: &ViewGraph, add: bool) {
        if !add {
            self.clear();
        }
        if let Some(component) = graph
            .components
            .iter()
            .find(|component| component.nodes.contains(&start))
        {
            self.nodes.extend(component.nodes.iter().copied());
        }
        self.bump();
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    #[allow(dead_code)]
    pub fn total_length(&self, graph: &ViewGraph) -> usize {
        self.nodes.iter().map(|&ni| graph.nodes[ni].length).sum()
    }
}

/// Aggregate facts about the selection shown in panels and menus.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SelectionSummary {
    pub node_count: usize,
    pub total_length: usize,
    /// Minimum, mean and maximum depth over selected segments with a depth.
    pub depth: Option<(f64, f64, f64)>,
    /// Selected segments with an embedded nucleotide sequence.
    pub sequence_count: usize,
}

impl SelectionSummary {
    pub fn compute(selection: &Selection, gfa: &GfaGraph, view: &ViewGraph) -> Self {
        let mut summary = Self::default();
        let mut depth_sum = 0.0;
        let mut depth_count = 0usize;
        let mut depth_min = f64::INFINITY;
        let mut depth_max = f64::NEG_INFINITY;
        for node in selection
            .nodes
            .iter()
            .filter_map(|&index| view.nodes.get(index))
        {
            summary.node_count += 1;
            summary.total_length += node.length;
            let segment = gfa.segments.get(node.seg_idx);
            if let Some(depth) = segment.and_then(|segment| segment.depth)
                && depth.is_finite()
            {
                depth_sum += depth;
                depth_count += 1;
                depth_min = depth_min.min(depth);
                depth_max = depth_max.max(depth);
            }
            if segment.is_some_and(|segment| !segment.seq_range.is_empty()) {
                summary.sequence_count += 1;
            }
        }
        if depth_count > 0 {
            summary.depth = Some((depth_min, depth_sum / depth_count as f64, depth_max));
        }
        summary
    }
}

/// Recomputes [`SelectionSummary`] only when the selection or graph changes,
/// so large selections do not cost a full scan every frame.
#[derive(Default)]
pub struct SelectionSummaryCache {
    key: Option<SummaryKey>,
    summary: SelectionSummary,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SummaryKey {
    revision: u64,
    /// Catches direct field mutations that bypassed the revision counter.
    selected: usize,
    view_nodes: usize,
    view_ptr: usize,
    gfa_segments: usize,
}

impl SelectionSummaryCache {
    pub fn get(
        &mut self,
        selection: &Selection,
        gfa: &GfaGraph,
        view: &ViewGraph,
    ) -> SelectionSummary {
        let key = SummaryKey {
            revision: selection.revision(),
            selected: selection.nodes.len(),
            view_nodes: view.nodes.len(),
            view_ptr: view.nodes.as_ptr() as usize,
            gfa_segments: gfa.segments.len(),
        };
        if self.key != Some(key) {
            self.summary = SelectionSummary::compute(selection, gfa, view);
            self.key = Some(key);
        }
        self.summary
    }

    #[cfg(test)]
    pub fn is_cached_for(&self, selection: &Selection) -> bool {
        self.key
            .is_some_and(|key| key.revision == selection.revision())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_mutation_advances_the_revision() {
        let mut selection = Selection::default();
        let mut last = selection.revision();
        let mut check = |selection: &Selection| {
            assert_ne!(selection.revision(), last);
            last = selection.revision();
        };
        selection.select_node(3, false);
        check(&selection);
        selection.select_node(4, true);
        check(&selection);
        selection.toggle_node(4);
        check(&selection);
        selection.extend_nodes([7, 8]);
        check(&selection);
        selection.set_nodes([1]);
        check(&selection);
        selection.select_all(5);
        check(&selection);
        assert_eq!(selection.node_count(), 5);
        selection.invert(7);
        check(&selection);
        assert_eq!(
            selection
                .nodes
                .iter()
                .copied()
                .collect::<std::collections::BTreeSet<_>>(),
            [5, 6].into_iter().collect()
        );
        selection.clear();
        check(&selection);
    }
}
