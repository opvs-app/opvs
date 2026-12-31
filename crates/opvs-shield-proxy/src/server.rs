use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use http::header::HOST;
use http::{Method, Request, Response, StatusCode};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::body::{empty_body, ProxyBody};
use crate::ca::normalize_host;
use crate::interceptor::SyntheticResponse;
use crate::mitm::{handle_http_request, handle_mitm_tunnel, split_authority, MitmContext};
use crate::passthrough::PassthroughPolicy;

const GRACEFUL_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Clone)]
pub(crate) struct ServerState {
    pub mitm: MitmContext,
    pub passthrough: Arc<PassthroughPolicy>,
    pub proxy_port: u16,
}

pub(crate) struct RunningServer {
    pub local_addr: SocketAddr,
    pub shutdown_tx: watch::Sender<bool>,
    pub join_handle: JoinHandle<()>,
}

/// Поднимает локальный HTTP/HTTPS прокси-сервер на `bind_addr` (обычно `127.0.0.1:0`).
pub(crate) async fn spawn_proxy_server(
    bind_addr: SocketAddr,
    mut state: ServerState,
) -> Result<RunningServer> {
    let listener = TcpListener::bind(bind_addr)
        .await
        .with_context(|| format!("не удалось открыть локальный порт прокси на {bind_addr}"))?;
    let local_addr = listener
        .local_addr()
        .context("не удалось получить local_addr слушателя прокси")?;
    state.proxy_port = local_addr.port();

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

    info!(addr = %local_addr, "opvs-shield-proxy listening");

    let join_handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                accept_res = listener.accept() => {
                    match accept_res {
                        Ok((stream, peer_addr)) => {
                            let _ = stream.set_nodelay(true);
                            let conn_state = state.clone();
                            let conn_shutdown = shutdown_rx.clone();
                            tokio::spawn(async move {
                                serve_client_connection(stream, peer_addr, conn_state, conn_shutdown).await;
                            });
                        }
                        Err(err) => {
                            warn!("opvs-shield-proxy: accept error: {err}");
                            tokio::time::sleep(Duration::from_millis(25)).await;
                        }
                    }
                }
                _ = wait_for_shutdown(&mut shutdown_rx) => {
                    break;
                }
            }
        }
        debug!(addr = %local_addr, "opvs-shield-proxy accept loop stopped");
    });

    Ok(RunningServer {
        local_addr,
        shutdown_tx,
        join_handle,
    })
}

async fn serve_client_connection(
    stream: TcpStream,
    peer_addr: SocketAddr,
    state: ServerState,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let svc_state = state.clone();
    let svc_shutdown = shutdown_rx.clone();

    let service = service_fn(move |req: Request<Incoming>| {
        let req_state = svc_state.clone();
        let req_shutdown = svc_shutdown.clone();
        async move {
            let resp = dispatch_proxy_request(req, req_state, req_shutdown).await;
            Ok::<_, Infallible>(resp)
        }
    });

    let mut conn = pin!(http1::Builder::new()
        .preserve_header_case(true)
        .title_case_headers(true)
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades());

    tokio::select! {
        res = conn.as_mut() => {
            if let Err(err) = res {
                debug!(peer = %peer_addr, "opvs-shield-proxy: client connection closed: {err}");
            }
        }
        _ = wait_for_shutdown(&mut shutdown_rx) => {
            conn.as_mut().graceful_shutdown();
            let _ = tokio::time::timeout(GRACEFUL_DRAIN_TIMEOUT, conn).await;
        }
    }
}

async fn dispatch_proxy_request(
    req: Request<Incoming>,
    state: ServerState,
    shutdown_rx: watch::Receiver<bool>,
) -> Response<ProxyBody> {
    if req.method() == Method::CONNECT {
        return handle_connect_request(req, state, shutdown_rx).await;
    }

    let Some((host, port)) = extract_plain_http_target(&req) else {
        return SyntheticResponse::new(
            StatusCode::BAD_REQUEST,
            "text/plain; charset=utf-8",
            "Missing or invalid target host",
        )
        .into_http_response(None);
    };

    if is_self_loop(&host, port, state.proxy_port) {
        return SyntheticResponse::new(
            StatusCode::BAD_REQUEST,
            "text/plain; charset=utf-8",
            "Proxy self-loop rejected",
        )
        .into_http_response(None);
    }

    handle_http_request(
        req,
        &host,
        port,
        false,
        state.proxy_port,
        &state.mitm,
        shutdown_rx,
    )
    .await
}

