//! Compile-time selection between the sync dispatcher and the suspendable dispatcher of
//! the async rewriter.
//!
//! The dispatcher is generic over [`DispatchMode`]. With [`SyncMode`] every hook is a
//! constant `false`, so the sync rewriter compiles to the same code as before async
//! support existed.

use super::work_queue::{QueuedText, WorkQueue};
use super::{OutputSink, TransformController};
use crate::rewritable_units::{DocumentEnd, Serialize, TextChunk, Token, collect_output};
use crate::rewriter::RewritingError;
use std::future::Future;

/// A [`TransformController`] whose content handlers may be async.
///
/// The `&self` methods are called inside the parsing loop to decide whether a token must
/// be finished outside of it. The `async` methods are called by the async driver.
pub trait AsyncTransformController: TransformController {
    /// The text handlers active when a text chunk was produced; see [`QueuedText`].
    type TextHandlers;

    /// Whether finishing `token` (a start tag, end tag, comment or doctype) involves an
    /// async handler, so it must go through [`Self::handle_token_async()`].
    fn has_async_handlers_for(&self, token: &Token<'_>) -> bool;

    /// Whether any active text handler is async.
    fn has_async_text_handlers(&self) -> bool;

    fn active_text_handlers(&self) -> Self::TextHandlers;

    /// Async counterpart of [`TransformController::handle_token()`].
    ///
    /// The futures aren't `Send`: the async rewriter is single-threaded.
    fn handle_token_async(
        &mut self,
        token: &mut Token<'_>,
    ) -> impl Future<Output = Result<(), RewritingError>>;

    /// Runs `handlers` (captured by [`Self::active_text_handlers()`]) on a queued chunk.
    fn handle_text_async(
        &mut self,
        text: &mut TextChunk<'_>,
        handlers: &Self::TextHandlers,
    ) -> impl Future<Output = Result<(), RewritingError>>;

    /// Async counterpart of [`TransformController::handle_end()`].
    fn handle_end_async(
        &mut self,
        document_end: &mut DocumentEnd<'_>,
    ) -> impl Future<Output = Result<(), RewritingError>>;
}

/// Hooks through which the dispatcher defers work to the async driver.
pub trait DispatchMode<C, O> {
    /// Whether the parser must suspend so the async driver finishes `token`: it has an
    /// async handler, or earlier work is still pending (handlers must stay sequential).
    fn must_suspend_for(controller: &C, sink: &O, token: &Token<'_>) -> bool;

    /// Whether a text chunk must be queued rather than handled now (same reasons).
    fn must_queue_text(controller: &C, sink: &O) -> bool;

    /// Queues `text` for the async driver. Only called if [`Self::must_queue_text()`]
    /// returned `true`.
    fn queue_text(
        controller: &C,
        sink: &mut O,
        text: TextChunk<'_>,
        emit: bool,
    ) -> Result<(), RewritingError>;

    /// Outputs a handled token.
    fn serialize(token: Token<'_>, sink: &mut O) -> Result<(), RewritingError>;

    /// Runs `write` (the bail-out handlers) with the sink their output goes to.
    fn with_bail_out_sink(sink: &mut O, write: impl FnOnce(&mut dyn OutputSink));
}

/// The sync rewriter: handlers always run inside the parsing loop.
pub struct SyncMode;

impl<C, O: OutputSink> DispatchMode<C, O> for SyncMode {
    #[inline(always)]
    fn must_suspend_for(_: &C, _: &O, _: &Token<'_>) -> bool {
        false
    }

    #[inline(always)]
    fn must_queue_text(_: &C, _: &O) -> bool {
        false
    }

    #[cold]
    fn queue_text(_: &C, _: &mut O, _: TextChunk<'_>, _: bool) -> Result<(), RewritingError> {
        debug_assert!(false, "text is never queued in sync mode");
        Err(RewritingError::ContentHandlerError(
            "text queued in sync mode".into(),
        ))
    }

    #[inline(always)]
    fn serialize(token: Token<'_>, sink: &mut O) -> Result<(), RewritingError> {
        token.into_bytes(&mut |c| sink.handle_chunk(c))
    }

    fn with_bail_out_sink(sink: &mut O, write: impl FnOnce(&mut dyn OutputSink)) {
        write(sink);
    }
}

/// The async rewriter: output goes to a [`WorkQueue`] drained by the async driver.
pub struct AsyncMode;

impl<C: AsyncTransformController> DispatchMode<C, WorkQueue<C::TextHandlers>> for AsyncMode {
    #[inline]
    fn must_suspend_for(
        controller: &C,
        sink: &WorkQueue<C::TextHandlers>,
        token: &Token<'_>,
    ) -> bool {
        sink.has_pending_work() || controller.has_async_handlers_for(token)
    }

    #[inline]
    fn must_queue_text(controller: &C, sink: &WorkQueue<C::TextHandlers>) -> bool {
        sink.has_pending_work() || controller.has_async_text_handlers()
    }

    fn queue_text(
        controller: &C,
        sink: &mut WorkQueue<C::TextHandlers>,
        text: TextChunk<'_>,
        emit: bool,
    ) -> Result<(), RewritingError> {
        sink.push_text(QueuedText {
            text: text.into_owned(),
            handlers: controller.active_text_handlers(),
            emit,
        })
        .map_err(RewritingError::MemoryLimitExceeded)
    }

    /// Collects async streaming content into the queue along with the bytes.
    fn serialize(
        token: Token<'_>,
        sink: &mut WorkQueue<C::TextHandlers>,
    ) -> Result<(), RewritingError> {
        let (result, pieces) = collect_output(|output| token.into_bytes(output));

        // NOTE: on error, the output so far is kept, as the sync stream does.
        sink.push_output(pieces);

        result
    }

    /// Puts the output at the failure point (see [`WorkQueue`]).
    fn with_bail_out_sink(
        sink: &mut WorkQueue<C::TextHandlers>,
        write: impl FnOnce(&mut dyn OutputSink),
    ) {
        let mut bytes = Vec::new();

        write(&mut |c: &[u8]| bytes.extend_from_slice(c));
        sink.insert_bail_out_output(bytes);
    }
}
