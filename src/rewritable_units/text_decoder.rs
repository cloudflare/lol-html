use crate::AsciiCompatibleEncoding;
use crate::base::{Bytes, SourceLocation, Spanned};
use crate::rewriter::RewritingError;
use encoding_rs::{CoderResult, Decoder, Encoding, UTF_8};

const DEFAULT_BUFFER_LEN: usize = if cfg!(test) { 13 } else { 1024 };

pub(crate) struct TextDecoder {
    encoding: AsciiCompatibleEncoding,
    pending_source_location_bytes_start: usize,
    pending_text_streaming_decoder: Option<Decoder>,
    /// Trailing bytes of an incomplete UTF-8 character that the decoder holds
    /// until the next chunk of input arrives. They belong to the next text chunk.
    pending_utf8_bytes: [u8; 3],
    pending_utf8_len: usize,
    text_buffer: String,
}

pub(crate) type OutputHandlerCallback<'tmp> =
    dyn FnMut(&str, bool, &'static Encoding, SourceLocation) -> Result<(), RewritingError> + 'tmp;

impl TextDecoder {
    #[inline]
    #[must_use]
    pub fn new(encoding: AsciiCompatibleEncoding) -> Self {
        Self {
            pending_source_location_bytes_start: 0,
            encoding,
            pending_text_streaming_decoder: None,
            pending_utf8_bytes: [0; 3],
            pending_utf8_len: 0,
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
    pub fn flush_pending(
        &mut self,
        output_handler: &mut OutputHandlerCallback<'_>,
    ) -> Result<(), RewritingError> {
        if self.pending_text_streaming_decoder.is_some() {
            self.feed_text(
                Spanned::new(self.pending_source_location_bytes_start, Bytes::new(&[])),
                true,
                output_handler,
            )?;
        }
        Ok(())
    }

    #[inline(never)]
    pub fn feed_text(
        &mut self,
        input_span: Spanned<Bytes<'_>>,
        last_in_text_node: bool,
        output_handler: &mut OutputHandlerCallback<'_>,
    ) -> Result<(), RewritingError> {
        let mut raw_input = input_span.as_slice();
        let mut next_source_location_bytes_start = input_span.source_location().bytes().start;

        let encoding = self.encoding.get();

        if let Some((utf8_text, rest)) = self.split_utf8_start(raw_input, encoding) {
            raw_input = rest;
            let really_last = last_in_text_node && rest.is_empty();

            let source_location =
                SourceLocation::from_start_len(next_source_location_bytes_start, utf8_text.len());
            next_source_location_bytes_start = source_location.bytes().end;

            (output_handler)(utf8_text, really_last, encoding, source_location)?;

            if really_last {
                debug_assert!(self.pending_text_streaming_decoder.is_none());
                return Ok(());
            }
        }

        if self.pending_text_streaming_decoder.is_none() && self.text_buffer.is_empty() {
            self.init_text_buffer();
        }

        let decoder = self
            .pending_text_streaming_decoder
            .get_or_insert_with(|| encoding.new_decoder_without_bom_handling());
        let encoding = decoder.encoding();

        // Bytes of a character split across input chunks are emitted with the
        // chunk that completes it, so its location must cover them too.
        let pending_utf8 = &self.pending_utf8_bytes[..self.pending_utf8_len];
        let mut chunk_start = next_source_location_bytes_start - pending_utf8.len();
        let mut tail = [0; 3];
        let tail_len = if encoding == UTF_8 && !last_in_text_node {
            incomplete_utf8_tail(pending_utf8, raw_input, &mut tail)
        } else {
            0
        };

        loop {
            let buffer = self.text_buffer.as_mut_str();
            let (status, read, written, ..) =
                decoder.decode_to_str(raw_input, buffer, last_in_text_node);

            let finished_decoding = status == CoderResult::InputEmpty;
            next_source_location_bytes_start += read;
            let held = if finished_decoding { tail_len } else { 0 };
            let chunk_end = (next_source_location_bytes_start - held).max(chunk_start);
            let source_location =
                SourceLocation::from_start_len(chunk_start, chunk_end - chunk_start);

            if written > 0 || last_in_text_node {
                chunk_start = source_location.bytes().end;

                // the last call to feed_text() may make multiple calls to output_handler,
                // but only one call to output_handler can be *the* last one.
                let really_last = last_in_text_node && finished_decoding;

                (output_handler)(
                    // this will always be in bounds, but unwrap_or_default optimizes better
                    buffer.get(..written).unwrap_or_default(),
                    really_last,
                    encoding,
                    source_location,
                )?;
            }

            if finished_decoding {
                if last_in_text_node {
                    self.pending_text_streaming_decoder = None;
                } else {
                    self.pending_source_location_bytes_start = next_source_location_bytes_start;
                }
                self.pending_utf8_bytes = tail;
                self.pending_utf8_len = tail_len;
                return Ok(());
            }
            raw_input = raw_input.get(read..).unwrap_or_default();
        }
    }

    #[cold]
    fn init_text_buffer(&mut self) {
        // repeat() avoids utf8 check comapred to `String::from_utf8(vec![0; len])`
        self.text_buffer = "\0".repeat(DEFAULT_BUFFER_LEN);
    }

    /// Fast path for UTF-8 or ASCII prefix
    ///
    /// Returns UTF-8 text to emit + remaining bytes, or `None` if the fast path is not available
    #[inline]
    fn split_utf8_start<'i>(
        &self,
        raw_input: &'i [u8],
        encoding: &'static Encoding,
    ) -> Option<(&'i str, &'i [u8])> {
        // Can't use the fast path if the decoder may have buffered some bytes
        if self.pending_text_streaming_decoder.is_some() {
            return None;
        }

        let text_or_len = if encoding == UTF_8 {
            std::str::from_utf8(raw_input).map_err(|err| err.valid_up_to())
        } else {
            debug_assert!(encoding.is_ascii_compatible());
            Err(Encoding::ascii_valid_up_to(raw_input))
        };

        match text_or_len {
            Ok(utf8_text) => Some((utf8_text, &[][..])),
            Err(valid_up_to) => {
                // The slow path buffers 1KB, and even though this shouldn't matter,
                // it is an observable behavior, and it makes bugs worse for text handlers
                // that assume they'll get only a single chunk.
                if valid_up_to != raw_input.len() && valid_up_to < DEFAULT_BUFFER_LEN {
                    return None;
                }

                let (text, rest) = raw_input.split_at_checked(valid_up_to)?;
                Some((std::str::from_utf8(text).ok()?, rest))
            }
        }
    }
}

/// Finds the start of an incomplete UTF-8 character at the end of `pending` followed by `input`,
/// which the UTF-8 decoder keeps until more input arrives. Copies its bytes to `tail`.
fn incomplete_utf8_tail(pending: &[u8], input: &[u8], tail: &mut [u8; 3]) -> usize {
    let mut window = [0; 3];
    let from_pending = 3usize.saturating_sub(input.len()).min(pending.len());
    let from_input = input.len().min(3);
    let window = &mut window[..from_pending + from_input];
    window[..from_pending].copy_from_slice(&pending[pending.len() - from_pending..]);
    window[from_pending..].copy_from_slice(&input[input.len() - from_input..]);

    for len in (1..=window.len()).rev() {
        let suffix = &window[window.len() - len..];
        if let Err(err) = std::str::from_utf8(suffix)
            && err.valid_up_to() == 0
            && err.error_len().is_none()
        {
            tail[..len].copy_from_slice(suffix);
            return len;
        }
    }
    0
}
