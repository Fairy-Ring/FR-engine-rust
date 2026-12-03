use anyhow::{Context, Result, anyhow, bail};
use clap::{ArgAction, Parser};
use mimalloc::MiMalloc;
use rs_crypto::rsa::{RsaKey, load_rsa_key};
use rs_engine::{
    CycleResult, Db, DbClientConfig, DbConfig, DbRequest, DbResponse, Engine, EtherInbound,
    EtherOutbound, EtherRegistration, LoginRequest, TickStats, db_client_task, ether_client_task,
    init_collision, with_engine,
};
use rs_pack::cache::CacheStore;
use rs_pack::pack_all;
use rs_util::os::{disable_huge_pages, raise_open_files, raise_thread_priority};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};
use std::thread::Builder as ThreadBuilder;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::runtime::Builder as RuntimeBuilder;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::{oneshot, watch};
use tokio::time::{self, Duration, Instant as TokioInstant, Interval, MissedTickBehavior};
use tokio::{select, spawn};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tracing::{error, info, warn};

mod http;
mod jaggrab;
mod management;
mod socket;

pub use rs_engine::LoginDevice;

/// Server revision, taken from the `REV` build env var (see `.cargo/config.toml`).
pub const REVISION: &str = env!("REV");

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

#[derive(Parser, Debug)]
#[command(name = "rs-server", about = "Fairy Ring revision-377 server")]
struct Args {
    #[arg(long, env = "RS_HOST", default_value_t = Ipv4Addr::UNSPECIFIED.to_string())]
    host: String,
    #[arg(long, env = "RS_HTTP_PORT", default_value_t = 8080)]
    http_port: u16,
    #[arg(long, env = "RS_TCP_PORT", default_value_t = 43594)]
    tcp_port: u16,
    #[arg(long, env = "RS_JAGGRAB_PORT", default_value_t = 43595)]
    jaggrab_port: u16,
    /// Optional loopback management API (`/shutdown`).
    #[arg(long, env = "RS_MANAGEMENT_PORT")]
    management_port: Option<u16>,
    #[arg(long, env = "RS_MANAGEMENT_HOST", default_value_t = Ipv4Addr::LOCALHOST.to_string())]
    management_host: String,
    #[arg(long, env = "BUILD_SRC_DIR", default_value = rs_pack::CONTENT_DIR)]
    content_dir: PathBuf,
    /// Resolve pack IDs from this directory (default: <content-dir>/pack).
    #[arg(long)]
    pack_dir: Option<PathBuf>,
    #[arg(long, default_value = "public")]
    public_dir: PathBuf,
    #[arg(
        long,
        default_value = ".keys/classic/private.pem",
        help = "RSA private PEM used to decrypt classic revision-377 login blocks"
    )]
    private_key: PathBuf,
    #[arg(long, env = "RS_DB_PATH", default_value = "db.sqlite")]
    db_path: PathBuf,
    #[arg(long, env = "RS_SAVE_DIR", default_value = "data/players")]
    save_dir: PathBuf,
    #[arg(long, env = "RS_PRODUCTION", default_value_t = false, action = ArgAction::Set)]
    production: bool,
    #[arg(long, env = "NODE_TUTORIAL_SKIP", default_value_t = false, action = ArgAction::Set)]
    tutorial_skip: bool,
    #[arg(long, env = "NODE_PUBLIC_TEST", default_value_t = false, action = ArgAction::Set)]
    public_test: bool,
    #[arg(long, env = "NODE_TRANSMIT_ALL_VARPS", default_value_t = false, action = ArgAction::Set)]
    transmit_all_varps: bool,
    #[arg(long, default_value_t = true, action = ArgAction::Set)]
    members: bool,
    #[arg(long, default_value = "1")]
    multi_xp: u8,
    #[arg(long, default_value_t = true, action = ArgAction::Set)]
    client_pathfinder: bool,
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u8).range(1..=64))]
    pathfinder_threads: u8,
    #[arg(long, value_parser = clap::value_parser!(u16).range(0..600))]
    tick_offset_ms: Option<u16>,
    #[arg(
        long,
        default_value_t = true,
        action = ArgAction::Set,
        help = "Enable strict content pack verification; use --verify false to continue with warnings",
    )]
    verify: bool,
    #[arg(long, default_value_t = cfg!(debug_assertions), action = ArgAction::Set)]
    pack_cache: bool,
    #[arg(long, default_value_t = 1)]
    node_id: u8,
    #[arg(long)]
    staff_isolation: Option<bool>,
    #[arg(long)]
    real_ip_header: Option<String>,
    #[arg(long, env = "RS_SITE_ORIGIN")]
    site_origin: Option<String>,
}

