//! Async streaming content must produce the output of the equivalent sync streaming
//! content, in every insertion position, for any chunking and encoding.

use super::*;
use crate::errors::RewritingError;
use crate::test_corpus::{YieldTimes, block_on};
use crate::transform_stream::AsyncOutputSink;
use crate::{
    AsciiCompatibleEncoding, AsyncHtmlRewriter, AsyncSettings, HtmlRewriter, Settings,
    async_element, async_text,
};
use std::cell::{Cell, RefCell};
use std::error::Error;
use std::rc::Rc;

/// Makes the streaming content inserted at the position named `tag`.
type MakeContent = fn(&'static str) -> Box<dyn StreamingHandler + Send>;

/// The second half of a UTF-8 sequence split across writes.
const SPLIT_UTF8: [&[u8]; 2] = [b"<i>\xD0", b"\xB6</i>]"];

fn sync_content(tag: &'static str) -> Box<dyn StreamingHandler + Send> {
    streaming!(move |sink| {
        sink.write_str("[", ContentType::Html);
        sink.write_str(tag, ContentType::Text);
        for part in SPLIT_UTF8 {
            sink.write_utf8_chunk(part, ContentType::Html)?;
        }
        Ok(())
    })
}

/// Like [`sync_content`], waiting between writes and leaving part of it to the final flush.
fn async_content(tag: &'static str) -> Box<dyn StreamingHandler + Send> {
    async_streaming(async move |sink| {
        sink.write_str("[", ContentType::Html);
        sink.flush().await?;
        YieldTimes(1).await;
        sink.write_str(tag, ContentType::Text);
        for part in SPLIT_UTF8 {
            sink.write_utf8_chunk(part, ContentType::Html)?;
            YieldTimes(1).await;
        }
        Ok(())
    })
}

/// Handlers inserting content in every position supported by streaming methods.
fn settings(make: MakeContent, encoding: &'static str) -> Settings<'static, 'static> {
    Settings {
        element_content_handlers: vec![
            element!("div", move |el| {
                el.streaming_before(make("before"));
                el.streaming_after(make("after"));
                el.streaming_prepend(make("prepend"));
                el.streaming_append(make("append"));
                el.on_end_tag(end_tag!(move |end| {
                    end.streaming_before(make("end-before"));
                    end.streaming_after(make("end-after"));
                    Ok(())
                }))
            }),
            element!("span", move |el| {
                el.streaming_set_inner_content(make("inner"));
                Ok(())
            }),
            element!("em", move |el| {
                el.streaming_replace(make("replace"));
                Ok(())
            }),
            element!("b", move |el| {
                el.on_end_tag(end_tag!(move |end| {
                    end.streaming_replace(make("end-replace"));
                    Ok(())
                }))
            }),
            text!("p", move |t| {
                if !t.as_str().is_empty() {
                    t.streaming_before(make("t-before"));
                    t.streaming_after(make("t-after"));
                }
                Ok(())
            }),
            text!("q", move |t| {
                t.streaming_replace(make("t-replace"));
                Ok(())
            }),
            comments!("*", move |c| {
                if c.text() == "r" {
                    c.streaming_replace(make("c-replace"));
                } else {
                    c.streaming_before(make("c-before"));
                    c.streaming_after(make("c-after"));
                }
                Ok(())
            }),
        ],
        encoding: AsciiCompatibleEncoding::new(Encoding::for_label(encoding.as_bytes()).unwrap())
            .unwrap(),
        ..Settings::new()
    }
}

const INPUT: &[u8] = b"<div><!--c-->x<span>old</span><em>gone</em><b>bold</b>\
    <p>text <!--r--> more</p><q>quoted</q></div>tail";

/// An async sink that makes the rewriter wait before accepting each chunk, and fails
/// once it got `fail_after` chunks.
struct TestSink {
    output: Rc<RefCell<Vec<u8>>>,
    fail_after: usize,
}

impl AsyncOutputSink for TestSink {
    async fn handle_chunk(&mut self, chunk: &[u8]) -> Result<(), Box<dyn Error + Send + Sync>> {
        YieldTimes(1).await;
        if self.fail_after == 0 {
            return Err("sink failed".into());
        }
        self.fail_after -= 1;
        self.output.borrow_mut().extend_from_slice(chunk);
        Ok(())
    }
}

/// Runs the async rewriter, returning the output so far and the first error.
fn rewrite_async(
    settings: AsyncSettings<'_, '_>,
    input: &[u8],
    chunk_size: usize,
    fail_after: usize,
) -> (Vec<u8>, Result<(), RewritingError>) {
    let output = Rc::new(RefCell::new(Vec::new()));
    let sink = TestSink {
        output: Rc::clone(&output),
        fail_after,
    };
    let mut rewriter = AsyncHtmlRewriter::new(settings, sink);

    let result = block_on(async {
        for chunk in input.chunks(chunk_size) {
            rewriter.write(chunk).await?;
        }
        rewriter.end().await
    });

    (output.take(), result)
}

#[test]
fn async_streaming_matches_sync_streaming() {
    for encoding in ["utf-8", "windows-1251"] {
        for chunk_size in [1, 5, usize::MAX] {
            // NOTE: text chunks, and so the text handler calls, depend on the chunking.
            let mut expected = Vec::new();
            let mut rewriter = HtmlRewriter::new(settings(sync_content, encoding), |c: &[u8]| {
                expected.extend_from_slice(c);
            });
            for chunk in INPUT.chunks(chunk_size) {
                rewriter.write(chunk).unwrap();
            }
            rewriter.end().unwrap();

            // NOTE: an async text handler makes the text queued, so its content is
            // serialized by the driver.
            for queue_text in [false, true] {
                let mut settings = AsyncSettings::from(settings(async_content, encoding));
                if queue_text {
                    settings = settings
                        .append_element_content_handler(async_text!("p, q", async |_| Ok(())));
                }
                let (output, result) = rewrite_async(settings, INPUT, chunk_size, usize::MAX);

                result.unwrap();
                assert_eq!(
                    String::from_utf8_lossy(&output),
                    String::from_utf8_lossy(&expected),
                    "{encoding}, chunk size {chunk_size}, queue text {queue_text}"
                );
            }
        }
    }
}

#[test]
fn sync_rewriter_rejects_async_streaming() {
    let mut rewriter = HtmlRewriter::new(settings(async_content, "utf-8"), |_: &[u8]| {});
    let result = rewriter.write(INPUT).and_then(|()| rewriter.end());

    assert!(matches!(
        result,
        Err(RewritingError::ContentHandlerError(e))
            if e.to_string() == "async streaming content is only supported by AsyncHtmlRewriter"
    ));
}

/// Async content runs when the output reaches it: handlers of later content in the same
/// chunk don't wait for it, but the output stays in document order. (An async handler
/// would: the queue, async content included, is drained before async handlers run.)
#[test]
fn later_handlers_run_before_async_content() {
    let log = Rc::new(RefCell::new(Vec::new()));
    let content_log = Rc::clone(&log);
    let log_for_span = Rc::clone(&log);
    let settings = settings_with_content(async move |sink| {
        content_log.borrow_mut().push("content");
        sink.write_str("[c]", ContentType::Html);
        Ok(())
    })
    .append_element_content_handler(element!("span", move |_| {
        log_for_span.borrow_mut().push("span");
        Ok(())
    }));

    let (output, result) = rewrite_async(
        settings,
        b"<div></div><span></span>",
        usize::MAX,
        usize::MAX,
    );

    result.unwrap();
    assert_eq!(output, b"<div>[c]</div><span></span>");
    assert_eq!(*log.borrow(), ["span", "content"]);
}

fn settings_with_content(
    content: impl AsyncFnOnce(&mut AsyncStreamingHandlerSink<'_>) -> HandlerResult + 'static,
) -> AsyncSettings<'static, 'static> {
    let mut content = Some(async_streaming(content));

    AsyncSettings::from(Settings {
        element_content_handlers: vec![element!("div", move |el| {
            if let Some(content) = content.take() {
                el.streaming_append(content);
            }
            Ok(())
        })],
        ..Settings::new()
    })
}

#[test]
fn content_errors_are_handler_errors() {
    let settings = settings_with_content(async |sink| {
        sink.write_str("[partial]", ContentType::Html);
        sink.flush().await?;
        Err("content failed".into())
    });

    let (output, result) = rewrite_async(settings, b"<div></div>", usize::MAX, usize::MAX);

    assert!(matches!(
        result,
        Err(RewritingError::ContentHandlerError(e)) if e.to_string() == "content failed"
    ));
    assert_eq!(output, b"<div>[partial]");
}

#[test]
fn sink_errors_in_content_are_sink_errors() {
    let settings = settings_with_content(async |sink| {
        sink.write_str("[c]", ContentType::Html);
        sink.flush().await
    });

    // NOTE: the sink accepts `<div>` only.
    let (output, result) = rewrite_async(settings, b"<div></div>", usize::MAX, 1);

    assert!(matches!(
        result,
        Err(RewritingError::OutputSinkError(e)) if e.to_string() == "sink failed"
    ));
    assert_eq!(output, b"<div>");
}

#[test]
fn content_never_output_is_dropped() {
    /// Sets the flag when dropped.
    struct DropFlag(Rc<Cell<bool>>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }

    let dropped = Rc::new(Cell::new(false));
    let dropped_by_content = Rc::clone(&dropped);
    let settings = AsyncSettings::new().append_element_content_handler(async_element!(
        "div",
        async move |el| {
            let flag = DropFlag(Rc::clone(&dropped_by_content));
            el.streaming_append(async_streaming(async move |_| {
                drop(flag);
                unreachable!("replaced content must not run");
            }));
            el.set_inner_content("x", ContentType::Text);
            Ok(())
        }
    ));

    let (output, result) = rewrite_async(settings, b"<div></div>", usize::MAX, usize::MAX);

    result.unwrap();
    assert_eq!(output, b"<div>x</div>");
    assert!(dropped.get());
}
