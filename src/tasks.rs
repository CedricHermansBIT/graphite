//! Cancellable preparation, keeping parsing and layout off the UI thread.

use crate::{
    export::AssemblyStats,
    filter::FilterParams,
    gfa::GfaGraph,
    graph::ViewGraph,
    layout::{Layout, LayoutBackend, LayoutCache, LayoutParams, LayoutRunner, ReuseReport},
    render::RenderCache,
    session::Session,
};
use anyhow::{Result, ensure};
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU8, Ordering},
};
use std::time::Duration;

pub enum LoadRequest {
    File(PathBuf),
    Session(PathBuf),
    Rebuild {
        gfa: Arc<GfaGraph>,
        source: PathBuf,
        /// The view being replaced; its geometry is reused where possible.
        previous: Option<RebuildBasis>,
    },
}

/// What a filter rebuild starts from, so unchanged components keep their
/// positions instead of being laid out from scratch.
pub struct RebuildBasis {
    pub view: Arc<ViewGraph>,
    pub layout: Arc<Layout>,
    /// Geometry remembered from earlier rebuilds (segments filtered out now).
    pub cache: Option<Arc<LayoutCache>>,
}

pub struct PreparedGraph {
    pub filter: FilterParams,
    pub source: PathBuf,
    pub gfa: Arc<GfaGraph>,
    pub stats: AssemblyStats,
    pub view: Arc<ViewGraph>,
    pub runner: Option<LayoutRunner>,
    pub snapshot: Layout,
    pub render_cache: RenderCache,
    pub session: Option<Session>,
    /// Geometry to hand to the next rebuild (rebuilds only).
    pub layout_cache: Option<Arc<LayoutCache>>,
    /// How much geometry a rebuild reused (rebuilds only).
    pub reuse: Option<ReuseReport>,
}

pub struct LoadJob {
    handle: Option<std::thread::JoinHandle<Result<PreparedGraph>>>,
    cancel: Arc<AtomicBool>,
    stage: Arc<AtomicU8>,
    rebuild: bool,
}

impl LoadJob {
    pub fn spawn(
        request: LoadRequest,
        filter: FilterParams,
        backend: LayoutBackend,
        interval: Duration,
        strict: bool,
    ) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        let stage = Arc::new(AtomicU8::new(0));
        let rebuild = matches!(&request, LoadRequest::Rebuild { .. });
        let worker_cancel = cancel.clone();
        let worker_stage = stage.clone();
        let handle = std::thread::spawn(move || {
            let cancel = &worker_cancel;
            let stage = &worker_stage;
            let check = || -> Result<()> {
                ensure!(!cancel.load(Ordering::Relaxed), "Loading cancelled");
                Ok(())
            };
            let strict = strict && !matches!(&request, LoadRequest::Rebuild { .. });
            let (gfa, source, session, previous) = match request {
                LoadRequest::File(path) => {
                    let source = path.canonicalize()?;
                    let gfa = Arc::new(crate::gfa::parse_gfa_with_control(&source, cancel)?);
                    (gfa, source, None, None)
                }
                LoadRequest::Session(path) => {
                    let session = Session::read(&path)?;
                    let source = session.source.canonicalize()?;
                    let gfa = Arc::new(crate::gfa::parse_gfa_with_control(&source, cancel)?);
                    (gfa, source, Some(session), None)
                }
                LoadRequest::Rebuild {
                    gfa,
                    source,
                    previous,
                } => (gfa, source, None, previous),
            };
            check()?;
            ensure!(
                !strict || gfa.diagnostics.is_empty(),
                "Strict parsing rejected {} warning(s). Open with strict parsing disabled to inspect diagnostics.",
                gfa.diagnostics.len()
            );
            let filter = session.as_ref().map(|s| s.filter.clone()).unwrap_or(filter);
            stage.store(1, Ordering::Relaxed);
            let stats = AssemblyStats::compute(&gfa);
            check()?;
            stage.store(2, Ordering::Relaxed);
            // Remember the geometry on screen before the old view is released.
            let layout_cache = previous.map(|basis| {
                Arc::new(LayoutCache::capture(
                    basis.cache.as_deref(),
                    gfa.segments.len(),
                    &basis.view,
                    &basis.layout,
                ))
            });
            check()?;
            let view = Arc::new(ViewGraph::from_gfa(&gfa, &filter));
            check()?;
            let mut reuse = None;
            let mut snapshot = if let Some(session) = &session {
                stage.store(3, Ordering::Relaxed);
                Layout::try_from_positions(&view, &session.positions, cancel)?
            } else if let Some(cache) = &layout_cache {
                stage.store(5, Ordering::Relaxed);
                let (layout, report) = Layout::try_new_reusing(&view, backend, cancel, cache)?;
                reuse = Some(report);
                layout
            } else {
                stage.store(3, Ordering::Relaxed);
                Layout::try_new_with_graph_backend(&view, backend, cancel)?
            };
            if let Some(session) = &session {
                stage.store(4, Ordering::Relaxed);
                session.validate_graph(&gfa, &view, &snapshot)?;
                snapshot.restore_positions(&session.positions)?;
            }
            check()?;
            stage.store(6, Ordering::Relaxed);
            let render_cache = RenderCache::new(&view, &snapshot);
            check()?;
            let runner = (!snapshot.converged).then(|| {
                LayoutRunner::from_layout(
                    view.clone(),
                    LayoutParams::default(),
                    snapshot.clone(),
                    interval,
                )
            });
            Ok(PreparedGraph {
                filter,
                source,
                gfa,
                stats,
                view,
                runner,
                snapshot,
                render_cache,
                session,
                layout_cache,
                reuse,
            })
        });
        Self {
            handle: Some(handle),
            cancel,
            stage,
            rebuild,
        }
    }

    /// A filter rebuild of the graph already on screen (not a fresh load).
    pub fn is_rebuild(&self) -> bool {
        self.rebuild
    }

    pub fn is_finished(&self) -> bool {
        self.handle.as_ref().is_none_or(|h| h.is_finished())
    }
    pub fn finish(mut self) -> Result<PreparedGraph> {
        self.handle
            .take()
            .expect("load job handle")
            .join()
            .unwrap_or_else(|_| Err(anyhow::anyhow!("Graph loading worker panicked")))
    }
    pub fn stage(&self) -> &'static str {
        match self.stage.load(Ordering::Relaxed) {
            0 => "Reading and parsing graph…",
            1 => "Calculating assembly statistics…",
            2 => "Filtering and finding components…",
            3 => "Computing layout and packing components…",
            4 => "Verifying saved session…",
            5 => "Reusing positions and laying out changed components…",
            _ => "Indexing the canvas…",
        }
    }
}

