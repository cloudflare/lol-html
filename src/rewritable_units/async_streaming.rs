//! Async streaming content: inserted content written by an async handler while the
//! output reaches it, in [`AsyncHtmlRewriter`](crate::AsyncHtmlRewriter) only.
//!
//! # Storage (thread-local, D4)
//!
//! Mutations must stay [`Send`] (they travel inside `Send` end tag handlers of the sync
//! `Send` rewriter), but async handlers usually aren't. So [`async_streaming()`] stores the
//! handler in a thread-local table and returns a `Send` placeholder [`StreamingHandler`]
//! holding only its key, which works with every existing `streaming_*` method.
//!
//! The async rewriter serializes tokens inside [`collect_output()`], which installs a
//! thread-local collector for the duration of that (synchronous) call. When serialization
//! reaches a placeholder, the placeholder moves its handler into the collector at that
//! position in the output, and the driver runs it when the output gets there. Without a
//! collector, i.e. in the sync rewriter, the placeholder fails the serialization.
//!
//! Keys are unique per thread, so rewriters interleaving on one thread (green threads)
//! can't take each other's handlers; the collector is only installed during a synchronous
//! call, so no other rewriter can run while it is.

use super::{ContentType, IncompleteUtf8Resync, StreamingHandler, StreamingHandlerSink, Utf8Error};
use crate::rewriter::{HandlerFuture, HandlerResult};
use encoding_rs::Encoding;
use std::cell::RefCell;
use std::collections::HashMap;

/// An async handler writing inserted content; see [`async_streaming()`].
///
/// Implemented for `async` closures; there is no need to implement it manually.
pub trait AsyncStreamingHandler {
    /// Writes the content to `sink`, consuming the handler.
    fn write_all<'a>(
        self: Box<Self>,
        sink: &'a mut AsyncStreamingHandlerSink<'_>,
    ) -> HandlerFuture<'a>
    where
        Self: 'a;
}

impl<F: AsyncFnOnce(&mut AsyncStreamingHandlerSink<'_>) -> HandlerResult> AsyncStreamingHandler
    for F
{
    #[inline]
    fn write_all<'a>(
        self: Box<Self>,
        sink: &'a mut AsyncStreamingHandlerSink<'_>,
    ) -> HandlerFuture<'a>
    where
        Self: 'a,
    {
        Box::pin((*self)(sink))
    }
}

/// Where an [`AsyncStreamingHandlerSink`] sends its output: the rewriter's
/// [`AsyncOutputSink`](crate::AsyncOutputSink), behind an object-safe interface.
pub(crate) trait ChunkOutput {
    fn write_chunk<'a>(&'a mut self, chunk: &'a [u8]) -> HandlerFuture<'a>;
}

/// Used to write content in [async streaming handlers](async_streaming), like
/// [`StreamingHandlerSink`] in sync ones.
///
/// Writes are buffered; [`flush()`](Self::flush) hands them to the rewriter's output sink
/// and waits for it, which gives backpressure when writing a lot of content. Whatever
/// is left is flushed when the handler returns.
pub struct AsyncStreamingHandlerSink<'o> {
    encoding: &'static Encoding,
    incomplete_utf8: IncompleteUtf8Resync,
    buffer: Vec<u8>,
    output: &'o mut dyn ChunkOutput,
}

impl<'o> AsyncStreamingHandlerSink<'o> {
    pub(crate) fn new(encoding: &'static Encoding, output: &'o mut dyn ChunkOutput) -> Self {
        Self {
            encoding,
            incomplete_utf8: IncompleteUtf8Resync::new(),
            buffer: Vec::new(),
            output,
        }
    }

    /// Writes the given UTF-8 string, converting the encoding and [escaping](ContentType)
    /// if necessary. See [`StreamingHandlerSink::write_str()`].
    pub fn write_str(&mut self, content: &str, content_type: ContentType) {
        let buffer = &mut self.buffer;
        let mut output = |c: &[u8]| buffer.extend_from_slice(c);
        let mut sink = StreamingHandlerSink::new(self.encoding, &mut output);

        if self.incomplete_utf8.discard_incomplete() {
            // too late to report the error to the caller of write_utf8_chunk
            sink.write_str("\u{FFFD}", ContentType::Html);
        }
        sink.write_str(content, content_type);
    }

