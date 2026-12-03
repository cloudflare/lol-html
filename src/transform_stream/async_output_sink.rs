//! The output interface of the async rewriter.

use crate::AsciiCompatibleEncoding;
use std::error::Error;
use std::future::Future;

/// The output of an [`AsyncHtmlRewriter`](crate::AsyncHtmlRewriter): like
/// [`OutputSink`](crate::OutputSink), but each chunk is awaited before the rewriter
/// continues, which gives backpressure.
///
/// The rewriter hands over output at every point where it waits for an async content
/// handler, and before each `write()`/`end()` call returns, so a slow consumer slows down
/// rewriting instead of making output pile up.
///
/// The futures don't need to be [`Send`]: the async rewriter is single-threaded.
///
/// Implemented for [`FnMut(&[u8])`](FnMut) closures, which never wait.
pub trait AsyncOutputSink {
    /// Handles an output chunk. An error stops rewriting with
    /// [`RewritingError::OutputSinkError`](crate::errors::RewritingError::OutputSinkError).
    ///
    /// # Note
    /// The last chunk of the output has zero length.
    fn handle_chunk(
        &mut self,
        chunk: &[u8],
    ) -> impl Future<Output = Result<(), Box<dyn Error + Send + Sync>>>;

    /// Called before the first `handle_chunk` and once when `<meta charset>` is applied, in
    /// order with the chunks.
    ///
    /// Implementations for closures won't be able to access this method.
    fn set_encoding(&mut self, _new_encoding: AsciiCompatibleEncoding) {}
}

impl<F: FnMut(&[u8])> AsyncOutputSink for F {
    fn handle_chunk(
        &mut self,
        chunk: &[u8],
    ) -> impl Future<Output = Result<(), Box<dyn Error + Send + Sync>>> {
        self(chunk);

        std::future::ready(Ok(()))
    }
}
