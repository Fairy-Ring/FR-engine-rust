use crate::socket::handshake;
use crate::{ConnectionGuard, LoginDevice, ServerIO, Socket};
use rs_pack::cache::CacheStore;
use rs_protocol::network::game::MAX_PACKET_SIZE;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};
use tokio_tungstenite::accept_hdr_async_with_config;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tracing::{debug, warn};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_HEAD: usize = 8 * 1024;
const PEEK_RETRY: Duration = Duration::from_millis(5);
const SECURITY_HEADERS: &str =
    "X-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\n";
const ISOLATION_HEADERS: &str =
    "Cross-Origin-Opener-Policy: same-origin\r\nCross-Origin-Embedder-Policy: require-corp\r\n";

#[derive(Clone)]
pub(crate) enum Body {
    Empty,
    Owned(Vec<u8>),
    Shared(Arc<[u8]>),
}

impl Body {
    pub(crate) fn as_bytes(&self) -> &[u8] {
        match self {
            Body::Empty => &[],
            Body::Owned(bytes) => bytes,
            Body::Shared(bytes) => bytes,
        }
    }

    fn len(&self) -> usize {
        self.as_bytes().len()
    }
}

#[allow(clippy::field_reassign_with_default)]
fn ws_config() -> WebSocketConfig {
    let mut config = WebSocketConfig::default();
    config.read_buffer_size = 4 * 1024;
    config.max_message_size = Some(MAX_PACKET_SIZE);
    config.max_frame_size = Some(MAX_PACKET_SIZE);
    config
}

