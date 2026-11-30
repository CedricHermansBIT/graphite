//! GFA1 parser optimised for large files (100 MB+).
//!
//! Strategy:
//!  - Memory-map the file so the OS handles paging.
//!  - Byte-level scans with ranges into the mmap for large textual fields.
//!  - Tokenize each record once (SIMD tab search) and share the fields between
//!    validation and parsing.
//!  - Split large inputs into newline-aligned chunks parsed in parallel, then
//!    merge them in file order so the result matches a serial parse exactly.
//!  - Keep optional tags in one flat zero-copy table.
//!  - Resolve segment references only after all S records have been indexed.
//!  - Store path/walk steps in flat arrays rather than one allocation per record.

use std::{
    io::Read,
    mem::MaybeUninit,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use ahash::AHashMap;
use anyhow::{Context, Result};
use flate2::read::MultiGzDecoder;
#[cfg(not(target_arch = "wasm32"))]
use memmap2::Mmap;
use rayon::prelude::*;
use std::ops::Deref;
#[cfg(not(target_arch = "wasm32"))]
use std::{
    fs::File,
    io::{Seek, SeekFrom, Write},
    path::Path,
};

/// Backing bytes for range-based GFA records. Native files remain memory mapped.
pub enum InputBytes {
    #[cfg(not(target_arch = "wasm32"))]
    Mmap(Mmap),
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    Owned(Vec<u8>),
}

impl Deref for InputBytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Mmap(bytes) => bytes,
            Self::Owned(bytes) => bytes,
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl From<Mmap> for InputBytes {
    fn from(value: Mmap) -> Self {
        Self::Mmap(value)
    }
}

// ── Public types ────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Strand {
    Forward,
    Reverse,
}

impl Strand {
    pub fn from_byte(b: u8) -> Option<Self> {
        match b {
            b'+' => Some(Self::Forward),
            b'-' => Some(Self::Reverse),
            _ => None,
        }
    }

    #[allow(dead_code)]
    pub fn as_char(self) -> char {
        match self {
            Self::Forward => '+',
            Self::Reverse => '-',
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GfaVersion {
    Unspecified,
    Gfa1_0,
    Gfa1_1,
    Gfa1_2,
    Gfa2_0,
    Other,
}

impl GfaVersion {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unspecified => "unspecified",
            Self::Gfa1_0 => "1.0",
            Self::Gfa1_1 => "1.1",
            Self::Gfa1_2 => "1.2",
            Self::Gfa2_0 => "2.0",
            Self::Other => "other",
        }
    }
}

/// Generic optional GFA tag. The value remains zero-copy in the mapped input.
#[derive(Debug, Clone, PartialEq)]
pub struct Tag {
    pub name: [u8; 2],
    pub value_type: u8,
    pub value_range: Range<usize>,
}

#[allow(dead_code)]
impl Tag {
    pub fn name_eq(&self, name: &[u8; 2]) -> bool {
        self.name[0].eq_ignore_ascii_case(&name[0]) && self.name[1].eq_ignore_ascii_case(&name[1])
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Header {
    /// Range into GfaGraph::tags.
    #[allow(dead_code)]
    pub tag_range: Range<usize>,
}

/// A segment (S line). The sequence is stored as a byte-range into the mmap.
#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    #[allow(dead_code)]
    pub id: usize,
    pub name: Arc<str>,
    /// Range into GfaGraph::mmap; empty if sequence is *.
    pub seq_range: Range<usize>,
    pub length: usize,
    /// Optional depth / coverage, by precedence: DP (Flye), RD (hifiasm),
    /// KC or FC count divided by length (SPAdes), or a `_cov_<depth>` name
    /// (SPAdes, MEGAHIT, Velvet).
    pub depth: Option<f64>,
    /// Optional RC tag (read count).
    pub read_count: Option<u64>,
    /// All optional tags, including tags Graphite interprets explicitly.
    #[allow(dead_code)]
    pub tag_range: Range<usize>,
}

impl Segment {
    pub fn sequence<'a>(&self, mmap: &'a [u8]) -> &'a [u8] {
        &mmap[self.seq_range.clone()]
    }
}

/// A standard GFA1 link (L line).
#[derive(Debug, Clone, PartialEq)]
pub struct Link {
    pub from: usize,
    pub from_strand: Strand,
    pub to: usize,
    pub to_strand: Strand,
    /// Overlap CIGAR in the mmap; empty for *.
    #[allow(dead_code)]
    pub overlap_range: Range<usize>,
    #[allow(dead_code)]
    pub tag_range: Range<usize>,
}

/// A GFA1.2 jump connection (J line).
#[derive(Debug, Clone, PartialEq)]
pub struct Jump {
    pub from: usize,
    pub from_strand: Strand,
    pub to: usize,
    pub to_strand: Strand,
    pub distance: Option<i64>,
    /// SC:i:1 marks a shortcut jump.
    pub shortcut: bool,
    #[allow(dead_code)]
    pub tag_range: Range<usize>,
}

/// A GFA1 containment (C line).
///
/// Containments are preserved in the data model but are not converted into
/// ordinary endpoint-to-endpoint display links: position can attach the
/// contained segment inside the container.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq)]
pub struct Containment {
    pub container: usize,
    pub container_strand: Strand,
    pub contained: usize,
    pub contained_strand: Strand,
    pub position: usize,
    /// CIGAR in the mmap; empty for *.
    pub overlap_range: Range<usize>,
    pub tag_range: Range<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathConnection {
    Link,
    Jump,
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PathStep {
    pub segment: usize,
    pub strand: Strand,
    /// How this step connects to the next step. None on the final step.
    pub connection_to_next: Option<PathConnection>,
}

/// A GFA1 path (P line).
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq)]
pub struct GfaPath {
    pub name: Arc<str>,
    /// Range into GfaGraph::path_steps.
    pub steps: Range<usize>,
    /// Raw overlap/distance list in the mmap; empty for *.
    pub overlaps_range: Range<usize>,
    pub tag_range: Range<usize>,
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OrientedSegment {
    pub segment: usize,
    pub strand: Strand,
}

/// A GFA1.1 walk (W line).
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq)]
pub struct Walk {
    pub sample_id: Arc<str>,
    pub haplotype_index: usize,
    pub sequence_id: Arc<str>,
    pub sequence_start: Option<u64>,
    pub sequence_end: Option<u64>,
    /// Range into GfaGraph::walk_steps.
    pub steps: Range<usize>,
    pub tag_range: Range<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiagnosticSeverity {
    Warning,
}

/// A recoverable input problem. Line numbers are one-based.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseDiagnostic {
    pub line: usize,
    pub severity: DiagnosticSeverity,
    pub message: String,
}

/// The parsed GFA graph.
pub struct GfaGraph {
    /// Memory-mapped file kept alive as long as the graph lives.
    pub mmap: InputBytes,
    pub version: GfaVersion,
    pub diagnostics: Vec<ParseDiagnostic>,
    #[allow(dead_code)]
    pub headers: Vec<Header>,
    pub segments: Vec<Segment>,
    /// Number of segments with an embedded nucleotide sequence.
    pub sequence_segment_count: usize,
    pub links: Vec<Link>,
    pub jumps: Vec<Jump>,
    pub containments: Vec<Containment>,
    pub paths: Vec<GfaPath>,
    #[allow(dead_code)]
    pub path_steps: Vec<PathStep>,
    pub walks: Vec<Walk>,
    #[allow(dead_code)]
    pub walk_steps: Vec<OrientedSegment>,
    /// Flat optional-tag storage. Record structs index this with tag_range.
    pub tags: Vec<Tag>,
    /// Name -> segment index lookup.
    #[allow(dead_code)]
    pub name_index: AHashMap<Arc<str>, usize>,
}

#[allow(dead_code)]
impl GfaGraph {
    pub fn diagnostic_summary(&self) -> Option<String> {
        self.diagnostics.first().map(|first| {
            format!(
                "{} input warning(s); line {}: {}",
                if self.diagnostics.len() > MAX_DIAGNOSTICS {
                    format!("more than {MAX_DIAGNOSTICS}")
                } else {
                    self.diagnostics.len().to_string()
                },
                first.line,
                first.message
            )
        })
    }

    pub fn segment_sequence(&self, seg: &Segment) -> &[u8] {
        seg.sequence(&self.mmap)
    }

    pub fn segment_sequence_str(&self, seg: &Segment) -> String {
        String::from_utf8_lossy(seg.sequence(&self.mmap)).into_owned()
    }

    pub fn total_sequence_length(&self) -> usize {
        self.segments
            .iter()
            .fold(0usize, |total, s| total.saturating_add(s.length))
    }

    pub fn n50(&self) -> usize {
        let total: u128 = self.segments.iter().map(|s| s.length as u128).sum();
        let mut lengths: Vec<usize> = self.segments.iter().map(|s| s.length).collect();
        lengths.sort_unstable_by(|a, b| b.cmp(a));
        let mut cumsum = 0u128;
        for l in &lengths {
            cumsum += *l as u128;
            if cumsum >= total.div_ceil(2) {
                return *l;
            }
        }
        0
    }

    pub fn record_tags(&self, range: &Range<usize>) -> &[Tag] {
        &self.tags[range.clone()]
    }

    pub fn tag_value(&self, tag: &Tag) -> &[u8] {
        &self.mmap[tag.value_range.clone()]
    }

    pub fn path_steps(&self, path: &GfaPath) -> &[PathStep] {
        &self.path_steps[path.steps.clone()]
    }

    pub fn walk_steps(&self, walk: &Walk) -> &[OrientedSegment] {
        &self.walk_steps[walk.steps.clone()]
    }

    pub fn link_overlap(&self, link: &Link) -> &[u8] {
        &self.mmap[link.overlap_range.clone()]
    }

    pub fn containment_overlap(&self, containment: &Containment) -> &[u8] {
        &self.mmap[containment.overlap_range.clone()]
    }
}

// ── Internal unresolved records ──────────────────────────────────────────────

#[derive(Debug)]
struct RawLink {
    from_name: Range<usize>,
    from_strand: Strand,
    to_name: Range<usize>,
    to_strand: Strand,
    overlap_range: Range<usize>,
    tag_range: Range<usize>,
}

#[derive(Debug)]
struct RawJump {
    from_name: Range<usize>,
    from_strand: Strand,
    to_name: Range<usize>,
    to_strand: Strand,
    distance: Option<i64>,
    shortcut: bool,
    tag_range: Range<usize>,
}

#[derive(Debug)]
struct RawContainment {
    container_name: Range<usize>,
    container_strand: Strand,
    contained_name: Range<usize>,
    contained_strand: Strand,
    position: usize,
    overlap_range: Range<usize>,
    tag_range: Range<usize>,
}

#[derive(Debug, Clone)]
struct RawPathStep {
    name_range: Range<usize>,
    strand: Strand,
    connection_to_next: Option<PathConnection>,
}

#[derive(Debug)]
struct RawPath {
    name: Arc<str>,
    steps: Range<usize>,
    overlaps_range: Range<usize>,
    tag_range: Range<usize>,
}

#[derive(Debug, Clone)]
struct RawWalkStep {
    name_range: Range<usize>,
    strand: Strand,
}

#[derive(Debug)]
struct RawWalk {
    sample_id: Arc<str>,
    haplotype_index: usize,
    sequence_id: Arc<str>,
    sequence_start: Option<u64>,
    sequence_end: Option<u64>,
    steps: Range<usize>,
    tag_range: Range<usize>,
}

/// Raw warnings from one chunk, in the order a serial parse would emit them.
#[derive(Default)]
struct Warnings(Vec<(usize, String)>);

impl Warnings {
    /// `warn` keeps only the first `MAX_DIAGNOSTICS + 1` warnings of the whole
    /// file, so a chunk never needs to keep more than that many either.
    fn push(&mut self, line: usize, message: impl Into<String>) {
        if self.0.len() <= MAX_DIAGNOSTICS {
            self.0.push((line, message.into()));
        }
    }

