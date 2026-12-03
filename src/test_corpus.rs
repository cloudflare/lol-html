//! Test-only helpers shared by unit tests: an HTML input corpus and a minimal executor.

use std::future::Future;
use std::path::Path;
use std::pin::{Pin, pin};
use std::task::{Context, Poll, Waker};

/// Inputs from the html5lib tree-construction (`#data` sections) and tokenizer suites,
/// plus cases aimed at parser states around suspension points.
pub(crate) fn html_inputs() -> Vec<String> {
    let data_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
    let mut inputs: Vec<String> = [
        "<!-- unterminated comment at EOF",
        "<!DOCTYPE html",
        "a<!---->b<!DOCTYPE x>c<?bogus>d<!bogus>e",
        "<script><!--<script>x</script>y--></script>z",
        "<script><!--<script>a<b</script>c</script>",
        "<svg><![CDATA[x<y]]><!--c--></svg><p>",
        "<math><mi><svg><foreignObject><p>x</p></foreignObject></svg></mi></math>",
        "<textarea><!--x--></textarea><title>&amp;</title><style>a<b</style>",
        "<plaintext><b><!--x-->",
        "<template><tr><td>x</td></tr></template><noscript><p></noscript>",
        "<div a=1 b='2' c=\"3\" d>text</div >",
    ]
    .into_iter()
    .map(String::from)
    .collect();

    for path in glob::glob(data_dir.join("tree-construction/*.dat").to_str().unwrap()).unwrap() {
        let content = std::fs::read_to_string(path.unwrap()).unwrap();

        for section in content.split("#data\n").skip(1) {
            if let Some((data, _)) = section.split_once("\n#errors") {
                inputs.push(data.to_owned());
            }
        }
    }

    let tokenizer_glob = data_dir.join("html5lib-tests/tokenizer/*.test");

    for path in glob::glob(tokenizer_glob.to_str().unwrap()).unwrap() {
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path.unwrap()).unwrap()).unwrap();

        for test in json["tests"].as_array().into_iter().flatten() {
            // NOTE: double-escaped inputs may encode lone surrogates; they don't add
            // coverage and can't be represented as UTF-8.
            if test["doubleEscaped"].as_bool() != Some(true)
                && let Some(input) = test["input"].as_str()
            {
                inputs.push(input.to_owned());
            }
        }
    }

    assert!(inputs.len() > 1000, "html5lib test data is missing");

    inputs
}

/// Completes after returning `Pending` the given number of times (waking itself each
/// time), to exercise suspension points of the code awaiting it.
pub(crate) struct YieldTimes(pub u32);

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

/// Polls `future` to completion on the current thread. Only for futures that make
/// progress on every poll, like [`YieldTimes`]: a future waiting for an external wake-up
/// would spin forever.
pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let mut cx = Context::from_waker(Waker::noop());

    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return output;
        }
    }
}
