//! `AsyncHtmlRewriter` in the situations the equivalence test doesn't reach: failing
//! handlers (with and without graceful bail-out), memory limits, cancelled calls and
//! `<meta charset>` changes while work is queued.

use super::*;
use crate::errors::RewritingError;
use crate::html_content::ContentType;
use crate::test_corpus::{YieldTimes, block_on};
use crate::{
    AsciiCompatibleEncoding, HandlerResult, HtmlRewriter, MemorySettings, OutputSink, Settings,
    async_comments, async_element, async_end, async_text, bail_out, comments, element, end,
    end_tag, text,
};
use std::cell::{Cell, RefCell};
use std::error::Error;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::pin;
use std::rc::Rc;
use std::task::{Context, Waker};

/// Counts handler calls, failing the call with index `fail_at`.
#[derive(Clone)]
struct FailingStep {
    calls: Rc<Cell<usize>>,
    fail_at: usize,
}

impl FailingStep {
    fn call(&self) -> HandlerResult {
        let idx = self.calls.get();
        self.calls.set(idx + 1);

        if idx == self.fail_at {
            Err(format!("handler {idx} failed").into())
        } else {
            Ok(())
        }
    }
}

/// Options shared by both rewriters: a bail-out handler that marks the output.
fn base_settings(bail_out: bool) -> Settings<'static, 'static> {
    Settings::new()
        .with_strict(false)
        .with_graceful_bail_out_on_content_handler_error(bail_out)
        .append_bail_out_handler(bail_out!(|err, bail_out| {
            bail_out.append(&format!("[bail: {err}]"), ContentType::Text);
        }))
}

fn failing_sync_settings(step: &FailingStep, bail_out: bool) -> Settings<'static, 'static> {
    let [s1, s2, s3, s4] = std::array::from_fn(|_| step.clone());

    base_settings(bail_out)
        .append_element_content_handler(element!("*", move |el| {
            s1.call()?;
            el.set_attribute("x", "1")?;
            if el.can_have_content() {
                let s1 = s1.clone();
                el.on_end_tag(end_tag!(move |end| {
                    s1.call()?;
                    end.after("[e]", ContentType::Html);
                    Ok(())
                }))?;
            }
            Ok(())
        }))
        .append_element_content_handler(text!("*", move |t| {
            s2.call()?;
            t.after("[t]", ContentType::Html);
            Ok(())
        }))
        .append_element_content_handler(comments!("*", move |c| {
            s3.call()?;
            c.after("[c]", ContentType::Html);
            Ok(())
        }))
        .append_document_content_handler(end!(move |e| {
            s4.call()?;
            e.append("[end]", ContentType::Html);
            Ok(())
        }))
}

/// `failing_sync_settings()` with async handlers.
fn failing_async_settings(step: &FailingStep, bail_out: bool) -> AsyncSettings<'static, 'static> {
    let [s1, s2, s3, s4] = std::array::from_fn(|_| step.clone());

    AsyncSettings::from(base_settings(bail_out))
        .append_element_content_handler(async_element!("*", async move |el| {
            YieldTimes(1).await;
            s1.call()?;
            el.set_attribute("x", "1")?;
            if el.can_have_content() {
                let s1 = s1.clone();
                el.on_end_tag_async(async move |end| {
                    YieldTimes(1).await;
                    s1.call()?;
                    end.after("[e]", ContentType::Html);
                    Ok(())
                })?;
            }
            Ok(())
        }))
        .append_element_content_handler(async_text!("*", async move |t| {
            YieldTimes(1).await;
            s2.call()?;
            t.after("[t]", ContentType::Html);
            Ok(())
        }))
        .append_element_content_handler(async_comments!("*", async move |c| {
            YieldTimes(1).await;
            s3.call()?;
            c.after("[c]", ContentType::Html);
            Ok(())
        }))
        .append_document_content_handler(async_end!(async move |e| {
            YieldTimes(1).await;
            s4.call()?;
            e.append("[end]", ContentType::Html);
            Ok(())
        }))
}

/// Output, error message and handler call count of a rewrite that stops at the first error.
type Outcome = (String, Option<String>, usize);