#[derive(Clone)]
pub struct SharedCache(Arc<CacheStore>);

impl SharedCache {
    pub fn read<R>(&self, f: impl FnOnce(&CacheStore) -> R) -> R {
        let _swap = CACHE_SWAP.read().unwrap_or_else(PoisonError::into_inner);
        f(&self.0)
    }
}

static RSA_KEY: OnceLock<RsaKey> = OnceLock::new();

static CACHE_SWAP: RwLock<()> = RwLock::new(());

#[derive(Clone)]
pub struct ServerIO {
    pub cache: SharedCache,
    pub rsa: &'static RsaKey,
    pub new_player_tx: UnboundedSender<LoginRequest>,
}

#[derive(Clone)]
pub struct ConnectionGuard {
    counts: Arc<Mutex<GuardCounts>>,
    max_per_ip: usize,
    max_total: usize,
}

struct GuardCounts {
    per_ip: std::collections::HashMap<IpAddr, usize>,
    total: usize,
    served: u64,
}

#[derive(Clone)]
pub struct ConnectionGuards {
    pub game: ConnectionGuard,
    pub http: ConnectionGuard,
    pub jaggrab: ConnectionGuard,
}

impl ConnectionGuards {
    fn new() -> Self {
        Self {
            game: ConnectionGuard::new(4, 8192),
            http: ConnectionGuard::new(16, 8192),
            jaggrab: ConnectionGuard::new(8, 2048),
        }
    }
}
impl ConnectionGuard {
    fn new(max_per_ip: usize, max_total: usize) -> Self {
        Self {
            counts: Arc::new(Mutex::new(GuardCounts {
                per_ip: std::collections::HashMap::new(),
                total: 0,
                served: 0,
            })),
            max_per_ip,
            max_total,
        }
    }

    fn try_acquire(&self, ip: IpAddr) -> Option<ConnectionPermit> {
        let ip = rs_util::net::limit_address(ip);
        let mut counts = self.counts.lock().unwrap();
        if counts.total >= self.max_total {
            return None;
        }
        let count = counts.per_ip.entry(ip).or_insert(0);
        if *count >= self.max_per_ip {
            return None;
        }
        *count += 1;
        counts.total += 1;
        counts.served += 1;
        Some(ConnectionPermit {
            ip,
            counts: self.counts.clone(),
        })
    }
}

pub struct ConnectionPermit {
    ip: IpAddr,
    counts: Arc<Mutex<GuardCounts>>,
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        let mut counts = self.counts.lock().unwrap();
        counts.total -= 1;
        let count = counts.per_ip.get_mut(&self.ip).unwrap();
        *count -= 1;
        if *count == 0 {
            counts.per_ip.remove(&self.ip);
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    disable_huge_pages();
    raise_open_files();
    let args = Args::parse();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,rs_protocol=warn,runec=warn".into()),
        )
        .init();

    let db_config = DbConfig {
        path: args.db_path.clone(),
        save_dir: args.save_dir.clone(),
        production: args.production,
    };
    // Bring the file to WAL and create the schema synchronously before any
    // task or the social broker opens it. Two racing first opens on a fresh
    // file can otherwise hit SQLITE_BUSY before busy_timeout applies.
    let persistence_db = Db::open(&db_config).map_err(anyhow::Error::msg)?;
    let broker_db = Db::open(&db_config).map_err(anyhow::Error::msg)?;
    let (db_tx, db_rx) = mpsc::unbounded_channel::<DbRequest>();
    let (db_resp_tx, db_resp_rx) = mpsc::unbounded_channel::<DbResponse>();
    spawn(db_client_task(
        persistence_db,
        DbClientConfig {
            db: db_config.clone(),
            auto_register: !args.production,
        },
        db_rx,
        db_resp_tx,
    ));
    let (ether_tx, outbound_rx) = mpsc::unbounded_channel::<EtherOutbound>();
    let (inbound_tx, ether_rx) = mpsc::unbounded_channel::<EtherInbound>();
    let (ready_tx, ready_rx) = oneshot::channel();
    spawn(ether_client_task(
        broker_db,
        EtherRegistration {
            node_id: args.node_id,
            lobby: false,
        },
        outbound_rx,
        inbound_tx,
        ready_tx,
    ));
    ready_rx.await.context("social broker stopped at startup")?;

