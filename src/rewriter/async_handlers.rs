//! Async content handlers of [`AsyncHtmlRewriter`](crate::AsyncHtmlRewriter).
//!
//! Each kind of handler is an object-safe trait with a blanket implementation for the
//! matching async closures (`async |el| { ... }`), so handlers can be boxed like the sync
//! ones. The futures borrow the handler and the rewritable unit, and aren't [`Send`]: the
//! async rewriter is single-threaded.

use super::HandlerResult;
use crate::rewritable_units::{Comment, Doctype, DocumentEnd, Element, EndTag, TextChunk};
use std::future::Future;
use std::pin::Pin;

/// The future of an async content handler.
pub type HandlerFuture<'a> = Pin<Box<dyn Future<Output = HandlerResult> + 'a>>;

/// Defines an object-safe trait for a reusable (`AsyncFnMut`) handler of `$unit`, its
/// blanket implementation for closures, and the boxed alias.
macro_rules! async_handler_mut {
    ($(#[$doc:meta])* $trait_name:ident, $alias:ident, $unit:ty) => {
        $(#[$doc])*
        ///
        /// Implemented for `async` closures; there is no need to implement it manually.
        pub trait $trait_name {
            /// Starts handling `unit`. The future keeps both the handler and `unit` borrowed.
            fn call<'a>(&'a mut self, unit: &'a mut $unit) -> HandlerFuture<'a>;
        }

        impl<F: AsyncFnMut(&mut $unit) -> HandlerResult> $trait_name for F {
            #[inline]
            fn call<'a>(&'a mut self, unit: &'a mut $unit) -> HandlerFuture<'a> {
                Box::pin(self(unit))
            }
        }

        #[doc = concat!("Boxed [`", stringify!($trait_name), "`].")]
        pub type $alias<'h> = Box<dyn $trait_name + 'h>;
    };
}

/// Defines an object-safe trait for a one-shot (`AsyncFnOnce`) handler of `$unit`, its
/// blanket implementation for closures, and the boxed alias.
macro_rules! async_handler_once {
    ($(#[$doc:meta])* $trait_name:ident, $alias:ident, $unit:ty) => {
        $(#[$doc])*
        ///
        /// Implemented for `async` closures; there is no need to implement it manually.
        pub trait $trait_name {
            /// Starts handling `unit`, consuming the handler.
            fn call<'a>(self: Box<Self>, unit: &'a mut $unit) -> HandlerFuture<'a>
            where
                Self: 'a;
        }

        impl<F: AsyncFnOnce(&mut $unit) -> HandlerResult> $trait_name for F {
            #[inline]
            fn call<'a>(self: Box<Self>, unit: &'a mut $unit) -> HandlerFuture<'a>
            where
                Self: 'a,
            {
                Box::pin((*self)(unit))
            }
        }

        #[doc = concat!("Boxed [`", stringify!($trait_name), "`].")]
        pub type $alias<'h> = Box<dyn $trait_name + 'h>;
    };
}

async_handler_mut!(
    /// An async handler of the [document type declaration](Doctype).
    AsyncDoctypeHandlerFn,
    AsyncDoctypeHandler,
    Doctype<'_>
);

async_handler_mut!(
    /// An async handler of HTML [comments](Comment).
    AsyncCommentHandlerFn,
    AsyncCommentHandler,
    Comment<'_>
);

async_handler_mut!(
    /// An async handler of [text chunks](TextChunk). Every chunk waits for the handler,
    /// so prefer sync text handlers where possible.
    AsyncTextHandlerFn,
    AsyncTextHandler,
    TextChunk<'_>
);

async_handler_mut!(
    /// An async handler of [elements](Element) matched by a selector.
    AsyncElementHandlerFn,
    AsyncElementHandler,
    Element<'_, '_>
);

async_handler_once!(
    /// An async handler of an element's [end tag](EndTag); see
    /// [`Element::on_end_tag_async()`].
    AsyncEndTagHandlerFn,
    AsyncEndTagHandler,
    EndTag<'_>
);

async_handler_once!(
    /// An async handler of the [end of the document](DocumentEnd).
    AsyncEndHandlerFn,
    AsyncEndHandler,
    DocumentEnd<'_>
);
