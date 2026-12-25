//! HTTP request types.

use core::{fmt, ops::Range};

use futures_util::FutureExt;

use crate::{self as picoserve, io::Read, sync::oneshot_broadcast, url_encoded::UrlEncodedString};

struct Subslice<'a> {
    buffer: &'a [u8],
    range: Range<usize>,
}

impl<'a> Subslice<'a> {
    fn as_ref(&self) -> &'a [u8] {
        &self.buffer[self.range.clone()]
    }
}

struct RequestLine<S> {
    method: S,
    url: S,
    http_version: S,
}

impl<S> RequestLine<S> {
    fn try_map<T, E>(&self, f: impl Fn(&S) -> Result<T, E>) -> Result<RequestLine<T>, E> {
        Ok(RequestLine {
            method: f(&self.method)?,
            url: f(&self.url)?,
            http_version: f(&self.http_version)?,
        })
    }
}

fn trim(b: &[u8]) -> &[u8] {
    fn trim_start(mut b: &[u8]) -> &[u8] {
        loop {
            break match b.split_first() {
                Some((head, tail)) if head.is_ascii_whitespace() => {
                    b = tail;
                    continue;
                }
                _ => b,
            };
        }
    }

    fn trim_end(mut b: &[u8]) -> &[u8] {
        loop {
            break match b.split_last() {
                Some((last, rest)) if last.is_ascii_whitespace() => {
                    b = rest;
                    continue;
                }
                _ => b,
            };
        }
    }

    trim_end(trim_start(b))
}

fn eq_ignore_ascii_case(lhs: &[u8], rhs: &[u8]) -> bool {
    if lhs.len() != rhs.len() {
        return false;
    }

    lhs.iter()
        .zip(rhs.iter())
        .all(|(lhs, rhs)| lhs.eq_ignore_ascii_case(rhs))
}

struct EscapeDebug<'a>(&'a [u8]);

impl fmt::Display for EscapeDebug<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use fmt::Write;

        self.0.iter().try_for_each(|&b| {
            if b.is_ascii_graphic() {
                f.write_char(b.into())
            } else {
                write!(f, "\\x{b:02x}")
            }
        })
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct HeaderName<'a> {
    name: &'a [u8],
}

impl fmt::Debug for HeaderName<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "\"{}\"", EscapeDebug(self.name))
    }
}

#[cfg(feature = "defmt")]
impl defmt::Format for HeaderName<'_> {
    fn format(&self, fmt: defmt::Formatter) {
        self.name.format(fmt);
    }
}

impl<'a> HeaderName<'a> {
    pub fn as_raw(&self) -> &'a [u8] {
        self.name
    }

    pub fn as_str(&self) -> Result<&str, core::str::Utf8Error> {
        core::str::from_utf8(self.name)
    }
}

impl PartialEq<str> for HeaderName<'_> {
    fn eq(&self, other: &str) -> bool {
        eq_ignore_ascii_case(self.name, other.as_bytes())
    }
}

impl PartialEq<&str> for HeaderName<'_> {
    fn eq(&self, other: &&str) -> bool {
        eq_ignore_ascii_case(self.name, other.as_bytes())
    }
}

impl<'a> PartialEq<HeaderName<'a>> for str {
    fn eq(&self, other: &HeaderName<'a>) -> bool {
        *other == self
    }
}

impl<'a> PartialEq<HeaderName<'a>> for &str {
    fn eq(&self, other: &HeaderName<'a>) -> bool {
        *other == *self
    }
}

#[derive(Clone)]
pub struct HeaderValue<'a> {
    pub(crate) value: &'a [u8],
}

impl fmt::Debug for HeaderValue<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "\"{}\"", EscapeDebug(self.value))
    }
}

#[cfg(feature = "defmt")]
impl defmt::Format for HeaderValue<'_> {
    fn format(&self, fmt: defmt::Formatter) {
        self.value.format(fmt);
    }
}