    fn malformed(&mut self, line: usize, record: u8, reason: &str) {
        if self.0.len() <= MAX_DIAGNOSTICS {
            self.push(
                line,
                format!("Malformed {} record skipped: {reason}", record as char),
            );
        }
    }
}

/// Records parsed from one newline-aligned byte range. Line numbers, segment
/// ids and tag ranges are chunk-local until [`ChunkRecords::rebase`]; path and
/// walk step ranges index the chunk's own raw step vectors. Byte ranges into
/// the input are always absolute.
#[derive(Default)]
struct ChunkRecords {
    lines: usize,
    /// Line of the first unheaded GFA2 S record; parsing stopped there.
    gfa2_line: Option<usize>,
    warnings: Warnings,
    headers: Vec<Header>,
    segments: Vec<Segment>,
    segment_lines: Vec<usize>,
    sequence_segments: usize,
    links: Vec<(usize, RawLink)>,
    jumps: Vec<(usize, RawJump)>,
    containments: Vec<(usize, RawContainment)>,
    paths: Vec<(usize, RawPath)>,
    raw_path_steps: Vec<RawPathStep>,
    walks: Vec<(usize, RawWalk)>,
    raw_walk_steps: Vec<RawWalkStep>,
    tags: Vec<Tag>,
}

/// Counts of everything that precedes a chunk in file order.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct ChunkBase {
    line: usize,
    segment: usize,
    tag: usize,
}

fn shift(range: &mut Range<usize>, offset: usize) {
    range.start += offset;
    range.end += offset;
}

impl ChunkRecords {
    /// Converts chunk-local line numbers, segment ids and tag ranges to file-wide ones.
    fn rebase(&mut self, base: ChunkBase) {
        if base == ChunkBase::default() {
            return;
        }
        let ChunkBase { line, segment, tag } = base;
        for (index, record) in self.segments.iter_mut().enumerate() {
            record.id = segment + index;
            shift(&mut record.tag_range, tag);
        }
        for header in &mut self.headers {
            shift(&mut header.tag_range, tag);
        }
        for record_line in &mut self.segment_lines {
            *record_line += line;
        }
        for (record_line, link) in &mut self.links {
            *record_line += line;
            shift(&mut link.tag_range, tag);
        }
        for (record_line, jump) in &mut self.jumps {
            *record_line += line;
            shift(&mut jump.tag_range, tag);
        }
        for (record_line, containment) in &mut self.containments {
            *record_line += line;
            shift(&mut containment.tag_range, tag);
        }
        for (record_line, path) in &mut self.paths {
            *record_line += line;
            shift(&mut path.tag_range, tag);
        }
        for (record_line, walk) in &mut self.walks {
            *record_line += line;
            shift(&mut walk.tag_range, tag);
        }
        for (warning_line, _) in &mut self.warnings.0 {
            *warning_line += line;
        }
        if let Some(gfa2_line) = &mut self.gfa2_line {
            *gfa2_line += line;
        }
    }
}

/// One input line (without its terminator) and its chunk-local line number.
#[derive(Clone, Copy)]
struct Line<'a> {
    text: &'a [u8],
    start: usize,
    number: usize,
}

impl Line<'_> {
    fn range(&self, field: &[u8]) -> Range<usize> {
        range_in_line(self.text, self.start, field)
    }

    fn non_star_range(&self, field: &[u8]) -> Range<usize> {
        non_star_range(self.text, self.start, field)
    }

    fn tag(&self, field: &[u8]) -> Option<Tag> {
        parse_tag_field(self.text, self.start, field)
    }
}

// ── Parser ───────────────────────────────────────────────────────────────────

#[cfg(not(target_arch = "wasm32"))]
pub fn parse_gfa<P: AsRef<Path>>(path: P) -> Result<GfaGraph> {
    parse_gfa_with_control(path, &AtomicBool::new(false))
}

/// Plain inputs stay memory-mapped. Gzip inputs are inflated into an anonymous
/// temporary file, keeping decompressed bytes out of the process heap.
#[cfg(not(target_arch = "wasm32"))]
pub fn parse_gfa_with_control<P: AsRef<Path>>(path: P, cancel: &AtomicBool) -> Result<GfaGraph> {
    check_cancelled(cancel)?;
    let mut file = File::open(&path).with_context(|| format!("Cannot open {:?}", path.as_ref()))?;
    let mut magic = [0u8; 2];
    let count = file.read(&mut magic).context("Cannot read GFA input")?;
    file.seek(SeekFrom::Start(0))?;
    if count == 2 && magic == [0x1f, 0x8b] {
        file = decompress_gzip(file, cancel, MAX_DECOMPRESSED_BYTES)?;
    }
    anyhow::ensure!(file.metadata()?.len() > 0, "GFA input is empty");
    let mmap = unsafe { Mmap::map(&file) }.context("Cannot memory-map GFA input")?;
    parse_gfa_bytes_with_control(mmap.into(), cancel)
}

/// Browser input budget leaves room for graph structures and layout in shared Wasm memory.
#[cfg(target_arch = "wasm32")]
pub const MAX_WEB_GFA_BYTES: usize = 256 * 1024 * 1024;
#[cfg(target_arch = "wasm32")]
const MAX_WEB_SEGMENTS: usize = 500_000;
#[cfg(target_arch = "wasm32")]
const MAX_WEB_CONNECTIONS: usize = 1_000_000;
#[cfg(target_arch = "wasm32")]
const MAX_WEB_PATH_WALK_STEPS: usize = 2_000_000;

/// Parse browser-owned bytes; gzip is decoded in bounded chunks before parsing.
#[cfg(target_arch = "wasm32")]
pub fn parse_gfa_owned(mut bytes: Vec<u8>) -> Result<GfaGraph> {
    anyhow::ensure!(
        bytes.len() <= MAX_WEB_GFA_BYTES,
        "GFA exceeds the browser 256 MiB input limit; open it in desktop Graphite"
    );
    if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut decoder = MultiGzDecoder::new(bytes.as_slice());
        let mut decoded = Vec::new();
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let count = decoder
                .read(&mut buffer)
                .context("Cannot decompress gzip GFA input")?;
            if count == 0 {
                break;
            }
            anyhow::ensure!(
                decoded.len() <= MAX_WEB_GFA_BYTES - count,
                "Decompressed GFA exceeds the browser 256 MiB limit; open it in desktop Graphite"
            );
            decoded
                .try_reserve(count)
                .context("Browser memory is full while decompressing GFA")?;
            decoded.extend_from_slice(&buffer[..count]);
        }
        bytes = decoded;
    }
    anyhow::ensure!(!bytes.is_empty(), "GFA input is empty");
    let mut segments = 0usize;
    let mut connections = 0usize;
    let mut path_walk_steps = 0usize;
    for line in split_bytes(&bytes, b'\n') {
        if line.get(1) != Some(&b'\t') {
            continue;
        }
        match line[0] {
            b'S' => segments += 1,
            b'L' | b'J' | b'C' => connections += 1,
            b'P' => {
                if let Some(field) = tab_fields(line).nth(2)
                    && !field.is_empty()
                    && field != b"*"
                {
                    path_walk_steps = path_walk_steps
                        .saturating_add(1 + memchr::memchr_iter(b',', field).count());
                }
            }
            b'W' => {
                if let Some(field) = tab_fields(line).nth(6) {
                    path_walk_steps = path_walk_steps
                        .saturating_add(memchr::memchr2_iter(b'>', b'<', field).count());
                }
            }
            _ => {}
        }
        anyhow::ensure!(
            segments <= MAX_WEB_SEGMENTS && connections <= MAX_WEB_CONNECTIONS,
            "GFA has too many records for the browser (limit: 500,000 segments and 1,000,000 connections); open it in desktop Graphite"
        );
        anyhow::ensure!(
            path_walk_steps <= MAX_WEB_PATH_WALK_STEPS,
            "GFA paths and walks contain too many steps for the browser (limit: 2,000,000); open it in desktop Graphite"
        );
    }
    parse_gfa_bytes_with_control(InputBytes::Owned(bytes), &AtomicBool::new(false))
}

#[cfg(not(target_arch = "wasm32"))]
const MAX_DECOMPRESSED_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const MAX_DIAGNOSTICS: usize = 1000;
/// Inputs at least this large are split into chunks parsed in parallel.
const PARALLEL_MIN_BYTES: usize = 4 * 1024 * 1024;
/// Smallest parallel chunk, keeping per-chunk bookkeeping negligible.
const MIN_CHUNK_BYTES: usize = 1024 * 1024;
/// Longest stretch searched for a newline between cancellation checks.
const NEWLINE_SCAN_WINDOW: usize = 64 * 1024;

fn check_cancelled(cancel: &AtomicBool) -> Result<()> {
    anyhow::ensure!(!cancel.load(Ordering::Relaxed), "GFA loading cancelled");
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn decompress_gzip<R: Read>(file: R, cancel: &AtomicBool, limit: u64) -> Result<File> {
    check_cancelled(cancel)?;
    let mut decoder = MultiGzDecoder::new(file);
    let mut output = tempfile::tempfile().context("Cannot create temporary file for gzip input")?;
    let mut buffer = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        check_cancelled(cancel)?;
        let count = decoder
            .read(&mut buffer)
            .context("Cannot decompress gzip GFA input")?;
        if count == 0 {
            break;
        }
        total += count as u64;
        anyhow::ensure!(
            total <= limit,
            "Decompressed GFA exceeds the {} GiB safety limit",
            limit / (1024 * 1024 * 1024)
        );
        output
            .write_all(&buffer[..count])
            .context("Cannot write decompressed GFA temporary file")?;
    }
    check_cancelled(cancel)?;
    output.flush()?;
    output.seek(SeekFrom::Start(0))?;
    Ok(output)
}

fn warn(diagnostics: &mut Vec<ParseDiagnostic>, line: usize, message: impl Into<String>) {
    if diagnostics.len() < MAX_DIAGNOSTICS {
        diagnostics.push(ParseDiagnostic {
            line,
            severity: DiagnosticSeverity::Warning,
            message: message.into(),
        });
    } else if diagnostics.len() == MAX_DIAGNOSTICS {
        diagnostics.push(ParseDiagnostic {
            line,
            severity: DiagnosticSeverity::Warning,
            message: format!(
                "Further warnings omitted after the first {MAX_DIAGNOSTICS} input problems"
            ),
        });
    }
}

#[cfg(test)]
fn parse_gfa_bytes(mmap: Mmap) -> Result<GfaGraph> {
    parse_gfa_bytes_with_control(mmap.into(), &AtomicBool::new(false))
}

fn parse_gfa_bytes_with_control(mmap: InputBytes, cancel: &AtomicBool) -> Result<GfaGraph> {
    let chunk_bytes = parallel_chunk_bytes(mmap.len());
    parse_gfa_bytes_chunked(mmap, cancel, chunk_bytes)
}

/// Picks the chunk size for a parallel parse, or None to parse serially.
fn parallel_chunk_bytes(input_len: usize) -> Option<usize> {
    if input_len < PARALLEL_MIN_BYTES || !may_wait_for_rayon() {
        return None;
    }
    let threads = rayon::current_num_threads();
    (threads > 1).then(|| (input_len / (threads * 4)).max(MIN_CHUNK_BYTES))
}

/// Rayon's parallel calls block the caller until the pool finishes. A browser
/// main thread must never block, so the Wasm build only fans out when it is
/// already running on a pool worker (the web loader parses inside
/// `rayon::spawn`); anywhere else it keeps the serial path.
fn may_wait_for_rayon() -> bool {
    cfg!(not(target_arch = "wasm32")) || rayon::current_thread_index().is_some()
}