fn run_sync(input: &[u8], chunk_size: usize, step: &FailingStep, bail_out: bool) -> Outcome {
    let mut output = Vec::new();
    let mut rewriter = HtmlRewriter::new(failing_sync_settings(step, bail_out), |c: &[u8]| {
        output.extend_from_slice(c);
    });

    let mut result = Ok(());
    for chunk in input.chunks(chunk_size) {
        result = rewriter.write(chunk);
        if result.is_err() {
            break;
        }
    }
    if result.is_ok() {
        result = rewriter.end();
    }

    let error = result.err().map(|e| e.to_string());
    (
        String::from_utf8_lossy(&output).into_owned(),
        error,
        step.calls.get(),
    )
}

fn run_async(input: &[u8], chunk_size: usize, step: &FailingStep, bail_out: bool) -> Outcome {
    let output = Rc::new(RefCell::new(Vec::new()));
    let sink = {
        let output = Rc::clone(&output);
        move |c: &[u8]| output.borrow_mut().extend_from_slice(c)
    };
    let mut rewriter = AsyncHtmlRewriter::new(failing_async_settings(step, bail_out), sink);

    let result = block_on(async {
        for chunk in input.chunks(chunk_size) {
            rewriter.write(chunk).await?;
        }
        rewriter.end().await
    });

    let error = result.err().map(|e| e.to_string());
    let output = output.take();
    (
        String::from_utf8_lossy(&output).into_owned(),
        error,
        step.calls.get(),
    )
}

/// A failing async handler stops rewriting at the same point, with the same output
/// (including the graceful bail-out's raw rest of the input), as a failing sync handler.
#[test]
fn failing_handlers_match_sync_rewriter() {
    let inputs: &[&[u8]] = &[
        b"<div>a<!--c--><p>b<b>c</b>d</p>e</div>f",
        b"<ul><li>one<li>two</ul><script>x<y</script><!--z-->",
        b"<!doctype html><title>t</title><svg><path/></svg>tail",
    ];

    for input in inputs {
        let new_step = |fail_at| FailingStep {
            calls: Rc::default(),
            fail_at,
        };
        let total_calls = run_sync(input, usize::MAX, &new_step(usize::MAX), false).2;

        for chunk_size in [usize::MAX, 3] {
            for bail_out in [false, true] {
                for fail_at in 0..=total_calls {
                    let expected = run_sync(input, chunk_size, &new_step(fail_at), bail_out);
                    let actual = run_async(input, chunk_size, &new_step(fail_at), bail_out);

                    assert_eq!(
                        actual,
                        expected,
                        "input: {:?}, chunk size: {chunk_size}, bail out: {bail_out}, \
                         fail at: {fail_at}",
                        String::from_utf8_lossy(input)
                    );
                }
            }
        }
    }
}

/// Queued text is retained input, charged to the memory limit (unlike in the sync
/// rewriter, which never keeps a whole text chunk). The graceful bail-out still hands
/// every input byte to the sink.
#[test]
fn queued_text_counts_toward_memory_limit() {
    let input = format!("<p>{}</p>", "x".repeat(4096));

    for bail_out in [false, true] {
        let settings = AsyncSettings::new()
            .with_memory_settings(
                MemorySettings::new()
                    .with_preallocated_parsing_buffer_size(0)
                    .with_max_allowed_memory_usage(1024)
                    .with_graceful_bail_out_on_memory_limit_exceeded(bail_out),
            )
            .append_element_content_handler(async_text!("p", async |_| Ok(())));

        let mut output = Vec::new();
        let mut rewriter = AsyncHtmlRewriter::new(settings, |c: &[u8]| output.extend_from_slice(c));
        let result = block_on(rewriter.write(input.as_bytes()));

        assert!(
            matches!(result, Err(RewritingError::MemoryLimitExceeded(_))),
            "{result:?}"
        );
        drop(rewriter);

        if bail_out {
            assert_eq!(String::from_utf8(output).unwrap(), input);
        }
    }
}

