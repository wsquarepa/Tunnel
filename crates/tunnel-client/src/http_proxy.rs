use futures::StreamExt;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use std::sync::OnceLock;
use std::time::Instant;
use tokio::sync::mpsc;
use tunnel_protocol::{body_chunks, Frame, StreamErrKind};

use crate::conn::Outbound;

fn http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(reqwest::Client::new)
}

pub async fn handle(
    stream: u32,
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    mut body_rx: mpsc::UnboundedReceiver<Frame>,
    addr: String,
    out: Outbound,
) {
    let started = Instant::now();
    tracing::debug!(method = %method, path = %path, addr = %addr, "stream open");

    // Collect the request body (buffered for now; streaming uploads are a future upgrade).
    let mut body: Vec<u8> = Vec::new();
    while let Some(frame) = body_rx.recv().await {
        match frame {
            Frame::ReqBody { data, .. } => body.extend_from_slice(&data),
            Frame::ReqEnd { .. } => break,
            Frame::Abort { .. } => {
                tracing::debug!("aborted by edge");
                return;
            }
            _ => {}
        }
    }
    let bytes_in = body.len();

    if !path.starts_with('/') {
        tracing::debug!(path = %path, "invalid path");
        let _ = out.send(Frame::StreamErr {
            stream,
            kind: StreamErrKind::LocalError,
            msg: "invalid path".into(),
        });
        return;
    }

    let url = format!("http://{addr}{path}");
    let mut header_map = HeaderMap::new();
    for (k, v) in &headers {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            header_map.insert(name, val);
        }
    }
    let method = reqwest::Method::from_bytes(method.as_bytes()).unwrap_or(reqwest::Method::GET);

    let resp = match http_client()
        .request(method, &url)
        .headers(header_map)
        .body(body)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::debug!(
                addr = %addr,
                error = %e,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "local request failed"
            );
            let _ = out.send(Frame::StreamErr {
                stream,
                kind: if e.is_connect() {
                    StreamErrKind::DialFailed
                } else {
                    StreamErrKind::LocalError
                },
                msg: e.to_string(),
            });
            return;
        }
    };

    let status = resp.status().as_u16();
    let resp_headers: Vec<(String, String)> = resp
        .headers()
        .iter()
        .filter_map(|(k, v)| v.to_str().ok().map(|s| (k.to_string(), s.to_string())))
        .collect();
    tracing::debug!(
        status,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "response head"
    );
    tracing::trace!(headers = ?resp_headers, "response headers");
    let _ = out.send(Frame::RespHead {
        stream,
        status,
        headers: resp_headers,
    });

    // Stream the response body so SSE / chunked responses flush incrementally.
    let mut byte_stream = resp.bytes_stream();
    let mut bytes_out: usize = 0;
    while let Some(chunk) = byte_stream.next().await {
        match chunk {
            Ok(bytes) => {
                bytes_out += bytes.len();
                for piece in body_chunks(&bytes) {
                    if out
                        .send(Frame::RespBody {
                            stream,
                            data: piece.to_vec(),
                        })
                        .is_err()
                    {
                        return;
                    }
                }
            }
            Err(e) => {
                tracing::debug!(error = %e, bytes_out, "local body stream failed");
                let _ = out.send(Frame::StreamErr {
                    stream,
                    kind: StreamErrKind::LocalError,
                    msg: e.to_string(),
                });
                return;
            }
        }
    }
    let _ = out.send(Frame::RespEnd { stream });
    tracing::debug!(
        bytes_in,
        bytes_out,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "stream end"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    async fn failure_kind(addr: String) -> StreamErrKind {
        let (body_tx, body_rx) = mpsc::unbounded_channel();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel();
        body_tx.send(Frame::ReqEnd { stream: 1 }).unwrap();
        handle(1, "POST".into(), "/".into(), vec![], body_rx, addr, out_tx).await;
        match out_rx.recv().await {
            Some(Frame::StreamErr { kind, .. }) => kind,
            other => panic!("expected StreamErr, got {other:?}"),
        }
    }

    /// The edge replays a request on `DialFailed`, so a target that may have
    /// already acted on it must never be reported that way.
    #[tokio::test]
    async fn only_a_failed_connect_is_reported_as_dial_failed() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let accept_then_hang_up = tokio::spawn(async move {
            drop(listener.accept().await.unwrap());
        });
        assert_eq!(failure_kind(addr.clone()).await, StreamErrKind::LocalError);
        accept_then_hang_up.await.unwrap();

        assert_eq!(failure_kind(addr).await, StreamErrKind::DialFailed);
    }
}