/// Parses the input serially (`chunk_bytes == None`) or as newline-aligned
/// chunks of roughly `chunk_bytes` parsed in parallel. Both paths share the
/// per-chunk parser and the in-order merge, so they produce identical graphs,
/// diagnostics and errors.
fn parse_gfa_bytes_chunked(
    mmap: InputBytes,
    cancel: &AtomicBool,
    chunk_bytes: Option<usize>,
) -> Result<GfaGraph> {
    check_cancelled(cancel)?;
    let bytes = &mmap[..];
    let version = detect_gfa_version(bytes, cancel)?;

    if version == GfaVersion::Gfa2_0 {
        anyhow::bail!(
            "GFA2 input detected. Graphite currently supports GFA1 records; GFA2 S/E/F/G/O/U records require a separate parser."
        );
    }

    let parallel = chunk_bytes.is_some();
    let ranges = match chunk_bytes {
        Some(target) => split_into_chunks(bytes, target),
        None => std::iter::once(0..bytes.len()).collect(),
    };
    let chunks = try_map(parallel, ranges, |range| {
        parse_chunk(bytes, range, version, cancel)
    })?;
    let parts = assemble(bytes, chunks, cancel, parallel)?;

    Ok(GfaGraph {
        mmap,
        version,
        diagnostics: parts.diagnostics,
        headers: parts.headers,
        segments: parts.segments,
        sequence_segment_count: parts.sequence_segment_count,
        links: parts.links,
        jumps: parts.jumps,
        containments: parts.containments,
        paths: parts.paths,
        path_steps: parts.path_steps,
        walks: parts.walks,
        walk_steps: parts.walk_steps,
        tags: parts.tags,
        name_index: parts.name_index,
    })
}

/// Splits `bytes` into ranges of at least `target` bytes that each end just
/// after a newline (or at the end of input), so no line spans two chunks.
fn split_into_chunks(bytes: &[u8], target: usize) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut start = 0usize;
    while start < bytes.len() {
        let mut end = start.saturating_add(target.max(1)).min(bytes.len());
        if end < bytes.len() {
            end =
                memchr::memchr(b'\n', &bytes[end - 1..]).map_or(bytes.len(), |offset| end + offset);
        }
        ranges.push(start..end);
        start = end;
    }
    if ranges.is_empty() {
        ranges.push(0..0);
    }
    ranges
}

fn try_map<T: Send, U: Send>(
    parallel: bool,
    items: Vec<T>,
    f: impl Fn(T) -> Result<U> + Sync + Send,
) -> Result<Vec<U>> {
    if parallel {
        items.into_par_iter().map(f).collect()
    } else {
        items.into_iter().map(f).collect()
    }
}

fn join<A: Send, B: Send>(
    parallel: bool,
    a: impl FnOnce() -> A + Send,
    b: impl FnOnce() -> B + Send,
) -> (A, B) {
    if parallel {
        rayon::join(a, b)
    } else {
        (a(), b())
    }
}

/// Concatenates per-chunk vectors in order; in parallel mode each part is
/// moved into its slice of the output by its own task.
fn concat_parts<T: Send>(mut parts: Vec<Vec<T>>, parallel: bool) -> Vec<T> {
    if parts.len() == 1 {
        return parts.pop().unwrap_or_default();
    }
    let total = parts.iter().map(Vec::len).sum();
    let mut output = Vec::with_capacity(total);
    if !parallel {
        for mut part in parts {
            output.append(&mut part);
        }
        return output;
    }
    {
        let mut slots: &mut [MaybeUninit<T>] = &mut output.spare_capacity_mut()[..total];
        let mut jobs = Vec::with_capacity(parts.len());
        for part in parts {
            let (head, tail) = std::mem::take(&mut slots).split_at_mut(part.len());
            jobs.push((head, part));
            slots = tail;
        }
        jobs.into_par_iter().for_each(|(slots, part)| {
            for (slot, value) in slots.iter_mut().zip(part) {
                slot.write(value);
            }
        });
    }
    // SAFETY: the first `total` spare slots were split into disjoint slices, one
    // per part and exactly as long as it, and each job moved every element of
    // its part into its slice. `for_each` returns only after all jobs finished;
    // a panicking job propagates before this line, leaving the length at zero.
    unsafe { output.set_len(total) };
    output
}

/// Parses every record of one newline-aligned range. Unresolved references are
/// kept by name; [`assemble`] resolves them once all segments are known.
fn parse_chunk(
    bytes: &[u8],
    range: Range<usize>,
    version: GfaVersion,
    cancel: &AtomicBool,
) -> Result<ChunkRecords> {
    let mut out = ChunkRecords::default();
    let mut fields: Vec<&[u8]> = Vec::with_capacity(16);
    let end = range.end;
    let mut pos = range.start;
    let mut line_number = 0usize;
    while pos < end {
        check_cancelled(cancel)?;
        line_number += 1;
        let line_start = pos;
        // Bound each SIMD search so cancellation still responds on very long
        // path or sequence records.
        while pos < end {
            let window_end = (pos + NEWLINE_SCAN_WINDOW).min(end);
            if let Some(offset) = memchr::memchr(b'\n', &bytes[pos..window_end]) {
                pos += offset;
                break;
            }
            pos = window_end;
            check_cancelled(cancel)?;
        }
        let mut line_end = pos;
        if line_end > line_start && bytes[line_end - 1] == b'\r' {
            line_end -= 1;
        }
        if pos < end {
            pos += 1;
        }

        let text = &bytes[line_start..line_end];
        if text.is_empty() || text[0] == b'#' {
            continue;
        }
        split_fields(text, &mut fields);
        if version == GfaVersion::Unspecified && text[0] == b'S' && unheaded_gfa2_fields(&fields) {
            out.gfa2_line = Some(line_number);
            break;
        }
        let line = Line {
            text,
            start: line_start,
            number: line_number,
        };
        parse_record(&mut out, line, &fields);
    }
    out.lines = line_number;
    Ok(out)
}

fn required<'a>(fields: &[&'a [u8]], index: usize) -> std::result::Result<&'a [u8], &'static str> {
    fields.get(index).copied().ok_or("missing required field")
}

fn orientation(field: &[u8]) -> Option<Strand> {
    match field {
        b"+" => Some(Strand::Forward),
        b"-" => Some(Strand::Reverse),
        _ => None,
    }
}

fn parse_number<T: std::str::FromStr>(field: &[u8]) -> Option<T> {
    std::str::from_utf8(field).ok()?.parse().ok()
}

/// Validates the required fields, then parses the record from the same
/// tokenized fields. Warnings are emitted in the serial parser's order:
/// required-field problems (which skip the record), optional-tag problems,
/// then late record failures.
fn parse_record(out: &mut ChunkRecords, line: Line<'_>, fields: &[&[u8]]) {
    let record = line.text[0];
    if !matches!(record, b'H' | b'S' | b'L' | b'J' | b'C' | b'P' | b'W') {
        return;
    }
    if fields[0].len() != 1 {
        out.warnings.malformed(
            line.number,
            record,
            "record type must be one character followed by a tab",
        );
        return;
    }
    match record {
        b'H' => {
            let tag_range = push_tags(line, &fields[1..], &mut out.tags, &mut out.warnings);
            out.headers.push(Header { tag_range });
        }
        b'S' => parse_s_record(out, line, fields),
        b'L' | b'J' | b'C' => parse_connection_record(out, line, fields),
        b'P' => parse_p_record(out, line, fields),
        b'W' => parse_w_record(out, line, fields),
        _ => unreachable!(),
    }
}

fn parse_s_record(out: &mut ChunkRecords, line: Line<'_>, fields: &[&[u8]]) {
    let checked = (|| {
        if !valid_name(required(fields, 1)?) {
            return Err("invalid segment name");
        }
        let sequence = required(fields, 2)?;
        if sequence != b"*" && !valid_sequence(sequence) {
            return Err("invalid segment sequence");
        }
        Ok(())
    })();
    if let Err(reason) = checked {
        out.warnings.malformed(line.number, b'S', reason);
        return;
    }
    let id = out.segments.len();
    match parse_segment(line, fields, id, &mut out.tags, &mut out.warnings) {
        Some(segment) => {
            if !segment.seq_range.is_empty() {
                out.sequence_segments += 1;
            }
            out.segments.push(segment);
            out.segment_lines.push(line.number);
        }
        None => out.warnings.push(line.number, "Malformed S record skipped"),
    }
}

fn tag_key(field: &[u8]) -> [u8; 2] {
    [field[0].to_ascii_uppercase(), field[1].to_ascii_uppercase()]
}

fn nonnegative_number(value: &str) -> Option<f64> {
    value
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite() && *value >= 0.0)
}

/// Parses a DP/RD value, warning when it is not a finite nonnegative number.
/// The outer None means the value is not UTF-8 and leaves earlier values alone.
fn checked_depth(
    value: Option<&str>,
    line: Line<'_>,
    warnings: &mut Warnings,
) -> Option<Option<f64>> {
    let parsed = value.map(nonnegative_number);
    if parsed.flatten().is_none() {
        warnings.push(
            line.number,
            "Invalid depth value ignored (expected a finite nonnegative number)",
        );
    }
    parsed
}

/// Parses a validated S record. Returns None (keeping `tags` unchanged) only
/// if the name is not UTF-8, which validation already rules out.
fn parse_segment(
    line: Line<'_>,
    fields: &[&[u8]],
    id: usize,
    tags: &mut Vec<Tag>,
    warnings: &mut Warnings,
) -> Option<Segment> {
    let name_bytes = fields[1];
    let sequence = fields[2];
    let star = sequence == b"*";
    let missing_sequence = star || sequence.is_empty();
    if sequence.is_empty() {
        warnings.push(
            line.number,
            "Empty segment sequence treated as missing; use '*' for a sequence-less segment",
        );
    }
    let sequence_length = if star { 0 } else { sequence.len() };
    let seq_range = line.non_star_range(sequence);

    let mut length = sequence_length;
    let mut dp_depth = None;
    let mut read_depth = None;
    let mut kmer_count = None;
    let mut fragment_count = None;
    let mut read_count = None;
    let tag_start = tags.len();
    for &field in &fields[3..] {
        let Some(tag) = line.tag(field) else {
            warnings.push(line.number, "Malformed optional tag ignored");
            continue;
        };
        let value = std::str::from_utf8(&field[5..]).ok();
        match (&tag_key(field), field[3]) {
            (b"LN", b'i') => {
                let declared = value.and_then(|value| value.parse::<usize>().ok());
                match declared {
                    Some(declared) if !missing_sequence && sequence.len() != declared => {
                        warnings.push(
                            line.number,
                            "LN tag disagrees with embedded sequence length; using the sequence length",
                        );
                    }
                    None => warnings.push(line.number, "Invalid LN length ignored"),
                    _ => {}
                }
                if missing_sequence && value.is_some() {
                    length = declared.unwrap_or(sequence_length);
                }
            }
            (b"DP", b'f' | b'i') => {
                if let Some(depth) = checked_depth(value, line, warnings) {
                    dp_depth = depth;
                }
            }
            (b"RD", b'f' | b'i') => {
                if let Some(depth) = checked_depth(value, line, warnings) {
                    read_depth = depth;
                }
            }
            (b"RC", b'i') => {
                if let Some(value) = value {
                    read_count = value.parse().ok();
                }
            }
            (b"KC", b'f' | b'i') => {
                if let Some(value) = value {
                    kmer_count = nonnegative_number(value);
                }
            }
            (b"FC", b'f' | b'i') => {
                if let Some(value) = value {
                    fragment_count = nonnegative_number(value);
                }
            }
            _ => {}
        }
        tags.push(tag);
    }

    let Ok(name) = std::str::from_utf8(name_bytes) else {
        tags.truncate(tag_start);
        return None;
    };
    let per_base = |count: Option<f64>| {
        count
            .filter(|_| length > 0)
            .map(|count| count / length as f64)
            .filter(|depth| depth.is_finite())
    };
    let depth = dp_depth
        .or(read_depth)
        .or_else(|| per_base(kmer_count))
        .or_else(|| per_base(fragment_count))
        .or_else(|| name_coverage(name_bytes));

    Some(Segment {
        id,
        name: name.into(),
        seq_range,
        length,
        depth,
        read_count,
        tag_range: tag_start..tags.len(),
    })
}

