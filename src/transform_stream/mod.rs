mod async_output_sink;
mod async_stream;
mod dispatch_mode;
mod dispatcher;
mod work_queue;

pub use self::async_output_sink::AsyncOutputSink;
pub(crate) use self::dispatch_mode::AsyncTransformController;
use self::dispatch_mode::DispatchMode;
pub use self::dispatch_mode::{AsyncMode, SyncMode};
use self::dispatcher::Dispatcher;
pub use self::dispatcher::OutputSink;
pub(crate) use self::dispatcher::{AuxStartTagInfo, DispatcherError};
pub use self::dispatcher::{StartTagHandlingResult, TransformController};
pub(crate) use self::work_queue::WorkQueue;
use crate::AsciiCompatibleEncoding;
use crate::base::SharedEncoding;
use crate::memory::{Arena, SharedMemoryLimiter};
use crate::parser::{Parser, ParserDirective};
use crate::rewriter::RewritingError;

// Pub only for integration tests
pub struct TransformStreamSettings<C, O>
where
    C: TransformController,
    O: OutputSink,
{
    pub transform_controller: C,
    pub output_sink: O,
    pub preallocated_parsing_buffer_size: usize,
    pub memory_limiter: SharedMemoryLimiter,
    pub encoding: AsciiCompatibleEncoding,
    pub next_encoding: SharedEncoding,
    pub strict: bool,
    pub graceful_bail_out_on_memory_limit_exceeded: bool,
    pub graceful_bail_out_on_content_handler_error: bool,
}

/// Which errors allow a graceful bail-out: on such an error the sink first receives every
/// input byte it hasn't been given yet, so the caller can continue the response unmodified.
#[derive(Clone, Copy)]
struct BailOutPolicy {
    on_memory_limit_exceeded: bool,
    on_content_handler_error: bool,
}

impl BailOutPolicy {
    /// Memory and content-handler errors are gated by independent flags; parsing-ambiguity
    /// errors are never recovered from (the whole point of strict mode is to refuse
    /// uncertain markup), and neither are output sink errors (the sink is what failed).
    const fn allows(self, err: &RewritingError) -> bool {
        match err {
            RewritingError::MemoryLimitExceeded(_) => self.on_memory_limit_exceeded,
            RewritingError::ContentHandlerError(_) => self.on_content_handler_error,
            RewritingError::ParsingAmbiguity(_) | RewritingError::OutputSinkError(_) => false,
        }
    }

    /// If `err` allows it, runs the bail-out handlers and then flushes `unflushed` (the input
    /// bytes the sink hasn't received, in order) raw. Returns `err` for propagation.
    fn apply<C, O, M>(
        self,
        dispatcher: &mut Dispatcher<C, O, M>,
        err: RewritingError,
        unflushed: &[&[u8]],
    ) -> RewritingError
    where
        C: TransformController,
        O: OutputSink,
        M: DispatchMode<C, O>,
    {
        if self.allows(&err) {
            dispatcher.run_bail_out_handlers(&err);

            for input in unflushed {
                dispatcher.flush_for_bail_out(input);
            }
        }

        err
    }
}

// Pub only for integration tests
/// `M` is [`SyncMode`] for the sync rewriter; the async rewriter uses [`AsyncMode`] (see
/// `async_stream.rs` for its `write`/`end`).
pub struct TransformStream<C, O, M = SyncMode>
where
    C: TransformController,
    O: OutputSink,
    M: DispatchMode<C, O>,
{
    parser: Parser<Dispatcher<C, O, M>>,
    buffer: Arena,
    has_buffered_data: bool,
    bail_out_policy: BailOutPolicy,
}

impl<C, O> TransformStream<C, O, SyncMode>
where
    C: TransformController,
    O: OutputSink,
{
    /// A stream for the sync rewriter. (`M` has a default, but defaults don't take part in
    /// type inference, so the sync constructor pins it.)
    pub fn new(settings: TransformStreamSettings<C, O>) -> Self {
        Self::new_with_mode(settings)
    }
}

