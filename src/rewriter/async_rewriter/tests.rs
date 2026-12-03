//! `AsyncHtmlRewriter` must behave exactly like `HtmlRewriter` with the same handlers made
//! sync: same output, same handler calls in the same order, for any chunking and any mix
//! of sync and async handlers.

use super::*;
use crate::html_content::{Comment, ContentType, Doctype, DocumentEnd, Element, EndTag, TextChunk};
use crate::test_corpus::{YieldTimes, block_on, html_inputs};
use crate::transform_stream::AsyncOutputSink;
use crate::{
    AsyncDocumentContentHandlers, AsyncElementContentHandlers, DocumentContentHandlers,
    ElementContentHandlers, HandlerResult, HtmlRewriter, Settings, comments, doc_comments,
    doc_text, doctype, element, end, text,
};
use std::borrow::Cow;
use std::cell::RefCell;
use std::error::Error;
use std::rc::Rc;

type Log = Rc<RefCell<Vec<String>>>;

/// Which of the test handlers are async.
#[derive(Clone, Copy, Debug)]
enum AsyncPolicy {
    /// All sync, but run by the async rewriter.
    Nothing,
    Everything,
    /// Every other handler kind, so sync and async handlers interleave.
    Alternating,
}

impl AsyncPolicy {
    /// Whether the handler kind `idx` is async.
    const fn is_async(self, idx: usize) -> bool {
        match self {
            Self::Nothing => false,
            Self::Everything => true,
            Self::Alternating => idx.is_multiple_of(2),
        }
    }
}

// The handlers' effects, shared by the sync and the async versions. They exercise
// attribute and tag modifications, end tag handlers, content removal (which makes queued
// text unemitted) and text, comment, doctype and document end mutations.

fn on_element(el: &mut Element<'_, '_>, log: &Log) {
    let name = el.tag_name();
    log.borrow_mut().push(format!("element:{name}"));
    el.set_attribute("data-x", "1").unwrap();

    if name == "b" && el.can_have_content() {
        el.set_inner_content("[B]", ContentType::Text);
    }

    // NOTE: goes to the end tag's mutations, which its handlers then build on.
    if name == "p" {
        el.append("[app]", ContentType::Html);
    }
}

/// A second element handler with a narrow selector: it must stay inactive for other
/// elements.
fn on_some_element(el: &mut Element<'_, '_>, log: &Log) {
    log.borrow_mut()
        .push(format!("some_element:{}", el.tag_name()));
    el.before("[some]", ContentType::Html);
}

/// The end tag handlers an element gets.
#[derive(Clone, Copy, PartialEq)]
enum EndTagHandlers {
    None,
    One,
    /// The second one is added with `on_end_tag_async` when async handlers are tested.
    Two,
}

fn end_tag_handlers(el: &Element<'_, '_>) -> EndTagHandlers {
    match el.tag_name().len() % 3 {
        _ if !el.can_have_content() => EndTagHandlers::None,
        0 => EndTagHandlers::Two,
        1 => EndTagHandlers::None,
        _ => EndTagHandlers::One,
    }
}

fn on_end_tag(end: &mut EndTag<'_>, log: &Log, idx: usize) {
    log.borrow_mut()
        .push(format!("end_tag{idx}:{}", end.name()));
    end.before(&format!("[/{idx}]"), ContentType::Html);
}

fn on_text(text: &mut TextChunk<'_>, log: &Log, kind: &str) {
    log.borrow_mut().push(format!(
        "{kind}:{}:{}",
        text.as_str(),
        text.last_in_text_node()
    ));
    if text.last_in_text_node() {
        text.after("~", ContentType::Text);
    }
}

fn on_comment(comment: &mut Comment<'_>, log: &Log, kind: &str) {
    log.borrow_mut().push(format!("{kind}:{}", comment.text()));
    comment.after("[c]", ContentType::Html);
}

fn on_doctype(doctype: &mut Doctype<'_>, log: &Log) {
    log.borrow_mut()
        .push(format!("doctype:{:?}", doctype.name()));
}

fn on_end(end: &mut DocumentEnd<'_>, log: &Log) {
    log.borrow_mut().push("end".into());
    end.append("[end]", ContentType::Html);
}

