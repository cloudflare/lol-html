//! The dispatcher's async half, used by the async driver between parser suspensions:
//! finishing the lexeme the parser suspended on, forwarding the work queue to the user's
//! sink, and finishing the document.

use super::{Dispatcher, ToToken, ToTokenResult, Token};
use crate::parser::{Lexeme, ParserDirective, SuspendedLexeme};
use crate::rewritable_units::{
    AsyncContent, ChunkOutput, ContentType, DocumentEnd, Serialize, StreamingHandlerSink,
    collect_output,
};
use crate::rewriter::{HandlerFuture, RewritingError};
use crate::transform_stream::dispatch_mode::{AsyncMode, AsyncTransformController, DispatchMode};
use crate::transform_stream::work_queue::{QueuedText, WorkItem, WorkQueue};
use crate::transform_stream::{AsyncOutputSink, OutputSink};

/// The dispatcher of the async rewriter.
pub(crate) type AsyncDispatcher<C> =
    Dispatcher<C, WorkQueue<<C as AsyncTransformController>::TextHandlers>, AsyncMode>;

/// The user's sink as the output of async streaming content.
struct SinkOutput<'s, S> {
    sink: &'s mut S,
    /// Set when the sink fails, to report the error as a sink error even though it reaches
    /// the driver through the content handler.
    sink_failed: bool,
}

impl<S: AsyncOutputSink> ChunkOutput for SinkOutput<'_, S> {
    fn write_chunk<'a>(&'a mut self, chunk: &'a [u8]) -> HandlerFuture<'a> {
        Box::pin(async move {
            let result = self.sink.handle_chunk(chunk).await;

            self.sink_failed |= result.is_err();
            result
        })
    }
}

/// Runs async streaming content, writing it to `sink`.
async fn write_async_content(
    content: AsyncContent,
    sink: &mut impl AsyncOutputSink,
) -> Result<(), RewritingError> {
    let mut output = SinkOutput {
        sink,
        sink_failed: false,
    };

    content.write_to(&mut output).await.map_err(|error| {
        if output.sink_failed {
            RewritingError::OutputSinkError(error)
        } else {
            RewritingError::ContentHandlerError(error)
        }
    })
}

/// An internal invariant was broken (debug builds assert).
#[cold]
#[cfg_attr(debug_assertions, track_caller)]
fn internal_error(error: &'static str) -> RewritingError {
    debug_assert!(false, "{error}");
    RewritingError::ContentHandlerError(error.into())
}

impl<C: AsyncTransformController> AsyncDispatcher<C> {
    /// Finishes the lexeme the parser suspended on: runs its handlers (awaiting async ones),
    /// outputs it, and returns the directive to resume parsing in.
    ///
    /// Everything `handle_tag` / `handle_non_tag_content` did before the suspension
    /// (flushing pending text, selector matching, re-enabling emission at an end tag,
    /// emitting the bytes before the lexeme) is *not* repeated; this does the rest, exactly
    /// as the sync path does after the handler call. Callers must drain the work queue
    /// first, so handlers of earlier content run before this lexeme's handlers.
    ///
    /// `input` must be the chunk given to the parser call that suspended.
    pub async fn finish_suspended(
        &mut self,
        input: &[u8],
        lexeme: SuspendedLexeme,
    ) -> Result<ParserDirective, RewritingError> {
        match lexeme {
            SuspendedLexeme::Tag(lexeme) => {
                let lexeme = lexeme
                    .attach(input)
                    .ok_or_else(|| internal_error("suspended tag outside of input"))?;

                self.finish_token(&lexeme).await?;
                self.delegate.emission_enabled =
                    self.delegate.transform_controller.should_emit_content();

                Ok(self.get_next_parser_directive())
            }
            SuspendedLexeme::NonTagContent(lexeme) => {
                let lexeme = lexeme
                    .attach(input)
                    .ok_or_else(|| internal_error("suspended lexeme outside of input"))?;

                self.finish_token(&lexeme).await?;

                // NOTE: comments and doctypes are only produced by the lexer, which
                // continues lexing after them.
                Ok(ParserDirective::Lex)
            }
        }
    }

