use std::{
    convert::Infallible,
    format,
    pin::Pin,
    string::{String, ToString},
    task::{Context, Poll},
    time::Duration,
    vec::Vec,
};

use alloc::borrow::ToOwned;

use futures_util::FutureExt;
use http_body_util::BodyExt;
use hyper::StatusCode;
use tokio::sync::mpsc;

use self::routing::PathRouter;

use super::*;

use super::io::{BaseWrite, Read, Write};

pub mod fuzz;

const TEST_CONFIG: crate::Config = crate::Config::new(crate::Timeouts {
    start_read_request: crate::time::Duration::from_secs(10),
    persistent_start_read_request: crate::time::Duration::from_secs(10),
    read_request: crate::time::Duration::from_secs(10),
    write: crate::time::Duration::from_secs(10),
});

struct VecRead(Vec<u8>);

impl VecRead {
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn read(&mut self, buf: &mut [u8]) -> usize {
        let read_size = self.0.len().min(buf.len());

        let (data, rest) = self.0.split_at(read_size);

        buf[..read_size].copy_from_slice(data);

        self.0 = rest.into();

        read_size
    }
}

struct PipeRx {
    read_buffer: Vec<u8>,
    current: VecRead,
    channel: mpsc::UnboundedReceiver<std::vec::Vec<u8>>,
}

impl io::ErrorType for PipeRx {
    type Error = Infallible;
}

impl Read for PipeRx {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        if self.current.is_empty() {
            let Some(mut next) = self.channel.recv().await else {
                return Ok(0);
            };

            while let Ok(mut other) = self.channel.try_recv() {
                next.append(&mut other);
            }

            self.current = VecRead(next);
        }

        Ok(self.current.read(buf))
    }
}

impl hyper::rt::Read for PipeRx {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut buf: hyper::rt::ReadBufCursor<'_>,
    ) -> Poll<Result<(), std::io::Error>> {
        let Self {
            read_buffer,
            current,
            channel,
        }: &mut PipeRx = self.get_mut();

        if current.is_empty() {
            *current = match channel.poll_recv(cx) {
                Poll::Ready(Some(item)) => VecRead(item),
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Pending => return Poll::Pending,
            };
        }

        read_buffer.resize(buf.remaining(), 0);

        let read_size = current.read(read_buffer);

        read_buffer.resize(read_size, 0);

        buf.put_slice(read_buffer);

        Poll::Ready(Ok(()))
    }
}

impl PipeRx {
    async fn read_all(&mut self) -> Vec<u8> {
        let mut buffer = std::mem::take(&mut self.current.0);

        while let Some(mut message) = self.channel.recv().await {
            buffer.append(&mut message);
        }

        buffer
    }
}

struct PipeTx(mpsc::UnboundedSender<std::vec::Vec<u8>>);

impl io::ErrorType for PipeTx {
    type Error = Infallible;
}

impl BaseWrite for PipeTx {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        // Ignore if the channel is closed
        _ = self.0.send(buf.into());

        Ok(buf.len())
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

impl Write for PipeTx {
    async fn write_with<F: FnOnce(mem::BorrowedCursor<'_>) -> R, R>(
        &mut self,
        f: F,
    ) -> Result<R, Self::Error> {
        let mut buffer = std::vec::Vec::new();

        let Ok(output) = buffer.write_with(f).await;

        // Ignore if the channel is closed
        _ = self.0.send(buffer);

        Ok(output)
    }
}

impl hyper::rt::Write for PipeTx {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, std::io::Error>> {
        // Ignore if the channel is closed
        _ = self.0.send(buf.into());

        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), std::io::Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Result<(), std::io::Error>> {
        Poll::Ready(Ok(()))
    }
}

fn pipe() -> (PipeTx, PipeRx) {
    let (tx, rx) = mpsc::unbounded_channel();

    (
        PipeTx(tx),
        PipeRx {
            read_buffer: std::vec::Vec::new(),
            current: VecRead(std::vec::Vec::new()),
            channel: rx,
        },
    )
}

struct TestSocket<TX, RX> {
    tx: TX,
    rx: RX,
}

impl<TX: Write<Error = Infallible>, RX: Read<Error = Infallible>> io::Socket<TokioRuntime>
    for TestSocket<TX, RX>
{
    type Error = Infallible;

    type ReadHalf<'a>
        = &'a mut RX
    where
        TX: 'a,
        RX: 'a;
    type WriteHalf<'a>
        = &'a mut TX
    where
        TX: 'a,
        RX: 'a;

    fn split(&mut self) -> (Self::ReadHalf<'_>, Self::WriteHalf<'_>) {
        (&mut self.rx, &mut self.tx)
    }

    async fn abort<Timer: crate::Timer<TokioRuntime>>(
        self,
        _timeouts: &crate::Timeouts,
        _timer: &Timer,
    ) -> Result<(), crate::Error<Self::Error>> {
        Ok(())
    }

    async fn shutdown<Timer: time::Timer<TokioRuntime>>(
        mut self,
        _timeouts: &Timeouts,
        _timer: &Timer,
    ) -> Result<(), Error<Self::Error>> {
        drop(self.tx);

        while self.rx.read(&mut [0; 1024]).await.map_err(Error::Read)? > 0 {}

        Ok(())
    }
}

impl<TX: Unpin, RX: hyper::rt::Read + Unpin> hyper::rt::Read for TestSocket<TX, RX> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: hyper::rt::ReadBufCursor<'_>,
    ) -> Poll<Result<(), std::io::Error>> {
        Pin::new(&mut self.get_mut().rx).poll_read(cx, buf)
    }
}

