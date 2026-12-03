#[macro_use]
mod actions;

mod conditions;
mod lexeme;

pub(crate) use self::lexeme::*;
use crate::base::{Align, Bytes, Range};
use crate::html::{LocalNameHash, Namespace, TextType};
use crate::memory::LimitedVec;
use crate::parser::state_machine::{
    ActionError, ActionResult, FeedbackDirective, StateMachine, StateResult,
};
use crate::parser::{ParserContext, ParserDirective, ParsingAmbiguityError, TreeBuilderFeedback};
use crate::rewriter::RewritingError;

pub(crate) trait LexemeSink {
    fn handle_tag(&mut self, lexeme: &TagLexeme<'_>) -> ActionResult<ParserDirective>;
    fn handle_non_tag_content(&mut self, lexeme: &NonTagContentLexeme<'_>) -> ActionResult;
}

pub(crate) type State<S> = fn(&mut Lexer<S>, context: &mut ParserContext<S>, &[u8]) -> StateResult;

pub(crate) type AttributeBuffer = LimitedVec<AttributeOutline>;

pub(crate) struct Lexer<S> {
    next_pos: usize,
    is_last_input: bool,
    lexeme_start: usize,
    token_part_start: usize,
    cdata_allowed: bool,
    state: State<S>,
    current_tag_token: Option<TagTokenOutline>,
    current_non_tag_content_token: Option<NonTagContentTokenOutline>,
    current_attr: Option<AttributeOutline>,
    last_start_tag_name_hash: LocalNameHash,
    closing_quote: u8,
    last_text_type: TextType,
    feedback_directive: FeedbackDirective,
    suspended_lexeme: Option<SuspendedLexeme>,
}

impl<S: LexemeSink> Lexer<S> {
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self {
            next_pos: 0,
            is_last_input: false,
            lexeme_start: 0,
            token_part_start: 0,
            cdata_allowed: false,
            state: Self::data_state,
            current_tag_token: None,
            current_non_tag_content_token: None,
            current_attr: None,
            last_start_tag_name_hash: LocalNameHash::default(),
            closing_quote: b'"',
            last_text_type: TextType::Data,
            feedback_directive: FeedbackDirective::None,
            suspended_lexeme: None,
        }
    }

    fn try_get_tree_builder_feedback(
        &mut self,
        context: &mut ParserContext<S>,
        token: &TagTokenOutline,
        input: &[u8],
    ) -> Result<Option<TreeBuilderFeedback>, ParsingAmbiguityError> {
        Ok(match self.feedback_directive.take() {
            FeedbackDirective::ApplyUnhandledFeedback(feedback) => Some(feedback),
            FeedbackDirective::Skip => None,
            FeedbackDirective::None => Some({
                match *token {
                    TagTokenOutline::StartTag {
                        name_hash, name, ..
                    } => context
                        .tree_builder_simulator
                        .get_feedback_for_start_tag(name_hash, &input[name.start..name.end])?,
                    TagTokenOutline::EndTag { name_hash, name } => context
                        .tree_builder_simulator
                        .get_feedback_for_end_tag(name_hash, &input[name.start..name.end]),
                }
            }),
        })
    }

    fn handle_tree_builder_feedback(
        &mut self,
        context: &mut ParserContext<S>,
        feedback: TreeBuilderFeedback,
        lexeme: &TagLexeme<'_>,
    ) -> ActionResult {
        match feedback {
            TreeBuilderFeedback::SwitchTextType(text_type) => self.set_last_text_type(text_type),
            TreeBuilderFeedback::SetAllowCdata(cdata_allowed) => self.cdata_allowed = cdata_allowed,
            TreeBuilderFeedback::RequestLexeme(mut callback) => {
                let feedback = callback(&mut context.tree_builder_simulator, lexeme);

                self.handle_tree_builder_feedback(context, feedback, lexeme)?;
            }
            TreeBuilderFeedback::MemoryLimitExceeded(error) => {
                return Err(RewritingError::MemoryLimitExceeded(error).into());
            }
            TreeBuilderFeedback::None => (),
        }

        Ok(())
    }

    /// Emits text, EOF and raw markup (e.g. `<![CDATA[`). The parser can't be resumed after
    /// these, so a sink must never suspend on them; if it does, `Parser` reports an internal
    /// error.
    #[inline]
    fn emit_lexeme(
        &mut self,
        context: &mut ParserContext<S>,
        lexeme: &NonTagContentLexeme<'_>,
    ) -> ActionResult {
        trace!(@output lexeme);

        self.lexeme_start = lexeme.raw_range().end;

        context.output_sink.handle_non_tag_content(lexeme)?;
        Ok(())
    }

    /// Emits a comment or doctype, after which the sink may suspend parsing.
    #[inline]
    fn emit_resumable_lexeme(
        &mut self,
        context: &mut ParserContext<S>,
        lexeme: &mut NonTagContentLexeme<'_>,
    ) -> ActionResult {
        trace!(@output lexeme);

        self.lexeme_start = lexeme.raw_range().end;

        match context.output_sink.handle_non_tag_content(lexeme) {
            Ok(()) => Ok(()),
            Err(err) => {
                Err(self
                    .handle_sink_error(err, || SuspendedLexeme::NonTagContent(lexeme.detach(None))))
            }
        }
    }

    #[inline]
    fn emit_tag_lexeme(
        &mut self,
        context: &mut ParserContext<S>,
        lexeme: &mut TagLexeme<'_>,
    ) -> ActionResult<ParserDirective> {
        trace!(@output lexeme);

        self.lexeme_start = lexeme.raw_range().end;

        match context.output_sink.handle_tag(lexeme) {
            Ok(directive) => Ok(directive),
            Err(err) => Err(self.handle_sink_error(err, || {
                // NOTE: the placeholder is dropped with the lexeme; it is never emitted.
                SuspendedLexeme::Tag(lexeme.detach(TagTokenOutline::EndTag {
                    name: Range::default(),
                    name_hash: LocalNameHash::new(),
                }))
            })),
        }
    }

    /// Turns [`ActionError::SuspendRequested`] from the sink into a suspension right after
    /// `lexeme`, keeping the lexeme (taken by `detach_lexeme`) for the caller of `Parser::parse_suspendable()`; passes
    /// other errors through.
    ///
    /// Out of line, so that the emitting functions stay small enough to be inlined: every
    /// sink error is rare, so the hot path only pays for the `Err` check.
    ///
    /// Callers must have already moved `lexeme_start` past the lexeme, so the bookmark
    /// resumes parsing after it. Text type, CDATA permission and the last start tag name
    /// are already updated for the next lexeme at this point (tree-builder feedback is
    /// applied before a tag is emitted), so the bookmark captures the same state that the
    /// existing lexer-to-tag-scanner switch captures after a tag.
    ///
    /// Only sound when the state the lexer would move to next can be rebuilt from the
    /// bookmark's text type: true after tags, comments and doctypes, *not* after text or
    /// raw CDATA markup (see `DetachedLexeme::is_resumable_after()`).
    #[cold]
    #[inline(never)]
    fn handle_sink_error(
        &mut self,
        err: Box<ActionError>,
        detach_lexeme: impl FnOnce() -> SuspendedLexeme,
    ) -> Box<ActionError> {
        if !matches!(*err, ActionError::SuspendRequested) {
            return err;
        }

        let lexeme = detach_lexeme();

        debug_assert!(
            match &lexeme {
                SuspendedLexeme::Tag(_) => true,
                SuspendedLexeme::NonTagContent(l) => l.is_resumable_after(),
            },
            "parsing can't be resumed after this lexeme"
        );
        debug_assert!(self.suspended_lexeme.is_none());

        self.suspended_lexeme = Some(lexeme);

        Box::new(ActionError::Suspended(
            self.create_bookmark(self.lexeme_start, FeedbackDirective::None),
        ))
    }

    /// Takes the lexeme the last suspension stopped on. See [`Lexer::suspend()`].
    pub fn take_suspended_lexeme(&mut self) -> Option<SuspendedLexeme> {
        self.suspended_lexeme.take()
    }

    #[inline]
    #[must_use]
    fn create_lexeme_with_raw<'i, T>(
        &self,
        previously_consumed_byte_count: usize,
        input: &'i [u8],
        token: T,
        raw_end: usize,
    ) -> Lexeme<'i, T> {
        Lexeme::new(
            previously_consumed_byte_count,
            Bytes::new(input),
            token,
            Range {
                start: self.lexeme_start,
                end: raw_end,
            },
        )
    }

    #[inline]
    #[must_use]
    fn create_lexeme_with_raw_inclusive<'i, T>(
        &self,
        previously_consumed_byte_count: usize,
        input: &'i [u8],
        token: T,
    ) -> Lexeme<'i, T> {
        let raw_end = self.pos() + 1;

        self.create_lexeme_with_raw(previously_consumed_byte_count, input, token, raw_end)
    }

    #[inline]
    #[must_use]
    fn create_lexeme_with_raw_exclusive<'i, T>(
        &self,
        previously_consumed_byte_count: usize,
        input: &'i [u8],
        token: T,
    ) -> Lexeme<'i, T> {
        let raw_end = self.pos();

        self.create_lexeme_with_raw(previously_consumed_byte_count, input, token, raw_end)
    }
}

impl<S: LexemeSink> StateMachine for Lexer<S> {
    impl_common_sm_accessors!();
    impl_common_input_cursor_methods!();

    #[inline]
    fn set_state(&mut self, state: State<S>) {
        self.state = state;
    }

    #[inline]
    fn state(&self) -> State<S> {
        self.state
    }

    #[inline]
    fn get_consumed_byte_count(&self, _input: &[u8]) -> usize {
        self.lexeme_start
    }

    fn adjust_for_next_input(&mut self) {
        if self.lexeme_start == 0 {
            return;
        }

        self.token_part_start.align(self.lexeme_start);
        self.current_tag_token.align(self.lexeme_start);
        self.current_non_tag_content_token.align(self.lexeme_start);
        self.current_attr.align(self.lexeme_start);

        self.lexeme_start = 0;
    }

    #[inline]
    fn adjust_to_bookmark(&mut self, pos: usize, feedback_directive: FeedbackDirective) {
        self.lexeme_start = pos;
        self.feedback_directive = feedback_directive;
    }

    #[inline]
    fn enter_ch_sequence_matching(&mut self) {
        trace!(@noop);
    }

    #[inline]
    fn leave_ch_sequence_matching(&mut self) {
        trace!(@noop);
    }
}