async fn handle_connect_request(
    req: Request<Incoming>,
    state: ServerState,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Response<ProxyBody> {
    let Some((host, port)) = extract_connect_target(&req) else {
        return SyntheticResponse::new(
            StatusCode::BAD_REQUEST,
            "text/plain; charset=utf-8",
            "Invalid CONNECT authority",
        )
        .into_http_response(None);
    };

    if is_self_loop(&host, port, state.proxy_port) {
        return SyntheticResponse::new(
            StatusCode::BAD_REQUEST,
            "text/plain; charset=utf-8",
            "Proxy CONNECT self-loop rejected",
        )
        .into_http_response(None);
    }

    if let Some(reason) = state.passthrough.decide(&host) {
        // Для SNI-passthrough подключаемся к upstream ДО `200 OK`, чтобы клиент сразу получил 502 при недоступности.
        let mut upstream_tcp = match state.mitm.upstream.connect_tcp(&host, port).await {
            Ok(tcp) => tcp,
            Err(err) => {
                state.mitm.stats.record_upstream_error();
                debug!(
                    host = %host,
                    port,
                    reason = ?reason,
                    error = %err,
                    "opvs-shield-proxy: passthrough upstream connect failed"
                );
                return SyntheticResponse::new(
                    StatusCode::BAD_GATEWAY,
                    "text/plain; charset=utf-8",
                    format!("Upstream tunnel failed: {err}"),
                )
                .into_http_response(None);
            }
        };

        state.mitm.stats.record_connect_passthrough();
        debug!(host = %host, port, reason = ?reason, "opvs-shield-proxy: CONNECT passthrough");

        let on_upgrade = hyper::upgrade::on(req);
        tokio::spawn(async move {
            match on_upgrade.await {
                Ok(upgraded) => {
                    let mut client_io = TokioIo::new(upgraded);
                    tokio::select! {
                        res = tokio::io::copy_bidirectional(&mut client_io, &mut upstream_tcp) => {
                            let _ = res;
                        }
                        _ = wait_for_shutdown(&mut shutdown_rx) => {}
                    }
                }
                Err(err) => {
                    debug!(host = %host, "opvs-shield-proxy: passthrough upgrade error: {err}");
                }
            }
        });

        return connect_established_response();
    }

    // MITM-режим: отдаём `200 OK` сразу без похода к upstream — заблокированные запросы
    // внутри туннеля вообще не инициируют сетевое соединение к рекламным серверам.
    state.mitm.stats.record_connect_mitm();
    let on_upgrade = hyper::upgrade::on(req);
    let mitm_ctx = state.mitm.clone();
    let proxy_port = state.proxy_port;

    tokio::spawn(async move {
        match on_upgrade.await {
            Ok(upgraded) => {
                let client_io = TokioIo::new(upgraded);
                if let Err(err) = handle_mitm_tunnel(
                    client_io,
                    host.clone(),
                    port,
                    proxy_port,
                    mitm_ctx,
                    shutdown_rx,
                )
                .await
                {
                    debug!(host = %host, "opvs-shield-proxy: MITM tunnel finished with error: {err}");
                }
            }
            Err(err) => {
                debug!(host = %host, "opvs-shield-proxy: MITM upgrade error: {err}");
            }
        }
    });

    connect_established_response()
}

/// Чистый `200 OK` для `CONNECT` без `Content-Length` / `Transfer-Encoding` (RFC 9110 §9.3.6).
fn connect_established_response() -> Response<ProxyBody> {
    let mut resp = Response::new(empty_body());
    *resp.status_mut() = StatusCode::OK;
    resp
}

fn extract_connect_target<B>(req: &Request<B>) -> Option<(String, u16)> {
    let raw = req
        .uri()
        .authority()
        .map(|a| a.as_str())
        .or_else(|| req.headers().get(HOST).and_then(|v| v.to_str().ok()))?;
    let (raw_host, port) = split_authority(raw, 443);
    if port == 0 {
        return None;
    }
    let host = normalize_host(&raw_host)?;
    Some((host, port))
}

fn extract_plain_http_target<B>(req: &Request<B>) -> Option<(String, u16)> {
    let raw = req
        .uri()
        .authority()
        .map(|a| a.as_str())
        .or_else(|| req.headers().get(HOST).and_then(|v| v.to_str().ok()))?;
    let (raw_host, port) = split_authority(raw, 80);
    if port == 0 {
        return None;
    }
    let host = normalize_host(&raw_host)?;
    Some((host, port))
}

pub(crate) fn is_self_loop(host: &str, port: u16, proxy_port: u16) -> bool {
    port == proxy_port
        && (host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost") || host == "::1")
}

async fn wait_for_shutdown(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    let _ = rx.changed().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_connect_target_parses_domain_ipv4_ipv6_and_rejects_port_zero() {
        let req_dom = Request::builder()
            .method(Method::CONNECT)
            .uri("www.youtube.com:443")
            .body(())
            .unwrap();
        assert_eq!(
            extract_connect_target(&req_dom),
            Some(("www.youtube.com".to_string(), 443))
        );

        let req_v6 = Request::builder()
            .method(Method::CONNECT)
            .uri("[::1]:8443")
            .body(())
            .unwrap();
        assert_eq!(
            extract_connect_target(&req_v6),
            Some(("::1".to_string(), 8443))
        );

        let req_zero = Request::builder()
            .method(Method::CONNECT)
            .uri("example.com:0")
            .body(())
            .unwrap();
        assert_eq!(extract_connect_target(&req_zero), None);
    }

    #[test]
    fn extract_plain_http_target_and_self_loop_guard() {
        let req_abs = Request::builder()
            .method(Method::GET)
            .uri("http://v2.plrjs.org:8080/vast.xml")
            .body(())
            .unwrap();
        assert_eq!(
            extract_plain_http_target(&req_abs),
            Some(("v2.plrjs.org".to_string(), 8080))
        );

        let req_rel = Request::builder()
            .method(Method::GET)
            .uri("/test")
            .header(HOST, "example.test")
            .body(())
            .unwrap();
        assert_eq!(
            extract_plain_http_target(&req_rel),
            Some(("example.test".to_string(), 80))
        );

        assert!(is_self_loop("127.0.0.1", 51234, 51234));
        assert!(is_self_loop("localhost", 51234, 51234));
        assert!(is_self_loop("::1", 51234, 51234));
        assert!(!is_self_loop("127.0.0.1", 8080, 51234));
        assert!(!is_self_loop("example.com", 51234, 51234));
    }
}
