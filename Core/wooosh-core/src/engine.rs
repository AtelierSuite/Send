//! The connection / pairing / transfer engine. Events leave through a std mpsc
//! channel, pumped to the host off-runtime so callbacks never block tokio.

use crate::api::{
    CoreEvent, DeviceType, FileKind, OfferedFile, TransferDirection, TrustedPeer, Visibility,
};
use crate::conn::{Conn, ConnErr, ReadErr, RecvStream, SendStream};
use crate::control::{FileMeta, Msg, ResumeHave, StreamHeader, MAX_FRAME, PROTOCOL_VERSION};
use crate::error::{close_codes, WoooshError};
use crate::identity::{self, Identity};
use crate::inet::{self, NetTicket};
use crate::rendezvous::{self, Admission, QuicRole, Role, RoomConn};
use crate::ledger::{rehash_prefix, Ledger, LedgerFile};
use crate::pairing::{self, PendingToken, QrPayload};
use crate::sanitize;
use crate::transport;
use crate::trust::TrustStore;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, Notify};

const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Whole-attempt budget, not per hint; covers three quinn PTO retries.
const PAIR_CONNECT_TIMEOUT: Duration = Duration::from_secs(6);
const DECISION_TIMEOUT: Duration = Duration::from_secs(120);
const PAIR_REPLY_TIMEOUT: Duration = Duration::from_secs(20);
/// The publisher is already in the room when the code is shown, so the
/// redeemer only waits for the room to introduce them.
const REDEEM_PEER_WAIT: Duration = Duration::from_secs(30);
/// Hole-punch upgrade wait before the relay cap applies (PROTOCOL.md §9.6).
const DIRECT_PATH_TIMEOUT: Duration = Duration::from_secs(15);

/// Per-file cap on a **relayed** connection (PROTOCOL.md §9.6); direct is
/// uncapped. The relay spends a daily quota every user shares.
pub const RELAY_MAX_FILE_BYTES: u64 = 10 * 1000 * 1000;
const SMALL_FILE_LIMIT: u64 = 1024 * 1024; // <1 MiB => pipelined
const MAX_SLOTS: usize = 4;
const CHUNK: usize = 1024 * 1024;
const FSYNC_INTERVAL: u64 = 16 * 1024 * 1024;
const PROGRESS_INTERVAL: u64 = 8 * 1024 * 1024;
const PROGRESS_DELAY: Duration = Duration::from_millis(200);
const LEDGER_INTERVAL: Duration = Duration::from_millis(500);

fn grow_buffer(buf: &mut Vec<u8>, remaining: u64) {
    let needed = remaining.min(CHUNK as u64) as usize;
    if buf.len() < needed {
        buf.resize(needed, 0);
    }
}

pub struct EngineConfig {
    pub bind_addr: SocketAddr,
    /// `None` = the build's default service, `Some("")` = internet sharing off.
    pub rendezvous_url: Option<String>,
    /// `None` = `rendezvous::DEFAULT_STUN`, `Some("")` = no STUN.
    pub stun_server: Option<String>,
    pub staging_dir: PathBuf,
    pub trust_store_path: PathBuf,
    pub device_name: String,
    pub device_type: String,
    pub visibility: Visibility,
}

#[derive(Clone, Copy)]
pub struct TransferStats {
    pub is_sender: bool,
    pub bytes_this_attempt: u64,
    pub resumed_from: u64,
    pub total: u64,
}

struct RuntimeCfg {
    device_name: String,
    device_type: String,
    visibility: Visibility,
}

#[derive(Clone)]
struct TicketAuth {
    ticket_id: String,
    published: bool,
}

struct PendingTicket {
    token: PendingToken,
    ticket_id: String,
}

struct PairWaiter {
    tx: oneshot::Sender<bool>,
    ticket_id: Option<String>,
}

pub struct Peer {
    pub conn: Conn,
    pub pubkey: [u8; 32],
    pub device_id: String,
    pub trusted: AtomicBool,
    ticket_auth: Mutex<Option<TicketAuth>>,
    pub dn: Mutex<String>,
    /// Peer's HELLO `dt` (PROTOCOL.md §4.1), verbatim wire string.
    pub dt: Mutex<String>,
    /// Set while this device waits for a reply to a token it presented here.
    pair_waiter: Mutex<Option<PairWaiter>>,
    out_tx: mpsc::UnboundedSender<Msg>,
}

impl Peer {
    fn send_msg(&self, msg: Msg) {
        let _ = self.out_tx.send(msg);
    }

    fn device_type(&self) -> Option<DeviceType> {
        DeviceType::from_wire(&self.dt.lock().unwrap())
    }

    fn fingerprint(&self) -> String {
        identity::fingerprint_phrase_for(&self.pubkey)
    }

    fn is_ticket_authorized(&self) -> bool {
        self.ticket_auth.lock().unwrap().is_some()
    }

    fn redeemed_ticket_id(&self) -> Option<String> {
        self.ticket_auth
            .lock()
            .unwrap()
            .as_ref()
            .filter(|auth| !auth.published)
            .map(|auth| auth.ticket_id.clone())
    }
}

struct SendFile {
    path: PathBuf,
    meta: FileMeta,
}

impl SendFile {
    fn complete_at(&self, off: u64) -> bool {
        // Offset zero cannot distinguish an unfinished empty file from a completed one.
        off > 0 && off >= self.meta.size
    }
}

const RECENT_TRANSFERS: usize = 64;

struct PreparingSend {
    cancelled: AtomicBool,
    notify: Notify,
}

impl PreparingSend {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            cancelled: AtomicBool::new(false),
            notify: Notify::new(),
        })
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    async fn wait_cancelled(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

struct SendTransfer {
    tid: [u8; 16],
    peer_id: String,
    files: Arc<BTreeMap<u32, SendFile>>,
    total: u64,
    accepted: Mutex<Option<Vec<u32>>>,
    offsets: Mutex<HashMap<u32, u64>>,
    done: Mutex<HashMap<u32, (bool, Option<String>)>>,
    control_changed: Notify,
    resume_replies: AtomicU64,
    cancelled: AtomicBool,
    failed: AtomicBool,
    cancelled_fids: Mutex<HashSet<u32>>,
    bytes_this_attempt: AtomicU64,
    resumed_from: AtomicU64,
    started_at: Mutex<Instant>,
}

impl SendTransfer {
    fn new(
        tid: [u8; 16],
        peer_id: String,
        files: Arc<BTreeMap<u32, SendFile>>,
        total: u64,
    ) -> Arc<Self> {
        Arc::new(Self {
            tid,
            peer_id,
            files,
            total,
            accepted: Mutex::new(None),
            offsets: Mutex::new(HashMap::new()),
            done: Mutex::new(HashMap::new()),
            control_changed: Notify::new(),
            resume_replies: AtomicU64::new(0),
            cancelled: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            cancelled_fids: Mutex::new(HashSet::new()),
            bytes_this_attempt: AtomicU64::new(0),
            resumed_from: AtomicU64::new(0),
            started_at: Mutex::new(Instant::now()),
        })
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.control_changed.notify_waiters();
    }

    async fn file_cancelled(&self, fid: u32) {
        loop {
            let changed = self.control_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.cancelled.load(Ordering::SeqCst)
                || self.cancelled_fids.lock().unwrap().contains(&fid)
            {
                return;
            }
            changed.await;
        }
    }

    /// None means cancellation already emitted the terminal event.
    async fn wait_for_reply<T>(
        &self,
        peer: &Peer,
        mut request: Option<Msg>,
        timeout: Duration,
        reply_name: &str,
        reply: impl Fn() -> Option<T>,
    ) -> Result<Option<T>, WoooshError> {
        let deadline = tokio::time::sleep(timeout);
        tokio::pin!(deadline);
        loop {
            // Register before sending or reading state. notify_waiters stores no permit.
            let notified = self.control_changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.cancelled.load(Ordering::SeqCst) {
                return Ok(None);
            }
            if let Some(msg) = request.take() {
                peer.send_msg(msg);
            }
            if let Some(value) = reply() {
                return Ok(Some(value));
            }
            tokio::select! {
                biased;
                _ = notified => continue,
                reason = peer.conn.closed() => return Err(WoooshError::Connect(reason.to_string())),
                _ = &mut deadline => {
                    return Err(WoooshError::Transfer(format!("timed out waiting for {reply_name}")));
                }
            }
        }
    }
}

struct RecvFileState {
    meta: FileMeta,
    safe_name: String,
    safe_rel: Option<PathBuf>,
    verified_off: u64,
    done: bool,
    ok: Option<bool>,
    hasher: Option<blake3::Hasher>,
    active: bool,
    awaiting_empty_header: bool,
}

struct ActiveReceive<'a> {
    transfer: &'a RecvTransfer,
    fid: u32,
}

impl Drop for ActiveReceive<'_> {
    fn drop(&mut self) {
        let mut files = self.transfer.files.lock().unwrap();
        files.get_mut(&self.fid).unwrap().active = false;
        if self.transfer.cancelled_fids.lock().unwrap().contains(&self.fid) {
            let _ = std::fs::remove_file(self.transfer.dir.join(format!("{}.part", self.fid)));
        }
    }
}

struct RecvTransfer {
    replay_only: bool,
    finalize_lock: tokio::sync::Mutex<()>,
    tid: [u8; 16],
    peer_id: String,
    peer_pubkey: [u8; 32],
    dir: PathBuf,
    /// Authority for `staging/<tid>/ledger.json`; 4 slot streams write it.
    ledger: Mutex<LedgerState>,
    ledger_writer: Mutex<()>,
    files: Mutex<BTreeMap<u32, RecvFileState>>,
    invalid: Mutex<Vec<(u32, String)>>,
    accepted: Mutex<Option<HashSet<u32>>>,
    cancelled: AtomicBool,
    cancelled_fids: Mutex<HashSet<u32>>,
    bytes_this_attempt: AtomicU64,
    started_at: Mutex<Instant>,
    total: u64,
}

struct LedgerState {
    current: Option<Ledger>,
    dirty: bool,
    last_flush: Instant,
}

impl LedgerState {
    fn new(current: Option<Ledger>) -> Self {
        Self { current, dirty: false, last_flush: Instant::now() }
    }
}

impl RecvTransfer {
    fn update_ledger(&self, change: impl FnOnce(&mut Ledger)) -> bool {
        let mut state = self.ledger.lock().unwrap();
        let Some(ledger) = &mut state.current else { return false };
        change(ledger);
        state.dirty = true;
        state.last_flush.elapsed() >= LEDGER_INTERVAL
    }

    fn flush_ledger(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let rt = self.clone();
        tokio::task::spawn_blocking(move || rt.save_ledger())
    }

    fn save_ledger(&self) {
        // Serialize before taking the snapshot, even if the caller is cancelled.
        // Slot streams can still update the authority during encoding and fsync.
        let _writer = self.ledger_writer.lock().unwrap();
        let snapshot = {
            let mut state = self.ledger.lock().unwrap();
            if !state.dirty { return; }
            state.dirty = false;
            state.last_flush = Instant::now();
            state.current.clone().unwrap()
        };
        if let Err(e) = snapshot.save(&self.dir) {
            self.ledger.lock().unwrap().dirty = true;
            log::error!("ledger persist failed for transfer {}: {e}", tid_hex(&self.tid));
        }
    }
}

struct SasState {
    code: u32,
    local_confirmed: bool,
    remote_confirmed: bool,
    created: Instant,
}

pub struct Engine {
    inner: Arc<Inner>,
}

const STAGING_RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const STAGING_RESERVE: u64 = 1 << 30;

