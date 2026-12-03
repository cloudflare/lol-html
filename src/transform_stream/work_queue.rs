//! Output of the async rewriter's dispatcher, in document order: bytes, plus the work that
//! has to run before the bytes that follow it can be written.

use super::OutputSink;
use crate::AsciiCompatibleEncoding;
use crate::memory::{MemoryLimitExceededError, SharedMemoryLimiter};
use crate::rewritable_units::{AsyncContent, OutputPiece, TextChunk};
use std::collections::VecDeque;

/// A text chunk produced while async work was pending, or with an async text handler
/// active. Its handlers run when the async driver reaches it in the queue.
pub(crate) struct QueuedText<H> {
    pub text: TextChunk<'static>,
    /// Text handlers that were active when the chunk was produced. Handler activity
    /// changes as tags are matched, which can happen before the chunk is processed.
    pub handlers: H,
    /// Whether the chunk is output at all (`false` inside content removed by a handler).
    pub emit: bool,
}

pub(crate) enum WorkItem<H> {
    /// Output to forward as is. An empty item is the final chunk of the document.
    Bytes(Vec<u8>),
    Text(QueuedText<H>),
    /// Forwarded to the sink in order, so bytes before a `<meta charset>` change keep
    /// the old encoding.
    SetEncoding(AsciiCompatibleEncoding),
    /// Async streaming content, run when the driver reaches it. Not "pending work": it only
    /// produces output, so later handlers don't wait for it.
    AsyncContent(AsyncContent),
}

/// The dispatcher's [`OutputSink`] in async mode; drained by the async driver.
///
/// While text work is pending, every later handler invocation must wait for it (handlers
/// run one at a time, in document order), so the dispatcher checks
/// [`WorkQueue::has_pending_work()`] before running a handler synchronously.
///
/// Memory of queued text is charged to the rewriter's memory limiter: it is retained
/// input. Buffered output bytes are not: they are bounded by the output of a single
/// `write()` and are flushed before it returns.
///
/// # Graceful bail-out
///
/// When the driver fails on a queued item, the output of the bail-out handlers belongs
/// where the sync rewriter would have failed: before the rest of the queue, not after it.
/// [`WorkQueue::set_failure_point()`] records that position.
pub(crate) struct WorkQueue<H> {
    items: VecDeque<WorkItem<H>>,
    pending_text_count: usize,
    memory_limiter: SharedMemoryLimiter,
    /// Where bail-out handlers insert their output; at the end if `None`.
    failure_point: Option<usize>,
    /// Whether the driver keeps a copy of queued text while its handlers run, to output it
    /// unmodified if they fail (only needed for a graceful bail-out).
    keep_failed_text: bool,
}

impl<H> WorkQueue<H> {
    pub fn new(memory_limiter: SharedMemoryLimiter, keep_failed_text: bool) -> Self {
        Self {
            items: VecDeque::new(),
            pending_text_count: 0,
            memory_limiter,
            failure_point: None,
            keep_failed_text,
        }
    }

    #[inline]
    pub const fn keeps_failed_text(&self) -> bool {
        self.keep_failed_text
    }

    /// Called when the driver fails on the item it just took, after putting the item's
    /// partial output back at the front: `idx` is the position after that output.
    /// `unflushed` (the item's input, if it is to be output raw) goes there, with the
    /// bail-out handler output before it.
    pub fn set_failure_point(&mut self, idx: usize, unflushed: Vec<u8>) {
        if !unflushed.is_empty() {
            self.items.insert(idx, WorkItem::Bytes(unflushed));
        }
        self.failure_point = Some(idx);
    }

    /// Writes bail-out handler output at the failure point.
    pub fn insert_bail_out_output(&mut self, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }

        match &mut self.failure_point {
            Some(idx) => {
                self.items.insert(*idx, WorkItem::Bytes(bytes));
                *idx += 1;
            }
            None => self.handle_chunk(&bytes),
        }
    }

    #[inline]
    pub const fn has_pending_work(&self) -> bool {
        self.pending_text_count > 0
    }

    /// Fails without queueing if the text doesn't fit into the memory limit.
    pub fn push_text(&mut self, item: QueuedText<H>) -> Result<(), MemoryLimitExceededError> {
        self.memory_limiter
            .increase_usage(item.text.as_str().len())?;
        self.pending_text_count += 1;
        self.items.push_back(WorkItem::Text(item));

        Ok(())
    }

    /// Appends serialized output (see `collect_output()`).
    pub fn push_output(&mut self, pieces: Vec<OutputPiece>) {
        for piece in pieces {
            match piece {
                OutputPiece::Bytes(bytes) => self.handle_chunk(&bytes),
                OutputPiece::AsyncContent(content) => {
                    self.items.push_back(WorkItem::AsyncContent(content));
                }
            }
        }
    }

    /// Puts serialized output at the front of the queue, to be forwarded next: for the
    /// output of an item the driver has just taken.
    pub fn prepend_output(&mut self, pieces: Vec<OutputPiece>) {
        self.items.reserve(pieces.len());
        for piece in pieces.into_iter().rev() {
            self.items.push_front(match piece {
                OutputPiece::Bytes(bytes) => WorkItem::Bytes(bytes),
                OutputPiece::AsyncContent(content) => WorkItem::AsyncContent(content),
            });
        }
    }

    /// Takes the oldest item, releasing the memory charged for it.
    pub fn pop_front(&mut self) -> Option<WorkItem<H>> {
        let item = self.items.pop_front()?;

        if let WorkItem::Text(text) = &item {
            self.pending_text_count -= 1;
            self.memory_limiter.decrease_usage(text.text.as_str().len());
        }

        Some(item)
    }
}

impl<H> Drop for WorkQueue<H> {
    fn drop(&mut self) {
        // NOTE: release the memory of text that was never processed (e.g. the rewriter
        // was dropped in the middle of an async write).
        while self.pop_front().is_some() {}
    }
}

impl<H> OutputSink for WorkQueue<H> {
    /// Appends to the last bytes item when possible, so the driver forwards few, large
    /// chunks. The empty final chunk is kept as a separate item.
    fn handle_chunk(&mut self, chunk: &[u8]) {
        if !chunk.is_empty()
            && let Some(WorkItem::Bytes(bytes)) = self.items.back_mut()
            && !bytes.is_empty()
        {
            bytes.extend_from_slice(chunk);
        } else {
            self.items.push_back(WorkItem::Bytes(chunk.to_vec()));
        }
    }

    fn set_encoding(&mut self, new_encoding: AsciiCompatibleEncoding) {
        self.items.push_back(WorkItem::SetEncoding(new_encoding));
    }
}
