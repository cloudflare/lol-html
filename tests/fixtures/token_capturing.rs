use crate::harness::suites::html5lib_tests::{TestCase, TestToken, TestTokenList, get_test_cases};
use crate::harness::{Input, TestFixture};
use lol_html::errors::RewritingError;
use lol_html::html_content::{DocumentEnd, TextType};
use lol_html::test_utils::Output;
use lol_html::{
    LocalName, LocalNameHash, Namespace, SharedMemoryLimiter, StartTagHandlingResult,
    TagCaptureFlags, Token, TokenCaptureFlags, TransformController, TransformStream,
    TransformStreamSettings,
};

macro_rules! expect_eql {
    ($actual:expr, $expected:expr, $state:expr, $input:expr, $msg:expr) => {
        assert!(
            $actual == $expected,
            "{}\n\
             actual: {:#?}\n\
             expected: {:#?}\n\
             state: {:?}\n\
             input: {:?}\n\
             ",
            $msg,
            $actual,
            $expected,
            $state,
            $input,
        );
    };
}

macro_rules! expect {
    ($actual:expr, $state:expr, $input:expr, $msg:expr) => {
        assert!(
            $actual,
            "{}\n\
             state: {:?}\n\
             input: {:?}\n\
             ",
            $msg, $state, $input,
        );
    };
}

type TokenHandler<'h> = Box<dyn FnMut(&mut Token<'_>) + 'h>;

struct TestTransformController<'h> {
    token_handler: TokenHandler<'h>,
    content_flags: TokenCaptureFlags,
    start_tags: bool,
    end_tags: bool,
}

impl TransformController for TestTransformController<'_> {
    fn initial_content_capture(&self) -> TokenCaptureFlags {
        self.content_flags
    }

    fn handle_start_tag(&mut self, _: LocalName<'_>, _: Namespace) -> StartTagHandlingResult<Self> {
        Ok(TagCaptureFlags {
            content: self.content_flags,
            capture_tag: self.start_tags,
        })
    }

    fn handle_end_tag(&mut self, _: LocalName<'_>) -> TagCaptureFlags {
        TagCaptureFlags {
            content: self.content_flags,
            capture_tag: self.end_tags,
        }
    }

    fn handle_token(&mut self, token: &mut Token<'_>) -> Result<(), RewritingError> {
        (self.token_handler)(token);

        Ok(())
    }

    fn handle_end(&mut self, _: &mut DocumentEnd<'_>) -> Result<(), RewritingError> {
        Ok(())
    }

    fn should_emit_content(&self) -> bool {
        true
    }
}

fn parse(
    input: &Input,
    content_flags: TokenCaptureFlags,
    start_tags: bool,
    end_tags: bool,
    initial_text_type: TextType,
    last_start_tag_name_hash: LocalNameHash,
    token_handler: TokenHandler<'_>,
) -> Result<String, RewritingError> {
    let encoding = input
        .encoding()
        .expect("Input should be initialized before parsing");

    let mut output = Output::new(encoding.into());
    let transform_controller = TestTransformController {
        token_handler,
        content_flags,
        start_tags,
        end_tags,
    };
    // Token conformance needs room for both raw input and attribute outlines.
    let memory_limiter = SharedMemoryLimiter::new(64 * 1024);

    let mut transform_stream = TransformStream::new(TransformStreamSettings {
        transform_controller,
        output_sink: |chunk: &[u8]| output.push(chunk),
        preallocated_parsing_buffer_size: 0,
        memory_limiter,
        encoding,
        next_encoding: Default::default(),
        strict: true,
        graceful_bail_out_on_memory_limit_exceeded: false,
        graceful_bail_out_on_content_handler_error: false,
    });

    let parser = transform_stream.parser();

    parser.set_last_start_tag_name_hash(last_start_tag_name_hash);
    parser.switch_text_type(initial_text_type);

    for chunk in input.chunks() {
        transform_stream.write(chunk)?;
    }

    transform_stream.end()?;

    Ok(output.into())
}

