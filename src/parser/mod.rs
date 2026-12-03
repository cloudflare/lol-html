#[macro_use]
mod state_machine;

mod lexer;
mod tag_scanner;
mod tree_builder_simulator;

use self::lexer::Lexer;
pub(crate) use self::lexer::{
    AttributeBuffer, AttributeOutline, Lexeme, LexemeSink, NonTagContentLexeme,
    NonTagContentTokenOutline, SuspendedLexeme, TagLexeme, TagTokenOutline,
};
pub(crate) use self::state_machine::{ActionError, ActionResult};
use self::state_machine::{ParseResult, StateMachine, StateMachineBookmark};
pub(crate) use self::tag_scanner::TagHintSink;
use self::tag_scanner::TagScanner;
pub use self::tree_builder_simulator::ParsingAmbiguityError;
use self::tree_builder_simulator::{TreeBuilderFeedback, TreeBuilderSimulator};
use crate::memory::SharedMemoryLimiter;
use crate::rewriter::RewritingError;
use cfg_if::cfg_if;

// NOTE: tag scanner can implicitly force parser to switch to
// the lexer mode if it fails to get tree builder feedback. It's up
// to consumer to switch the parser back to the tag scan mode in
// the tag handler.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ParserDirective {
    WherePossibleScanForTagsOnly,
    Lex,
}

/// How a `Parser::parse_suspendable()` / `Parser::resume()` call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParseOutcome {
    /// The input ran out. Bytes after `consumed_byte_count` belong to an unfinished
    /// lexeme and must be passed again with the next chunk.
    EndOfInput { consumed_byte_count: usize },
    /// The sink asked to finish a lexeme outside of the parsing loop.
    Suspended,
}

/// An error for a broken internal invariant: asserts in debug builds, and surfaces as a
/// content handler error in release builds (like [`ActionError::Internal`]).
#[cold]
#[cfg_attr(debug_assertions, track_caller)]
fn internal_error(error: &'static str) -> RewritingError {
    debug_assert!(false, "{error}");
    RewritingError::ContentHandlerError(error.into())
}

pub(crate) struct ParserContext<S> {
    output_sink: S,
    memory_limiter: SharedMemoryLimiter,
    tree_builder_simulator: TreeBuilderSimulator,
    /// Amount of bytes consumed by previous calls to `parse()`,
    /// i.e. number of bytes from the start of the document until the start of the current input slice
    previously_consumed_byte_count: usize,
}

pub(crate) trait ParserOutputSink: LexemeSink + TagHintSink {}

// Pub only for integration tests
pub struct Parser<S> {
    lexer: Lexer<S>,
    tag_scanner: TagScanner<S>,
    current_directive: ParserDirective,
    context: ParserContext<S>,
    /// Where to continue after [`ParseOutcome::Suspended`]; see [`Parser::resume()`].
    suspended_bookmark: Option<StateMachineBookmark>,
}

// public only for integration tests
#[allow(private_bounds, private_interfaces)]
impl<S: ParserOutputSink> Parser<S> {
    #[must_use]
    #[inline(never)]
    pub fn new(
        output_sink: S,
        initial_directive: ParserDirective,
        strict: bool,
        memory_limiter: SharedMemoryLimiter,
    ) -> Self {
        let context = ParserContext {
            output_sink,
            memory_limiter: memory_limiter.clone(),
            previously_consumed_byte_count: 0,
            tree_builder_simulator: TreeBuilderSimulator::new(strict, memory_limiter),
        };

        Self {
            lexer: Lexer::new(),
            tag_scanner: TagScanner::new(),
            current_directive: initial_directive,
            context,
            suspended_bookmark: None,
        }
    }