fn sync_settings(log: &Log) -> Settings<'static, 'static> {
    let [l1, l2, l3, l4, l5, l6, l7, l8] = std::array::from_fn(|_| log.clone());

    Settings::new()
        .with_strict(false)
        .append_element_content_handler(element!("*", move |el| {
            on_element(el, &l1);
            add_end_tag_handlers(el, &l1, false)
        }))
        .append_element_content_handler(element!("p, b, span", move |el| {
            on_some_element(el, &l8);
            Ok(())
        }))
        .append_element_content_handler(text!("p, b", move |t| {
            on_text(t, &l2, "text");
            Ok(())
        }))
        .append_element_content_handler(comments!("div", move |c| {
            on_comment(c, &l3, "comment");
            Ok(())
        }))
        .append_document_content_handler(doc_text!(move |t| {
            on_text(t, &l4, "doc_text");
            Ok(())
        }))
        .append_document_content_handler(doc_comments!(move |c| {
            on_comment(c, &l5, "doc_comment");
            Ok(())
        }))
        .append_document_content_handler(doctype!(move |d| {
            on_doctype(d, &l6);
            Ok(())
        }))
        .append_document_content_handler(end!(move |e| {
            on_end(e, &l7);
            Ok(())
        }))
}

/// The handlers of `sync_settings()`, async where `policy` says so. Async handlers yield
/// before and after their effect, so the rewriter really has to wait for them.
fn async_settings(log: &Log, policy: AsyncPolicy) -> AsyncSettings<'static, 'static> {
    let mut settings = AsyncSettings::new().with_strict(false);
    let selector = |s: &str| Cow::Owned(s.parse::<crate::Selector>().unwrap());

    let log1 = log.clone();
    let end_tag_async = policy.is_async(1);
    let handlers = if policy.is_async(0) {
        AsyncElementContentHandlers::default().element(async move |el| {
            YieldTimes(1).await;
            on_element(el, &log1);
            add_end_tag_handlers(el, &log1, end_tag_async)?;
            YieldTimes(1).await;
            Ok(())
        })
    } else {
        AsyncElementContentHandlers::default().element_sync(move |el: &mut Element<'_, '_>| {
            on_element(el, &log1);
            add_end_tag_handlers(el, &log1, end_tag_async)
        })
    };
    settings = settings.append_element_content_handler((selector("*"), handlers));

    let log8 = log.clone();
    let handlers = if policy.is_async(8) {
        AsyncElementContentHandlers::default().element(async move |el| {
            YieldTimes(1).await;
            on_some_element(el, &log8);
            Ok(())
        })
    } else {
        AsyncElementContentHandlers::default().element_sync(move |el: &mut Element<'_, '_>| {
            on_some_element(el, &log8);
            Ok(())
        })
    };
    settings = settings.append_element_content_handler((selector("p, b, span"), handlers));

    let log2 = log.clone();
    let handlers = if policy.is_async(2) {
        AsyncElementContentHandlers::default().text(async move |t| {
            YieldTimes(1).await;
            on_text(t, &log2, "text");
            Ok(())
        })
    } else {
        AsyncElementContentHandlers::default().text_sync(move |t: &mut TextChunk<'_>| {
            on_text(t, &log2, "text");
            Ok(())
        })
    };
    settings = settings.append_element_content_handler((selector("p, b"), handlers));

    let log3 = log.clone();
    let handlers = if policy.is_async(3) {
        AsyncElementContentHandlers::default().comments(async move |c| {
            YieldTimes(2).await;
            on_comment(c, &log3, "comment");
            Ok(())
        })
    } else {
        ElementContentHandlers::default()
            .comments(move |c: &mut Comment<'_>| {
                on_comment(c, &log3, "comment");
                Ok(())
            })
            .into()
    };
    settings = settings.append_element_content_handler((selector("div"), handlers));

    let log4 = log.clone();
    settings = settings.append_document_content_handler(if policy.is_async(4) {
        AsyncDocumentContentHandlers::default().text(async move |t| {
            YieldTimes(1).await;
            on_text(t, &log4, "doc_text");
            Ok(())
        })
    } else {
        AsyncDocumentContentHandlers::default().text_sync(move |t: &mut TextChunk<'_>| {
            on_text(t, &log4, "doc_text");
            Ok(())
        })
    });

    let log5 = log.clone();
    settings = settings.append_document_content_handler(if policy.is_async(5) {
        AsyncDocumentContentHandlers::default().comments(async move |c| {
            YieldTimes(1).await;
            on_comment(c, &log5, "doc_comment");
            Ok(())
        })
    } else {
        DocumentContentHandlers::default()
            .comments(move |c: &mut Comment<'_>| {
                on_comment(c, &log5, "doc_comment");
                Ok(())
            })
            .into()
    });

    let log6 = log.clone();
    settings = settings.append_document_content_handler(if policy.is_async(6) {
        AsyncDocumentContentHandlers::default().doctype(async move |d| {
            YieldTimes(1).await;
            on_doctype(d, &log6);
            Ok(())
        })
    } else {
        AsyncDocumentContentHandlers::default().doctype_sync(move |d: &mut Doctype<'_>| {
            on_doctype(d, &log6);
            Ok(())
        })
    });

    let log7 = log.clone();
    settings.append_document_content_handler(if policy.is_async(7) {
        AsyncDocumentContentHandlers::default().end(async move |e| {
            YieldTimes(1).await;
            on_end(e, &log7);
            Ok(())
        })
    } else {
        AsyncDocumentContentHandlers::default().end_sync(move |e: &mut DocumentEnd<'_>| {
            on_end(e, &log7);
            Ok(())
        })
    })
}