fn filter_tokens(
    tokens: &[TestToken],
    content_flags: TokenCaptureFlags,
    start_tags: bool,
    end_tags: bool,
) -> Vec<TestToken> {
    tokens
        .iter()
        .filter(|t| match t {
            TestToken::Doctype { .. } => content_flags.contains(TokenCaptureFlags::DOCTYPES),
            TestToken::StartTag { .. } => start_tags,
            TestToken::EndTag { .. } => end_tags,
            TestToken::Comment(_) => content_flags.contains(TokenCaptureFlags::COMMENTS),
            TestToken::Text(_) => content_flags.contains(TokenCaptureFlags::TEXT),
            TestToken::ProcessingInstruction { .. } => false,
        })
        .cloned()
        .collect()
}

fn fold_text_tokens(tokens: Vec<TestToken>) -> Vec<TestToken> {
    tokens.into_iter().fold(Vec::default(), |mut res, t| {
        if let TestToken::Text(ref text) = t
            && let Some(TestToken::Text(last)) = res.last_mut()
        {
            *last += text;

            return res;
        }

        res.push(t);

        res
    })
}

pub struct TokenCapturingTests;

impl TokenCapturingTests {
    fn run_test_case(
        test: &TestCase,
        initial_text_type: TextType,
        last_start_tag_name_hash: LocalNameHash,
    ) {
        [
            (TokenCaptureFlags::all(), true, true),
            (TokenCaptureFlags::empty(), true, false),
            (TokenCaptureFlags::empty(), false, true),
            (TokenCaptureFlags::TEXT, false, false),
            (TokenCaptureFlags::COMMENTS, false, false),
            (TokenCaptureFlags::DOCTYPES, false, false),
            (TokenCaptureFlags::empty(), false, false),
        ]
        .into_iter()
        .for_each(|(content_flags, start_tags, end_tags)| {
            let capture_flags = (content_flags, start_tags, end_tags);
            let mut expected_tokens =
                filter_tokens(&test.expected_tokens, content_flags, start_tags, end_tags);
            let mut token_list = TestTokenList::default();

            let parsing_result = parse(
                &test.input,
                content_flags,
                start_tags,
                end_tags,
                initial_text_type,
                last_start_tag_name_hash,
                Box::new(|t| token_list.push(t)),
            );

            let mut actual_tokens = token_list.into();

            // NOTE: text is a special case: it's impossible to achieve the same
            // text chunks layout as in the test data without surrounding tokens
            // (in test data all character tokens that are not separated by other
            // tokens get concatenated, ignoring any non-token lexems like `<![CDATA[`
            // in-between). On the contrary we break character token chain on non-token
            // lexems and, therefore, if non-token lexems are present we won't get the
            // same character token layout as in test data if we just concatenate all
            // tokens in the chain. So, for text tokens we fold both expected and actual
            // results to the single strings. It's not an ideal solution, but it's better
            // than nothing.
            if content_flags == TokenCaptureFlags::TEXT {
                actual_tokens = fold_text_tokens(actual_tokens);
                expected_tokens = fold_text_tokens(expected_tokens);
            }

            match parsing_result {
                Ok(output) => {
                    expect_eql!(
                        actual_tokens,
                        expected_tokens,
                        initial_text_type,
                        test.input,
                        format!("Token mismatch (capture: {:#?})", capture_flags)
                    );

                    expect_eql!(
                        output,
                        test.input.as_str(),
                        initial_text_type,
                        test.input,
                        format!(
                            "Serialized output doesn't match original input (capture: {:#?})",
                            capture_flags
                        )
                    );
                }
                Err(_) => {
                    expect!(
                        test.expected_bailout.is_some(),
                        initial_text_type,
                        test.input,
                        format!("Unexpected bailout (capture: {:#?})", capture_flags)
                    );
                }
            }
        });
    }
}

impl TestFixture<TestCase> for TokenCapturingTests {
    fn test_cases() -> Vec<TestCase> {
        get_test_cases()
    }

    fn run(test: &TestCase) {
        for cs in &test.initial_states {
            Self::run_test_case(
                test,
                TextType::from(cs.as_str()),
                test.last_start_tag.as_str().into(),
            );
        }
    }
}

#[test]
fn test_token_capturing() {
    TokenCapturingTests::run_tests();
}