#[allow(clippy::too_many_arguments)]
pub async fn serve(
    host: String,
    port: u16,
    public_dir: PathBuf,
    server_state: ServerIO,
    guard: ConnectionGuard,
    http_guard: ConnectionGuard,
    real_ip_header: Option<Arc<str>>,
    site_origin: Option<Arc<str>>,
) {
    let listener = match TcpListener::bind((host.as_str(), port)).await {
        Ok(listener) => listener,
        Err(e) => {
            warn!("Failed to bind HTTP server on {port}: {e}");
            return;
        }
    };
    debug!("HTTP server bound on {host}:{port}");

    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(conn) => conn,
            Err(e) => {
                warn!("HTTP accept error: {e}");
                sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let server_state = server_state.clone();
        let guard = guard.clone();
        let http_guard = http_guard.clone();
        let public_dir = public_dir.clone();
        let real_ip_header = real_ip_header.clone();
        let site_origin = site_origin.clone();
        tokio::spawn(async move {
            handle_connection(
                stream,
                peer,
                public_dir,
                server_state,
                guard,
                http_guard,
                real_ip_header,
                site_origin,
            )
            .await;
        });
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_connection(
    mut stream: TcpStream,
    peer: SocketAddr,
    public_dir: PathBuf,
    server_state: ServerIO,
    guard: ConnectionGuard,
    http_guard: ConnectionGuard,
    real_ip_header: Option<Arc<str>>,
    site_origin: Option<Arc<str>>,
) {
    stream.set_nodelay(true).ok();
    let mut buf = vec![0; MAX_HEAD];
    let n = match timeout(HANDSHAKE_TIMEOUT, peek_head(&stream, &mut buf)).await {
        Ok(Ok(0)) => return,
        Ok(Ok(n)) => n,
        Ok(Err(e)) => {
            debug!("peek error: {e}");
            return;
        }
        Err(_) => return,
    };
    if !head_ends(&buf[..n]) {
        let _ = stream
            .write_all(b"HTTP/1.1 431 Request Header Fields Too Large\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
            .await;
        return;
    }

    let head_len = buf[..n]
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map_or(n, |position| position + 4);
    let raw = String::from_utf8_lossy(&buf[..head_len]).into_owned();
    let addr = client_addr(&raw, real_ip_header.as_deref(), peer);
    let Some(_permit) = http_guard.try_acquire(addr.ip()) else {
        debug!("HTTP {addr} connection limit reached");
        return;
    };

    if raw.to_ascii_lowercase().contains("upgrade: websocket") {
        drop(buf);
        let upgrade = accept_hdr_async_with_config(
            stream,
            |req: &Request, mut res: Response| {
                if !same_origin(req) {
                    let mut refused = ErrorResponse::new(None);
                    *refused.status_mut() = StatusCode::FORBIDDEN;
                    return Err(refused);
                }
                if let Some(protocol) = req.headers().get("Sec-WebSocket-Protocol") {
                    res.headers_mut()
                        .insert("Sec-WebSocket-Protocol", protocol.clone());
                }
                Ok(res)
            },
            Some(ws_config()),
        );
        match timeout(HANDSHAKE_TIMEOUT, upgrade).await {
            Ok(Ok(ws)) => {
                let mut connection = Socket::from_ws(ws, addr, server_state, guard, http_guard);
                connection.device = login_device(&raw);
                if let Err(e) = handshake(connection).await {
                    debug!("Connection {addr} closed: {e}");
                }
            }
            Ok(Err(e)) => debug!("WebSocket handshake failed: {e}"),
            Err(_) => debug!("WebSocket handshake timed out for {addr}"),
        }
        return;
    }

    match timeout(HANDSHAKE_TIMEOUT, stream.read_exact(&mut buf[..head_len])).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => {
            debug!("HTTP head read error: {e}");
            return;
        }
        Err(_) => {
            debug!("HTTP head read timed out for {addr}");
            return;
        }
    }
    drop(buf);
    let mut request = raw;
    loop {
        let first_line = request.lines().next().unwrap_or("");
        let mut parts = first_line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let target = parts.next().unwrap_or("/");
        let (path, query) = target
            .split_once('?')
            .map_or((target, ""), |(path, query)| (path, query));
        if method != "GET" {
            let _ = stream
                .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
                .await;
            break;
        }

        let (status, headers, body) = route(
            path,
            query,
            &public_dir,
            &server_state,
            site_origin.as_deref(),
        )
        .await;
        let close = request.to_ascii_lowercase().contains("connection: close");
        let header = format!(
            "HTTP/1.1 {status}\r\nConnection: {}\r\n{SECURITY_HEADERS}{ISOLATION_HEADERS}{headers}\r\n",
            if close { "close" } else { "keep-alive" }
        );
        let write = async {
            stream.write_all(header.as_bytes()).await?;
            if !body.as_bytes().is_empty() {
                stream.write_all(body.as_bytes()).await?;
            }
            stream.flush().await
        };
        if !matches!(timeout(WRITE_TIMEOUT, write).await, Ok(Ok(()))) {
            break;
        }
        if close {
            break;
        }

        let mut buf = [0; 1024];
        match timeout(Duration::from_secs(30), stream.read(&mut buf)).await {
            Ok(Ok(0)) | Err(_) | Ok(Err(_)) => break,
            Ok(Ok(n)) => request = String::from_utf8_lossy(&buf[..n]).into_owned(),
        }
    }
}

async fn route(
    path: &str,
    _query: &str,
    public_dir: &Path,
    state: &ServerIO,
    _site_origin: Option<&str>,
) -> (&'static str, String, Body) {
    if path == "/" || path == "/rs2.cgi" {
        if let Some(body) = serve_file(public_dir, "377/client.html").await {
            return html(body);
        }
        let body = Body::Owned(
            "<!doctype html><title>Fairy Ring 377</title><h1>Fairy Ring revision 377</h1>"
                .as_bytes()
                .to_vec(),
        );
        return html(body);
    }

    if matches_cache(path) {
        return match state.cache.read(|cache| read_cache(path, cache)) {
            Some(body) => {
                let len = body.len();
                (
                    "200 OK",
                    format!("Content-Type: application/octet-stream\r\nContent-Length: {len}\r\n"),
                    body,
                )
            }
            None => not_found(),
        };
    }

    if let Some(body) = serve_file(public_dir, path.trim_start_matches('/')).await {
        let kind = content_type(path);
        let len = body.len();
        return (
            "200 OK",
            format!("Content-Type: {kind}\r\nContent-Length: {len}\r\n"),
            body,
        );
    }
    not_found()
}

fn html(body: Body) -> (&'static str, String, Body) {
    let len = body.len();
    (
        "200 OK",
        format!(
            "Content-Type: text/html; charset=UTF-8\r\nCache-Control: no-cache\r\nContent-Length: {len}\r\n"
        ),
        body,
    )
}

fn content_type(path: &str) -> &'static str {
    if path.ends_with(".html") {
        "text/html; charset=UTF-8"
    } else if path.ends_with(".js") {
        "application/javascript"
    } else if path.ends_with(".css") {
        "text/css"
    } else if path.ends_with(".json") {
        "application/json"
    } else if path.ends_with(".png") {
        "image/png"
    } else if path.ends_with(".jpg") || path.ends_with(".jpeg") {
        "image/jpeg"
    } else if path.ends_with(".wasm") {
        "application/wasm"
    } else {
        "application/octet-stream"
    }
}

fn public_path(public_dir: &Path, relative: &str) -> Option<PathBuf> {
    let relative = relative.trim_start_matches('/');
    if relative.is_empty()
        || relative.contains('\\')
        || relative.split('/').any(|part| part == ".." || part == ".")
    {
        return None;
    }
    Some(public_dir.join(relative))
}

async fn serve_file(public_dir: &Path, relative: &str) -> Option<Body> {
    let path = public_path(public_dir, relative)?;
    fs::read(path).await.ok().map(Body::Owned)
}

#[cfg(before_530)]
fn matches_cache(path: &str) -> bool {
    [
        "/crc",
        "/title",
        "/config",
        "/interface",
        "/media",
        "/models",
        "/textures",
        "/wordenc",
        "/sounds",
        "/worldmap.jag",
        "/versionlist",
    ]
    .iter()
    .any(|prefix| path.starts_with(prefix))
}

#[cfg(before_530)]
pub(crate) fn read_cache(path: &str, cache: &CacheStore) -> Option<Body> {
    if path.starts_with("/crc") {
        return Some(Body::Shared(Arc::clone(&cache.crctable_bytes)));
    }
    let key = match path {
        p if p.starts_with("/title") => "title",
        p if p.starts_with("/config") => "config",
        p if p.starts_with("/interface") => "interface",
        p if p.starts_with("/media") => "media",
        p if p.starts_with("/models") => "models",
        p if p.starts_with("/versionlist") => "versionlist",
        p if p.starts_with("/textures") => "textures",
        p if p.starts_with("/wordenc") => "wordenc",
        p if p.starts_with("/sounds") => "sounds",
        p if p.starts_with("/worldmap.jag") => "worldmap",
        _ => return None,
    };
    let suffix = &path[1 + key.len()..];
    if let Ok(crc) = suffix.parse::<i32>()
        && cache.crcs.get(key).is_some_and(|&expected| expected != crc)
    {
        return None;
    }
    cache.jags.get(key).map(|arc| Body::Shared(Arc::clone(arc)))
}

#[cfg(not(before_530))]
fn matches_cache(_path: &str) -> bool {
    false
}

#[cfg(not(before_530))]
pub(crate) fn read_cache(_path: &str, _cache: &CacheStore) -> Option<Body> {
    None
}

fn not_found() -> (&'static str, String, Body) {
    ("404 Not Found", "Content-Length: 0\r\n".into(), Body::Empty)
}

fn same_origin(req: &Request) -> bool {
    let header = |name| req.headers().get(name).and_then(|v| v.to_str().ok());
    let Some(origin) = header("Origin") else {
        return true;
    };
    let authority = origin.split_once("://").map_or(origin, |(_, rest)| rest);
    header("Host").is_some_and(|host| authority.eq_ignore_ascii_case(host))
}

fn client_addr(head: &str, real_ip_header: Option<&str>, peer: SocketAddr) -> SocketAddr {
    let Some(name) = real_ip_header else {
        return peer;
    };
    let value = head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim()
            .eq_ignore_ascii_case(name)
            .then_some(value.trim())
    });
    value
        .and_then(|value| value.parse::<IpAddr>().ok())
        .map_or(peer, |ip| SocketAddr::new(ip, peer.port()))
}