#[test]
fn cancelled_call_poisons_rewriter() {
    let settings =
        AsyncSettings::new().append_element_content_handler(async_element!("div", async |_| {
            YieldTimes(10).await;
            Ok(())
        }));
    let mut rewriter = AsyncHtmlRewriter::new(settings, |_: &[u8]| {});

    {
        let mut write = pin!(rewriter.write(b"<div>text"));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(write.as_mut().poll(&mut cx).is_pending());
    }

    let result = catch_unwind(AssertUnwindSafe(|| block_on(rewriter.write(b"more"))));
    assert!(result.is_err(), "a cancelled call must poison the rewriter");
}

#[test]
fn failed_call_poisons_rewriter() {
    let settings = AsyncSettings::new()
        .append_element_content_handler(async_element!("div", async |_| Err("failed".into())));
    let mut rewriter = AsyncHtmlRewriter::new(settings, |_: &[u8]| {});

    assert!(block_on(rewriter.write(b"<div>")).is_err());

    let result = catch_unwind(AssertUnwindSafe(|| block_on(rewriter.write(b"more"))));
    assert!(result.is_err(), "a failed call must poison the rewriter");
}

/// Records chunks and encoding changes in one stream, to check their relative order.
#[derive(Default)]
struct EncodingLog(Rc<RefCell<Vec<u8>>>);

impl EncodingLog {
    fn set_encoding(&self, encoding: AsciiCompatibleEncoding) {
        let name = <&encoding_rs::Encoding>::from(encoding).name();
        self.0
            .borrow_mut()
            .extend_from_slice(format!("[{name}]").as_bytes());
    }
}

impl OutputSink for EncodingLog {
    fn handle_chunk(&mut self, chunk: &[u8]) {
        self.0.borrow_mut().extend_from_slice(chunk);
    }

    fn set_encoding(&mut self, encoding: AsciiCompatibleEncoding) {
        EncodingLog::set_encoding(self, encoding);
    }
}

impl AsyncOutputSink for EncodingLog {
    async fn handle_chunk(&mut self, chunk: &[u8]) -> Result<(), Box<dyn Error + Send + Sync>> {
        YieldTimes(1).await;
        self.0.borrow_mut().extend_from_slice(chunk);
        Ok(())
    }

    fn set_encoding(&mut self, encoding: AsciiCompatibleEncoding) {
        EncodingLog::set_encoding(self, encoding);
    }
}

/// A `<meta charset>` applied while text before it is still queued: the queued text and
/// its replacement keep the old encoding, later content gets the new one, and the sink
/// learns about the change between them.
#[test]
fn charset_change_with_queued_text() {
    // NOTE: 0xE6 is "ж" in windows-1251.
    let input: &[u8] = b"<p>a\xC3\xA9</p><meta charset=\"windows-1251\"><p>\xE6</p>";

    let replace_text = |t: &mut crate::html_content::TextChunk<'_>| {
        if !t.as_str().is_empty() {
            let text = format!("<{}ж>", t.as_str());
            t.replace(&text, ContentType::Html);
        }
    };

    for chunk_size in [1, usize::MAX] {
        let expected = EncodingLog::default();
        let expected_output = Rc::clone(&expected.0);
        let mut rewriter = HtmlRewriter::new(
            Settings::new()
                .with_adjust_charset_on_meta_tag(true)
                .append_element_content_handler(text!("p", move |t| {
                    replace_text(t);
                    Ok(())
                })),
            expected,
        );
        for chunk in input.chunks(chunk_size) {
            rewriter.write(chunk).unwrap();
        }
        rewriter.end().unwrap();

        let actual = EncodingLog::default();
        let actual_output = Rc::clone(&actual.0);
        let mut rewriter = AsyncHtmlRewriter::new(
            AsyncSettings::new()
                .with_adjust_charset_on_meta_tag(true)
                .append_element_content_handler(async_text!("p", async move |t| {
                    YieldTimes(1).await;
                    replace_text(t);
                    Ok(())
                }))
                .append_element_content_handler(async_element!("*", async |_| {
                    YieldTimes(1).await;
                    Ok(())
                })),
            actual,
        );
        block_on(async {
            for chunk in input.chunks(chunk_size) {
                rewriter.write(chunk).await.unwrap();
            }
            rewriter.end().await.unwrap();
        });

        assert_eq!(
            String::from_utf8_lossy(&actual_output.borrow()),
            String::from_utf8_lossy(&expected_output.borrow()),
            "chunk size {chunk_size}"
        );
    }
}
