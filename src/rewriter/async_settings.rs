//! Settings of [`AsyncHtmlRewriter`](crate::AsyncHtmlRewriter): sync and async content
//! handlers, plus the options of [`Settings`].

use super::handler_family::{AsyncFamily, Handler};
use super::handlers_dispatcher::{DocumentHandlerSlots, SelectorHandlerSlots};
use super::settings::{
    BailOutHandler, CommentHandler, DoctypeHandler, DocumentContentHandlers,
    ElementContentHandlers, ElementHandler, EndHandler, IntoHandler, MemorySettings, Settings,
    TextHandler,
};
use super::{AsciiCompatibleEncoding, HandlerResult};
use crate::rewritable_units::{Comment, Doctype, DocumentEnd, Element, TextChunk};
use crate::selectors_vm::Selector;
use std::borrow::Cow;

/// Like [`ElementContentHandlers`], but each handler may be async.
///
/// The async methods take `async` closures; the `*_sync` methods take the same closures as
/// [`ElementContentHandlers`]. Sync handlers are cheaper: tokens without active async
/// handlers are rewritten without leaving the parser. Any [`ElementContentHandlers`]
/// converts into this type.
///
/// Setting a handler that is already set replaces it.
pub struct AsyncElementContentHandlers<'h>(pub(super) SelectorHandlerSlots<'h, AsyncFamily>);

impl Default for AsyncElementContentHandlers<'_> {
    fn default() -> Self {
        Self(SelectorHandlerSlots {
            element: None,
            comments: None,
            text: None,
        })
    }
}

impl<'h> From<ElementContentHandlers<'h>> for AsyncElementContentHandlers<'h> {
    #[inline]
    fn from(handlers: ElementContentHandlers<'h>) -> Self {
        Self(handlers.into())
    }
}

impl<'h> AsyncElementContentHandlers<'h> {
    /// Sets an async handler for elements matched by the selector.
    #[inline]
    #[must_use]
    pub fn element(
        mut self,
        handler: impl AsyncFnMut(&mut Element<'_, '_>) -> HandlerResult + 'h,
    ) -> Self {
        self.0.element = Some(Handler::Async(Box::new(handler)));
        self
    }

    /// Sets a sync handler for elements matched by the selector.
    #[inline]
    #[must_use]
    pub fn element_sync(mut self, handler: impl IntoHandler<ElementHandler<'h>>) -> Self {
        self.0.element = Some(Handler::Sync(handler.into_handler()));
        self
    }

    /// Sets an async handler for HTML comments in the inner content of elements matched by
    /// the selector.
    #[inline]
    #[must_use]
    pub fn comments(
        mut self,
        handler: impl AsyncFnMut(&mut Comment<'_>) -> HandlerResult + 'h,
    ) -> Self {
        self.0.comments = Some(Handler::Async(Box::new(handler)));
        self
    }

    /// Sets a sync handler for HTML comments in the inner content of elements matched by
    /// the selector.
    #[inline]
    #[must_use]
    pub fn comments_sync(mut self, handler: impl IntoHandler<CommentHandler<'h>>) -> Self {
        self.0.comments = Some(Handler::Sync(handler.into_handler()));
        self
    }

    /// Sets an async handler for text chunks in the inner content of elements matched by
    /// the selector. Every chunk waits for it, so prefer [`Self::text_sync()`] when
    /// possible.
    #[inline]
    #[must_use]
    pub fn text(
        mut self,
        handler: impl AsyncFnMut(&mut TextChunk<'_>) -> HandlerResult + 'h,
    ) -> Self {
        self.0.text = Some(Handler::Async(Box::new(handler)));
        self
    }

    /// Sets a sync handler for text chunks in the inner content of elements matched by the
    /// selector.
    #[inline]
    #[must_use]
    pub fn text_sync(mut self, handler: impl IntoHandler<TextHandler<'h>>) -> Self {
        self.0.text = Some(Handler::Sync(handler.into_handler()));
        self
    }
}

/// Like [`DocumentContentHandlers`], but each handler may be async. See
/// [`AsyncElementContentHandlers`] for the async and `*_sync` methods.
pub struct AsyncDocumentContentHandlers<'h>(pub(super) DocumentHandlerSlots<'h, AsyncFamily>);

impl Default for AsyncDocumentContentHandlers<'_> {
    fn default() -> Self {
        Self(DocumentHandlerSlots {
            doctype: None,
            comments: None,
            text: None,
            end: None,
        })
    }
}

impl<'h> From<DocumentContentHandlers<'h>> for AsyncDocumentContentHandlers<'h> {
    #[inline]
    fn from(handlers: DocumentContentHandlers<'h>) -> Self {
        Self(handlers.into())
    }
}

