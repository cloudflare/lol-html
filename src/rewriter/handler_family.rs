//! The handler storage of the rewriter, shared by the sync and the async rewriter.
//!
//! Every handler slot holds a [`Handler`]: a sync handler or an async one. A
//! [`HandlerFamily`] picks the types of both. Sync rewriters use their [`HandlerTypes`] as
//! the family (blanket implementation), with [`Infallible`] async handlers, so matching
//! on a [`Handler`] compiles away for them. The async rewriter uses [`AsyncFamily`].

use super::async_handlers::{
    AsyncCommentHandler, AsyncDoctypeHandler, AsyncElementHandler, AsyncEndHandler,
    AsyncEndTagHandler, AsyncTextHandler,
};
use super::handlers_dispatcher::HandlerError;
use super::settings::{EndTagHandler, HandlerTypes, LocalHandlerTypes};
use std::convert::Infallible;

/// A sync or an async handler.
pub(crate) enum Handler<S, A> {
    Sync(S),
    Async(A),
}

impl<S, A> Handler<S, A> {
    #[inline]
    pub const fn is_async(&self) -> bool {
        matches!(self, Self::Async(_))
    }
}

/// Selects the handler types of a rewriter. See the module docs.
pub(crate) trait HandlerFamily: Sized {
    /// Types of the sync handlers, and of the [`Element`](crate::html_content::Element)
    /// passed to element handlers.
    type Types: HandlerTypes;
    type AsyncDoctype<'h>;
    type AsyncComment<'h>;
    type AsyncText<'h>;
    type AsyncElement<'h>;
    /// Created by the rewriter from an element, after its element handlers ran.
    type AsyncEndTag;
    type AsyncEnd<'h>;

    /// The slot for the end tag handlers of an element when some of them are async:
    /// `sync` is the combined sync handler, if any.
    ///
    /// Fails for families without async handlers: only the async rewriter runs them.
    fn async_end_tag_slot(
        sync: Option<<Self::Types as HandlerTypes>::EndTagHandler<'static>>,
        async_handlers: Vec<AsyncEndTagHandler<'static>>,
    ) -> Result<EndTagSlot<Self>, HandlerError>;
}

impl<H: HandlerTypes> HandlerFamily for H {
    type Types = H;
    type AsyncDoctype<'h> = Infallible;
    type AsyncComment<'h> = Infallible;
    type AsyncText<'h> = Infallible;
    type AsyncElement<'h> = Infallible;
    type AsyncEndTag = Infallible;
    type AsyncEnd<'h> = Infallible;

    #[cold]
    fn async_end_tag_slot(
        _: Option<H::EndTagHandler<'static>>,
        _: Vec<AsyncEndTagHandler<'static>>,
    ) -> Result<EndTagSlot<Self>, HandlerError> {
        Err("Element::on_end_tag_async() is only supported by AsyncHtmlRewriter".into())
    }
}

/// The handler family of [`AsyncHtmlRewriter`](crate::AsyncHtmlRewriter). Its sync
/// handlers are the non-[`Send`] ones.
pub(crate) struct AsyncFamily;

impl HandlerFamily for AsyncFamily {
    type Types = LocalHandlerTypes;
    type AsyncDoctype<'h> = AsyncDoctypeHandler<'h>;
    type AsyncComment<'h> = AsyncCommentHandler<'h>;
    type AsyncText<'h> = AsyncTextHandler<'h>;
    type AsyncElement<'h> = AsyncElementHandler<'h>;
    type AsyncEndTag = MixedEndTagHandlers;
    type AsyncEnd<'h> = AsyncEndHandler<'h>;

    fn async_end_tag_slot(
        sync: Option<EndTagHandler<'static>>,
        async_handlers: Vec<AsyncEndTagHandler<'static>>,
    ) -> Result<EndTagSlot<Self>, HandlerError> {
        Ok(Handler::Async(MixedEndTagHandlers {
            sync,
            async_handlers,
        }))
    }
}

/// The end tag handlers of an element with at least one async end tag handler.
///
/// The sync handler (which also applies the end tag modifications made through the
/// element) runs first, then the async ones in the order they were added.
pub(crate) struct MixedEndTagHandlers {
    pub sync: Option<EndTagHandler<'static>>,
    pub async_handlers: Vec<AsyncEndTagHandler<'static>>,
}

/// Shorthands for the slot types of family `F`.
pub(crate) type DoctypeSlot<'h, F> = Handler<
    <<F as HandlerFamily>::Types as HandlerTypes>::DoctypeHandler<'h>,
    <F as HandlerFamily>::AsyncDoctype<'h>,
>;
pub(crate) type CommentSlot<'h, F> = Handler<
    <<F as HandlerFamily>::Types as HandlerTypes>::CommentHandler<'h>,
    <F as HandlerFamily>::AsyncComment<'h>,
>;
pub(crate) type TextSlot<'h, F> = Handler<
    <<F as HandlerFamily>::Types as HandlerTypes>::TextHandler<'h>,
    <F as HandlerFamily>::AsyncText<'h>,
>;
pub(crate) type ElementSlot<'h, F> = Handler<
    <<F as HandlerFamily>::Types as HandlerTypes>::ElementHandler<'h>,
    <F as HandlerFamily>::AsyncElement<'h>,
>;
pub(crate) type EndTagSlot<F> = Handler<
    <<F as HandlerFamily>::Types as HandlerTypes>::EndTagHandler<'static>,
    <F as HandlerFamily>::AsyncEndTag,
>;
pub(crate) type EndSlot<'h, F> = Handler<
    <<F as HandlerFamily>::Types as HandlerTypes>::EndHandler<'h>,
    <F as HandlerFamily>::AsyncEnd<'h>,
>;