    // generic methods tend to be inlined, but this one is called from a couple of places,
    // and has cheap-to-pass non-constants args, so it won't benefit from being merged into its callers.
    // It's better to outline it, and let its callers be inlined.
    /// Parses `input`, returning how many bytes were consumed. The unconsumed tail must be
    /// passed again, prefixed to the next chunk.
    ///
    /// For sinks that never return [`ActionError::SuspendRequested`]. A suspension here is
    /// an internal error.
    #[inline(never)]
    pub fn parse(&mut self, input: &[u8], last: bool) -> Result<usize, RewritingError> {
        match self.parse_suspendable(input, last)? {
            ParseOutcome::EndOfInput {
                consumed_byte_count,
            } => Ok(consumed_byte_count),
            ParseOutcome::Suspended => Err(internal_error("parser suspended by a sync sink")),
        }
    }

    /// Like [`Parser::parse()`], but the sink may suspend parsing after a tag, comment or
    /// doctype by returning [`ActionError::SuspendRequested`] for it.
    ///
    /// On [`ParseOutcome::Suspended`] the caller must take the lexeme with
    /// [`Parser::take_suspended_lexeme()`], finish it, and then call [`Parser::resume()`]
    /// with the *same* `input` and `last`.
    pub(crate) fn parse_suspendable(
        &mut self,
        input: &[u8],
        last: bool,
    ) -> Result<ParseOutcome, RewritingError> {
        let parse_result = match self.current_directive {
            ParserDirective::WherePossibleScanForTagsOnly => {
                self.tag_scanner
                    .run_parsing_loop(&mut self.context, input, last)
            }
            ParserDirective::Lex => self.lexer.run_parsing_loop(&mut self.context, input, last),
        };

        self.drive(parse_result, input, last)
    }

    /// Continues after [`ParseOutcome::Suspended`], right past the suspended lexeme, in
    /// `directive` mode (the directive the sink would have returned for that lexeme had it
    /// finished it synchronously).
    ///
    /// `input` and `last` must be the ones given to the call that suspended: the bookmark
    /// and any not-yet-consumed lexeme ranges point into that slice.
    pub(crate) fn resume(
        &mut self,
        input: &[u8],
        last: bool,
        directive: ParserDirective,
    ) -> Result<ParseOutcome, RewritingError> {
        let Some(bookmark) = self.suspended_bookmark.take() else {
            return Err(internal_error("resume without suspension"));
        };

        if self.lexer.take_suspended_lexeme().is_some() {
            return Err(internal_error(
                "suspended lexeme was not taken before resume",
            ));
        }

        self.current_directive = directive;

        let parse_result = self.continue_from_bookmark(input, last, bookmark);

        self.drive(parse_result, input, last)
    }

    /// The lexeme the last [`ParseOutcome::Suspended`] stopped on. Its ranges point into
    /// the `input` of that call.
    pub(crate) fn take_suspended_lexeme(&mut self) -> Option<SuspendedLexeme> {
        self.lexer.take_suspended_lexeme()
    }

    fn continue_from_bookmark(
        &mut self,
        input: &[u8],
        last: bool,
        bookmark: StateMachineBookmark,
    ) -> ParseResult {
        trace!(@continue_from_bookmark bookmark, self.current_directive, input);

        match self.current_directive {
            ParserDirective::WherePossibleScanForTagsOnly => self
                .tag_scanner
                .continue_from_bookmark(&mut self.context, input, last, bookmark),
            ParserDirective::Lex => {
                self.lexer
                    .continue_from_bookmark(&mut self.context, input, last, bookmark)
            }
        }
    }

    /// Runs the state machines until the input ends, an error occurs or the sink suspends,
    /// switching between the lexer and the tag scanner as they request.
    ///
    /// The switch happens around many tags and the end of input once per chunk, so only
    /// these two are handled inline; the rare rest is handled by [`Parser::stop()`].
    #[inline]
    fn drive(
        &mut self,
        mut parse_result: ParseResult,
        input: &[u8],
        last: bool,
    ) -> Result<ParseOutcome, RewritingError> {
        loop {
            let unboxed = match parse_result {
                Ok(unreachable) => match unreachable {},
                Err(boxed) => *boxed,
            };

            match unboxed {
                ActionError::ParserDirectiveChangeRequired(new_directive, sm_bookmark) => {
                    self.current_directive = new_directive;
                    parse_result = self.continue_from_bookmark(input, last, sm_bookmark);
                }
                ActionError::EndOfInput {
                    consumed_byte_count,
                } => {
                    self.context.previously_consumed_byte_count += consumed_byte_count;
                    return Ok(ParseOutcome::EndOfInput {
                        consumed_byte_count,
                    });
                }
                _ => return self.stop(unboxed),
            }
        }
    }