impl<TX: hyper::rt::Write + Unpin, RX: Unpin> hyper::rt::Write for TestSocket<TX, RX> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, std::io::Error>> {
        Pin::new(&mut self.get_mut().tx).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), std::io::Error>> {
        Pin::new(&mut self.get_mut().tx).poll_flush(cx)
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), std::io::Error>> {
        Pin::new(&mut self.get_mut().tx).poll_shutdown(cx)
    }
}

impl TestSocket<PipeTx, PipeRx> {
    fn pipe_pair() -> (Self, Self) {
        let (tx0, rx0) = pipe();
        let (tx1, rx1) = pipe();

        (Self { tx: tx0, rx: rx1 }, Self { tx: tx1, rx: rx0 })
    }
}

impl<Rx> TestSocket<PipeTx, Rx> {
    fn send(&self, data: impl AsRef<[u8]>) -> Result<(), mpsc::error::SendError<Vec<u8>>> {
        self.tx.0.send(data.as_ref().into())
    }
}

async fn run_single_request_test(
    app: &Router<impl PathRouter>,
    request: hyper::Request<http_body_util::Full<hyper::body::Bytes>>,
) -> (hyper::http::response::Parts, hyper::body::Bytes) {
    let (client_socket, server_socket) = TestSocket::pipe_pair();

    let mut http_buffer = [0; 2048];

    let server =
        std::pin::pin!(Server::new_tokio(app, &TEST_CONFIG, &mut http_buffer).serve(server_socket));

    let (mut request_sender, connection) = hyper::client::conn::http1::handshake(client_socket)
        .now_or_never()
        .expect("handshake stalled")
        .unwrap();

    tokio::spawn(connection);

    let request = std::pin::pin!(request_sender.send_request(request));

    let (response, server_output) = tokio::time::timeout(
        Duration::from_secs(1),
        futures_util::future::join(request, server),
    )
    .await
    .unwrap();

    assert_eq!(server_output.unwrap().handled_requests_count, 1);

    let (parts, body) = response.unwrap().into_parts();

    (parts, body.collect().await.unwrap().to_bytes())
}

#[tokio::test]
/// Test that [`Write::write_fmt`](crate::io::Write::write_fmt) works
async fn io_write_fmt_works() {
    fuzz::run_async("io_write_fmt_works", async |test_data| {
        let data = std::fmt::from_fn(|f| (1..=200).try_for_each(|n| writeln!(f, "Line {n}")));

        let mut buffer = Vec::<u8>::new();

        Ok(()) = Write::write_fmt(
            &mut test_data.generate_fragmented_writer(&mut buffer),
            format_args!("{data}"),
        )
        .await;

        assert_eq!(buffer, data.to_string().as_bytes());
    })
    .await;
}

#[tokio::test]
/// Test that routing works
async fn simple_routing() {
    async fn run_test(path: &'static str, body: &'static str) {
        let (response_parts, response_body) = run_single_request_test(
            &Router::new().route(path, routing::get(|| async move { body })),
            hyper::Request::get(path).body(Default::default()).unwrap(),
        )
        .await;

        assert_eq!(response_parts.status, StatusCode::OK);

        assert_eq!(response_body, body.as_bytes());
    }

    for path in ["/", "/foo", "/bar"] {
        for body in ["a", "b", "c"] {
            run_test(path, body).await;
        }
    }
}