impl<'a> HeaderValue<'a> {
    pub fn as_raw(&self) -> &'a [u8] {
        self.value
    }

    pub fn as_str(&self) -> Result<&'a str, core::str::Utf8Error> {
        core::str::from_utf8(self.value)
    }

    pub fn split(&self, b: u8) -> impl Iterator<Item = HeaderValue<'a>> {
        self.value
            .split(move |&bb| b == bb)
            .map(trim)
            .map(|value| HeaderValue { value })
    }
}

impl PartialEq<str> for HeaderValue<'_> {
    fn eq(&self, other: &str) -> bool {
        eq_ignore_ascii_case(self.value, other.as_bytes())
    }
}

impl PartialEq<&str> for HeaderValue<'_> {
    fn eq(&self, other: &&str) -> bool {
        eq_ignore_ascii_case(self.value, other.as_bytes())
    }
}

impl<'a> PartialEq<HeaderValue<'a>> for str {
    fn eq(&self, other: &HeaderValue<'a>) -> bool {
        *other == self
    }
}

impl<'a> PartialEq<HeaderValue<'a>> for &str {
    fn eq(&self, other: &HeaderValue<'a>) -> bool {
        *other == *self
    }
}

#[derive(Clone)]
pub struct HeadersIter<'a>(&'a [u8]);

impl<'a> Iterator for HeadersIter<'a> {
    type Item = (HeaderName<'a>, HeaderValue<'a>);

    fn next(&mut self) -> Option<Self::Item> {
        let line = self.0.split_inclusive(|&b| b == b'\n').next()?;

        self.0 = &self.0[line.len()..];

        let colon_position = line
            .iter()
            .copied()
            .enumerate()
            .find_map(|(i, b)| (b == b':').then_some(i))?;

        let name = trim(&line[..colon_position]);

        let value = trim(&line[(colon_position + 1)..]);

        Some((HeaderName { name }, HeaderValue { value }))
    }
}

/// The Request Headers.
#[derive(Clone, Copy)]
pub struct Headers<'a>(&'a [u8]);

impl<'a> Headers<'a> {
    /// Iterator over all headers.
    pub fn iter(&self) -> HeadersIter<'a> {
        HeadersIter(self.0)
    }

    /// Get a header with a name which matches (ignoring ASCII case) the given name
    pub fn get(&self, name: &str) -> Option<HeaderValue<'a>> {
        self.iter()
            .find_map(|(header_name, value)| (name == header_name).then_some(value))
    }

    /// The length of the request body, which is zero if there is no `Content-Length` header.
    ///
    /// Returns `None` if the length is not a number, does not fit into a `usize`, or if there are several headers which disagree.
    /// Guessing in these cases would risk mistaking the body for another request.
    fn content_length(&self) -> Option<usize> {
        let mut values = self
            .iter()
            .filter(|(name, _)| name == "content-length")
            .map(|(_, value)| value.as_raw());

        let Some(value) = values.next() else {
            return Some(0);
        };

        // `usize::from_str` allows a leading '+', but `Content-Length` doesn't.
        if !value.iter().all(u8::is_ascii_digit) || values.any(|other| other != value) {
            return None;
        }

        core::str::from_utf8(value).ok()?.parse().ok()
    }
}

impl<'a> IntoIterator for Headers<'a> {
    type Item = (HeaderName<'a>, HeaderValue<'a>);
    type IntoIter = HeadersIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a> IntoIterator for &Headers<'a> {
    type Item = (HeaderName<'a>, HeaderValue<'a>);
    type IntoIter = HeadersIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl fmt::Debug for Headers<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

/// The URL-encoded path of the request
#[derive(Debug, Clone, Copy)]
pub struct Path<'r>(pub(crate) UrlEncodedString<'r>);

impl fmt::Display for Path<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.encoded().fmt(f)
    }
}

impl<'r> PartialEq<&'r str> for Path<'r> {
    fn eq(&self, other: &&'r str) -> bool {
        matches!(self.strip_prefix(other), Some(Path(UrlEncodedString(""))))
    }
}