    /// Ends a [`Parser::drive()`] call on a suspension or an error.
    #[cold]
    #[inline(never)]
    fn stop(&mut self, reason: ActionError) -> Result<ParseOutcome, RewritingError> {
        match reason {
            ActionError::EndOfInput { .. } | ActionError::ParserDirectiveChangeRequired(..) => {
                Err(internal_error("handled by drive()"))
            }
            ActionError::Suspended(sm_bookmark) => {
                self.suspended_bookmark = Some(sm_bookmark);
                Ok(ParseOutcome::Suspended)
            }
            ActionError::SuspendRequested => Err(internal_error(
                "suspension requested for a lexeme that can't be resumed after",
            )),
            ActionError::RewritingError(err) => Err(err),
            ActionError::Internal(err) => Err(RewritingError::ContentHandlerError(err.into())),
        }
    }

    pub fn get_dispatcher(&mut self) -> &mut S {
        &mut self.context.output_sink
    }
}

cfg_if! {
    if #[cfg(feature = "_integration_test")] {
        use crate::html::{LocalNameHash, TextType};

        #[allow(private_bounds)]
        impl<S: ParserOutputSink> Parser<S> {
            pub fn switch_text_type(&mut self, text_type: TextType) {
                match self.current_directive {
                    ParserDirective::WherePossibleScanForTagsOnly => {
                        self.tag_scanner.switch_text_type(text_type);
                    }
                    ParserDirective::Lex => self.lexer.switch_text_type(text_type),
                }
            }

            pub fn set_last_start_tag_name_hash(&mut self, name_hash: LocalNameHash) {
                match self.current_directive {
                    ParserDirective::WherePossibleScanForTagsOnly => {
                        self.tag_scanner.set_last_start_tag_name_hash(name_hash);
                    }
                    ParserDirective::Lex => self.lexer.set_last_start_tag_name_hash(name_hash),
                }
            }
        }
    }
}

#[cfg(test)]
mod suspension_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::html::{LocalName, Namespace};

    struct Sink;

    impl LexemeSink for Sink {
        fn handle_tag(&mut self, _: &TagLexeme<'_>) -> ActionResult<ParserDirective> {
            Ok(ParserDirective::Lex)
        }

        fn handle_non_tag_content(&mut self, _: &NonTagContentLexeme<'_>) -> ActionResult {
            Ok(())
        }
    }

    impl TagHintSink for Sink {
        fn handle_start_tag_hint(
            &mut self,
            _: LocalName<'_>,
            _: Namespace,
        ) -> Result<ParserDirective, RewritingError> {
            Ok(ParserDirective::Lex)
        }

        fn handle_end_tag_hint(
            &mut self,
            _: LocalName<'_>,
        ) -> Result<ParserDirective, RewritingError> {
            Ok(ParserDirective::Lex)
        }
    }

    impl ParserOutputSink for Sink {}

    #[test]
    fn attribute_charge_is_released_on_emission_and_drop() {
        let limiter = SharedMemoryLimiter::new(4096);
        let mut parser = Parser::new(Sink, ParserDirective::Lex, false, limiter.clone());
        parser.parse(b"<div a b", false).unwrap();
        assert!(limiter.current_usage() > 0);
        parser.parse(b"<div a b>", false).unwrap();
        assert_eq!(limiter.current_usage(), 0);
        parser.parse(b"<div a b", false).unwrap();
        assert!(limiter.current_usage() > 0);
        drop(parser);
        assert_eq!(limiter.current_usage(), 0);
    }
}