fn collect_stale_staging(staging: &Path, cutoff: SystemTime) {
    let Ok(entries) = std::fs::read_dir(staging) else { return };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|ty| ty.is_dir())
            || parse_tid(&entry.file_name().to_string_lossy()).is_err()
        {
            continue;
        }
        let path = entry.path();
        // An unreadable timestamp is insufficient evidence to discard a resume.
        let stale = |entry: std::io::Result<std::fs::DirEntry>| {
            entry.and_then(|e| e.metadata()?.modified()).is_ok_and(|mtime| mtime < cutoff)
        };
        if stale(Ok(entry)) && std::fs::read_dir(&path).is_ok_and(|mut files| files.all(stale)) {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

#[cfg(unix)]
fn staging_available(path: &Path) -> std::io::Result<u64> {
    let stats = rustix::fs::statvfs(path)?;
    Ok(stats.f_bavail.saturating_mul(stats.f_frsize))
}

#[cfg(windows)]
fn staging_available(path: &Path) -> std::io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null_mut;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut available = 0;
    // SAFETY: path is NUL-terminated and the caller-available output is writable.
    if unsafe { GetDiskFreeSpaceExW(path.as_ptr(), &mut available, null_mut(), null_mut()) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(available)
}

fn check_staging_quota(available: u64, needed: u64) -> Result<(), WoooshError> {
    if available < STAGING_RESERVE || needed > available - STAGING_RESERVE {
        return Err(WoooshError::Io(format!(
            "insufficient staging space: {needed} bytes requested, {available} available, 1 GiB reserved"
        )));
    }
    Ok(())
}

#[derive(Default)]
struct OfferLimiter {
    recent: VecDeque<(Instant, [u8; 32], Option<IpAddr>)>,
}

impl OfferLimiter {
    fn admit(&mut self, now: Instant, key: [u8; 32], ip: Option<IpAddr>) -> bool {
        const WINDOW: Duration = Duration::from_secs(60);
        const MAX_TRACKED: usize = 4096;
        while self.recent.front().is_some_and(|(at, ..)| now.duration_since(*at) >= WINDOW) {
            self.recent.pop_front();
        }
        // Never evict live entries to make room for rotating identities.
        if self.recent.len() >= MAX_TRACKED
            || self.recent.iter().filter(|(_, k, _)| *k == key).count() >= 3
            || (ip.is_some() && self.recent.iter().filter(|(_, _, addr)| *addr == ip).count() >= 3)
        {
            return false;
        }
        self.recent.push_back((now, key, ip));
        true
    }
}

struct Inner {
    offer_limiter: Mutex<OfferLimiter>,
    identity: Identity,
    endpoint: quinn::Endpoint,
    rendezvous_url: Mutex<Option<String>>,
    stun_server: Option<String>,
    /// Tests only: never take a direct path.
    force_relay: AtomicBool,
    admission: Admission,
    ticket_pending: Mutex<Option<PendingTicket>>,
    /// The published ticket's session while it is still being set up.
    ticket_task: Mutex<Option<tokio::task::AbortHandle>>,
    local_addr: SocketAddr,
    cfg: Mutex<RuntimeCfg>,
    trust: TrustStore,
    staging: PathBuf,
    events: std::sync::mpsc::Sender<CoreEvent>,
    peers: Mutex<HashMap<String, Arc<Peer>>>,
    qr_pending: Mutex<Option<PendingToken>>,
    sas: Mutex<HashMap<String, SasState>>,
    preparing_sends: Mutex<HashMap<[u8; 16], Arc<PreparingSend>>>,
    sends: Mutex<HashMap<[u8; 16], Arc<SendTransfer>>>,
    // A late resume can follow completion if the shell missed DONE.
    completed_sends: Mutex<VecDeque<Arc<SendTransfer>>>,
    completed_recvs: Mutex<VecDeque<([u8; 16], TransferStats)>>,
    recvs: Mutex<HashMap<[u8; 16], Arc<RecvTransfer>>>,
}

fn tid_hex(tid: &[u8; 16]) -> String {
    hex::encode(tid)
}

fn elapsed_ms(started_at: &Mutex<Instant>) -> u64 {
    started_at
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .elapsed()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

pub fn parse_tid(s: &str) -> Result<[u8; 16], WoooshError> {
    let v = hex::decode(s).map_err(|_| WoooshError::UnknownTransfer(s.into()))?;
    v.try_into().map_err(|_| WoooshError::UnknownTransfer(s.into()))
}

fn guess_mime(name: &str) -> String {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "heic" => "image/heic",
        "webp" => "image/webp",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
    .to_string()
}

fn kind_for_mime(mime: &str) -> FileKind {
    if mime.starts_with("image/") {
        FileKind::Photo
    } else if mime.starts_with("video/") {
        FileKind::Video
    } else {
        FileKind::Document
    }
}

/// Rejections travel as close codes, never frames (§4.1): `close()` discards
/// buffered stream data.
fn close_reason_error(conn: &Conn) -> Option<WoooshError> {
    app_close_error(&conn.close_reason()?)
}

fn app_close_error(err: &ConnErr) -> Option<WoooshError> {
    Some(match err.app_code? {
        close_codes::PAIRING_REQUIRED => WoooshError::PairingRequired,
        close_codes::VERSION_MISMATCH => WoooshError::VersionMismatch,
        close_codes::QR_KEY_MISMATCH => WoooshError::QrKeyMismatch,
        close_codes::KEY_CHANGED => WoooshError::KeyChanged,
        close_codes::TOKEN_INVALID => {
            WoooshError::Pairing("TOKEN_INVALID: pairing token rejected by peer".into())
        }
        close_codes::UNTRUSTED_MSG => WoooshError::Protocol(
            "UNTRUSTED_MSG: peer refused a message not allowed on an untrusted channel".into(),
        ),
        _ => return None,
    })
}

struct PairFailure {
    err: WoooshError,
    /// The key the QR promised; `None` only when the payload did not parse.
    pubkey: Option<[u8; 32]>,
    /// A `PairingResult` was already emitted by the PAIR_REJECT dispatch.
    reported: bool,
}

impl PairFailure {
    fn new(err: WoooshError, pubkey: Option<[u8; 32]>) -> Self {
        Self { err, pubkey, reported: false }
    }

    fn reported(err: WoooshError) -> Self {
        Self { err, pubkey: None, reported: true }
    }
}

/// Typed close-code / key error beats transport error beats bare timeout.
fn connect_error_rank(e: &WoooshError) -> u8 {
    match e {
        WoooshError::Connect(m) if m.starts_with("connect timeout") => 0,
        WoooshError::Connect(_) => 1,
        _ => 2,
    }
}

fn local_ip() -> Option<std::net::IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?; // no packets sent for UDP connect
    s.local_addr().ok().map(|a| a.ip())
}

/// The default-route address first, then every other interface. The default
/// route alone is wrong whenever Wi-Fi has no internet and cellular carries it.
fn local_ips() -> Vec<IpAddr> {
    let mut ips: Vec<IpAddr> = local_ip().into_iter().collect();
    if let Ok(ifs) = if_addrs::get_if_addrs() {
        ips.extend(ifs.into_iter().map(|i| i.ip()));
    }
    ips
}

/// Enough for Wi-Fi, Ethernet and a VPN or bridge or two; each hint makes the QR denser.
const MAX_QR_LAN_HINTS: usize = 6;

fn is_private(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private(),
        // fc00::/7 unique local.
        IpAddr::V6(v6) => (v6.segments()[0] & 0xfe00) == 0xfc00,
    }
}

/// Address hints for a pairing QR (PROTOCOL.md §4.2), best-first. The scanner
/// races them all, so listing every interface is cheap, but the order is still
/// a preference: private (LAN) addresses lead, then `lan_ips` order. Loopback
/// is last: a QR is normally scanned by another device. Only advertise what
/// the bind address makes truthful.
fn pairing_hints(bind_ip: IpAddr, lan_ips: &[IpAddr], port: u16) -> Vec<String> {
    let mut hints: Vec<String> = Vec::new();
    let mut push = |ip: IpAddr| hints.push(SocketAddr::new(ip, port).to_string());
    if bind_ip.is_unspecified() {
        let mut lan: Vec<IpAddr> = lan_ips
            .iter()
            .copied()
            // The socket is single-family: the other family cannot reach it.
            .filter(|ip| ip.is_ipv4() == bind_ip.is_ipv4())
            .filter(|ip| !ip.is_loopback() && !ip.is_unspecified())
            .filter(|ip| match ip {
                IpAddr::V4(v4) => !v4.is_link_local(),
                // Link-local needs a scope ID a peer cannot know.
                IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0) != 0xfe80,
            })
            .collect();
        // Stable: keeps the default route ahead within each group.
        lan.sort_by_key(|ip| !is_private(ip));
        let mut seen = HashSet::new();
        lan.retain(|ip| seen.insert(*ip));
        for ip in lan.into_iter().take(MAX_QR_LAN_HINTS) {
            push(ip);
        }
        push(match bind_ip {
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        });
    } else {
        push(bind_ip);
    }
    hints
}

impl Engine {
    /// Must be called from within a tokio runtime context.
    pub fn new(
        cfg: EngineConfig,
        identity: Identity,
        events: std::sync::mpsc::Sender<CoreEvent>,
    ) -> Result<Arc<Engine>, WoooshError> {
        std::fs::create_dir_all(&cfg.staging_dir)?;
        let trust = TrustStore::open(cfg.trust_store_path.clone())?;
        let endpoint = transport::make_endpoint(&identity, cfg.bind_addr)?;
        let local_addr = endpoint.local_addr().map_err(WoooshError::from)?;
        let inner = Arc::new(Inner {
            identity,
            endpoint,
            local_addr,
            cfg: Mutex::new(RuntimeCfg {
                device_name: cfg.device_name,
                device_type: cfg.device_type,
                visibility: cfg.visibility,
            }),
            trust,
            staging: cfg.staging_dir,
            offer_limiter: Mutex::default(),
            events,
            peers: Mutex::new(HashMap::new()),
            rendezvous_url: Mutex::new(cfg.rendezvous_url),
            stun_server: match cfg.stun_server {
                None => Some(rendezvous::DEFAULT_STUN.to_string()),
                Some(s) if s.is_empty() => None,
                Some(s) => Some(s),
            },
            force_relay: AtomicBool::new(false),
            admission: Admission::new(Some(cfg.trust_store_path.with_file_name("rendezvous.json"))),
            ticket_pending: Mutex::new(None),
            ticket_task: Mutex::new(None),
            qr_pending: Mutex::new(None),
            sas: Mutex::new(HashMap::new()),
            preparing_sends: Mutex::new(HashMap::new()),
            sends: Mutex::new(HashMap::new()),
            completed_sends: Mutex::new(VecDeque::new()),
            completed_recvs: Mutex::new(VecDeque::new()),
            recvs: Mutex::new(HashMap::new()),
        });
        let staging = inner.staging.clone();
        tokio::task::spawn_blocking(move || {
            collect_stale_staging(&staging, SystemTime::now() - STAGING_RETENTION);
        });
        let accept_inner = inner.clone();
        tokio::spawn(async move { accept_inner.accept_loop().await });
        Ok(Arc::new(Engine { inner }))
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.inner.local_addr
    }

    pub fn identity(&self) -> &Identity {
        &self.inner.identity
    }

    pub fn set_visibility(&self, v: Visibility) {
        self.inner.cfg.lock().unwrap().visibility = v;
    }

    pub fn shutdown(&self) {
        self.inner.endpoint.close(close_codes::BYE.into(), b"bye");
        self.end_internet_ticket();
        for (_, prep) in self.inner.preparing_sends.lock().unwrap().drain() {
            prep.cancel();
        }
        // The host stops the runtime immediately after shutdown returns.
        let recvs: Vec<_> = self.inner.recvs.lock().unwrap().values().cloned().collect();
        for rt in recvs {
            rt.save_ledger();
        }
        for peer in self.inner.peers.lock().unwrap().values() {
            if peer.conn.is_internet() {
                peer.conn.close(close_codes::BYE, b"bye");
            }
        }
    }

    pub fn trusted_peers(&self) -> Vec<TrustedPeer> {
        self.inner
            .trust
            .entries()
            .into_iter()
            .map(|(pubkey, e)| TrustedPeer {
                pubkey: pubkey.to_vec(),
                device_id: e.device_id,
                device_name: e.dn,
                device_type: e.dt.as_deref().and_then(DeviceType::from_wire),
                fingerprint: identity::fingerprint_phrase_for(&pubkey),
                paired_at: e.paired_at,
                last_seen: e.last_seen,
            })
            .collect()
    }

    pub fn revoke_peer(&self, pubkey: &[u8; 32]) -> Result<bool, WoooshError> {
        let removed = self.inner.trust.revoke(pubkey)?;
        if removed {
            if let Some(p) = self
                .inner
                .peers
                .lock()
                .unwrap()
                .get(&identity::device_id_string_for(pubkey))
            {
                p.trusted.store(false, Ordering::SeqCst);
            }
        }
        Ok(removed)
    }

    pub fn begin_pairing_qr(&self) -> String {
        let (pending, token) = PendingToken::new();
        *self.inner.qr_pending.lock().unwrap() = Some(pending);
        let hints = pairing_hints(
            self.inner.local_addr.ip(),
            &local_ips(),
            self.inner.local_addr.port(),
        );
        QrPayload {
            version: 1,
            pubkey: self.inner.identity.public_key_bytes(),
            token,
            dn: Some(self.inner.cfg.lock().unwrap().device_name.clone()),
            hints,
            expires_unix: pairing::new_expiry_unix(),
        }
        .encode()
    }

    /// Sender side of QR pairing (PROTOCOL.md §4.2). Every exit must also emit
    /// a `PairingResult`, or the shell's event-driven pairing UI hangs.
    pub async fn pair_with_qr(&self, payload: &str) -> Result<String, WoooshError> {
        match self.pair_with_qr_inner(payload).await {
            Ok(peer_id) => Ok(peer_id),
            Err(f) => {
                if !f.reported {
                    self.inner.emit_pairing_failure(f.pubkey, f.err.to_string());
                }
                Err(f.err)
            }
        }
    }

    async fn pair_with_qr_inner(&self, payload: &str) -> Result<String, PairFailure> {
        let qr = QrPayload::parse(payload).map_err(|e| PairFailure::new(e, None))?;
        let key = qr.pubkey;
        if qr.is_expired() {
            let e = WoooshError::Pairing("QR payload expired".into());
            return Err(PairFailure::new(e, Some(key)));
        }
        let conn = self
            .inner
            .race_connect_qr(&qr.hints, key)
            .await
            .map_err(|e| PairFailure::new(e, Some(key)))?;
        let peer = self
            .inner
            .clone()
            .run_connection(conn, true)
            .await
            .map_err(|e| PairFailure::new(e, Some(key)))?;

        self.redeem_pair_token(peer, qr.token, key, None).await
    }

    /// §4.2 steps 3–4; LAN QR and internet tickets must never drift apart.
    async fn redeem_pair_token(
        &self,
        peer: Arc<Peer>,
        token: [u8; 32],
        key: [u8; 32],
        ticket_id: Option<String>,
    ) -> Result<String, PairFailure> {
        let (tx, rx) = oneshot::channel();
        *peer.pair_waiter.lock().unwrap() = Some(PairWaiter { tx, ticket_id });
        peer.send_msg(Msg::PairRequest { token: Some(token.to_vec()) });
        // A rejecting peer's close discards the buffered PAIR_REJECT frame, so
        // race the two or a rejection reads as a timeout.
        let conn = peer.conn.clone();
        let outcome = tokio::time::timeout(PAIR_REPLY_TIMEOUT, async move {
            tokio::select! {
                reply = rx => Ok(reply),
                closed = conn.closed() => Err(closed),
            }
        })
        .await;
        // A leftover waiter would be resolved by a later reply.
        if !matches!(outcome, Ok(Ok(Ok(_)))) {
            peer.pair_waiter.lock().unwrap().take();
        }
        match outcome {
            Ok(Ok(Ok(true))) => Ok(peer.device_id.clone()),
            // The PAIR_REJECT frame arrived, so `dispatch` already emitted.
            Ok(Ok(Ok(false))) => Err(PairFailure::reported(WoooshError::Pairing(
                "pairing rejected".into(),
            ))),
            Ok(Ok(Err(_))) => Err(PairFailure::new(
                WoooshError::Pairing("pairing aborted locally".into()),
                Some(key),
            )),
            Ok(Err(closed)) => Err(PairFailure::new(
                app_close_error(&closed).unwrap_or_else(|| {
                    WoooshError::Pairing(format!("connection closed while pairing: {closed}"))
                }),
                Some(key),
            )),
            Err(_) => Err(PairFailure::new(
                WoooshError::Pairing("timed out waiting for PAIR_ACCEPT".into()),
                Some(key),
            )),
        }
    }

    /// **The publisher is the sender** (PROTOCOL.md §9.3), inverting the LAN
    /// OFFER rule. Returns once this device is admitted to the room, so a
    /// refused admission is reported before a code is shown.
    pub async fn begin_internet_ticket(&self) -> Result<String, WoooshError> {
        let base = self.inner.rendezvous_base()?;
        self.end_internet_ticket();
        let room_id: [u8; 16] = rand::random();
        let room = RoomConn::open(&base, &room_id, Role::Pub, &self.inner.admission).await?;
        let (pending, token) = PendingToken::new();
        *self.inner.ticket_pending.lock().unwrap() = Some(PendingTicket {
            token: pending,
            ticket_id: hex::encode(room_id),
        });
        let inner = self.inner.clone();
        let opts = inner.session_options(inet::TICKET_TTL);
        let task = tokio::spawn(async move {
            let session = match rendezvous::establish(room, &inner.identity, inet::room_key(&token), QuicRole::Server, opts).await {
                Ok(s) => s,
                Err(e) => {
                    log::info!("ticket session ended before connecting: {e}");
                    return;
                }
            };
            if matches!(inner.cfg.lock().unwrap().visibility, Visibility::Off) {
                session.conn.close(close_codes::BYE.into(), b"bye");
                return;
            }
            // Detached: withdrawing the ticket later must not cut a transfer
            // that is already running on it.
            tokio::spawn(async move {
                if let Err(e) = inner.clone().run_connection(Conn::net(session), false).await {
                    log::debug!("incoming internet connection ended: {e}");
                }
            });
        });
        *self.inner.ticket_task.lock().unwrap() = Some(task.abort_handle());
        let ticket = NetTicket {
            version: inet::TICKET_VERSION,
            node_id: self.inner.identity.public_key_bytes(),
            token,
            room: room_id,
            dn: Some(self.inner.cfg.lock().unwrap().device_name.clone()),
            expires_unix: inet::new_expiry_unix(),
        };
        Ok(ticket.encode())
    }