#[tokio::test]
/// Test that requesting a nonexistant route returns `NOT_FOUND`
async fn not_found() {
    let (response_parts, _response_body) = run_single_request_test(
        &Router::new().route("/", routing::get(|| async move {})),
        hyper::Request::get("/not_found")
            .body(Default::default())
            .unwrap(),
    )
    .await;

    assert_eq!(response_parts.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
/// Test that nesting works
async fn nesting() {
    use routing::get;

    const A: &str = "A";
    const B: &str = "B";

    const AA: &str = "AA";
    const AB: &str = "AB";
    const BA: &str = "BA";
    const BB: &str = "BB";

    const A_PATH: &str = "/a";
    const B_PATH: &str = "/b";

    const AA_PATH: &str = "/a/a";
    const AB_PATH: &str = "/a/b";
    const BA_PATH: &str = "/b/a";
    const BB_PATH: &str = "/b/b";

    async fn run_tests(app: Router<impl PathRouter>) {
        async fn run_test(app: &Router<impl PathRouter>, path: &str, expected_body: &str) {
            let (response_parts, response_body) = run_single_request_test(
                app,
                hyper::Request::get(path).body(Default::default()).unwrap(),
            )
            .await;

            assert_eq!(response_parts.status, StatusCode::OK);

            assert_eq!(response_body, expected_body.as_bytes());
        }

        run_test(&app, A_PATH, A).await;
        run_test(&app, AA_PATH, AA).await;
        run_test(&app, AB_PATH, AB).await;
        run_test(&app, B_PATH, B).await;
        run_test(&app, BA_PATH, BA).await;
        run_test(&app, BB_PATH, BB).await;
    }

    fn add_direct_routes(router: Router<impl PathRouter>) -> Router<impl PathRouter> {
        router
            .route(A_PATH, get(|| async { A }))
            .route(B_PATH, get(|| async { B }))
    }

    fn add_nested_routes(router: Router<impl PathRouter>) -> Router<impl PathRouter> {
        router
            .nest(
                A_PATH,
                Router::new()
                    .route(A_PATH, get(|| async { AA }))
                    .route(B_PATH, get(|| async { AB })),
            )
            .nest(
                B_PATH,
                Router::new()
                    .route(A_PATH, get(|| async { BA }))
                    .route(B_PATH, get(|| async { BB })),
            )
    }

    run_tests(add_direct_routes(add_nested_routes(Router::new()))).await;
    run_tests(add_nested_routes(add_direct_routes(Router::new()))).await;
}

#[tokio::test]
/// Test file and directory routing
async fn file_routing() {
    use response::fs::{Directory, File};

    const HTML: &str = "<h1>Hello World</h1>";
    const CSS: &str = "h1 { font-weight: bold; }";

    const STATIC_DIR: &str = "/static";
    const HTML_PATH: &str = "index.html";
    const STYLES_DIRECTORY: &str = "styles";
    const CSS_PATH: &str = "index.css";

    const FILES: Directory = Directory {
        files: &[(HTML_PATH, File::html(HTML))],
        sub_directories: &[(
            STYLES_DIRECTORY,
            Directory {
                files: &[(CSS_PATH, File::css(CSS))],
                ..Directory::DEFAULT
            },
        )],
    };

    let app = Router::new().nest_service(STATIC_DIR, FILES);

    {
        let (parts, body) = run_single_request_test(
            &app,
            hyper::Request::get(format!("{STATIC_DIR}/{HTML_PATH}"))
                .body(Default::default())
                .unwrap(),
        )
        .await;

        assert_eq!(parts.status, StatusCode::OK);
        assert_eq!(body, HTML.as_bytes());
    }

    {
        let (parts, body) = run_single_request_test(
            &app,
            hyper::Request::get(format!("{STATIC_DIR}/{STYLES_DIRECTORY}/{CSS_PATH}"))
                .body(Default::default())
                .unwrap(),
        )
        .await;

        assert_eq!(parts.status, StatusCode::OK);
        assert_eq!(body, CSS.as_bytes());
    }

    for path in [
        format!("/{HTML_PATH}"),
        format!("/{STATIC_DIR}/{CSS_PATH}"),
        format!("/{STATIC_DIR}/{STYLES_DIRECTORY}/{HTML_PATH}"),
    ] {
        let (parts, _body) = run_single_request_test(
            &app,
            hyper::Request::get(&path).body(Default::default()).unwrap(),
        )
        .await;

        assert_eq!(
            parts.status,
            StatusCode::NOT_FOUND,
            "{path} should not have been found"
        );
    }
}

#[tokio::test]
/// Test file and directory routing
async fn file_etag_based_cache() {
    const HTML: &str = "<h1>Hello World</h1>";

    let app = Router::new().route("/", routing::get_service(response::File::html(HTML)));

    let etag;

    {
        let (parts, body) = run_single_request_test(
            &app,
            hyper::Request::get("/").body(Default::default()).unwrap(),
        )
        .await;

        assert_eq!(parts.status, StatusCode::OK);
        assert_eq!(body, HTML.as_bytes());

        etag = parts
            .headers
            .get("etag")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();

        assert!(etag.starts_with('"'));
        assert!(etag.ends_with('"'));
        assert_eq!(etag.len(), 42);
    }

    {
        let (parts, body) = run_single_request_test(
            &app,
            hyper::Request::get("/")
                .header("If-None-Match", etag)
                .body(Default::default())
                .unwrap(),
        )
        .await;

        assert_eq!(parts.status, StatusCode::NOT_MODIFIED);
        assert_eq!(&body[..], b"");
    }
}

#[tokio::test]
/// Test that only a single request is handled if configured to close the connection
async fn only_one_request() {
    let (client_socket, server_socket) = TestSocket::pipe_pair();

    let app = Router::new().route("/", routing::get(|| async move { "Hello World" }));

    let mut http_buffer = [0; 2048];

    let server = Server::new_tokio(&app, &TEST_CONFIG, &mut http_buffer).serve(server_socket);

    client_socket
        .send("GET / HTTP/1.1\r\n\r\nGET / HTTP/1.1\r\n\r\n")
        .unwrap();

    drop(client_socket.tx);

    assert_eq!(
        server
            .now_or_never()
            .expect("Server has stalled")
            .unwrap()
            .handled_requests_count,
        1
    );

    drop(client_socket.rx);
}

#[tokio::test]
/// Test that multiple requests are handled if the connection is kept alive
async fn keep_alive() {
    let app = Router::new().route("/", routing::get(|| async move { "Hello World" }));

    let config = TEST_CONFIG.keep_connection_alive();

    let mut http_buffer = [0; 2048];

    let server = Server::new_tokio(&app, &config, &mut http_buffer).serve(TestSocket {
        rx: "GET / HTTP/1.1\r\n\r\nGET / HTTP/1.1\r\n\r\n".as_bytes(),
        tx: std::vec::Vec::new(),
    });

    assert_eq!(
        server
            .now_or_never()
            .expect("Server has stalled")
            .unwrap()
            .handled_requests_count,
        2
    );
}

#[tokio::test]
/// Test correctly processing reading a request with each of
///  - A two different forced breaks in reading from the "client"
///  - Each of
///    - Not reading the body, and thus discarding it
///    - Reading part of the body into an external buffer
///    - Reading all of the body into an external buffer
///    - Attempting to read more than the entire body, testing that the body reader stops reading at the end of the body
///    - Reading the entire body into the internal buffer
async fn upgrade_with_request_body() {
    const EXPECTED_BODY: &[u8] = b"BODY";
    const EXPECTED_UPGRADE: &[u8] = b"UPGRADE";
    const REQUEST_PAYLOAD: &[u8] =
        b"POST / HTTP/1.1\r\nUpgrade: test\r\nContent-Length: 4\r\n\r\nBODYUPGRADE";

    struct VecSequence {
        current: VecRead,
        rest_reversed: Vec<Vec<u8>>,
    }

    impl io::ErrorType for VecSequence {
        type Error = Infallible;
    }

    impl Read for VecSequence {
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
            if self.current.is_empty() {
                self.current = match self.rest_reversed.pop() {
                    Some(value) => VecRead(value),
                    None => return Ok(0),
                };
            }

            Ok(self.current.read(buf))
        }
    }

    struct UpgradeCheck {
        upgrade_token: extract::UpgradeToken,
    }

    impl response::Body for UpgradeCheck {
        async fn write_response_body<R: Read, W: Write<Error = R::Error>>(
            self,
            connection: response::Connection<'_, R>,
            _writer: W,
        ) -> Result<(), W::Error> {
            let mut connection = connection.upgrade(self.upgrade_token);

            let mut actual = [0; EXPECTED_UPGRADE.len()];
            let mut read_position = 0;

            while read_position < actual.len() {
                match connection.read(&mut actual[read_position..]).await {
                    Ok(0) => panic!(
                        "Unexpected EOF after reading {:?}",
                        core::str::from_utf8(&actual[..read_position])
                    ),
                    Ok(n) => read_position += n,
                    Err(error) => panic!("Failed to read: {error:?}"),
                }
            }

            Ok(())
        }
    }

    #[derive(Debug)]
    enum BodyReadType {
        DoNotRead,
        ReadAll,
        ReadExternally { buffer_size: usize },
    }

    struct BodyCheck {
        read_body: BodyReadType,
    }

    impl routing::RequestHandlerService<()> for BodyCheck {
        async fn call_request_handler_service<
            R: Read,
            W: response::ResponseWriter<Error = R::Error>,
        >(
            &self,
            state: &(),
            (): (),
            mut request: request::Request<'_, R>,
            response_writer: W,
        ) -> Result<ResponseSent, W::Error> {
            use extract::FromRequestParts;
            use response::IntoResponse;

            let upgrade_token = extract::UpgradeToken::from_request_parts(state, &request.parts)
                .await
                .unwrap();

            match self.read_body {
                BodyReadType::DoNotRead => (),
                BodyReadType::ReadAll => {
                    let actual_body = request.body_connection.body().read_all().await.unwrap();

                    assert_eq!(actual_body, EXPECTED_BODY);
                }
                BodyReadType::ReadExternally { buffer_size } => {
                    let mut buffer = std::vec![0; buffer_size];

                    let mut reader = request.body_connection.body().reader();

                    let mut read_position = 0;

                    loop {
                        let read_buffer = &mut buffer[read_position..];

                        if read_buffer.is_empty() {
                            break;
                        }

                        let read_size = reader.read(read_buffer).await.unwrap();

                        if read_size == 0 {
                            break;
                        }

                        read_position += read_size;
                    }

                    let expected_body = EXPECTED_BODY;
                    let expected_body = &expected_body[..(buffer_size.min(expected_body.len()))];

                    assert_eq!(expected_body, &buffer[..read_position]);
                }
            }

            let connection = request.body_connection.finalize().await?;

            response::Response {
                status_code: response::StatusCode::OK,
                headers: [
                    ("Content-Type", "text/plain"),
                    ("Content-Length", "0"),
                    ("Connection", "Upgrade"),
                ],
                body: UpgradeCheck { upgrade_token },
            }
            .write_to(connection, response_writer)
            .await
        }
    }

    let mut http_buffer = [0; 2048];

    for a in 0..REQUEST_PAYLOAD.len() {
        for b in a..REQUEST_PAYLOAD.len() {
            for read_body in [BodyReadType::DoNotRead, BodyReadType::ReadAll]
                .into_iter()
                .chain((1..=6).map(|buffer_size| BodyReadType::ReadExternally { buffer_size }))
            {
                let app = Router::new().route("/", routing::post_service(BodyCheck { read_body }));

                let mut response_bytes = Vec::new();

                let server =
                    Server::new_tokio(&app, &TEST_CONFIG, &mut http_buffer).serve(TestSocket {
                        rx: VecSequence {
                            current: VecRead(Vec::new()),
                            rest_reversed: [
                                &REQUEST_PAYLOAD[b..],
                                &REQUEST_PAYLOAD[a..b],
                                &REQUEST_PAYLOAD[..a],
                            ]
                            .into_iter()
                            .filter(|s| !s.is_empty())
                            .map(Vec::from)
                            .collect(),
                        },
                        tx: &mut response_bytes,
                    });

                assert_eq!(
                    server
                        .now_or_never()
                        .expect("Server has stalled")
                        .unwrap()
                        .handled_requests_count,
                    1
                );

                let mut headers = [httparse::EMPTY_HEADER; 4];

                let mut response = httparse::Response::new(&mut headers);

                let read_position = response.parse(&response_bytes).unwrap().unwrap();

                let upgrade_header = core::str::from_utf8(
                    response
                        .headers
                        .iter()
                        .find_map(|header| {
                            (header.name.eq_ignore_ascii_case("connection")).then_some(header.value)
                        })
                        .unwrap(),
                )
                .unwrap();

                assert!(
                    upgrade_header.eq_ignore_ascii_case("upgrade"),
                    r#"Invalid "connection" header for upgrade response: {upgrade_header}"#
                );

                assert_eq!(read_position, response_bytes.len());
            }
        }
    }
}

#[tokio::test]
async fn huge_request() {
    struct ReadBody {
        expected_body: Option<String>,
    }

    impl routing::RequestHandlerService<()> for ReadBody {
        async fn call_request_handler_service<
            R: Read,
            W: response::ResponseWriter<Error = R::Error>,
        >(
            &self,
            (): &(),
            (): (),
            mut request: request::Request<'_, R>,
            response_writer: W,
        ) -> Result<ResponseSent, W::Error> {
            if let Some(expected_body) = &self.expected_body {
                let mut buffer = std::vec![0; expected_body.len()];

                request
                    .body_connection
                    .body()
                    .reader()
                    .read_exact(&mut buffer)
                    .await
                    .unwrap();

                assert_eq!(expected_body.as_bytes(), buffer.as_slice());
            }

            response_writer
                .write_response(
                    request.body_connection.finalize().await?,
                    response::Response::ok("Hello"),
                )
                .await
        }
    }

    let request_body = ('a'..='z').cycle().take(10000).collect::<String>();

    for read_length in [None, Some(26), Some(request_body.len())] {
        let expected_body = read_length.map(|length| request_body[..length].into());

        let app = Router::new().route("/", routing::post_service(ReadBody { expected_body }));

        let response = run_single_request_test(
            &app,
            hyper::Request::post("/")
                .body(request_body.clone().into())
                .unwrap(),
        )
        .await;

        assert_eq!(response.0.status, hyper::http::StatusCode::OK);
    }
}

#[tokio::test]
#[ntest::timeout(1000)]
/// Test that a `Content-Length` so large that the end of the body can't be represented as a `usize` is handled as any other body which is too large,
/// and that what the client does send of the body isn't mistaken for another request.
async fn content_length_overflow() {
    let (mut client_socket, server_socket) = TestSocket::pipe_pair();

    let app = Router::new().route("/", routing::post(async |_: Vec<u8>| "Hello World"));

    let config = TEST_CONFIG.keep_connection_alive();

    let mut http_buffer = [0; 2048];

    let server = Server::new_tokio(&app, &config, &mut http_buffer).serve(server_socket);

    client_socket
        .send(format!(
            "POST / HTTP/1.1\r\nContent-Length: {}\r\n\r\nGET / HTTP/1.1\r\n\r\n",
            usize::MAX
        ))
        .unwrap();

    drop(client_socket.tx);

    assert_eq!(server.await.unwrap().handled_requests_count, 1);

    let response_bytes = client_socket.rx.read_all().await;

    let mut headers = [httparse::EMPTY_HEADER; 4];

    let mut response = httparse::Response::new(&mut headers);

    response.parse(&response_bytes).unwrap().unwrap();

    assert_eq!(response.code, Some(413));
}

#[tokio::test]
#[ntest::timeout(1000)]
/// Test that a request is rejected if the length of its body is unclear, as otherwise its body might be mistaken for another request.
async fn invalid_content_length() {
    let app = Router::new().route("/", routing::get(async || "Hello World"));

    let config = TEST_CONFIG.keep_connection_alive();

    let run_test = async |headers: &str| {
        let (mut client_socket, server_socket) = TestSocket::pipe_pair();

        let mut http_buffer = [0; 2048];

        let server = Server::new_tokio(&app, &config, &mut http_buffer).serve(server_socket);

        client_socket
            .send(format!(
                "GET / HTTP/1.1\r\n{headers}\r\n\r\nGET / HTTP/1.1\r\n\r\n"
            ))
            .unwrap();

        drop(client_socket.tx);

        let result = server.await.map(|info| info.handled_requests_count);

        (result, client_socket.rx.read_all().await)
    };

    let too_large = format!("Content-Length: {}0", usize::MAX);

    for headers in [
        "Content-Length:",
        "Content-Length: junk",
        "Content-Length: -1",
        "Content-Length: +1",
        "Content-Length: 1 1",
        "Content-Length: 1, 1",
        "Content-Length: \u{e9}",
        "Content-Length: 0\r\nContent-Length: 18",
        "Content-Length: 18\r\ncontent-length: junk",
        "Transfer-Encoding: chunked",
        "transfer-encoding: identity",
        "Content-Length: 18\r\nTransfer-Encoding: chunked",
        "Transfer-Encoding: chunked\r\nContent-Length: 0",
        &too_large,
    ] {
        let (result, response) = run_test(headers).await;

        assert!(matches!(result, Err(Error::BadRequest)), "{headers:?}");
        assert!(response.starts_with(b"HTTP/1.1 400 "), "{headers:?}");
    }

    for (headers, expected_requests_count) in [
        ("Host: localhost", 2),
        ("Content-Length: 0", 2),
        ("Content-Length:18 ", 1),
        ("Content-Length: 018", 1),
        ("Content-Length: 18\r\ncontent-length: 18", 1),
    ] {
        let (result, _) = run_test(headers).await;

        assert_eq!(result.unwrap(), expected_requests_count, "{headers:?}");
    }
}

#[tokio::test]
async fn from_request_macros() {
    use response::IntoResponse;

    const TEST_HEADER_NAME: &str = "test";
    const TEST_HEADER_VALUE: &str = "Test Header";

    const BODY_VALUE: &str = "Test Body";

    struct TestHeader<'r>(&'r str);

    impl<'r, State> crate::extract::FromRequestParts<'r, State> for TestHeader<'r> {
        type Rejection = core::convert::Infallible;

        async fn from_request_parts(
            _state: &'r State,
            request_parts: &request::RequestParts<'r>,
        ) -> Result<Self, Self::Rejection> {
            // `expect` and `unwrap` are allowed as it's a test

            Ok(Self(
                request_parts
                    .headers()
                    .get(TEST_HEADER_NAME)
                    .expect("Header Missing")
                    .as_str()
                    .unwrap(),
            ))
        }
    }

    struct BorrowingService;

    impl crate::routing::RequestHandlerService<()> for BorrowingService {
        async fn call_request_handler_service<
            R: Read,
            W: response::ResponseWriter<Error = R::Error>,
        >(
            &self,
            state: &(),
            (): (),
            mut request: request::Request<'_, R>,
            response_writer: W,
        ) -> Result<ResponseSent, W::Error> {
            let TestHeader(header) =
                crate::from_request_parts!(state, request, response_writer, TestHeader);
            let body = crate::from_request!(state, request, response_writer, &str);

            assert_eq!(header, TEST_HEADER_VALUE);
            assert_eq!(body, BODY_VALUE);

            ().write_to(request.body_connection.finalize().await?, response_writer)
                .await
        }
    }

    let app = Router::new().route("/", crate::routing::get_service(BorrowingService));

    let (parts, _) = run_single_request_test(
        &app,
        hyper::Request::get("/")
            .header(TEST_HEADER_NAME, TEST_HEADER_VALUE)
            .body(BODY_VALUE.into())
            .unwrap(),
    )
    .await;

    assert_eq!(parts.status, StatusCode::OK);
}