    /// The async counterpart of the `ToTokenResult::Token` arm of
    /// `try_produce_token_from_lexeme`.
    async fn finish_token<'i, T>(&mut self, lexeme: &Lexeme<'i, T>) -> Result<(), RewritingError>
    where
        Lexeme<'i, T>: ToToken,
    {
        // NOTE: the capture flags were restored at suspension, so this produces the same
        // token the parsing loop produced (and dropped).
        let ToTokenResult::Token(mut token) =
            lexeme.to_token(&mut self.delegate.capture_flags, self.encoding.get())
        else {
            return Err(internal_error("suspended lexeme produced no token"));
        };

        trace!(@output token);

        let delegate = &mut self.delegate;

        delegate
            .transform_controller
            .handle_token_async(&mut token)
            .await?;

        if delegate.emission_enabled {
            <AsyncMode as DispatchMode<C, _>>::serialize(token, &mut delegate.output_sink)?;
        }

        delegate.consume_lexeme(lexeme);
        // NOTE: handler for <meta charset> may have changed encoding
        self.flush_encoding_change();

        Ok(())
    }

    /// Forwards the work queue to `sink` in order, running the handlers of queued text
    /// first, and running async streaming content. Returns when the queue is empty.
    pub async fn drain_into(
        &mut self,
        sink: &mut impl AsyncOutputSink,
    ) -> Result<(), RewritingError> {
        while let Some(item) = self.delegate.output_sink.pop_front() {
            match item {
                WorkItem::Bytes(bytes) => sink
                    .handle_chunk(&bytes)
                    .await
                    .map_err(RewritingError::OutputSinkError)?,
                WorkItem::SetEncoding(encoding) => sink.set_encoding(encoding),
                WorkItem::AsyncContent(content) => {
                    if let Err(error) = write_async_content(content, sink).await {
                        self.delegate.output_sink.set_failure_point(0, Vec::new());
                        return Err(error);
                    }
                }
                WorkItem::Text(queued) => self.finish_queued_text(queued).await?,
            }
        }

        Ok(())
    }

    /// Runs the handlers of a queued text chunk, then puts its output at the front of the
    /// queue (appending would put it after content that follows it).
    ///
    /// On failure, sets the queue's failure point. For a graceful bail-out, the sync
    /// rewriter outputs the chunk's input raw at that point; here, its original text is
    /// re-encoded instead, which only differs if the input had invalid bytes. The copy is
    /// only made when the queue keeps failed text.
    async fn finish_queued_text(
        &mut self,
        mut queued: QueuedText<C::TextHandlers>,
    ) -> Result<(), RewritingError> {
        let original = (queued.emit && self.delegate.output_sink.keeps_failed_text())
            .then(|| queued.text.as_str().to_owned());
        let encoding = queued.text.encoding();
        let unflushed = || {
            let mut bytes = Vec::new();
            if let Some(text) = &original {
                StreamingHandlerSink::new(encoding, &mut |c| bytes.extend_from_slice(c))
                    .write_str(text, ContentType::Html);
            }
            bytes
        };

        let result = self
            .delegate
            .transform_controller
            .handle_text_async(&mut queued.text, &queued.handlers)
            .await;

        if let Err(error) = result {
            self.delegate.output_sink.set_failure_point(0, unflushed());
            return Err(error);
        }

        if queued.emit {
            let (result, pieces) =
                collect_output(|output| Token::TextChunk(queued.text).into_bytes(output));
            let output_len = pieces.len();

            // NOTE: kept on error too, as `serialize()` does.
            self.delegate.output_sink.prepend_output(pieces);

            if let Err(error) = result {
                self.delegate
                    .output_sink
                    .set_failure_point(output_len, unflushed());
                return Err(error);
            }
        }

        Ok(())
    }

    /// After an error that allows a graceful bail-out: forwards the rest of the work queue
    /// without running any more handlers (queued text is output unmodified), so the sink
    /// still receives every input byte. Sink errors are ignored, the original error is what
    /// gets reported.
    pub async fn drain_for_bail_out(&mut self, sink: &mut impl AsyncOutputSink) {
        while let Some(item) = self.delegate.output_sink.pop_front() {
            let bytes = match item {
                WorkItem::Bytes(bytes) => bytes,
                WorkItem::SetEncoding(encoding) => {
                    sink.set_encoding(encoding);
                    continue;
                }
                WorkItem::Text(queued) if queued.emit => {
                    let mut bytes = Vec::new();

                    if Token::TextChunk(queued.text)
                        .into_bytes(&mut |c| bytes.extend_from_slice(c))
                        .is_err()
                    {
                        debug_assert!(false, "unmodified text can't fail to serialize");
                    }

                    bytes
                }
                // NOTE: inserted content isn't part of the input.
                WorkItem::Text(_) | WorkItem::AsyncContent(_) => continue,
            };

            if sink.handle_chunk(&bytes).await.is_err() {
                return;
            }
        }
    }

    /// Drops the work queue after a fatal error. Handlers of queued text never run.
    pub fn discard_queue(&mut self) {
        while self.delegate.output_sink.pop_front().is_some() {}
    }

    /// The async counterpart of `finish()`, after the caller flushed the remaining input and
    /// drained the queue: runs the document end handlers, then outputs the final empty
    /// chunk.
    pub async fn finish_async(
        &mut self,
        sink: &mut impl AsyncOutputSink,
    ) -> Result<(), RewritingError> {
        let delegate = &mut self.delegate;
        let mut document_end = DocumentEnd::new(&mut delegate.output_sink, self.encoding.get());

        delegate
            .transform_controller
            .handle_end_async(&mut document_end)
            .await?;

        // NOTE: output the finalizing chunk.
        delegate.output_sink.handle_chunk(&[]);

        self.drain_into(sink).await
    }
}