    /// DESIGN.md §9.1. `None` = this build's default service, `Some("")` =
    /// internet sharing off, otherwise a self-deployed Worker. Invalidates any
    /// outstanding ticket, whose room lives on the old service.
    pub fn set_rendezvous_url(&self, url: Option<String>) -> Result<(), WoooshError> {
        if let Some(u) = url.as_deref().filter(|u| !u.is_empty()) {
            let ok = ["https://", "http://", "wss://", "ws://"].iter().any(|p| u.starts_with(p));
            if !ok {
                return Err(WoooshError::InvalidArgument(format!("rendezvous url {u}: unsupported scheme")));
            }
        }
        *self.inner.rendezvous_url.lock().unwrap() = url;
        self.end_internet_ticket();
        Ok(())
    }

    /// Platform proof for rendezvous admission (PROTOCOL.md §9.2).
    pub fn set_attestor(&self, attestor: Option<Arc<dyn crate::api::Attestor>>) {
        self.inner.admission.set_attestor(attestor);
    }

    /// Tests only: refuse every direct path so the relay carries the session.
    pub fn set_force_relay(&self, on: bool) {
        self.inner.force_relay.store(on, Ordering::SeqCst);
    }

    /// A ticket the user stopped expecting must stop working immediately.
    pub fn end_internet_ticket(&self) {
        *self.inner.ticket_pending.lock().unwrap() = None;
        if let Some(t) = self.inner.ticket_task.lock().unwrap().take() {
            t.abort();
        }
    }

    pub async fn redeem_ticket(&self, ticket: &str) -> Result<String, WoooshError> {
        match self.redeem_ticket_inner(ticket).await {
            Ok(peer_id) => Ok(peer_id),
            Err(f) => {
                if !f.reported {
                    self.inner.emit_pairing_failure(f.pubkey, f.err.to_string());
                }
                Err(f.err)
            }
        }
    }

    async fn redeem_ticket_inner(&self, ticket: &str) -> Result<String, PairFailure> {
        let t = NetTicket::parse(ticket).map_err(|e| PairFailure::new(e, None))?;
        let key = t.node_id;
        if t.is_expired() {
            return Err(PairFailure::new(
                WoooshError::Pairing("ticket expired".into()),
                Some(key),
            ));
        }
        let fail = |e: WoooshError| PairFailure::new(e, Some(key));
        let base = self.inner.rendezvous_base().map_err(fail)?;
        let room = RoomConn::open(&base, &t.room, Role::Redeem, &self.inner.admission)
            .await
            .map_err(fail)?;
        let opts = self.inner.session_options(REDEEM_PEER_WAIT);
        let mut presented = None;
        let session = match rendezvous::session::establish_with_seen_key(
            room,
            &self.inner.identity,
            inet::room_key(&t.token),
            QuicRole::Client { expected_key: Some(key) },
            opts,
            &mut presented,
        )
        .await
        {
            Ok(s) => s,
            Err(WoooshError::KeyChanged) => {
                self.inner.emit(CoreEvent::KeyChanged {
                    peer_id: identity::device_id_string_for(&key),
                    expected_pubkey: key.to_vec(),
                    presented_pubkey: presented.map(|k| k.to_vec()),
                });
                return Err(fail(WoooshError::KeyChanged));
            }
            Err(e) => return Err(fail(e)),
        };
        let conn = Conn::net(session);
        // Pinning must never be implicit in someone else's library (§4.5).
        let presented = conn.peer_pubkey().map_err(fail)?;
        if presented != key {
            conn.close(close_codes::KEY_CHANGED, b"KEY_CHANGED");
            self.inner.emit(CoreEvent::KeyChanged {
                peer_id: identity::device_id_string_for(&key),
                expected_pubkey: key.to_vec(),
                presented_pubkey: Some(presented.to_vec()),
            });
            return Err(PairFailure::new(WoooshError::KeyChanged, Some(key)));
        }
        let peer = self.inner.clone().run_connection(conn, true).await.map_err(fail)?;
        self.redeem_pair_token(peer, t.token, key, Some(hex::encode(t.room))).await
    }

    pub async fn connect_peer(
        &self,
        addr: &str,
        expected_pubkey: Option<[u8; 32]>,
    ) -> Result<String, WoooshError> {
        let peer = self.inner.connect_to(addr, expected_pubkey).await?;
        Ok(peer.device_id.clone())
    }

    pub fn request_sas_pairing(&self, peer_id: &str) -> Result<(), WoooshError> {
        let peer = self.inner.get_peer(peer_id)?;
        let code = transport::derive_sas(&peer.conn)?;
        self.inner.new_sas_entry(&peer, code);
        peer.send_msg(Msg::PairRequest { token: None });
        Ok(())
    }

    pub fn confirm_sas(&self, peer_id: &str, accepted: bool) -> Result<(), WoooshError> {
        let peer = self.inner.get_peer(peer_id)?;
        if !accepted {
            self.inner.sas.lock().unwrap().remove(peer_id);
            peer.send_msg(Msg::PairReject);
            self.inner.emit(CoreEvent::PairingResult {
                peer_id: peer_id.to_string(),
                peer_pubkey: peer.pubkey.to_vec(),
                fingerprint: peer.fingerprint(),
                success: false,
                message: Some("rejected locally".into()),
            });
            return Ok(());
        }
        let finalize = {
            let mut sas = self.inner.sas.lock().unwrap();
            let entry = sas
                .get_mut(peer_id)
                .ok_or_else(|| WoooshError::Pairing("no SAS pairing in progress".into()))?;
            entry.local_confirmed = true;
            entry.remote_confirmed
        };
        peer.send_msg(Msg::PairConfirm);
        if finalize {
            self.inner.finalize_sas(&peer);
        }
        Ok(())
    }

    /// Tests only: current SAS code for a peer.
    pub fn sas_code(&self, peer_id: &str) -> Option<u32> {
        self.inner.sas.lock().unwrap().get(peer_id).map(|s| s.code)
    }

    pub async fn send(
        &self,
        peer_id: &str,
        files: Vec<PathBuf>,
    ) -> Result<String, WoooshError> {
        if files.is_empty() {
            return Err(WoooshError::InvalidArgument("no files".into()));
        }
        let peer = self.inner.get_peer(peer_id)?;
        let tid: [u8; 16] = rand::random();
        let prep = PreparingSend::new();
        self.inner.preparing_sends.lock().unwrap().insert(tid, prep.clone());
        let inner = self.inner.clone();
        let peer_id_owned = peer_id.to_string();
        tokio::spawn(async move {
            if let Err(e) = inner.clone().run_send(tid, peer, files, prep.clone()).await {
                let still_preparing = inner.preparing_sends.lock().unwrap().remove(&tid).is_some();
                if still_preparing && !prep.is_cancelled() {
                    // Preparation failed before there was a transfer to resume.
                    inner.emit(CoreEvent::TransferError {
                        transfer_id: tid_hex(&tid),
                        error: e.to_string(),
                        resumable: false,
                    });
                    log::warn!("send to {peer_id_owned} failed: {e}");
                }
            }
        });
        Ok(tid_hex(&tid))
    }

    pub async fn resume_transfer(&self, peer_id: &str, tid: [u8; 16]) -> Result<(), WoooshError> {
        let peer = self.inner.get_peer(peer_id)?;
        let mut sends = self.inner.sends.lock().unwrap();
        let previous = sends.get(&tid).cloned().or_else(|| {
            let mut recent = self.inner.completed_sends.lock().unwrap();
            let index = recent.iter().position(|st| st.tid == tid)?;
            recent.remove(index)
        }).ok_or_else(|| WoooshError::UnknownTransfer(tid_hex(&tid)))?;
        // A retry can supersede an attempt still waiting for DONE.
        previous.cancel();
        let st = SendTransfer::new(tid, previous.peer_id.clone(), previous.files.clone(), previous.total);
        sends.insert(tid, st.clone());
        let inner = self.inner.clone();
        tokio::spawn(async move {
            if let Err(e) = inner.clone().run_resume(st.clone(), peer).await {
                inner.send_failed(&st, e);
            }
        });
        Ok(())
    }

    pub fn respond_to_offer(&self, tid: [u8; 16], accept: Vec<u32>) -> Result<(), WoooshError> {
        self.inner.respond_to_offer(tid, accept)
    }

    pub fn cancel(&self, tid: [u8; 16], fid: Option<u32>) -> Result<(), WoooshError> {
        let inner = &self.inner;
        if let Some(fid) = fid {
            return inner.cancel_file(tid, fid, None)
                .ok_or_else(|| WoooshError::UnknownTransfer(tid_hex(&tid)));
        }
        let notify_peer = {
            // Lock sends before preparing_sends, matching the handoff in run_send.
            let mut sends = inner.sends.lock().unwrap();
            if let Some(st) = sends.remove(&tid) {
                st.cancel();
                Some((!st.failed.load(Ordering::SeqCst)).then(|| st.peer_id.clone()))
            } else if let Some(prep) = inner.preparing_sends.lock().unwrap().remove(&tid) {
                prep.cancel();
                Some(None)
            } else {
                None
            }
        };
        let peer_id = match notify_peer {
            Some(peer_id) => peer_id,
            None => {
                let rt = inner
                    .recvs
                    .lock()
                    .unwrap()
                    .remove(&tid)
                    .ok_or_else(|| WoooshError::UnknownTransfer(tid_hex(&tid)))?;
                rt.cancelled.store(true, Ordering::SeqCst);
                rt.flush_ledger();
                Some(rt.peer_id.clone())
            }
        };
        if let Some(peer_id) = peer_id {
            if let Ok(peer) = inner.get_peer(&peer_id) {
                peer.send_msg(Msg::Cancel { tid, fid });
            }
        }
        inner.emit(CoreEvent::TransferError {
            transfer_id: tid_hex(&tid),
            error: "cancelled".into(),
            resumable: false,
        });
        Ok(())
    }

    pub fn transfer_stats(&self, tid: &[u8; 16]) -> Option<TransferStats> {
        let active = self.inner.sends.lock().unwrap().get(tid).cloned();
        if let Some(st) = active.or_else(|| {
            self.inner.completed_sends.lock().unwrap().iter().find(|st| &st.tid == tid).cloned()
        }) {
            return Some(TransferStats {
                is_sender: true,
                bytes_this_attempt: st.bytes_this_attempt.load(Ordering::SeqCst),
                resumed_from: st.resumed_from.load(Ordering::SeqCst),
                total: st.total,
            });
        }
        if let Some(rt) = self.inner.recvs.lock().unwrap().get(tid) {
            return Some(TransferStats {
                is_sender: false,
                bytes_this_attempt: rt.bytes_this_attempt.load(Ordering::SeqCst),
                resumed_from: 0,
                total: rt.total,
            });
        }
        self.inner.completed_recvs.lock().unwrap().iter()
            .find_map(|(id, stats)| (id == tid).then_some(*stats))
    }

    /// Tests only: push a raw control message to a connected peer.
    pub fn debug_send_control(&self, peer_id: &str, msg: Msg) -> Result<(), WoooshError> {
        self.inner.get_peer(peer_id)?.send_msg(msg);
        Ok(())
    }

    /// Tests only: true if the connection to `peer_id` is still open.
    pub fn peer_connected(&self, peer_id: &str) -> bool {
        self.inner
            .peers
            .lock()
            .unwrap()
            .get(peer_id)
            .map(|p| p.conn.close_reason().is_none())
            .unwrap_or(false)
    }
}

impl Inner {
    fn emit(&self, ev: CoreEvent) {
        let _ = self.events.send(ev);
    }

    /// Shells tell the user up front when only small files can be sent
    /// (PROTOCOL.md §9.6), and again if punching succeeds late.
    fn report_route(self: &Arc<Self>, conn: &Conn, peer_id: &str) {
        let relayed = !conn.is_direct();
        self.emit(CoreEvent::PeerRoute { peer_id: peer_id.to_string(), relayed });
        if !relayed {
            return;
        }
        let inner = self.clone();
        let conn = conn.clone();
        let peer_id = peer_id.to_string();
        tokio::spawn(async move {
            if conn.wait_for_direct(DIRECT_PATH_TIMEOUT).await && conn.close_reason().is_none() {
                inner.emit(CoreEvent::PeerRoute { peer_id, relayed: false });
            }
        });
    }

    /// Without a terminal event the shell's pairing sheet spins forever.
    fn emit_pairing_failure(&self, pubkey: Option<[u8; 32]>, message: String) {
        let (peer_id, peer_pubkey, fingerprint) = match pubkey {
            Some(k) => (
                identity::device_id_string_for(&k),
                k.to_vec(),
                identity::fingerprint_phrase_for(&k),
            ),
            // Payload did not parse: no peer identity to name.
            None => (String::new(), Vec::new(), String::new()),
        };
        self.emit(CoreEvent::PairingResult {
            peer_id,
            peer_pubkey,
            fingerprint,
            success: false,
            message: Some(message),
        });
    }

    fn get_peer(&self, peer_id: &str) -> Result<Arc<Peer>, WoooshError> {
        self.peers
            .lock()
            .unwrap()
            .get(peer_id)
            .cloned()
            .ok_or_else(|| WoooshError::UnknownPeer(peer_id.to_string()))
    }

    fn rendezvous_base(&self) -> Result<String, WoooshError> {
        match self.rendezvous_url.lock().unwrap().clone() {
            Some(u) if u.is_empty() => Err(WoooshError::RendezvousUnavailable("internet sharing is off".into())),
            Some(u) => Ok(u),
            None => rendezvous::default_url()
                .map(String::from)
                .ok_or_else(|| WoooshError::RendezvousUnavailable("this build has no rendezvous service configured".into())),
        }
    }

    fn session_options(&self, wait_for_peer: Duration) -> rendezvous::Options {
        rendezvous::Options {
            stun: self.stun_server.clone(),
            wait_for_peer,
            force_relay: self.force_relay.load(Ordering::SeqCst),
        }
    }

    async fn accept_loop(self: Arc<Self>) {
        while let Some(incoming) = self.endpoint.accept().await {
            let inner = self.clone();
            tokio::spawn(async move {
                let vis = inner.cfg.lock().unwrap().visibility.clone();
                if matches!(vis, Visibility::Off) {
                    incoming.refuse();
                    return;
                }
                match incoming.await {
                    Ok(conn) => {
                        if let Err(e) = inner.clone().run_connection(Conn::lan(conn), false).await {
                            log::debug!("incoming connection ended: {e}");
                        }
                    }
                    Err(e) => log::debug!("handshake failed: {e}"),
                }
            });
        }
    }