/// Coverage encoded in SPAdes, MEGAHIT and Velvet style names, e.g.
/// `NODE_1_length_205_cov_4.5` or `NODE_7_length_682_cov_19.0000_ID_21059`.
fn name_coverage(name: &[u8]) -> Option<f64> {
    memchr::memchr(b'_', name)?;
    let start = memchr::memmem::rfind(name, b"_cov_")? + b"_cov_".len();
    let rest = &name[start..];
    let value = &rest[..memchr::memchr(b'_', rest).unwrap_or(rest.len())];
    if !value.first().is_some_and(u8::is_ascii_digit) {
        return None;
    }
    nonnegative_number(std::str::from_utf8(value).ok()?)
}

/// Pushes the well-formed optional tags among `fields`, warning about the rest
/// and about invalid DP/RD values.
fn push_tags(
    line: Line<'_>,
    fields: &[&[u8]],
    tags: &mut Vec<Tag>,
    warnings: &mut Warnings,
) -> Range<usize> {
    let start = tags.len();
    for &field in fields {
        let Some(tag) = line.tag(field) else {
            warnings.push(line.number, "Malformed optional tag ignored");
            continue;
        };
        if matches!(&tag_key(field), b"DP" | b"RD") && matches!(field[3], b'f' | b'i') {
            checked_depth(std::str::from_utf8(&field[5..]).ok(), line, warnings);
        }
        tags.push(tag);
    }
    start..tags.len()
}

/// L, J and C records share their first five fields.
fn parse_connection_record(out: &mut ChunkRecords, line: Line<'_>, fields: &[&[u8]]) {
    let record = line.text[0];
    let checked = (|| {
        let from = required(fields, 1)?;
        if !valid_name(from) {
            return Err("invalid source segment name");
        }
        let from_strand = orientation(required(fields, 2)?).ok_or("invalid source orientation")?;
        let to = required(fields, 3)?;
        if !valid_name(to) {
            return Err("invalid target segment name");
        }
        let to_strand = orientation(required(fields, 4)?).ok_or("invalid target orientation")?;
        let (position, value_index) = if record == b'C' {
            let position = parse_number::<usize>(required(fields, 5)?)
                .ok_or("invalid containment position")?;
            (position, 6)
        } else {
            (0, 5)
        };
        let value = required(fields, value_index)?;
        let distance = if record == b'J' {
            if value == b"*" {
                None
            } else {
                Some(parse_number::<i64>(value).ok_or("invalid jump distance")?)
            }
        } else if valid_cigar(value) {
            None
        } else {
            return Err("invalid overlap CIGAR");
        };
        Ok((
            from,
            from_strand,
            to,
            to_strand,
            position,
            value,
            distance,
            value_index + 1,
        ))
    })();
    let (from, from_strand, to, to_strand, position, value, distance, first_tag) = match checked {
        Ok(parsed) => parsed,
        Err(reason) => {
            out.warnings.malformed(line.number, record, reason);
            return;
        }
    };
    let tag_range = push_tags(line, &fields[first_tag..], &mut out.tags, &mut out.warnings);
    let from_name = line.range(from);
    let to_name = line.range(to);
    match record {
        b'L' => out.links.push((
            line.number,
            RawLink {
                from_name,
                from_strand,
                to_name,
                to_strand,
                overlap_range: line.non_star_range(value),
                tag_range,
            },
        )),
        b'J' => {
            let shortcut = out.tags[tag_range.clone()].iter().any(|tag| {
                tag.name_eq(b"SC")
                    && tag.value_type == b'i'
                    && line
                        .text
                        .get(tag.value_range.start - line.start..tag.value_range.end - line.start)
                        == Some(b"1")
            });
            out.jumps.push((
                line.number,
                RawJump {
                    from_name,
                    from_strand,
                    to_name,
                    to_strand,
                    distance,
                    shortcut,
                    tag_range,
                },
            ));
        }
        _ => out.containments.push((
            line.number,
            RawContainment {
                container_name: from_name,
                container_strand: from_strand,
                contained_name: to_name,
                contained_strand: to_strand,
                position,
                overlap_range: line.non_star_range(value),
                tag_range,
            },
        )),
    }
}

fn parse_p_record(out: &mut ChunkRecords, line: Line<'_>, fields: &[&[u8]]) {
    let checked = (|| {
        let name = required(fields, 1)?;
        if !valid_name(name) {
            return Err("invalid path name");
        }
        let segments = required(fields, 2)?;
        let overlaps = required(fields, 3)?;
        if overlaps.is_empty() {
            return Err("empty path overlap list");
        }
        Ok((name, segments, overlaps))
    })();
    let (name, segments, overlaps) = match checked {
        Ok(parsed) => parsed,
        Err(reason) => {
            out.warnings.malformed(line.number, b'P', reason);
            return;
        }
    };
    let step_start = out.raw_path_steps.len();
    let name = std::str::from_utf8(name)
        .ok()
        .filter(|_| parse_path_step_field(line, segments, &mut out.raw_path_steps));
    let tag_range = push_tags(line, &fields[4..], &mut out.tags, &mut out.warnings);
    let Some(name) = name else {
        out.raw_path_steps.truncate(step_start);
        out.tags.truncate(tag_range.start);
        out.warnings.push(line.number, "Malformed P record skipped");
        return;
    };
    out.paths.push((
        line.number,
        RawPath {
            name: name.into(),
            steps: step_start..out.raw_path_steps.len(),
            overlaps_range: line.non_star_range(overlaps),
            tag_range,
        },
    ));
}

fn parse_w_record(out: &mut ChunkRecords, line: Line<'_>, fields: &[&[u8]]) {
    let checked = (|| {
        let sample = required(fields, 1)?;
        if sample.is_empty() {
            return Err("empty walk sample ID");
        }
        let haplotype_index =
            parse_number::<usize>(required(fields, 2)?).ok_or("invalid haplotype index")?;
        let sequence_id = required(fields, 3)?;
        if sequence_id.is_empty() {
            return Err("empty walk sequence ID");
        }
        let start =
            parse_optional_u64(required(fields, 4)?).ok_or("invalid walk start coordinate")?;
        let end = parse_optional_u64(required(fields, 5)?).ok_or("invalid walk end coordinate")?;
        if matches!((start, end), (Some(a), Some(b)) if a > b) {
            return Err("walk end precedes start");
        }
        let walk = required(fields, 6)?;
        Ok((sample, haplotype_index, sequence_id, start, end, walk))
    })();
    let (sample, haplotype_index, sequence_id, sequence_start, sequence_end, walk) = match checked {
        Ok(parsed) => parsed,
        Err(reason) => {
            out.warnings.malformed(line.number, b'W', reason);
            return;
        }
    };
    let step_start = out.raw_walk_steps.len();
    let ids = std::str::from_utf8(sample)
        .ok()
        .zip(std::str::from_utf8(sequence_id).ok())
        .filter(|_| parse_walk_step_field(line, walk, &mut out.raw_walk_steps));
    let tag_range = push_tags(line, &fields[7..], &mut out.tags, &mut out.warnings);
    let Some((sample_id, sequence_id)) = ids else {
        out.raw_walk_steps.truncate(step_start);
        out.tags.truncate(tag_range.start);
        out.warnings.push(line.number, "Malformed W record skipped");
        return;
    };
    out.walks.push((
        line.number,
        RawWalk {
            sample_id: sample_id.into(),
            haplotype_index,
            sequence_id: sequence_id.into(),
            sequence_start,
            sequence_end,
            steps: step_start..out.raw_walk_steps.len(),
            tag_range,
        },
    ));
}

// ── Assembly ─────────────────────────────────────────────────────────────────

/// Everything in a [`GfaGraph`] except the input bytes and version.
struct Assembled {
    diagnostics: Vec<ParseDiagnostic>,
    headers: Vec<Header>,
    segments: Vec<Segment>,
    sequence_segment_count: usize,
    links: Vec<Link>,
    jumps: Vec<Jump>,
    containments: Vec<Containment>,
    paths: Vec<GfaPath>,
    path_steps: Vec<PathStep>,
    walks: Vec<Walk>,
    walk_steps: Vec<OrientedSegment>,
    tags: Vec<Tag>,
    name_index: AHashMap<Arc<str>, usize>,
}

/// Records of one chunk after name resolution. Path and walk step ranges index
/// the chunk's own step vectors; skipped records are kept as line numbers.
#[derive(Default)]
struct ResolvedChunk {
    links: Vec<Link>,
    jumps: Vec<Jump>,
    containments: Vec<Containment>,
    paths: Vec<GfaPath>,
    path_steps: Vec<PathStep>,
    walks: Vec<Walk>,
    walk_steps: Vec<OrientedSegment>,
    skipped_links: Vec<usize>,
    skipped_jumps: Vec<usize>,
    skipped_containments: Vec<usize>,
    skipped_paths: Vec<usize>,
    skipped_walks: Vec<usize>,
}