    info!("Fairy Ring revision {REVISION} starting");
    info!("Content: {}", args.content_dir.display());
    info!("HTTP/WS port: {}", args.http_port);
    info!("TCP game port: {}", args.tcp_port);

    init_collision();
    let pack_dir = args
        .pack_dir
        .unwrap_or_else(|| args.content_dir.join("pack"));
    let (store, scripts) = pack_all(
        &args.content_dir,
        &pack_dir,
        args.pack_cache
            .then_some(Path::new(rs_pack::PACK_CACHE_DIR)),
        args.verify,
        args.members,
    )?;
    RSA_KEY
        .set(load_rsa_key(&args.private_key)?)
        .map_err(|_| anyhow!("RSA key initialized twice"))?;
    let rsa = RSA_KEY.get().expect("RSA key just initialized");
    let cache = Arc::new(*store);

    let (new_player_tx, new_player_rx) = mpsc::unbounded_channel();
    let (reload_tx, _reload_rx) = mpsc::unbounded_channel();
    let (stats_tx, _stats_rx) = watch::channel(TickStats::default());
    let (mut engine, clock_rate_rx) = Engine::new(
        args.members,
        args.multi_xp,
        args.client_pathfinder,
        args.public_test,
        new_player_rx,
        scripts,
        cache.clone(),
        stats_tx,
        reload_tx,
        args.node_id,
        Some(ether_tx),
        ether_rx,
        Some(db_tx),
        db_resp_rx,
    );
    engine.tutorial_skip = args.tutorial_skip;
    engine.transmit_all_varps = args.transmit_all_varps;
    engine.set_pathfinder_threads(args.pathfinder_threads as usize)?;
    if let Some(isolation) = args.staff_isolation {
        engine.staff_isolation = isolation;
    }

    let guards = ConnectionGuards::new();
    let server_state = ServerIO {
        cache: SharedCache(cache),
        rsa,
        new_player_tx,
    };

    let shutdown_status = Arc::new(RwLock::new(management::ShutdownStatus::default()));
    let (shutdown_tx, shutdown_rx) = mpsc::unbounded_channel::<management::ShutdownCommand>();
    let (engine_ready_tx, engine_ready_rx) = oneshot::channel();

    let tick_status = shutdown_status.clone();
    ThreadBuilder::new()
        .name("engine".into())
        .spawn(move || {
            match raise_thread_priority() {
                Ok(()) => info!("Game tick thread runs at top priority"),
                Err(e) => warn!("Game tick thread runs at normal priority: {e}"),
            }
            RuntimeBuilder::new_current_thread()
                .enable_time()
                .build()
                .expect("engine tick runtime")
                .block_on(engine_tick(
                    engine,
                    clock_rate_rx,
                    shutdown_rx,
                    tick_status,
                    args.tick_offset_ms,
                    engine_ready_tx,
                ));
        })
        .context("couldn't start the engine thread")?;

    // Do not expose a login listener until the world has consumed its DB
    // and broker readiness messages and holds a valid persistence lease.
    time::timeout(Duration::from_secs(30), engine_ready_rx)
        .await
        .context("timed out waiting for the game engine to accept logins")?
        .context("game engine stopped before accepting logins")?;

    let real_ip_header = args.real_ip_header.clone().map(Arc::<str>::from);
    let site_origin = args.site_origin.clone().map(Arc::<str>::from);

    let http_state = server_state.clone();
    let http_guards = guards.clone();
    let http_host = args.host.clone();
    let public_dir = args.public_dir.clone();
    spawn(async move {
        http::serve(
            http_host,
            args.http_port,
            public_dir,
            http_state,
            http_guards.game,
            http_guards.http,
            real_ip_header,
            site_origin,
        )
        .await;
    });