    async fn connect_to(
        self: &Arc<Self>,
        addr: &str,
        expected_pubkey: Option<[u8; 32]>,
    ) -> Result<Arc<Peer>, WoooshError> {
        let conn = self
            .connect_quic(addr, expected_pubkey, false, CONNECT_TIMEOUT)
            .await?;
        self.clone().run_connection(conn, true).await
    }

    /// A dead hint is indistinguishable from a slow one until it times out, so
    /// serial dialling costs a full timeout per dead entry. Never make this
    /// serial again. Only the handshake is raced, so the single-use token is
    /// redeemed once.
    async fn race_connect_qr(
        self: &Arc<Self>,
        hints: &[String],
        expected_pubkey: [u8; 32],
    ) -> Result<Conn, WoooshError> {
        let no_hints = || WoooshError::Connect("no hints in QR payload".into());
        if hints.is_empty() {
            return Err(no_hints());
        }
        let mut set = tokio::task::JoinSet::new();
        for (idx, hint) in hints.iter().enumerate() {
            let inner = self.clone();
            let hint = hint.clone();
            set.spawn(async move {
                let r = inner
                    .connect_quic(&hint, Some(expected_pubkey), true, PAIR_CONNECT_TIMEOUT)
                    .await;
                (idx, r)
            });
        }
        let mut winner: Option<Conn> = None;
        let mut best: Option<(usize, WoooshError)> = None;
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok((_, Ok(conn))) => {
                    winner = Some(conn);
                    break;
                }
                Ok((idx, Err(e))) => {
                    let better = match &best {
                        None => true,
                        Some((bi, be)) => {
                            let (r, br) = (connect_error_rank(&e), connect_error_rank(be));
                            // Tie: report the earlier, better-ranked hint.
                            r > br || (r == br && idx < *bi)
                        }
                    };
                    if better {
                        best = Some((idx, e));
                    }
                }
                Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
                Err(_) => {}
            }
        }
        // Two hints can reach the same device; hang up on late winners.
        set.abort_all();
        while let Some(joined) = set.join_next().await {
            if let Ok((_, Ok(conn))) = joined {
                conn.close(close_codes::BYE, b"bye");
            }
        }
        match winner {
            Some(conn) => Ok(conn),
            None => Err(best.map(|(_, e)| e).unwrap_or_else(no_hints)),
        }
    }

    /// Separate from `connect_to` so pairing races only the handshake.
    async fn connect_quic(
        self: &Arc<Self>,
        addr: &str,
        expected_pubkey: Option<[u8; 32]>,
        qr_context: bool,
        connect_timeout: Duration,
    ) -> Result<Conn, WoooshError> {
        let sockaddr: SocketAddr = tokio::net::lookup_host(addr)
            .await
            .map_err(|e| WoooshError::Connect(format!("resolve {addr}: {e}")))?
            .next()
            .ok_or_else(|| WoooshError::Connect(format!("no address for {addr}")))?;
        // Pinning must not depend on the shell passing the right argument
        // (§4.5): fall back to the identity last seen at this exact `ip:port`.
        let expected_pubkey = match expected_pubkey {
            Some(k) => Some(k),
            None => {
                let from_store = self.trust.pinned_key_for_addr(&sockaddr.to_string());
                if from_store.is_some() {
                    log::debug!("pinning {sockaddr} from the trust store (no key supplied)");
                }
                from_store
            }
        };
        let (cfg, seen_key) = transport::client_config(&self.identity, expected_pubkey)?;
        let connecting = self
            .endpoint
            .connect_with(cfg, sockaddr, "wooosh")
            .map_err(|e| WoooshError::Connect(e.to_string()))?;
        let conn = match tokio::time::timeout(connect_timeout, connecting)
            .await
            .map_err(|_| WoooshError::Connect(format!("connect timeout to {addr}")))?
        {
            Ok(c) => c,
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("WOOOSH_KEY_MISMATCH") {
                    if qr_context {
                        return Err(WoooshError::QrKeyMismatch);
                    }
                    let presented = *seen_key.lock().unwrap_or_else(|e| e.into_inner());
                    self.emit(CoreEvent::KeyChanged {
                        peer_id: expected_pubkey
                            .map(|k| identity::device_id_string_for(&k))
                            .unwrap_or_default(),
                        expected_pubkey: expected_pubkey.map(|k| k.to_vec()).unwrap_or_default(),
                        presented_pubkey: presented.map(|k| k.to_vec()),
                    });
                    return Err(WoooshError::KeyChanged);
                }
                return Err(app_close_error(&ConnErr::from(e)).unwrap_or(WoooshError::Connect(msg)));
            }
        };
        Ok(Conn::lan(conn))
    }

    async fn run_connection(
        self: Arc<Self>,
        conn: Conn,
        is_client: bool,
    ) -> Result<Arc<Peer>, WoooshError> {
        let pubkey = conn.peer_pubkey()?;
        let device_id = identity::device_id_string_for(&pubkey);
        let trusted = self.trust.contains(&pubkey);

        let (mut send, mut recv) = if is_client {
            conn.open_bi().await.map_err(|e| WoooshError::Connect(e.to_string()))?
        } else {
            tokio::time::timeout(HELLO_TIMEOUT, conn.accept_bi())
                .await
                .map_err(|_| WoooshError::Connect("timeout waiting for control stream".into()))?
                .map_err(|e| WoooshError::Connect(e.to_string()))?
        };

        let hello = {
            let cfg = self.cfg.lock().unwrap();
            Msg::Hello {
                v: PROTOCOL_VERSION,
                device_id: self.identity.device_id().to_vec(),
                dn: cfg.device_name.clone(),
                dt: cfg.device_type.clone(),
                caps: vec![],
            }
        };
        // HELLO (PROTOCOL.md §4.1): answering before deciding to keep the
        // connection leaks the display name and races the CONNECTION_CLOSE.
        if is_client {
            write_frame(&mut send, &hello).await?;
        }
        let peer_hello = match tokio::time::timeout(HELLO_TIMEOUT, read_frame(&mut recv)).await {
            Err(_) => return Err(WoooshError::Connect("timeout waiting for HELLO".into())),
            Ok(Err(e)) => return Err(close_reason_error(&conn).unwrap_or(e)),
            Ok(Ok(None)) => {
                return Err(close_reason_error(&conn).unwrap_or_else(|| {
                    WoooshError::Protocol("stream closed before HELLO".into())
                }))
            }
            Ok(Ok(Some(m))) => m,
        };
        let (peer_dn, peer_dt, peer_v, claimed_device_id) = match &peer_hello {
            Msg::Hello { v, dn, dt, device_id, .. } => {
                (dn.clone(), dt.clone(), *v, device_id.clone())
            }
            _ => {
                conn.close(close_codes::VERSION_MISMATCH, b"expected HELLO");
                return Err(WoooshError::Protocol("first message was not HELLO".into()));
            }
        };
        if peer_v < 1 {
            conn.close(close_codes::VERSION_MISMATCH, b"no common version");
            return Err(WoooshError::VersionMismatch);
        }
        // Identity binding (§4.1.1): the HELLO DeviceID must derive from the
        // proven key; claiming a pinned identity is KEY_CHANGED (§4.5).
        if !claimed_device_id.is_empty()
            && claimed_device_id.as_slice() != identity::device_id_for(&pubkey).as_slice()
        {
            let claimed = <[u8; 16]>::try_from(claimed_device_id.as_slice())
                .map(|id| identity::render_device_id(&id))
                .unwrap_or_default();
            conn.close(close_codes::KEY_CHANGED, b"KEY_CHANGED");
            if let Some(pinned) = self.trust.pinned_key_for_device_id(&claimed) {
                self.emit(CoreEvent::KeyChanged {
                    peer_id: claimed,
                    expected_pubkey: pinned.to_vec(),
                    presented_pubkey: Some(pubkey.to_vec()),
                });
                return Err(WoooshError::KeyChanged);
            }
            return Err(WoooshError::Protocol(
                "HELLO device_id does not match the presented certificate key".into(),
            ));
        }

        if !is_client && !trusted {
            let vis = self.cfg.lock().unwrap().visibility.clone();
            // A live ticket or a displayed QR is an invitation; the token
            // needs a chance (§4.2). Untrusted peers stay limited to pairing.
            let invited = if conn.is_internet() {
                self.ticket_pending.lock().unwrap().is_some()
            } else {
                self.qr_pending.lock().unwrap().as_ref().is_some_and(PendingToken::is_live)
            };
            if matches!(vis, Visibility::PairedOnly) && !invited {
                conn.close(close_codes::PAIRING_REQUIRED, b"PAIRING_REQUIRED");
                return Err(WoooshError::PairingRequired);
            }
        }
        if !is_client {
            write_frame(&mut send, &hello).await?;
        }

        if trusted {
            // Lets a later connect_peer(addr, None) re-apply the pin (§4.5).
            // Skipped for internet connections: a relayed address would
            // mis-pin a LAN dial.
            if let Some(addr) = conn.remote_address() {
                self.trust.note_addr(&pubkey, &addr.to_string());
            }
        }

        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let peer = Arc::new(Peer {
            conn: conn.clone(),
            pubkey,
            device_id: device_id.clone(),
            trusted: AtomicBool::new(trusted),
            ticket_auth: Mutex::new(None),
            dn: Mutex::new(peer_dn.clone()),
            dt: Mutex::new(peer_dt.clone()),
            pair_waiter: Mutex::new(None),
            out_tx,
        });
        self.peers.lock().unwrap().insert(device_id.clone(), peer.clone());
        self.emit(CoreEvent::PeerConnected {
            peer_id: device_id.clone(),
            peer_pubkey: pubkey.to_vec(),
            device_name: peer_dn,
            device_type: DeviceType::from_wire(&peer_dt),
            fingerprint: identity::fingerprint_phrase_for(&pubkey),
            trusted,
        });
        if conn.is_internet() {
            self.report_route(&conn, &device_id);
        }

        tokio::spawn(write_loop(send, out_rx));
        {
            let inner = self.clone();
            let peer = peer.clone();
            tokio::spawn(async move {
                if let Err(e) = inner.clone().control_read_loop(peer.clone(), recv).await {
                    log::debug!("control loop for {} ended: {e}", peer.device_id);
                }
            });
        }
        {
            let inner = self.clone();
            let peer = peer.clone();
            tokio::spawn(async move { inner.uni_accept_loop(peer).await });
        }
        {
            let inner = self.clone();
            let peer = peer.clone();
            tokio::spawn(async move {
                let reason = peer.conn.closed().await;
                let mut peers = inner.peers.lock().unwrap();
                if peers.get(&peer.device_id).is_some_and(|cur| Arc::ptr_eq(cur, &peer)) {
                    peers.remove(&peer.device_id);
                    inner.emit(CoreEvent::PeerDisconnected { peer_id: peer.device_id.clone() });
                }
                drop(peers);
                // A disconnect between pipelined frames has no active file to flush.
                let recvs = inner.recvs.lock().unwrap();
                for rt in recvs.values().filter(|rt| rt.peer_id == peer.device_id) {
                    rt.flush_ledger();
                }
                log::debug!("peer {} disconnected: {reason}", peer.device_id);
            });
        }
        Ok(peer)
    }

    async fn control_read_loop(
        self: Arc<Self>,
        peer: Arc<Peer>,
        mut recv: RecvStream,
    ) -> Result<(), WoooshError> {
        loop {
            let Some(msg) = read_frame(&mut recv).await? else {
                return Ok(());
            };
            self.dispatch(&peer, msg).await?;
        }
    }

    fn untrusted_violation(&self, peer: &Peer, what: &str) {
        log::warn!("untrusted peer {} sent {what}; closing", peer.device_id);
        peer.conn
            .close(close_codes::UNTRUSTED_MSG, b"message not allowed on untrusted channel");
    }

    async fn dispatch(self: &Arc<Self>, peer: &Arc<Peer>, msg: Msg) -> Result<(), WoooshError> {
        let trusted = peer.trusted.load(Ordering::SeqCst);
        match msg {
            Msg::Hello { .. } => {} // late HELLO: ignore
            Msg::Bye => peer.conn.close(close_codes::BYE, b"bye"),
            Msg::Unknown { t } => peer.send_msg(Msg::ErrUnsupported { t }),
            Msg::ErrUnsupported { t } => {
                log::warn!("peer {} does not support message t={t}", peer.device_id)
            }

            Msg::PairRequest { token: Some(token) } => {
                // A token only redeems on the transport it was issued for.
                if peer.conn.is_internet() {
                    let redeemed_id = {
                        let mut pending = self.ticket_pending.lock().unwrap();
                        if pending.as_mut().is_some_and(|p| p.token.redeem(&token)) {
                            pending.take().map(|p| p.ticket_id)
                        } else {
                            None
                        }
                    };
                    if let Some(ticket_id) = redeemed_id {
                        *peer.ticket_auth.lock().unwrap() = Some(TicketAuth {
                            ticket_id: ticket_id.clone(),
                            published: true,
                        });
                        peer.send_msg(Msg::PairAccept);
                        self.emit(CoreEvent::TicketRedeemed {
                            peer_id: peer.device_id.clone(),
                            peer_pubkey: peer.pubkey.to_vec(),
                            device_name: peer.dn.lock().unwrap().clone(),
                            ticket_id,
                            published: true,
                        });
                    } else {
                        peer.send_msg(Msg::PairReject);
                        peer.conn.close(close_codes::TOKEN_INVALID, b"TOKEN_INVALID");
                    }
                } else {
                    let ok = {
                        let mut pending = self.qr_pending.lock().unwrap();
                        let ok = pending.as_mut().map(|p| p.redeem(&token)).unwrap_or(false);
                        if ok {
                            *pending = None;
                        }
                        ok
                    };
                    if ok {
                        let dn = self.pin_peer(peer)?;
                        peer.send_msg(Msg::PairAccept);
                        self.emit(CoreEvent::PairingResult {
                            peer_id: peer.device_id.clone(),
                            peer_pubkey: peer.pubkey.to_vec(),
                            fingerprint: peer.fingerprint(),
                            success: true,
                            message: Some(dn),
                        });
                    } else {
                        peer.send_msg(Msg::PairReject);
                        peer.conn.close(close_codes::TOKEN_INVALID, b"TOKEN_INVALID");
                    }
                }
            }
            Msg::PairRequest { token: None } => {
                let code = transport::derive_sas(&peer.conn)?;
                self.new_sas_entry(peer, code);
            }
            Msg::PairAccept => {
                let Some(waiter) = peer.pair_waiter.lock().unwrap().take() else {
                    if !trusted {
                        self.untrusted_violation(peer, "PAIR_ACCEPT");
                    }
                    return Ok(());
                };
                if !peer.conn.is_internet() {
                    let dn = self.pin_peer(peer)?;
                    let _ = waiter.tx.send(true);
                    self.emit(CoreEvent::PairingResult {
                        peer_id: peer.device_id.clone(),
                        peer_pubkey: peer.pubkey.to_vec(),
                        fingerprint: peer.fingerprint(),
                        success: true,
                        message: Some(dn),
                    });
                    return Ok(());
                }
                let ticket_id = waiter.ticket_id.unwrap_or_default();
                *peer.ticket_auth.lock().unwrap() = Some(TicketAuth {
                    ticket_id: ticket_id.clone(),
                    published: false,
                });
                let _ = waiter.tx.send(true);
                self.emit(CoreEvent::TicketRedeemed {
                    peer_id: peer.device_id.clone(),
                    peer_pubkey: peer.pubkey.to_vec(),
                    device_name: peer.dn.lock().unwrap().clone(),
                    ticket_id,
                    published: false,
                });
            }
            Msg::PairConfirm => {
                let finalize = {
                    let mut sas = self.sas.lock().unwrap();
                    match sas.get_mut(&peer.device_id) {
                        Some(e) => {
                            e.remote_confirmed = true;
                            e.local_confirmed
                        }
                        None => false,
                    }
                };
                if finalize {
                    self.finalize_sas(peer);
                }
            }
            Msg::PairReject => {
                self.sas.lock().unwrap().remove(&peer.device_id);
                if let Some(waiter) = peer.pair_waiter.lock().unwrap().take() {
                    let _ = waiter.tx.send(false);
                }
                self.emit(CoreEvent::PairingResult {
                    peer_id: peer.device_id.clone(),
                    peer_pubkey: peer.pubkey.to_vec(),
                    fingerprint: peer.fingerprint(),
                    success: false,
                    message: Some("rejected by peer".into()),
                });
            }

            Msg::Offer { tid, files, .. } => {
                let vis = self.cfg.lock().unwrap().visibility.clone();
                // §9.4: `trusted` is false even for a legitimate transfer.
                let invited = peer.is_ticket_authorized();
                if !trusted && !invited && !matches!(vis, Visibility::Everyone) {
                    peer.conn.close(close_codes::PAIRING_REQUIRED, b"PAIRING_REQUIRED");
                    return Ok(());
                }
                self.handle_offer(peer, tid, files, !trusted && !invited)?;
            }
            Msg::Decision { tid, accept } => {
                let st = self.sends.lock().unwrap().get(&tid).cloned();
                match st {
                    // Honored even untrusted (accept-once, PROTOCOL.md §4.4).
                    Some(st) if st.peer_id == peer.device_id => {
                        *st.accepted.lock().unwrap() = Some(accept);
                        st.control_changed.notify_waiters();
                    }
                    _ => {
                        if !trusted {
                            self.untrusted_violation(peer, "DECISION");
                        }
                    }
                }
            }
            Msg::ResumeQ { tid } => {
                if !trusted {
                    // Untrusted channels carry only HELLO / PAIR_* / OFFER
                    // (§4.1); accept-once cannot resume.
                    self.untrusted_violation(peer, "RESUME_Q");
                    return Ok(());
                }
                self.clone().handle_resume_q(peer, tid).await?;
            }
            Msg::ResumeA { tid, have } => {
                let st = self.sends.lock().unwrap().get(&tid).cloned();
                match st {
                    Some(st) if st.peer_id == peer.device_id => {
                        let mut offsets = st.offsets.lock().unwrap();
                        let mut resumed = 0u64;
                        for h in have {
                            resumed += h.verified_off;
                            offsets.insert(h.fid, h.verified_off);
                        }
                        drop(offsets);
                        st.resumed_from.store(resumed, Ordering::SeqCst);
                        st.resume_replies.fetch_add(1, Ordering::SeqCst);
                        st.control_changed.notify_waiters();
                    }
                    _ => {
                        if !trusted {
                            self.untrusted_violation(peer, "RESUME_A");
                        }
                    }
                }
            }
            Msg::Done { tid, fid, ok, err } => {
                let st = self.sends.lock().unwrap().get(&tid).cloned();
                match st {
                    Some(st) if st.peer_id == peer.device_id => {
                        st.done.lock().unwrap().entry(fid).or_insert((ok, err));
                        st.control_changed.notify_waiters();
                    }
                    _ => {
                        // Local cancellation can complete the send before its DONE arrives.
                        if !trusted && !self.completed_sends.lock().unwrap().iter().any(|st| {
                            st.tid == tid && st.peer_id == peer.device_id
                                && st.cancelled_fids.lock().unwrap().contains(&fid)
                        }) {
                            self.untrusted_violation(peer, "DONE");
                        }
                    }
                }
            }
            Msg::Cancel { tid, fid: Some(fid) } => {
                if self.cancel_file(tid, fid, Some(peer)).is_none() && !trusted {
                    self.untrusted_violation(peer, "CANCEL");
                }
            }
            Msg::Cancel { tid, fid: None } => {
                let send = {
                    let mut map = self.sends.lock().unwrap();
                    map.get(&tid).is_some_and(|st| st.peer_id == peer.device_id)
                        .then(|| map.remove(&tid).unwrap())
                };
                let recv = {
                    let mut map = self.recvs.lock().unwrap();
                    map.get(&tid).is_some_and(|rt| rt.peer_id == peer.device_id)
                        .then(|| map.remove(&tid).unwrap())
                };
                if let Some(st) = &send {
                    st.cancel();
                }
                if let Some(rt) = &recv {
                    rt.cancelled.store(true, Ordering::SeqCst);
                    let _ = rt.flush_ledger().await;
                }
                if send.is_some() || recv.is_some() {
                    self.emit(CoreEvent::TransferError {
                        transfer_id: tid_hex(&tid),
                        error: "cancelled by peer".into(),
                        resumable: false,
                    });
                } else if !trusted {
                    self.untrusted_violation(peer, "CANCEL");
                }
            }
        }
        Ok(())
    }

    /// Persist the pin for a newly paired peer; returns its display name.
    fn pin_peer(&self, peer: &Arc<Peer>) -> Result<String, WoooshError> {
        let dn = peer.dn.lock().unwrap().clone();
        let dt = peer.dt.lock().unwrap().clone();
        // §4.5 `last_addr` is a LAN-only hint; see the note in run_connection.
        let addr = peer.conn.remote_address().map(|a| a.to_string());
        self.trust.insert(
            &peer.pubkey,
            &dn,
            if dt.is_empty() { None } else { Some(dt.as_str()) },
            addr.as_deref(),
        )?;
        peer.trusted.store(true, Ordering::SeqCst);
        Ok(dn)
    }

    fn new_sas_entry(self: &Arc<Self>, peer: &Arc<Peer>, code: u32) {
        self.sas.lock().unwrap().insert(
            peer.device_id.clone(),
            SasState {
                code,
                local_confirmed: false,
                remote_confirmed: false,
                created: Instant::now(),
            },
        );
        self.emit(CoreEvent::PairingSas {
            peer_id: peer.device_id.clone(),
            code: format!("{code:06}"),
        });
        // SAS confirmation expires after 60 s (PROTOCOL.md §4.3).
        let inner = self.clone();
        let peer_id = peer.device_id.clone();
        let peer_pubkey = peer.pubkey;
        tokio::spawn(async move {
            tokio::time::sleep(pairing::SAS_TIMEOUT).await;
            let expired = {
                let mut sas = inner.sas.lock().unwrap();
                match sas.get(&peer_id) {
                    Some(e) if e.created.elapsed() >= pairing::SAS_TIMEOUT => {
                        sas.remove(&peer_id);
                        true
                    }
                    _ => false,
                }
            };
            if expired {
                inner.emit(CoreEvent::PairingResult {
                    peer_id,
                    peer_pubkey: peer_pubkey.to_vec(),
                    fingerprint: identity::fingerprint_phrase_for(&peer_pubkey),
                    success: false,
                    message: Some("SAS confirmation timed out".into()),
                });
            }
        });
    }

    fn finalize_sas(&self, peer: &Arc<Peer>) {
        self.sas.lock().unwrap().remove(&peer.device_id);
        let dn = match self.pin_peer(peer) {
            Ok(dn) => dn,
            Err(e) => {
                log::error!("trust store write failed: {e}");
                return;
            }
        };
        self.emit(CoreEvent::PairingResult {
            peer_id: peer.device_id.clone(),
            peer_pubkey: peer.pubkey.to_vec(),
            fingerprint: peer.fingerprint(),
            success: true,
            message: Some(dn),
        });
    }

    fn cancel_file(self: &Arc<Self>, tid: [u8; 16], fid: u32, remote: Option<&Peer>) -> Option<()> {
        let matches_peer = |id: &str| remote.is_none_or(|peer| peer.device_id == id);
        let send = self.sends.lock().unwrap().get(&tid).cloned();
        if let Some(st) = send.filter(|st| matches_peer(&st.peer_id)) {
            if st.files.contains_key(&fid) {
                let mut done = st.done.lock().unwrap();
                if !done.contains_key(&fid) {
                    if remote.is_none() && !st.failed.load(Ordering::SeqCst) {
                        if let Ok(peer) = self.get_peer(&st.peer_id) {
                            peer.send_msg(Msg::Cancel { tid, fid: Some(fid) });
                        }
                    }
                    st.cancelled_fids.lock().unwrap().insert(fid);
                    done.insert(fid, (false, Some("cancelled".into())));
                    st.control_changed.notify_waiters();
                }
            }
            return Some(());
        }

        let rt = self.recvs.lock().unwrap().get(&tid).cloned()?;
        if !matches_peer(&rt.peer_id) {
            return None;
        }
        {
            let mut files = rt.files.lock().unwrap();
            let Some(file) = files.get_mut(&fid) else { return Some(()) };
            if file.ok.is_some() || rt.accepted.lock().unwrap().as_ref().is_some_and(|a| !a.contains(&fid)) {
                return Some(());
            }
            rt.cancelled_fids.lock().unwrap().insert(fid);
            file.done = true;
            file.ok = Some(false);
            file.verified_off = 0;
            rt.update_ledger(|ledger| {
                ledger.files.remove(&fid);
            });
        }
        if let Ok(peer) = self.get_peer(&rt.peer_id) {
            if remote.is_none() {
                peer.send_msg(Msg::Cancel { tid, fid: Some(fid) });
            }
            peer.send_msg(Msg::Done { tid, fid, ok: false, err: Some("cancelled".into()) });
        }
        let _ = std::fs::remove_file(rt.dir.join(format!("{fid}.part")));
        rt.flush_ledger();
        self.maybe_recv_complete(&rt);
        Some(())
    }

    fn handle_offer(
        self: &Arc<Self>,
        peer: &Arc<Peer>,
        tid: [u8; 16],
        files: Vec<FileMeta>,
        unpaired: bool,
    ) -> Result<(), WoooshError> {
        if unpaired {
            let ip = peer.conn.remote_address().map(|addr| addr.ip().to_canonical());
            if !self.offer_limiter.lock().unwrap().admit(Instant::now(), peer.pubkey, ip) {
                peer.send_msg(Msg::Decision { tid, accept: Vec::new() });
                return Ok(());
            }
        }
        // The cap is enforced on both ends (PROTOCOL.md §9.6): the relay spent
        // is usually the *receiver's*. Declined outright, never partially.
        if !peer.conn.is_direct() && files.iter().any(|f| f.size > RELAY_MAX_FILE_BYTES) {
            log::warn!(
                "declining relayed offer from {}: a file exceeds {} bytes",
                peer.device_id,
                RELAY_MAX_FILE_BYTES
            );
            peer.send_msg(Msg::Decision { tid, accept: Vec::new() });
            return Ok(());
        }
        let dir = self.staging.join(tid_hex(&tid));
        let mut states = BTreeMap::new();
        let mut invalid = Vec::new();
        let mut offered = Vec::new();
        let mut seen = HashSet::new();
        let mut total = 0u64;
        for f in files {
            if !seen.insert(f.fid) {
                peer.send_msg(Msg::Decision { tid, accept: Vec::new() });
                return Ok(());
            }
            // Receiver-side sanitization (PROTOCOL.md §5).
            let safe_name = match sanitize::sanitize_name(&f.name) {
                Ok(n) => n,
                Err(e) => {
                    invalid.push((f.fid, format!("invalid name: {e}")));
                    continue;
                }
            };
            let safe_rel = match &f.rel_path {
                Some(rp) => match sanitize::sanitize_rel_path(rp) {
                    Ok(p) => Some(p),
                    Err(e) => {
                        invalid.push((f.fid, format!("invalid rel_path: {e}")));
                        continue;
                    }
                },
                None => None,
            };
            total = total.saturating_add(f.size);
            offered.push(OfferedFile {
                fid: f.fid,
                name: safe_name.clone(),
                rel_path: safe_rel.as_ref().map(|p| p.to_string_lossy().to_string()),
                size: f.size,
                mime: f.mime.clone(),
            });
            states.insert(
                f.fid,
                RecvFileState {
                    meta: f,
                    safe_name,
                    safe_rel,
                    verified_off: 0,
                    done: false,
                    ok: None,
                    hasher: None,
                    active: false,
                    awaiting_empty_header: false,
                },
            );
        }
        let rt = Arc::new(RecvTransfer {
            replay_only: false,
            tid,
            finalize_lock: tokio::sync::Mutex::new(()),
            peer_id: peer.device_id.clone(),
            peer_pubkey: peer.pubkey,
            dir,
            ledger: Mutex::new(LedgerState::new(None)),
            ledger_writer: Mutex::new(()),
            files: Mutex::new(states),
            invalid: Mutex::new(invalid),
            accepted: Mutex::new(None),
            cancelled: AtomicBool::new(false),
            cancelled_fids: Mutex::new(HashSet::new()),
            bytes_this_attempt: AtomicU64::new(0),
            started_at: Mutex::new(Instant::now()),
            total,
        });
        {
            let mut recvs = self.recvs.lock().unwrap();
            if recvs.contains_key(&tid) {
                peer.send_msg(Msg::Decision { tid, accept: Vec::new() });
                return Ok(());
            }
            recvs.insert(tid, rt);
        }
        let dn = peer.dn.lock().unwrap().clone();
        self.emit(CoreEvent::IncomingOffer {
            transfer_id: tid_hex(&tid),
            peer_id: peer.device_id.clone(),
            peer_pubkey: peer.pubkey.to_vec(),
            from_name: dn,
            device_type: peer.device_type(),
            trusted: peer.trusted.load(Ordering::SeqCst),
            fingerprint: peer.fingerprint(),
            files: offered,
            total_bytes: total,
            ticket_id: peer.redeemed_ticket_id(),
        });
        Ok(())
    }

    fn respond_to_offer(self: &Arc<Self>, tid: [u8; 16], accept: Vec<u32>) -> Result<(), WoooshError> {
        let rt = self
            .recvs
            .lock()
            .unwrap()
            .get(&tid)
            .cloned()
            .ok_or_else(|| WoooshError::UnknownTransfer(tid_hex(&tid)))?;
        let peer = self.get_peer(&rt.peer_id)?;
        let (valid, needed) = {
            let files = rt.files.lock().unwrap();
            let mut seen = HashSet::new();
            let valid: Vec<_> = accept.into_iter()
                .filter(|fid| files.contains_key(fid) && seen.insert(*fid))
                .collect();
            let needed = valid.iter().fold(0u64, |sum, fid| sum.saturating_add(files[fid].meta.size));
            (valid, needed)
        };
        if !valid.is_empty() {
            check_staging_quota(staging_available(&self.staging)?, needed)?;
            std::fs::create_dir_all(&rt.dir)?;
            let mut ledger = Ledger {
                tid_hex: tid_hex(&tid),
                sender_pubkey_b64: {
                    use base64::Engine as _;
                    base64::engine::general_purpose::STANDARD.encode(rt.peer_pubkey)
                },
                files: BTreeMap::new(),
            };
            let files = rt.files.lock().unwrap();
            for fid in &valid {
                let st = &files[fid];
                if st.done {
                    continue;
                }
                let part = rt.dir.join(format!("{fid}.part"));
                let f = std::fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(false)
                    .open(&part)?;
                f.set_len(st.meta.size)?; // preallocation (PROTOCOL.md §6)
                ledger.files.insert(
                    *fid,
                    LedgerFile {
                        fid: *fid,
                        name: st.safe_name.clone(),
                        rel_path: st
                            .safe_rel
                            .as_ref()
                            .map(|p| p.to_string_lossy().to_string()),
                        size: st.meta.size,
                        b3_hex: hex::encode(st.meta.b3),
                        mime: st.meta.mime.clone(),
                        verified_off: 0,
                        done: false,
                    },
                );
            }
            *rt.ledger.lock().unwrap() = LedgerState {
                dirty: true,
                ..LedgerState::new(Some(ledger))
            };
            drop(files);
            rt.flush_ledger();
        }
        *rt.accepted.lock().unwrap() = Some(valid.iter().copied().collect());
        if !valid.is_empty() {
            let states = rt.files.lock().unwrap();
            self.emit_receive_started(&rt, valid.iter().filter_map(|fid| states.get(fid)));
        }
        if valid.is_empty() {
            self.remove_recv(&rt);
        }
        peer.send_msg(Msg::Decision { tid, accept: valid });
        self.maybe_recv_complete(&rt);
        for (fid, err) in rt.invalid.lock().unwrap().drain(..) {
            peer.send_msg(Msg::Done { tid, fid, ok: false, err: Some(err) });
        }
        Ok(())
    }

    async fn handle_resume_q(
        self: Arc<Self>,
        peer: &Arc<Peer>,
        tid: [u8; 16],
    ) -> Result<(), WoooshError> {
        // A restart or completed transfer leaves only the ledger.
        let rt = {
            let existing = self.recvs.lock().unwrap().get(&tid).cloned();
            match existing {
                Some(rt) => {
                    if rt.peer_pubkey != peer.pubkey {
                        self.untrusted_violation(peer, "RESUME_Q for another sender's transfer");
                        return Ok(());
                    }
                    rt
                }
                None => {
                    let dir = self.staging.join(tid_hex(&tid));
                    let Some(ledger) = Ledger::load(&dir)? else {
                        peer.send_msg(Msg::ResumeA { tid, have: vec![] });
                        return Ok(());
                    };
                    use base64::Engine as _;
                    let expect = base64::engine::general_purpose::STANDARD.encode(peer.pubkey);
                    if ledger.sender_pubkey_b64 != expect {
                        self.untrusted_violation(peer, "RESUME_Q for another sender's transfer");
                        return Ok(());
                    }
                    let mut states = BTreeMap::new();
                    let mut accepted = HashSet::new();
                    let mut total = 0u64;
                    for (fid, lf) in &ledger.files {
                        accepted.insert(*fid);
                        total = total.saturating_add(lf.size);
                        let b3: [u8; 32] = hex::decode(&lf.b3_hex)
                            .ok()
                            .and_then(|v| v.try_into().ok())
                            .ok_or_else(|| WoooshError::Io("corrupt ledger b3".into()))?;
                        states.insert(
                            *fid,
                            RecvFileState {
                                meta: FileMeta {
                                    fid: *fid,
                                    name: lf.name.clone(),
                                    rel_path: lf.rel_path.clone(),
                                    size: lf.size,
                                    mime: lf.mime.clone(),
                                    b3,
                                    mtime: 0,
                                },
                                safe_name: lf.name.clone(),
                                safe_rel: lf.rel_path.as_ref().map(PathBuf::from),
                                verified_off: lf.verified_off,
                                done: lf.done,
                                ok: if lf.done { Some(true) } else { None },
                                hasher: None,
                                active: false,
                                awaiting_empty_header: false,
                            },
                        );
                    }
                    let rt = Arc::new(RecvTransfer {
                        replay_only: states.values().all(|file| file.done),
                        tid,
                        finalize_lock: tokio::sync::Mutex::new(()),
                        peer_id: peer.device_id.clone(),
                        peer_pubkey: peer.pubkey,
                        dir,
                        ledger: Mutex::new(LedgerState::new(Some(ledger))),
                        ledger_writer: Mutex::new(()),
                        files: Mutex::new(states),
                        invalid: Mutex::new(Vec::new()),
                        accepted: Mutex::new(Some(accepted)),
                        cancelled: AtomicBool::new(false),
                        cancelled_fids: Mutex::new(HashSet::new()),
                        bytes_this_attempt: AtomicU64::new(0),
                        started_at: Mutex::new(Instant::now()),
                        total,
                    });
                    self.recvs.lock().unwrap().insert(tid, rt.clone());
                    rt
                }
            }
        };

        // Bytes on disk outrank the ledger's verified_off (DESIGN.md §6/§7).
        let mut have = Vec::new();
        let fids: Vec<u32> = rt.files.lock().unwrap().keys().copied().collect();
        for fid in fids {
            let (size, verified_off, done) = {
                let files = rt.files.lock().unwrap();
                let st = &files[&fid];
                (st.meta.size, st.verified_off, st.done)
            };
            if rt.cancelled_fids.lock().unwrap().contains(&fid) {
                continue;
            }
            if done {
                have.push(ResumeHave { fid, verified_off: size });
                continue;
            }
            let part = rt.dir.join(format!("{fid}.part"));
            let hasher = if verified_off > 0 && part.exists() {
                let p = part.clone();
                match tokio::task::spawn_blocking(move || rehash_prefix(&p, verified_off)).await {
                    Ok(Ok(h)) => Some(h),
                    _ => {
                        // Prefix unusable: restart this file from zero.
                        rt.files.lock().unwrap().get_mut(&fid).unwrap().verified_off = 0;
                        Some(blake3::Hasher::new())
                    }
                }
            } else {
                Some(blake3::Hasher::new())
            };
            let off = {
                let mut files = rt.files.lock().unwrap();
                let st = files.get_mut(&fid).unwrap();
                st.hasher = hasher;
                st.verified_off
            };
            have.push(ResumeHave { fid, verified_off: off });
        }
        {
            let states = rt.files.lock().unwrap();
            if states.values().any(|s| !s.done) {
                self.emit_receive_started(&rt, states.values().filter(|s| !s.done));
            }
        }
        // Offset zero makes completed empty files indistinguishable from
        // unfinished ones. Keep the receive alive for their repeated headers.
        for file in rt.files.lock().unwrap().values_mut() {
            file.awaiting_empty_header = file.ok == Some(true) && file.meta.size == 0;
        }
        if rt.replay_only {
            self.maybe_recv_complete(&rt);
        }
        peer.send_msg(Msg::ResumeA { tid, have });
        Ok(())
    }

    async fn uni_accept_loop(self: Arc<Self>, peer: Arc<Peer>) {
        loop {
            match peer.conn.accept_uni().await {
                Ok(stream) => {
                    let inner = self.clone();
                    let peer = peer.clone();
                    tokio::spawn(async move {
                        if let Err(e) = inner.handle_file_stream(peer, stream).await {
                            log::debug!("file stream ended with error: {e}");
                        }
                    });
                }
                Err(_) => return, // connection closed
            }
        }
    }

    /// One uni stream = one big file, or small files back-to-back (§6).
    async fn handle_file_stream(
        self: &Arc<Self>,
        peer: Arc<Peer>,
        mut stream: RecvStream,
    ) -> Result<(), WoooshError> {
        let mut buf = Vec::new();
        loop {
            let Some(hlen) = read_u32_or_eof(&mut stream).await? else {
                return Ok(()); // clean FIN at a file boundary
            };
            if hlen == 0 || hlen > 4096 {
                return Err(WoooshError::Protocol(format!("bad stream header len {hlen}")));
            }
            let mut hbuf = vec![0u8; hlen as usize];
            stream
                .read_exact(&mut hbuf)
                .await
                .map_err(|e| WoooshError::Protocol(format!("stream header: {e}")))?;
            let header = StreamHeader::decode(&hbuf).map_err(WoooshError::Protocol)?;

            let rt = self.recvs.lock().unwrap().get(&header.tid).cloned();
            let Some(rt) = rt else {
                stream.stop(close_codes::UNTRUSTED_MSG);
                return Err(WoooshError::Protocol("stream for unknown transfer".into()));
            };
            if rt.peer_pubkey != peer.pubkey {
                stream.stop(close_codes::UNTRUSTED_MSG);
                return Err(WoooshError::Protocol("stream from wrong sender".into()));
            }
            let accepted = {
                let acc = rt.accepted.lock().unwrap();
                acc.as_ref().map(|a| a.contains(&header.fid)).unwrap_or(false)
            };
            if !accepted {
                // No file streams before DECISION (PROTOCOL.md §5).
                stream.stop(close_codes::UNTRUSTED_MSG);
                return Err(WoooshError::Protocol("stream for unaccepted file".into()));
            }
            let result = self.receive_one_file(&peer, &rt, &header, &mut stream, &mut buf).await;
            if result.is_err() {
                let _ = rt.flush_ledger().await;
            }
            if let Err(e @ WoooshError::Io(_)) = &result {
                let resumable = peer.trusted.load(Ordering::SeqCst);
                if rt.cancelled.load(Ordering::SeqCst) || (!resumable && !self.remove_recv(&rt)) {
                    return Ok(());
                }
                self.emit(CoreEvent::TransferError {
                    transfer_id: tid_hex(&rt.tid),
                    error: e.to_string(),
                    resumable,
                });
            }
            result?;
            if rt.cancelled.load(Ordering::SeqCst) {
                return Ok(());
            }
        }
    }

    // CANCEL may overtake a fully queued small file. Consume up to its
    // boundary or FIN so later headers on the same stream remain readable.
    async fn discard_file(stream: &mut RecvStream, mut remaining: u64, buf: &mut Vec<u8>) -> Result<(), WoooshError> {
        grow_buffer(buf, remaining);
        while remaining > 0 {
            let n = remaining.min(CHUNK as u64) as usize;
            stream.read_exact(&mut buf[..n]).await
                .map_err(|e| WoooshError::Transfer(format!("cancelled stream: {e}")))?;
            remaining -= n as u64;
        }
        Ok(())
    }

    async fn receive_one_file(
        self: &Arc<Self>,
        peer: &Arc<Peer>,
        rt: &Arc<RecvTransfer>,
        header: &StreamHeader,
        stream: &mut RecvStream,
        buf: &mut Vec<u8>,
    ) -> Result<(), WoooshError> {
        let fid = header.fid;
        let state = {
            let mut files = rt.files.lock().unwrap();
            let st = files
                .get_mut(&fid)
                .ok_or_else(|| WoooshError::Protocol(format!("unknown fid {fid}")))?;
            // A resumed empty file repeats only its header. Acknowledge it without
            // recreating a file the shell may already have moved out of staging.
            if st.done && st.ok == Some(true) && st.meta.size == 0 && header.off == 0 {
                st.awaiting_empty_header = false;
                drop(files);
                self.maybe_recv_complete(rt);
                peer.send_msg(Msg::Done { tid: rt.tid, fid, ok: true, err: None });
                return Ok(());
            }
            if rt.cancelled_fids.lock().unwrap().contains(&fid) {
                Err(st.meta.size.saturating_sub(header.off))
            } else {
                if st.done || st.active {
                    return Err(WoooshError::Protocol(format!("fid {fid} already handled")));
                }
                if header.off != st.verified_off {
                    return Err(WoooshError::Protocol(format!(
                        "offset mismatch for fid {fid}: sender {} vs ledger {}",
                        header.off, st.verified_off
                    )));
                }
                if st.verified_off > st.meta.size {
                    return Err(WoooshError::Protocol(format!("offset exceeds size for fid {fid}")));
                }
                st.active = true;
                let hasher = st.hasher.take().unwrap_or_default();
                Ok((st.meta.size, st.meta.b3, hasher, st.verified_off, st.meta.mime.clone()))
            }
        };
        let (size, expected_b3, mut hasher, verified_off, mime) = match state {
            Ok(state) => state,
            Err(remaining) => return Self::discard_file(stream, remaining, buf).await,
        };
        let _active = ActiveReceive { transfer: rt, fid };

        let part = rt.dir.join(format!("{fid}.part"));
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&part)
            .await?;
        file.seek(std::io::SeekFrom::Start(verified_off)).await?;

        let mut remaining = size - verified_off;
        let mut written = verified_off;
        let mut since_sync: u64 = 0;
        let mut since_progress: u64 = 0;
        let mut last_progress = Instant::now();
        grow_buffer(buf, remaining);
        let result: Result<(), WoooshError> = loop {
            if remaining == 0 {
                break Ok(());
            }
            if rt.cancelled.load(Ordering::SeqCst) {
                break Err(WoooshError::Transfer("cancelled".into()));
            }
            let n = std::cmp::min(remaining, CHUNK as u64) as usize;
            if let Err(e) = stream.read_exact(&mut buf[..n]).await {
                break Err(WoooshError::Transfer(format!("stream read: {e}")));
            }
            if rt.cancelled_fids.lock().unwrap().contains(&fid) {
                drop(file);
                return Self::discard_file(stream, remaining - n as u64, buf).await;
            }
            hasher.update(&buf[..n]);
            if let Err(e) = file.write_all(&buf[..n]).await {
                break Err(WoooshError::Io(e.to_string()));
            }
            remaining -= n as u64;
            written += n as u64;
            since_sync += n as u64;
            since_progress += n as u64;
            rt.bytes_this_attempt.fetch_add(n as u64, Ordering::SeqCst);

            // A full-size resume offset tells the sender to skip the file, even
            // if finalization failed. Only persist it with the done flag.
            if since_sync >= FSYNC_INTERVAL && remaining > 0 {
                since_sync = 0;
                if let Err(e) = file.flush().await {
                    break Err(WoooshError::Io(e.to_string()));
                }
                if let Err(e) = file.sync_data().await {
                    break Err(WoooshError::Io(e.to_string()));
                }
                self.persist_verified_off(rt, fid, written);
                let _ = rt.flush_ledger().await;
            }
            if remaining > 0
                && (since_progress >= PROGRESS_INTERVAL || last_progress.elapsed() >= PROGRESS_DELAY)
            {
                since_progress = 0;
                last_progress = Instant::now();
                self.emit_progress(&rt.tid, &rt.started_at, &rt.bytes_this_attempt, fid, written, size);
            }
        };

        match result {
            Ok(()) => {
                file.flush().await?;
                file.sync_data().await?;
                drop(file);
                let actual = hasher.finalize();
                let ok = actual.as_bytes() == &expected_b3;
                if ok {
                    // Nothing leaves staging until the hash matches.
                    let Some(final_path) = self.finalize_file(rt, fid).await? else { return Ok(()) };
                    let due = rt.update_ledger(|ledger| {
                        if let Some(lf) = ledger.files.get_mut(&fid) {
                            lf.verified_off = size;
                            lf.done = true;
                        }
                    });
                    if due {
                        let _ = rt.flush_ledger().await;
                    }
                    self.emit_progress(&rt.tid, &rt.started_at, &rt.bytes_this_attempt, fid, size, size);
                    self.emit(CoreEvent::FileReady {
                        transfer_id: tid_hex(&rt.tid),
                        file_id: fid,
                        staged_path: final_path.to_string_lossy().to_string(),
                        kind: kind_for_mime(&mime),
                    });
                    peer.send_msg(Msg::Done { tid: rt.tid, fid, ok: true, err: None });
                    rt.files.lock().unwrap().get_mut(&fid).unwrap().done = true;
                } else {
                    {
                        let mut files = rt.files.lock().unwrap();
                        let st = files.get_mut(&fid).unwrap();
                        if st.done {
                            return Ok(());
                        }
                        st.done = true;
                        st.ok = Some(false);
                    }
                    let _ = rt.flush_ledger().await;
                    peer.send_msg(Msg::Done {
                        tid: rt.tid,
                        fid,
                        ok: false,
                        err: Some("HASH_MISMATCH".into()),
                    });
                }
                self.maybe_recv_complete(rt);
                Ok(())
            }
            Err(e) => {
                // Keep the previous checkpoint if the new prefix could not be synced.
                if file.flush().await.is_ok() && file.sync_data().await.is_ok() {
                    self.persist_verified_off(rt, fid, written);
                }
                Err(e)
            }
        }
    }

    fn emit_progress(
        &self,
        tid: &[u8; 16],
        started_at: &Mutex<Instant>,
        attempt: &AtomicU64,
        fid: u32,
        bytes: u64,
        total: u64,
    ) {
        let elapsed = started_at.lock().unwrap().elapsed().as_secs_f64();
        let attempt = attempt.load(Ordering::SeqCst);
        let rate = if elapsed > 0.0 { attempt as f64 / elapsed } else { 0.0 };
        let eta = if rate > 0.0 { ((total - bytes) as f64 / rate) as u64 } else { 0 };
        self.emit(CoreEvent::Progress {
            transfer_id: tid_hex(tid),
            file_id: fid,
            bytes_done: bytes,
            total_bytes: total,
            rate_bps: rate as u64,
            eta_secs: eta,
        });
    }

    fn persist_verified_off(&self, rt: &RecvTransfer, fid: u32, off: u64) {
        {
            let mut files = rt.files.lock().unwrap();
            if let Some(st) = files.get_mut(&fid) {
                if st.done { return; }
                st.verified_off = off;
            }
        }
        rt.update_ledger(|ledger| {
            if let Some(lf) = ledger.files.get_mut(&fid) {
                lf.verified_off = off;
            }
        });
    }

    /// The shell routes the file from staging on `FileReady`.
    async fn finalize_file(&self, rt: &RecvTransfer, fid: u32) -> Result<Option<PathBuf>, WoooshError> {
        let (part, mut dest) = {
            let files = rt.files.lock().unwrap();
            let st = &files[&fid];
            let files_root = rt.dir.join("files");
            let dest = match &st.safe_rel {
                Some(rel) => sanitize::join_under_root(&files_root, rel)
                    .map_err(|e| WoooshError::Protocol(format!("rel_path: {e}")))?,
                None => files_root.join(&st.safe_name),
            };
            (rt.dir.join(format!("{fid}.part")), dest)
        };
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        // Slot streams share the namespace until rename publishes the chosen name.
        let _lock = rt.finalize_lock.lock().await;
        // Collisions append " (2)", " (3)"… — never overwrite.
        if tokio::fs::try_exists(&dest).await? {
            let stem = dest
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            let ext = dest.extension().map(|e| e.to_string_lossy().to_string());
            for i in 2u32.. {
                let candidate = match &ext {
                    Some(e) => dest.with_file_name(format!("{stem} ({i}).{e}")),
                    None => dest.with_file_name(format!("{stem} ({i})")),
                };
                if !tokio::fs::try_exists(&candidate).await? {
                    dest = candidate;
                    break;
                }
            }
        }
        // Publish and mark success atomically with respect to cancellation.
        let mut files = rt.files.lock().unwrap();
        let st = files.get_mut(&fid).unwrap();
        if st.done {
            return Ok(None);
        }
        std::fs::rename(&part, &dest)?;
        st.ok = Some(true);
        st.verified_off = st.meta.size;
        Ok(Some(dest))
    }

    fn remove_recv(&self, rt: &Arc<RecvTransfer>) -> bool {
        let mut recvs = self.recvs.lock().unwrap();
        if !recvs.get(&rt.tid).is_some_and(|cur| Arc::ptr_eq(cur, rt)) {
            return false;
        }
        recvs.remove(&rt.tid);
        true
    }

    fn maybe_recv_complete(self: &Arc<Self>, rt: &Arc<RecvTransfer>) {
        let (okc, fc) = {
            let files = rt.files.lock().unwrap();
            let acc = rt.accepted.lock().unwrap();
            let Some(acc) = acc.as_ref() else { return };
            let all = acc.iter().all(|f| {
                files.get(f).is_none_or(|s| s.done && !s.awaiting_empty_header)
            });
            if !all { return; }
            let okc = acc.iter().filter(|fid| files[fid].ok == Some(true)).count() as u32;
            let fc = acc.len() as u32 - okc;
            (okc, fc)
        };
        if rt.replay_only {
            self.remove_recv(rt);
            return;
        }
        let inner = self.clone();
        let rt = rt.clone();
        tokio::task::spawn_blocking(move || {
            rt.save_ledger();
            inner.finish_recv(&rt, okc, fc);
        });
    }

    fn finish_recv(&self, rt: &Arc<RecvTransfer>, okc: u32, fc: u32) {
        if self.remove_recv(rt) {
            let mut recent = self.completed_recvs.lock().unwrap();
            recent.retain(|(id, _)| id != &rt.tid);
            recent.push_back((rt.tid, TransferStats {
                is_sender: false,
                bytes_this_attempt: rt.bytes_this_attempt.load(Ordering::SeqCst),
                resumed_from: 0,
                total: rt.total,
            }));
            if recent.len() > RECENT_TRANSFERS {
                recent.pop_front();
            }
            self.emit(CoreEvent::TransferDone {
                transfer_id: tid_hex(&rt.tid),
                ok_files: okc,
                failed_files: fc,
                bytes_transferred: rt.bytes_this_attempt.load(Ordering::SeqCst),
                duration_ms: elapsed_ms(&rt.started_at),
            });
        }
    }

    async fn is_relayed(&self, peer: &Peer) -> bool {
        if !peer.conn.is_internet() {
            return false;
        }
        // Which limits apply cannot be decided until punching resolves. A
        // forced relay (tests) never resolves, so it skips the wait.
        let wait = if self.force_relay.load(Ordering::SeqCst) { Duration::ZERO } else { DIRECT_PATH_TIMEOUT };
        !peer.conn.wait_for_direct(wait).await
    }

    async fn run_send(
        self: Arc<Self>,
        tid: [u8; 16],
        peer: Arc<Peer>,
        paths: Vec<PathBuf>,
        prep: Arc<PreparingSend>,
    ) -> Result<(), WoooshError> {
        // §9.4: the redeemed token is the gate, since `trusted` is false.
        // Without it, anyone who learned the endpoint id gets the files.
        if peer.conn.is_internet()
            && !peer.is_ticket_authorized()
            && !peer.trusted.load(Ordering::SeqCst)
        {
            return Err(WoooshError::Protocol(
                "refusing to send to an internet peer that has not redeemed a ticket".into(),
            ));
        }
        let relayed = tokio::select! {
            biased;
            _ = prep.wait_cancelled() => return Ok(()),
            relayed = self.is_relayed(&peer) => relayed,
        };
        if relayed {
            // Still relayed, so the cap applies (PROTOCOL.md §9.6). Metadata
            // only, and before the OFFER, so nothing is hashed or accepted.
            let to_check = paths.clone();
            let oversized = tokio::task::spawn_blocking(move || {
                to_check.iter().any(|p| {
                    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0) > RELAY_MAX_FILE_BYTES
                })
            })
            .await
            .map_err(|e| WoooshError::Io(e.to_string()))?;
            if oversized {
                return Err(WoooshError::RelayFileTooLarge);
            }
        }
        let mut files = BTreeMap::new();
        let mut metas = Vec::new();
        let mut total = 0u64;
        for (i, path) in paths.iter().enumerate() {
            if prep.is_cancelled() {
                return Ok(());
            }
            let fid = (i + 1) as u32;
            let p = path.clone();
            let prep_blocking = prep.clone();
            let hashed = tokio::task::spawn_blocking(move || -> Result<_, WoooshError> {
                use std::io::Read as _;
                let md = std::fs::metadata(&p)?;
                let mtime = md
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let mut hasher = blake3::Hasher::new();
                let mut f = std::fs::File::open(&p)?;
                let mut buf = vec![0u8; 256 * 1024];
                loop {
                    if prep_blocking.is_cancelled() {
                        return Ok(None);
                    }
                    let n = f.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    hasher.update(&buf[..n]);
                }
                Ok(Some((md.len(), *hasher.finalize().as_bytes(), mtime)))
            })
            .await
            .map_err(|e| WoooshError::Io(e.to_string()))??;
            let Some((size, b3, mtime)) = hashed else {
                return Ok(());
            };
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .ok_or_else(|| WoooshError::InvalidArgument(format!("bad path {path:?}")))?;
            let meta = FileMeta {
                fid,
                name: name.clone(),
                rel_path: None,
                size,
                mime: guess_mime(&name),
                b3,
                mtime,
            };
            total += size;
            metas.push(meta.clone());
            files.insert(fid, SendFile { path: path.clone(), meta });
        }

        let st = SendTransfer::new(tid, peer.device_id.clone(), Arc::new(files), total);
        {
            let mut sends = self.sends.lock().unwrap();
            let mut preparing = self.preparing_sends.lock().unwrap();
            if preparing.remove(&tid).is_none() || prep.is_cancelled() {
                return Ok(());
            }
            sends.insert(tid, st.clone());
            // Queue OFFER under the lock so cancel cannot send CANCEL ahead of it.
            peer.send_msg(Msg::Offer { tid, files: metas, total, note: None });
        }

        if let Err(e) = self.offer_and_stream(&st, &peer).await {
            self.send_failed(&st, e);
        }
        Ok(())
    }

    fn send_failed(&self, st: &Arc<SendTransfer>, error: WoooshError) {
        let mut sends = self.sends.lock().unwrap();
        if !sends.get(&st.tid).is_some_and(|cur| Arc::ptr_eq(cur, st)) {
            return;
        }
        let resumable = matches!(
            error,
            WoooshError::Connect(_) | WoooshError::Io(_) | WoooshError::Transfer(_)
        );
        if resumable {
            st.failed.store(true, Ordering::SeqCst);
        } else {
            sends.remove(&st.tid);
        }
        self.emit(CoreEvent::TransferError {
            transfer_id: tid_hex(&st.tid),
            error: error.to_string(),
            resumable,
        });
    }

    async fn offer_and_stream(
        self: &Arc<Self>,
        st: &Arc<SendTransfer>,
        peer: &Arc<Peer>,
    ) -> Result<(), WoooshError> {
        let tid = st.tid;
        // Sender must not open file streams before DECISION (PROTOCOL.md §5).
        let Some(accepted) = st
            .wait_for_reply(
                peer,
                None,
                DECISION_TIMEOUT,
                "DECISION",
                || st.accepted.lock().unwrap().clone(),
            )
            .await?
        else {
            return Ok(());
        };
        if accepted.is_empty() {
            let mut sends = self.sends.lock().unwrap();
            if !sends.get(&tid).is_some_and(|cur| Arc::ptr_eq(cur, st)) {
                return Ok(());
            }
            sends.remove(&tid);
            self.emit(CoreEvent::TransferError {
                transfer_id: tid_hex(&tid),
                error: "declined by receiver".into(),
                resumable: false,
            });
            return Ok(());
        }
        let mut seen = HashSet::new();
        if accepted.iter().any(|fid| !st.files.contains_key(fid) || !seen.insert(*fid)) {
            return Err(WoooshError::Protocol("invalid file in DECISION".into()));
        }
        *st.started_at.lock().unwrap() = Instant::now();
        self.emit_transfer_started(st, &accepted);
        self.stream_files(st, peer, &accepted).await
    }

    fn emit_receive_started<'a>(
        &self,
        rt: &RecvTransfer,
        states: impl Iterator<Item = &'a RecvFileState>,
    ) {
        let files: Vec<OfferedFile> = states
            .map(|s| OfferedFile {
                fid: s.meta.fid,
                name: s.safe_name.clone(),
                rel_path: s.safe_rel.as_ref().map(|p| p.to_string_lossy().to_string()),
                size: s.meta.size,
                mime: s.meta.mime.clone(),
            })
            .collect();
        let total = files.iter().fold(0u64, |sum, f| sum.saturating_add(f.size));
        self.emit(CoreEvent::TransferStarted {
            transfer_id: tid_hex(&rt.tid),
            peer_id: rt.peer_id.clone(),
            direction: TransferDirection::Receive,
            files,
            total_bytes: total,
        });
    }

    fn emit_transfer_started(
        &self,
        st: &SendTransfer,
        accepted: &[u32],
    ) {
        let files: Vec<OfferedFile> = accepted
            .iter()
            .filter_map(|fid| st.files.get(fid))
            .map(|f| OfferedFile {
                fid: f.meta.fid,
                name: f.meta.name.clone(),
                rel_path: f.meta.rel_path.clone(),
                size: f.meta.size,
                mime: f.meta.mime.clone(),
            })
            .collect();
        let total = files.iter().fold(0u64, |sum, f| sum.saturating_add(f.size));
        self.emit(CoreEvent::TransferStarted {
            transfer_id: tid_hex(&st.tid),
            peer_id: st.peer_id.clone(),
            direction: TransferDirection::Send,
            files,
            total_bytes: total,
        });
    }

    async fn run_resume(
        self: Arc<Self>,
        st: Arc<SendTransfer>,
        peer: Arc<Peer>,
    ) -> Result<(), WoooshError> {
        if self.is_relayed(&peer).await
            && st.files.values().any(|f| f.meta.size > RELAY_MAX_FILE_BYTES)
        {
            return Err(WoooshError::RelayFileTooLarge);
        }
        let previous = st.resume_replies.load(Ordering::SeqCst);
        let Some(()) = st
            .wait_for_reply(
                &peer,
                Some(Msg::ResumeQ { tid: st.tid }),
                Duration::from_secs(30),
                "RESUME_A",
                || (st.resume_replies.load(Ordering::SeqCst) != previous).then_some(()),
            )
            .await?
        else {
            return Ok(());
        };
        let accepted: Vec<u32> = st.offsets.lock().unwrap().keys().copied().collect();
        if accepted.is_empty() {
            return Err(WoooshError::Transfer("peer has nothing to resume".into()));
        }
        if accepted.iter().any(|fid| !st.files.contains_key(fid)) {
            return Err(WoooshError::Protocol("invalid file in RESUME_A".into()));
        }
        *st.accepted.lock().unwrap() = Some(accepted.clone());
        // Files the receiver already has send no DONE.
        let mut fully_done = Vec::new();
        {
            let offsets = st.offsets.lock().unwrap();
            for fid in &accepted {
                if st.files.get(fid).is_some_and(|f| f.complete_at(offsets[fid])) {
                    fully_done.push(*fid);
                }
            }
        }
        {
            let mut done = st.done.lock().unwrap();
            for fid in fully_done {
                done.entry(fid).or_insert((true, None));
            }
        }
        self.emit_transfer_started(&st, &accepted);
        self.stream_files(&st, &peer, &accepted).await
    }

    /// ≤4 slots; big files get a uni stream each, small files (<1 MiB) are
    /// pipelined over shared slot streams (PROTOCOL.md §6).
    async fn stream_files(
        self: &Arc<Self>,
        st: &Arc<SendTransfer>,
        peer: &Arc<Peer>,
        accepted: &[u32],
    ) -> Result<(), WoooshError> {
        let offsets = st.offsets.lock().unwrap().clone();
        let mut big = VecDeque::new();
        let mut small = VecDeque::new();
        for fid in accepted {
            let Some(f) = st.files.get(fid) else { continue };
            let off = offsets.get(fid).copied().unwrap_or(0);
            if f.complete_at(off) {
                continue; // receiver already has it
            }
            if f.meta.size < SMALL_FILE_LIMIT {
                small.push_back(*fid);
            } else {
                big.push_back(*fid);
            }
        }
        let small_slots = std::cmp::min(2, small.len());
        let big_slots = big.len();
        let big = Arc::new(Mutex::new(big));
        let small = Arc::new(Mutex::new(small));
        let slots = std::cmp::max(1, std::cmp::min(MAX_SLOTS, big_slots + small_slots));
        let mut workers = Vec::new();
        for _ in 0..slots {
            let inner = self.clone();
            let st = st.clone();
            let peer = peer.clone();
            let big = big.clone();
            let small = small.clone();
            let offsets = offsets.clone();
            workers.push(tokio::spawn(async move {
                let mut shared = None;
                let mut buf = Vec::new();
                loop {
                    let big_fid = big.lock().unwrap().pop_front();
                    let Some(fid) = big_fid.or_else(|| small.lock().unwrap().pop_front()) else { break };
                    let off = offsets.get(&fid).copied().unwrap_or(0);
                    let mut dedicated = None;
                    let slot = if big_fid.is_some() { &mut dedicated } else { &mut shared };
                    tokio::select! {
                        biased;
                        _ = st.file_cancelled(fid) => {
                            // FIN preserves earlier pipelined files. A partial frame
                            // cannot be followed by another header on this stream.
                            if let Some(mut stream) = slot.take() {
                                stream.finish();
                            }
                            if st.cancelled.load(Ordering::SeqCst) {
                                break;
                            }
                        }
                        result = inner.send_one_file(&st, fid, off, &peer, slot, &mut buf) => result?,
                    }
                    if let Some(mut stream) = dedicated {
                        stream.finish();
                    }
                }
                if let Some(mut stream) = shared {
                    stream.finish();
                }
                Ok::<(), WoooshError>(())
            }));
        }
        let mut first_err = None;
        for w in workers {
            match w.await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => first_err = Some(first_err.unwrap_or(e)),
                Err(e) => first_err = Some(WoooshError::Transfer(format!("worker panic: {e}"))),
            }
        }
        if let Some(e) = first_err {
            if st.cancelled.load(Ordering::SeqCst) {
                return Ok(());
            }
            return Err(e);
        }
        // Finishing the streams only queues bytes. The receiver still has to
        // verify and finalize each file, unless RESUME_A covered it already.
        let mut closed = None;
        loop {
            let changed = st.control_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if st.cancelled.load(Ordering::SeqCst) {
                return Ok(());
            }
            {
                let done = st.done.lock().unwrap();
                if done.len() >= accepted.len() && accepted.iter().all(|fid| done.contains_key(fid)) {
                    break;
                }
            }
            if let Some(reason) = closed {
                return Err(WoooshError::Connect(reason));
            }
            tokio::select! {
                _ = changed => {}
                reason = peer.conn.closed() => closed = Some(reason.to_string()),
            }
        }
        let mut sends = self.sends.lock().unwrap();
        if sends.get(&st.tid).is_some_and(|cur| Arc::ptr_eq(cur, st)) {
            sends.remove(&st.tid);
            let mut recent = self.completed_sends.lock().unwrap();
            recent.push_back(st.clone());
            if recent.len() > RECENT_TRANSFERS {
                recent.pop_front();
            }
            let done = st.done.lock().unwrap();
            let okc = accepted.iter().filter(|fid| done[fid].0).count() as u32;
            let fc = accepted.len() as u32 - okc;
            self.emit(CoreEvent::TransferDone {
                transfer_id: tid_hex(&st.tid),
                ok_files: okc,
                failed_files: fc,
                bytes_transferred: st.bytes_this_attempt.load(Ordering::SeqCst),
                duration_ms: elapsed_ms(&st.started_at),
            });
        }
        Ok(())
    }

    async fn send_one_file(
        self: &Arc<Self>,
        st: &Arc<SendTransfer>,
        fid: u32,
        off: u64,
        peer: &Peer,
        slot: &mut Option<SendStream>,
        buf: &mut Vec<u8>,
    ) -> Result<(), WoooshError> {
        if slot.is_none() {
            *slot = Some(peer.conn.open_uni().await
                .map_err(|e| WoooshError::Transfer(format!("open_uni: {e}")))?);
        }
        let stream = slot.as_mut().unwrap();
        let (path, size) = {
            let f = st
                .files
                .get(&fid)
                .ok_or_else(|| WoooshError::Transfer(format!("unknown fid {fid}")))?;
            (f.path.clone(), f.meta.size)
        };
        let header = StreamHeader { tid: st.tid, fid, off };
        let hbytes = header.encode();
        stream
            .write_all(&(hbytes.len() as u32).to_be_bytes())
            .await
            .map_err(|e| WoooshError::Transfer(format!("write header: {e}")))?;
        stream
            .write_all(&hbytes)
            .await
            .map_err(|e| WoooshError::Transfer(format!("write header: {e}")))?;

        let mut file = tokio::fs::File::open(&path).await?;
        if off > 0 {
            file.seek(std::io::SeekFrom::Start(off)).await?;
        }
        let mut remaining = size - off;
        let emit_progress = |sent: u64| {
            self.emit_progress(&st.tid, &st.started_at, &st.bytes_this_attempt, fid, sent, size)
        };
        let mut sent = off;
        let mut since_progress = 0u64;
        let mut last_progress = Instant::now();
        grow_buffer(buf, remaining);
        while remaining > 0 {
            if st.cancelled.load(Ordering::SeqCst) {
                return Err(WoooshError::Transfer("cancelled".into()));
            }
            let n = std::cmp::min(remaining, CHUNK as u64) as usize;
            file.read_exact(&mut buf[..n]).await?;
            stream
                .write_all(&buf[..n])
                .await
                .map_err(|e| WoooshError::Transfer(format!("stream write: {e}")))?;
            remaining -= n as u64;
            sent += n as u64;
            since_progress += n as u64;
            st.bytes_this_attempt.fetch_add(n as u64, Ordering::SeqCst);
            if remaining > 0
                && (since_progress >= PROGRESS_INTERVAL || last_progress.elapsed() >= PROGRESS_DELAY)
            {
                since_progress = 0;
                last_progress = Instant::now();
                emit_progress(sent);
            }
        }
        emit_progress(size);
        Ok(())
    }
}

