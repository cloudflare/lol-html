mod token_outline;

use crate::base::Spanned;
use crate::base::{Bytes, Range};
use std::fmt::{self, Debug};

pub(crate) use self::token_outline::*;

pub(crate) struct Lexeme<'i, T> {
    /// number of bytes before the input
    previously_consumed_byte_count: usize,
    input: Bytes<'i>,
    raw_range: Range,
    pub(super) token_outline: T,
}

pub type TagLexeme<'i> = Lexeme<'i, TagTokenOutline>;
/// The `NonTagContentTokenOutline` is `None` for CDATA markup, which is emitted, but not via tokens
pub type NonTagContentLexeme<'i> = Lexeme<'i, Option<NonTagContentTokenOutline>>;

impl<'i, T> Lexeme<'i, T> {
    pub const fn new(
        previously_consumed_byte_count: usize,
        input: Bytes<'i>,
        token_outline: T,
        raw_range: Range,
    ) -> Self {
        Lexeme {
            previously_consumed_byte_count,
            input,
            raw_range,
            token_outline,
        }
    }

    #[inline]
    pub const fn input(&self) -> &Bytes<'i> {
        &self.input
    }

    #[inline]
    pub const fn input_byte_offset(&self) -> usize {
        self.previously_consumed_byte_count
    }

    #[inline]
    pub const fn token_outline(&self) -> &T {
        &self.token_outline
    }

    #[inline]
    pub const fn raw_range(&self) -> Range {
        self.raw_range
    }

    #[inline]
    pub fn part(&self, range: Range) -> Bytes<'_> {
        self.input.slice(range)
    }

    #[inline]
    pub fn opt_part(&self, range: Option<Range>) -> Option<Bytes<'_>> {
        self.input.opt_slice(range)
    }

    #[inline]
    pub fn spanned(&self) -> Spanned<Bytes<'_>> {
        Spanned::new(
            self.previously_consumed_byte_count + self.raw_range.start,
            self.raw(),
        )
    }

    #[inline]
    pub fn raw(&self) -> Bytes<'_> {
        self.input.slice(self.raw_range())
    }

    /// Detaches the lexeme from its input so it can outlive the parsing loop while the
    /// parser is suspended, leaving `placeholder` as the outline of `self` (which is only
    /// dropped afterwards). The outline is moved, not cloned, so memory charged for its
    /// attribute buffer stays charged until the lexeme is finished.
    ///
    /// Takes `&mut self` rather than `self` so the emitting functions in the lexer pass
    /// lexemes by reference: a conditional move out of them costs drop flags and copies
    /// on the hot path.
    #[cold]
    pub(in crate::parser) fn detach(&mut self, placeholder: T) -> DetachedLexeme<T> {
        DetachedLexeme {
            previously_consumed_byte_count: self.previously_consumed_byte_count,
            raw_range: self.raw_range,
            token_outline: std::mem::replace(&mut self.token_outline, placeholder),
        }
    }
}

/// A [`Lexeme`] without its input, kept while the parser is suspended.
///
/// The ranges inside it are relative to the input slice the lexeme was produced from, so
/// [`DetachedLexeme::attach()`] must be given that same slice (the one passed to the
/// `Parser::parse*` call that suspended).
pub(crate) struct DetachedLexeme<T> {
    previously_consumed_byte_count: usize,
    raw_range: Range,
    token_outline: T,
}

impl<T> DetachedLexeme<T> {
    /// Rebuilds the lexeme over `input`.
    ///
    /// Returns `None` if `input` is too short to contain the lexeme, i.e. it isn't the
    /// slice the lexeme was produced from.
    pub fn attach(self, input: &[u8]) -> Option<Lexeme<'_, T>> {
        (self.raw_range.end <= input.len()).then(|| {
            Lexeme::new(
                self.previously_consumed_byte_count,
                Bytes::new(input),
                self.token_outline,
                self.raw_range,
            )
        })
    }
}

/// The lexeme the parser was suspended on. See `Parser::take_suspended_lexeme()`.
pub(crate) enum SuspendedLexeme {
    Tag(DetachedLexeme<TagTokenOutline>),
    NonTagContent(DetachedLexeme<Option<NonTagContentTokenOutline>>),
}

impl DetachedLexeme<Option<NonTagContentTokenOutline>> {
    /// Whether the lexer can resume from a bookmark right after this lexeme.
    ///
    /// Only comments and doctypes qualify: they are always followed by the data state.
    /// After text the lexer may be in a state that a bookmark can't express (e.g. the
    /// script-data-double-escaped less-than-sign state), and after raw CDATA markup the
    /// text type is switched only once the emission returns.
    pub(in crate::parser) const fn is_resumable_after(&self) -> bool {
        matches!(
            self.token_outline,
            Some(NonTagContentTokenOutline::Comment(_) | NonTagContentTokenOutline::Doctype(_))
        )
    }
}

impl<T: Debug> Debug for Lexeme<'_, T> {
    #[cold]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // as_debug_string() is UTF-8, and the range for the input encoding is not guaranteed to match it
        let (before_raw, rest) = self.input.split_at(self.raw_range.start);
        let (raw, after_raw) = rest.split_at(self.raw_range.end - self.raw_range.start);

        f.debug_struct("Lexeme")
            .field(
                "raw",
                &format_args!(
                    "{}|{}|{}|{}|{}",
                    before_raw.as_debug_string(),
                    self.raw_range.start,
                    raw.as_debug_string(),
                    self.raw_range.end,
                    after_raw.as_debug_string(),
                ),
            )
            .field("token_outline", self.token_outline())
            .finish()
    }
}