impl<'h> AsyncDocumentContentHandlers<'h> {
    /// Sets an async handler for the [document type declaration].
    ///
    /// [document type declaration]: https://developer.mozilla.org/en-US/docs/Glossary/Doctype
    #[inline]
    #[must_use]
    pub fn doctype(
        mut self,
        handler: impl AsyncFnMut(&mut Doctype<'_>) -> HandlerResult + 'h,
    ) -> Self {
        self.0.doctype = Some(Handler::Async(Box::new(handler)));
        self
    }

    /// Sets a sync handler for the document type declaration.
    #[inline]
    #[must_use]
    pub fn doctype_sync(mut self, handler: impl IntoHandler<DoctypeHandler<'h>>) -> Self {
        self.0.doctype = Some(Handler::Sync(handler.into_handler()));
        self
    }

    /// Sets an async handler for all HTML comments in the document.
    #[inline]
    #[must_use]
    pub fn comments(
        mut self,
        handler: impl AsyncFnMut(&mut Comment<'_>) -> HandlerResult + 'h,
    ) -> Self {
        self.0.comments = Some(Handler::Async(Box::new(handler)));
        self
    }

    /// Sets a sync handler for all HTML comments in the document.
    #[inline]
    #[must_use]
    pub fn comments_sync(mut self, handler: impl IntoHandler<CommentHandler<'h>>) -> Self {
        self.0.comments = Some(Handler::Sync(handler.into_handler()));
        self
    }

    /// Sets an async handler for all text chunks in the document. Every chunk waits for
    /// it, so prefer [`Self::text_sync()`] when possible.
    #[inline]
    #[must_use]
    pub fn text(
        mut self,
        handler: impl AsyncFnMut(&mut TextChunk<'_>) -> HandlerResult + 'h,
    ) -> Self {
        self.0.text = Some(Handler::Async(Box::new(handler)));
        self
    }

    /// Sets a sync handler for all text chunks in the document.
    #[inline]
    #[must_use]
    pub fn text_sync(mut self, handler: impl IntoHandler<TextHandler<'h>>) -> Self {
        self.0.text = Some(Handler::Sync(handler.into_handler()));
        self
    }

    /// Sets an async handler for the end of the document.
    #[inline]
    #[must_use]
    pub fn end(
        mut self,
        handler: impl AsyncFnOnce(&mut DocumentEnd<'_>) -> HandlerResult + 'h,
    ) -> Self {
        self.0.end = Some(Handler::Async(Box::new(handler)));
        self
    }

    /// Sets a sync handler for the end of the document.
    #[inline]
    #[must_use]
    pub fn end_sync(mut self, handler: impl IntoHandler<EndHandler<'h>>) -> Self {
        self.0.end = Some(Handler::Sync(handler.into_handler()));
        self
    }
}

/// Settings of [`AsyncHtmlRewriter`](crate::AsyncHtmlRewriter).
///
/// Content handlers run in the order they are added, sync and async alike, exactly as
/// [`HtmlRewriter`](crate::HtmlRewriter) runs sync handlers. The other options are those of
/// [`Settings`]; a [`Settings`] value (including its content handlers) converts into
/// [`AsyncSettings`].
///
/// # Example
///
/// ```
/// use lol_html::{async_element, element, AsyncSettings};
///
/// let settings = AsyncSettings::new()
///     .append_element_content_handler(async_element!("a[href]", async |el| {
///         // e.g. look up the link in a database
///         el.set_attribute("data-checked", "")?;
///         Ok(())
///     }))
///     // sync handlers work too
///     .append_element_content_handler(element!("img", |el| {
///         el.remove();
///         Ok(())
///     }));
/// # let _ = settings;
/// ```
pub struct AsyncSettings<'h, 's> {
    pub(super) element_content_handlers: Vec<(Cow<'s, Selector>, AsyncElementContentHandlers<'h>)>,
    pub(super) document_content_handlers: Vec<AsyncDocumentContentHandlers<'h>>,
    /// Everything else. Its content handler lists are always empty.
    pub(super) options: Settings<'h, 's>,
}

impl Default for AsyncSettings<'_, '_> {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl<'h, 's> From<Settings<'h, 's>> for AsyncSettings<'h, 's> {
    fn from(mut options: Settings<'h, 's>) -> Self {
        let element_content_handlers = std::mem::take(&mut options.element_content_handlers)
            .into_iter()
            .map(|(selector, handlers)| (selector, handlers.into()))
            .collect();

        let document_content_handlers = std::mem::take(&mut options.document_content_handlers)
            .into_iter()
            .map(Into::into)
            .collect();

        Self {
            element_content_handlers,
            document_content_handlers,
            options,
        }
    }
}

impl<'h, 's> AsyncSettings<'h, 's> {
    /// Creates settings with no handlers and the defaults of [`Settings::new()`].
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Settings::new().into()
    }

    /// Appends a `(selector, handlers)` tuple to the list of element content handlers. The
    /// handlers may be [`AsyncElementContentHandlers`] or sync [`ElementContentHandlers`],
    /// so both the [`async_element!`](crate::async_element) family of macros and the
    /// [`element!`](crate::element) family can be used.
    #[inline]
    #[must_use]
    pub fn append_element_content_handler(
        mut self,
        (selector, handlers): (
            Cow<'s, Selector>,
            impl Into<AsyncElementContentHandlers<'h>>,
        ),
    ) -> Self {
        self.element_content_handlers
            .push((selector, handlers.into()));
        self
    }

    /// Appends handlers to the list of document content handlers. Like
    /// [`Self::append_element_content_handler()`], takes sync or async handlers.
    #[inline]
    #[must_use]
    pub fn append_document_content_handler(
        mut self,
        handlers: impl Into<AsyncDocumentContentHandlers<'h>>,
    ) -> Self {
        self.document_content_handlers.push(handlers.into());
        self
    }

    /// See [`Settings::append_bail_out_handler()`]. Bail-out handlers are sync.
    #[inline]
    #[must_use]
    pub fn append_bail_out_handler(
        mut self,
        handler: impl IntoHandler<BailOutHandler<'h>>,
    ) -> Self {
        self.options = self.options.append_bail_out_handler(handler);
        self
    }

    /// See [`Settings::with_encoding()`].
    #[inline]
    #[must_use]
    pub fn with_encoding(mut self, encoding: AsciiCompatibleEncoding) -> Self {
        self.options = self.options.with_encoding(encoding);
        self
    }

    /// See [`Settings::with_memory_settings()`]. Text queued while async handlers run is
    /// charged to the memory limit too.
    #[inline]
    #[must_use]
    pub fn with_memory_settings(mut self, memory_settings: MemorySettings) -> Self {
        self.options = self.options.with_memory_settings(memory_settings);
        self
    }

    /// See [`Settings::with_strict()`].
    #[inline]
    #[must_use]
    pub fn with_strict(mut self, strict: bool) -> Self {
        self.options = self.options.with_strict(strict);
        self
    }

    /// See [`Settings::with_enable_esi_tags()`].
    #[inline]
    #[must_use]
    pub fn with_enable_esi_tags(mut self, enable: bool) -> Self {
        self.options = self.options.with_enable_esi_tags(enable);
        self
    }

    /// See [`Settings::with_adjust_charset_on_meta_tag()`].
    #[inline]
    #[must_use]
    pub fn with_adjust_charset_on_meta_tag(mut self, adjust: bool) -> Self {
        self.options = self.options.with_adjust_charset_on_meta_tag(adjust);
        self
    }

    /// See [`Settings::with_graceful_bail_out_on_content_handler_error()`]. Applies to
    /// async handlers too.
    #[inline]
    #[must_use]
    pub fn with_graceful_bail_out_on_content_handler_error(mut self, value: bool) -> Self {
        self.options = self
            .options
            .with_graceful_bail_out_on_content_handler_error(value);
        self
    }
}

#[doc(hidden)]
#[macro_export]
macro_rules! __async_element_content_handler {
    ($selector:expr, $handler_name:ident, $handler:expr) => {
        (
            ::std::borrow::Cow::Owned($selector.parse::<$crate::Selector>().unwrap()),
            $crate::AsyncElementContentHandlers::default().$handler_name($handler),
        )
    };
}

/// Async counterpart of [`element!`](crate::element): an async handler for elements matched
/// by the CSS selector, for [`AsyncSettings::append_element_content_handler()`].
///
/// # Example
/// ```
/// use lol_html::{async_element, AsyncSettings};
///
/// let settings = AsyncSettings::new().append_element_content_handler(async_element!(
///     "#foo",
///     async |el| {
///         el.set_attribute("data-seen", "")?;
///         Ok(())
///     }
/// ));
/// # let _ = settings;
/// ```
#[macro_export]
macro_rules! async_element {
    ($selector:expr, $handler:expr) => {
        $crate::__async_element_content_handler!($selector, element, $handler)
    };
}

/// Async counterpart of [`text!`](crate::text): an async handler for text chunks in the
/// inner content of elements matched by the CSS selector.
#[macro_export]
macro_rules! async_text {
    ($selector:expr, $handler:expr) => {
        $crate::__async_element_content_handler!($selector, text, $handler)
    };
}

/// Async counterpart of [`comments!`](crate::comments): an async handler for comments in the
/// inner content of elements matched by the CSS selector.
#[macro_export]
macro_rules! async_comments {
    ($selector:expr, $handler:expr) => {
        $crate::__async_element_content_handler!($selector, comments, $handler)
    };
}

/// Async counterpart of [`doctype!`](crate::doctype), for
/// [`AsyncSettings::append_document_content_handler()`].
#[macro_export]
macro_rules! async_doctype {
    ($handler:expr) => {
        $crate::AsyncDocumentContentHandlers::default().doctype($handler)
    };
}

/// Async counterpart of [`doc_text!`](crate::doc_text).
#[macro_export]
macro_rules! async_doc_text {
    ($handler:expr) => {
        $crate::AsyncDocumentContentHandlers::default().text($handler)
    };
}

/// Async counterpart of [`doc_comments!`](crate::doc_comments).
#[macro_export]
macro_rules! async_doc_comments {
    ($handler:expr) => {
        $crate::AsyncDocumentContentHandlers::default().comments($handler)
    };
}

/// Async counterpart of [`end!`](crate::end): an async handler for the end of the document.
#[macro_export]
macro_rules! async_end {
    ($handler:expr) => {
        $crate::AsyncDocumentContentHandlers::default().end($handler)
    };
}