/// Merges chunks in file order: renumbers lines, ids and ranges, rejects
/// duplicate names, resolves references and replays every warning through
/// [`warn`] in the order a single serial pass would have produced it.
fn assemble(
    bytes: &[u8],
    mut chunks: Vec<ChunkRecords>,
    cancel: &AtomicBool,
    parallel: bool,
) -> Result<Assembled> {
    // A serial parse stops at the first unheaded GFA2 record, so later chunks
    // must not contribute records or errors.
    if let Some(stop) = chunks.iter().position(|chunk| chunk.gfa2_line.is_some()) {
        chunks.truncate(stop + 1);
    }
    let mut bases = Vec::with_capacity(chunks.len());
    let mut next = ChunkBase::default();
    for chunk in &chunks {
        bases.push(next);
        next.line += chunk.lines;
        next.segment += chunk.segments.len();
        next.tag += chunk.tags.len();
    }
    let rebase = |(chunk, base): (&mut ChunkRecords, &ChunkBase)| chunk.rebase(*base);
    if parallel {
        chunks.par_iter_mut().zip(&bases).for_each(rebase);
    } else {
        chunks.iter_mut().zip(&bases).for_each(rebase);
    }

    let mut diagnostics = Vec::new();
    for chunk in &mut chunks {
        for (line, message) in std::mem::take(&mut chunk.warnings.0) {
            warn(&mut diagnostics, line, message);
        }
    }
    let sequence_segment_count: usize = chunks.iter().map(|chunk| chunk.sequence_segments).sum();
    macro_rules! concat_field {
        ($chunks:ident, $field:ident) => {
            concat_parts(
                $chunks
                    .iter_mut()
                    .map(|chunk| std::mem::take(&mut chunk.$field))
                    .collect(),
                parallel,
            )
        };
    }
    let headers = concat_field!(chunks, headers);
    let segments = concat_field!(chunks, segments);
    let tags = concat_field!(chunks, tags);

    check_cancelled(cancel)?;
    let line_of_segment = |segment: usize| {
        let chunk = bases.partition_point(|base| base.segment <= segment) - 1;
        chunks[chunk].segment_lines[segment - bases[chunk].segment]
    };
    let duplicate = |segment: usize| {
        anyhow::anyhow!(
            "Duplicate GFA segment name '{}' on line {}",
            segments[segment].name,
            line_of_segment(segment)
        )
    };
    let numeric_index = match build_numeric_name_index(&segments, parallel) {
        Some(Ok(index)) => Some(index),
        Some(Err(segment)) => return Err(duplicate(segment)),
        None => None,
    };
    let hashed_index = match numeric_index {
        Some(_) => None,
        None => Some(
            build_name_index(&segments, cancel).map_err(|error| match error {
                NameIndexError::Duplicate(segment) => duplicate(segment),
                NameIndexError::Cancelled(error) => error,
            })?,
        ),
    };
    if let Some(line) = chunks.last().and_then(|chunk| chunk.gfa2_line) {
        anyhow::bail!(
            "GFA2 input detected on line {line}. Graphite currently supports GFA1 records."
        );
    }

    let resolve = |names: NameLookup<'_>| {
        try_map(parallel, chunks, |chunk| {
            resolve_chunk(bytes, chunk, names, cancel)
        })
    };
    let (name_index, resolved) = match (numeric_index, hashed_index) {
        (Some(numeric), _) => {
            // Dense decimal names resolve without hashing, so the public name
            // index can be built while references are resolved.
            let (names, resolved) = join(
                parallel,
                || build_name_index_unchecked(&segments),
                || resolve(NameLookup::Numeric(&numeric)),
            );
            (names, resolved?)
        }
        (None, Some(names)) => {
            let resolved = resolve(NameLookup::Hashed(&names))?;
            (names, resolved)
        }
        (None, None) => unreachable!(),
    };

    // Serial resolution warns about all links first, then jumps, containments,
    // paths and walks; the warning cap makes that order observable.
    let mut replay_skipped = |list: fn(&ResolvedChunk) -> &[usize], message: &str| {
        let mut count = 0usize;
        for chunk in &resolved {
            for &line in list(chunk) {
                count += 1;
                warn(&mut diagnostics, line, message);
            }
        }
        count
    };
    let skipped_links = replay_skipped(
        ResolvedChunk::skipped_links,
        "L record skipped: reference to an unknown segment",
    );
    let skipped_jumps = replay_skipped(
        ResolvedChunk::skipped_jumps,
        "J record skipped: reference to an unknown segment",
    );
    let skipped_containments = replay_skipped(
        ResolvedChunk::skipped_containments,
        "C record skipped: reference to an unknown segment",
    );
    let skipped_paths = replay_skipped(
        ResolvedChunk::skipped_paths,
        "P record skipped: reference to an unknown segment",
    );
    let skipped_walks = replay_skipped(
        ResolvedChunk::skipped_walks,
        "W record skipped: reference to an unknown segment",
    );
    if skipped_links + skipped_jumps + skipped_containments + skipped_paths + skipped_walks > 0 {
        log::warn!(
            "GFA references to unknown segments skipped: {skipped_links} links, {skipped_jumps} jumps, {skipped_containments} containments, {skipped_paths} paths, {skipped_walks} walks"
        );
    }

    let mut resolved = resolved;
    let mut path_offset = 0usize;
    let mut walk_offset = 0usize;
    for chunk in &mut resolved {
        for path in &mut chunk.paths {
            shift(&mut path.steps, path_offset);
        }
        for walk in &mut chunk.walks {
            shift(&mut walk.steps, walk_offset);
        }
        path_offset += chunk.path_steps.len();
        walk_offset += chunk.walk_steps.len();
    }
    let links = concat_field!(resolved, links);
    let jumps = concat_field!(resolved, jumps);
    let containments = concat_field!(resolved, containments);
    let paths = concat_field!(resolved, paths);
    let path_steps = concat_field!(resolved, path_steps);
    let walks = concat_field!(resolved, walks);
    let walk_steps = concat_field!(resolved, walk_steps);

    check_cancelled(cancel)?;
    anyhow::ensure!(!segments.is_empty(), "No valid GFA segments found in input");
    diagnostics.sort_by_key(|diagnostic| diagnostic.line);

    Ok(Assembled {
        diagnostics,
        headers,
        segments,
        sequence_segment_count,
        links,
        jumps,
        containments,
        paths,
        path_steps,
        walks,
        walk_steps,
        tags,
        name_index,
    })
}

impl ResolvedChunk {
    fn skipped_links(&self) -> &[usize] {
        &self.skipped_links
    }
    fn skipped_jumps(&self) -> &[usize] {
        &self.skipped_jumps
    }
    fn skipped_containments(&self) -> &[usize] {
        &self.skipped_containments
    }
    fn skipped_paths(&self) -> &[usize] {
        &self.skipped_paths
    }
    fn skipped_walks(&self) -> &[usize] {
        &self.skipped_walks
    }
}

fn resolve_chunk(
    bytes: &[u8],
    chunk: ChunkRecords,
    names: NameLookup<'_>,
    cancel: &AtomicBool,
) -> Result<ResolvedChunk> {
    let resolve = |range: &Range<usize>| names.resolve(&bytes[range.clone()]);
    let mut out = ResolvedChunk {
        links: Vec::with_capacity(chunk.links.len()),
        jumps: Vec::with_capacity(chunk.jumps.len()),
        containments: Vec::with_capacity(chunk.containments.len()),
        paths: Vec::with_capacity(chunk.paths.len()),
        path_steps: Vec::with_capacity(chunk.raw_path_steps.len()),
        walks: Vec::with_capacity(chunk.walks.len()),
        walk_steps: Vec::with_capacity(chunk.raw_walk_steps.len()),
        ..ResolvedChunk::default()
    };

    for (line, raw) in chunk.links {
        check_cancelled(cancel)?;
        let (Some(from), Some(to)) = (resolve(&raw.from_name), resolve(&raw.to_name)) else {
            out.skipped_links.push(line);
            continue;
        };
        out.links.push(Link {
            from,
            from_strand: raw.from_strand,
            to,
            to_strand: raw.to_strand,
            overlap_range: raw.overlap_range,
            tag_range: raw.tag_range,
        });
    }

    for (line, raw) in chunk.jumps {
        check_cancelled(cancel)?;
        let (Some(from), Some(to)) = (resolve(&raw.from_name), resolve(&raw.to_name)) else {
            out.skipped_jumps.push(line);
            continue;
        };
        out.jumps.push(Jump {
            from,
            from_strand: raw.from_strand,
            to,
            to_strand: raw.to_strand,
            distance: raw.distance,
            shortcut: raw.shortcut,
            tag_range: raw.tag_range,
        });
    }

    for (line, raw) in chunk.containments {
        check_cancelled(cancel)?;
        let (Some(container), Some(contained)) =
            (resolve(&raw.container_name), resolve(&raw.contained_name))
        else {
            out.skipped_containments.push(line);
            continue;
        };
        out.containments.push(Containment {
            container,
            container_strand: raw.container_strand,
            contained,
            contained_strand: raw.contained_strand,
            position: raw.position,
            overlap_range: raw.overlap_range,
            tag_range: raw.tag_range,
        });
    }

    for (line, raw) in chunk.paths {
        check_cancelled(cancel)?;
        let start = out.path_steps.len();
        let mut valid = true;
        for (step_index, step) in chunk.raw_path_steps[raw.steps.clone()].iter().enumerate() {
            if step_index & 0xffff == 0 {
                check_cancelled(cancel)?;
            }
            let Some(segment) = resolve(&step.name_range) else {
                valid = false;
                break;
            };
            out.path_steps.push(PathStep {
                segment,
                strand: step.strand,
                connection_to_next: step.connection_to_next,
            });
        }
        if valid {
            out.paths.push(GfaPath {
                name: raw.name,
                steps: start..out.path_steps.len(),
                overlaps_range: raw.overlaps_range,
                tag_range: raw.tag_range,
            });
        } else {
            out.path_steps.truncate(start);
            out.skipped_paths.push(line);
        }
    }

    for (line, raw) in chunk.walks {
        check_cancelled(cancel)?;
        let start = out.walk_steps.len();
        let mut valid = true;
        for (step_index, step) in chunk.raw_walk_steps[raw.steps.clone()].iter().enumerate() {
            if step_index & 0xffff == 0 {
                check_cancelled(cancel)?;
            }
            let Some(segment) = resolve(&step.name_range) else {
                valid = false;
                break;
            };
            out.walk_steps.push(OrientedSegment {
                segment,
                strand: step.strand,
            });
        }
        if valid {
            out.walks.push(Walk {
                sample_id: raw.sample_id,
                haplotype_index: raw.haplotype_index,
                sequence_id: raw.sequence_id,
                sequence_start: raw.sequence_start,
                sequence_end: raw.sequence_end,
                steps: start..out.walk_steps.len(),
                tag_range: raw.tag_range,
            });
        } else {
            out.walk_steps.truncate(start);
            out.skipped_walks.push(line);
        }
    }
    Ok(out)
}

// ── Version detection ────────────────────────────────────────────────────────

fn parse_version_value(value: &[u8]) -> GfaVersion {
    match value {
        b"1.0" => GfaVersion::Gfa1_0,
        b"1.1" => GfaVersion::Gfa1_1,
        b"1.2" => GfaVersion::Gfa1_2,
        b"2.0" => GfaVersion::Gfa2_0,
        _ => GfaVersion::Other,
    }
}

fn detect_gfa_version(bytes: &[u8], cancel: &AtomicBool) -> Result<GfaVersion> {
    let mut start = 0usize;
    loop {
        check_cancelled(cancel)?;
        // A line that does not start with H, # or a line terminator is a
        // non-empty graph record; stop before scanning (possibly huge) it.
        if bytes
            .get(start)
            .is_some_and(|byte| !matches!(byte, b'H' | b'#' | b'\n' | b'\r'))
        {
            break;
        }
        let end =
            memchr::memchr(b'\n', &bytes[start..]).map_or(bytes.len(), |offset| start + offset);
        let mut line = &bytes[start..end];
        if line.last() == Some(&b'\r') {
            line = &line[..line.len() - 1];
        }
        if !line.is_empty() && line.first() != Some(&b'#') {
            if line.first() != Some(&b'H') {
                // Header records conventionally precede graph records. Stopping
                // here avoids a full extra pass over large headerless GFA1 files.
                break;
            }
            for field in tab_fields(line).skip(1) {
                if field.len() >= 5
                    && field[0].eq_ignore_ascii_case(&b'V')
                    && field[1].eq_ignore_ascii_case(&b'N')
                    && field[2] == b':'
                    && field[3].eq_ignore_ascii_case(&b'Z')
                    && field[4] == b':'
                {
                    return Ok(parse_version_value(&field[5..]));
                }
            }
        }
        if end == bytes.len() {
            break;
        }
        start = end + 1;
    }
    Ok(GfaVersion::Unspecified)
}

/// GFA1's third S field is a sequence or *, never an integer length; GFA2's S
/// record is `S <id> <length> <sequence>`.
fn unheaded_gfa2_fields(fields: &[&[u8]]) -> bool {
    let (Some(third), Some(fourth)) = (fields.get(2), fields.get(3)) else {
        return false;
    };
    !third.is_empty()
        && third.iter().all(u8::is_ascii_digit)
        && (*fourth == b"*" || !fourth.starts_with(b"LN:"))
}

// ── Field helpers ────────────────────────────────────────────────────────────

fn valid_name(name: &[u8]) -> bool {
    if name.is_empty() || matches!(name[0], b'*' | b'=') {
        return false;
    }
    let mut previous = 0u8;
    for &byte in name {
        // Printable ASCII without a "+," or "-," pair, which would make path
        // step lists ambiguous.
        if !(33..=126).contains(&byte) || (byte == b',' && matches!(previous, b'+' | b'-')) {
            return false;
        }
        previous = byte;
    }
    true
}

/// True if every byte is an ASCII letter, '=' or '.'. Blocks are checked
/// without early exits so the compiler can vectorise them.
fn valid_sequence(sequence: &[u8]) -> bool {
    #[inline(always)]
    fn allowed(byte: u8) -> bool {
        ((byte | 0x20).wrapping_sub(b'a') < 26) | (byte == b'=') | (byte == b'.')
    }
    let (blocks, remainder) = sequence.as_chunks::<64>();
    blocks
        .iter()
        .all(|block| block.iter().fold(true, |ok, &byte| ok & allowed(byte)))
        && remainder.iter().all(|&byte| allowed(byte))
}