impl<C, O, M> TransformStream<C, O, M>
where
    C: TransformController,
    O: OutputSink,
    M: DispatchMode<C, O>,
{
    pub(crate) fn new_with_mode(settings: TransformStreamSettings<C, O>) -> Self {
        let initial_parser_directive = if settings
            .transform_controller
            .initial_capture_flags()
            .is_empty()
        {
            ParserDirective::WherePossibleScanForTagsOnly
        } else {
            ParserDirective::Lex
        };

        let dispatcher = Dispatcher::new(
            settings.transform_controller,
            settings.output_sink,
            settings.encoding,
            settings.next_encoding,
        );

        let buffer = Arena::new(
            settings.memory_limiter.clone(),
            settings.preallocated_parsing_buffer_size,
        );

        let parser = Parser::new(
            dispatcher,
            initial_parser_directive,
            settings.strict,
            settings.memory_limiter,
        );

        Self {
            parser,
            buffer,
            has_buffered_data: false,
            bail_out_policy: BailOutPolicy {
                on_memory_limit_exceeded: settings.graceful_bail_out_on_memory_limit_exceeded,
                on_content_handler_error: settings.graceful_bail_out_on_content_handler_error,
            },
        }
    }

    pub fn write(&mut self, data: &[u8]) -> Result<(), RewritingError> {
        trace!(@write data);

        self.append_to_buffered_input(data)?;

        let chunk = if self.has_buffered_data {
            self.buffer.bytes()
        } else {
            data
        };

        trace!(@chunk chunk);

        let consumed_byte_count = match self.parser.parse(chunk, false) {
            Ok(c) => c,
            // NOTE: The parser failed mid-chunk. The dispatcher's `remaining_content_start`
            // points to the first byte of `chunk` that hasn't been emitted yet (memory
            // errors happen before `lexeme_consumed()`; content handler errors happen
            // between `emit_chunk_before_lexeme()` and `consume_lexeme()`). Flushing from
            // there preserves all bytes the caller fed us.
            Err(e) => {
                return Err(self
                    .bail_out_policy
                    .apply(self.parser.get_dispatcher(), e, &[chunk]));
            }
        };

        self.keep_unconsumed_input(data, consumed_byte_count)
    }

    /// If input from previous calls is still buffered, appends `data` to it, so the parser
    /// sees one contiguous chunk.
    fn append_to_buffered_input(&mut self, data: &[u8]) -> Result<(), RewritingError> {
        if !self.has_buffered_data {
            return Ok(());
        }

        self.buffer.append(data).map_err(|e| {
            // NOTE: We can't fit `data` next to the buffered (still-unparsed) bytes from
            // previous calls. Neither chunk has been emitted to the sink yet, so on a
            // graceful bail-out we flush both as-is and let the caller continue the
            // response from where they were.
            self.bail_out_policy.apply(
                self.parser.get_dispatcher(),
                RewritingError::MemoryLimitExceeded(e),
                &[self.buffer.bytes(), data],
            )
        })
    }

    /// After the parser consumed `consumed_byte_count` bytes of the current chunk (the
    /// buffered input, or `data` if nothing was buffered), outputs the consumed bytes not
    /// emitted yet and buffers the unconsumed tail for the next call.
    fn keep_unconsumed_input(
        &mut self,
        data: &[u8],
        consumed_byte_count: usize,
    ) -> Result<(), RewritingError> {
        let chunk = if self.has_buffered_data {
            self.buffer.bytes()
        } else {
            data
        };

        self.parser
            .get_dispatcher()
            .flush_remaining_input(chunk, consumed_byte_count);

        if consumed_byte_count < chunk.len() {
            if self.has_buffered_data {
                self.buffer.shift(consumed_byte_count);
            } else if let Some(unconsumed) = data.get(consumed_byte_count..) {
                if let Err(e) = self.buffer.init_with(unconsumed) {
                    // NOTE: Parsing succeeded but we can't buffer the leftover bytes for the
                    // next call. On a graceful bail-out we flush the leftover raw so the
                    // response stays whole.
                    return Err(self.bail_out_policy.apply(
                        self.parser.get_dispatcher(),
                        RewritingError::MemoryLimitExceeded(e),
                        &[unconsumed],
                    ));
                }

                self.has_buffered_data = true;
            } else {
                debug_assert!(false);
            }
        } else {
            self.has_buffered_data = false;
        }

        Ok(())
    }

    pub fn end(&mut self) -> Result<(), RewritingError> {
        trace!(@end);

        let chunk = if self.has_buffered_data {
            self.buffer.bytes()
        } else {
            &[]
        };

        trace!(@chunk chunk);

        if let Err(e) = self.parser.parse(chunk, true) {
            // NOTE: Same reasoning as in `write()`: if we can bail out gracefully, make sure
            // the sink has all the input bytes before propagating the error.
            return Err(self
                .bail_out_policy
                .apply(self.parser.get_dispatcher(), e, &[chunk]));
        }

        // NOTE: `finish()` flushes any remaining input *first* and only then calls
        // `handle_end()`, so a `ContentHandlerError` from the end handler arrives after the
        // sink already has every input byte. No additional flush needed; the caller
        // continues from where the rewriter left off.
        self.parser.get_dispatcher().finish(chunk)
    }

    #[cfg(feature = "_integration_test")]
    #[allow(private_interfaces)]
    pub fn parser(&mut self) -> &mut Parser<Dispatcher<C, O, M>> {
        &mut self.parser
    }
}
