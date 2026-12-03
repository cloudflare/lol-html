//! Dispatching to the handlers of the async rewriter, some of which may be async.
//!
//! Handlers still run one at a time and in the same order as in the sync dispatcher; the
//! only difference is that async handlers are awaited in between.

use super::{ContentHandlersDispatcher, Handler, HandlerResult};
use crate::rewritable_units::{DocumentEnd, TextChunk, Token};
use crate::rewriter::ElementDescriptor;
use crate::rewriter::handler_family::{AsyncFamily, MixedEndTagHandlers};

/// Runs the active handlers of `$handlers` (a `HandlerVec` of reusable handlers) on
/// `$unit`, in order, awaiting the async ones. Returns from the enclosing function on the
/// first error.
macro_rules! run_active_handlers {
    ($handlers:expr, $unit:expr) => {
        for item in &mut $handlers.items {
            if item.user_count > 0 {
                match &mut item.handler {
                    Handler::Sync(handler) => handler($unit)?,
                    Handler::Async(handler) => handler.call($unit).await?,
                }
            }
        }
    };
}

/// The text handlers that were active when a text chunk was produced, as indices into
/// the dispatcher's text handlers (which are never removed, so indices stay valid).
pub(crate) struct ActiveTextHandlers(Vec<usize>);

impl ContentHandlersDispatcher<'_, AsyncFamily> {
    /// Whether an active handler for `token` is async, so the token must be handled by
    /// [`Self::handle_token_async()`].
    #[inline]
    pub fn has_async_handlers_for(&self, token: &Token<'_>) -> bool {
        match token {
            Token::Doctype(_) => self.doctype_handlers.has_active_async(),
            Token::StartTag(_) => self.element_handlers.has_active_async(),
            Token::EndTag(_) => self.end_tag_handlers.has_active_async(),
            Token::TextChunk(_) => self.text_handlers.has_active_async(),
            Token::Comment(_) => self.comment_handlers.has_active_async(),
        }
    }

    #[inline]
    pub const fn has_async_text_handlers(&self) -> bool {
        self.text_handlers.has_active_async()
    }

    /// Snapshots the active text handlers. Allocates only if any is active.
    pub fn active_text_handlers(&self) -> ActiveTextHandlers {
        ActiveTextHandlers(
            self.text_handlers
                .items
                .iter()
                .enumerate()
                .filter(|(_, item)| item.user_count > 0)
                .map(|(idx, _)| idx)
                .collect(),
        )
    }

    /// Async counterpart of `handle_token()`. Text chunks are handled with the currently
    /// active text handlers; queued chunks go through [`Self::handle_text_async()`].
    pub async fn handle_token_async(
        &mut self,
        token: &mut Token<'_>,
        current_element_data: Option<&mut ElementDescriptor>,
    ) -> HandlerResult {
        match token {
            Token::Doctype(doctype) => run_active_handlers!(self.doctype_handlers, doctype),
            Token::StartTag(start_tag) => {
                let mut element = self.start_element(start_tag);

                let handlers = &mut self.element_handlers;

                for item in &mut handlers.items {
                    if item.user_count > 0 {
                        match &mut item.handler {
                            Handler::Sync(handler) => handler(&mut element)?,
                            Handler::Async(handler) => handler.call(&mut element).await?,
                        }

                        // NOTE: deactivated as in `do_for_each_active_and_deactivate()`.
                        handlers.user_count -= item.user_count;
                        if item.handler.is_async() {
                            handlers.async_user_count -= item.user_count;
                        }
                        item.user_count = 0;
                    }
                }

                if self.next_element_can_have_content
                    && let Some(elem_desc) = current_element_data
                {
                    let remove_content = element.should_remove_content();
                    self.finish_element(
                        elem_desc,
                        remove_content,
                        element.into_end_tag_handlers(),
                    )?;
                }
            }
            Token::EndTag(end_tag) => {
                for handler in self.end_tag_handlers.drain_active_tail() {
                    match handler {
                        Handler::Sync(handler) => handler(end_tag)?,
                        Handler::Async(MixedEndTagHandlers {
                            sync,
                            async_handlers,
                        }) => {
                            if let Some(handler) = sync {
                                handler(end_tag)?;
                            }

                            for handler in async_handlers {
                                handler.call(end_tag).await?;
                            }
                        }
                    }
                }
            }
            Token::TextChunk(text) => run_active_handlers!(self.text_handlers, text),
            Token::Comment(comment) => run_active_handlers!(self.comment_handlers, comment),
        }

        Ok(())
    }

    /// Runs the text handlers that were active when `text` was produced.
    pub async fn handle_text_async(
        &mut self,
        text: &mut TextChunk<'_>,
        handlers: &ActiveTextHandlers,
    ) -> HandlerResult {
        for &idx in &handlers.0 {
            match &mut self.text_handlers.items[idx].handler {
                Handler::Sync(handler) => handler(text)?,
                Handler::Async(handler) => handler.call(text).await?,
            }
        }

        Ok(())
    }

    /// Async counterpart of `handle_end()`.
    pub async fn handle_end_async(&mut self, document_end: &mut DocumentEnd<'_>) -> HandlerResult {
        for handler in self.end_handlers.drain_active_tail() {
            match handler {
                Handler::Sync(handler) => handler(document_end)?,
                Handler::Async(handler) => handler.call(document_end).await?,
            }
        }

        Ok(())
    }
}