impl<'r> Path<'r> {
    /// Return the encoded string
    pub fn encoded(self) -> &'r str {
        self.0.0
    }

    pub(crate) fn strip_slash_and_prefix(self, prefix: &str) -> Option<Self> {
        Self(self.0.strip_prefix("/")?).strip_prefix(prefix)
    }

    pub(crate) fn strip_prefix(self, prefix: &str) -> Option<Self> {
        self.0
            .strip_prefix(prefix)
            .filter(|path| path.is_empty() || path.0.starts_with('/'))
            .map(Self)
    }

    /// Split the path into the first segment (everything before the first `/`) and the rest of the path.
    /// If the path is empty, return None.
    pub fn split_first_segment(self) -> Option<(UrlEncodedString<'r>, Path<'r>)> {
        let path = self.encoded().strip_prefix('/')?;

        let (segment, path) = path
            .char_indices()
            .find_map(|(index, c)| (c == '/').then_some(path.split_at(index)))
            .unwrap_or((path, ""));

        Some((UrlEncodedString(segment), Path(UrlEncodedString(path))))
    }

    /// Iterate over the segments of the path, more or less split by `/`
    pub fn segments(self) -> PathSegments<'r> {
        PathSegments(self)
    }
}

impl<'r> IntoIterator for Path<'r> {
    type Item = UrlEncodedString<'r>;
    type IntoIter = PathSegments<'r>;

    fn into_iter(self) -> Self::IntoIter {
        self.segments()
    }
}

/// A path "segment", i.e. the text between two `/`s.
#[derive(Clone)]
pub struct PathSegments<'r>(Path<'r>);

impl<'r> PathSegments<'r> {
    /// Represent a path segment as a path
    pub fn as_path(&self) -> Path<'r> {
        self.0
    }
}

impl<'r> Iterator for PathSegments<'r> {
    type Item = UrlEncodedString<'r>;

    fn next(&mut self) -> Option<Self::Item> {
        let (segment, path) = self.0.split_first_segment()?;
        self.0 = path;
        Some(segment)
    }
}

impl core::iter::FusedIterator for PathSegments<'_> {}

/// Represents an HTTP request.
#[derive(Debug, Clone, Copy)]
pub struct RequestParts<'r> {
    method: &'r str,
    path: Path<'r>,
    query: Option<UrlEncodedString<'r>>,
    fragments: Option<UrlEncodedString<'r>>,
    http_version: &'r str,
    headers: Headers<'r>,
}

impl<'r> RequestParts<'r> {
    /// Return the method as sent by the client
    pub const fn method(&self) -> &'r str {
        self.method
    }

    /// Return the request path, without the query or fragments
    pub const fn path(&self) -> Path<'r> {
        self.path
    }

    /// Return the query section of the request URL, i.e. everything after the "?"
    pub const fn query(&self) -> Option<UrlEncodedString<'r>> {
        self.query
    }

    /// Return the fragments of the request URL, i.e. everything after the "#"
    pub const fn fragments(&self) -> Option<UrlEncodedString<'r>> {
        self.fragments
    }

    /// Return the HTTP version as sent by the client
    pub const fn http_version(&self) -> &'r str {
        self.http_version
    }

    /// Return the request headers
    pub const fn headers(&self) -> Headers<'r> {
        self.headers
    }
}

/// Reads the body asynchronously. Implements [`Read`].
pub struct RequestBodyReader<'r, R: Read> {
    content_length: usize,
    reader: R,
    current_data: &'r [u8],
    read_position: &'r mut usize,
}

impl<R: Read> crate::io::ErrorType for RequestBodyReader<'_, R> {
    type Error = R::Error;
}

impl<R: Read> RequestBodyReader<'_, R> {
    /// Returns the total length of the body
    pub const fn content_length(&self) -> usize {
        self.content_length
    }
}

impl<R: Read> Read for RequestBodyReader<'_, R> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        let read_size = if self.current_data.is_empty() {
            let max_read_size = buf.len().min(self.content_length - *self.read_position);

            if max_read_size == 0 {
                0
            } else {
                self.reader.read(&mut buf[..max_read_size]).await?
            }
        } else {
            let read_size = self.current_data.len().min(buf.len());

            let (current_data, remaining_data) = self.current_data.split_at(read_size);

            buf[..read_size].copy_from_slice(current_data);
            self.current_data = remaining_data;

            read_size
        };

        *self.read_position += read_size;

        Ok(read_size)
    }
}

