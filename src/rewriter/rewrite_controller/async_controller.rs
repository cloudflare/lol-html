//! The controller of the async rewriter: [`AsyncTransformController`] on top of the
//! handler dispatch in `handlers_dispatcher/async_dispatch.rs`.

use super::HtmlRewriteController;
use crate::rewritable_units::{DocumentEnd, TextChunk, Token};
use crate::rewriter::RewritingError;
use crate::rewriter::handler_family::AsyncFamily;
use crate::rewriter::handlers_dispatcher::ActiveTextHandlers;
use crate::selectors_vm::SelectorMatchingVm;
use crate::transform_stream::AsyncTransformController;

impl AsyncTransformController for HtmlRewriteController<'_, AsyncFamily> {
    type TextHandlers = ActiveTextHandlers;

    #[inline]
    fn has_async_handlers_for(&self, token: &Token<'_>) -> bool {
        self.handlers_dispatcher.has_async_handlers_for(token)
    }

    #[inline]
    fn has_async_text_handlers(&self) -> bool {
        self.handlers_dispatcher.has_async_text_handlers()
    }

    fn active_text_handlers(&self) -> ActiveTextHandlers {
        self.handlers_dispatcher.active_text_handlers()
    }

    async fn handle_token_async(&mut self, token: &mut Token<'_>) -> Result<(), RewritingError> {
        let current_element_data = self
            .selector_matching_vm
            .as_mut()
            .and_then(SelectorMatchingVm::current_element_data_mut);

        self.handlers_dispatcher
            .handle_token_async(token, current_element_data)
            .await
            .map_err(RewritingError::ContentHandlerError)
    }

    async fn handle_text_async(
        &mut self,
        text: &mut TextChunk<'_>,
        handlers: &ActiveTextHandlers,
    ) -> Result<(), RewritingError> {
        self.handlers_dispatcher
            .handle_text_async(text, handlers)
            .await
            .map_err(RewritingError::ContentHandlerError)
    }

    async fn handle_end_async(
        &mut self,
        document_end: &mut DocumentEnd<'_>,
    ) -> Result<(), RewritingError> {
        self.handlers_dispatcher
            .handle_end_async(document_end)
            .await
            .map_err(RewritingError::ContentHandlerError)
    }
}
