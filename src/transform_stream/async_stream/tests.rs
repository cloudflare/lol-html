//! The async driver must produce the same output, with the same handler calls in the same
//! order, as the sync stream, whichever tokens have async handlers, for any chunking.

use super::super::{SyncMode, TransformStreamSettings};
use super::*;
use crate::AsciiCompatibleEncoding;
use crate::base::SharedEncoding;
use crate::html::{LocalName, Namespace};
use crate::memory::SharedMemoryLimiter;
use crate::rewritable_units::{ContentType, DocumentEnd, TextChunk, Token, TokenCaptureFlags};
use crate::test_corpus::{YieldTimes, block_on, html_inputs};
use crate::transform_stream::{StartTagHandlingResult, TransformController};
use std::cell::{Cell, RefCell};
use std::error::Error;
use std::rc::Rc;

/// Which handlers of [`TestController`] are async.
#[derive(Clone, Copy, Debug)]
enum AsyncPolicy {
    Nothing,
    Everything,
    /// Only text handlers: tags and comments suspend only because text is queued.
    TextOnly,
    /// Some tags and comments (by their description), never text: text gets queued only
    /// because a suspension is pending.
    SomeTags,
}

/// Captures every token and mutates it the same way whether the handler is sync or async;
/// records handler calls in `log`.
struct TestController {
    policy: AsyncPolicy,
    log: Rc<RefCell<Vec<String>>>,
    /// Set while an async handler is in progress, to check handlers never overlap.
    in_handler: Rc<Cell<bool>>,
}

/// A chunking-independent description of the token, recorded in the log.
fn describe(token: &Token<'_>) -> String {
    match token {
        Token::StartTag(t) => format!("start:{}", t.name()),
        Token::EndTag(t) => format!("end:{}", t.name()),
        Token::Comment(c) => format!("comment:{}", c.text()),
        Token::Doctype(d) => format!("doctype:{:?}", d.name()),
        Token::TextChunk(t) => format!("text:{}:{}", t.as_str(), t.last_in_text_node()),
    }
}

/// The mutation every handler applies, so outputs show that handlers ran.
fn mutate(token: &mut Token<'_>) {
    match token {
        Token::StartTag(t) => t.after("[s]", ContentType::Html),
        Token::EndTag(t) => t.before("[e]", ContentType::Html),
        Token::Comment(c) => c.after("[c]", ContentType::Html),
        Token::Doctype(_) => {}
        Token::TextChunk(t) => t.after("~", ContentType::Text),
    }
}

impl TestController {
    fn is_async(&self, token: &Token<'_>) -> bool {
        match (self.policy, token) {
            (AsyncPolicy::Nothing, _) => false,
            (AsyncPolicy::Everything, _) => true,
            (AsyncPolicy::TextOnly, token) => matches!(token, Token::TextChunk(_)),
            (AsyncPolicy::SomeTags, Token::TextChunk(_)) => false,
            (AsyncPolicy::SomeTags, token) => !describe(token).len().is_multiple_of(3),
        }
    }

    /// The async handler: yields a token-dependent number of times around the mutation.
    async fn handle_async(&mut self, token: &mut Token<'_>) {
        let description = describe(token);

        assert!(!self.in_handler.replace(true), "handlers overlap");
        YieldTimes(u32::try_from(description.len() % 3).unwrap()).await;
        mutate(token);
        self.log.borrow_mut().push(description);
        YieldTimes(1).await;
        self.in_handler.set(false);
    }
}

impl TransformController for TestController {
    fn initial_capture_flags(&self) -> TokenCaptureFlags {
        TokenCaptureFlags::all()
    }

    fn handle_start_tag(&mut self, _: LocalName<'_>, _: Namespace) -> StartTagHandlingResult<Self> {
        Ok(TokenCaptureFlags::all())
    }

    fn handle_end_tag(&mut self, _: LocalName<'_>) -> TokenCaptureFlags {
        TokenCaptureFlags::all()
    }

    fn handle_token(&mut self, token: &mut Token<'_>) -> Result<(), RewritingError> {
        assert!(
            !self.in_handler.get(),
            "sync handler runs during an async one"
        );
        assert!(!self.is_async(token), "async handler called synchronously");

        mutate(token);
        self.log.borrow_mut().push(describe(token));

        Ok(())
    }

    fn handle_end(&mut self, document_end: &mut DocumentEnd<'_>) -> Result<(), RewritingError> {
        document_end.append("[end]", ContentType::Html);
        Ok(())
    }

    fn should_emit_content(&self) -> bool {
        true
    }
}

impl AsyncTransformController for TestController {
    type TextHandlers = ();

    fn has_async_handlers_for(&self, token: &Token<'_>) -> bool {
        self.is_async(token)
    }

    fn has_async_text_handlers(&self) -> bool {
        matches!(self.policy, AsyncPolicy::Everything | AsyncPolicy::TextOnly)
    }

    fn active_text_handlers(&self) -> Self::TextHandlers {}

    async fn handle_token_async(&mut self, token: &mut Token<'_>) -> Result<(), RewritingError> {
        if self.is_async(token) {
            self.handle_async(token).await;
            Ok(())
        } else {
            self.handle_token(token)
        }
    }