impl<'r, R: Read> RequestBodyReader<'r, ReaderWithReadRequestTimeout<'r, R>> {
    /// Replace the timeout on reading the request body with a timeout when the provided `read_request_timeout_signal` resolves.
    /// This should be a short `sleep` future.
    ///
    /// If the `embassy` feature is enabled, using `with_different_timeout` is preferred.
    ///
    /// Safety:
    ///
    /// The provided future must resolve after a short amount of time.
    /// A future which resolves after a long time or never resolves leaves the server vulnerable to slow rate attacks such as [RUDY](https://en.wikipedia.org/wiki/R-U-Dead-Yet).
    pub fn with_different_timeout_signal<F: Future<Output = ()> + Unpin + 'static>(
        self,
        read_request_timeout_signal: F,
    ) -> RequestBodyReader<'r, ReaderWithTimeoutFuture<'r, R, F>> {
        let Self {
            content_length,
            reader:
                ReaderWithReadRequestTimeout {
                    reader,
                    read_request_timeout_signal: _,
                    make_read_timeout_error,
                },
            current_data,
            read_position,
        } = self;

        RequestBodyReader {
            content_length,
            reader: ReaderWithTimeoutFuture {
                reader,
                read_request_timeout_signal,
                make_read_timeout_error,
            },
            current_data,
            read_position,
        }
    }

    /// Replace the timeout on reading the request body with a timeout from the current point.
    ///
    /// This can allow request handlers which accept large request bodies, such as uploading large files,
    /// to have longer timeouts than most request handlers.
    #[cfg(feature = "embassy")]
    pub fn with_different_timeout(
        self,
        timeout: embassy_time::Duration,
    ) -> RequestBodyReader<'r, ReaderWithTimeoutFuture<'r, R, embassy_time::Timer>> {
        self.with_different_timeout_signal(embassy_time::Timer::after(timeout))
    }
}

#[derive(Debug, thiserror::Error, picoserve_derive::ErrorWithStatusCode)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
/// Errors arising when reading the entire body
pub enum ReadAllBodyError {
    /// The body does not fit into the remaining request buffer.
    #[error(
        "No space to extract entire body. Content Length: {content_length}. Buffer Length: {buffer_length}."
    )]
    #[status_code(PAYLOAD_TOO_LARGE)]
    BufferIsTooSmall {
        content_length: usize,
        buffer_length: usize,
    },
    /// `EndOfFile` reached while reading the body before the entire body has been read.
    #[error("The client closed the connection")]
    #[status_code(BAD_REQUEST)]
    UnexpectedEof,
    /// The socket failed to read.
    #[error("IO Error while reading body: {0}")]
    #[status_code(BAD_REQUEST)]
    IO(crate::io::ErrorKind),
}

/// The body of the request, which may not have yet been buffered.
pub struct RequestBody<'r, R: Read> {
    content_length: usize,
    reader: ReaderWithReadRequestTimeout<'r, R>,
    buffer: &'r mut [u8],
    read_position: &'r mut usize,
    buffer_usage: &'r mut usize,
}

impl<'r, R: Read> RequestBody<'r, R> {
    /// The total length of the body
    pub const fn content_length(&self) -> usize {
        self.content_length
    }

    /// The size of the buffer used to read the body into
    pub const fn buffer_length(&self) -> usize {
        self.buffer.len()
    }

    /// Does the entire body fit into the buffer?
    pub const fn entire_body_fits_into_buffer(&self) -> bool {
        self.content_length() <= self.buffer_length()
    }

    /// Read the entire body into the HTTP buffer.
    pub async fn read_all(mut self) -> Result<&'r mut [u8], ReadAllBodyError> {
        let content_length = self.content_length;
        let buffer_length = self.buffer.len();

        let buffer = self.buffer.get_mut(..self.content_length).ok_or(
            ReadAllBodyError::BufferIsTooSmall {
                content_length,
                buffer_length,
            },
        )?;

