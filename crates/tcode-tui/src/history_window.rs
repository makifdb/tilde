//! Paged window over session history, shared by the main transcript and the
//! `/btw` modal.

use super::*;

/// One page of session messages delivered by the host.
pub(crate) struct HistoryPage<'a> {
    pub(crate) start_index: usize,
    pub(crate) end_index: usize,
    pub(crate) total: usize,
    pub(crate) has_more: bool,
    pub(crate) messages: &'a [Message],
}

/// The loaded slice of session history: rendered cells, the message range they
/// cover, and the paging state used to load and evict chunks at both ends.
#[derive(Debug, Clone)]
pub(crate) struct HistoryWindow {
    /// Session-message-derived transcript cells for the loaded range.
    pub(crate) cells: Vec<TranscriptCell>,
    pub(crate) cache: CellChunkCache,
    /// One-row notice shown after the history cells while newer pages are
    /// evicted and awaiting reload.
    pub(crate) placeholder_cells: Vec<TranscriptCell>,
    pub(crate) placeholder_cache: CellChunkCache,
    pub(crate) chunks: VecDeque<HistoryChunk>,
    pub(crate) start_index: usize,
    pub(crate) end_index: usize,
    pub(crate) total: usize,
    pub(crate) exhausted: bool,
    pub(crate) request: Option<u64>,
    pub(crate) request_seq: u64,
    /// Render counter used to order chunks by last visibility.
    pub(crate) frame_tick: u64,
}

impl HistoryWindow {
    pub(crate) fn new() -> Self {
        Self {
            cells: Vec::new(),
            cache: CellChunkCache::new(),
            placeholder_cells: Vec::new(),
            placeholder_cache: CellChunkCache::new(),
            chunks: VecDeque::new(),
            start_index: 0,
            end_index: 0,
            total: 0,
            exhausted: true,
            request: None,
            request_seq: 0,
            frame_tick: 0,
        }
    }

    /// Drops the loaded range. The request sequence and frame tick carry on, so
    /// a page requested before the reset can never match a later request.
    pub(crate) fn clear(&mut self) {
        self.cells.clear();
        self.cache.reset();
        self.placeholder_cells.clear();
        self.placeholder_cache.reset();
        self.chunks.clear();
        self.start_index = 0;
        self.end_index = 0;
        self.total = 0;
        self.exhausted = true;
        self.request = None;
    }

    pub(crate) fn install(
        &mut self,
        cells: Vec<TranscriptCell>,
        start_index: usize,
        end_index: usize,
        total: usize,
    ) {
        self.clear();
        let cell_count = cells.len();
        self.cells = cells;
        if start_index < total || cell_count > 0 {
            self.chunks.push_back(HistoryChunk {
                start_index,
                end_index,
                cell_count,
                last_used: self.frame_tick,
            });
        }
        self.start_index = start_index;
        self.end_index = end_index;
        self.total = total;
        self.exhausted = start_index == 0;
    }

    /// Stops paging in both directions; the loaded cells stay visible.
    pub(crate) fn stop_paging(&mut self) {
        self.exhausted = true;
        self.request = None;
        self.end_index = self.total;
        self.sync_placeholder();
    }

    /// Applies a requested page to whichever end it extends. Returns false when
    /// the page is stale or adds nothing.
    pub(crate) fn apply_page(
        &mut self,
        request_id: u64,
        page: HistoryPage<'_>,
        render: impl Fn(&[Message]) -> Vec<TranscriptCell>,
    ) -> bool {
        if self.request != Some(request_id) {
            return false;
        }
        self.request = None;
        if page.end_index == self.start_index {
            if page.start_index >= self.start_index {
                self.exhausted = true;
                return false;
            }
            self.prepend_page(&page, render(page.messages));
        } else if page.end_index > self.end_index
            && page.end_index <= self.total
            && self.end_index < self.total
        {
            let skip = self
                .end_index
                .saturating_sub(page.start_index)
                .min(page.messages.len());
            self.append_page(page.end_index, render(&page.messages[skip..]));
        } else {
            // The host clamped or the session changed under an old request.
            self.exhausted = !page.has_more || page.total == 0;
        }
        true
    }

    fn prepend_page(&mut self, page: &HistoryPage<'_>, mut cells: Vec<TranscriptCell>) {
        let added = cells.len();
        if added > 0 {
            cells.append(&mut self.cells);
            self.cells = cells;
            if !self.cache.prepend(added) {
                self.cache.reset();
            }
        }
        self.chunks.push_front(HistoryChunk {
            start_index: page.start_index,
            end_index: page.end_index,
            cell_count: added,
            last_used: self.frame_tick,
        });
        self.start_index = page.start_index;
        self.exhausted = !page.has_more || page.start_index == 0;
    }