    let jaggrab_host = args.host.clone();
    let jaggrab_guard = guards.jaggrab.clone();
    spawn(jaggrab::serve(
        jaggrab_host,
        args.jaggrab_port,
        server_state.cache.clone(),
        jaggrab_guard,
    ));

    if let Some(port) = args.management_port {
        let management_host = args.management_host.clone();
        let status = shutdown_status.clone();
        let tx = shutdown_tx.clone();
        spawn(async move {
            if let Err(e) = management::serve(management_host, port, status, tx).await {
                warn!("Management API stopped: {e}");
            }
        });
    }

    info!(
        "Accepting TCP connections on: {}:{}",
        args.host, args.tcp_port
    );
    socket::serve(
        args.host,
        args.tcp_port,
        server_state,
        guards.game,
        guards.jaggrab,
    )
    .await
}

async fn engine_tick(
    mut engine: Engine,
    mut clock_rate_rx: watch::Receiver<u64>,
    mut shutdown_rx: UnboundedReceiver<management::ShutdownCommand>,
    status: Arc<RwLock<management::ShutdownStatus>>,
    tick_offset_ms: Option<u16>,
    ready: oneshot::Sender<()>,
) {
    let mut clock_ms: u64 = 600;
    let mut interval = tick_interval(clock_ms, tick_offset_ms);
    let mut ready = Some(ready);
    loop {
        if clock_ms == 0 {
            tokio::task::yield_now().await;
            while let Ok(command) = shutdown_rx.try_recv() {
                apply_shutdown_command(&mut engine, command);
            }
        } else {
            select! {
                biased;
                _ = interval.tick() => {}
                Some(command) = shutdown_rx.recv() => {
                    apply_shutdown_command(&mut engine, command);
                    continue;
                }
                Ok(()) = clock_rate_rx.changed() => {
                    clock_ms = *clock_rate_rx.borrow_and_update();
                    if clock_ms != 0 {
                        interval = tick_interval(clock_ms, tick_offset_ms);
                    }
                    continue;
                }
            }
        }

        match engine.cycle() {
            CycleResult::Continue => {}
            CycleResult::Fatal => {
                error!("Engine shutting down due to fatal phase panic");
                engine.ether_tx = None;
                engine.db_tx = None;
                while engine.db_rx.recv().await.is_some() {}
                process::exit(1);
            }
            CycleResult::Shutdown => {
                info!("Reboot complete -- taking the world offline");
                engine.ether_tx = None;
                engine.db_tx = None;
                while engine.db_rx.recv().await.is_some() {}
                process::exit(0);
            }
        }
        if let Some(ready) = ready.take_if(|_| engine.accepts_logins()) {
            let _ = ready.send(());
        }
        let snapshot = management::ShutdownStatus {
            pending: engine.is_pending_shutdown(),
            ticks_remaining: engine
                .shutdown_ticks_remaining()
                .clamp(i32::MIN as i64, i32::MAX as i64) as i32,
            online: engine.player_list.count(),
        };
        *status.write().unwrap_or_else(PoisonError::into_inner) = snapshot;
    }
}

fn apply_shutdown_command(engine: &mut Engine, command: management::ShutdownCommand) {
    match command {
        management::ShutdownCommand::Reboot { seconds } => {
            let ticks = u64::from(seconds) * 1000 / 600;
            with_engine(engine, |engine| engine.reboot_timer(ticks));
        }
    }
}

fn tick_interval(clock_ms: u64, offset_ms: Option<u16>) -> Interval {
    let period = Duration::from_millis(clock_ms);
    let mut interval = if let Some(offset) = offset_ms {
        let elapsed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let phase = (elapsed.as_millis() % clock_ms as u128) as u64;
        let offset = offset as u64 % clock_ms;
        let delay = if offset >= phase {
            offset - phase
        } else {
            clock_ms - (phase - offset)
        };
        time::interval_at(TokioInstant::now() + Duration::from_millis(delay), period)
    } else {
        time::interval(period)
    };
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    interval
}

pub enum SocketType {
    Tcp(TcpStream),
    WebSocket(Box<WebSocketStream<TcpStream>>),
}