    /// Writes as much of the given UTF-8 fragment as possible. See
    /// [`StreamingHandlerSink::write_utf8_chunk()`].
    pub fn write_utf8_chunk(
        &mut self,
        content: &[u8],
        content_type: ContentType,
    ) -> Result<(), Utf8Error> {
        let buffer = &mut self.buffer;
        let mut output = |c: &[u8]| buffer.extend_from_slice(c);
        let mut sink = StreamingHandlerSink::new(self.encoding, &mut output);

        self.incomplete_utf8
            .write_utf8_chunk(content, |valid| sink.write_str(valid, content_type))
    }

    /// Hands the content written so far to the rewriter's output sink, waiting for it.
    ///
    /// An error comes from the output sink; returning it from the handler stops rewriting.
    pub async fn flush(&mut self) -> HandlerResult {
        if self.buffer.is_empty() {
            return Ok(());
        }

        let result = self.output.write_chunk(&self.buffer).await;
        self.buffer.clear();
        result
    }
}

/// A handler moved into the output by serialization, with the encoding of the token it
/// was inserted into.
pub(crate) struct AsyncContent {
    pub handler: Box<dyn AsyncStreamingHandler>,
    pub encoding: &'static Encoding,
}

impl AsyncContent {
    /// Runs the handler, then flushes what it left in the sink.
    pub async fn write_to(self, output: &mut dyn ChunkOutput) -> HandlerResult {
        let mut sink = AsyncStreamingHandlerSink::new(self.encoding, output);

        self.handler.write_all(&mut sink).await?;

        if sink.incomplete_utf8.discard_incomplete() {
            sink.write_str("\u{FFFD}", ContentType::Html);
        }
        sink.flush().await
    }
}

/// Serialized output of the async rewriter.
pub(crate) enum OutputPiece {
    Bytes(Vec<u8>),
    AsyncContent(AsyncContent),
}

#[derive(Default)]
struct Registry {
    next_key: u64,
    /// Handlers whose placeholders haven't been serialized (or dropped) yet.
    handlers: HashMap<u64, Box<dyn AsyncStreamingHandler>>,
    /// Set during [`collect_output()`].
    collector: Option<Vec<OutputPiece>>,
}

thread_local! {
    static REGISTRY: RefCell<Registry> = RefCell::default();
}

/// The [`StreamingHandler`] returned by [`async_streaming()`].
struct Placeholder {
    key: u64,
}

impl StreamingHandler for Placeholder {
    fn write_all(self: Box<Self>, sink: &mut StreamingHandlerSink<'_>) -> HandlerResult {
        // NOTE: handlers are dropped outside of registry borrows (here, on the error paths):
        // they may hold placeholders, whose `drop()` needs the registry.
        let (handler, collecting) = REGISTRY.with_borrow_mut(|registry| {
            (
                registry.handlers.remove(&self.key),
                registry.collector.is_some(),
            )
        });

        let handler =
            handler.ok_or("async streaming content used on another thread than it was created")?;

        if !collecting {
            return Err("async streaming content is only supported by AsyncHtmlRewriter".into());
        }

        REGISTRY.with_borrow_mut(|registry| {
            if let Some(collector) = &mut registry.collector {
                collector.push(OutputPiece::AsyncContent(AsyncContent {
                    handler,
                    encoding: sink.encoding(),
                }));
            }
        });

        Ok(())
    }
}

impl Drop for Placeholder {
    /// Drops the handler of content that is never output (e.g. it was replaced). Nothing
    /// to do if it was output, or on another thread, or during thread teardown.
    fn drop(&mut self) {
        let _ = REGISTRY.try_with(|registry| {
            // NOTE: the handler is dropped after the borrow ends: it may hold placeholders.
            let handler = registry.try_borrow_mut().ok()?.handlers.remove(&self.key);
            drop(handler);
            Some(())
        });
    }
}

