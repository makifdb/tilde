//! Virtualized transcript layout and scrolling.
//!
//! The transcript is made of committed cell streams (possibly several, e.g.
//! inherited history + side-fork turns in `/btw`) followed by ephemeral tail
//! rows (streaming text, active tools, working indicator). Committed cells are
//! laid out lazily in fixed-size chunks, cached with a bounded LRU, and only
//! the chunks around the viewport are ever wrapped/parsed.
//!
//! Scroll position is anchored to a rendered row (cell/block + line or the
//! automatic blank separator before a block) instead of an offset from the
//! bottom. That keeps the reading position stable while output streams in,
//! when older history is prepended later, and across width/option changes.

use std::collections::HashMap;
use std::rc::Rc;

use ratatui::text::Line;

use crate::markdown::{CopyMeta, LineLink};
use tcode_core::EditDiffStyle;

use super::{cell_lines, line_plain, stored_line_view, StoredLine, ToolVerbosity, TranscriptCell};

const CHUNK_CELLS: u64 = 16;
const MAX_CACHED_CHUNKS: usize = 96;
const MAX_CACHED_LINES: usize = 24_000;
/// Stable absolute id of the first cell in a fresh stream. The large headroom
/// lets older pages prepend cells without renumbering existing chunks/anchors.
const CELL_ID_BASE: u64 = 1 << 40;
/// How close to the first loaded row triggers an older-history request.
const NEAR_TOP_ROWS: usize = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LayoutConfig {
    pub width: usize,
    pub expanded: bool,
    pub verbosity: ToolVerbosity,
    pub show_reasoning: bool,
    pub edit_diff_style: EditDiffStyle,
    pub hyperlinks: bool,
    pub theme_generation: u64,
}

#[derive(Debug)]
struct CellBlock {
    id: u64,
    lines: Vec<StoredLine>,
}

#[derive(Debug)]
struct ChunkLayout {
    blocks: Vec<CellBlock>,
}

#[derive(Debug)]
struct CachedChunk {
    layout: Rc<ChunkLayout>,
    tick: u64,
    lines: usize,
    /// Absolute id one past the last cell covered when this layout was built.
    /// A partially filled tail chunk grows as cells append and must be rebuilt.
    built_end: u64,
}

/// Bounded, lazily populated layout cache for one committed cell stream.
///
/// Cells are addressed by a stable absolute id: `base_id + index` into the
/// current retained slice. Appends keep ids stable; dropping cells from the
/// front advances `base_id` and evicts only the affected partial chunk.
#[derive(Debug)]
pub(crate) struct CellChunkCache {
    config: Option<LayoutConfig>,
    base_id: u64,
    chunks: HashMap<u64, CachedChunk>,
    tick: u64,
    cached_lines: usize,
}

impl Clone for CellChunkCache {
    fn clone(&self) -> Self {
        // Cloning a modal/test view should not duplicate potentially large
        // wrapped-line caches; configuration and base ids are preserved.
        Self {
            config: self.config,
            base_id: self.base_id,
            chunks: HashMap::new(),
            tick: 0,
            cached_lines: 0,
        }
    }
}

impl Default for CellChunkCache {
    fn default() -> Self {
        Self {
            config: None,
            base_id: CELL_ID_BASE,
            chunks: HashMap::new(),
            tick: 0,
            cached_lines: 0,
        }
    }
}

