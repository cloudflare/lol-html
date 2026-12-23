use super::StreamingHandlerSink;
use std::error::Error as StdError;
use std::panic::{RefUnwindSafe, UnwindSafe};
use std::sync::Mutex;

type HandlerResult = Result<(), Box<dyn StdError + Send + Sync>>;

/// The type of inserted content.
#[derive(Copy, Clone)]
pub enum ContentType {
    /// HTML content type. The rewriter will insert the content as is.
    Html,
    /// Text content type. The rewriter will HTML-escape the content before insertion:
    ///     - `<` will be replaced with `&lt;`
    ///     - `>` will be replaced with `&gt;`
    ///     - `&` will be replaced with `&amp;`
    Text,
}

pub(crate) struct MutationsInner {
    pub content_before: DynamicString,
    pub replacement: DynamicString,
    pub content_after: DynamicString,
    pub removed: bool,
}

impl MutationsInner {
    #[inline]
    pub fn replace(&mut self, chunk: StringChunk) {
        self.remove();
        self.replacement.clear();
        self.replacement.push_back(chunk);
    }

    #[inline]
    pub fn remove(&mut self) {
        self.removed = true;
    }
}

pub(crate) struct Mutations {
    inner: Option<Box<MutationsInner>>,
}

impl Mutations {
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { inner: None }
    }

    #[inline]
    pub fn take(&mut self) -> Option<Box<MutationsInner>> {
        self.inner.take()
    }

    #[inline]
    pub fn if_mutated(&mut self) -> Option<&mut MutationsInner> {
        self.inner.as_deref_mut()
    }

    #[inline]
    pub fn mutate(&mut self) -> &mut MutationsInner {
        #[inline(never)]
        fn alloc_content(inner: &mut Option<Box<MutationsInner>>) -> &mut MutationsInner {
            inner.get_or_insert_with(move || {
                Box::new(MutationsInner {
                    content_before: DynamicString::new(),
                    replacement: DynamicString::new(),
                    content_after: DynamicString::new(),
                    removed: false,
                })
            })
        }

        match &mut self.inner {
            Some(inner) => inner,
            uninit => alloc_content(uninit),
        }
    }

    #[inline]
    pub fn removed(&self) -> bool {
        self.inner.as_ref().is_some_and(|inner| inner.removed)
    }
}

/// Part of [`DynamicString`]
pub(crate) enum StringChunk {
    /// A short string, held in place. Most inserted content is a few bytes,
    /// and a `Box<str>` for it is an allocation per insert.
    Inline(InlineStr, ContentType),
    Buffer(Box<str>, ContentType),
    // The mutex is never actually locked, but makes the struct `Sync` without unsafe.
    Stream(Mutex<Box<dyn StreamingHandler + Send + 'static>>),
}

impl StringChunk {
    pub(crate) fn from_str(
        content: impl Into<Box<str>> + AsRef<str>,
        content_type: ContentType,
    ) -> Self {
        match InlineStr::new(content.as_ref()) {
            Some(inline) => Self::Inline(inline, content_type),
            None => Self::Buffer(content.into(), content_type),
        }
    }

    #[inline]
    pub(crate) fn stream(handler: Box<dyn StreamingHandler + Send + 'static>) -> Self {
        Self::Stream(Mutex::new(handler))
    }
}

/// Bytes an [`InlineStr`] holds.
const INLINE_STR_MAX: usize = 22;

/// A string of at most [`INLINE_STR_MAX`] bytes, stored without the heap.
pub(crate) struct InlineStr {
    len: u8,
    bytes: [u8; INLINE_STR_MAX],
}

impl InlineStr {
    #[inline]
    fn new(content: &str) -> Option<Self> {
        let len = content.len();
        if len > INLINE_STR_MAX {
            return None;
        }
        let mut bytes = [0; INLINE_STR_MAX];
        bytes[..len].copy_from_slice(content.as_bytes());
        Some(Self {
            len: len as u8,
            bytes,
        })
    }

    #[inline]
    fn as_str(&self) -> &str {
        // The bytes are a whole `&str` copied in `new`.
        std::str::from_utf8(&self.bytes[..usize::from(self.len)]).unwrap_or_default()
    }
}

/// String built from fragments or dynamic callbacks
///
/// The first fragment is held in place and only further ones go to the
/// heap: most strings are one fragment, and a `Vec` for it is an allocation.
#[derive(Default)]
pub(crate) struct DynamicString {
    /// The first chunk. `None` only when there is no chunk at all.
    first: Option<StringChunk>,
    /// The chunks after the first, in order.
    rest: Vec<StringChunk>,
}

impl DynamicString {
    #[inline]
    pub const fn new() -> Self {
        Self {
            first: None,
            rest: vec![],
        }
    }

    #[inline]
    pub fn clear(&mut self) {
        self.first = None;
        self.rest.clear();
    }

    #[inline]
    pub fn push_front(&mut self, chunk: StringChunk) {
        if let Some(second) = self.first.replace(chunk) {
            self.rest.insert(0, second);
        }
    }

    #[inline]
    pub fn push_back(&mut self, chunk: StringChunk) {
        if self.first.is_none() {
            self.first = Some(chunk);
        } else {
            self.rest.push(chunk);
        }
    }

    pub fn encode(self, sink: &mut StreamingHandlerSink<'_>) -> HandlerResult {
        for chunk in self.first.into_iter().chain(self.rest) {
            match chunk {
                StringChunk::Inline(content, content_type) => {
                    sink.write_str(content.as_str(), content_type);
                }
                StringChunk::Buffer(content, content_type) => {
                    sink.write_str(&content, content_type);
                }
                StringChunk::Stream(handler) => {
                    // The mutex will never be locked or poisoned. This is the cheapest way to unwrap it.
                    let (Ok(h) | Err(h)) = handler
                        .into_inner()
                        .map_err(std::sync::PoisonError::into_inner);
                    h.write_all(sink)?;
                }
            }
        }
        Ok(())
    }
}

/// A callback used to write content asynchronously.
///
/// Use the [`streaming!`] macro to construct it.
#[diagnostic::on_unimplemented(
    note = "use `streaming!` macro to create the handler",
    label = "Must be `FnOnce(&mut StreamingHandlerSink<'_>) -> Result<(), Box<dyn std::error::Error + Send + Sync>> + Send + 'static`"
)]
pub trait StreamingHandler {
    /// This method is called only once, and is expected to write content
    /// by calling the [`sink.write_str()`](StreamingHandlerSink::write_str) one or more times.
    ///
    /// Multiple calls to `sink.write_str()` append more content to the output.
    ///
    /// See [`StreamingHandlerSink`].
    ///
    /// Note: if you get "implementation of `FnOnce` is not general enough" error, add explicit argument
    /// `sink: &mut StreamingHandlerSink<'_>` to the closure.
    fn write_all(self: Box<Self>, sink: &mut StreamingHandlerSink<'_>) -> HandlerResult;
}

impl RefUnwindSafe for StringChunk {}
impl UnwindSafe for StringChunk {}

impl<F> From<F> for Box<dyn StreamingHandler + Send + 'static>
where
    F: FnOnce(&mut StreamingHandlerSink<'_>) -> HandlerResult + Send + 'static,
{
    #[inline]
    fn from(f: F) -> Self {
        Box::new(f)
    }
}

impl<F> StreamingHandler for F
where
    F: FnOnce(&mut StreamingHandlerSink<'_>) -> HandlerResult + Send + 'static,
{
    #[inline]
    fn write_all(self: Box<F>, sink: &mut StreamingHandlerSink<'_>) -> HandlerResult {
        (self)(sink)
    }
}
