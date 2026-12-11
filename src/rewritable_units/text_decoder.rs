use crate::AsciiCompatibleEncoding;
use crate::base::{Bytes, SourceLocation, Spanned};
use encoding_rs::{CoderResult, Decoder, Encoding, UTF_8};

const DEFAULT_BUFFER_LEN: usize = if cfg!(test) { 13 } else { 1024 };

pub(crate) struct TextDecoder {
    encoding: AsciiCompatibleEncoding,
    /// encoding + byte start pos
    pending_flush: Option<(&'static Encoding, usize)>,
    pending_text_streaming_decoder: Option<Decoder>,
    text_buffer: String,
}

pub(crate) struct TextDecoderIter<'i, 't> {
    raw_input: &'i [u8],
    next_source_location_bytes_start: usize,
    text_decoder: &'t mut TextDecoder,
    last_in_text_node: bool,
}

pub(crate) struct TextDecoderChunk<'t> {
    pub(crate) text: &'t str,
    pub(crate) is_last: bool,
    pub(crate) encoding: &'static Encoding,
    pub(crate) source_location: SourceLocation,
}

impl TextDecoder {
    #[inline]
    #[must_use]
    pub fn new(encoding: AsciiCompatibleEncoding) -> Self {
        Self {
            encoding,
            pending_flush: None,
            pending_text_streaming_decoder: None,
            // this will be later initialized to DEFAULT_BUFFER_LEN,
            // because encoding_rs wants a slice
            text_buffer: String::new(),
        }
    }

    /// Unflushed text will use its old encoding
    pub fn set_encoding(&mut self, encoding: AsciiCompatibleEncoding) {
        self.encoding = encoding;
    }

    #[inline]
    pub fn flush_pending(&mut self) -> Option<TextDecoderIter<'static, '_>> {
        Some(TextDecoderIter {
            next_source_location_bytes_start: self.pending_flush?.1,
            raw_input: &[],
            text_decoder: self,
            last_in_text_node: true,
        })
    }

    #[inline]
    pub fn feed_text<'i>(
        &mut self,
        input_span: Spanned<Bytes<'i>>,
        last_in_text_node: bool,
    ) -> TextDecoderIter<'i, '_> {
        TextDecoderIter {
            raw_input: input_span.as_slice(),
            next_source_location_bytes_start: input_span.source_location().bytes().start,
            text_decoder: self,
            last_in_text_node,
        }
    }
}

impl TextDecoderIter<'_, '_> {
    #[inline]
    pub fn next(&mut self) -> Option<TextDecoderChunk<'_>> {
        if self.text_decoder.pending_text_streaming_decoder.is_none() {
            if !self.raw_input.is_empty() {
                let encoding = self.current_encoding();
                if let Some(text) = TextDecoder::split_utf8_start(self.raw_input, encoding) {
                    let source_location = self.advance(text.len());
                    let is_last = self.last_in_text_node && self.raw_input.is_empty();
                    self.text_decoder.pending_flush =
                        (!is_last).then_some((encoding, self.next_source_location_bytes_start));
                    return Some(TextDecoderChunk {
                        text,
                        is_last,
                        encoding,
                        source_location,
                    });
                }
            } else {
                if !self.last_in_text_node {
                    return None;
                }
                // The node took the fast path only, but still needs a final chunk.
                let (encoding, bytes_start) = self.text_decoder.pending_flush.take()?;
                return Some(TextDecoderChunk {
                    text: "",
                    is_last: true,
                    encoding,
                    source_location: SourceLocation::from_start_len(bytes_start, 0),
                });
            }
        }

        self.streaming_chunk()
    }

    #[inline(never)]
    fn streaming_chunk(&mut self) -> Option<TextDecoderChunk<'_>> {
        if self.text_decoder.text_buffer.is_empty() {
            self.text_decoder.init_text_buffer();
        }

        let encoding = self.current_encoding();
        let decoder = self
            .text_decoder
            .pending_text_streaming_decoder
            .get_or_insert_with(|| encoding.new_decoder_without_bom_handling());
        let (status, read, written, _) = decoder.decode_to_str(
            self.raw_input,
            self.text_decoder.text_buffer.as_mut_str(),
            self.last_in_text_node,
        );

        let source_location = self.advance(read);
        let input_empty = status == CoderResult::InputEmpty;
        let is_last = self.last_in_text_node && input_empty;
        self.text_decoder.pending_flush =
            (!is_last).then_some((encoding, self.next_source_location_bytes_start));
        if is_last {
            self.text_decoder.pending_text_streaming_decoder = None;
        }

        // The buffer fits at least one character, so a full one always has output in it.
        debug_assert!(written > 0 || input_empty);

        if written == 0 && !is_last {
            return None;
        }

        Some(TextDecoderChunk {
            text: self
                .text_decoder
                .text_buffer
                .get(..written)
                .unwrap_or_default(),
            is_last,
            encoding,
            source_location,
        })
    }

    #[inline]
    fn current_encoding(&self) -> &'static Encoding {
        match self.text_decoder.pending_flush {
            Some((encoding, _)) => encoding,
            None => self.text_decoder.encoding.get(),
        }
    }

    #[inline]
    fn advance(&mut self, read: usize) -> SourceLocation {
        let source_location =
            SourceLocation::from_start_len(self.next_source_location_bytes_start, read);
        self.next_source_location_bytes_start = source_location.bytes().end;
        self.raw_input = self.raw_input.get(read..).unwrap_or_default();
        source_location
    }
}

impl TextDecoder {
    #[cold]
    fn init_text_buffer(&mut self) {
        // repeat() avoids utf8 check comapred to `String::from_utf8(vec![0; len])`
        self.text_buffer = "\0".repeat(DEFAULT_BUFFER_LEN);
    }

    /// Fast path for UTF-8 or ASCII prefix
    ///
    /// Returns UTF-8 text to emit, or `None` if the fast path is not available
    #[inline]
    fn split_utf8_start<'a>(raw_input: &'a [u8], encoding: &'static Encoding) -> Option<&'a str> {
        let text_or_len = if encoding == UTF_8 {
            std::str::from_utf8(raw_input).map_err(|err| err.valid_up_to())
        } else {
            debug_assert!(encoding.is_ascii_compatible());
            Err(Encoding::ascii_valid_up_to(raw_input))
        };

        match text_or_len {
            Ok(utf8_text) => Some(utf8_text),
            Err(valid_up_to) => {
                // The slow path buffers 1KB, and even though this shouldn't matter,
                // it is an observable behavior, and it makes bugs worse for text handlers
                // that assume they'll get only a single chunk.
                if valid_up_to != raw_input.len() && valid_up_to < DEFAULT_BUFFER_LEN {
                    return None;
                }

                std::str::from_utf8(raw_input.get(..valid_up_to)?).ok()
            }
        }
    }
}