impl CellChunkCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn prepend(&mut self, count: usize) -> bool {
        if count == 0 {
            return true;
        }
        let count = count as u64;
        if self.base_id < count {
            return false;
        }
        let old_base = self.base_id;
        self.base_id -= count;
        // Chunks starting at or after the old base keep their absolute ids and
        // content. Only a partially retained chunk that started below the old
        // base can now include newly prepended cells and must be rebuilt.
        let mut removed_lines = 0usize;
        self.chunks.retain(|chunk_id, entry| {
            let start = chunk_id.saturating_mul(CHUNK_CELLS);
            if start >= old_base {
                true
            } else {
                removed_lines = removed_lines.saturating_add(entry.lines);
                false
            }
        });
        self.cached_lines = self.cached_lines.saturating_sub(removed_lines);
        true
    }

    pub(crate) fn base_id(&self) -> u64 {
        self.base_id
    }

    /// Invalidates cached layouts covering cells beyond `cells_len` after the
    /// retained stream is truncated at the back.
    pub(crate) fn truncate_back(&mut self, cells_len: usize) {
        let end_id = self.base_id.saturating_add(cells_len as u64);
        let mut removed_lines = 0usize;
        self.chunks.retain(|chunk_id, entry| {
            let start = chunk_id.saturating_mul(CHUNK_CELLS);
            let valid = start < end_id && entry.built_end <= end_id;
            if !valid {
                removed_lines = removed_lines.saturating_add(entry.lines);
            }
            valid
        });
        self.cached_lines = self.cached_lines.saturating_sub(removed_lines);
    }

    /// Clears cached layouts and resets ids after the source was replaced.
    pub(crate) fn reset(&mut self) {
        self.base_id = CELL_ID_BASE;
        self.chunks.clear();
        self.tick = 0;
        self.cached_lines = 0;
    }

    /// Drops the first `count` source cells.
    pub(crate) fn drain_front(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        self.base_id = self.base_id.saturating_add(count as u64);
        let base = self.base_id;
        let mut removed_lines = 0usize;
        self.chunks.retain(|chunk_id, entry| {
            let start = chunk_id.saturating_mul(CHUNK_CELLS);
            if start >= base {
                true
            } else {
                removed_lines = removed_lines.saturating_add(entry.lines);
                false
            }
        });
        self.cached_lines = self.cached_lines.saturating_sub(removed_lines);
    }

    fn ensure_config(&mut self, config: LayoutConfig) {
        if self.config != Some(config) {
            self.chunks.clear();
            self.cached_lines = 0;
            self.config = Some(config);
        }
    }

    #[cfg(test)]
    pub(crate) fn cached_chunk_count(&self) -> usize {
        self.chunks.len()
    }

    #[cfg(test)]
    pub(crate) fn cached_line_count(&self) -> usize {
        self.cached_lines
    }

    fn get_chunk(&mut self, chunk_id: u64, cells: &[TranscriptCell]) -> Option<Rc<ChunkLayout>> {
        let config = self.config?;
        let base = self.base_id;
        let end_id = base.saturating_add(cells.len() as u64);
        let chunk_start = chunk_id.saturating_mul(CHUNK_CELLS);
        let chunk_end = chunk_start.saturating_add(CHUNK_CELLS);
        if cells.is_empty() || chunk_start >= end_id || chunk_end <= base {
            return None;
        }
        let expected_end = chunk_end.min(end_id);
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if let Some(entry) = self.chunks.get_mut(&chunk_id) {
            if entry.built_end == expected_end {
                entry.tick = tick;
                return Some(Rc::clone(&entry.layout));
            }
        }
        if let Some(stale) = self.chunks.remove(&chunk_id) {
            self.cached_lines = self.cached_lines.saturating_sub(stale.lines);
        }
        let start = chunk_start.max(base) - base;
        let end = chunk_end.min(end_id) - base;
        let mut blocks = Vec::new();
        for (offset, cell) in cells[start as usize..end as usize].iter().enumerate() {
            if matches!(cell, TranscriptCell::Reasoning { .. }) && !config.show_reasoning {
                continue;
            }
            let lines = cell_lines(
                cell,
                config.width,
                config.expanded,
                config.verbosity,
                config.edit_diff_style,
                config.hyperlinks,
            );
            if lines.is_empty() {
                continue;
            }
            blocks.push(CellBlock {
                id: base + start + offset as u64,
                lines,
            });
        }
        let layout = Rc::new(ChunkLayout { blocks });
        let line_count: usize = layout.blocks.iter().map(|block| block.lines.len()).sum();
        self.chunks.insert(
            chunk_id,
            CachedChunk {
                layout: Rc::clone(&layout),
                tick,
                lines: line_count,
                built_end: expected_end,
            },
        );
        self.cached_lines = self.cached_lines.saturating_add(line_count);
        while self.chunks.len() > 1
            && (self.chunks.len() > MAX_CACHED_CHUNKS || self.cached_lines > MAX_CACHED_LINES)
        {
            let evict = self
                .chunks
                .iter()
                .filter(|(id, _)| **id != chunk_id)
                .min_by_key(|(_, entry)| entry.tick)
                .map(|(id, _)| *id);
            let Some(evict) = evict else {
                break;
            };
            if let Some(entry) = self.chunks.remove(&evict) {
                self.cached_lines = self.cached_lines.saturating_sub(entry.lines);
            }
        }
        Some(layout)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlockKey {
    Cell { stream: usize, id: u64 },
    Tail { kind: TailKind },
}

/// Stable identity for a transient tail block. Tail parts are rebuilt on every
/// frame, so a reading anchor has to address them by kind instead of by
/// position in the tail list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TailKind {
    Live,
    Working,
    BtwReasoning,
    BtwLive,
    BtwTool(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RowKind {
    Line(usize),
    Separator,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RowAnchor {
    pub block: BlockKey,
    pub kind: RowKind,
}

#[derive(Clone, Debug)]
pub(crate) struct TailPart {
    pub kind: TailKind,
    pub lines: Rc<Vec<StoredLine>>,
    pub connect_auto: bool,
}

impl TailPart {
    pub(crate) fn new(kind: TailKind, lines: Vec<StoredLine>, connect_auto: bool) -> Self {
        Self {
            kind,
            lines: Rc::new(lines),
            connect_auto,
        }
    }

    pub(crate) fn from_rc(kind: TailKind, lines: Rc<Vec<StoredLine>>, connect_auto: bool) -> Self {
        Self {
            kind,
            lines,
            connect_auto,
        }
    }
}

pub(crate) struct CellSection<'a> {
    pub cells: &'a [TranscriptCell],
    pub cache: &'a mut CellChunkCache,
}

impl<'a> CellSection<'a> {
    pub(crate) fn new(cells: &'a [TranscriptCell], cache: &'a mut CellChunkCache) -> Self {
        Self { cells, cache }
    }
}

struct TailEntry {
    kind: TailKind,
    lines: Rc<Vec<StoredLine>>,
    connect_auto: bool,
}

enum BlockLines {
    Chunk {
        layout: Rc<ChunkLayout>,
        index: usize,
    },
    Tail {
        lines: Rc<Vec<StoredLine>>,
    },
}

impl BlockLines {
    fn slice(&self) -> &[StoredLine] {
        match self {
            Self::Chunk { layout, index } => &layout.blocks[*index].lines,
            Self::Tail { lines } => lines.as_slice(),
        }
    }
}

struct BlockData {
    key: BlockKey,
    lines: BlockLines,
    connect_auto: bool,
}

impl BlockData {
    fn lines(&self) -> &[StoredLine] {
        self.lines.slice()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScrollPos {
    Latest,
    Reading(RowAnchor),
}

#[derive(Clone, Debug)]
pub(crate) struct TranscriptScroll {
    pos: ScrollPos,
    /// Rows to move up (positive) or down (negative) on the next render.
    pending: isize,
    /// Top row of the last rendered viewport, used to freeze selection.
    last_top: Option<RowAnchor>,
    /// True while the viewport is temporarily frozen for a mouse selection.
    frozen_for_selection: bool,
    /// Anchor rewrite from a tail block to the cells that replaced it.
    tail_remap: Vec<TailRemap>,
}

/// Where a row of a vanishing tail block ended up once the streamed content was
/// committed into cells.
#[derive(Clone, Debug)]
pub(crate) struct TailRemap {
    pub(crate) from: TailKind,
    /// Rows the source tail block had while it was held.
    pub(crate) source_rows: usize,
    pub(crate) targets: Vec<TailTarget>,
}

#[derive(Clone, Debug)]
pub(crate) struct TailTarget {
    pub(crate) key: BlockKey,
    /// Rows in the target block that precede the first source row.
    pub(crate) lead_rows: usize,
}

impl Default for TranscriptScroll {
    fn default() -> Self {
        Self::new()
    }
}

impl TranscriptScroll {
    pub(crate) fn new() -> Self {
        Self {
            pos: ScrollPos::Latest,
            pending: 0,
            last_top: None,
            frozen_for_selection: false,
            tail_remap: Vec::new(),
        }
    }

    pub(crate) fn reset(&mut self) {
        self.pos = ScrollPos::Latest;
        self.pending = 0;
        self.last_top = None;
        self.frozen_for_selection = false;
        self.tail_remap.clear();
    }

    pub(crate) fn up(&mut self, lines: usize) {
        self.frozen_for_selection = false;
        self.pending = self
            .pending
            .saturating_add(lines.min(isize::MAX as usize) as isize);
    }

    pub(crate) fn down(&mut self, lines: usize) {
        self.frozen_for_selection = false;
        self.pending = self
            .pending
            .saturating_sub(lines.min(isize::MAX as usize) as isize);
        if matches!(self.pos, ScrollPos::Latest) && self.pending < 0 {
            self.pending = 0;
        }
    }

    /// Keeps the viewport fixed while a mouse selection is in progress.
    pub(crate) fn freeze_for_selection(&mut self) {
        if matches!(self.pos, ScrollPos::Latest) && self.pending == 0 {
            if let Some(top) = self.last_top {
                self.pos = ScrollPos::Reading(top);
                self.frozen_for_selection = true;
            }
        }
    }

    /// Restores latest-follow behavior after a selection ends or is cancelled.
    pub(crate) fn finish_selection(&mut self) {
        if self.frozen_for_selection {
            self.frozen_for_selection = false;
            self.pos = ScrollPos::Latest;
            self.pending = 0;
        }
    }

    /// Rewrites the reading anchor from a vanishing tail block to the cells
    /// that now hold the same content. Ignored unless the reader is anchored in
    /// that tail block.
    pub(crate) fn set_tail_remap(&mut self, remap: TailRemap) {
        if matches!(self.pos, ScrollPos::Reading(anchor) if anchor.block == BlockKey::Tail { kind: remap.from })
        {
            self.tail_remap.push(remap);
        }
    }

    pub(crate) fn is_latest(&self) -> bool {
        matches!(self.pos, ScrollPos::Latest)
    }

    /// True when the reader deliberately left the newest output. A selection
    /// freeze holds the tail in place but has not scrolled away.
    pub(crate) fn is_scrolled_away(&self) -> bool {
        !self.is_latest() && !self.frozen_for_selection
    }

    /// Tail block kind the reader is anchored in, if any.
    pub(crate) fn reading_tail_kind(&self) -> Option<TailKind> {
        match self.pos {
            ScrollPos::Reading(RowAnchor {
                block: BlockKey::Tail { kind },
                ..
            }) => Some(kind),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn last_top(&self) -> Option<RowAnchor> {
        self.last_top
    }
}

pub(crate) struct TranscriptSequence<'a> {
    config: LayoutConfig,
    sections: Vec<CellSection<'a>>,
    tail: Vec<TailEntry>,
}

impl<'a> TranscriptSequence<'a> {
    pub(crate) fn new(
        config: LayoutConfig,
        mut sections: Vec<CellSection<'a>>,
        tail: Vec<TailPart>,
    ) -> Self {
        for section in &mut sections {
            section.cache.ensure_config(config);
        }
        let tail = tail
            .into_iter()
            .map(|part| TailEntry {
                kind: part.kind,
                lines: part.lines,
                connect_auto: part.connect_auto,
            })
            .collect();
        Self {
            config,
            sections,
            tail,
        }
    }

    fn cell_chunk(&mut self, stream: usize, chunk_id: u64) -> Option<Rc<ChunkLayout>> {
        let config = self.config;
        let section = self.sections.get_mut(stream)?;
        section.cache.ensure_config(config);
        section.cache.get_chunk(chunk_id, section.cells)
    }

    fn cell_chunk_range(&self, stream: usize) -> Option<(u64, u64)> {
        let section = self.sections.get(stream)?;
        if section.cells.is_empty() {
            return None;
        }
        let base = section.cache.base_id();
        let end = base.saturating_add(section.cells.len() as u64 - 1);
        Some((base / CHUNK_CELLS, end / CHUNK_CELLS))
    }

    fn get_block(&mut self, key: BlockKey) -> Option<BlockData> {
        match key {
            BlockKey::Cell { stream, id } => {
                let layout = self.cell_chunk(stream, id / CHUNK_CELLS)?;
                let index = layout
                    .blocks
                    .binary_search_by_key(&id, |block| block.id)
                    .ok()?;
                Some(BlockData {
                    key,
                    lines: BlockLines::Chunk { layout, index },
                    connect_auto: true,
                })
            }
            BlockKey::Tail { kind } => {
                let entry = self.tail_index(kind).map(|index| &self.tail[index])?;
                if entry.lines.is_empty() {
                    return None;
                }
                Some(BlockData {
                    key,
                    lines: BlockLines::Tail {
                        lines: Rc::clone(&entry.lines),
                    },
                    connect_auto: entry.connect_auto,
                })
            }
        }
    }

    fn tail_index(&self, kind: TailKind) -> Option<usize> {
        self.tail.iter().position(|entry| entry.kind == kind)
    }

    fn block_rows(&mut self, key: BlockKey) -> usize {
        self.get_block(key)
            .map(|block| block.lines().len())
            .unwrap_or(0)
    }

    fn first_block_in_stream(&mut self, stream: usize) -> Option<BlockKey> {
        let (min_chunk, max_chunk) = self.cell_chunk_range(stream)?;
        for chunk_id in min_chunk..=max_chunk {
            if let Some(layout) = self.cell_chunk(stream, chunk_id) {
                if let Some(block) = layout.blocks.first() {
                    return Some(BlockKey::Cell {
                        stream,
                        id: block.id,
                    });
                }
            }
        }
        None
    }

    fn last_block_in_stream(&mut self, stream: usize) -> Option<BlockKey> {
        let (min_chunk, max_chunk) = self.cell_chunk_range(stream)?;
        for chunk_id in (min_chunk..=max_chunk).rev() {
            if let Some(layout) = self.cell_chunk(stream, chunk_id) {
                if let Some(block) = layout.blocks.last() {
                    return Some(BlockKey::Cell {
                        stream,
                        id: block.id,
                    });
                }
            }
        }
        None
    }

    fn first_block(&mut self) -> Option<BlockKey> {
        for stream in 0..self.sections.len() {
            if let Some(key) = self.first_block_in_stream(stream) {
                return Some(key);
            }
        }
        for part in 0..self.tail.len() {
            if !self.tail[part].lines.is_empty() {
                return Some(BlockKey::Tail {
                    kind: self.tail[part].kind,
                });
            }
        }
        None
    }

    fn last_block(&mut self) -> Option<BlockKey> {
        for part in (0..self.tail.len()).rev() {
            if !self.tail[part].lines.is_empty() {
                return Some(BlockKey::Tail {
                    kind: self.tail[part].kind,
                });
            }
        }
        for stream in (0..self.sections.len()).rev() {
            if let Some(key) = self.last_block_in_stream(stream) {
                return Some(key);
            }
        }
        None
    }

    fn last_section_block(&mut self) -> Option<BlockKey> {
        for stream in (0..self.sections.len()).rev() {
            if let Some(key) = self.last_block_in_stream(stream) {
                return Some(key);
            }
        }
        None
    }

    fn prev_block(&mut self, key: BlockKey) -> Option<BlockKey> {
        match key {
            BlockKey::Cell { stream, id } => {
                let chunk_id = id / CHUNK_CELLS;
                if let Some(layout) = self.cell_chunk(stream, chunk_id) {
                    match layout.blocks.binary_search_by_key(&id, |block| block.id) {
                        Ok(index) if index > 0 => {
                            return Some(BlockKey::Cell {
                                stream,
                                id: layout.blocks[index - 1].id,
                            });
                        }
                        Ok(_) => {}
                        Err(index) if index > 0 => {
                            return Some(BlockKey::Cell {
                                stream,
                                id: layout.blocks[index - 1].id,
                            });
                        }
                        Err(_) => {}
                    }
                }
                if let Some((min_chunk, max_chunk)) = self.cell_chunk_range(stream) {
                    let mut chunk_id = chunk_id.min(max_chunk);
                    while chunk_id > min_chunk {
                        chunk_id -= 1;
                        if let Some(layout) = self.cell_chunk(stream, chunk_id) {
                            if let Some(block) = layout.blocks.last() {
                                return Some(BlockKey::Cell {
                                    stream,
                                    id: block.id,
                                });
                            }
                        }
                    }
                }
                for prev_stream in (0..stream).rev() {
                    if let Some(key) = self.last_block_in_stream(prev_stream) {
                        return Some(key);
                    }
                }
                None
            }
            BlockKey::Tail { kind } => {
                if let Some(index) = self.tail_index(kind) {
                    for prev_part in (0..index).rev() {
                        if !self.tail[prev_part].lines.is_empty() {
                            return Some(BlockKey::Tail {
                                kind: self.tail[prev_part].kind,
                            });
                        }
                    }
                }
                for stream in (0..self.sections.len()).rev() {
                    if let Some(key) = self.last_block_in_stream(stream) {
                        return Some(key);
                    }
                }
                None
            }
        }
    }

    fn next_block(&mut self, key: BlockKey) -> Option<BlockKey> {
        match key {
            BlockKey::Cell { stream, id } => {
                let chunk_id = id / CHUNK_CELLS;
                if let Some(layout) = self.cell_chunk(stream, chunk_id) {
                    match layout.blocks.binary_search_by_key(&id, |block| block.id) {
                        Ok(index) if index + 1 < layout.blocks.len() => {
                            return Some(BlockKey::Cell {
                                stream,
                                id: layout.blocks[index + 1].id,
                            });
                        }
                        Ok(_) => {}
                        Err(index) if index < layout.blocks.len() => {
                            return Some(BlockKey::Cell {
                                stream,
                                id: layout.blocks[index].id,
                            });
                        }
                        Err(_) => {}
                    }
                }
                if let Some((_, max_chunk)) = self.cell_chunk_range(stream) {
                    let mut chunk_id = chunk_id.saturating_add(1);
                    while chunk_id <= max_chunk {
                        if let Some(layout) = self.cell_chunk(stream, chunk_id) {
                            if let Some(block) = layout.blocks.first() {
                                return Some(BlockKey::Cell {
                                    stream,
                                    id: block.id,
                                });
                            }
                        }
                        chunk_id = chunk_id.saturating_add(1);
                    }
                }
                for next_stream in stream + 1..self.sections.len() {
                    if let Some(key) = self.first_block_in_stream(next_stream) {
                        return Some(key);
                    }
                }
                for part in 0..self.tail.len() {
                    if !self.tail[part].lines.is_empty() {
                        return Some(BlockKey::Tail {
                            kind: self.tail[part].kind,
                        });
                    }
                }
                None
            }
            BlockKey::Tail { kind } => {
                let index = self.tail_index(kind)?;
                for next_part in index.saturating_add(1)..self.tail.len() {
                    if !self.tail[next_part].lines.is_empty() {
                        return Some(BlockKey::Tail {
                            kind: self.tail[next_part].kind,
                        });
                    }
                }
                None
            }
        }
    }

    fn nearest_block_in_stream(&mut self, stream: usize, id: u64) -> Option<BlockKey> {
        let (min_chunk, max_chunk) = self.cell_chunk_range(stream)?;
        let chunk_id = (id / CHUNK_CELLS).clamp(min_chunk, max_chunk);
        if let Some(layout) = self.cell_chunk(stream, chunk_id) {
            if let Some(block) = layout.blocks.iter().find(|block| block.id >= id) {
                return Some(BlockKey::Cell {
                    stream,
                    id: block.id,
                });
            }
            for next_chunk in chunk_id.saturating_add(1)..=max_chunk {
                if let Some(layout) = self.cell_chunk(stream, next_chunk) {
                    if let Some(block) = layout.blocks.first() {
                        return Some(BlockKey::Cell {
                            stream,
                            id: block.id,
                        });
                    }
                }
            }
            if let Some(block) = layout.blocks.last() {
                return Some(BlockKey::Cell {
                    stream,
                    id: block.id,
                });
            }
        }
        for chunk in chunk_id.saturating_add(1)..=max_chunk {
            if let Some(layout) = self.cell_chunk(stream, chunk) {
                if let Some(block) = layout.blocks.first() {
                    return Some(BlockKey::Cell {
                        stream,
                        id: block.id,
                    });
                }
            }
        }
        for chunk in (min_chunk..chunk_id).rev() {
            if let Some(layout) = self.cell_chunk(stream, chunk) {
                if let Some(block) = layout.blocks.last() {
                    return Some(BlockKey::Cell {
                        stream,
                        id: block.id,
                    });
                }
            }
        }
        None
    }

    fn separator_before(&mut self, block: &BlockData) -> bool {
        if !block.connect_auto {
            return false;
        }
        let Some(first) = block.lines().first() else {
            return false;
        };
        if first.spans.is_empty() {
            return false;
        }
        let Some(prev_key) = self.prev_block(block.key) else {
            return false;
        };
        let Some(prev) = self.get_block(prev_key) else {
            return false;
        };
        prev.lines()
            .last()
            .is_some_and(|line| !line.spans.is_empty())
    }

    fn first_row(&mut self) -> Option<RowAnchor> {
        let key = self.first_block()?;
        let block = self.get_block(key)?;
        let kind = if self.separator_before(&block) {
            RowKind::Separator
        } else {
            RowKind::Line(0)
        };
        Some(RowAnchor { block: key, kind })
    }

    fn last_row(&mut self) -> Option<RowAnchor> {
        let key = self.last_block()?;
        let block = self.get_block(key)?;
        let len = block.lines().len();
        if len == 0 {
            return None;
        }
        Some(RowAnchor {
            block: key,
            kind: RowKind::Line(len - 1),
        })
    }

    fn prev_block_last_row(&mut self, key: BlockKey) -> Option<RowAnchor> {
        let prev_key = self.prev_block(key)?;
        let prev = self.get_block(prev_key)?;
        let len = prev.lines().len();
        if len == 0 {
            return None;
        }
        Some(RowAnchor {
            block: prev_key,
            kind: RowKind::Line(len - 1),
        })
    }

    fn prev_row(&mut self, pos: RowAnchor) -> Option<RowAnchor> {
        let block = self.get_block(pos.block)?;
        let len = block.lines().len();
        if len == 0 {
            return None;
        }
        match pos.kind {
            RowKind::Line(index) if index > 0 => Some(RowAnchor {
                block: pos.block,
                kind: RowKind::Line(index.min(len - 1) - 1),
            }),
            RowKind::Line(_) => {
                if self.separator_before(&block) {
                    Some(RowAnchor {
                        block: pos.block,
                        kind: RowKind::Separator,
                    })
                } else {
                    self.prev_block_last_row(pos.block)
                }
            }
            RowKind::Separator => self.prev_block_last_row(pos.block),
        }
    }

    fn next_row(&mut self, pos: RowAnchor) -> Option<RowAnchor> {
        let block = self.get_block(pos.block)?;
        let len = block.lines().len();
        if len == 0 {
            return None;
        }
        match pos.kind {
            RowKind::Line(index) if index + 1 < len => Some(RowAnchor {
                block: pos.block,
                kind: RowKind::Line(index + 1),
            }),
            RowKind::Line(_) => {
                let next_key = self.next_block(pos.block)?;
                let next = self.get_block(next_key)?;
                let kind = if self.separator_before(&next) {
                    RowKind::Separator
                } else {
                    RowKind::Line(0)
                };
                Some(RowAnchor {
                    block: next_key,
                    kind,
                })
            }
            RowKind::Separator => Some(RowAnchor {
                block: pos.block,
                kind: RowKind::Line(0),
            }),
        }
    }

    fn latest_top(&mut self, height: usize) -> Option<RowAnchor> {
        let mut row = self.last_row()?;
        for _ in 1..height.max(1) {
            match self.prev_row(row) {
                Some(prev) => row = prev,
                None => break,
            }
        }
        Some(row)
    }

    fn resolve_anchor(&mut self, anchor: RowAnchor) -> Option<RowAnchor> {
        if let Some(block) = self.get_block(anchor.block) {
            let len = block.lines().len();
            if len == 0 {
                return None;
            }
            let kind = match anchor.kind {
                RowKind::Line(index) => RowKind::Line(index.min(len - 1)),
                RowKind::Separator => {
                    if self.separator_before(&block) {
                        RowKind::Separator
                    } else {
                        RowKind::Line(0)
                    }
                }
            };
            return Some(RowAnchor {
                block: anchor.block,
                kind,
            });
        }
        match anchor.block {
            BlockKey::Cell { stream, id } => {
                let key = self.nearest_block_in_stream(stream, id).or_else(|| {
                    for next_stream in stream + 1..self.sections.len() {
                        if let Some(key) = self.first_block_in_stream(next_stream) {
                            return Some(key);
                        }
                    }
                    for prev_stream in (0..stream).rev() {
                        if let Some(key) = self.last_block_in_stream(prev_stream) {
                            return Some(key);
                        }
                    }
                    None
                })?;
                let block = self.get_block(key)?;
                let kind = if self.separator_before(&block) {
                    RowKind::Separator
                } else {
                    RowKind::Line(0)
                };
                Some(RowAnchor { block: key, kind })
            }
            BlockKey::Tail { .. } => {
                // The tail part vanished while the reader was anchored in it: the
                // streamed text was committed to cells, or the running indicator
                // stopped. Stay in reading mode and clamp to the nearest
                // surviving row instead of jumping to the latest output.
                let key = self
                    .tail
                    .iter()
                    .rev()
                    .find(|entry| !entry.lines.is_empty())
                    .map(|entry| BlockKey::Tail { kind: entry.kind })
                    .or_else(|| self.last_section_block())?;
                let len = self.block_rows(key);
                if len == 0 {
                    return None;
                }
                Some(RowAnchor {
                    block: key,
                    kind: RowKind::Line(len - 1),
                })
            }
        }
    }

    /// Maps a row of a tail block that was just committed into cells onto the
    /// row of the replacing cell blocks, keeping the reader on the same text.
    fn apply_tail_remap(&mut self, anchor: RowAnchor, remap: &TailRemap) -> Option<RowAnchor> {
        let mut rows = Vec::with_capacity(remap.targets.len());
        let mut remaining = remap.source_rows;
        for (index, target) in remap.targets.iter().enumerate() {
            let take = if index + 1 == remap.targets.len() {
                remaining
            } else {
                let block_len = self.block_rows(target.key);
                block_len.saturating_sub(target.lead_rows).min(remaining)
            };
            rows.push(take);
            remaining = remaining.saturating_sub(take);
        }
        match anchor.kind {
            RowKind::Separator => {
                let target = remap
                    .targets
                    .iter()
                    .find(|target| self.block_rows(target.key) > 0)?;
                Some(RowAnchor {
                    block: target.key,
                    kind: RowKind::Line(0),
                })
            }
            RowKind::Line(source_row) => {
                let mut offset = 0usize;
                for (index, target) in remap.targets.iter().enumerate() {
                    let block_len = self.block_rows(target.key);
                    if block_len == 0 {
                        continue;
                    }
                    let take = rows[index];
                    let last = index + 1 == remap.targets.len();
                    if last || source_row < offset + take {
                        let within = source_row
                            .saturating_sub(offset)
                            .min(take.saturating_sub(1));
                        let row = (target.lead_rows + within).min(block_len - 1);
                        return Some(RowAnchor {
                            block: target.key,
                            kind: RowKind::Line(row),
                        });
                    }
                    offset += take;
                }
                None
            }
        }
    }

    fn at_top_within(&mut self, top: RowAnchor, margin: usize) -> bool {
        let mut cursor = top;
        for _ in 0..=margin {
            match self.prev_row(cursor) {
                Some(prev) => cursor = prev,
                None => return true,
            }
        }
        false
    }

    /// Renders up to `height` rows starting at `top`. Returns the rendered
    /// lines, the plain-text rows (for selection), and whether the viewport
    /// reached the end of the transcript before filling.
    ///
    /// `collect_links` is false unless hyperlinks are on; building a link list
    /// per visible row was copied into every frame for terminals that never
    /// read it.
    fn render_rows(
        &mut self,
        top: RowAnchor,
        height: usize,
        width: usize,
        collect_links: bool,
    ) -> RenderedRows {
        let mut lines = Vec::with_capacity(height);
        let mut rows = Vec::with_capacity(height);
        let mut links = if collect_links {
            Vec::with_capacity(height)
        } else {
            Vec::new()
        };
        let mut copy = Vec::with_capacity(height);
        let mut visible_cells: Vec<(usize, u64, u64)> = Vec::new();
        let mut cursor = Some(top);
        let mut current_key = None;
        let mut current_block: Option<BlockData> = None;
        let mut row = 0usize;
        while row < height {
            let Some(pos) = cursor else {
                break;
            };
            if let BlockKey::Cell { stream, id } = pos.block {
                if let Some((_, min, max)) = visible_cells
                    .iter_mut()
                    .find(|(seen_stream, _, _)| *seen_stream == stream)
                {
                    *min = (*min).min(id);
                    *max = (*max).max(id);
                } else {
                    visible_cells.push((stream, id, id));
                }
            }
            match pos.kind {
                RowKind::Separator => {
                    let blank = StoredLine::blank();
                    let view = stored_line_view(&blank, width);
                    rows.push(line_plain(&view, width));
                    if collect_links {
                        links.push(Vec::new());
                    }
                    copy.push(CopyMeta::default());
                    lines.push(view);
                }
                RowKind::Line(index) => {
                    if current_key != Some(pos.block) {
                        current_key = Some(pos.block);
                        current_block = self.get_block(pos.block);
                    }
                    let Some(block) = current_block.as_ref() else {
                        break;
                    };
                    let Some(stored) = block.lines().get(index) else {
                        break;
                    };
                    let view = stored_line_view(stored, width);
                    rows.push(line_plain(&view, width));
                    if collect_links {
                        links.push(stored.links.clone());
                    }
                    copy.push(stored.copy);
                    lines.push(view);
                }
            }
            row += 1;
            cursor = self.next_row(pos);
        }
        let reached_end = cursor.is_none();
        (lines, rows, links, copy, reached_end, visible_cells)
    }
}

type RenderedRows = (
    Vec<Line<'static>>,
    Vec<String>,
    Vec<Vec<LineLink>>,
    Vec<CopyMeta>,
    bool,
    Vec<(usize, u64, u64)>,
);

pub(crate) struct RenderedTranscript {
    pub lines: Vec<Line<'static>>,
    pub rows: Vec<String>,
    pub links: Vec<Vec<LineLink>>,
    pub copy: Vec<CopyMeta>,
    pub near_top: bool,
    pub visible_cell_ranges: Vec<(usize, u64, u64)>,
}

fn render_latest(
    seq: &mut TranscriptSequence<'_>,
    scroll: &mut TranscriptScroll,
    height: usize,
    width: usize,
) -> RenderedTranscript {
    let Some(latest) = seq.latest_top(height) else {
        scroll.reset();
        return RenderedTranscript {
            lines: Vec::new(),
            rows: Vec::new(),
            links: Vec::new(),
            copy: Vec::new(),
            near_top: true,
            visible_cell_ranges: Vec::new(),
        };
    };
    let (lines, rows, links, copy, _, visible_cell_ranges) =
        seq.render_rows(latest, height, width, seq.config.hyperlinks);
    let short = rows.len() < height;
    scroll.pos = ScrollPos::Latest;
    scroll.last_top = Some(latest);
    scroll.tail_remap.clear();
    RenderedTranscript {
        lines,
        rows,
        links,
        copy,
        near_top: short,
        visible_cell_ranges,
    }
}

pub(crate) fn render_viewport(
    seq: &mut TranscriptSequence<'_>,
    scroll: &mut TranscriptScroll,
    height: usize,
    width: usize,
) -> RenderedTranscript {
    let height = height.max(1);
    if seq.first_row().is_none() {
        scroll.pos = ScrollPos::Latest;
        scroll.pending = 0;
        scroll.last_top = None;
        scroll.tail_remap.clear();
        return RenderedTranscript {
            lines: Vec::new(),
            rows: Vec::new(),
            links: Vec::new(),
            copy: Vec::new(),
            near_top: true,
            visible_cell_ranges: Vec::new(),
        };
    }

    // A tail block that was committed into cells last frame: move the reading
    // anchor onto the cell rows that hold the same text. The remap stays armed
    // while the target cells are not rendered yet.
    if !scroll.tail_remap.is_empty() {
        let remaps = std::mem::take(&mut scroll.tail_remap);
        if let ScrollPos::Reading(anchor) = scroll.pos {
            let mut pending_remaps = Vec::new();
            let mut applied = false;
            for remap in remaps {
                if anchor.block != (BlockKey::Tail { kind: remap.from }) {
                    continue;
                }
                match seq.apply_tail_remap(anchor, &remap) {
                    Some(remapped) => {
                        scroll.pos = ScrollPos::Reading(remapped);
                        applied = true;
                        break;
                    }
                    None => pending_remaps.push(remap),
                }
            }
            if !applied {
                scroll.tail_remap = pending_remaps;
            }
        }
    }

    let pending = std::mem::take(&mut scroll.pending);
    let scrolled_down = pending < 0;
    let mut top: Option<RowAnchor> = None;
    match scroll.pos {
        ScrollPos::Latest => {
            if pending > 0 {
                let Some(mut candidate) = seq.latest_top(height) else {
                    scroll.reset();
                    return RenderedTranscript {
                        lines: Vec::new(),
                        rows: Vec::new(),
                        links: Vec::new(),
                        copy: Vec::new(),
                        near_top: false,
                        visible_cell_ranges: Vec::new(),
                    };
                };
                let mut moved = 0usize;
                for _ in 0..pending as usize {
                    match seq.prev_row(candidate) {
                        Some(prev) => {
                            candidate = prev;
                            moved += 1;
                        }
                        None => break,
                    }
                }
                if moved > 0 {
                    top = Some(candidate);
                    scroll.pos = ScrollPos::Reading(candidate);
                }
            }
        }
        ScrollPos::Reading(anchor) => {
            let Some(mut candidate) = seq.resolve_anchor(anchor) else {
                return render_latest(seq, scroll, height, width);
            };
            if pending > 0 {
                for _ in 0..pending as usize {
                    match seq.prev_row(candidate) {
                        Some(prev) => candidate = prev,
                        None => break,
                    }
                }
            } else if pending < 0 {
                let mut at_end = false;
                for _ in 0..pending.unsigned_abs() {
                    match seq.next_row(candidate) {
                        Some(next) => candidate = next,
                        None => {
                            at_end = true;
                            break;
                        }
                    }
                }
                if at_end {
                    return render_latest(seq, scroll, height, width);
                }
            }
            top = Some(candidate);
        }
    }

    let Some(top) = top else {
        return render_latest(seq, scroll, height, width);
    };
    let (lines, rows, links, copy, reached_end, visible_cell_ranges) =
        seq.render_rows(top, height, width, seq.config.hyperlinks);
    if reached_end && (rows.len() < height || scrolled_down) {
        // Scrolled down into the last screen, or the anchor is invalid after
        // a resize/content shrink: bottom-align and follow latest output.
        // A selection freeze at the bottom (pending == 0) stays anchored.
        return render_latest(seq, scroll, height, width);
    }
    scroll.pos = ScrollPos::Reading(top);
    scroll.last_top = Some(top);
    let near_top = seq.at_top_within(top, NEAR_TOP_ROWS);
    RenderedTranscript {
        lines,
        rows,
        links,
        copy,
        near_top,
        visible_cell_ranges,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        append_cell_lines, line_plain, stored_line_view, theme, transcript_lines, Style,
        ToolVerbosity, TranscriptCell,
    };
    use ratatui::text::Span;

    fn sample_cells() -> Vec<TranscriptCell> {
        vec![
            TranscriptCell::User {
                text: "hello user with a sentence that wraps at narrow widths".into(),
                attachments: Vec::new(),
            },
            TranscriptCell::Markdown {
                text: "# Title\n\nparagraph with `code` and enough words to need wrapping".into(),
                dim: false,
            },
            TranscriptCell::Blank,
            TranscriptCell::Reasoning {
                text: "hidden thought".into(),
            },
            TranscriptCell::Markdown {
                text: "second **answer**".into(),
                dim: true,
            },
            TranscriptCell::Notice {
                text: "notice wrapping text across the line".into(),
                style: Style::default(),
                wrap: true,
            },
            TranscriptCell::Notice {
                text: "pre\nformatted".into(),
                style: Style::default(),
                wrap: false,
            },
            TranscriptCell::Reasoning {
                text: "visible thought".into(),
            },
            TranscriptCell::Blank,
            TranscriptCell::Markdown {
                text: "tail".into(),
                dim: false,
            },
        ]
    }

    fn config(width: usize, show_reasoning: bool) -> LayoutConfig {
        LayoutConfig {
            width,
            expanded: false,
            verbosity: ToolVerbosity::Quiet,
            show_reasoning,
            edit_diff_style: EditDiffStyle::Current,
            hyperlinks: false,
            theme_generation: theme::generation(),
        }
    }

    fn numbered_cells(count: usize) -> Vec<TranscriptCell> {
        (0..count)
            .map(|index| TranscriptCell::Markdown {
                text: format!("cell {index}"),
                dim: false,
            })
            .collect()
    }

    fn render_full(
        cells: &[TranscriptCell],
        tail: Vec<TailPart>,
        config: LayoutConfig,
    ) -> (Vec<String>, Vec<Line<'static>>, CellChunkCache) {
        let mut cache = CellChunkCache::new();
        let mut scroll = TranscriptScroll::new();
        let mut sequence =
            TranscriptSequence::new(config, vec![CellSection::new(cells, &mut cache)], tail);
        let height = 10_000;
        let view = render_viewport(&mut sequence, &mut scroll, height, config.width);
        (view.rows, view.lines, cache)
    }

    #[test]
    fn virtual_full_render_matches_legacy_transcript_lines() {
        let cells = sample_cells();
        for width in [24usize, 60] {
            for show_reasoning in [true, false] {
                for verbosity in [ToolVerbosity::Quiet, ToolVerbosity::Full] {
                    for expanded in [false, true] {
                        let config = LayoutConfig {
                            width,
                            expanded,
                            verbosity,
                            show_reasoning,
                            edit_diff_style: EditDiffStyle::Current,
                            hyperlinks: false,
                            theme_generation: theme::generation(),
                        };
                        let expected_stored =
                            transcript_lines(&cells, width, expanded, verbosity, show_reasoning);
                        let expected_lines: Vec<Line<'static>> = expected_stored
                            .iter()
                            .map(|line| stored_line_view(line, width))
                            .collect();
                        let expected_rows: Vec<String> = expected_lines
                            .iter()
                            .map(|line| line_plain(line, width))
                            .collect();
                        let (rows, lines, _) = render_full(&cells, Vec::new(), config);
                        assert_eq!(rows, expected_rows, "width={width}");
                        assert_eq!(lines, expected_lines, "width={width}");
                    }
                }
            }
        }
    }

    #[test]
    fn tail_parts_follow_auto_and_direct_connection_rules() {
        let cells = sample_cells();
        let config = config(40, true);
        let direct = TailPart::new(
            TailKind::Live,
            vec![StoredLine::plain("direct line", Style::default())],
            false,
        );
        let auto_one = TailPart::new(
            TailKind::Working,
            vec![StoredLine::plain("auto one", Style::default())],
            true,
        );
        let auto_two = TailPart::new(
            TailKind::BtwTool(0),
            vec![StoredLine::plain("auto two", Style::default())],
            true,
        );
        let tail = vec![direct.clone(), auto_one.clone(), auto_two.clone()];
        let (virtual_rows, _, _) = render_full(&cells, tail, config);

        let mut expected = transcript_lines(
            &cells,
            config.width,
            config.expanded,
            config.verbosity,
            config.show_reasoning,
        );
        expected.extend(direct.lines.iter().cloned());
        append_cell_lines(&mut expected, auto_one.lines.to_vec());
        append_cell_lines(&mut expected, auto_two.lines.to_vec());
        let expected_rows: Vec<String> = expected
            .iter()
            .map(|line| line_plain(&stored_line_view(line, config.width), config.width))
            .collect();
        assert_eq!(virtual_rows, expected_rows);
    }

    #[test]
    fn links_are_only_collected_when_hyperlinks_are_enabled() {
        let cells = vec![TranscriptCell::Markdown {
            text: "see [docs](https://example.com) for details".into(),
            dim: false,
        }];
        let mut cache = CellChunkCache::new();
        let mut scroll = TranscriptScroll::new();
        let render = |config: LayoutConfig,
                      cache: &mut CellChunkCache,
                      scroll: &mut TranscriptScroll| {
            let mut sequence =
                TranscriptSequence::new(config, vec![CellSection::new(&cells, cache)], Vec::new());
            render_viewport(&mut sequence, scroll, 20, config.width).links
        };
        let with_links = render(
            LayoutConfig {
                hyperlinks: true,
                ..config(40, true)
            },
            &mut cache,
            &mut scroll,
        );
        assert!(
            with_links.iter().any(|row| !row.is_empty()),
            "enabled hyperlinks must report link spans"
        );
        let without_links = render(config(40, true), &mut cache, &mut scroll);
        assert!(
            without_links.iter().all(Vec::is_empty),
            "disabled hyperlinks must skip building link spans"
        );
    }

    #[test]
    fn scrolling_up_and_down_matches_full_transcript_slices() {
        let cells = numbered_cells(100);
        let config = config(40, true);
        let (full_rows, _, _) = render_full(&cells, Vec::new(), config);
        let height = 8usize;
        let mut cache = CellChunkCache::new();
        let mut scroll = TranscriptScroll::new();
        let render = |cells: &[TranscriptCell],
                      cache: &mut CellChunkCache,
                      scroll: &mut TranscriptScroll| {
            let mut sequence =
                TranscriptSequence::new(config, vec![CellSection::new(cells, cache)], Vec::new());
            render_viewport(&mut sequence, scroll, height, config.width).rows
        };

        let bottom = render(&cells, &mut cache, &mut scroll);
        assert_eq!(bottom, full_rows[full_rows.len() - height..]);
        assert!(scroll.is_latest());

        scroll.up(3);
        let up3 = render(&cells, &mut cache, &mut scroll);
        assert_eq!(
            up3,
            full_rows[full_rows.len() - height - 3..full_rows.len() - 3]
        );
        assert!(!scroll.is_latest());

        scroll.up(10);
        let up13 = render(&cells, &mut cache, &mut scroll);
        assert_eq!(
            up13,
            full_rows[full_rows.len() - height - 13..full_rows.len() - 13]
        );

        scroll.down(5);
        let back8 = render(&cells, &mut cache, &mut scroll);
        assert_eq!(
            back8,
            full_rows[full_rows.len() - height - 8..full_rows.len() - 8]
        );

        scroll.up(10_000);
        let top = render(&cells, &mut cache, &mut scroll);
        assert_eq!(top, full_rows[..height]);

        scroll.down(10_000);
        let bottom_again = render(&cells, &mut cache, &mut scroll);
        assert_eq!(bottom_again, full_rows[full_rows.len() - height..]);
        assert!(scroll.is_latest());
    }

    #[test]
    fn reading_anchor_is_stable_while_new_cells_stream_in() {
        let mut cells = numbered_cells(60);
        let config = config(40, true);
        let height = 10usize;
        let mut cache = CellChunkCache::new();
        let mut scroll = TranscriptScroll::new();
        let render = |cells: &[TranscriptCell],
                      cache: &mut CellChunkCache,
                      scroll: &mut TranscriptScroll| {
            let mut sequence =
                TranscriptSequence::new(config, vec![CellSection::new(cells, cache)], Vec::new());
            render_viewport(&mut sequence, scroll, height, config.width).rows
        };

        let _ = render(&cells, &mut cache, &mut scroll);
        scroll.up(7);
        let before = render(&cells, &mut cache, &mut scroll);
        assert!(!scroll.is_latest());

        cells.extend(numbered_cells(20).into_iter().map(|cell| match cell {
            TranscriptCell::Markdown { text, dim } => TranscriptCell::Markdown {
                text: text.replace("cell ", "new cell "),
                dim,
            },
            other => other,
        }));
        let after = render(&cells, &mut cache, &mut scroll);
        assert_eq!(after, before, "reading position moved while streaming");

        scroll.reset();
        let latest = render(&cells, &mut cache, &mut scroll);
        assert!(scroll.is_latest());
        assert!(latest.iter().any(|row| row.contains("new cell")));
    }

    #[test]
    fn committed_tail_remap_keeps_the_reader_on_the_same_rows() {
        let mut cells = numbered_cells(30);
        let config = config(40, true);
        let height = 12usize;
        let mut cache = CellChunkCache::new();
        let mut scroll = TranscriptScroll::new();
        let live: Vec<StoredLine> = (0..25)
            .map(|index| StoredLine::plain(format!("stream {index}"), Style::default()))
            .collect();
        let tail = || {
            vec![TailPart::from_rc(
                TailKind::Live,
                Rc::new(live.clone()),
                true,
            )]
        };
        let render = |cells: &[TranscriptCell],
                      tail: Vec<TailPart>,
                      cache: &mut CellChunkCache,
                      scroll: &mut TranscriptScroll| {
            let mut sequence =
                TranscriptSequence::new(config, vec![CellSection::new(cells, cache)], tail);
            render_viewport(&mut sequence, scroll, height, config.width).rows
        };

        let _ = render(&cells, tail(), &mut cache, &mut scroll);
        scroll.up(12);
        let before = render(&cells, tail(), &mut cache, &mut scroll);
        assert!(
            before.iter().any(|row| row.contains("stream")),
            "{before:?}"
        );
        assert!(!scroll.is_latest());

        // The streamed rows are committed into one cell block; the anchor moves
        // onto it row for row instead of snapping back to the latest rows.
        cells.push(TranscriptCell::Notice {
            text: (0..live.len())
                .map(|index| format!("stream {index}"))
                .collect::<Vec<_>>()
                .join("\n"),
            style: Style::default(),
            wrap: false,
        });
        let committed = BlockKey::Cell {
            stream: 0,
            id: cache.base_id() + (cells.len() - 1) as u64,
        };
        scroll.set_tail_remap(TailRemap {
            from: TailKind::Live,
            source_rows: live.len(),
            targets: vec![TailTarget {
                key: committed,
                lead_rows: 0,
            }],
        });
        let after = render(&cells, Vec::new(), &mut cache, &mut scroll);
        assert_eq!(after, before, "tail commit moved the reading position");
        assert!(matches!(scroll.pos, ScrollPos::Reading(anchor) if anchor.block == committed));

        // Only remaps for the tail the anchor sits in apply.
        scroll.reset();
        let _ = render(&cells, Vec::new(), &mut cache, &mut scroll);
        scroll.up(5);
        let top = render(&cells, Vec::new(), &mut cache, &mut scroll);
        scroll.set_tail_remap(TailRemap {
            from: TailKind::Working,
            source_rows: 1,
            targets: vec![TailTarget {
                key: committed,
                lead_rows: 0,
            }],
        });
        let after = render(&cells, Vec::new(), &mut cache, &mut scroll);
        assert_eq!(after, top);
    }

    #[test]
    fn selection_freeze_restores_latest_follow_on_release() {
        let mut cells = numbered_cells(40);
        let config = config(40, true);
        let height = 8usize;
        let mut cache = CellChunkCache::new();
        let mut scroll = TranscriptScroll::new();
        let render = |cells: &[TranscriptCell],
                      cache: &mut CellChunkCache,
                      scroll: &mut TranscriptScroll| {
            let mut sequence =
                TranscriptSequence::new(config, vec![CellSection::new(cells, cache)], Vec::new());
            render_viewport(&mut sequence, scroll, height, config.width).rows
        };

        let mut frozen_rows = render(&cells, &mut cache, &mut scroll);
        scroll.freeze_for_selection();
        assert!(!scroll.is_latest());
        cells.push(TranscriptCell::Markdown {
            text: "brand new output".into(),
            dim: false,
        });
        let while_frozen = render(&cells, &mut cache, &mut scroll);
        assert_eq!(while_frozen, frozen_rows);
        scroll.finish_selection();
        let after_release = render(&cells, &mut cache, &mut scroll);
        assert!(scroll.is_latest());
        assert_ne!(after_release, while_frozen);
        frozen_rows.clear();
        assert!(after_release
            .iter()
            .any(|row| row.contains("brand new output")));
    }

    #[test]
    fn resize_invalidates_layouts_but_keeps_anchor_block() {
        let cells = numbered_cells(80);
        let height = 8usize;
        let mut cache = CellChunkCache::new();
        let mut scroll = TranscriptScroll::new();
        let wide = config(60, true);
        {
            let mut sequence = TranscriptSequence::new(
                wide,
                vec![CellSection::new(&cells, &mut cache)],
                Vec::new(),
            );
            let _ = render_viewport(&mut sequence, &mut scroll, height, wide.width);
        }
        scroll.up(12);
        {
            let mut sequence = TranscriptSequence::new(
                wide,
                vec![CellSection::new(&cells, &mut cache)],
                Vec::new(),
            );
            let _ = render_viewport(&mut sequence, &mut scroll, height, wide.width);
        }
        let before = scroll.last_top().expect("anchor after scroll");
        let narrow = config(24, true);
        let mut sequence = TranscriptSequence::new(
            narrow,
            vec![CellSection::new(&cells, &mut cache)],
            Vec::new(),
        );
        let view = render_viewport(&mut sequence, &mut scroll, height, narrow.width);
        assert_eq!(view.rows.len(), height);
        let after = scroll.last_top().expect("anchor after resize");
        assert_eq!(before.block, after.block);
        assert!(
            cache.cached_line_count() < 100,
            "resize rebuilt too much eagerly: {}",
            cache.cached_line_count()
        );
    }

    #[test]
    fn cache_stays_bounded_and_latest_render_is_lazy() {
        let cells = numbered_cells(2_000);
        let config = config(50, true);
        let height = 20usize;
        let mut cache = CellChunkCache::new();
        let mut scroll = TranscriptScroll::new();
        let mut sequence = TranscriptSequence::new(
            config,
            vec![CellSection::new(&cells, &mut cache)],
            Vec::new(),
        );
        let view = render_viewport(&mut sequence, &mut scroll, height, config.width);
        assert_eq!(view.rows.len(), height);
        assert!(
            cache.cached_chunk_count() <= 4,
            "latest render laid out too many chunks: {}",
            cache.cached_chunk_count()
        );
        assert!(cache.cached_line_count() < 200);

        for _ in 0..80 {
            scroll.up(50);
            let mut sequence = TranscriptSequence::new(
                config,
                vec![CellSection::new(&cells, &mut cache)],
                Vec::new(),
            );
            let view = render_viewport(&mut sequence, &mut scroll, height, config.width);
            assert_eq!(view.rows.len(), height);
            assert!(
                cache.cached_chunk_count() <= MAX_CACHED_CHUNKS,
                "chunk cache exceeded bound: {}",
                cache.cached_chunk_count()
            );
            assert!(
                cache.cached_line_count() <= MAX_CACHED_LINES,
                "line cache exceeded bound: {}",
                cache.cached_line_count()
            );
        }
    }

    #[test]
    fn drain_front_keeps_remaining_chunks_consistent() {
        let mut cells = numbered_cells(70);
        let config = config(40, true);
        let height = 6usize;
        let mut cache = CellChunkCache::new();
        let mut scroll = TranscriptScroll::new();
        let render = |cells: &[TranscriptCell],
                      cache: &mut CellChunkCache,
                      scroll: &mut TranscriptScroll| {
            let mut sequence =
                TranscriptSequence::new(config, vec![CellSection::new(cells, cache)], Vec::new());
            render_viewport(&mut sequence, scroll, height, config.width).rows
        };
        let _ = render(&cells, &mut cache, &mut scroll);
        let initial_base = cache.base_id();
        cells.drain(..5);
        cache.drain_front(5);
        assert_eq!(cache.base_id(), initial_base + 5);
        cells.extend(numbered_cells(5).into_iter().map(|cell| match cell {
            TranscriptCell::Markdown { text, dim } => TranscriptCell::Markdown {
                text: text.replace("cell ", "appended "),
                dim,
            },
            other => other,
        }));
        let latest = render(&cells, &mut cache, &mut scroll);
        let expected = transcript_lines(&cells, config.width, false, config.verbosity, true);
        let expected_rows: Vec<String> = expected
            .iter()
            .map(|line| line_plain(&stored_line_view(line, config.width), config.width))
            .collect();
        assert_eq!(latest, expected_rows[expected_rows.len() - height..]);
    }

    #[test]
    fn truncate_back_keeps_cached_prefix_consistent() {
        let mut cells = numbered_cells(50);
        let config = config(40, true);
        let mut cache = CellChunkCache::new();
        let mut scroll = TranscriptScroll::new();
        let render = |cells: &[TranscriptCell],
                      cache: &mut CellChunkCache,
                      scroll: &mut TranscriptScroll| {
            let mut sequence =
                TranscriptSequence::new(config, vec![CellSection::new(cells, cache)], Vec::new());
            render_viewport(&mut sequence, scroll, 1_000, config.width).rows
        };
        let full_before = render(&cells, &mut cache, &mut scroll);
        let kept = 27usize;
        cells.truncate(kept);
        cache.truncate_back(kept);
        let after = render(&cells, &mut cache, &mut scroll);
        let expected = transcript_lines(&cells, config.width, false, config.verbosity, true);
        let expected_rows: Vec<String> = expected
            .iter()
            .map(|line| line_plain(&stored_line_view(line, config.width), config.width))
            .collect();
        assert_eq!(after, expected_rows);
        assert_eq!(after[..], full_before[..after.len()]);
    }

    #[test]
    fn hidden_reasoning_anchor_falls_back_to_nearest_block() {
        let cells = vec![
            TranscriptCell::Markdown {
                text: "before".into(),
                dim: false,
            },
            TranscriptCell::Reasoning {
                text: "secret".into(),
            },
            TranscriptCell::Markdown {
                text: "after".into(),
                dim: false,
            },
        ];
        let height = 2usize;
        let mut cache = CellChunkCache::new();
        let mut scroll = TranscriptScroll::new();
        let shown = config(40, true);
        {
            let mut sequence = TranscriptSequence::new(
                shown,
                vec![CellSection::new(&cells, &mut cache)],
                Vec::new(),
            );
            let _ = render_viewport(&mut sequence, &mut scroll, height, shown.width);
        }
        scroll.up(1);
        {
            let mut sequence = TranscriptSequence::new(
                shown,
                vec![CellSection::new(&cells, &mut cache)],
                Vec::new(),
            );
            let _ = render_viewport(&mut sequence, &mut scroll, height, shown.width);
        }
        let hidden = config(40, false);
        let mut sequence = TranscriptSequence::new(
            hidden,
            vec![CellSection::new(&cells, &mut cache)],
            Vec::new(),
        );
        let view = render_viewport(&mut sequence, &mut scroll, height, hidden.width);
        assert!(!view.rows.iter().any(|row| row.contains("secret")));
        assert!(view
            .rows
            .iter()
            .any(|row| row.contains("before") || row.contains("after")));
    }

    #[test]
    fn prepending_older_cells_preserves_anchor_and_viewport() {
        let mut cells = numbered_cells(60);
        let config = config(40, true);
        let height = 8usize;
        let mut cache = CellChunkCache::new();
        let mut scroll = TranscriptScroll::new();
        let render = |cells: &[TranscriptCell],
                      cache: &mut CellChunkCache,
                      scroll: &mut TranscriptScroll| {
            let mut sequence =
                TranscriptSequence::new(config, vec![CellSection::new(cells, cache)], Vec::new());
            render_viewport(&mut sequence, scroll, height, config.width)
        };

        let bottom = render(&cells, &mut cache, &mut scroll);
        assert!(!bottom.near_top);
        scroll.up(16);
        let before = render(&cells, &mut cache, &mut scroll);
        assert!(!before.near_top);
        let anchor_before = scroll.last_top().expect("reading anchor");
        let base_before = cache.base_id();

        let mut older = numbered_cells(20);
        for cell in &mut older {
            if let TranscriptCell::Markdown { text, .. } = cell {
                *text = text.replace("cell ", "older ");
            }
        }
        let added = older.len();
        older.append(&mut cells);
        cells = older;
        assert!(cache.prepend(added));
        assert_eq!(cache.base_id(), base_before - added as u64);

        let after = render(&cells, &mut cache, &mut scroll);
        assert_eq!(after.rows, before.rows, "prepending shifted the viewport");
        assert_eq!(
            scroll.last_top().expect("anchor after prepend").block,
            anchor_before.block
        );

        scroll.up(10_000);
        let top = render(&cells, &mut cache, &mut scroll);
        assert!(top.near_top);
        assert!(top.rows.iter().any(|row| row.contains("older")));
    }

    #[test]
    fn near_top_detection_triggers_only_when_reading_near_start() {
        let cells = numbered_cells(80);
        let config = config(40, true);
        let height = 8usize;
        let mut cache = CellChunkCache::new();
        let mut scroll = TranscriptScroll::new();
        let render = |cells: &[TranscriptCell],
                      cache: &mut CellChunkCache,
                      scroll: &mut TranscriptScroll| {
            let mut sequence =
                TranscriptSequence::new(config, vec![CellSection::new(cells, cache)], Vec::new());
            render_viewport(&mut sequence, scroll, height, config.width)
        };
        assert!(!render(&cells, &mut cache, &mut scroll).near_top);
        scroll.up(10_000);
        assert!(render(&cells, &mut cache, &mut scroll).near_top);

        let short = vec![TranscriptCell::Markdown {
            text: "only line".into(),
            dim: false,
        }];
        let mut short_cache = CellChunkCache::new();
        let mut short_scroll = TranscriptScroll::new();
        let mut sequence = TranscriptSequence::new(
            config,
            vec![CellSection::new(&short, &mut short_cache)],
            Vec::new(),
        );
        let view = render_viewport(&mut sequence, &mut short_scroll, height, config.width);
        assert!(
            view.near_top,
            "short latest viewport should request older history"
        );
    }

    #[test]
    fn style_spans_survive_virtualization() {
        let cells = vec![TranscriptCell::Notice {
            text: "colored".into(),
            style: Style::default().fg(ratatui::style::Color::Red),
            wrap: true,
        }];
        let config = config(30, true);
        let mut cache = CellChunkCache::new();
        let mut scroll = TranscriptScroll::new();
        let mut sequence = TranscriptSequence::new(
            config,
            vec![CellSection::new(&cells, &mut cache)],
            Vec::new(),
        );
        let view = render_viewport(&mut sequence, &mut scroll, 5, config.width);
        let line = view.lines.first().expect("rendered notice");
        assert_eq!(
            line.spans.first().map(|span: &Span<'_>| span.style.fg),
            Some(Some(ratatui::style::Color::Red))
        );
    }
}