    async fn handle_text_async(
        &mut self,
        text: &mut TextChunk<'_>,
        (): &Self::TextHandlers,
    ) -> Result<(), RewritingError> {
        // NOTE: a `TextChunk` is moved into a `Token` and back to reuse the handlers.
        let mut token = Token::TextChunk(std::mem::replace(
            text,
            TextChunk::new(
                "",
                text.text_type(),
                false,
                text.encoding(),
                text.source_location(),
            ),
        ));

        let result = self.handle_token_async(&mut token).await;

        let Token::TextChunk(handled) = token else {
            unreachable!()
        };
        *text = handled;

        result
    }

    async fn handle_end_async(
        &mut self,
        document_end: &mut DocumentEnd<'_>,
    ) -> Result<(), RewritingError> {
        YieldTimes(2).await;
        self.handle_end(document_end)
    }
}

/// An async sink that makes the rewriter wait before accepting each chunk.
struct YieldingSink(Vec<u8>);

impl AsyncOutputSink for YieldingSink {
    async fn handle_chunk(&mut self, chunk: &[u8]) -> Result<(), Box<dyn Error + Send + Sync>> {
        YieldTimes(1).await;
        self.0.extend_from_slice(chunk);
        Ok(())
    }
}

fn settings<O: crate::transform_stream::OutputSink>(
    policy: AsyncPolicy,
    output_sink: O,
    memory_limiter: SharedMemoryLimiter,
) -> (
    TransformStreamSettings<TestController, O>,
    Rc<RefCell<Vec<String>>>,
) {
    let log = Rc::new(RefCell::new(Vec::new()));

    let settings = TransformStreamSettings {
        transform_controller: TestController {
            policy,
            log: Rc::clone(&log),
            in_handler: Rc::default(),
        },
        output_sink,
        preallocated_parsing_buffer_size: 0,
        memory_limiter,
        encoding: AsciiCompatibleEncoding::utf_8(),
        next_encoding: SharedEncoding::default(),
        strict: false,
        graceful_bail_out_on_memory_limit_exceeded: false,
        graceful_bail_out_on_content_handler_error: false,
    };

    (settings, log)
}

/// Output, handler log, and memory still charged to the limiter after the stream is
/// dropped (the parsing arena keeps its charge, so this isn't 0).
type RunResult = (Vec<u8>, Vec<String>, usize);

/// Runs the sync stream.
fn rewrite_sync(input: &[u8], chunk_size: usize) -> RunResult {
    let output = Rc::new(RefCell::new(Vec::new()));
    let sink_output = Rc::clone(&output);
    let memory_limiter = SharedMemoryLimiter::new(usize::MAX / 2);
    let (settings, log) = settings(
        AsyncPolicy::Nothing,
        move |c: &[u8]| sink_output.borrow_mut().extend_from_slice(c),
        memory_limiter.clone(),
    );
    let mut stream: TransformStream<_, _, SyncMode> = TransformStream::new(settings);

    for chunk in input.chunks(chunk_size) {
        stream.write(chunk).unwrap();
    }

    stream.end().unwrap();
    drop(stream);

    let log = log.take();

    (
        Rc::into_inner(output).unwrap().into_inner(),
        log,
        memory_limiter.current_usage(),
    )
}

/// Runs the async stream with `policy`.
fn rewrite_async(input: &[u8], chunk_size: usize, policy: AsyncPolicy) -> RunResult {
    let memory_limiter = SharedMemoryLimiter::new(usize::MAX / 2);
    let (settings, log) = settings(
        policy,
        WorkQueue::new(memory_limiter.clone(), false),
        memory_limiter.clone(),
    );
    let mut stream = TransformStream::<_, _, AsyncMode>::new_with_mode(settings);
    let mut sink = YieldingSink(Vec::new());

    block_on(async {
        for chunk in input.chunks(chunk_size) {
            stream.write_async(chunk, &mut sink).await.unwrap();
        }

        stream.end_async(&mut sink).await.unwrap();
    });

    drop(stream);

    (sink.0, log.take(), memory_limiter.current_usage())
}

#[test]
fn async_stream_matches_sync_stream() {
    let inputs = html_inputs();

    for input in &inputs {
        for chunk_size in [usize::MAX, 7] {
            let (expected_output, expected_log, expected_memory) =
                rewrite_sync(input.as_bytes(), chunk_size);

            for policy in [
                AsyncPolicy::Nothing,
                AsyncPolicy::Everything,
                AsyncPolicy::TextOnly,
                AsyncPolicy::SomeTags,
            ] {
                let (output, log, memory) = rewrite_async(input.as_bytes(), chunk_size, policy);

                assert_eq!(
                    log, expected_log,
                    "handler log; input: {input:?}, chunk size: {chunk_size}, {policy:?}"
                );
                assert_eq!(
                    String::from_utf8_lossy(&output),
                    String::from_utf8_lossy(&expected_output),
                    "output; input: {input:?}, chunk size: {chunk_size}, {policy:?}"
                );
                assert_eq!(
                    memory, expected_memory,
                    "leaked memory charge; input: {input:?}, chunk size: {chunk_size}, {policy:?}"
                );
            }
        }
    }
}
