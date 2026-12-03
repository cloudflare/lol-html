//! [`AsyncHtmlRewriter`]: the streaming rewriter with async content handlers.

use super::async_settings::AsyncSettings;
use super::handler_family::AsyncFamily;
use super::handlers_dispatcher::ActiveTextHandlers;
use super::rewrite_controller::HtmlRewriteController;
use super::{AsciiCompatibleEncoding, RewritingError, transform_stream_settings};
use crate::memory::MemoryLimitExceededError;
use crate::rewritable_units::IncompleteUtf8Resync;
use crate::transform_stream::{AsyncMode, AsyncOutputSink, TransformStream, WorkQueue};
use std::fmt::{self, Debug};

/// A streaming HTML rewriter whose content handlers may be async, like the handlers of
/// [`HTMLRewriter`](https://developers.cloudflare.com/workers/runtime-apis/html-rewriter/#async-handlers)
/// in Cloudflare Workers.
///
/// Handlers run one at a time, in document order: while an async handler is in progress,
/// the rewriter waits for it before calling any other handler or producing more output.
/// Output is handed to the [`AsyncOutputSink`], and awaited, whenever the rewriter waits
/// for a handler and before [`write()`](Self::write) returns, so a slow sink slows down
/// rewriting.
///
/// Apart from that, the rewriter behaves exactly like [`HtmlRewriter`](crate::HtmlRewriter)
/// with the same handlers made sync: same output, same handler calls in the same order.
///
/// The futures aren't [`Send`]; run the rewriter on a single-threaded executor or in a
/// `LocalSet`-like context.
///
/// Sync handlers can be mixed in (see [`AsyncSettings`]); while no async work is pending,
/// they run without stopping the parser. Inserted content can be produced
/// asynchronously too, with [`async_streaming()`](crate::html_content::async_streaming).
///
/// # Memory
///
/// Text chunks that can't be handled immediately (an async text handler is active, or an
/// earlier async handler is still in progress) are queued, and count toward the memory
/// limit until their handlers run. The queue is processed before every
/// [`write()`](Self::write) returns, so it holds at most the text of one written chunk.
///
/// # Errors
///
/// Errors are reported as by `HtmlRewriter`, and a graceful bail-out produces the same
/// output. Errors of the [`AsyncOutputSink`] are reported as
/// [`RewritingError::OutputSinkError`], and never bail out gracefully.
///
/// # Cancellation
///
/// Dropping a [`write()`](Self::write) or [`end()`](Self::end) future before it completes
/// leaves the rewriter in the middle of a document; like after an error, any further use
/// panics.
///
/// # Example
///
/// ```
/// use lol_html::{async_element, AsyncHtmlRewriter, AsyncSettings};
///
/// # fn block_on<F: std::future::Future>(f: F) -> F::Output {
/// #     let mut f = std::pin::pin!(f);
/// #     let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
/// #     loop {
/// #         if let std::task::Poll::Ready(v) = f.as_mut().poll(&mut cx) { return v; }
/// #     }
/// # }
/// # block_on(async {
/// let mut output = vec![];
///
/// let mut rewriter = AsyncHtmlRewriter::new(
///     AsyncSettings::new().append_element_content_handler(async_element!(
///         "a[href]",
///         async |el| {
///             // e.g. fetch something here
///             let href = el.get_attribute("href").unwrap().replace("http:", "https:");
///             el.set_attribute("href", &href)?;
///             Ok(())
///         }
///     )),
///     |c: &[u8]| output.extend_from_slice(c),
/// );
///
/// rewriter.write(b"<div><a href=").await.unwrap();
/// rewriter.write(b"http://example.com>").await.unwrap();
/// rewriter.write(b"</a></div>").await.unwrap();
/// rewriter.end().await.unwrap();
///
/// assert_eq!(
///     String::from_utf8(output).unwrap(),
///     r#"<div><a href="https://example.com"></a></div>"#
/// );
/// # });
/// ```
pub struct AsyncHtmlRewriter<'h, O: AsyncOutputSink> {
    stream: TransformStream<
        HtmlRewriteController<'h, AsyncFamily>,
        WorkQueue<ActiveTextHandlers>,
        AsyncMode,
    >,
    output_sink: O,
    /// Set after an error, and while a `write()`/`end()` call is in progress, so that a
    /// cancelled call poisons the rewriter too.
    poisoned: bool,
}

