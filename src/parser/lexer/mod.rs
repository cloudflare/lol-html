#[macro_use]
mod actions;

mod conditions;
mod lexeme;

pub(crate) use self::lexeme::*;
use crate::base::{Align, Bytes, Range};
use crate::html::{LocalNameHash, Namespace, TextType};
use crate::memory::LimitedVec;
use crate::parser::state_machine::{ActionResult, FeedbackDirective, StateMachine, StateResult};
use crate::parser::{ParserContext, ParserDirective, ParsingAmbiguityError, TreeBuilderFeedback};
use crate::rewriter::RewritingError;

pub(crate) trait LexemeSink {
    fn handle_tag(&mut self, lexeme: &TagLexeme, input: Bytes<'_>)
    -> ActionResult<ParserDirective>;
    fn handle_non_tag_content(
        &mut self,
        lexeme: &NonTagContentLexeme,
        input: Bytes<'_>,
    ) -> ActionResult;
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
        lexeme: &TagLexeme,
        input: Bytes<'_>,
    ) -> ActionResult {
        match feedback {
            TreeBuilderFeedback::SwitchTextType(text_type) => self.set_last_text_type(text_type),
            TreeBuilderFeedback::SetAllowCdata(cdata_allowed) => self.cdata_allowed = cdata_allowed,
            TreeBuilderFeedback::RequestLexeme(mut callback) => {
                let feedback = callback(&mut context.tree_builder_simulator, lexeme, input);

                self.handle_tree_builder_feedback(context, feedback, lexeme, input)?;
            }
            TreeBuilderFeedback::MemoryLimitExceeded(error) => {
                return Err(RewritingError::MemoryLimitExceeded(error).into());
            }
            TreeBuilderFeedback::None => (),
        }

        Ok(())
    }

    #[inline]
    fn emit_lexeme(
        &mut self,
        context: &mut ParserContext<S>,
        input: &[u8],
        lexeme: &NonTagContentLexeme,
    ) -> ActionResult {
        trace!(@output (input, lexeme));

        self.lexeme_start = lexeme.raw_range().end;

        context
            .output_sink
            .handle_non_tag_content(lexeme, Bytes::new(input))?;
        Ok(())
    }

    #[inline]
    fn emit_tag_lexeme(
        &mut self,
        context: &mut ParserContext<S>,
        input: &[u8],
        lexeme: &TagLexeme,
    ) -> ActionResult<ParserDirective> {
        trace!(@output (input, lexeme));

        self.lexeme_start = lexeme.raw_range().end;

        context.output_sink.handle_tag(lexeme, Bytes::new(input))
    }

    #[inline]
    #[must_use]
    fn create_lexeme_with_raw<T>(
        &self,
        previously_consumed_byte_count: usize,
        token: T,
        raw_end: usize,
    ) -> Lexeme<T> {
        Lexeme::new(
            previously_consumed_byte_count,
            Range {
                start: self.lexeme_start,
                end: raw_end,
            },
            token,
        )
    }

    #[inline]
    #[must_use]
    fn create_lexeme_with_raw_inclusive<T>(
        &self,
        previously_consumed_byte_count: usize,
        token: T,
    ) -> Lexeme<T> {
        let raw_end = self.pos() + 1;

        self.create_lexeme_with_raw(previously_consumed_byte_count, token, raw_end)
    }

    #[inline]
    #[must_use]
    fn create_lexeme_with_raw_exclusive<T>(
        &self,
        previously_consumed_byte_count: usize,
        token: T,
    ) -> Lexeme<T> {
        let raw_end = self.pos();

        self.create_lexeme_with_raw(previously_consumed_byte_count, token, raw_end)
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
