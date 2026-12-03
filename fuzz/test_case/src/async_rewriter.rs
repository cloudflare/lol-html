//! Differential fuzzing of `AsyncHtmlRewriter` against `HtmlRewriter`: the same handlers,
//! once all sync and once with async ones interleaved, must give the same output.

use super::{get_random_encoding, get_random_selector};
use encoding_rs::Encoding;
use lol_html::html_content::{ContentType, Element};
use lol_html::{
    AsyncHtmlRewriter, AsyncSettings, HtmlRewriter, Settings, async_comments, async_element,
    async_text, comments, element, streaming, text,
};
use std::future::Future;
use std::pin::{Pin, pin};
use std::task::{Context, Poll, Waker};

/// Completes after returning `Pending` the given number of times, waking itself each time.
struct YieldTimes(u32);

impl Future for YieldTimes {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.0 == 0 {
            return Poll::Ready(());
        }
        self.0 -= 1;
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

/// Polls `future` to completion. Only for futures that wake themselves, like
/// [`YieldTimes`].
fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let mut cx = Context::from_waker(Waker::noop());

    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return output;
        }
    }
}

/// The element handler shared by both rewriters.
fn on_element(el: &mut Element<'_, '_>, selector: &str) {
    el.before(&format!("<!--[E('{selector}')]-->"), ContentType::Html);
    el.set_attribute("data-x", "y").unwrap();

    if el.tag_name() == "b" {
        el.streaming_set_inner_content(streaming!(|sink| {
            sink.write_str("<!--inner-->", ContentType::Html);
            Ok(())
        }));
    } else if el.tag_name() == "i" {
        el.remove();
    }
}

/// Handlers making every token observable; the async rewriter gets them on top of the
/// shared ones, as async handlers, so it suspends and queues text everywhere.
fn shared_settings(
    selector: &'static str,
    encoding: &'static Encoding,
) -> Settings<'static, 'static> {
    Settings::new()
        .with_enable_esi_tags(true)
        .with_encoding(encoding.try_into().unwrap())
        .with_strict(false)
        .append_element_content_handler(element!(selector, move |el| {
            on_element(el, selector);
            Ok(())
        }))
        .append_element_content_handler(comments!(selector, |c| {
            c.after("<!--[C]-->", ContentType::Html);
            Ok(())
        }))
        .append_element_content_handler(text!(selector, |t| {
            if t.last_in_text_node() {
                t.after("[/T]", ContentType::Text);
            }
            Ok(())
        }))
}

pub fn run_async_rewriter(data: &[u8]) {
    let Some((&chunk_size, data)) = data.split_first() else {
        return;
    };
    let chunk_size = usize::from(chunk_size).max(1);
    let selector = get_random_selector();
    let encoding = get_random_encoding();

    let mut expected = Vec::new();
    let mut rewriter = HtmlRewriter::new(
        shared_settings(selector, encoding)
            .append_element_content_handler(element!("*", |el| {
                el.prepend("[*]", ContentType::Text);
                Ok(())
            }))
            .append_element_content_handler(comments!("*", |_| Ok(())))
            .append_element_content_handler(text!("*", |_| Ok(()))),
        |c: &[u8]| expected.extend_from_slice(c),
    );
    for chunk in data.chunks(chunk_size) {
        rewriter.write(chunk).unwrap();
    }
    rewriter.end().unwrap();

    let mut actual = Vec::new();
    let mut rewriter = AsyncHtmlRewriter::new(
        AsyncSettings::from(shared_settings(selector, encoding))
            .append_element_content_handler(async_element!("*", async |el| {
                YieldTimes(1).await;
                el.prepend("[*]", ContentType::Text);
                Ok(())
            }))
            .append_element_content_handler(async_comments!("*", async |_| {
                YieldTimes(1).await;
                Ok(())
            }))
            .append_element_content_handler(async_text!("*", async |_| {
                YieldTimes(1).await;
                Ok(())
            })),
        |c: &[u8]| actual.extend_from_slice(c),
    );
    block_on(async {
        for chunk in data.chunks(chunk_size) {
            rewriter.write(chunk).await.unwrap();
        }
        rewriter.end().await.unwrap();
    });

    assert_eq!(
        String::from_utf8_lossy(&actual),
        String::from_utf8_lossy(&expected),
        "selector: {selector}, encoding: {}, chunk size: {chunk_size}",
        encoding.name()
    );
}

#[cfg(test)]
mod tests {
    use super::run_async_rewriter;
    use rand::Rng;

    /// Runs the harness on random HTML-ish inputs (cargo-fuzz isn't needed for this).
    #[test]
    fn smoke() {
        const PARTS: &[&[u8]] = &[
            b"<p>",
            b"</p>",
            b"<b>",
            b"</b>",
            b"<i>",
            b"</i>",
            b"<a href=x>",
            b"</a>",
            b"<!--c-->",
            b"<script>",
            b"</script>",
            b"<textarea>",
            b"</textarea>",
            b"<svg>",
            b"</svg>",
            b"<meta charset=windows-1251>",
            b"text ",
            b"&amp;",
            b"\xC3\xA9",
            b"\xFF",
            b"<",
            b">",
            b"<esi:include/>",
            b"<br/>",
        ];
        let mut rng = rand::rng();

        for _ in 0..3000 {
            let mut data = vec![rng.random_range(1..=16)];
            for _ in 0..rng.random_range(0..30) {
                data.extend_from_slice(PARTS[rng.random_range(0..PARTS.len())]);
            }
            run_async_rewriter(&data);
        }
    }
}