impl Drop for LoadJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rss_kb(field: &str) -> u64 {
        std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|status| {
                status
                    .lines()
                    .find(|line| line.starts_with(field))
                    .and_then(|line| line.split_whitespace().nth(1)?.parse().ok())
            })
            .unwrap_or(0)
    }

    fn run(request: LoadRequest, filter: FilterParams) -> (PreparedGraph, f64) {
        let start = web_time::Instant::now();
        let job = LoadJob::spawn(
            request,
            filter,
            LayoutBackend::Rust,
            Duration::from_millis(16),
            false,
        );
        let prepared = job.finish().expect("load");
        (prepared, start.elapsed().as_secs_f64() * 1000.0)
    }

    /// GUI-path memory and filter-rebuild timing on a local assembly. Keeps
    /// the old graph alive during the rebuild, as the app does.
    #[test]
    #[ignore = "set GFA_BENCH_PATH to a local GFA file"]
    fn gui_load_and_filter_rebuild_benchmark() {
        let path = PathBuf::from(std::env::var("GFA_BENCH_PATH").expect("GFA_BENCH_PATH"));
        let (loaded, load_ms) = run(LoadRequest::File(path), FilterParams::default());
        let after_load = rss_kb("VmRSS:");
        let components = loaded.view.components.len();
        let filter = FilterParams {
            top_components: if std::env::var_os("GFA_BENCH_MIN_DEPTH").is_some() {
                0
            } else {
                (components * 9 / 10).max(1)
            },
            min_depth: std::env::var("GFA_BENCH_MIN_DEPTH")
                .ok()
                .and_then(|v| v.parse().ok()),
            ..Default::default()
        };
        let basis = |prepared: &PreparedGraph| {
            Some(RebuildBasis {
                view: prepared.view.clone(),
                layout: Arc::new(prepared.snapshot.clone()),
                cache: prepared.layout_cache.clone(),
            })
        };
        let rebuild = |prepared: &PreparedGraph, previous, filter: FilterParams| {
            run(
                LoadRequest::Rebuild {
                    gfa: prepared.gfa.clone(),
                    source: prepared.source.clone(),
                    previous,
                },
                filter,
            )
        };
        let (full, full_ms) = rebuild(&loaded, None, filter.clone());
        drop(full);
        let (filtered, reuse_ms) = rebuild(&loaded, basis(&loaded), filter);
        drop(loaded);
        let (_, loosen_ms) = rebuild(&filtered, basis(&filtered), FilterParams::default());
        let reuse = filtered.reuse.as_ref().unwrap();
        println!(
            "GUI_BENCH components={components} kept={} load_ms={load_ms:.0} rss_after_load_mb={:.0} \
             rebuild_full_ms={full_ms:.0} rebuild_reuse_ms={reuse_ms:.0} reused={}/{} \
             loosen_back_ms={loosen_ms:.0} peak_mb={:.0}",
            filtered.view.components.len(),
            after_load as f64 / 1024.0,
            reuse.reused_components,
            reuse.components,
            rss_kb("VmHWM:") as f64 / 1024.0,
        );
    }
}