fn valid_cigar(value: &[u8]) -> bool {
    if value == b"*" {
        return true;
    }
    let mut digits = false;
    for &byte in value {
        if byte.is_ascii_digit() {
            digits = true;
        } else if digits
            && matches!(
                byte,
                b'M' | b'I' | b'D' | b'N' | b'S' | b'H' | b'P' | b'=' | b'X'
            )
        {
            digits = false;
        } else {
            return false;
        }
    }
    !value.is_empty() && !digits
}

/// Splits like `bytes.split(|&b| b == delimiter)`, using a SIMD search.
fn split_bytes(bytes: &[u8], delimiter: u8) -> impl Iterator<Item = &[u8]> {
    let mut start = 0usize;
    let mut finished = false;
    let mut delimiters = memchr::memchr_iter(delimiter, bytes);
    std::iter::from_fn(move || {
        if finished {
            return None;
        }
        Some(match delimiters.next() {
            Some(end) => {
                let piece = &bytes[start..end];
                start = end + 1;
                piece
            }
            None => {
                finished = true;
                &bytes[start..]
            }
        })
    })
}

fn tab_fields(line: &[u8]) -> impl Iterator<Item = &[u8]> {
    split_bytes(line, b'\t')
}

/// Tokenizes a line once into reusable storage.
fn split_fields<'a>(line: &'a [u8], fields: &mut Vec<&'a [u8]>) {
    fields.clear();
    let mut start = 0usize;
    for tab in memchr::memchr_iter(b'\t', line) {
        fields.push(&line[start..tab]);
        start = tab + 1;
    }
    fields.push(&line[start..]);
}

fn range_in_line(line: &[u8], line_start: usize, field: &[u8]) -> Range<usize> {
    let relative = unsafe { field.as_ptr().offset_from(line.as_ptr()) as usize };
    let start = line_start + relative;
    start..start + field.len()
}

fn non_star_range(line: &[u8], line_start: usize, field: &[u8]) -> Range<usize> {
    if field == b"*" {
        0..0
    } else {
        range_in_line(line, line_start, field)
    }
}

fn parse_tag_field(line: &[u8], line_start: usize, field: &[u8]) -> Option<Tag> {
    if field.len() < 5
        || field[2] != b':'
        || field[4] != b':'
        || !field[0].is_ascii_alphabetic()
        || !field[1].is_ascii_alphanumeric()
        || !matches!(field[3], b'A' | b'i' | b'f' | b'Z' | b'J' | b'H' | b'B')
    {
        return None;
    }
    Some(Tag {
        name: [field[0], field[1]],
        value_type: field[3],
        value_range: range_in_line(line, line_start, &field[5..]),
    })
}

/// Parses one S line without validating its required fields.
#[cfg(test)]
fn parse_s_line(
    line: &[u8],
    line_start: usize,
    _mmap: &[u8],
    id: usize,
    tags: &mut Vec<Tag>,
) -> Option<Segment> {
    let mut fields = Vec::new();
    split_fields(line, &mut fields);
    if fields.len() < 3 {
        return None;
    }
    let line = Line {
        text: line,
        start: line_start,
        number: 1,
    };
    parse_segment(line, &fields, id, tags, &mut Warnings::default())
}

fn parse_path_step_field(line: Line<'_>, field: &[u8], output: &mut Vec<RawPathStep>) -> bool {
    if field.is_empty() || field == b"*" {
        return false;
    }

    let mut token_start = 0usize;
    let mut search = 0usize;
    loop {
        // ',' and ';' separate steps only directly after an orientation;
        // elsewhere they belong to the segment name.
        let (token_end, connection_to_next) = loop {
            let Some(offset) = memchr::memchr2(b',', b';', &field[search..]) else {
                break (field.len(), None);
            };
            let i = search + offset;
            search = i + 1;
            if i > token_start && matches!(field[i - 1], b'+' | b'-') {
                let connection = if field[i] == b',' {
                    PathConnection::Link
                } else {
                    PathConnection::Jump
                };
                break (i, Some(connection));
            }
        };

        let token = &field[token_start..token_end];
        if token.len() < 2 {
            return false;
        }
        let Some(strand) = Strand::from_byte(token[token.len() - 1]) else {
            return false;
        };
        output.push(RawPathStep {
            name_range: line.range(&token[..token.len() - 1]),
            strand,
            connection_to_next,
        });
        if connection_to_next.is_none() {
            return true;
        }
        token_start = token_end + 1;
    }
}

fn parse_optional_u64(field: &[u8]) -> Option<Option<u64>> {
    if field == b"*" {
        Some(None)
    } else {
        Some(Some(std::str::from_utf8(field).ok()?.parse().ok()?))
    }
}

fn parse_walk_step_field(line: Line<'_>, field: &[u8], output: &mut Vec<RawWalkStep>) -> bool {
    if field.is_empty() {
        return false;
    }

    let mut i = 0usize;
    while i < field.len() {
        let strand = match field[i] {
            b'>' => Strand::Forward,
            b'<' => Strand::Reverse,
            _ => return false,
        };
        let name_start = i + 1;
        i = memchr::memchr2(b'>', b'<', &field[name_start..])
            .map_or(field.len(), |offset| name_start + offset);
        if i == name_start {
            return false;
        }
        output.push(RawWalkStep {
            name_range: line.range(&field[name_start..i]),
            strand,
        });
    }
    true
}

// ── Name resolution ──────────────────────────────────────────────────────────

fn canonical_decimal_id(name: &[u8]) -> Option<usize> {
    if name.is_empty() || (name.len() > 1 && name[0] == b'0') {
        return None;
    }
    name.iter().try_fold(0usize, |id, &digit| {
        digit
            .is_ascii_digit()
            .then(|| digit - b'0')
            .and_then(|digit| id.checked_mul(10)?.checked_add(digit as usize))
    })
}

/// Dense decimal names resolve through a direct index instead of hashing.
/// Returns None when a name is not a canonical decimal or the ids are sparse,
/// and Err with the first segment whose id repeats an earlier segment's.
fn build_numeric_name_index(
    segments: &[Segment],
    parallel: bool,
) -> Option<std::result::Result<Vec<usize>, usize>> {
    let id =
        |segment: &Segment| canonical_decimal_id(segment.name.as_bytes()).unwrap_or(usize::MAX);
    // usize::MAX marks a non-decimal name; it also fails the density check.
    let ids: Vec<usize> = if parallel {
        segments.par_iter().map(id).collect()
    } else {
        segments.iter().map(id).collect()
    };
    let max_id = ids.iter().copied().max().unwrap_or(0);
    // Sparse or very large identifiers should use the hash index.
    if max_id > segments.len().saturating_mul(4).saturating_add(1024) {
        return None;
    }
    let mut index = vec![usize::MAX; max_id.checked_add(1)?];
    for (segment, id) in ids.into_iter().enumerate() {
        if index[id] != usize::MAX {
            return Some(Err(segment));
        }
        index[id] = segment;
    }
    Some(Ok(index))
}

enum NameIndexError {
    Duplicate(usize),
    Cancelled(anyhow::Error),
}

fn build_name_index(
    segments: &[Segment],
    cancel: &AtomicBool,
) -> std::result::Result<AHashMap<Arc<str>, usize>, NameIndexError> {
    let mut index = AHashMap::with_capacity(segments.len());
    for (id, segment) in segments.iter().enumerate() {
        if id & 0xffff == 0 {
            check_cancelled(cancel).map_err(NameIndexError::Cancelled)?;
        }
        if index.insert(segment.name.clone(), id).is_some() {
            return Err(NameIndexError::Duplicate(id));
        }
    }
    Ok(index)
}

/// Builds the name index for names already known to be unique.
fn build_name_index_unchecked(segments: &[Segment]) -> AHashMap<Arc<str>, usize> {
    let mut index = AHashMap::with_capacity(segments.len());
    index.extend(
        segments
            .iter()
            .enumerate()
            .map(|(id, segment)| (segment.name.clone(), id)),
    );
    index
}

