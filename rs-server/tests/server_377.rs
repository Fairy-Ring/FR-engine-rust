#![cfg(rev = "377")]

use anyhow::{Context, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use rs_crypto::rsa::{RsaKey, parse_rsa_key_from_pem};
use rs_io::{Packet, packet::RsaFrame};
use rs_pack::cache::CacheStore;
use rs_protocol::{LoginResponse, ondemand::OnDemandResponse};
use std::fs::{self, File};
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{HeaderValue, ORIGIN};
use tokio_tungstenite::{WebSocketStream, connect_async};

const LOOPBACK: Ipv4Addr = Ipv4Addr::LOCALHOST;
const IO_TIMEOUT: Duration = Duration::from_secs(15);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(180);
const LOGIN_SUCCESS: [u8; 3] = [LoginResponse::LoginOk as u8, 0, 1];

static LOGIN_RSA: LazyLock<RsaKey> = LazyLock::new(|| {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../.keys/classic/private.pem");
    let pem = fs::read_to_string(path).expect("revision-377 integration key must be present");
    parse_rsa_key_from_pem(&pem).expect("revision-377 integration key must be valid")
});

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Self> {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("system clock predates the Unix epoch")?
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("rs-server-377-e2e-{}-{nonce}", std::process::id()));
        fs::create_dir(&path).context("create isolated server test directory")?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ServerProcess {
    child: Child,
    log_path: PathBuf,
}

impl ServerProcess {
    fn start(
        scratch: &Path,
        content_dir: &Path,
        pack_dir: &Path,
        key_path: &Path,
        http_port: u16,
        tcp_port: u16,
        jaggrab_port: u16,
    ) -> Result<Self> {
        let log_path = scratch.join("server.log");
        let log = File::create(&log_path).context("create server log")?;
        let host = LOOPBACK.to_string();
        let mut command = Command::new(env!("CARGO_BIN_EXE_rs-server"));
        command
            .current_dir(scratch)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log))
            .env("RUST_LOG", "rs_server=debug")
            .args([
                "--host",
                host.as_str(),
                "--http-port",
                &http_port.to_string(),
                "--tcp-port",
                &tcp_port.to_string(),
                "--jaggrab-port",
                &jaggrab_port.to_string(),
                "--content-dir",
                content_dir.to_str().context("content path is not UTF-8")?,
                "--pack-dir",
                pack_dir.to_str().context("pack path is not UTF-8")?,
                "--public-dir",
                scratch
                    .join("public")
                    .to_str()
                    .context("public path is not UTF-8")?,
                "--private-key",
                key_path.to_str().context("key path is not UTF-8")?,
                "--db-path",
                scratch
                    .join("db.sqlite")
                    .to_str()
                    .context("database path is not UTF-8")?,
                "--save-dir",
                scratch
                    .join("players")
                    .to_str()
                    .context("save path is not UTF-8")?,
                "--verify",
                "false",
                "--pack-cache",
                "true",
                "--production",
                "false",
            ]);
        let child = command.spawn().context("start rs-server")?;
        Ok(Self { child, log_path })
    }

    async fn wait_until_ready(&mut self, http_port: u16, tcp_port: u16) -> Result<()> {
        timeout(STARTUP_TIMEOUT, async {
            loop {
                if let Some(status) = self.child.try_wait().context("check rs-server process")? {
                    bail!("rs-server exited before readiness: {status}");
                }
                let http_ready = TcpStream::connect((LOOPBACK, http_port)).await.is_ok();
                let tcp_ready = TcpStream::connect((LOOPBACK, tcp_port)).await.is_ok();
                if http_ready && tcp_ready {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .context("rs-server did not become ready within 180 seconds")?
    }

    fn stop(&mut self) -> Result<()> {
        if self.child.try_wait()?.is_none()
            && let Err(error) = self.child.kill()
            && self.child.try_wait()?.is_none()
        {
            return Err(error).context("terminate rs-server");
        }
        self.child.wait().context("reap rs-server")?;
        Ok(())
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serves_real_377_login_cache_and_ondemand_over_tcp_and_websocket() -> Result<()> {
    let scratch = Scratch::new()?;
    let content_dir = content_dir()?;
    ensure!(
        content_dir.join("pack").is_dir(),
        "FR-content must include its packed cache inputs"
    );
    let pack_dir = scratch.0.join("pack");
    copy_tree(&content_dir.join("pack"), &pack_dir)?;
    let pack_cache = scratch.0.join(rs_pack::PACK_CACHE_DIR);

    // Pack once to derive the real content's CRCs and a nonempty on-demand group;
    // the child server then exercises the same packer and cache through its listeners.
    let (expected_cache, _) =
        rs_pack::pack_all(&content_dir, &pack_dir, Some(&pack_cache), false, true)?;
    let (http_port, tcp_port, jaggrab_port) = available_ports()?;
    let key_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../.keys/classic/private.pem")
        .canonicalize()
        .context("the existing revision-377 RSA private key is required")?;
    let rsa = &*LOGIN_RSA;

    let mut server = ServerProcess::start(
        &scratch.0,
        &content_dir,
        &pack_dir,
        &key_path,
        http_port,
        tcp_port,
        jaggrab_port,
    )?;

    let result = async {
        server.wait_until_ready(http_port, tcp_port).await?;
        let (status, crc_body) = get_http(http_port, "/crc")
            .await
            .context("fetch live /crc table")?;
        ensure!(status == 200, "GET /crc returned HTTP {status}");
        ensure!(
            crc_body.len() == 40,
            "377 CRC table length was {}",
            crc_body.len()
        );
        ensure!(
            crc_body.as_slice() == expected_cache.crctable_bytes.as_ref(),
            "HTTP /crc differs from the packed FR-content CRC table"
        );

        for (slot, name) in [
            (1, "title"),
            (2, "config"),
            (3, "interface"),
            (4, "media"),
            (5, "versionlist"),
            (6, "textures"),
            (7, "wordenc"),
            (8, "sounds"),
        ] {
            let offset = slot * 4;
            let crc = i32::from_be_bytes(
                crc_body[offset..offset + 4]
                    .try_into()
                    .context("decode CRC table entry")?,
            );
            ensure!(
                expected_cache.crcs.get(name) == Some(&crc),
                "CRC slot {slot} does not match packed {name} archive"
            );
            let expected = expected_cache
                .jags
                .get(name)
                .with_context(|| format!("packed {name} JAG is missing"))?;
            let path = format!("/{name}{crc}");
            let (status, body) = get_http(http_port, &path)
                .await
                .with_context(|| format!("fetch live {path}"))?;
            ensure!(status == 200, "GET {path} returned HTTP {status}");
            ensure!(
                body.as_slice() == expected.as_ref(),
                "GET {path} body differs"
            );

            let wrong_path = format!("/{name}{}", crc.wrapping_add(1));
            let (wrong_status, _) = get_http(http_port, &wrong_path)
                .await
                .with_context(|| format!("fetch live {wrong_path}"))?;
            ensure!(
                wrong_status == 404,
                "GET {wrong_path} returned HTTP {wrong_status}"
            );
        }

        let title_crc = i32::from_be_bytes(crc_body[4..8].try_into()?);
        let title = expected_cache
            .jags
            .get("title")
            .context("packed title JAG is missing")?;
        let jaggrab = get_jaggrab(jaggrab_port, &format!("title{title_crc}"))
            .await
            .context("fetch title through JAGGRAB")?;
        ensure!(
            jaggrab.as_slice() == title.as_ref(),
            "JAGGRAB title bytes differ"
        );

        let login_crc_bytes = &crc_body[..36];
        login_tcp(tcp_port, rsa, login_crc_bytes, "TcpPlayer")
            .await
            .context("complete TCP prelogin and RSA login")?;
        login_websocket(http_port, rsa, login_crc_bytes, "WsPlayer")
            .await
            .context("complete WebSocket prelogin and RSA login")?;

        let (archive, group, data) = first_ondemand_group(&expected_cache)?;
        let response = ondemand_response(archive, group, data);
        ondemand_tcp(tcp_port, archive, group, &response)
            .await
            .context("complete on-demand TCP exchange")?;
        ondemand_websocket(http_port, archive, group, &response)
            .await
            .context("complete on-demand WebSocket exchange")?;
        Ok::<(), anyhow::Error>(())
    }
    .await;

    if let Err(error) = &result {
        let log = fs::read_to_string(&server.log_path).unwrap_or_default();
        eprintln!("rs-server log after integration failure:\n{log}\n{error:#}");
    }
    server.stop()?;
    result?;
    eprintln!(
        "revision 377 verified: TCP and WebSocket RSA login, HTTP CRC/JAG, JAGGRAB, and TCP/WebSocket on-demand"
    );
    Ok(())
}

fn content_dir() -> Result<PathBuf> {
    let path = std::env::var_os("FR_CONTENT_DIR").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../content"),
        PathBuf::from,
    );
    path.canonicalize()
        .context("resolve read-only FR-content checkout")
}

fn copy_tree(source: &Path, destination: &Path) -> Result<()> {
    fs::create_dir_all(destination).context("create isolated packed-cache directory")?;
    for entry in fs::read_dir(source).context("read packed FR-content directory")? {
        let entry = entry?;
        let target = destination.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), target).context("copy packed FR-content input")?;
        } else {
            bail!("unsupported entry in packed FR-content directory");
        }
    }
    Ok(())
}

fn available_ports() -> Result<(u16, u16, u16)> {
    let reservations = (0..3)
        .map(|_| TcpListener::bind((LOOPBACK, 0)))
        .collect::<std::io::Result<Vec<_>>>()?;
    let ports = (
        reservations[0].local_addr()?.port(),
        reservations[1].local_addr()?.port(),
        reservations[2].local_addr()?.port(),
    );
    drop(reservations);
    Ok(ports)
}

async fn get_http(port: u16, path: &str) -> Result<(u16, Vec<u8>)> {
    let mut stream = timeout(IO_TIMEOUT, TcpStream::connect((LOOPBACK, port)))
        .await
        .context("HTTP connect timed out")?
        .context("HTTP connect failed")?;
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: {LOOPBACK}:{port}\r\nConnection: close\r\n\r\n");
    timeout(IO_TIMEOUT, stream.write_all(request.as_bytes()))
        .await
        .context("HTTP write timed out")?
        .context("HTTP write failed")?;
    let mut response = Vec::new();
    timeout(IO_TIMEOUT, stream.read_to_end(&mut response))
        .await
        .context("HTTP read timed out")?
        .context("HTTP read failed")?;
    let header_end = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .context("HTTP response has no header terminator")?;
    let headers =
        std::str::from_utf8(&response[..header_end]).context("HTTP headers are not UTF-8")?;
    let status = headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .context("HTTP response has no status")?
        .parse::<u16>()
        .context("HTTP status is not numeric")?;
    Ok((status, response[header_end + 4..].to_vec()))
}

async fn get_jaggrab(port: u16, path: &str) -> Result<Vec<u8>> {
    let mut stream = timeout(IO_TIMEOUT, TcpStream::connect((LOOPBACK, port)))
        .await
        .context("JAGGRAB connect timed out")?
        .context("JAGGRAB connect failed")?;
    let request = format!("JAGGRAB /{path}\n");
    timeout(IO_TIMEOUT, stream.write_all(request.as_bytes()))
        .await
        .context("JAGGRAB write timed out")?
        .context("JAGGRAB write failed")?;
    let mut response = Vec::new();
    timeout(IO_TIMEOUT, stream.read_to_end(&mut response))
        .await
        .context("JAGGRAB read timed out")?
        .context("JAGGRAB read failed")?;
    Ok(response)
}

fn login_payload(
    rsa: &'static RsaKey,
    crc_bytes: &[u8],
    username: &str,
    prelogin: &[u8],
) -> Result<Vec<u8>> {
    ensure!(
        crc_bytes.len() == 36,
        "377 login requires nine archive CRCs"
    );
    let mut encrypted = Packet::new(256);
    encrypted.p1(10);
    encrypted.p4(1);
    encrypted.p4(-2);
    // The client sends its own two ISAAC seed words, then the server's two.
    encrypted.pdata(prelogin, 9, 8);
    encrypted.p4(123456);
    encrypted.pjstr(username, 10);
    encrypted.pjstr("Password", 10);
    encrypted.rsaencrypt(RsaFrame::Byte, rsa);
    encrypted.data.truncate(encrypted.pos);

    let mut payload = Packet::new(300);
    payload.p1(255);
    payload.p2(377);
    payload.p1(1);
    payload.pdata(crc_bytes, 0, crc_bytes.len());
    payload.pdata(&encrypted.data, 0, encrypted.pos);
    payload.data.truncate(payload.pos);
    ensure!(
        payload.data.len() <= u8::MAX as usize,
        "377 login payload is too large"
    );
    Ok(payload.data)
}

async fn login_tcp(
    port: u16,
    rsa: &'static RsaKey,
    crc_bytes: &[u8],
    username: &str,
) -> Result<()> {
    let mut stream = timeout(IO_TIMEOUT, TcpStream::connect((LOOPBACK, port)))
        .await
        .context("connect to game TCP listener")??;
    timeout(IO_TIMEOUT, stream.write_all(&[14, 0]))
        .await
        .context("write TCP prelogin")??;
    let mut prelogin = [0; 17];
    timeout(IO_TIMEOUT, stream.read_exact(&mut prelogin))
        .await
        .context("read TCP prelogin response")??;
    ensure!(
        prelogin[8] == 0,
        "TCP prelogin rejected with {}",
        prelogin[8]
    );

    let payload = login_payload(rsa, crc_bytes, username, &prelogin)?;
    let mut request = Vec::with_capacity(payload.len() + 2);
    request.extend_from_slice(&[16, payload.len() as u8]);
    request.extend_from_slice(&payload);
    timeout(IO_TIMEOUT, stream.write_all(&request))
        .await
        .context("write RSA-encrypted TCP login")??;
    let mut response = [0; LOGIN_SUCCESS.len()];
    timeout(IO_TIMEOUT, stream.read_exact(&mut response[..1]))
        .await
        .context("read TCP login status")??;
    ensure!(
        response[0] == LOGIN_SUCCESS[0],
        "TCP login returned status {}",
        response[0]
    );
    timeout(IO_TIMEOUT, stream.read_exact(&mut response[1..]))
        .await
        .context("read TCP login rights and account flag")??;
    ensure!(
        response == LOGIN_SUCCESS,
        "invalid login response: {response:?}"
    );
    stream.shutdown().await.context("close TCP login stream")?;
    Ok(())
}

fn websocket_request(port: u16) -> Result<tokio_tungstenite::tungstenite::http::Request<()>> {
    let host = format!("{LOOPBACK}:{port}");
    let mut request = format!("ws://{host}/").into_client_request()?;
    request
        .headers_mut()
        .insert(ORIGIN, HeaderValue::from_str(&format!("http://{host}"))?);
    Ok(request)
}

async fn login_websocket(
    port: u16,
    rsa: &'static RsaKey,
    crc_bytes: &[u8],
    username: &str,
) -> Result<()> {
    let (mut socket, _) = timeout(IO_TIMEOUT, connect_async(websocket_request(port)?))
        .await
        .context("connect game WebSocket")??;
    timeout(IO_TIMEOUT, socket.send(Message::Binary(vec![14, 0].into())))
        .await
        .context("write WebSocket prelogin")??;
    let prelogin = receive_binary(&mut socket).await?;
    ensure!(
        prelogin.len() == 17,
        "WebSocket prelogin length was {}",
        prelogin.len()
    );
    ensure!(
        prelogin[8] == 0,
        "WebSocket prelogin rejected with {}",
        prelogin[8]
    );

    let payload = login_payload(rsa, crc_bytes, username, &prelogin)?;
    let mut request = Vec::with_capacity(payload.len() + 2);
    request.extend_from_slice(&[16, payload.len() as u8]);
    request.extend_from_slice(&payload);
    timeout(IO_TIMEOUT, socket.send(Message::Binary(request.into())))
        .await
        .context("write RSA-encrypted WebSocket login")??;
    let response = receive_binary(&mut socket).await?;
    ensure!(
        response.as_slice() == LOGIN_SUCCESS,
        "invalid WebSocket login response: {response:?}"
    );
    timeout(IO_TIMEOUT, socket.close(None))
        .await
        .context("close WebSocket login stream")??;
    Ok(())
}

async fn receive_binary<S>(socket: &mut WebSocketStream<S>) -> Result<Vec<u8>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        let message = timeout(IO_TIMEOUT, socket.next())
            .await
            .context("wait for WebSocket message")?
            .context("WebSocket closed before a reply")??;
        match message {
            Message::Binary(bytes) => return Ok(bytes.to_vec()),
            Message::Ping(bytes) => {
                timeout(IO_TIMEOUT, socket.send(Message::Pong(bytes)))
                    .await
                    .context("reply to WebSocket ping")??;
            }
            Message::Pong(_) => {}
            Message::Close(frame) => bail!("WebSocket closed before a binary reply: {frame:?}"),
            message => bail!("unexpected WebSocket reply: {message:?}"),
        }
    }
}