#[tokio::test]
async fn not_reading_the_entire_request_body_closes_the_connection() {
    let (mut client_socket, server_socket) = TestSocket::pipe_pair();

    let app = Router::new().route("/", crate::routing::post(|| async {}));
    let mut http_buffer = [0; 1024];

    let mut server_task = std::pin::pin!(
        crate::Server::new_tokio(&app, &TEST_CONFIG, &mut http_buffer).serve(server_socket)
    );

    client_socket
        .send("POST / HTTP/1.1\r\nContent-Length: 1024\r\n\r\nINCOMPLETE_DATA")
        .unwrap();

    tokio::time::pause();

    assert!(server_task.as_mut().now_or_never().is_none());

    tokio::time::advance(std::time::Duration::from_secs(
        TEST_CONFIG.timeouts.read_request.as_secs() + 1,
    ))
    .await;

    assert_eq!(
        server_task
            .as_mut()
            .now_or_never()
            .unwrap()
            .unwrap()
            .handled_requests_count,
        1
    );

    let response_bytes = client_socket.rx.read_all().now_or_never().unwrap();

    let mut headers = [httparse::EMPTY_HEADER; 4];

    let mut response = httparse::Response::new(&mut headers);

    response.parse(&response_bytes).unwrap().unwrap();

    assert_eq!(response.code, Some(200));
}

