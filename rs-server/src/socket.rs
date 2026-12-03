#[cfg(test)]
use crate::LoginDevice;
use crate::{ConnectionGuard, ConnectionPermit, ServerIO, Socket};
use anyhow::bail;
use mpsc::{Sender, UnboundedReceiver, UnboundedSender};
use num_enum::TryFromPrimitive;
use rand::RngExt;
use rs_crypto::isaac::IsaacPair;
use rs_engine::{ClientIO, LoginRequest, MAX_UNSENT, create_io, is_typeable_password};
use rs_io::Packet;
use rs_protocol::LoginResponse;
use rs_protocol::login::{LOGIN_MAX_PAYLOAD, LoginBlock};
use rs_protocol::ondemand::{OnDemandGroup, OnDemandResponse};
use std::collections::VecDeque;
use std::future::ready;
use std::mem::take;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use tracing::{debug, warn};

#[repr(u8)]
#[derive(TryFromPrimitive)]
pub enum HandshakeType {
    InitGameConnection = 14,
    InitOnDemandConnection = 15,
    GameLogin = 16,
    Reconnect = 18,
}

pub async fn serve(
    host: String,
    port: u16,
    server_state: ServerIO,
    guard: ConnectionGuard,
    jaggrab_guard: ConnectionGuard,
) -> anyhow::Result<()> {
    let listener = TcpListener::bind((host.as_str(), port)).await?;
    loop {
        let (stream, addr) = match listener.accept().await {
            Ok(conn) => conn,
            Err(e) => {
                warn!("TCP accept error: {e}");
                sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        if stream.set_nodelay(true).is_err() {
            continue;
        }
        let server_state = server_state.clone();
        let guard = guard.clone();
        let jaggrab_guard = jaggrab_guard.clone();
        tokio::spawn(async move {
            let connection = Socket::from_tcp(stream, addr, server_state, guard, jaggrab_guard);
            if let Err(e) = handshake(connection).await {
                debug!("TCP connection {addr} closed: {e}");
            }
        });
    }
}

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const WRITE_STALL_TIMEOUT: Duration = Duration::from_secs(60);

fn make_seed() -> Packet {
    let mut seed = Packet::new(8);
    seed.p4(rand::rng().random_range(0..0x00ff_ffff_u32) as i32);
    seed.p4(rand::rng().random_range(0..0xffff_ffff_u32) as i32);
    seed
}

const fn key_exchange_reply(status: u8) -> [u8; 9] {
    let mut reply = [0; 9];
    reply[8] = status;
    reply
}

const PROCEED: u8 = 0;
const LIMIT_REACHED: [u8; 9] = key_exchange_reply(LoginResponse::IpLimit as u8);

async fn acquire_permit(
    client: &mut Socket,
    ondemand: bool,
    refusal: &[u8],
) -> anyhow::Result<ConnectionPermit> {
    let guard = if ondemand {
        &client.jaggrab_guard
    } else {
        &client.guard
    };
    if let Some(permit) = guard.try_acquire(client.addr.ip()) {
        return Ok(permit);
    }
    if !refusal.is_empty() {
        let _ = client.write(refusal).await;
    }
    bail!("{} connection limit reached", client.addr);
}

pub async fn handshake(mut client: Socket) -> anyhow::Result<()> {
    let mut permit = None;
    let mut key_exchanges = 0;
    let result = loop {
        let bytes = timeout(HANDSHAKE_TIMEOUT, client.read_exact(1)).await??;
        let kind = HandshakeType::try_from(bytes[0])?;
        if permit.is_none() {
            let refusal: &[u8] = match kind {
                HandshakeType::InitOnDemandConnection => &[],
                HandshakeType::InitGameConnection => &LIMIT_REACHED,
                _ => &[LoginResponse::IpLimit as u8],
            };
            permit = Some(
                acquire_permit(
                    &mut client,
                    matches!(kind, HandshakeType::InitOnDemandConnection),
                    refusal,
                )
                .await?,
            );
        }
        match kind {
            HandshakeType::InitGameConnection => {
                key_exchanges += 1;
                if key_exchanges > 3 {
                    bail!("{}: repeated session-key exchanges", client.addr);
                }
                timeout(HANDSHAKE_TIMEOUT, client.read_exact(1)).await??;
                let mut reply = key_exchange_reply(PROCEED).to_vec();
                reply.extend_from_slice(&make_seed().data);
                client.write(&reply).await?;
            }
            HandshakeType::InitOnDemandConnection => {
                if key_exchanges > 0 {
                    bail!(
                        "{}: cache request after a session-key exchange",
                        client.addr
                    );
                }
                client.write(&[0; 8]).await?;
                break ondemand_loop(client).await;
            }
            kind => break process_login(client, kind).await,
        }
    };
    drop(permit);
    result
}

async fn read_login_block(client: &mut Socket, max: usize) -> anyhow::Result<Packet> {
    timeout(HANDSHAKE_TIMEOUT, async {
        let len = client.read_exact(1).await?[0] as usize;
        if len > max {
            bail!("{}: oversized login payload: {len}", client.addr);
        }
        Ok(Packet::from(client.read_exact(len).await?))
    })
    .await?
}

async fn process_login(mut client: Socket, kind: HandshakeType) -> anyhow::Result<()> {
    let buf = read_login_block(&mut client, LOGIN_MAX_PAYLOAD).await?;
    let login = LoginBlock::decode(
        buf,
        client.server_io.rsa,
        client.server_io.cache.read(|cache| cache.crc_buffer32),
    );
    let login = match login {
        Ok(login) => login,
        Err(response) => {
            client.write(&[response as u8]).await?;
            bail!("{}: invalid login block", client.addr);
        }
    };
    if !is_typeable_password(&login.password) {
        client.write(&[LoginResponse::BadCredentials as u8]).await?;
        bail!("{}: invalid password", client.addr);
    }

    let isaac = IsaacPair::from_client_seeds(&login.seed);
    let ClientIO {
        handle,
        packet_tx,
        bytes_rx,
        recycle_tx,
        disconnect_tx,
        unsent,
    } = create_io(isaac);
    if client
        .server_io
        .new_player_tx
        .send(LoginRequest {
            handle,
            username: login.username.into(),
            password: login.password.into(),
            low_memory: login.low_memory,
            remote_addr: client.addr,
            uid: login.uid,
            reconnect: matches!(kind, HandshakeType::Reconnect),
            device: take(&mut client.device),
        })
        .is_err()
    {
        bail!("{}: engine channel closed", client.addr);
    }
    network_loop(
        client,
        packet_tx,
        bytes_rx,
        recycle_tx,
        &disconnect_tx,
        &unsent,
    )
    .await
}

const MAX_QUEUED_REQUESTS: usize = 8192;
const ONDEMAND_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const ONDEMAND_SEND_TIMEOUT: Duration = Duration::from_secs(60);
const REQUEST_LEN: usize = 4;

async fn ondemand_loop(mut client: Socket) -> anyhow::Result<()> {
    let mut queues: [VecDeque<(u8, OnDemandGroup)>; 3] = Default::default();
    let mut partial = Vec::new();
    loop {
        let bytes = if queues.iter().all(|q| q.is_empty()) {
            let Ok(result) = timeout(ONDEMAND_IDLE_TIMEOUT, client.read()).await else {
                return Ok(());
            };
            Some(result?)
        } else {
            tokio::select! {
                biased;
                result = client.read() => Some(result?),
                _ = ready(()) => None,
            }
        };
        if let Some(bytes) = bytes {
            let Some(bytes) = bytes else {
                return Ok(());
            };
            if !enqueue_requests(client.addr, &mut queues, &mut partial, &bytes)? {
                return Ok(());
            }
            continue;
        }
        if let Some(priority) = queues.iter().position(|q| !q.is_empty()) {
            let (archive, file) = queues[priority].pop_front().unwrap();
            match timeout(
                ONDEMAND_SEND_TIMEOUT,
                send_ondemand_file(&mut client, archive, file),
            )
            .await
            {
                Ok(result) => result?,
                Err(_) => bail!("{}: ondemand send stalled", client.addr),
            }
        }
    }
}

fn enqueue_requests(
    addr: SocketAddr,
    queues: &mut [VecDeque<(u8, OnDemandGroup)>; 3],
    partial: &mut Vec<u8>,
    bytes: &[u8],
) -> anyhow::Result<bool> {
    partial.extend_from_slice(bytes);
    let complete = partial.len() - partial.len() % REQUEST_LEN;
    for request in partial[..complete].as_chunks::<REQUEST_LEN>().0 {
        let (a, b) = (request[0], request[1]);
        let (c, d) = (request[2], request[3]);
        let priority = match d {
            2 => 0,
            1 => 1,
            0 => 2,
            10 => continue,
            _ => bail!("{addr}: invalid ondemand priority {d}"),
        };
        if a > 3 {
            bail!("{addr}: invalid ondemand archive {a}");
        }
        queues[priority].push_back((a, u16::from_be_bytes([b, c])));
    }
    partial.drain(..complete);
    if queues.iter().map(|q| q.len()).sum::<usize>() > MAX_QUEUED_REQUESTS {
        bail!("{addr}: ondemand request queue overflow");
    }
    Ok(true)
}

async fn send_ondemand_file(
    client: &mut Socket,
    archive: u8,
    file: OnDemandGroup,
) -> anyhow::Result<()> {
    let buf = client.server_io.cache.read(|cache| {
        let data = cache
            .ondemand
            .get(archive as usize)
            .and_then(|files| files.get(file as usize))
            .map_or(&[][..], |data| data.as_ref());
        let reply = OnDemandResponse {
            archive,
            group: file,
            data,
        };
        let mut buf = Packet::new(reply.encoded_size());
        reply.encode(&mut buf);
        buf
    });
    client.write(&buf.data).await
}

#[allow(clippy::collapsible_match)]
pub async fn network_loop(
    mut client: Socket,
    packet_tx: Sender<(Instant, Vec<u8>)>,
    mut bytes_rx: UnboundedReceiver<Vec<u8>>,
    recycle_tx: UnboundedSender<Vec<u8>>,
    disconnect_tx: &Sender<()>,
    unsent: &AtomicUsize,
) -> anyhow::Result<()> {
    let addr = client.addr;
    loop {
        tokio::select! {
            result = client.read() => match result {
                Ok(Some(bytes)) if !bytes.is_empty() => {
                    if packet_tx.try_send((Instant::now(), bytes)).is_err() {
                        disconnect_tx.send(()).await?;
                        bail!("{addr} inbox full or closed");
                    }
                }
                Ok(None) | Err(_) => {
                    disconnect_tx.send(()).await?;
                    bail!("{addr} disconnected");
                }
                _ => {}
            },
            msg = bytes_rx.recv() => match msg {
                Some(bytes) => {
                    if unsent.load(Ordering::Relaxed) > MAX_UNSENT {
                        disconnect_tx.send(()).await?;
                        bail!("{addr} over {MAX_UNSENT} bytes behind writing");
                    }
                    let len = bytes.len();
                    match timeout(WRITE_STALL_TIMEOUT, client.write_owned(bytes)).await {
                        Ok(result) => {
                            unsent.fetch_sub(len, Ordering::Relaxed);
                            if let Some(returned) = result? {
                                let _ = recycle_tx.send(returned);
                            }
                        }
                        Err(_) => {
                            disconnect_tx.send(()).await?;
                            bail!("{addr} write stalled");
                        }
                    }
                }
                None => bail!("{addr} engine closed write channel"),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ondemand_requests_keep_priority_and_partial_frames() {
        let addr = "127.0.0.1:1".parse().unwrap();
        let bytes = [
            0, 0, 11, 0, 1, 0, 12, 2, 0, 0, 0, 10, 2, 0, 13, 1, 3, 0, 14, 2,
        ];
        for size in 1..=bytes.len() {
            let mut queues = Default::default();
            let mut partial = Vec::new();
            for chunk in bytes.chunks(size) {
                assert!(enqueue_requests(addr, &mut queues, &mut partial, chunk).unwrap());
            }
            assert!(partial.is_empty());
            assert_eq!(queues[0], [(1, 12), (3, 14)]);
            assert_eq!(queues[1], [(2, 13)]);
            assert_eq!(queues[2], [(0, 11)]);
        }
    }

    #[test]
    fn device_defaults_to_desktop() {
        assert!(!LoginDevice::default().web);
    }
}