    fn append_page(&mut self, end_index: usize, cells: Vec<TranscriptCell>) {
        self.chunks.push_back(HistoryChunk {
            start_index: self.end_index,
            end_index,
            cell_count: cells.len(),
            last_used: self.frame_tick,
        });
        self.cells.extend(cells);
        self.end_index = end_index;
        self.sync_placeholder();
    }

    /// Starts a request for the page before the loaded range. Returns the
    /// request id and the exclusive end index to load.
    pub(crate) fn begin_older_request(&mut self) -> Option<(u64, usize)> {
        if self.exhausted || self.request.is_some() || self.start_index == 0 {
            return None;
        }
        Some((self.next_request_id(), self.start_index))
    }

    /// Starts a request for the page after the loaded range.
    pub(crate) fn begin_newer_request(&mut self) -> Option<(u64, usize)> {
        if self.request.is_some() || self.end_index >= self.total {
            return None;
        }
        let end_index = self
            .end_index
            .saturating_add(HISTORY_PAGE_MESSAGES)
            .min(self.total);
        Some((self.next_request_id(), end_index))
    }

    /// Request ids skip 0 on wrap-around.
    fn next_request_id(&mut self) -> u64 {
        self.request_seq = self.request_seq.wrapping_add(1).max(1);
        self.request = Some(self.request_seq);
        self.request_seq
    }

    fn sync_placeholder(&mut self) {
        if self.end_index < self.total {
            if self.placeholder_cells.is_empty() {
                self.placeholder_cells.push(TranscriptCell::Notice {
                    text: "… loading newer history …".to_string(),
                    style: theme::muted(),
                    wrap: false,
                });
                self.placeholder_cache.reset();
            }
        } else if !self.placeholder_cells.is_empty() {
            self.placeholder_cells.clear();
            self.placeholder_cache.reset();
        }
    }

    /// Evicts off-screen chunks until the window fits its budget. `visible`
    /// lists `(stream, min id, max id)` of the rendered cells; history is
    /// stream 0.
    pub(crate) fn enforce_budget(&mut self, visible: &[(usize, u64, u64)]) -> bool {
        let visible = visible
            .iter()
            .find(|(stream, _, _)| *stream == 0)
            .map(|(_, min, max)| (*min, *max));
        self.touch_visible(visible);
        let mut changed = false;
        while self.over_budget() {
            match self.eviction_end(visible) {
                Some(ChunkEnd::Front) => self.evict_front(),
                Some(ChunkEnd::Back) => self.evict_back(),
                None => break,
            }
            changed = true;
        }
        changed
    }

    fn over_budget(&self) -> bool {
        self.chunks.len() > 1
            && (self.chunks.len() > MAX_LOADED_HISTORY_CHUNKS
                || self.cells.len() > MAX_LOADED_HISTORY_CELLS)
    }

    fn touch_visible(&mut self, visible: Option<(u64, u64)>) {
        let mut start = self.cache.base_id();
        for chunk in &mut self.chunks {
            if chunk_visible(start, chunk.cell_count, visible) {
                chunk.last_used = self.frame_tick;
            }
            start += chunk.cell_count as u64;
        }
    }

    /// Picks the least recently visible end that is off screen.
    fn eviction_end(&self, visible: Option<(u64, u64)>) -> Option<ChunkEnd> {
        let front = self.chunks.front()?;
        let back = self.chunks.back()?;
        if visible.is_none() {
            return Some(ChunkEnd::Front);
        }
        let base = self.cache.base_id();
        let back_start = base + self.cells.len().saturating_sub(back.cell_count) as u64;
        let front_visible = chunk_visible(base, front.cell_count, visible);
        let back_visible = chunk_visible(back_start, back.cell_count, visible);
        match (front_visible, back_visible) {
            (true, true) => None,
            (true, false) => Some(ChunkEnd::Back),
            (false, true) => Some(ChunkEnd::Front),
            (false, false) if back.last_used <= front.last_used => Some(ChunkEnd::Back),
            (false, false) => Some(ChunkEnd::Front),
        }
    }

    fn evict_front(&mut self) {
        let Some(chunk) = self.chunks.pop_front() else {
            return;
        };
        self.cells.drain(..chunk.cell_count);
        self.cache.drain_front(chunk.cell_count);
        self.start_index = chunk.end_index;
        if self.start_index > 0 {
            self.exhausted = false;
        }
    }

    fn evict_back(&mut self) {
        let Some(chunk) = self.chunks.pop_back() else {
            return;
        };
        let new_len = self.cells.len().saturating_sub(chunk.cell_count);
        self.cells.truncate(new_len);
        self.cache.truncate_back(new_len);
        self.end_index = chunk.start_index;
        self.sync_placeholder();
    }
}

enum ChunkEnd {
    Front,
    Back,
}

fn chunk_visible(start: u64, count: usize, visible: Option<(u64, u64)>) -> bool {
    let Some((visible_min, visible_max)) = visible else {
        return false;
    };
    count > 0 && start <= visible_max && start + count as u64 > visible_min
}