#[tokio::test]
async fn rudy_protection() {
    let (mut client_socket, server_socket) = TestSocket::pipe_pair();

    let app = Router::new().route(
        "/",
        crate::routing::post(|_body: Vec<u8>| async move {
            fn fail() {
                panic!("Request Handler mustn't be called");
            }

            fail();
        }),
    );
    let timer = crate::time::TokioTimer;
    let mut http_buffer = [0; 1024];

    let mut server_task = std::pin::pin!(crate::serve_and_shutdown(
        &app,
        &timer,
        &TEST_CONFIG,
        &mut http_buffer,
        server_socket,
        core::future::pending::<((), crate::time::Duration)>(),
    ));

    client_socket
        .send("POST / HTTP/1.1\r\nContent-Length: 1024\r\n\r\nINCOMPLETE_DATA")
        .unwrap();

    tokio::time::pause();

    assert!(server_task.as_mut().now_or_never().is_none());

    tokio::time::advance(std::time::Duration::from_secs(1000)).await;

    assert_eq!(
        server_task
            .as_mut()
            .now_or_never()
            .unwrap()
            .unwrap()
            .handled_requests_count,
        1
    );

    let response_bytes = client_socket.rx.read_all().now_or_never().unwrap();

    let mut headers = [httparse::EMPTY_HEADER; 4];

    let mut response = httparse::Response::new(&mut headers);

    let response_body_start = response.parse(&response_bytes).unwrap().unwrap();

    let response_code = response.code.unwrap();

    assert!(
        response_code >= 400,
        "Invalid response code: {response_code}"
    );

    let expected_response_body =
        crate::request::ReadAllBodyError::IO(crate::io::ErrorKind::TimedOut).to_string();

    assert_eq!(
        response_bytes[response_body_start..].trim_ascii(),
        expected_response_body.as_bytes()
    );
}

