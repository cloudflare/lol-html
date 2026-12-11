mod token_outline;

use crate::base::Spanned;
use crate::base::{Bytes, Range};
use std::fmt::{self, Debug};

pub(crate) use self::token_outline::*;

pub(crate) struct Lexeme<T> {
    /// number of bytes before the input
    previously_consumed_byte_count: usize,
    raw_range: Range,
    pub(super) token_outline: T,
}

pub type TagLexeme = Lexeme<TagTokenOutline>;
/// The `NonTagContentTokenOutline` is `None` for CDATA markup, which is emitted, but not via tokens
pub type NonTagContentLexeme = Lexeme<Option<NonTagContentTokenOutline>>;

impl<T> Lexeme<T> {
    pub const fn new(
        previously_consumed_byte_count: usize,
        raw_range: Range,
        token_outline: T,
    ) -> Self {
        Self {
            previously_consumed_byte_count,
            raw_range,
            token_outline,
        }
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
    pub fn part<'i>(&self, input: Bytes<'i>, range: Range) -> Bytes<'i> {
        input.slice(range)
    }

    #[inline]
    pub fn opt_part<'i>(&self, input: Bytes<'i>, range: Option<Range>) -> Option<Bytes<'i>> {
        input.opt_slice(range)
    }

    #[inline]
    pub fn raw<'i>(&self, input: Bytes<'i>) -> Bytes<'i> {
        input.slice(self.raw_range)
    }

    #[inline]
    pub fn spanned<'i>(&self, input: Bytes<'i>) -> Spanned<Bytes<'i>> {
        Spanned::new(
            self.previously_consumed_byte_count + self.raw_range.start,
            self.raw(input),
        )
    }
}

impl<T: Debug> Debug for Lexeme<T> {
    #[cold]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Lexeme")
            .field("raw_range", &self.raw_range)
            .field("token_outline", self.token_outline())
            .finish()
    }
}