#[derive(Clone, Copy)]
enum NameLookup<'a> {
    Numeric(&'a [usize]),
    Hashed(&'a AHashMap<Arc<str>, usize>),
}

impl NameLookup<'_> {
    fn resolve(self, name: &[u8]) -> Option<usize> {
        match self {
            Self::Numeric(index) => {
                let id = canonical_decimal_id(name)?;
                index
                    .get(id)
                    .copied()
                    .filter(|&segment| segment != usize::MAX)
            }
            Self::Hashed(index) => index.get(std::str::from_utf8(name).ok()?).copied(),
        }
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use memmap2::MmapMut;

    fn mmap_from(bytes: &[u8]) -> Mmap {
        let mut mmap = MmapMut::map_anon(bytes.len().max(1)).unwrap();
        mmap[..bytes.len()].copy_from_slice(bytes);
        mmap.make_read_only().unwrap()
    }

    fn parse(bytes: &[u8]) -> GfaGraph {
        parse_gfa_bytes(mmap_from(bytes)).unwrap()
    }

    #[test]
    fn parses_hifiasm_read_depth() {
        let line = b"S\th1tg000001l\t*\tLN:i:9865\trd:i:3";
        let mut tags = Vec::new();
        let segment = parse_s_line(line, 0, line, 0, &mut tags).unwrap();

        assert_eq!(segment.length, 9865);
        assert_eq!(segment.depth, Some(3.0));
        assert_eq!(tags.len(), 2);
    }

    #[test]
    fn dp_takes_precedence_over_rd_regardless_of_tag_order() {
        for line in [
            b"S\tnode\t*\tDP:f:8.5\trd:i:3".as_slice(),
            b"S\tnode\t*\trd:i:3\tDP:f:8.5".as_slice(),
        ] {
            let mut tags = Vec::new();
            let segment = parse_s_line(line, 0, line, 0, &mut tags).unwrap();
            assert_eq!(segment.depth, Some(8.5));
        }
    }

    #[test]
    fn detects_header_version_and_preserves_generic_tags() {
        let graph = parse(b"H\tVN:Z:1.2\tTS:i:10\nS\ts1\tACGT\tFC:i:7\tKC:i:12\n");
        assert_eq!(graph.version, GfaVersion::Gfa1_2);
        assert_eq!(graph.headers.len(), 1);
        assert_eq!(graph.segments[0].id, 0);

        let header_tags = graph.record_tags(&graph.headers[0].tag_range);
        assert_eq!(header_tags.len(), 2);
        assert_eq!(graph.tag_value(&header_tags[0]), b"1.2");

        let segment_tags = graph.record_tags(&graph.segments[0].tag_range);
        assert!(segment_tags.iter().any(|tag| tag.name_eq(b"FC")));
        assert!(segment_tags.iter().any(|tag| tag.name_eq(b"KC")));
    }

    #[test]
    fn rejects_gfa2_instead_of_misparsing_segment_length_as_sequence() {
        let error = parse_gfa_bytes(mmap_from(b"H\tVN:Z:2.0\nS\ts1\t4\tACGT\n"))
            .err()
            .expect("GFA2 should be rejected");
        assert!(error.to_string().contains("GFA2"));

        let error = parse_gfa_bytes(mmap_from(b"S\ts1\t4\tACGT\n"))
            .err()
            .expect("unheaded GFA2 should be rejected");
        assert!(error.to_string().contains("GFA2"));
    }

    #[test]
    fn preserves_link_cigar_and_tags() {
        let graph = parse(b"H\tVN:Z:1.0\nS\ta\tAAAA\nS\tb\tAAAT\nL\ta\t+\tb\t-\t3M\tMQ:i:60\n");
        assert_eq!(graph.links.len(), 1);
        let link = &graph.links[0];
        assert_eq!(graph.link_overlap(link), b"3M");
        let link_tags = graph.record_tags(&link.tag_range);
        assert_eq!(link_tags.len(), 1);
        assert!(link_tags[0].name_eq(b"MQ"));
        assert_eq!(graph.tag_value(&link_tags[0]), b"60");
    }

    #[test]
    fn parses_jump_and_shortcut_tag() {
        let graph = parse(b"H\tVN:Z:1.2\nS\ta\tA\nS\tb\tT\nJ\ta\t+\tb\t-\t1000\tSC:i:1\n");
        assert_eq!(graph.jumps.len(), 1);
        let jump = &graph.jumps[0];
        assert_eq!(jump.distance, Some(1000));
        assert!(jump.shortcut);
        assert_eq!(jump.from, 0);
        assert_eq!(jump.to, 1);
    }

    #[test]
    fn parses_paths_with_link_and_jump_separators() {
        let graph = parse(b"H\tVN:Z:1.2\nS\ta\tA\nS\tb\tT\nS\tc\tG\nP\tp1\ta+,b-;c+\t1M,10J\n");
        assert_eq!(graph.paths.len(), 1);
        let steps = graph.path_steps(&graph.paths[0]);
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[0].segment, 0);
        assert_eq!(steps[0].connection_to_next, Some(PathConnection::Link));
        assert_eq!(steps[1].strand, Strand::Reverse);
        assert_eq!(steps[1].connection_to_next, Some(PathConnection::Jump));
        assert_eq!(steps[2].connection_to_next, None);
        assert_eq!(
            &graph.mmap[graph.paths[0].overlaps_range.clone()],
            b"1M,10J"
        );
    }

    #[test]
    fn resolves_dense_decimal_names_without_conflating_spelling() {
        let graph =
            parse(b"S\t1\tA\nS\t2\tT\nL\t1\t+\t2\t-\t0M\nP\tgood\t1+,2-\t*\nP\tbad\t01+\t*\n");
        assert_eq!(graph.links.len(), 1);
        assert_eq!(graph.links[0].from, 0);
        assert_eq!(graph.links[0].to, 1);
        assert_eq!(graph.paths.len(), 1);
        assert_eq!(graph.path_steps(&graph.paths[0])[1].segment, 1);
        assert_eq!(graph.diagnostics.len(), 1);
        assert_eq!(graph.diagnostics[0].line, 5);

        let graph = parse(b"S\t01\tA\nS\t1\tT\nP\tp\t01+,1+\t*\n");
        assert_eq!(graph.path_steps(&graph.paths[0])[0].segment, 0);
        assert_eq!(graph.path_steps(&graph.paths[0])[1].segment, 1);
    }

    #[test]
    fn parses_walk_metadata_and_orientation() {
        let graph = parse(
            b"H\tVN:Z:1.1\nS\ts11\tA\nS\ts12\tT\nS\ts13\tG\nW\tNA12878\t1\tchr1\t0\t11\t>s11<s12>s13\n",
        );
        assert_eq!(graph.walks.len(), 1);
        let walk = &graph.walks[0];
        assert_eq!(walk.sample_id.as_ref(), "NA12878");
        assert_eq!(walk.haplotype_index, 1);
        assert_eq!(walk.sequence_id.as_ref(), "chr1");
        assert_eq!(walk.sequence_start, Some(0));
        assert_eq!(walk.sequence_end, Some(11));
        let steps = graph.walk_steps(walk);
        assert_eq!(steps.len(), 3);
        assert_eq!(
            steps[0],
            OrientedSegment {
                segment: 0,
                strand: Strand::Forward
            }
        );
        assert_eq!(
            steps[1],
            OrientedSegment {
                segment: 1,
                strand: Strand::Reverse
            }
        );
        assert_eq!(
            steps[2],
            OrientedSegment {
                segment: 2,
                strand: Strand::Forward
            }
        );
    }

    #[test]
    fn parses_containment_and_preserves_cigar() {
        let graph = parse(
            b"H\tVN:Z:1.0\nS\tcontainer\tAAAAAA\nS\tinside\tAAA\nC\tcontainer\t-\tinside\t+\t2\t3M\tNM:i:0\n",
        );
        assert_eq!(graph.containments.len(), 1);
        let containment = &graph.containments[0];
        assert_eq!(containment.container, 0);
        assert_eq!(containment.contained, 1);
        assert_eq!(containment.position, 2);
        assert_eq!(containment.container_strand, Strand::Reverse);
        assert_eq!(graph.containment_overlap(containment), b"3M");
        assert_eq!(graph.record_tags(&containment.tag_range).len(), 1);
    }

    #[test]
    fn crlf_input_does_not_pollute_fields() {
        let graph = parse(b"H\tVN:Z:1.0\r\nS\ta\tACGT\r\n");
        assert_eq!(graph.version, GfaVersion::Gfa1_0);
        assert_eq!(graph.segment_sequence(&graph.segments[0]), b"ACGT");
    }

    #[test]
    fn recovers_empty_sequence_producer_dialect_with_warning() {
        let graph = parse(b"H\tVN:Z:1.0\nS\tcontig\t\tLN:i:8676\tDP:f:1.0\n");
        assert_eq!(graph.segments[0].length, 8676);
        assert_eq!(graph.sequence_segment_count, 0);
        assert_eq!(graph.diagnostics.len(), 1);
        assert_eq!(graph.diagnostics[0].line, 2);
        assert!(
            graph.diagnostics[0]
                .message
                .contains("Empty segment sequence")
        );
    }

    #[test]
    fn reports_malformed_records_and_unknown_references_with_line_numbers() {
        let graph = parse(b"# comment\nS\ta\tACGT\nS\tbroken\nL\ta\t?\ta\t+\t0M\nL\ta\t+\tmissing\t+\t0M\nP\tp\ta+,missing+\t*\nW\tsample\t0\tchr\t0\t4\t>missing\n");
        assert_eq!(graph.segments.len(), 1);
        assert!(graph.links.is_empty());
        assert!(graph.paths.is_empty());
        assert!(graph.walks.is_empty());
        assert_eq!(
            graph.diagnostics.iter().map(|d| d.line).collect::<Vec<_>>(),
            vec![3, 4, 5, 6, 7]
        );
        assert!(
            graph.diagnostics[0]
                .message
                .contains("missing required field")
        );
        assert!(graph.diagnostics[2].message.contains("unknown segment"));
        assert!(
            graph
                .diagnostic_summary()
                .unwrap()
                .contains("5 input warning")
        );
    }

    #[test]
    fn rejects_duplicate_names_instead_of_retargeting_links() {
        let error = parse_gfa_bytes(mmap_from(b"S\ta\tA\nS\ta\tG\n"))
            .err()
            .unwrap();
        assert!(
            error
                .to_string()
                .contains("Duplicate GFA segment name 'a' on line 2")
        );
    }

    #[test]
    fn malformed_required_fields_are_skipped_without_invented_defaults() {
        let graph = parse(b"S\ta\tA\nL\ta\t+\ta\t+\nL\ta\t++\ta\t+\t0M\nJ\ta\t+\ta\t+\tnonsense\nC\ta\t+\ta\t+\t0\tbogus\nW\ts\t0\tchr\t9\t2\t>a\n");
        assert_eq!(graph.diagnostics.len(), 5);
        assert!(
            graph.links.is_empty()
                && graph.jumps.is_empty()
                && graph.containments.is_empty()
                && graph.walks.is_empty()
        );
    }

    #[test]
    fn malformed_optional_values_do_not_corrupt_lengths_or_depth() {
        let graph = parse(b"S\ta\tACGT\tLN:i:99\tDP:f:NaN\nS\tb\t*\tLN:i:12\trd:f:-3\n");
        assert_eq!(graph.segments[0].length, 4);
        assert_eq!(graph.segments[1].length, 12);
        assert!(graph.segments.iter().all(|s| s.depth.is_none()));
        assert_eq!(graph.diagnostics.len(), 3);
    }

    #[test]
    fn retains_optional_path_and_walk_tags_and_names_with_commas() {
        let graph = parse(b"S\ta,b\tA\nS\tc\tC\nP\tp\ta,b+,c-\t*\tTP:Z:linear\nW\ts\t0\tchr\t0\t1\t>a,b\tXY:B:i,1,2\n");
        assert!(graph.diagnostics.is_empty());
        assert_eq!(graph.path_steps(&graph.paths[0]).len(), 2);
        let tag = &graph.record_tags(&graph.paths[0].tag_range)[0];
        assert_eq!(graph.tag_value(tag), b"linear");
        let tag = &graph.record_tags(&graph.walks[0].tag_range)[0];
        assert_eq!(graph.tag_value(tag), b"i,1,2");
    }

    #[test]
    fn statistics_do_not_overflow_for_large_declared_lengths() {
        let graph = parse(format!("S\ta\t*\tLN:i:{}\nS\tb\t*\tLN:i:2\n", usize::MAX).as_bytes());
        assert_eq!(graph.total_sequence_length(), usize::MAX);
        assert_eq!(graph.n50(), usize::MAX);
    }

    fn compressed(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn loads_gzip_and_concatenated_members_without_requiring_an_extension() {
        let mut input = tempfile::NamedTempFile::new().unwrap();
        input
            .write_all(&compressed(b"H\tVN:Z:1.0\nS\ta\tACGT\n"))
            .unwrap();
        input
            .write_all(&compressed(b"S\tb\tTT\nL\ta\t+\tb\t-\t0M\n"))
            .unwrap();
        input.flush().unwrap();
        let graph = parse_gfa(input.path()).unwrap();
        // The mapped decompressed data must remain alive after all source handles close.
        drop(input);
        assert_eq!(graph.segments.len(), 2);
        assert_eq!(graph.links.len(), 1);
        assert_eq!(graph.segment_sequence(&graph.segments[0]), b"ACGT");
        assert!(graph.diagnostics.is_empty());
    }

    #[test]
    fn rejects_corrupt_or_oversized_gzip_data() {
        let cancel = AtomicBool::new(false);
        let bytes = compressed(b"S\ta\tACGT\n");
        let error = decompress_gzip(bytes.as_slice(), &cancel, 4).unwrap_err();
        assert!(error.to_string().contains("safety limit"));
        let error = decompress_gzip(&bytes[..bytes.len() - 3], &cancel, 1024).unwrap_err();
        assert!(error.to_string().contains("decompress"));
    }

    #[test]
    fn cancellation_stops_parsing_and_decompression() {
        let cancelled = AtomicBool::new(true);
        let error = parse_gfa_bytes_with_control(mmap_from(b"S\ta\tA\n").into(), &cancelled)
            .err()
            .unwrap();
        assert!(error.to_string().contains("cancelled"));

        struct CancelOnRead<'a> {
            bytes: &'a [u8],
            cancel: &'a AtomicBool,
        }
        impl Read for CancelOnRead<'_> {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                let count = self.bytes.read(buffer)?;
                self.cancel.store(true, Ordering::Relaxed);
                Ok(count)
            }
        }
        let cancel = AtomicBool::new(false);
        let bytes = compressed(b"S\ta\tACGT\n");
        let error = decompress_gzip(
            CancelOnRead {
                bytes: &bytes,
                cancel: &cancel,
            },
            &cancel,
            1024,
        )
        .unwrap_err();
        assert!(error.to_string().contains("cancelled"));
    }

    #[test]
    fn owned_input_preserves_the_same_ranges_as_mmap() {
        let bytes = b"S\ta\tACGT\tDP:f:4\nS\tb\tTT\nL\ta\t+\tb\t+\t0M\n";
        let mapped = parse(bytes);
        let owned = parse_gfa_bytes_with_control(
            InputBytes::Owned(bytes.to_vec()),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(owned.segments.len(), mapped.segments.len());
        assert_eq!(owned.links.len(), mapped.links.len());
        assert_eq!(
            owned.segment_sequence(&owned.segments[0]),
            mapped.segment_sequence(&mapped.segments[0])
        );
        assert_eq!(owned.segments[0].depth, mapped.segments[0].depth);
    }

    #[test]
    fn warning_storage_is_bounded_and_non_gfa_input_is_rejected() {
        let mut input = b"S\ta\tA\n".to_vec();
        for _ in 0..(MAX_DIAGNOSTICS + 50) {
            input.extend_from_slice(b"S\tbroken\n");
        }
        let graph = parse(&input);
        assert_eq!(graph.diagnostics.len(), MAX_DIAGNOSTICS + 1);
        assert!(
            graph
                .diagnostics
                .last()
                .unwrap()
                .message
                .contains("omitted")
        );
        assert!(
            parse_gfa_bytes(mmap_from(b"not a GFA file\n"))
                .err()
                .unwrap()
                .to_string()
                .contains("No valid GFA segments")
        );
    }

    fn assert_same_graph(serial: &GfaGraph, chunked: &GfaGraph, context: &str) {
        assert_eq!(&serial.mmap[..], &chunked.mmap[..], "{context}: bytes");
        assert_eq!(serial.version, chunked.version, "{context}: version");
        assert_eq!(
            serial.diagnostics, chunked.diagnostics,
            "{context}: diagnostics"
        );
        assert_eq!(serial.headers, chunked.headers, "{context}: headers");
        assert_eq!(serial.segments, chunked.segments, "{context}: segments");
        assert_eq!(
            serial.sequence_segment_count, chunked.sequence_segment_count,
            "{context}: sequence count"
        );
        assert_eq!(serial.links, chunked.links, "{context}: links");
        assert_eq!(serial.jumps, chunked.jumps, "{context}: jumps");
        assert_eq!(
            serial.containments, chunked.containments,
            "{context}: containments"
        );
        assert_eq!(serial.paths, chunked.paths, "{context}: paths");
        assert_eq!(
            serial.path_steps, chunked.path_steps,
            "{context}: path steps"
        );
        assert_eq!(serial.walks, chunked.walks, "{context}: walks");
        assert_eq!(
            serial.walk_steps, chunked.walk_steps,
            "{context}: walk steps"
        );
        assert_eq!(serial.tags, chunked.tags, "{context}: tags");
        assert_eq!(
            serial.name_index, chunked.name_index,
            "{context}: name index"
        );
    }

    fn parse_with_chunks(bytes: &[u8], chunk_bytes: Option<usize>) -> Result<GfaGraph> {
        parse_gfa_bytes_chunked(
            InputBytes::Owned(bytes.to_vec()),
            &AtomicBool::new(false),
            chunk_bytes,
        )
    }

    #[test]
    fn chunked_parallel_parse_matches_serial_parse() {
        let mut many_warnings = b"S\ta\tA\n".to_vec();
        for i in 0..(MAX_DIAGNOSTICS + 20) {
            many_warnings.extend_from_slice(format!("S\tb{i}\tACGT\tbad\n").as_bytes());
            if i % 7 == 0 {
                many_warnings.extend_from_slice(b"L\ta\t+\tmissing\t-\t0M\n");
            }
        }
        many_warnings.extend_from_slice(b"P\tp\ta+,missing+\t*\n");
        let mut numeric = Vec::new();
        for i in 1..=300 {
            numeric.extend_from_slice(format!("S\t{i}\tAC\tKC:i:{}\n", i * 2).as_bytes());
        }
        for i in 1..300 {
            numeric.extend_from_slice(format!("L\t{i}\t+\t{}\t-\t1M\n", i + 1).as_bytes());
        }
        numeric.extend_from_slice(b"P\tp\t1+,2-;3+\t1M,5J\nW\ts\t0\tc\t0\t3\t>1<2>3\n");

        let fixtures: Vec<Vec<u8>> = vec![
            b"# comment\nH\tVN:Z:1.2\tTS:i:10\r\nS\ta\tACGT\tDP:f:2\tXX\r\n\r\nS\tb,c\t*\tLN:i:7\tKC:i:14\nS\tbroken\nL\ta\t+\tb,c\t-\t3M\tMQ:i:60\nJ\ta\t+\tb,c\t-\t1000\tSC:i:1\nJ\ta\t-\tb,c\t+\t*\nC\ta\t-\tb,c\t+\t2\t3M\tNM:i:0\nP\tp1\ta+,b,c-;a+\t1M,10J\tTP:Z:x\nP\tp2\t*\t*\nP\tp3\ta+,nope-\t*\nW\tNA1\t1\tchr1\t0\t11\t>a<b,c>a\tXY:B:i,1,2\nW\tNA1\t2\tchr1\t9\t2\t>a\nW\tNA1\t3\tchr1\t*\t*\t*\nL\ta\t+\tghost\t+\t0M\nJ\tghost\t+\ta\t+\t5\nC\tghost\t+\ta\t+\t0\t*\nx\tunknown record\nL\ta\t?\ta\t+\t0M\nS\tNODE_9_length_10_cov_3.5_ID_17\tACGTACGTAC\tdp:f:-1\n".to_vec(),
            b"S\ta\tA\nS\tb\tC\nS\ta\tG\nS\tb\tT\n".to_vec(),
            b"S\t1\tA\nS\t2\tC\nS\t1\tG\n".to_vec(),
            b"S\ta\tA\nS\tx\t4\tACGT\nS\ta\tG\n".to_vec(),
            b"S\ta\tA\nS\ta\tG\nS\tx\t4\tACGT\n".to_vec(),
            b"S\ta\tA\nL\ta\t+\ta\t-\t0M".to_vec(),
            b"not a GFA file\n".to_vec(),
            b"\n\n\n".to_vec(),
            many_warnings,
            numeric,
        ];
        for (index, fixture) in fixtures.iter().enumerate() {
            let serial = parse_with_chunks(fixture, None);
            for chunk_bytes in [1, 2, 7, 64, 1024] {
                let context = format!("fixture {index}, chunk size {chunk_bytes}");
                let chunked = parse_with_chunks(fixture, Some(chunk_bytes));
                match (&serial, &chunked) {
                    (Ok(serial), Ok(chunked)) => assert_same_graph(serial, chunked, &context),
                    (Err(serial), Err(chunked)) => {
                        assert_eq!(serial.to_string(), chunked.to_string(), "{context}")
                    }
                    _ => panic!(
                        "{context}: serial {:?} vs chunked {:?}",
                        serial.as_ref().err().map(ToString::to_string),
                        chunked.as_ref().err().map(ToString::to_string)
                    ),
                }
            }
        }
        // Spot-check that the fixtures exercise what they claim to.
        let graph = parse_with_chunks(&fixtures[0], Some(1)).unwrap();
        assert_eq!(graph.paths.len(), 1);
        assert_eq!(graph.walks.len(), 1);
        assert_eq!(graph.jumps.len(), 2);
        assert_eq!(graph.containments.len(), 1);
        assert!(graph.diagnostics.len() > 8);
        let error = parse_with_chunks(&fixtures[3], Some(1)).err().unwrap();
        assert!(error.to_string().contains("GFA2 input detected on line 2"));
        let error = parse_with_chunks(&fixtures[4], Some(1)).err().unwrap();
        assert!(
            error
                .to_string()
                .contains("Duplicate GFA segment name 'a' on line 2")
        );
        let error = parse_with_chunks(&fixtures[2], Some(3)).err().unwrap();
        assert!(
            error
                .to_string()
                .contains("Duplicate GFA segment name '1' on line 3")
        );
        let graph = parse_with_chunks(&fixtures[8], Some(5)).unwrap();
        assert_eq!(graph.diagnostics.len(), MAX_DIAGNOSTICS + 1);
    }

    #[test]
    fn chunk_boundaries_follow_newlines() {
        let bytes = b"ab\ncd\n\nef";
        for target in 1..12 {
            let ranges = split_into_chunks(bytes, target);
            assert_eq!(ranges.first().unwrap().start, 0);
            assert_eq!(ranges.last().unwrap().end, bytes.len());
            for pair in ranges.windows(2) {
                assert_eq!(pair[0].end, pair[1].start);
                assert_eq!(bytes[pair[0].end - 1], b'\n');
            }
        }
    }

    fn segment_depth(line: &[u8]) -> Option<f64> {
        parse_s_line(line, 0, line, 0, &mut Vec::new())
            .unwrap()
            .depth
    }

    #[test]
    fn derives_depth_from_kmer_and_fragment_counts() {
        assert_eq!(segment_depth(b"S\t1\tACGT\tKC:i:10"), Some(2.5));
        assert_eq!(segment_depth(b"S\t1\t*\tLN:i:20\tKC:i:10"), Some(0.5));
        assert_eq!(segment_depth(b"S\t1\tACGT\tFC:i:2"), Some(0.5));
        assert_eq!(segment_depth(b"S\t1\tACGT\tkc:f:6.0"), Some(1.5));
        // A count without a length cannot become a per-base depth.
        assert_eq!(segment_depth(b"S\t1\t*\tKC:i:10"), None);
        assert_eq!(segment_depth(b"S\t1\t*\tLN:i:0\tKC:i:10"), None);
    }

    #[test]
    fn derives_depth_from_assembler_names() {
        assert_eq!(segment_depth(b"S\tNODE_1_length_205_cov_4.5\t*"), Some(4.5));
        assert_eq!(
            segment_depth(b"S\tNODE_10530_length_682131_cov_19.0000_ID_21059\t*"),
            Some(19.0)
        );
        assert_eq!(
            segment_depth(b"S\tEDGE_3_length_56_cov_25\tACGT"),
            Some(25.0)
        );
        for name in [
            "NODE_1_length_205",
            "NODE_1_cov_",
            "NODE_1_cov_x",
            "NODE_1_cov_-4",
            "NODE_1_cov_inf",
            "NODE_1_cov_4.5.6",
            "cov_4",
            "12",
        ] {
            let line = format!("S\t{name}\t*");
            assert_eq!(segment_depth(line.as_bytes()), None, "{name}");
        }
    }

    #[test]
    fn coverage_sources_follow_precedence() {
        let name = "NODE_1_length_4_cov_9.0";
        let cases = [
            ("\tDP:f:1\tRD:i:2\tKC:i:12\tFC:i:16", 1.0),
            ("\tRD:i:2\tKC:i:12\tFC:i:16", 2.0),
            ("\tFC:i:16\tKC:i:12", 3.0),
            ("\tFC:i:16", 4.0),
            ("", 9.0),
            // Invalid higher-precedence tags fall through to the next source.
            ("\tDP:f:NaN\tKC:i:-4\tFC:i:16", 4.0),
            ("\tKC:Z:12", 9.0),
        ];
        for (tags, expected) in cases {
            let line = format!("S\t{name}\tACGT{tags}");
            assert_eq!(segment_depth(line.as_bytes()), Some(expected), "{tags}");
        }
    }

    #[test]
    fn new_coverage_sources_add_no_diagnostics() {
        let graph = parse(b"S\ta\tACGT\tKC:i:-1\tFC:f:nope\nS\tNODE_1_cov_x\t*\n");
        assert!(graph.diagnostics.is_empty());
        assert!(graph.segments.iter().all(|segment| segment.depth.is_none()));
    }

    #[test]
    fn fast_sequence_check_matches_byte_rule() {
        for byte in 0..=u8::MAX {
            let expected = byte.is_ascii_alphabetic() || matches!(byte, b'=' | b'.');
            for len in [1, 63, 64, 65, 130] {
                let mut sequence = vec![b'A'; len];
                sequence[len - 1] = byte;
                assert_eq!(valid_sequence(&sequence), expected, "byte {byte} len {len}");
                sequence[len - 1] = b'C';
                sequence[0] = byte;
                assert_eq!(valid_sequence(&sequence), expected, "byte {byte} len {len}");
            }
        }
        assert!(valid_sequence(b""));
    }
}
