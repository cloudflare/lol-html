use super::TokenCaptureFlags;
use crate::base::Bytes;
use crate::html::TextType;
use crate::parser::{NonTagContentLexeme, NonTagContentTokenOutline, TagLexeme, TagTokenOutline};
use crate::rewritable_units::{Attributes, Comment, Doctype, EndTag, StartTag, Token};
use encoding_rs::Encoding;

pub(crate) enum ToTokenResult<'i> {
    Token(Token<'i>),
    Text(TextType),
    None,
}

impl TagLexeme {
    #[inline]
    pub(crate) fn to_token<'i>(
        &'i self,
        input: Bytes<'i>,
        encoding: &'static Encoding,
    ) -> Token<'i> {
        match self.token_outline() {
            TagTokenOutline::StartTag {
                name,
                attributes,
                ns,
                self_closing,
                ..
            } => StartTag::new_token(
                self.part(input, *name),
                Attributes::new(input, attributes, encoding, self.input_byte_offset()),
                *ns,
                *self_closing,
                self.spanned(input).into(),
            ),
            TagTokenOutline::EndTag { name, .. } => EndTag::new_token(
                self.part(input, *name),
                self.spanned(input).into(),
                encoding,
            ),
        }
    }
}

impl NonTagContentLexeme {
    #[inline]
    pub(crate) fn to_token<'i>(
        &'i self,
        input: Bytes<'i>,
        capture_flags: TokenCaptureFlags,
        encoding: &'static Encoding,
    ) -> ToTokenResult<'i> {
        match self.token_outline() {
            Some(NonTagContentTokenOutline::Text(text_type))
                if capture_flags.contains(TokenCaptureFlags::TEXT) =>
            {
                ToTokenResult::Text(*text_type)
            }

            Some(NonTagContentTokenOutline::Comment(text))
                if capture_flags.contains(TokenCaptureFlags::COMMENTS) =>
            {
                ToTokenResult::Token(Comment::new_token(
                    self.part(input, *text),
                    self.spanned(input).into(),
                    encoding,
                ))
            }

            Some(NonTagContentTokenOutline::Doctype(doctype))
                if capture_flags.contains(TokenCaptureFlags::DOCTYPES) =>
            {
                ToTokenResult::Token(Doctype::new_token(
                    self.opt_part(input, doctype.name),
                    self.opt_part(input, doctype.public_id),
                    self.opt_part(input, doctype.system_id),
                    doctype.force_quirks,
                    false, // removed
                    self.spanned(input),
                    encoding,
                ))
            }
            _ => ToTokenResult::None,
        }
    }
}