/// Wraps an async handler as a [`StreamingHandler`], for the `streaming_*` methods of
/// rewritable units (e.g. [`Element::streaming_append()`](crate::html_content::Element::streaming_append)).
///
/// The handler runs when the rewriter's output reaches the inserted content, and the
/// output waits for it. Content handlers of later tokens may already have run by then.
///
/// Only [`AsyncHtmlRewriter`](crate::AsyncHtmlRewriter) supports it: in
/// [`HtmlRewriter`](crate::HtmlRewriter), outputting the content fails. The returned value
/// must be used on the thread it was created on.
///
/// # Example
///
/// ```
/// use lol_html::html_content::{async_streaming, ContentType};
/// use lol_html::{async_element, rewrite_str_async, AsyncSettings};
/// # fn block_on<F: std::future::Future>(f: F) -> F::Output {
/// #     let mut f = std::pin::pin!(f);
/// #     let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
/// #     loop {
/// #         if let std::task::Poll::Ready(v) = f.as_mut().poll(&mut cx) { return v; }
/// #     }
/// # }
/// # let html = block_on(async {
/// rewrite_str_async(
///     "<div></div>",
///     AsyncSettings::new().append_element_content_handler(async_element!("div", async |el| {
///         el.streaming_append(async_streaming(async |sink| {
///             for part in ["a", "b", "c"] {
///                 sink.write_str(part, ContentType::Text);
///                 sink.flush().await?;
///             }
///             Ok(())
///         }));
///         Ok(())
///     })),
/// )
/// .await
/// # });
/// # assert_eq!(html.unwrap(), "<div>abc</div>");
/// ```
pub fn async_streaming(
    handler: impl AsyncFnOnce(&mut AsyncStreamingHandlerSink<'_>) -> HandlerResult + 'static,
) -> Box<dyn StreamingHandler + Send> {
    let key = REGISTRY.with_borrow_mut(|registry| {
        let key = registry.next_key;
        registry.next_key += 1;
        registry.handlers.insert(key, Box::new(handler));
        key
    });

    Box::new(Placeholder { key })
}

/// Restores the previous collector when a [`collect_output()`] call ends, even by panic.
struct CollectorGuard(Option<Option<Vec<OutputPiece>>>);

impl Drop for CollectorGuard {
    fn drop(&mut self) {
        if let Some(previous) = self.0.take() {
            // NOTE: the abandoned output is dropped after the borrow ends (see `Placeholder`).
            let abandoned = REGISTRY.try_with(|registry| {
                std::mem::replace(&mut registry.borrow_mut().collector, previous)
            });
            drop(abandoned);
        }
    }
}

/// Runs `serialize` with an output function, collecting both the bytes it writes and the
/// async content it reaches, in order. Calls nest.
pub(crate) fn collect_output<R>(
    serialize: impl FnOnce(&mut dyn FnMut(&[u8])) -> R,
) -> (R, Vec<OutputPiece>) {
    let previous = REGISTRY.with_borrow_mut(|registry| registry.collector.replace(Vec::new()));
    let mut guard = CollectorGuard(Some(previous));

    let result = serialize(&mut |chunk| {
        if chunk.is_empty() {
            return;
        }

        REGISTRY.with_borrow_mut(|registry| {
            let Some(collector) = &mut registry.collector else {
                debug_assert!(false, "collector removed during collect_output()");
                return;
            };

            if let Some(OutputPiece::Bytes(bytes)) = collector.last_mut() {
                bytes.extend_from_slice(chunk);
            } else {
                collector.push(OutputPiece::Bytes(chunk.to_vec()));
            }
        });
    });

    let previous = guard.0.take().unwrap_or_default();
    let pieces = REGISTRY.with_borrow_mut(|registry| {
        std::mem::replace(&mut registry.collector, previous).unwrap_or_default()
    });

    (result, pieces)
}

#[cfg(test)]
mod tests;