        if let Some(remaining_body_to_read) = buffer.get_mut(*self.buffer_usage..) {
            self.reader
                .read_exact(remaining_body_to_read)
                .await
                .map_err(|err| match err {
                    crate::io::ReadExactError::UnexpectedEof => ReadAllBodyError::UnexpectedEof,
                    crate::io::ReadExactError::Other(error) => ReadAllBodyError::IO(error.kind()),
                })?;

            *self.buffer_usage = self.content_length;
        }

        *self.read_position = self.content_length;

        Ok(buffer)
    }

    /// Return a reader which can be used to asynchronously read the body, such as decoding it on the fly or streaming into an external buffer.
    pub fn reader(self) -> RequestBodyReader<'r, ReaderWithReadRequestTimeout<'r, R>> {
        RequestBodyReader {
            content_length: self.content_length,
            reader: self.reader,
            current_data: &self.buffer[..(self.content_length.min(*self.buffer_usage))],
            read_position: self.read_position,
        }
    }
}

mod connection_flags {

    pub(crate) struct ConnectionFlags {
        connection_has_been_upgraded: bool,
        connection_must_be_aborted_if_not_upgraded: bool,
    }

    impl ConnectionFlags {
        pub(crate) fn new() -> Self {
            Self {
                connection_has_been_upgraded: false,
                connection_must_be_aborted_if_not_upgraded: false,
            }
        }

        pub fn notify_connection_has_been_upgraded(&mut self) {
            self.connection_has_been_upgraded = true;
        }

        pub fn connection_must_be_aborted(&self) -> bool {
            self.connection_must_be_aborted_if_not_upgraded && !self.connection_has_been_upgraded
        }

        pub fn notify_connection_must_be_aborted_if_not_upgraded(&mut self) {
            self.connection_must_be_aborted_if_not_upgraded = true;
        }

        pub fn connection_must_be_closed(&self) -> bool {
            self.connection_has_been_upgraded | self.connection_must_be_aborted_if_not_upgraded
        }
    }
}

pub(crate) use connection_flags::ConnectionFlags;
use embedded_io_async::Error;

/// The connection reading the request body. Can be used to read the request body and then extract the underlying connection for reading further data,
/// such as if the connenction has been upgraded.
pub struct RequestBodyConnection<'r, R: Read> {
    content_length: usize,
    reader: ReaderWithReadRequestTimeout<'r, R>,
    read_position: usize,
    buffer: &'r mut [u8],
    buffer_usage: usize,
    connection_flags: &'r mut ConnectionFlags,
    shutdown_signal: oneshot_broadcast::Signal<'r, ()>,
}

impl<'r, R: Read> RequestBodyConnection<'r, R> {
    /// Return the total length of the body
    pub const fn content_length(&self) -> usize {
        self.content_length
    }