fn first_ondemand_group(cache: &CacheStore) -> Result<(u8, u16, &[u8])> {
    for (archive, groups) in cache.ondemand.iter().enumerate().take(4) {
        for (group, data) in groups.iter().enumerate() {
            if !data.is_empty() && data.len() <= u16::MAX as usize {
                return Ok((
                    u8::try_from(archive).context("on-demand archive id exceeds one byte")?,
                    u16::try_from(group).context("on-demand group id exceeds two bytes")?,
                    data,
                ));
            }
        }
    }
    bail!("real 377 content contains no deliverable on-demand group")
}

fn ondemand_response(archive: u8, group: u16, data: &[u8]) -> Vec<u8> {
    let response = OnDemandResponse {
        archive,
        group,
        data,
    };
    let mut packet = Packet::new(response.encoded_size());
    response.encode(&mut packet);
    packet.data.truncate(packet.pos);
    packet.data
}

fn ondemand_request(archive: u8, group: u16) -> [u8; 4] {
    let [high, low] = group.to_be_bytes();
    [archive, high, low, 2]
}

async fn ondemand_tcp(port: u16, archive: u8, group: u16, expected: &[u8]) -> Result<()> {
    let mut stream = timeout(IO_TIMEOUT, TcpStream::connect((LOOPBACK, port)))
        .await
        .context("connect to on-demand TCP listener")??;
    timeout(IO_TIMEOUT, stream.write_all(&[15]))
        .await
        .context("write on-demand TCP prelogin")??;
    let mut prelogin = [0; 8];
    timeout(IO_TIMEOUT, stream.read_exact(&mut prelogin))
        .await
        .context("read on-demand TCP prelogin response")??;
    ensure!(
        prelogin == [0; 8],
        "on-demand TCP prelogin response differs"
    );
    timeout(
        IO_TIMEOUT,
        stream.write_all(&ondemand_request(archive, group)),
    )
    .await
    .context("write on-demand TCP request")??;
    let mut response = vec![0; expected.len()];
    timeout(IO_TIMEOUT, stream.read_exact(&mut response))
        .await
        .context("read on-demand TCP response")??;
    ensure!(
        response == expected,
        "on-demand TCP response differs from packed group"
    );
    Ok(())
}

async fn ondemand_websocket(port: u16, archive: u8, group: u16, expected: &[u8]) -> Result<()> {
    let (mut socket, _) = timeout(IO_TIMEOUT, connect_async(websocket_request(port)?))
        .await
        .context("connect on-demand WebSocket")??;
    timeout(IO_TIMEOUT, socket.send(Message::Binary(vec![15].into())))
        .await
        .context("write on-demand WebSocket prelogin")??;
    let prelogin = receive_binary(&mut socket).await?;
    ensure!(
        prelogin == [0; 8],
        "on-demand WebSocket prelogin response differs"
    );
    timeout(
        IO_TIMEOUT,
        socket.send(Message::Binary(
            ondemand_request(archive, group).to_vec().into(),
        )),
    )
    .await
    .context("write on-demand WebSocket request")??;
    let response = receive_binary(&mut socket).await?;
    ensure!(
        response == expected,
        "on-demand WebSocket response differs from packed group"
    );
    Ok(())
}