fn login_device(head: &str) -> LoginDevice {
    let user_agent = header_value(head, "User-Agent").map(|ua| {
        ua.chars()
            .filter(|c| c.is_ascii_graphic() || *c == ' ')
            .take(300)
            .collect()
    });
    LoginDevice {
        web: true,
        user_agent,
        ..LoginDevice::default()
    }
}

fn header_value<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim()
            .eq_ignore_ascii_case(name)
            .then_some(value.trim())
    })
}

async fn peek_head(stream: &TcpStream, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        let n = stream.peek(buf).await?;
        if n == 0 || head_ends(&buf[..n]) || n == buf.len() {
            return Ok(n);
        }
        sleep(PEEK_RETRY).await;
    }
}

fn head_ends(bytes: &[u8]) -> bool {
    bytes.windows(4).any(|window| window == b"\r\n\r\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_routes_cover_classic_archives() {
        for path in [
            "/crc",
            "/title0",
            "/config1",
            "/interface2",
            "/media3",
            "/versionlist4",
            "/textures5",
            "/wordenc6",
            "/sounds7",
            "/worldmap.jag",
        ] {
            assert!(matches_cache(path), "{path}");
        }
        assert!(!matches_cache("/nope"));
    }

    #[test]
    fn public_paths_cannot_escape() {
        let base = Path::new("/srv/public");
        assert!(public_path(base, "../secret").is_none());
        assert!(public_path(base, "/377/client.html").is_some());
        assert!(public_path(base, "a\\b").is_none());
    }
}