    /// Return the Request Body
    pub fn body(&mut self) -> RequestBody<'_, R> {
        RequestBody {
            content_length: self.content_length,
            reader: self.reader.reborrow(),
            read_position: &mut self.read_position,
            buffer: self.buffer,
            buffer_usage: &mut self.buffer_usage,
        }
    }

    /// "Finalize" the connection, returning the underlying connection.
    /// Also cancels the read timeout to avoid long-lived connections such as Web Sockets triggering it.
    pub async fn finalize(
        self,
    ) -> Result<crate::response::Connection<'r, impl Read<Error = R::Error> + 'r>, R::Error> {
        use crate::SwapErrors;

        let Self {
            content_length,
            reader:
                ReaderWithReadRequestTimeout {
                    reader,
                    read_request_timeout_signal,
                    ..
                },
            read_position,
            buffer,
            buffer_usage,
            connection_flags,
            shutdown_signal,
        } = self;

        let mode = if read_position > buffer_usage {
            // Case 1: The request handler had read past the end of the buffer.
            crate::response::AfterBodyReadMode::ReadFromReader
        } else if let Some(mut body_bytes_remaining) = content_length
            .checked_sub(buffer_usage)
            .filter(|&body_bytes_remaining| body_bytes_remaining > 0)
        {
            // Case 2: The request handler has not read all of the request body, so close the connection after writing the response.

            match crate::futures::select_either(
                read_request_timeout_signal.map(|()| crate::time::TimeoutError),
                async {
                    while body_bytes_remaining > 0 {
                        let read_buffer_size = body_bytes_remaining.min(buffer.len());

                        let read_size = reader.read(&mut buffer[..read_buffer_size]).await?;

                        if read_size == 0 {
                            break;
                        }

                        body_bytes_remaining -= read_size;
                    }

                    Ok(())
                },
            )
            .await
            .first_is_error()
            .swap_errors()?
            {
                Ok(()) => crate::response::AfterBodyReadMode::ReadFromReader,
                Err(crate::time::TimeoutError) => {
                    connection_flags.notify_connection_must_be_aborted_if_not_upgraded();

                    crate::response::AfterBodyReadMode::SkipRemainingBodyFromReader {
                        scratch_buffer: buffer,
                        body_bytes_remaining,
                    }
                }
            }
        } else {
            // Case 4: The request handler has read the entire request body, but has not read past the end of the buffer.

            // This shouldn't panic because both:
            //     1. self.buffer_usage is always less than self.buffer.len()
            //     2. self.content_length < self.buffer_usage because either:
            //             2.1 self.content_length.checked_sub(self.buffer_usage) == None
            //             2.2 self.content_length == self.buffer_usage thus body_bytes_remaining == 0
            //         Thus Case 2 happened
            let remaining = &buffer[content_length..buffer_usage];

            crate::response::AfterBodyReadMode::ReadFromBuffer { remaining }
        };

        Ok(crate::response::Connection {
            reader: crate::response::AfterBodyReader { mode, reader },
            flags: connection_flags,
            shutdown_signal,
        })
    }
}

/// A HTTP Request
pub struct Request<'r, R: Read> {
    /// The method, path, query, fragments, and headers.
    pub parts: RequestParts<'r>,
    /// The request body and underlying connection
    pub body_connection: RequestBodyConnection<'r, R>,
}

/// A [`Read`]er which times out on the `read_request` timeout.
pub struct ReaderWithReadRequestTimeout<'r, R: Read> {
    reader: &'r mut R,
    read_request_timeout_signal: oneshot_broadcast::Signal<'r, ()>,
    make_read_timeout_error: fn() -> R::Error,
}

impl<R: Read> ReaderWithReadRequestTimeout<'_, R> {
    fn reborrow(&mut self) -> ReaderWithReadRequestTimeout<'_, R> {
        ReaderWithReadRequestTimeout {
            reader: self.reader,
            read_request_timeout_signal: self.read_request_timeout_signal.clone(),
            make_read_timeout_error: self.make_read_timeout_error,
        }
    }
}

impl<R: Read> crate::io::ErrorType for ReaderWithReadRequestTimeout<'_, R> {
    type Error = R::Error;
}

impl<R: Read> Read for ReaderWithReadRequestTimeout<'_, R> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        crate::futures::select(
            self.read_request_timeout_signal
                .clone()
                .map(|()| Err((self.make_read_timeout_error)())),
            self.reader.read(buf),
        )
        .await
    }
}

/// A [`Read`]er which times out after its [`Future`] resolves.
pub struct ReaderWithTimeoutFuture<'r, R: Read, F: Future<Output = ()> + Unpin> {
    reader: &'r mut R,
    read_request_timeout_signal: F,
    make_read_timeout_error: fn() -> R::Error,
}

impl<R: Read, F: Future<Output = ()> + Unpin> crate::io::ErrorType
    for ReaderWithTimeoutFuture<'_, R, F>
{
    type Error = R::Error;
}

impl<R: Read, F: Future<Output = ()> + Unpin> Read for ReaderWithTimeoutFuture<'_, R, F> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        crate::futures::select(
            (&mut self.read_request_timeout_signal).map(|()| Err((self.make_read_timeout_error)())),
            self.reader.read(buf),
        )
        .await
    }
}

pub(crate) struct RequestSignals<'r, R: Read> {
    pub shutdown_signal: oneshot_broadcast::Signal<'r, ()>,
    pub read_request_timeout_signal: oneshot_broadcast::Signal<'r, ()>,
    pub make_read_timeout_error: fn() -> R::Error,
}