impl<'h, O: AsyncOutputSink> AsyncHtmlRewriter<'h, O> {
    /// Constructs a new rewriter with the provided `settings` that writes the output to
    /// `output_sink`. [`AsyncOutputSink`] is implemented for `FnMut(&[u8])` closures.
    pub fn new<'s>(settings: AsyncSettings<'h, 's>, output_sink: O) -> Self {
        let AsyncSettings {
            element_content_handlers,
            document_content_handlers,
            options,
        } = settings;

        let keep_failed_text = options.graceful_bail_out_on_content_handler_error;
        let stream = TransformStream::new_with_mode(transform_stream_settings(
            options,
            |memory_limiter| WorkQueue::new(memory_limiter.clone(), keep_failed_text),
            |options, memory_limiter, encoding| {
                HtmlRewriteController::from_handlers(
                    element_content_handlers
                        .into_iter()
                        .map(|(selector, handlers)| (selector, handlers.0)),
                    document_content_handlers
                        .into_iter()
                        .map(|handlers| handlers.0),
                    options,
                    memory_limiter,
                    encoding,
                )
            },
        ));

        Self {
            stream,
            output_sink,
            poisoned: false,
        }
    }

    /// Writes a chunk of input data to the rewriter, waiting for the async handlers it
    /// triggers and for the output sink.
    ///
    /// # Panics
    ///  * If a previous call returned a [`RewritingError`] (these errors are
    ///    unrecoverable), or was cancelled.
    pub async fn write(&mut self, data: &[u8]) -> Result<(), RewritingError> {
        self.begin_call();

        let result = self.stream.write_async(data, &mut self.output_sink).await;

        self.poisoned = result.is_err();
        result
    }

    /// Finalizes the rewriting process: runs the document end handlers and hands the rest
    /// of the output to the sink.
    ///
    /// # Panics
    ///  * If a previous call returned a [`RewritingError`], or was cancelled.
    pub async fn end(mut self) -> Result<(), RewritingError> {
        self.begin_call();

        self.stream.end_async(&mut self.output_sink).await
    }

    /// Panics if the rewriter is poisoned, then poisons it until the call completes.
    fn begin_call(&mut self) {
        assert!(
            !self.poisoned,
            "Attempt to use the AsyncHtmlRewriter after a fatal error or a cancelled call."
        );

        self.poisoned = true;
    }
}

// NOTE: opaque, like `HtmlRewriter`'s, so `Result`s holding the rewriter can be unwrapped.
impl<O: AsyncOutputSink> Debug for AsyncHtmlRewriter<'_, O> {
    #[cold]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AsyncHtmlRewriter")
    }
}

/// Async counterpart of [`rewrite_str()`](crate::rewrite_str): rewrites the `html` string.
///
/// As with `rewrite_str()`, the encoding is UTF-8 and `<meta charset>` is ignored.
///
/// # Example
///
/// ```
/// use lol_html::{async_element, rewrite_str_async, AsyncSettings};
///
/// # fn block_on<F: std::future::Future>(f: F) -> F::Output {
/// #     let mut f = std::pin::pin!(f);
/// #     let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
/// #     loop {
/// #         if let std::task::Poll::Ready(v) = f.as_mut().poll(&mut cx) { return v; }
/// #     }
/// # }
/// # block_on(async {
/// let output = rewrite_str_async(
///     "<p>Hello</p>",
///     AsyncSettings::new().append_element_content_handler(async_element!("p", async |el| {
///         el.set_tag_name("div")?;
///         Ok(())
///     })),
/// )
/// .await
/// .unwrap();
///
/// assert_eq!(output, "<div>Hello</div>");
/// # });
/// ```
pub async fn rewrite_str_async(
    html: &str,
    settings: AsyncSettings<'_, '_>,
) -> Result<String, RewritingError> {
    let settings = settings
        .with_adjust_charset_on_meta_tag(false)
        .with_encoding(AsciiCompatibleEncoding::utf_8());

    let mut out = String::new();
    out.try_reserve(html.len())
        .map_err(|_| RewritingError::MemoryLimitExceeded(MemoryLimitExceededError))?;

    let mut resync = IncompleteUtf8Resync::new();
    let mut rewriter = AsyncHtmlRewriter::new(settings, |chunk: &[u8]| {
        if resync.write_utf8_chunk(chunk, |s| out.push_str(s)).is_err() {
            // this shouldn't fail, because we've got UTF-8 input and blocked encoding changes
            out.push('\u{FFFD}');
        }
    });

    rewriter.write(html.as_bytes()).await?;
    rewriter.end().await?;

    Ok(out)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod scenario_tests;