async fn read_u32_or_eof(stream: &mut RecvStream) -> Result<Option<u32>, WoooshError> {
    let mut b = [0u8; 4];
    match stream.read_exact(&mut b).await {
        Ok(()) => Ok(Some(u32::from_be_bytes(b))),
        Err(ReadErr::FinishedEarly(0)) => Ok(None),
        Err(e) => Err(WoooshError::Protocol(format!("frame length: {e}"))),
    }
}

async fn read_frame(recv: &mut RecvStream) -> Result<Option<Msg>, WoooshError> {
    let Some(len) = read_u32_or_eof(recv).await? else {
        return Ok(None);
    };
    if len > MAX_FRAME {
        return Err(WoooshError::Protocol(format!("frame too large: {len}")));
    }
    let mut body = vec![0u8; len as usize];
    recv.read_exact(&mut body)
        .await
        .map_err(|e| WoooshError::Protocol(format!("frame body: {e}")))?;
    Msg::decode(&body).map(Some).map_err(WoooshError::Protocol)
}

async fn write_frame(send: &mut SendStream, msg: &Msg) -> Result<(), WoooshError> {
    let body = msg.encode();
    send.write_all(&(body.len() as u32).to_be_bytes())
        .await
        .map_err(|e| WoooshError::Protocol(format!("frame write: {e}")))?;
    send.write_all(&body)
        .await
        .map_err(|e| WoooshError::Protocol(format!("frame write: {e}")))?;
    Ok(())
}

