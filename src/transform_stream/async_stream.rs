//! The async driver: `write`/`end` of the async rewriter's transform stream.
//!
//! The parser runs synchronously until the dispatcher asks it to suspend after a tag,
//! comment or doctype that needs async handling (or that must wait for earlier queued
//! work). The driver then drains the work queue into the sink, finishes the suspended
//! lexeme, and resumes the parser on the same chunk. Before `write`/`end` return, the
//! whole queue is forwarded, so all handlers for the consumed input have run.

use super::dispatcher::AsyncDispatcher;
use super::{AsyncMode, AsyncOutputSink, AsyncTransformController, TransformStream, WorkQueue};
use crate::parser::{ParseOutcome, Parser};
use crate::rewriter::RewritingError;

#[cfg(test)]
mod tests;

/// Parses `chunk` like `Parser::parse()`, finishing every lexeme the parser suspends on
/// asynchronously. Returns the consumed byte count.
async fn parse_async<C: AsyncTransformController>(
    parser: &mut Parser<AsyncDispatcher<C>>,
    chunk: &[u8],
    last: bool,
    sink: &mut impl AsyncOutputSink,
) -> Result<usize, RewritingError> {
    let mut outcome = parser.parse_suspendable(chunk, last)?;

    loop {
        match outcome {
            ParseOutcome::EndOfInput {
                consumed_byte_count,
            } => return Ok(consumed_byte_count),
            ParseOutcome::Suspended => {
                let Some(lexeme) = parser.take_suspended_lexeme() else {
                    debug_assert!(false, "suspended without a lexeme");
                    return Err(RewritingError::ContentHandlerError(
                        "suspended without a lexeme".into(),
                    ));
                };
                let dispatcher = parser.get_dispatcher();

                // NOTE: handlers of earlier (queued) text run before this lexeme's handlers.
                dispatcher.drain_into(sink).await?;

                let directive = dispatcher.finish_suspended(chunk, lexeme).await?;

                // NOTE: hand the lexeme's output to the sink before parsing on
                // (backpressure after every async handler, as in workerd).
                dispatcher.drain_into(sink).await?;

                outcome = parser.resume(chunk, last, directive)?;
            }
        }
    }
}

impl<C: AsyncTransformController> TransformStream<C, WorkQueue<C::TextHandlers>, AsyncMode> {
    /// Async counterpart of `write()`. The sink is passed per call: it is the only state
    /// borrowed across awaits besides the stream itself.
    pub async fn write_async(
        &mut self,
        data: &[u8],
        sink: &mut impl AsyncOutputSink,
    ) -> Result<(), RewritingError> {
        trace!(@write data);

        let result = self.write_to_queue_async(data, sink).await;

        self.forward_queue(result, sink).await
    }

    /// Everything `write()` does, with suspensions. Output stays in the work queue.
    async fn write_to_queue_async(
        &mut self,
        data: &[u8],
        sink: &mut impl AsyncOutputSink,
    ) -> Result<(), RewritingError> {
        self.append_to_buffered_input(data)?;

        let chunk = if self.has_buffered_data {
            self.buffer.bytes()
        } else {
            data
        };

        trace!(@chunk chunk);

        let consumed_byte_count = match parse_async(&mut self.parser, chunk, false, sink).await {
            Ok(c) => c,
            // NOTE: see `write()`. A failing async handler leaves `remaining_content_start`
            // at the start of the suspended lexeme, like a failing sync handler does.
            Err(e) => {
                return Err(self
                    .bail_out_policy
                    .apply(self.parser.get_dispatcher(), e, &[chunk]));
            }
        };

        self.keep_unconsumed_input(data, consumed_byte_count)
    }

    /// Async counterpart of `end()`.
    pub async fn end_async(
        &mut self,
        sink: &mut impl AsyncOutputSink,
    ) -> Result<(), RewritingError> {
        trace!(@end);

        let result = self.end_to_queue_async(sink).await;

        self.forward_queue(result, sink).await
    }

    async fn end_to_queue_async(
        &mut self,
        sink: &mut impl AsyncOutputSink,
    ) -> Result<(), RewritingError> {
        let chunk = if self.has_buffered_data {
            self.buffer.bytes()
        } else {
            &[]
        };

        trace!(@chunk chunk);

        if let Err(e) = parse_async(&mut self.parser, chunk, true, sink).await {
            return Err(self
                .bail_out_policy
                .apply(self.parser.get_dispatcher(), e, &[chunk]));
        }

        let dispatcher = self.parser.get_dispatcher();

        dispatcher.flush_remaining_input(chunk, chunk.len());

        // NOTE: the sync rewriter runs the handlers of this text while parsing, so their
        // errors bail out the same way. The queue already holds all of the input.
        if let Err(e) = dispatcher.drain_into(sink).await {
            return Err(self.bail_out_policy.apply(dispatcher, e, &[]));
        }

        dispatcher.finish_async(sink).await
    }

    /// Hands what is left in the work queue to the sink. After an error, only if the error
    /// allows a graceful bail-out (the queue then also holds the raw input flushed for it).
    async fn forward_queue(
        &mut self,
        result: Result<(), RewritingError>,
        sink: &mut impl AsyncOutputSink,
    ) -> Result<(), RewritingError> {
        let dispatcher = self.parser.get_dispatcher();

        let error = match result {
            Ok(()) => match dispatcher.drain_into(sink).await {
                Ok(()) => return Ok(()),
                // NOTE: the sync rewriter would have failed while parsing, and flushed the
                // unconsumed input along with the rest of the chunk.
                Err(e) => {
                    let unflushed: &[&[u8]] = if self.has_buffered_data {
                        &[self.buffer.bytes()]
                    } else {
                        &[]
                    };

                    self.bail_out_policy.apply(dispatcher, e, unflushed)
                }
            },
            Err(e) => e,
        };

        if self.bail_out_policy.allows(&error) {
            dispatcher.drain_for_bail_out(sink).await;
        } else {
            dispatcher.discard_queue();
        }

        Err(error)
    }
}