/// Errors arising while reading a HTTP Request
pub(crate) enum ReadError<E> {
    /// The request line is invalid
    BadRequestLine,
    /// A Header line does not contain a ':'
    HeaderDoesNotContainColon,
    /// The length of the request body is unclear
    InvalidContentLength,
    /// The request has a `Transfer-Encoding`, none of which are supported
    UnsupportedTransferEncoding,
    /// `EndOfFile` before the end of the request line or headers
    UnexpectedEof,
    /// IO Error
    IO(E),
}

pub(crate) struct RequestIsPending(());

pub(crate) struct Reader<'a, R: Read> {
    inner: R,
    read_position: usize,
    buffer: &'a mut [u8],
    buffer_usage: usize,
    connection_flags: &'a mut ConnectionFlags,
}

impl<'a, R: Read> Reader<'a, R> {
    pub fn new(reader: R, buffer: &'a mut [u8], connection_flags: &'a mut ConnectionFlags) -> Self {
        Self {
            inner: reader,
            read_position: 0,
            buffer,
            buffer_usage: 0,
            connection_flags,
        }
    }

    pub async fn request_is_pending(&mut self) -> Result<Option<RequestIsPending>, R::Error> {
        Ok(if self.connection_flags.connection_must_be_closed() {
            false
        } else {
            // Move the buffered section of the next request to the start of the buffer.
            if let Some(used_buffer) = self.buffer.get_mut(..self.buffer_usage) {
                used_buffer.rotate_left(self.read_position);

                self.buffer_usage -= self.read_position;
            } else {
                self.buffer_usage = 0;
            }

            self.read_position = 0;

            if self.buffer_usage > 0 {
                true
            } else {
                self.buffer_usage = self.inner.read(self.buffer).await?;

                self.buffer_usage > 0
            }
        }
        .then_some(RequestIsPending(())))
    }

    fn used_buffer(&self) -> &[u8] {
        &self.buffer[..self.buffer_usage]
    }

    async fn next_byte(&mut self) -> Result<u8, ReadError<R::Error>> {
        if self.read_position == self.buffer_usage {
            let read_size = self
                .inner
                .read(&mut self.buffer[self.buffer_usage..])
                .await
                .map_err(ReadError::IO)?;

            if read_size == 0 {
                return Err(ReadError::UnexpectedEof);
            }

            self.buffer_usage += read_size;
        }

        let b = self.used_buffer()[self.read_position];
        self.read_position += 1;

        Ok(b)
    }

    async fn read_line(&mut self) -> Result<Subslice<'_>, ReadError<R::Error>> {
        let start_index = self.read_position;

