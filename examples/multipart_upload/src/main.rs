use std::time::Duration;

use nostd_multipart::{MultipartReaderAsync, Parser, ReadError};
use picoserve::{io::Read, response::IntoResponse, routing::get_service};

/// Reads the form and hashes the part named "file", without buffering it.
/// Returns the size of the file, or `None` if the form has no such part.
async fn hash_file<R: Read>(
    content_type: &[u8],
    body: R,
    hasher: &mut sha2::Sha256,
) -> Result<Option<usize>, ReadError<R::Error>> {
    use sha2::Digest;

    // The boundary between the parts is a parameter of the Content-Type header.
    let parser: Parser<'_, 256, 8> = Parser::from_content_type(content_type)?;

    // Only this 1 KiB buffer is used, whatever the size of the file.
    let mut form = MultipartReaderAsync::<_, 1024, 256, 8>::new(body, parser);

    let mut file_size = None;

    while let Some(part) = form.next_part().await? {
        if part.name().is_some_and(|name| name == "file") {
            let mut size = 0;

            while let Some(chunk) = form.next_chunk().await? {
                hasher.update(chunk);
                size += chunk.len();
            }

            file_size = Some(size);
        }
    }

    Ok(file_size)
}

struct UploadFile;

impl picoserve::routing::RequestHandlerService<()> for UploadFile {
    async fn call_request_handler_service<
        R: Read,
        W: picoserve::response::ResponseWriter<Error = R::Error>,
    >(
        &self,
        (): &(),
        (): (),
        mut request: picoserve::request::Request<'_, R>,
        response_writer: W,
    ) -> Result<picoserve::ResponseSent, W::Error> {
        use sha2::Digest;

        let content_type = request
            .parts
            .headers()
            .get("content-type")
            .map_or(&b""[..], |value| value.as_raw());

        let reader = request
            .body_connection
            .body()
            .reader()
            // If you use the embassy feature, using `with_different_timeout` is preferable.
            .with_different_timeout_signal(Box::pin(tokio::time::sleep(Duration::from_secs(60))));

        let mut hasher = sha2::Sha256::new();

        let file_size = hash_file(content_type, reader, &mut hasher).await;

        let connection = request.body_connection.finalize().await?;

        match file_size {
            Ok(Some(file_size)) => {
                let hash = hasher.finalize();

                log::info!("Received {file_size} bytes");

                format_args!("{file_size} bytes, SHA2 hash: {hash:x}\r\n")
                    .write_to(connection, response_writer)
                    .await
            }
            Ok(None) => {
                (
                    picoserve::response::StatusCode::BAD_REQUEST,
                    "The form has no part named \"file\"\r\n",
                )
                    .write_to(connection, response_writer)
                    .await
            }
            Err(ReadError::Io(error)) => Err(error),
            Err(error) => {
                log::info!("Bad upload: {error:?}");

                (
                    picoserve::response::StatusCode::BAD_REQUEST,
                    "Expected a multipart/form-data body\r\n",
                )
                    .write_to(connection, response_writer)
                    .await
            }
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    pretty_env_logger::init();

    let port = 8000;

    let app = std::rc::Rc::new(
        picoserve::Router::new().route(
            "/",
            get_service(picoserve::response::File::html(include_str!("index.html")))
                .post_service(UploadFile),
        ),
    );

    let socket = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await?;

    log::info!("http://localhost:{port}/");

    tokio::task::LocalSet::new()
        .run_until(async {
            loop {
                let (stream, remote_address) = socket.accept().await?;

                log::info!("Connection from {remote_address}");

                let app = app.clone();

                tokio::task::spawn_local(async move {
                    static CONFIG: picoserve::Config =
                        picoserve::Config::const_default().keep_connection_alive();

                    match picoserve::Server::new_tokio(&app, &CONFIG, &mut [0; 2048])
                        .serve(stream)
                        .await
                    {
                        Ok(picoserve::DisconnectionInfo {
                            handled_requests_count,
                            ..
                        }) => log::info!(
                            "{handled_requests_count} requests handled from {remote_address}",
                        ),
                        Err(error) => {
                            log::error!("Error handling requests from {remote_address}: {error}")
                        }
                    }
                });
            }
        })
        .await
}