#[tokio::test]
async fn ignoring_rudy_protection() {
    struct IgnoringRudyProtection;

    impl crate::routing::RequestHandlerService for IgnoringRudyProtection {
        async fn call_request_handler_service<
            R: Read,
            W: response::ResponseWriter<Error = R::Error>,
        >(
            &self,
            (): &(),
            (): (),
            mut request: request::Request<'_, R>,
            response_writer: W,
        ) -> Result<ResponseSent, W::Error> {
            use crate::response::IntoResponse;

            let mut request_reader = request
                .body_connection
                .body()
                .reader()
                .with_different_timeout_signal(std::future::pending::<()>());

            while request_reader.read(&mut [0; 1024]).await.unwrap() > 0 {}

            ().write_to(request.body_connection.finalize().await?, response_writer)
                .await
        }
    }

    let (mut client_socket, server_socket) = TestSocket::pipe_pair();

    let app = Router::new().route("/", crate::routing::post_service(IgnoringRudyProtection));
    let timer = crate::time::TokioTimer;
    let mut http_buffer = [0; 1024];

    let mut server_task = std::pin::pin!(crate::serve_and_shutdown(
        &app,
        &timer,
        &TEST_CONFIG,
        &mut http_buffer,
        server_socket,
        core::future::pending::<((), crate::time::Duration)>(),
    ));

    client_socket
        .send("POST / HTTP/1.1\r\nContent-Length: 1024\r\n\r\nINCOMPLETE_DATA")
        .unwrap();

    tokio::time::pause();

    assert!(server_task.as_mut().now_or_never().is_none());

    tokio::time::advance(std::time::Duration::from_secs(1000)).await;

    assert!(server_task.as_mut().now_or_never().is_none());

    client_socket.send([0; 1024]).unwrap();

    drop(client_socket.tx);

    assert_eq!(
        server_task
            .as_mut()
            .now_or_never()
            .unwrap()
            .unwrap()
            .handled_requests_count,
        1
    );

    let response_bytes = client_socket.rx.read_all().now_or_never().unwrap();

    let mut headers = [httparse::EMPTY_HEADER; 4];

    let mut response = httparse::Response::new(&mut headers);

    response.parse(&response_bytes).unwrap().unwrap();

    assert_eq!(response.code, Some(200));
}