        loop {
            let end_index = self.read_position;
            break if self.next_byte().await? == b'\n' {
                let slice = Subslice {
                    buffer: self.used_buffer(),
                    range: start_index..end_index,
                };

                // log::info!("{}: Line: {:?}", self.id, slice.as_ref());

                Ok(slice)
            } else {
                continue;
            };
        }
    }

    async fn read_request_line(
        &mut self,
    ) -> Result<RequestLine<Subslice<'_>>, ReadError<R::Error>> {
        fn slice_from_str<'a>(slice: &Subslice<'a>, s: &str) -> Subslice<'a> {
            let Range { start, end } = s.as_bytes().as_ptr_range();

            let start_index = start as usize - slice.buffer.as_ptr() as usize;
            let end_index = end as usize - slice.buffer.as_ptr() as usize;

            Subslice {
                buffer: slice.buffer,
                range: start_index..end_index,
            }
        }

        let line = self.read_line().await?;

        let mut words = core::str::from_utf8(line.as_ref())
            .map_err(|_| ReadError::BadRequestLine)?
            .split_whitespace()
            .map(str::trim);

        let method = words.next().ok_or(ReadError::BadRequestLine)?;
        let path = words.next().ok_or(ReadError::BadRequestLine)?;
        let http_version = words.next().ok_or(ReadError::BadRequestLine)?;

        if words.next().is_some() {
            return Err(ReadError::BadRequestLine);
        }

        Ok(RequestLine {
            method: slice_from_str(&line, method),
            url: slice_from_str(&line, path),
            http_version: slice_from_str(&line, http_version),
        })
    }

    async fn read_headers(&mut self) -> Result<Subslice<'_>, ReadError<R::Error>> {
        let start_index = self.read_position;

        let mut end_index = loop {
            // First read the line
            let line = self.read_line().await?;

            // Then check that the line is not empty
            if line.as_ref().iter().all(u8::is_ascii_whitespace) {
                break line.range.start;
            }

            // Then verify that the header is valid
            // TODO - more thorough verification
            if !line.as_ref().contains(&b':') {
                return Err(ReadError::HeaderDoesNotContainColon);
            }
        };

        let headers = &mut self.buffer[start_index..end_index];

        for index in 0..headers.len() {
            if headers[index] == 0 {
                if headers[index..].iter().all(|&b| b == 0) {
                    break;
                }

                headers[index..].rotate_left(1);

                end_index -= 1;
            }
        }

        Ok(Subslice {
            buffer: self.buffer,
            range: start_index..end_index,
        })
    }

    pub(crate) async fn read<'r>(
        &'r mut self,
        _request_is_pending: RequestIsPending, // This enforces that self.request_is_pending() has been previously called.
        RequestSignals {
            shutdown_signal,
            read_request_timeout_signal,
            make_read_timeout_error,
        }: RequestSignals<'r, R>,
    ) -> Result<Request<'r, impl Read<Error = R::Error> + 'r>, ReadError<R::Error>> {
        let Ok(request_line) = self
            .read_request_line()
            .await?
            .try_map(|field| Ok::<_, core::convert::Infallible>(field.range.clone()));

        let headers = self.read_headers().await?;

        // Without decoding the body, there's no way to tell where it ends and the next request begins.
        if Headers(headers.as_ref()).get("transfer-encoding").is_some() {
            return Err(ReadError::UnsupportedTransferEncoding);
        }

        let content_length = Headers(headers.as_ref())
            .content_length()
            .ok_or(ReadError::InvalidContentLength)?;

        let headers = headers.range;

        let parts_length = self.read_position;

        let (parts_buffer, body_buffer) = self.buffer.split_at_mut(parts_length);

        let RequestLine {
            method,
            url,
            http_version,
        } = request_line.try_map(|range| {
            core::str::from_utf8(
                Subslice {
                    buffer: parts_buffer,
                    range: range.clone(),
                }
                .as_ref(),
            )
            .map_err(|_| ReadError::BadRequestLine)
        })?;

        let (url, fragments) = url.split_once('#').map_or((url, None), |(url, fragments)| {
            (url, Some(UrlEncodedString(fragments)))
        });

        let (path, query) = url
            .split_once('?')
            .map_or((Path(UrlEncodedString(url)), None), |(path, query)| {
                (Path(UrlEncodedString(path)), Some(UrlEncodedString(query)))
            });

        let headers = Headers(&parts_buffer[headers]);

        let request = Request {
            parts: RequestParts {
                method,
                path,
                query,
                fragments,
                http_version,
                headers,
            },
            body_connection: RequestBodyConnection {
                content_length,
                reader: ReaderWithReadRequestTimeout {
                    reader: &mut self.inner,
                    read_request_timeout_signal,
                    make_read_timeout_error,
                },
                read_position: 0,
                buffer: body_buffer,
                buffer_usage: self.buffer_usage - parts_length,
                connection_flags: self.connection_flags,
                shutdown_signal,
            },
        };

        // This will generally be true once the RequestBodyConnection has been finalized, which happens no matter how the request is handled.
        // The only cases where this isn't the case, must_close_connection_notification.notify() has been called, so the next request isn't read.
        // `content_length` is chosen by the client, so the end of the body might not be representable. Saturating is fine,
        // as any position past the end of the buffer means that there is no buffered data after the body.
        self.read_position = self.read_position.saturating_add(content_length);
        self.buffer_usage = self.buffer_usage.max(self.read_position);

        Ok(request)
    }
}