/// Adds the end tag handlers that `end_tag_handlers()` assigns to `el`; the second of
/// two with `on_end_tag_async` if `use_async`.
fn add_end_tag_handlers(el: &mut Element<'_, '_>, log: &Log, use_async: bool) -> HandlerResult {
    let handlers = end_tag_handlers(el);

    if handlers != EndTagHandlers::None {
        let log = log.clone();
        el.on_end_tag(Box::new(move |end| {
            on_end_tag(end, &log, 1);
            Ok(())
        }))?;
    }

    if handlers == EndTagHandlers::Two {
        let log = log.clone();
        if use_async {
            el.on_end_tag_async(async move |end| {
                YieldTimes(1).await;
                on_end_tag(end, &log, 2);
                Ok(())
            })?;
        } else {
            el.on_end_tag(Box::new(move |end| {
                on_end_tag(end, &log, 2);
                Ok(())
            }))?;
        }
    }

    Ok(())
}

/// An async sink that makes the rewriter wait before accepting each chunk.
struct YieldingSink(Rc<RefCell<Vec<u8>>>);

impl AsyncOutputSink for YieldingSink {
    async fn handle_chunk(&mut self, chunk: &[u8]) -> Result<(), Box<dyn Error + Send + Sync>> {
        YieldTimes(1).await;
        self.0.borrow_mut().extend_from_slice(chunk);
        Ok(())
    }
}

fn rewrite_sync(input: &[u8], chunk_size: usize) -> (String, Vec<String>) {
    let log = Log::default();
    let mut output = Vec::new();
    let mut rewriter = HtmlRewriter::new(sync_settings(&log), |c: &[u8]| {
        output.extend_from_slice(c);
    });

    for chunk in input.chunks(chunk_size) {
        rewriter.write(chunk).unwrap();
    }
    rewriter.end().unwrap();

    (String::from_utf8_lossy(&output).into_owned(), log.take())
}

fn rewrite_async(input: &[u8], chunk_size: usize, policy: AsyncPolicy) -> (String, Vec<String>) {
    let log = Log::default();
    let output = Rc::new(RefCell::new(Vec::new()));
    let mut rewriter = AsyncHtmlRewriter::new(
        async_settings(&log, policy),
        YieldingSink(Rc::clone(&output)),
    );

    block_on(async {
        for chunk in input.chunks(chunk_size) {
            rewriter.write(chunk).await.unwrap();
        }
        rewriter.end().await.unwrap();
    });

    let output = output.take();
    (String::from_utf8_lossy(&output).into_owned(), log.take())
}

#[test]
fn async_rewriter_matches_sync_rewriter() {
    for input in &html_inputs() {
        for chunk_size in [usize::MAX, 7] {
            let expected = rewrite_sync(input.as_bytes(), chunk_size);

            for policy in [
                AsyncPolicy::Nothing,
                AsyncPolicy::Everything,
                AsyncPolicy::Alternating,
            ] {
                let actual = rewrite_async(input.as_bytes(), chunk_size, policy);

                assert_eq!(
                    actual.1, expected.1,
                    "handler log; input: {input:?}, chunk size: {chunk_size}, {policy:?}"
                );
                assert_eq!(
                    actual.0, expected.0,
                    "output; input: {input:?}, chunk size: {chunk_size}, {policy:?}"
                );
            }
        }
    }
}