pub struct Socket {
    pub socket_type: SocketType,
    pub read_buf: Vec<u8>,
    pub addr: SocketAddr,
    pub server_io: ServerIO,
    pub guard: ConnectionGuard,
    pub jaggrab_guard: ConnectionGuard,
    pub device: LoginDevice,
}

impl Socket {
    pub fn from_tcp(
        stream: TcpStream,
        addr: SocketAddr,
        server_io: ServerIO,
        guard: ConnectionGuard,
        jaggrab_guard: ConnectionGuard,
    ) -> Self {
        Self {
            socket_type: SocketType::Tcp(stream),
            read_buf: Vec::new(),
            addr,
            server_io,
            guard,
            jaggrab_guard,
            device: LoginDevice::default(),
        }
    }

    pub fn from_ws(
        stream: WebSocketStream<TcpStream>,
        addr: SocketAddr,
        server_state: ServerIO,
        guard: ConnectionGuard,
        jaggrab_guard: ConnectionGuard,
    ) -> Self {
        Self {
            socket_type: SocketType::WebSocket(Box::new(stream)),
            read_buf: Vec::new(),
            addr,
            server_io: server_state,
            guard,
            jaggrab_guard,
            device: LoginDevice::default(),
        }
    }

    pub async fn read(&mut self) -> Result<Option<Vec<u8>>> {
        if !self.read_buf.is_empty() {
            return Ok(Some(std::mem::take(&mut self.read_buf)));
        }
        self.read_transport().await
    }

    pub async fn read_exact(&mut self, len: usize) -> Result<Vec<u8>> {
        while self.read_buf.len() < len {
            let Some(bytes) = self.read_transport().await? else {
                bail!("{}: connection closed", self.addr);
            };
            self.read_buf.extend_from_slice(&bytes);
        }
        let remaining = self.read_buf.split_off(len);
        Ok(std::mem::replace(&mut self.read_buf, remaining))
    }

    async fn read_transport(&mut self) -> Result<Option<Vec<u8>>> {
        match &mut self.socket_type {
            SocketType::Tcp(stream) => {
                let mut buf = vec![0u8; 512];
                let n = stream.read(&mut buf).await?;
                if n == 0 {
                    Ok(None)
                } else {
                    buf.truncate(n);
                    Ok(Some(buf))
                }
            }
            SocketType::WebSocket(ws) => match futures_util::StreamExt::next(&mut **ws).await {
                Some(Ok(Message::Binary(data))) => Ok(Some(data.into())),
                Some(Ok(Message::Close(_))) | None => Ok(None),
                Some(Err(e)) => Err(e.into()),
                _ => Ok(Some(vec![])),
            },
        }
    }

    pub async fn write(&mut self, data: &[u8]) -> Result<()> {
        match &mut self.socket_type {
            SocketType::Tcp(stream) => stream.write_all(data).await?,
            SocketType::WebSocket(ws) => {
                futures_util::SinkExt::send(&mut **ws, Message::Binary(data.to_vec().into()))
                    .await?
            }
        }
        Ok(())
    }

    pub async fn write_owned(&mut self, data: Vec<u8>) -> Result<Option<Vec<u8>>> {
        match &mut self.socket_type {
            SocketType::Tcp(stream) => {
                stream.write_all(&data).await?;
                Ok(Some(data))
            }
            SocketType::WebSocket(ws) => {
                futures_util::SinkExt::send(&mut **ws, Message::Binary(data.into())).await?;
                Ok(None)
            }
        }
    }

    pub async fn flush(&mut self) -> Result<()> {
        match &mut self.socket_type {
            SocketType::Tcp(stream) => stream.flush().await?,
            SocketType::WebSocket(ws) => futures_util::SinkExt::flush(&mut **ws).await?,
        }
        Ok(())
    }

    pub async fn close(&mut self) -> Result<()> {
        match &mut self.socket_type {
            SocketType::Tcp(stream) => stream.shutdown().await?,
            SocketType::WebSocket(ws) => {
                WebSocketStream::close(&mut **ws, None).await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_target_377() {
        assert_eq!(REVISION, "377");
        assert_eq!(Args::try_parse_from(["rs-server"]).unwrap().tcp_port, 43594);
    }
}
