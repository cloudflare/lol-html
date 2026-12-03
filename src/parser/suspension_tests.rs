//! Suspending the parser after a tag, comment or doctype and resuming it from the bookmark
//! must produce exactly the lexeme stream of an uninterrupted run, for any chunking.

use super::*;
use crate::html::{LocalName, Namespace};

/// Records every lexeme it receives as a chunking-independent description.
///
/// With `suspend` set, it asks to suspend on every lexeme the parser can resume after,
/// and leaves recording that lexeme to the test driver (as an async sink would finish it
/// outside of the parsing loop).
struct RecordingSink {
    suspend: bool,
    log: Vec<String>,
}

/// Describes a tag lexeme by its raw bytes, which don't depend on chunk boundaries.
fn describe_tag(lexeme: &TagLexeme<'_>) -> String {
    format!("tag:{}", String::from_utf8_lossy(&lexeme.raw()))
}

/// Describes a non-tag lexeme by kind, text type (for text) and raw bytes.
fn describe_non_tag(lexeme: &NonTagContentLexeme<'_>) -> String {
    let raw = String::from_utf8_lossy(&lexeme.raw()).into_owned();

    match lexeme.token_outline() {
        Some(NonTagContentTokenOutline::Text(text_type)) => format!("text({text_type:?}):{raw}"),
        Some(NonTagContentTokenOutline::Comment(_)) => format!("comment:{raw}"),
        Some(NonTagContentTokenOutline::Doctype(_)) => format!("doctype:{raw}"),
        Some(NonTagContentTokenOutline::Eof) => "eof".into(),
        None => format!("raw:{raw}"),
    }
}

impl LexemeSink for RecordingSink {
    fn handle_tag(&mut self, lexeme: &TagLexeme<'_>) -> ActionResult<ParserDirective> {
        if self.suspend {
            return Err(Box::new(ActionError::SuspendRequested));
        }

        self.log.push(describe_tag(lexeme));

        Ok(ParserDirective::Lex)
    }

    fn handle_non_tag_content(&mut self, lexeme: &NonTagContentLexeme<'_>) -> ActionResult {
        let resumable = matches!(
            lexeme.token_outline(),
            Some(NonTagContentTokenOutline::Comment(_) | NonTagContentTokenOutline::Doctype(_))
        );

        if self.suspend && resumable {
            return Err(Box::new(ActionError::SuspendRequested));
        }

        self.log.push(describe_non_tag(lexeme));

        Ok(())
    }
}

impl TagHintSink for RecordingSink {
    fn handle_start_tag_hint(
        &mut self,
        _: LocalName<'_>,
        _: Namespace,
    ) -> Result<ParserDirective, RewritingError> {
        Ok(ParserDirective::Lex)
    }

    fn handle_end_tag_hint(&mut self, _: LocalName<'_>) -> Result<ParserDirective, RewritingError> {
        Ok(ParserDirective::Lex)
    }
}

impl ParserOutputSink for RecordingSink {}

/// Lexes `input` fed in `chunk_size`-byte chunks, buffering unconsumed bytes the way
/// `TransformStream` does. Returns the lexeme log and the number of suspensions.
fn lex(input: &[u8], chunk_size: usize, suspend: bool) -> (Vec<String>, usize) {
    let sink = RecordingSink {
        suspend,
        log: Vec::new(),
    };
    let mut parser = Parser::new(
        sink,
        ParserDirective::Lex,
        false,
        SharedMemoryLimiter::new(usize::MAX / 2),
    );
    let mut buffer = Vec::new();
    let mut suspensions = 0;
    let chunks: Vec<&[u8]> = input.chunks(chunk_size).chain([&[][..]]).collect();

    for (idx, chunk) in chunks.iter().enumerate() {
        let last = idx + 1 == chunks.len();

        buffer.extend_from_slice(chunk);

        let mut outcome = parser.parse_suspendable(&buffer, last).unwrap();

        loop {
            match outcome {
                ParseOutcome::EndOfInput {
                    consumed_byte_count,
                } => {
                    buffer.drain(..consumed_byte_count);
                    break;
                }
                ParseOutcome::Suspended => {
                    suspensions += 1;

                    let description = match parser.take_suspended_lexeme().unwrap() {
                        SuspendedLexeme::Tag(l) => describe_tag(&l.attach(&buffer).unwrap()),
                        SuspendedLexeme::NonTagContent(l) => {
                            describe_non_tag(&l.attach(&buffer).unwrap())
                        }
                    };

                    parser.get_dispatcher().log.push(description);
                    outcome = parser.resume(&buffer, last, ParserDirective::Lex).unwrap();
                }
            }
        }
    }

    let log = std::mem::take(&mut parser.get_dispatcher().log);

    (log, suspensions)
}

#[test]
fn suspension_preserves_lexeme_stream() {
    let inputs = crate::test_corpus::html_inputs();
    let mut total_suspensions = 0;

    for input in &inputs {
        for chunk_size in [usize::MAX, 7, 1] {
            let (expected, _) = lex(input.as_bytes(), chunk_size, false);
            let (actual, suspensions) = lex(input.as_bytes(), chunk_size, true);

            assert_eq!(
                actual, expected,
                "input: {input:?}, chunk size: {chunk_size}"
            );

            total_suspensions += suspensions;
        }
    }

    assert!(
        total_suspensions > 10_000,
        "suspensions: {total_suspensions}"
    );
}