async fn write_loop(mut send: SendStream, mut rx: mpsc::UnboundedReceiver<Msg>) {
    while let Some(msg) = rx.recv().await {
        if write_frame(&mut send, &msg).await.is_err() {
            return;
        }
    }
    send.finish();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staging_cleanup_preserves_recent_directories_and_recent_parts() {
        let tmp = tempfile::tempdir().unwrap();
        let stale = tmp.path().join(tid_hex(&[1; 16]));
        let active = tmp.path().join(tid_hex(&[2; 16]));
        let unrelated = tmp.path().join("other");
        for dir in [&stale, &active, &unrelated] {
            std::fs::create_dir(dir).unwrap();
        }
        std::fs::write(stale.join("ledger.json"), "{}").unwrap();
        let part = std::fs::File::create(active.join("1.part")).unwrap();
        let now = SystemTime::now();
        collect_stale_staging(tmp.path(), now - STAGING_RETENTION);
        assert!(stale.exists());
        part.set_modified(now + STAGING_RETENTION).unwrap();
        drop(part);
        collect_stale_staging(tmp.path(), now + Duration::from_secs(60));
        assert!(!stale.exists());
        assert!(active.join("1.part").exists());
        assert!(unrelated.exists());
    }

    #[test]
    fn staging_quota_leaves_one_gib_free() {
        assert!(check_staging_quota(STAGING_RESERVE - 1, 0).is_err());
        assert!(check_staging_quota(STAGING_RESERVE, 0).is_ok());
        assert!(check_staging_quota(STAGING_RESERVE + 10, 10).is_ok());
        assert!(check_staging_quota(STAGING_RESERVE + 10, 11).is_err());
        assert!(check_staging_quota(u64::MAX, u64::MAX).is_err());
    }

    #[test]
    fn offer_limit_tracks_keys_and_addresses_independently() {
        let mut limiter = OfferLimiter::default();
        let start = Instant::now();
        let addr = Some(ip("192.0.2.1"));
        for second in 0..3 {
            assert!(limiter.admit(start + Duration::from_secs(second), [1; 32], addr));
        }
        let before = start + Duration::from_secs(59);
        assert!(!limiter.admit(before, [2; 32], addr));
        assert!(!limiter.admit(before, [1; 32], None));
        assert!(limiter.admit(before, [2; 32], None));
        let boundary = start + Duration::from_secs(60);
        assert!(limiter.admit(boundary, [1; 32], addr));
        assert!(!limiter.admit(boundary, [1; 32], addr));
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn qr_hints_put_lan_first_and_loopback_last() {
        let h = pairing_hints(ip("0.0.0.0"), &[ip("10.229.10.242")], 57364);
        assert_eq!(h, vec!["10.229.10.242:57364", "127.0.0.1:57364"]);
    }

    #[test]
    fn qr_hints_omit_lan_guess_that_is_itself_loopback() {
        let h = pairing_hints(ip("0.0.0.0"), &[ip("127.0.0.1")], 5000);
        assert_eq!(h, vec!["127.0.0.1:5000"]);
        let h = pairing_hints(ip("0.0.0.0"), &[], 5000);
        assert_eq!(h, vec!["127.0.0.1:5000"]);
    }

    /// Wi-Fi without internet: the default route is cellular, which the
    /// scanner on the same Wi-Fi cannot reach.
    #[test]
    fn qr_hints_list_every_interface_with_lan_ahead_of_the_default_route() {
        let ips = [
            ip("100.71.4.9"), // default route (cellular CGNAT)
            ip("100.71.4.9"),
            ip("192.168.1.20"),
            ip("169.254.3.3"),
            ip("fd00::1"),
            ip("127.0.0.1"),
        ];
        let h = pairing_hints(ip("0.0.0.0"), &ips, 5000);
        assert_eq!(h, vec!["192.168.1.20:5000", "100.71.4.9:5000", "127.0.0.1:5000"]);
    }

    #[test]
    fn qr_hints_are_capped() {
        let ips: Vec<IpAddr> = (1..=10).map(|n| ip(&format!("10.0.0.{n}"))).collect();
        let h = pairing_hints(ip("0.0.0.0"), &ips, 5000);
        assert_eq!(h.len(), MAX_QR_LAN_HINTS + 1);
        assert_eq!(h.last().unwrap(), "127.0.0.1:5000");
    }

    #[test]
    fn qr_hints_follow_a_specific_bind() {
        let h = pairing_hints(ip("127.0.0.1"), &[ip("10.229.10.242")], 5000);
        assert_eq!(h, vec!["127.0.0.1:5000"]);
        let h = pairing_hints(ip("192.168.1.5"), &[ip("192.168.1.5")], 5000);
        assert_eq!(h, vec!["192.168.1.5:5000"]);
    }

    #[test]
    fn qr_hints_bracket_ipv6() {
        let h = pairing_hints(ip("::"), &[ip("fd00::1"), ip("fe80::1"), ip("10.0.0.1")], 5000);
        assert_eq!(h, vec!["[fd00::1]:5000", "[::1]:5000"]);
    }

    #[test]
    fn connect_errors_rank_specific_over_generic() {
        let timeout = WoooshError::Connect("connect timeout to 10.0.0.1:5000".into());
        let refused = WoooshError::Connect("connection refused".into());
        assert!(connect_error_rank(&refused) > connect_error_rank(&timeout));
        assert!(connect_error_rank(&WoooshError::QrKeyMismatch) > connect_error_rank(&refused));
    }
}
