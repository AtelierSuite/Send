//! Everything runs on this machine, against an in-process mock rendezvous for
//! the internet path, so the suite is hermetic apart from the `#[ignore]`d
//! test against a real Worker.

#[path = "support/mock_rendezvous.rs"]
mod mock_rendezvous;

use rand::{RngCore, SeedableRng};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::{Duration, Instant};
use wooosh_core::control::Msg;
use wooosh_core::{
    fingerprint_phrase_for, parse_pairing_qr, Config, CoreEvent, CoreEventListener, DeviceType,
    FileKeyStore, KeyStore, TransferDirection, Visibility, WoooshCore, WoooshError,
};

const MIB: u64 = 1024 * 1024;

struct Listener(mpsc::Sender<CoreEvent>);

impl CoreEventListener for Listener {
    fn on_event(&self, event: CoreEvent) {
        let _ = self.0.send(event);
    }
}

struct Node {
    core: Arc<WoooshCore>,
    rx: mpsc::Receiver<CoreEvent>,
    dir: PathBuf,
}

impl Node {
    fn start(base: &Path, name: &str, vis: Visibility) -> Node {
        Node::start_with(base, name, vis, "127.0.0.1:0", None)
    }

    /// Internet path through the mock rendezvous, STUN off: host and loopback
    /// candidates only, so everything stays on this machine.
    fn start_offline_internet(base: &Path, name: &str, vis: Visibility) -> Node {
        Node::start_with(base, name, vis, "127.0.0.1:0", Some(mock().url.clone()))
    }

    /// As above, against a rendezvous that refuses to relay Unverified clients,
    /// as production does.
    fn start_strict_internet(base: &Path, name: &str, vis: Visibility) -> Node {
        Node::start_with(base, name, vis, "127.0.0.1:0", Some(strict_mock().url.clone()))
    }

    /// Lets a second identity take over the exact `ip:port` a paired peer held.
    fn start_on(base: &Path, name: &str, vis: Visibility, listen: &str) -> Node {
        Node::start_with(base, name, vis, listen, None)
    }

    fn start_with(
        base: &Path,
        name: &str,
        vis: Visibility,
        listen: &str,
        rendezvous_url: Option<String>,
    ) -> Node {
        let dir = base.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let ks_path = dir.join("id.key").to_string_lossy().to_string();
        let cfg = Config {
            device_name: name.to_string(),
            device_type: DeviceType::Desktop,
            visibility: vis,
            staging_dir: dir.join("staging").to_string_lossy().to_string(),
            trust_store_path: dir.join("trust.json").to_string_lossy().to_string(),
            listen_addr: Some(listen.to_string()),
            rendezvous_url,
            stun_server: Some(String::new()),
        };
        // Re-binding a just-released port races the OS reclaiming the socket.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let core = WoooshCore::new();
            let (tx, rx) = mpsc::channel();
            let ks: Arc<dyn KeyStore> = FileKeyStore::new(ks_path.clone());
            match core.start(cfg.clone(), ks, Arc::new(Listener(tx))) {
                Ok(()) => return Node { core, rx, dir },
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(e) => panic!("node {name} failed to start on {listen}: {e}"),
            }
        }
    }

    fn addr(&self) -> String {
        self.core.listen_addr().unwrap()
    }

    fn staging(&self) -> PathBuf {
        self.dir.join("staging")
    }

    /// So a later `wait_for` cannot be satisfied by a stale event.
    fn drain(&self) {
        while self.rx.try_recv().is_ok() {}
    }
}

fn mock() -> &'static mock_rendezvous::MockRendezvous {
    static M: OnceLock<mock_rendezvous::MockRendezvous> = OnceLock::new();
    M.get_or_init(|| mock_rendezvous::MockRendezvous::start(true))
}

fn strict_mock() -> &'static mock_rendezvous::MockRendezvous {
    static M: OnceLock<mock_rendezvous::MockRendezvous> = OnceLock::new();
    M.get_or_init(|| mock_rendezvous::MockRendezvous::start(false))
}

impl Drop for Node {
    fn drop(&mut self) {
        self.core.stop();
    }
}

fn wait_for<T>(
    rx: &mpsc::Receiver<CoreEvent>,
    timeout: Duration,
    what: &str,
    f: impl Fn(&CoreEvent) -> Option<T>,
) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        let rem = deadline
            .checked_duration_since(Instant::now())
            .unwrap_or_else(|| panic!("timed out waiting for {what}"));
        match rx.recv_timeout(rem) {
            Ok(ev) => {
                if let Some(t) = f(&ev) {
                    return t;
                }
            }
            Err(e) => panic!("timed out waiting for {what}: {e}"),
        }
    }
}

fn write_random_file(path: &Path, size: u64, seed: u64) {
    use std::io::Write;
    let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
    let mut f = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    let mut buf = vec![0u8; 4 * MIB as usize];
    let mut remaining = size;
    while remaining > 0 {
        let n = std::cmp::min(remaining, buf.len() as u64) as usize;
        rng.fill_bytes(&mut buf[..n]);
        f.write_all(&buf[..n]).unwrap();
        remaining -= n as u64;
    }
    f.flush().unwrap();
}

fn b3_of(path: &Path) -> String {
    let mut hasher = blake3::Hasher::new();
    let mut f = std::fs::File::open(path).unwrap();
    std::io::copy(&mut f, &mut hasher).unwrap();
    hasher.finalize().to_hex().to_string()
}

#[test]
fn pair_via_qr() {
    let tmp = tempfile::tempdir().unwrap();
    let r = Node::start(tmp.path(), "receiver", Visibility::Everyone);
    let s = Node::start(tmp.path(), "sender", Visibility::Everyone);

    let payload = r.core.begin_pairing_qr().unwrap();
    assert!(payload.starts_with("wooosh-pair:1?pk="));

    let info = parse_pairing_qr(payload.clone()).unwrap();
    assert_eq!(info.device_name.as_deref(), Some("receiver"));
    assert_eq!(info.device_id, r.core.device_id().unwrap());
    assert!(!info.expired);

    let peer_id = s.core.pair_with_qr(payload).unwrap();
    assert_eq!(peer_id, r.core.device_id().unwrap());

    let ok = wait_for(&s.rx, Duration::from_secs(10), "sender PairingResult", |e| match e {
        CoreEvent::PairingResult { success, .. } => Some(*success),
        _ => None,
    });
    assert!(ok);
    let ok = wait_for(&r.rx, Duration::from_secs(10), "receiver PairingResult", |e| match e {
        CoreEvent::PairingResult { success, .. } => Some(*success),
        _ => None,
    });
    assert!(ok);

    let r_pk = r.core.public_key().unwrap();
    let pid2 = s.core.connect_peer(r.addr(), Some(r_pk)).unwrap();
    assert_eq!(pid2, peer_id);
    let trusted = wait_for(
        &r.rx,
        Duration::from_secs(10),
        "trusted PeerConnected on receiver",
        |e| match e {
            CoreEvent::PeerConnected { trusted, .. } if *trusted => Some(true),
            _ => None,
        },
    );
    assert!(trusted);
}

/// PairedOnly is the shipped default, so QR pairing has to get past the
/// PAIRING_REQUIRED gate while the code is displayed (§4.2 carve-out).
#[test]
fn pair_via_qr_under_paired_only() {
    let tmp = tempfile::tempdir().unwrap();
    let r = Node::start(tmp.path(), "receiver", Visibility::PairedOnly);
    let s = Node::start(tmp.path(), "sender", Visibility::PairedOnly);

    let payload = r.core.begin_pairing_qr().unwrap();
    let peer_id = s.core.pair_with_qr(payload).unwrap();
    assert_eq!(peer_id, r.core.device_id().unwrap());
    let ok = wait_for(&r.rx, Duration::from_secs(10), "receiver PairingResult", |e| match e {
        CoreEvent::PairingResult { success, .. } => Some(*success),
        _ => None,
    });
    assert!(ok);

    // The redeemed token closes the carve-out again.
    let stranger = Node::start(tmp.path(), "stranger", Visibility::Everyone);
    let err = stranger.core.connect_peer(r.addr(), None).unwrap_err();
    assert!(matches!(err, WoooshError::PairingRequired), "got {err:?}");
}

#[test]
fn pair_via_qr_rejects_bad_token_and_wrong_key() {
    let tmp = tempfile::tempdir().unwrap();
    let r = Node::start(tmp.path(), "receiver", Visibility::Everyone);
    let s = Node::start(tmp.path(), "sender", Visibility::Everyone);

    let payload = r.core.begin_pairing_qr().unwrap();
    let mut qr = wooosh_core::pairing::QrPayload::parse(&payload).unwrap();
    qr.token[0] ^= 0xFF;
    let err = s.core.pair_with_qr(qr.encode()).unwrap_err();
    assert!(matches!(err, WoooshError::Pairing(_)), "got {err:?}");
    // Shells drive the sheet off events, so every failure must arrive as one.
    expect_pairing_failure(&s, "bad token");

    let payload = r.core.begin_pairing_qr().unwrap();
    let mut qr = wooosh_core::pairing::QrPayload::parse(&payload).unwrap();
    qr.pubkey[0] ^= 0xFF;
    let err = s.core.pair_with_qr(qr.encode()).unwrap_err();
    assert!(matches!(err, WoooshError::QrKeyMismatch), "got {err:?}");
    expect_pairing_failure(&s, "wrong key");

    let payload = r.core.begin_pairing_qr().unwrap();
    let mut qr = wooosh_core::pairing::QrPayload::parse(&payload).unwrap();
    qr.expires_unix = 1;
    let err = s.core.pair_with_qr(qr.encode()).unwrap_err();
    assert!(matches!(err, WoooshError::Pairing(_)), "got {err:?}");
    expect_pairing_failure(&s, "expired QR");

    let err = s.core.pair_with_qr("not-a-wooosh-qr".to_string()).unwrap_err();
    assert!(matches!(err, WoooshError::InvalidQrPayload(_)), "got {err:?}");
    expect_pairing_failure(&s, "garbage payload");
}

/// Clears the queue afterwards so the next phase cannot see a stale event.
fn expect_pairing_failure(node: &Node, what: &str) {
    let (success, message) = wait_for(
        &node.rx,
        Duration::from_secs(10),
        &format!("PairingResult after {what}"),
        |e| match e {
            CoreEvent::PairingResult { success, message, .. } => {
                Some((*success, message.clone()))
            }
            _ => None,
        },
    );
    assert!(!success, "{what}: expected PairingResult{{success:false}}, message={message:?}");
    node.drain();
}

/// The black holes are *bound* UDP sockets, so the OS sends no ICMP
/// port-unreachable and each one costs a full connect timeout if dialled serially.
#[test]
fn pair_via_qr_races_hints_so_a_dead_hint_first_does_not_stall() {
    let tmp = tempfile::tempdir().unwrap();
    let r = Node::start(tmp.path(), "receiver", Visibility::Everyone);
    let s = Node::start(tmp.path(), "sender", Visibility::Everyone);

    let blackhole_a = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let blackhole_b = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();

    let payload = r.core.begin_pairing_qr().unwrap();
    let mut qr = wooosh_core::pairing::QrPayload::parse(&payload).unwrap();
    let live = std::mem::take(&mut qr.hints);
    qr.hints = vec![
        blackhole_a.local_addr().unwrap().to_string(),
        blackhole_b.local_addr().unwrap().to_string(),
    ];
    qr.hints.extend(live);
    assert_eq!(qr.hints.len(), 3);

    let t0 = Instant::now();
    let peer_id = s.core.pair_with_qr(qr.encode()).unwrap();
    let elapsed = t0.elapsed();
    eprintln!("[race] pair_with_qr with 2 dead hints ahead of the live one: {elapsed:?}");

    assert_eq!(peer_id, r.core.device_id().unwrap());
    // Serial dialling costs two connect timeouts before the live hint is even
    // tried; racing bounds it by the loopback handshake, so 5 s is generous.
    assert!(
        elapsed < Duration::from_secs(5),
        "hints look serial again: pairing took {elapsed:?}"
    );

    let ok = wait_for(&s.rx, Duration::from_secs(10), "sender PairingResult", |e| match e {
        CoreEvent::PairingResult { success, .. } => Some(*success),
        _ => None,
    });
    assert!(ok);
    let ok = wait_for(&r.rx, Duration::from_secs(10), "receiver PairingResult", |e| match e {
        CoreEvent::PairingResult { success, .. } => Some(*success),
        _ => None,
    });
    assert!(ok);

    // The losing dials must not leave a second connection behind.
    assert_eq!(r.core.trusted_peers().unwrap().len(), 1);
}

/// Bounded by one connect timeout, not the sum.
#[test]
fn pair_via_qr_all_hints_dead_fails_once_and_emits() {
    let tmp = tempfile::tempdir().unwrap();
    let r = Node::start(tmp.path(), "receiver", Visibility::Everyone);
    let s = Node::start(tmp.path(), "sender", Visibility::Everyone);

    let holes: Vec<std::net::UdpSocket> = (0..3)
        .map(|_| std::net::UdpSocket::bind("127.0.0.1:0").unwrap())
        .collect();

    let payload = r.core.begin_pairing_qr().unwrap();
    let mut qr = wooosh_core::pairing::QrPayload::parse(&payload).unwrap();
    qr.hints = holes.iter().map(|h| h.local_addr().unwrap().to_string()).collect();

    let t0 = Instant::now();
    let err = s.core.pair_with_qr(qr.encode()).unwrap_err();
    let elapsed = t0.elapsed();
    eprintln!("[race] pair_with_qr with 3 dead hints failed after: {elapsed:?}");

    assert!(matches!(err, WoooshError::Connect(_)), "got {err:?}");
    // Three raced hints share one 6 s deadline; serially they would be 18 s.
    assert!(
        elapsed < Duration::from_secs(12),
        "dead hints look serial again: {elapsed:?}"
    );
    expect_pairing_failure(&s, "all hints dead");
}

#[test]
fn pair_via_sas_and_mitm_codes_differ() {
    let tmp = tempfile::tempdir().unwrap();
    let a = Node::start(tmp.path(), "alice", Visibility::Everyone);
    let m = Node::start(tmp.path(), "mallory", Visibility::Everyone);
    let b = Node::start(tmp.path(), "bob", Visibility::Everyone);

    let pid_m = a.core.connect_peer(m.addr(), None).unwrap();
    a.core.request_sas_pairing(pid_m.clone()).unwrap();
    let code_a = wait_for(&a.rx, Duration::from_secs(10), "alice PairingSas", |e| match e {
        CoreEvent::PairingSas { code, .. } => Some(code.clone()),
        _ => None,
    });
    let code_m1 = wait_for(&m.rx, Duration::from_secs(10), "mallory PairingSas", |e| match e {
        CoreEvent::PairingSas { code, .. } => Some(code.clone()),
        _ => None,
    });
    assert_eq!(code_a, code_m1);
    assert_eq!(code_a.len(), 6);
    assert!(code_a.chars().all(|c| c.is_ascii_digit()));

    // Session 2, the MITM's relayed one: the exporter binds each TLS transcript,
    // so the two sessions cannot show the same code (1e-6 collision floor).
    let pid_b = m.core.connect_peer(b.addr(), None).unwrap();
    m.core.request_sas_pairing(pid_b.clone()).unwrap();
    let code_m2 = wait_for(&m.rx, Duration::from_secs(10), "mallory PairingSas 2", |e| match e {
        CoreEvent::PairingSas { peer_id, code } if *peer_id == pid_b => Some(code.clone()),
        _ => None,
    });
    let code_b = wait_for(&b.rx, Duration::from_secs(10), "bob PairingSas", |e| match e {
        CoreEvent::PairingSas { code, .. } => Some(code.clone()),
        _ => None,
    });
    assert_eq!(code_m2, code_b);
    assert_ne!(
        code_a, code_m2,
        "relayed MITM sessions must derive different SAS codes"
    );

    let a_id = a.core.device_id().unwrap();
    a.core.confirm_sas(pid_m.clone(), true).unwrap();
    m.core.confirm_sas(a_id, true).unwrap();
    let ok = wait_for(&a.rx, Duration::from_secs(10), "alice PairingResult", |e| match e {
        CoreEvent::PairingResult { success, .. } => Some(*success),
        _ => None,
    });
    assert!(ok);
    let ok = wait_for(&m.rx, Duration::from_secs(10), "mallory PairingResult", |e| match e {
        CoreEvent::PairingResult { success, .. } => Some(*success),
        _ => None,
    });
    assert!(ok);
}

fn pending_offer(base: &Path) -> (Node, Node, String, String) {
    let receiver = Node::start(base, "receiver", Visibility::Everyone);
    let sender = Node::start(base, "sender", Visibility::Everyone);
    let path = base.join("pending.txt");
    std::fs::write(&path, "pending").unwrap();
    let pid = sender.core.connect_peer(receiver.addr(), None).unwrap();
    let tid = sender.core.send(pid.clone(), vec![path.to_string_lossy().into_owned()]).unwrap();
    wait_for(&receiver.rx, Duration::from_secs(10), "offer", |e| match e {
        CoreEvent::IncomingOffer { transfer_id, .. } if transfer_id == &tid => Some(()),
        _ => None,
    });
    (sender, receiver, pid, tid)
}

fn sender_error(sender: &Node, tid: &str) -> (String, bool) {
    wait_for(&sender.rx, Duration::from_secs(5), "sender error", |e| match e {
        CoreEvent::TransferError { transfer_id, error, resumable } if transfer_id == tid => {
            Some((error.clone(), *resumable))
        }
        _ => None,
    })
}

#[test]
fn replacing_a_connection_ignores_the_old_disconnect() {
    let tmp = tempfile::tempdir().unwrap();
    let receiver = Node::start(tmp.path(), "receiver", Visibility::Everyone);
    let old = Node::start(tmp.path(), "old", Visibility::Everyone);
    let new_dir = tmp.path().join("new");
    std::fs::create_dir(&new_dir).unwrap();
    std::fs::copy(old.dir.join("id.key"), new_dir.join("id.key")).unwrap();
    let new = Node::start(tmp.path(), "new", Visibility::Everyone);
    let pid = old.core.device_id().unwrap();
    for node in [&old, &new] {
        node.core.connect_peer(receiver.addr(), None).unwrap();
        wait_for(&receiver.rx, Duration::from_secs(5), "connection", |event| match event {
            CoreEvent::PeerConnected { peer_id, .. } if peer_id == &pid => Some(()),
            _ => None,
        });
    }
    old.core.debug_send_control(&receiver.core.device_id().unwrap(), Msg::ResumeQ { tid: [9; 16] }).unwrap();
    wait_for(&old.rx, Duration::from_secs(5), "old disconnect", |event| match event {
        CoreEvent::PeerDisconnected { .. } => Some(()),
        _ => None,
    });
    let deadline = Instant::now() + Duration::from_millis(500);
    while let Ok(event) = receiver.rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        assert!(!matches!(event, CoreEvent::PeerDisconnected { peer_id } if peer_id == pid));
    }
    assert!(receiver.core.peer_connected(&pid));
}

#[test]
fn fourth_unpaired_offer_is_declined_but_paired_offers_still_arrive() {
    let tmp = tempfile::tempdir().unwrap();
    let receiver = Node::start(tmp.path(), "receiver", Visibility::Everyone);
    let sender = Node::start(tmp.path(), "sender", Visibility::Everyone);
    let pid = sender.core.connect_peer(receiver.addr(), None).unwrap();
    let path = tmp.path().join("offer.txt");
    std::fs::write(&path, "offer").unwrap();
    let send = |node: &Node| {
        node.core.send(pid.clone(), vec![path.to_string_lossy().into_owned()]).unwrap()
    };
    let prompt = |node: &Node, trusted| {
        let tid = send(node);
        let offer = wait_for(&receiver.rx, Duration::from_secs(5), "offer", |e| match e {
            CoreEvent::IncomingOffer { transfer_id, trusted, .. } => Some((transfer_id.clone(), *trusted)),
            _ => None,
        });
        assert_eq!(offer, (tid.clone(), trusted));
        receiver.core.respond_to_offer(tid.clone(), vec![]).unwrap();
        assert_eq!(sender_error(node, &tid), ("declined by receiver".into(), false));
    };
    for _ in 0..3 {
        prompt(&sender, false);
    }
    let fourth = send(&sender);
    assert_eq!(sender_error(&sender, &fourth), ("declined by receiver".into(), false));
    assert!(matches!(
        receiver.core.respond_to_offer(fourth, vec![]),
        Err(WoooshError::UnknownTransfer(_))
    ));

    // The next prompt also acts as a barrier for any unexpected fourth event.
    let paired = Node::start(tmp.path(), "paired", Visibility::Everyone);
    assert_eq!(paired.core.pair_with_qr(receiver.core.begin_pairing_qr().unwrap()).unwrap(), pid);
    for _ in 0..4 {
        prompt(&paired, true);
    }
}

#[test]
fn declined_transfer_is_evicted() {
    let tmp = tempfile::tempdir().unwrap();
    let (sender, receiver, pid, tid) = pending_offer(tmp.path());
    receiver.core.respond_to_offer(tid.clone(), vec![]).unwrap();
    assert_eq!(sender_error(&sender, &tid), ("declined by receiver".into(), false));
    assert!(receiver.core.transfer_stats(&tid).is_none());
    assert!(sender.core.transfer_stats(&tid).is_none());
    assert!(matches!(sender.core.resume_transfer(pid, tid), Err(WoooshError::UnknownTransfer(_))));
}

#[test]
fn stream_failure_and_disconnect_before_done_each_emit_one_resumable_error() {
    for fail_send in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let (sender, receiver, pid, tid) = pending_offer(tmp.path());
        if fail_send {
            std::fs::remove_file(tmp.path().join("pending.txt")).unwrap();
        } else {
            // Block finalization so all bytes arrive but DONE cannot be sent.
            let dir = receiver.staging().join(&tid);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("files"), b"blocked").unwrap();
        }
        receiver.core.respond_to_offer(tid.clone(), vec![1]).unwrap();
        if !fail_send {
            assert!(sender_error(&receiver, &tid).0.starts_with("i/o error"));
            assert_eq!(sender.core.transfer_stats(&tid).unwrap().bytes_this_attempt, 7);
            sender.core.debug_send_control(&pid, Msg::ResumeQ { tid: [9; 16] }).unwrap();
        }
        assert!(sender_error(&sender, &tid).1);
        assert!(sender.core.transfer_stats(&tid).is_some());
        let deadline = Instant::now() + Duration::from_millis(500);
        while let Ok(event) = sender.rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            assert!(!matches!(event, CoreEvent::TransferError { .. } | CoreEvent::TransferDone { .. }));
        }
    }
}

#[test]
fn disconnect_while_awaiting_decision_fails_promptly() {
    let tmp = tempfile::tempdir().unwrap();
    let (sender, _receiver, pid, tid) = pending_offer(tmp.path());
    // Trigger an explicit peer close while its QUIC runtime is still alive.
    sender.core.debug_send_control(&pid, Msg::ResumeQ { tid: [9; 16] }).unwrap();
    assert!(sender_error(&sender, &tid).1);
}

#[test]
fn disconnect_while_awaiting_resume_answer_fails_promptly() {
    let tmp = tempfile::tempdir().unwrap();
    let (sender, receiver, pid, tid) = pending_offer(tmp.path());
    sender.core.debug_send_control(&pid, Msg::ResumeQ { tid: [9; 16] }).unwrap();
    assert!(sender_error(&sender, &tid).1);
    let pid = sender.core.connect_peer(receiver.addr(), None).unwrap();
    // An unpaired receiver closes the connection on RESUME_Q without replying.
    sender.core.resume_transfer(pid, tid.clone()).unwrap();
    assert!(sender_error(&sender, &tid).1);
}

#[test]
fn cancellation_while_awaiting_decision_ignores_late_reply() {
    for local in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let (sender, receiver, _, tid) = pending_offer(tmp.path());
        let initiator = if local { &sender } else { &receiver };
        initiator.core.cancel(tid.clone(), None).unwrap();
        let expected = if local { "cancelled" } else { "cancelled by peer" };
        assert_eq!(sender_error(&sender, &tid), (expected.into(), false));

        // A late decline would produce a second error if the sender kept waiting.
        assert!(!sender_error(&receiver, &tid).1);
        assert!(sender.core.transfer_stats(&tid).is_none());
        assert!(receiver.core.transfer_stats(&tid).is_none());
        receiver.core.debug_send_control(&sender.core.device_id().unwrap(), Msg::Decision {
            tid: wooosh_core::engine::parse_tid(&tid).unwrap(),
            accept: vec![],
        }).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while let Ok(event) = sender.rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            match event {
                CoreEvent::TransferError { transfer_id, .. }
                | CoreEvent::TransferStarted { transfer_id, .. } if transfer_id == tid => {
                    panic!("sender processed a late decision after cancellation");
                }
                _ => {}
            }
        }
    }
}

#[test]
fn offer_recomputes_total_and_rejects_duplicate_ids() {
    use wooosh_core::control::FileMeta;

    let tmp = tempfile::tempdir().unwrap();
    let r = Node::start(tmp.path(), "receiver", Visibility::Everyone);
    let s = Node::start(tmp.path(), "sender", Visibility::Everyone);
    let pid = s.core.pair_with_qr(r.core.begin_pairing_qr().unwrap()).unwrap();
    let file = |fid, size| FileMeta {
        fid, name: format!("{fid}.bin"), rel_path: None, size,
        mime: "application/octet-stream".into(), b3: [0; 32], mtime: 0,
    };
    let offer = |id, files| {
        s.core.debug_send_control(&pid, Msg::Offer {
            tid: [id; 16], files, total: 1, note: None,
        }).unwrap();
    };
    let next_offer = || wait_for(&r.rx, Duration::from_secs(5), "offer", |e| match e {
        CoreEvent::IncomingOffer { transfer_id, total_bytes, .. } => {
            Some((transfer_id.clone(), *total_bytes))
        }
        _ => None,
    });
    offer(4, vec![file(1, 1), file(2, u64::MAX)]);
    let (oversized, _) = next_offer();
    assert!(matches!(
        r.core.respond_to_offer(oversized.clone(), vec![1, 2]),
        Err(WoooshError::Io(message)) if message.contains("insufficient staging space")
    ));
    assert!(!r.staging().join(&oversized).exists());
    r.core.respond_to_offer(oversized, vec![1]).unwrap();

    offer(1, vec![file(1, 100), file(2, 200)]);
    let tid = hex::encode([1; 16]);
    assert_eq!(next_offer(), (tid.clone(), 300));
    r.core.respond_to_offer(tid.clone(), vec![1, 2]).unwrap();
    offer(1, vec![file(3, 500)]);
    offer(2, vec![file(4, 5), file(4, 6)]);
    // The next valid offer is a barrier on the ordered control stream.
    offer(3, vec![file(5, 10)]);
    assert_eq!(next_offer(), (hex::encode([3; 16]), 10));
    assert!(r.core.transfer_stats(&hex::encode([2; 16])).is_none());
    assert_eq!(r.core.transfer_stats(&tid).unwrap().total, 300);
    r.core.cancel(tid.clone(), Some(1)).unwrap();
    r.core.cancel(tid.clone(), Some(2)).unwrap();
    wait_for(&r.rx, Duration::from_secs(5), "original transfer", |e| match e {
        CoreEvent::TransferDone { transfer_id, failed_files: 2, .. } if transfer_id == &tid => Some(()),
        _ => None,
    });
}

#[test]
fn cancelling_one_file_preserves_the_rest_of_the_transfer() {
    for (sender_cancels, active) in [(true, false), (false, false), (true, true), (false, true)] {
        let tmp = tempfile::tempdir().unwrap();
        let r = Node::start(tmp.path(), "receiver", Visibility::Everyone);
        let s = Node::start(tmp.path(), "sender", Visibility::Everyone);
        let pid = s.core.pair_with_qr(r.core.begin_pairing_qr().unwrap()).unwrap();
        let mut paths = Vec::new();
        for fid in 1..=8 {
            let path = tmp.path().join(format!("{fid}.bin"));
            if active && fid == 1 {
                std::fs::File::create(&path).unwrap().set_len(64 * MIB).unwrap();
            } else {
                std::fs::write(&path, [fid; 1024]).unwrap();
            }
            paths.push(path.to_string_lossy().into_owned());
        }
        let tid = s.core.send(pid, paths).unwrap();
        let timeout = Duration::from_secs(15);
        wait_for(&r.rx, timeout, "offer", |e| match e {
            CoreEvent::IncomingOffer { .. } => Some(()),
            _ => None,
        });
        let initiator = if sender_cancels { &s } else { &r };
        let accept = || r.core.respond_to_offer(tid.clone(), (1..=8).collect()).unwrap();
        if active {
            accept();
            wait_for(&initiator.rx, timeout, "active file", |e| match e {
                CoreEvent::Progress { file_id: 1, .. } => Some(()),
                _ => None,
            });
        }
        initiator.core.cancel(tid.clone(), Some(1)).unwrap();
        if !active {
            accept();
        }
        for node in [&s, &r] {
            let counts = wait_for(&node.rx, timeout, "partial completion", |e| match e {
                CoreEvent::TransferDone { ok_files, failed_files, .. } => Some((*ok_files, *failed_files)),
                CoreEvent::TransferError { error, .. } => panic!("{error}"),
                CoreEvent::FileReady { file_id: 1, .. } => panic!("cancelled file published"),
                _ => None,
            });
            assert_eq!(counts, (7, 1));
        }
        let dir = r.dir.join("staging").join(&tid);
        assert!(!dir.join("1.part").exists());
        assert!(!dir.join("files/1.bin").exists());
        for fid in 2..=8 {
            assert_eq!(std::fs::read(dir.join(format!("files/{fid}.bin"))).unwrap(), [fid; 1024]);
        }
    }
}

#[test]
fn transfer_empty_file_alone_and_with_data() {
    for mixed in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let r = Node::start(tmp.path(), "receiver", Visibility::Everyone);
        let s = Node::start(tmp.path(), "sender", Visibility::Everyone);
        let mut files = vec![("empty.bin", "")];
        if mixed {
            files.push(("data.bin", "hello"));
        }
        let mut paths = Vec::new();
        for (name, contents) in &files {
            let path = tmp.path().join(name);
            std::fs::write(&path, contents).unwrap();
            paths.push(path.to_string_lossy().into_owned());
        }
        let pid = s.core.pair_with_qr(r.core.begin_pairing_qr().unwrap()).unwrap();
        let tid = s.core.send(pid.clone(), paths).unwrap();
        let timeout = Duration::from_secs(15);
        let fids = wait_for(&r.rx, timeout, "offer", |e| match e {
            CoreEvent::IncomingOffer { transfer_id, files, .. } if transfer_id == &tid => {
                Some(files.iter().map(|f| f.fid).collect::<Vec<_>>())
            }
            _ => None,
        });
        assert_eq!(fids.len(), files.len());
        r.core.respond_to_offer(tid.clone(), fids.clone()).unwrap();

        let mut progress = Vec::new();
        for _ in &files {
            progress.push(wait_for(&s.rx, timeout, "sender final progress", |e| match e {
                CoreEvent::Progress { transfer_id, file_id, bytes_done, total_bytes, .. }
                    if transfer_id == &tid && bytes_done == total_bytes => Some((*file_id, *bytes_done)),
                _ => None,
            }));
        }
        for (fid, (_, contents)) in fids.iter().zip(&files) {
            assert!(progress.contains(&(*fid, contents.len() as u64)));
        }

        let mut ready = Vec::new();
        for _ in &files {
            ready.push(wait_for(&r.rx, timeout, "FileReady", |e| match e {
                CoreEvent::FileReady { transfer_id, staged_path, .. } if transfer_id == &tid => {
                    Some(PathBuf::from(staged_path))
                }
                _ => None,
            }));
        }
        let check_done = |node: &Node, bytes| {
            let result = wait_for(&node.rx, timeout, "TransferDone", |e| match e {
                CoreEvent::TransferDone {
                    transfer_id, ok_files, failed_files, bytes_transferred, ..
                } if transfer_id == &tid => Some((*ok_files, *failed_files, *bytes_transferred)),
                _ => None,
            });
            assert_eq!(result, (files.len() as u32, 0, bytes));
        };
        let total = files.iter().map(|(_, contents)| contents.len() as u64).sum();
        check_done(&r, total);
        assert_eq!(r.core.transfer_stats(&tid).unwrap().bytes_this_attempt, total);
        assert!(matches!(r.core.cancel(tid.clone(), None), Err(WoooshError::UnknownTransfer(_))));
        check_done(&s, total);
        for (name, contents) in &files {
            let path = r.staging().join(&tid).join("files").join(name);
            assert!(ready.contains(&path));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), *contents);
            std::fs::remove_file(path).unwrap();
        }

        // A lost DONE can cause a resume after the shell has routed the files.
        s.core.resume_transfer(pid, tid.clone()).unwrap();
        check_done(&s, 0);
        assert_eq!(r.core.transfer_stats(&tid).unwrap().bytes_this_attempt, total);
        assert!(matches!(r.core.cancel(tid.clone(), None), Err(WoooshError::UnknownTransfer(_))));
        assert_eq!(std::fs::read_dir(r.staging().join(&tid).join("files")).unwrap().count(), 0);
    }
}

#[test]
fn concurrent_files_with_the_same_name_preserve_every_payload() {
    let tmp = tempfile::tempdir().unwrap();
    let r = Node::start(tmp.path(), "receiver", Visibility::Everyone);
    let s = Node::start(tmp.path(), "sender", Visibility::Everyone);
    let mut paths = Vec::new();
    let mut expected = Vec::new();
    for seed in 0..8 {
        let dir = tmp.path().join(seed.to_string());
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("same.txt");
        write_random_file(&path, MIB, seed);
        expected.push(b3_of(&path));
        paths.push(path.to_string_lossy().into_owned());
    }
    let pid = s.core.pair_with_qr(r.core.begin_pairing_qr().unwrap()).unwrap();
    let tid = s.core.send(pid, paths).unwrap();
    let timeout = Duration::from_secs(15);
    let fids = wait_for(&r.rx, timeout, "offer", |e| match e {
        CoreEvent::IncomingOffer { transfer_id, files, .. } if transfer_id == &tid => {
            Some(files.iter().map(|f| f.fid).collect())
        }
        _ => None,
    });
    r.core.respond_to_offer(tid.clone(), fids).unwrap();
    let counts = wait_for(&r.rx, timeout, "completion", |e| match e {
        CoreEvent::TransferDone { transfer_id, ok_files, failed_files, .. } if transfer_id == &tid => {
            Some((*ok_files, *failed_files))
        }
        _ => None,
    });
    assert_eq!(counts, (8, 0));
    let dir = r.staging().join(&tid).join("files");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 8);
    let mut actual = vec![b3_of(&dir.join("same.txt"))];
    for i in 2..=8 {
        actual.push(b3_of(&dir.join(format!("same ({i}).txt"))));
    }
    actual.sort();
    expected.sort();
    assert_eq!(actual, expected);
}

#[test]
fn ledger_write_failure_does_not_interrupt_pipelined_files() {
    let tmp = tempfile::tempdir().unwrap();
    let r = Node::start(tmp.path(), "receiver", Visibility::Everyone);
    let s = Node::start(tmp.path(), "sender", Visibility::Everyone);
    let paths = (0..12).map(|i| {
        let path = tmp.path().join(format!("{i}.txt"));
        std::fs::write(&path, b"hello").unwrap();
        path.to_string_lossy().into_owned()
    }).collect();
    let pid = s.core.connect_peer(r.addr(), None).unwrap();
    let tid = s.core.send(pid, paths).unwrap();
    let timeout = Duration::from_secs(15);
    let fids = wait_for(&r.rx, timeout, "offer", |e| match e {
        CoreEvent::IncomingOffer { transfer_id, files, .. } if transfer_id == &tid => {
            Some(files.iter().map(|f| f.fid).collect())
        }
        _ => None,
    });
    // Block only the ledger rename, including the first save on acceptance.
    std::fs::create_dir_all(r.staging().join(&tid).join("ledger.json")).unwrap();
    r.core.respond_to_offer(tid.clone(), fids).unwrap();
    for node in [&r, &s] {
        let counts = wait_for(&node.rx, timeout, "completion", |e| match e {
            CoreEvent::TransferDone { transfer_id, ok_files, failed_files, .. }
                if transfer_id == &tid => Some((*ok_files, *failed_files)),
            _ => None,
        });
        assert_eq!(counts, (12, 0));
    }
}

#[test]
fn resume_after_finalize_io_error_in_the_same_session() {
    let tmp = tempfile::tempdir().unwrap();
    let r = Node::start(tmp.path(), "receiver", Visibility::Everyone);
    let s = Node::start(tmp.path(), "sender", Visibility::Everyone);
    let path = tmp.path().join("data.bin");
    // End exactly on a checkpoint boundary, with one earlier prefix to resume.
    write_random_file(&path, 32 * MIB, 42);
    let pid = s.core.pair_with_qr(r.core.begin_pairing_qr().unwrap()).unwrap();
    let tid = s.core.send(pid.clone(), vec![path.to_string_lossy().into_owned()]).unwrap();
    let timeout = Duration::from_secs(15);
    let fid = wait_for(&r.rx, timeout, "offer", |e| match e {
        CoreEvent::IncomingOffer { transfer_id, files, .. } if transfer_id == &tid => {
            Some(files[0].fid)
        }
        _ => None,
    });
    // Preallocation succeeds, but the destination directory cannot be created.
    let dir = r.staging().join(&tid);
    std::fs::create_dir_all(&dir).unwrap();
    let files = dir.join("files");
    std::fs::write(&files, b"blocked").unwrap();
    r.core.respond_to_offer(tid.clone(), vec![fid]).unwrap();
    wait_for(&r.rx, timeout, "resumable I/O error", |e| match e {
        CoreEvent::TransferError { transfer_id, resumable: true, error }
            if transfer_id == &tid && error.starts_with("i/o error") => Some(()),
        _ => None,
    });
    std::fs::remove_file(&files).unwrap();
    s.core.resume_transfer(pid, tid.clone()).unwrap();
    let bytes = wait_for(&s.rx, timeout, "resumed completion", |e| match e {
        CoreEvent::TransferDone { transfer_id, bytes_transferred, .. } if transfer_id == &tid => {
            Some(*bytes_transferred)
        }
        _ => None,
    });
    assert_eq!(bytes, 16 * MIB);
    assert_eq!(b3_of(&files.join("data.bin")), b3_of(&path));
}

#[test]
fn transfer_200mib_and_500_small_files() {
    let tmp = tempfile::tempdir().unwrap();
    let r = Node::start(tmp.path(), "receiver", Visibility::Everyone);
    let s = Node::start(tmp.path(), "sender", Visibility::Everyone);

    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    let big = src.join("big.bin");
    write_random_file(&big, 200 * MIB, 1);
    let mut paths = vec![big.to_string_lossy().to_string()];
    for i in 0..500 {
        let p = src.join(format!("small-{i:03}.bin"));
        write_random_file(&p, 100 * 1024, 1000 + i);
        paths.push(p.to_string_lossy().to_string());
    }

    // Unpaired accept-once transfer, PROTOCOL.md §4.4.
    let pid = s.core.connect_peer(r.addr(), None).unwrap();
    let tid = s.core.send(pid, paths).unwrap();

    let (offer_tid, fids, trusted, offer_key, offer_fp, offer_dt) = wait_for(
        &r.rx,
        Duration::from_secs(120),
        "IncomingOffer",
        |e| match e {
            CoreEvent::IncomingOffer {
                transfer_id,
                files,
                trusted,
                peer_pubkey,
                fingerprint,
                device_type,
                ..
            } => Some((
                transfer_id.clone(),
                files.iter().map(|f| f.fid).collect::<Vec<_>>(),
                *trusted,
                peer_pubkey.clone(),
                fingerprint.clone(),
                device_type.clone(),
            )),
            _ => None,
        },
    );
    assert_eq!(offer_tid, tid);
    assert_eq!(fids.len(), 501);
    assert!(!trusted, "unpaired sender must be untrusted");
    // The consent sheet identifies an unknown sender without deriving crypto.
    assert_eq!(offer_key, s.core.public_key().unwrap());
    assert_eq!(offer_fp, s.core.fingerprint_phrase().unwrap());
    assert!(matches!(offer_dt, Some(DeviceType::Desktop)));
    r.core.respond_to_offer(offer_tid, fids).unwrap();

    let n = wait_for(&s.rx, Duration::from_secs(60), "sender TransferStarted", |e| match e {
        CoreEvent::TransferStarted { direction: TransferDirection::Send, files, .. } => {
            Some(files.len())
        }
        _ => None,
    });
    assert_eq!(n, 501);
    let n = wait_for(&r.rx, Duration::from_secs(60), "receiver TransferStarted", |e| match e {
        CoreEvent::TransferStarted { direction: TransferDirection::Receive, files, .. } => {
            Some(files.len())
        }
        _ => None,
    });
    assert_eq!(n, 501);

    let (ok_r, fail_r, dur_r, bytes_r) = wait_for(
        &r.rx,
        Duration::from_secs(600),
        "receiver TransferDone",
        |e| match e {
            CoreEvent::TransferDone {
                ok_files,
                failed_files,
                duration_ms,
                bytes_transferred,
                ..
            } => Some((*ok_files, *failed_files, *duration_ms, *bytes_transferred)),
            _ => None,
        },
    );
    assert_eq!((ok_r, fail_r), (501, 0));
    // Completion must drain pending updates from every slot before a cold resume.
    let ledger: serde_json::Value = serde_json::from_slice(
        &std::fs::read(r.staging().join(&tid).join("ledger.json")).unwrap(),
    ).unwrap();
    let entries = ledger["files"].as_object().unwrap();
    assert_eq!(entries.len(), 501);
    for entry in entries.values() {
        assert_eq!(entry["done"], true);
        assert_eq!(entry["verified_off"], entry["size"]);
    }
    let (ok_s, fail_s, dur_s) = wait_for(
        &s.rx,
        Duration::from_secs(120),
        "sender TransferDone",
        |e| match e {
            CoreEvent::TransferDone { ok_files, failed_files, duration_ms, .. } => {
                Some((*ok_files, *failed_files, *duration_ms))
            }
            _ => None,
        },
    );
    assert_eq!((ok_s, fail_s), (501, 0));
    assert!(dur_r > 0 && dur_s > 0, "duration_ms must be reported (r={dur_r}, s={dur_s})");
    println!(
        "transfer summary: {bytes_r} bytes in {dur_r} ms ({:.1} MB/s receiver-side)",
        bytes_r as f64 / 1e6 / (dur_r as f64 / 1000.0)
    );

    let files_dir = r.staging().join(&tid).join("files");
    let received: Vec<_> = std::fs::read_dir(&files_dir).unwrap().collect();
    assert_eq!(received.len(), 501);
    assert_eq!(b3_of(&files_dir.join("big.bin")), b3_of(&big));
    for i in [0usize, 123, 499] {
        let name = format!("small-{i:03}.bin");
        assert_eq!(b3_of(&files_dir.join(&name)), b3_of(&src.join(&name)), "{name}");
    }
}

#[test]
fn resume_after_receiver_restart_does_not_resend_verified_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let total = 200 * MIB;
    let r1 = Node::start(tmp.path(), "recv", Visibility::Everyone);
    let s = Node::start(tmp.path(), "send", Visibility::Everyone);

    // RESUME_Q requires a trusted channel, so pair first.
    let payload = r1.core.begin_pairing_qr().unwrap();
    let pid = s.core.pair_with_qr(payload).unwrap();
    let r_pubkey = r1.core.public_key().unwrap();

    let big = tmp.path().join("big.bin");
    write_random_file(&big, total, 7);
    let src_hash = b3_of(&big);

    let tid = s.core.send(pid, vec![big.to_string_lossy().to_string()]).unwrap();
    let (offer_tid, fids) = wait_for(&r1.rx, Duration::from_secs(60), "offer", |e| match e {
        CoreEvent::IncomingOffer { transfer_id, files, .. } => {
            Some((transfer_id.clone(), files.iter().map(|f| f.fid).collect::<Vec<_>>()))
        }
        _ => None,
    });
    r1.core.respond_to_offer(offer_tid, fids).unwrap();

    // >40 MiB received means at least two 16 MiB ledger fsyncs have landed, so
    // the abrupt kill below leaves persisted progress behind.
    wait_for(&r1.rx, Duration::from_secs(300), "mid-transfer progress", |e| match e {
        CoreEvent::Progress { bytes_done, .. } if *bytes_done >= 40 * MIB => Some(()),
        _ => None,
    });
    r1.core.stop();

    let resumable = wait_for(
        &s.rx,
        Duration::from_secs(120),
        "sender TransferError",
        |e| match e {
            CoreEvent::TransferError { transfer_id, resumable, .. } if *transfer_id == tid => {
                Some(*resumable)
            }
            _ => None,
        },
    );
    assert!(resumable);

    // Same state dir (identity, trust store, staging + ledger), new port.
    let r2 = Node::start(tmp.path(), "recv", Visibility::Everyone);
    let pid2 = s.core.connect_peer(r2.addr(), Some(r_pubkey)).unwrap();
    s.core.resume_transfer(pid2, tid.clone()).unwrap();

    let (ok_s, _) = wait_for(&s.rx, Duration::from_secs(600), "sender TransferDone", |e| {
        match e {
            CoreEvent::TransferDone { transfer_id, ok_files, failed_files, .. }
                if *transfer_id == tid =>
            {
                Some((*ok_files, *failed_files))
            }
            _ => None,
        }
    });
    assert_eq!(ok_s, 1);

    let stats = s.core.transfer_stats(&tid).expect("sender stats");
    assert!(stats.is_sender);
    assert!(
        stats.resumed_from >= 16 * MIB,
        "receiver should have resumed from a persisted ledger offset, got {}",
        stats.resumed_from
    );
    assert_eq!(
        stats.bytes_this_attempt,
        total - stats.resumed_from,
        "second attempt must send exactly the unverified remainder"
    );
    assert!(stats.bytes_this_attempt < total, "must not re-send the whole file");
    println!(
        "resume evidence: total={total} resumed_from={} second_attempt_bytes={}",
        stats.resumed_from, stats.bytes_this_attempt
    );

    wait_for(&r2.rx, Duration::from_secs(120), "receiver TransferDone", |e| match e {
        CoreEvent::TransferDone { ok_files: 1, failed_files: 0, .. } => Some(()),
        _ => None,
    });
    let received = r2.staging().join(&tid).join("files").join("big.bin");
    assert_eq!(b3_of(&received), src_hash);
}

#[test]
fn untrusted_channel_restrictions() {
    let tmp = tempfile::tempdir().unwrap();

    // PAIRING_REQUIRED must surface as a typed error, not a transport failure.
    let r = Node::start(tmp.path(), "paired-only", Visibility::PairedOnly);
    let s = Node::start(tmp.path(), "stranger", Visibility::Everyone);
    let err = s.core.connect_peer(r.addr(), None).unwrap_err();
    assert!(matches!(err, WoooshError::PairingRequired), "got {err:?}");
    let r_pid = r.core.device_id().unwrap();
    assert!(!s.core.peer_connected(&r_pid));

    // Under Everyone, OFFER is honored untrusted but RESUME_Q is not.
    let r2 = Node::start(tmp.path(), "everyone", Visibility::Everyone);
    let pid2 = s.core.connect_peer(r2.addr(), None).unwrap();
    assert!(s.core.peer_connected(&pid2));
    s.core.debug_send_control(&pid2, Msg::ResumeQ { tid: [9; 16] }).unwrap();
    wait_for(
        &s.rx,
        Duration::from_secs(10),
        "disconnect after untrusted RESUME_Q",
        |e| match e {
            CoreEvent::PeerDisconnected { peer_id } if *peer_id == pid2 => Some(()),
            _ => None,
        },
    );
    assert!(!s.core.peer_connected(&pid2));
}

#[test]
fn pairing_reply_without_a_request_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let a = Node::start_offline_internet(tmp.path(), "waiting", Visibility::Everyone);
    let b = Node::start_offline_internet(tmp.path(), "replying", Visibility::Everyone);
    let b_id = b.core.device_id().unwrap();
    let expect_refusal = |node: &Node, peer_id: &str| {
        wait_for(&node.rx, Duration::from_secs(10), "disconnect", |e| match e {
            CoreEvent::PeerDisconnected { peer_id: p } if p == peer_id => Some(()),
            CoreEvent::PairingResult { success: true, .. } => panic!("paired without a request"),
            _ => None,
        });
        assert!(a.core.trusted_peers().unwrap().is_empty());
    };

    let a_id = b.core.connect_peer(a.addr(), None).unwrap();
    b.core.debug_send_control(&a_id, Msg::PairAccept).unwrap();
    expect_refusal(&a, &b_id);

    // Showing a code does not stand in for a request this device sent.
    a.core.begin_pairing_qr().unwrap();
    b.core.connect_peer(a.addr(), None).unwrap();
    b.core.debug_send_control(&a_id, Msg::PairAccept).unwrap();
    expect_refusal(&a, &b_id);

    // A one-time code never becomes a pairing, even with a second connection open.
    let ticket = b.core.begin_internet_ticket().unwrap();
    a.core.redeem_ticket(ticket).unwrap();
    b.drain();
    a.drain();
    b.core.connect_peer(a.addr(), None).unwrap();
    b.core.debug_send_control(&a_id, Msg::PairAccept).unwrap();
    expect_refusal(&a, &b_id);

    let qr = b.core.begin_pairing_qr().unwrap();
    a.core.pair_with_qr(qr).unwrap();
    assert_eq!(a.core.trusted_peers().unwrap().len(), 1);
}

/// SAS pairing never hands the shell a public key, so §4.5 pinning has to work
/// with the core re-deriving the pin from its own trust store.
#[test]
fn sas_paired_peer_is_pinned_on_reconnect_without_caller_key() {
    let tmp = tempfile::tempdir().unwrap();
    let a = Node::start(tmp.path(), "alice", Visibility::Everyone);
    let b = Node::start(tmp.path(), "bob", Visibility::Everyone);
    let b_addr = b.addr();
    let b_pubkey = b.core.public_key().unwrap();
    let b_id = b.core.device_id().unwrap();

    let pid_b = a.core.connect_peer(b_addr.clone(), None).unwrap();
    a.core.request_sas_pairing(pid_b.clone()).unwrap();
    wait_for(&a.rx, Duration::from_secs(10), "alice PairingSas", |e| match e {
        CoreEvent::PairingSas { .. } => Some(()),
        _ => None,
    });
    wait_for(&b.rx, Duration::from_secs(10), "bob PairingSas", |e| match e {
        CoreEvent::PairingSas { .. } => Some(()),
        _ => None,
    });
    let a_id = a.core.device_id().unwrap();
    a.core.confirm_sas(pid_b.clone(), true).unwrap();
    b.core.confirm_sas(a_id, true).unwrap();
    // PairingResult carries the raw key, so a shell can pin or revoke later.
    let (paired_key, paired_fp) =
        wait_for(&a.rx, Duration::from_secs(10), "alice PairingResult", |e| match e {
            CoreEvent::PairingResult { success: true, peer_pubkey, fingerprint, .. } => {
                Some((peer_pubkey.clone(), fingerprint.clone()))
            }
            _ => None,
        });
    assert_eq!(paired_key, b_pubkey);
    assert_eq!(paired_fp, fingerprint_phrase_for(b_pubkey.clone()).unwrap());
    wait_for(&b.rx, Duration::from_secs(10), "bob PairingResult", |e| match e {
        CoreEvent::PairingResult { success: true, .. } => Some(()),
        _ => None,
    });

    a.drain();
    let pid2 = a.core.connect_peer(b_addr.clone(), None).unwrap();
    assert_eq!(pid2, b_id);
    let (ev_key, ev_trusted, ev_dt) = wait_for(
        &a.rx,
        Duration::from_secs(10),
        "alice PeerConnected (trusted)",
        |e| match e {
            CoreEvent::PeerConnected { peer_id, peer_pubkey, trusted, device_type, .. }
                if *peer_id == b_id =>
            {
                Some((peer_pubkey.clone(), *trusted, device_type.clone()))
            }
            _ => None,
        },
    );
    assert_eq!(ev_key, b_pubkey);
    assert!(ev_trusted, "a pinned peer must reconnect as trusted");
    assert!(matches!(ev_dt, Some(DeviceType::Desktop)), "HELLO dt must reach the shell");

    b.core.stop();
    drop(b);
    let imposter = Node::start_on(tmp.path(), "imposter", Visibility::Everyone, &b_addr);
    let imposter_key = imposter.core.public_key().unwrap();
    assert_ne!(imposter_key, b_pubkey);

    let err = a.core.connect_peer(b_addr.clone(), None).unwrap_err();
    assert!(matches!(err, WoooshError::KeyChanged), "got {err:?}");
    let (peer_id, expected, presented) =
        wait_for(&a.rx, Duration::from_secs(10), "alice KeyChanged", |e| match e {
            CoreEvent::KeyChanged { peer_id, expected_pubkey, presented_pubkey } => {
                Some((peer_id.clone(), expected_pubkey.clone(), presented_pubkey.clone()))
            }
            _ => None,
        });
    assert_eq!(peer_id, b_id);
    assert_eq!(expected, b_pubkey);
    assert_eq!(presented, Some(imposter_key), "the offending key must be reported");
    // No silent re-pin: bob's pin is untouched and the imposter is not stored.
    let pinned: Vec<Vec<u8>> =
        a.core.trusted_peers().unwrap().into_iter().map(|p| p.pubkey).collect();
    assert_eq!(pinned, vec![b_pubkey]);
}

#[test]
fn trusted_peers_reflects_pair_and_revoke() {
    let tmp = tempfile::tempdir().unwrap();
    let r = Node::start(tmp.path(), "receiver", Visibility::Everyone);
    let s = Node::start(tmp.path(), "sender", Visibility::Everyone);
    let r_pubkey = r.core.public_key().unwrap();
    let r_id = r.core.device_id().unwrap();

    assert!(s.core.trusted_peers().unwrap().is_empty());

    let payload = r.core.begin_pairing_qr().unwrap();
    s.core.pair_with_qr(payload).unwrap();
    wait_for(&s.rx, Duration::from_secs(10), "sender PairingResult", |e| match e {
        CoreEvent::PairingResult { success: true, .. } => Some(()),
        _ => None,
    });
    wait_for(&r.rx, Duration::from_secs(10), "receiver PairingResult", |e| match e {
        CoreEvent::PairingResult { success: true, .. } => Some(()),
        _ => None,
    });

    let list = s.core.trusted_peers().unwrap();
    assert_eq!(list.len(), 1);
    let p = &list[0];
    assert_eq!(p.pubkey, r_pubkey);
    assert_eq!(p.device_id, r_id);
    assert_eq!(p.device_name, "receiver");
    assert!(matches!(p.device_type, Some(DeviceType::Desktop)));
    assert_eq!(p.fingerprint, r.core.fingerprint_phrase().unwrap());
    assert_eq!(p.fingerprint, fingerprint_phrase_for(r_pubkey.clone()).unwrap());
    assert!(p.paired_at > 0 && p.last_seen >= p.paired_at);

    let r_list = r.core.trusted_peers().unwrap();
    assert_eq!(r_list.len(), 1);
    assert_eq!(r_list[0].pubkey, s.core.public_key().unwrap());
    assert_eq!(r_list[0].device_name, "sender");

    assert!(s.core.revoke_peer(p.pubkey.clone()).unwrap());
    assert!(s.core.trusted_peers().unwrap().is_empty());
    assert!(!s.core.revoke_peer(r_pubkey.clone()).unwrap(), "second revoke is a no-op");

    // Revoking drops the pin memory too: untrusted again, not KEY_CHANGED.
    s.drain();
    let pid = s.core.connect_peer(r.addr(), None).unwrap();
    let trusted = wait_for(
        &s.rx,
        Duration::from_secs(10),
        "sender PeerConnected after revoke",
        |e| match e {
            CoreEvent::PeerConnected { peer_id, trusted, .. } if *peer_id == pid => Some(*trusted),
            _ => None,
        },
    );
    assert!(!trusted, "revoked peer must come back untrusted");
}

#[test]
fn key_changed_on_pin_mismatch() {
    let tmp = tempfile::tempdir().unwrap();
    let victim = Node::start(tmp.path(), "victim", Visibility::Everyone);
    let imposter = Node::start(tmp.path(), "imposter", Visibility::Everyone);
    let s = Node::start(tmp.path(), "sender", Visibility::Everyone);

    let victim_key = victim.core.public_key().unwrap();
    let err = s.core.connect_peer(imposter.addr(), Some(victim_key)).unwrap_err();
    assert!(matches!(err, WoooshError::KeyChanged), "got {err:?}");
    wait_for(&s.rx, Duration::from_secs(10), "KeyChanged event", |e| match e {
        CoreEvent::KeyChanged { .. } => Some(()),
        _ => None,
    });

    let ok_pid = s.core.connect_peer(victim.addr(), Some(victim.core.public_key().unwrap()));
    assert!(ok_pid.is_ok());
}

#[test]
fn internet_ticket_key_changed_reports_presented_key() {
    let tmp = tempfile::tempdir().unwrap();
    let publisher = Node::start_offline_internet(tmp.path(), "publisher", Visibility::Everyone);
    let client = Node::start_offline_internet(tmp.path(), "client", Visibility::Everyone);
    let code = publisher.core.begin_internet_ticket().unwrap();
    let mut ticket = wooosh_core::inet::NetTicket::parse(&code).unwrap();
    ticket.node_id = [42; 32];

    let err = client.core.redeem_ticket(ticket.encode()).unwrap_err();
    assert!(matches!(err, WoooshError::KeyChanged), "got {err:?}");
    let (expected, presented) = wait_for(&client.rx, Duration::from_secs(5), "KeyChanged", |e| match e {
        CoreEvent::KeyChanged { expected_pubkey, presented_pubkey, .. } => Some((expected_pubkey.clone(), presented_pubkey.clone())),
        _ => None,
    });
    assert_eq!(expected, ticket.node_id);
    assert_eq!(presented, Some(publisher.core.public_key().unwrap()));
}

/// PROTOCOL.md §9, redeemer-sends direction; the shells ship the opposite one,
/// covered below. Both sessions are on this machine, so punching finds a
/// direct path through a host or loopback candidate.
#[test]
fn internet_ticket_transfer_end_to_end() {
    let tmp = tempfile::tempdir().unwrap();
    let r = Node::start_offline_internet(tmp.path(), "net-receiver", Visibility::Everyone);
    let s = Node::start_offline_internet(tmp.path(), "net-sender", Visibility::Everyone);

    let ticket = r.core.begin_internet_ticket().unwrap();
    assert!(ticket.starts_with("wooosh-net:2?nid="), "got {ticket}");

    let info = wooosh_core::parse_internet_ticket(ticket.clone()).unwrap();
    assert_eq!(info.device_name.as_deref(), Some("net-receiver"));
    assert_eq!(info.device_id, r.core.device_id().unwrap());
    assert_eq!(info.node_id, r.core.public_key().unwrap());
    assert!(!info.expired);

    let peer_id = s.core.redeem_ticket(ticket).unwrap();
    // A device must not appear as two identities depending on the path.
    assert_eq!(peer_id, r.core.device_id().unwrap());
    assert_eq!(
        wooosh_core::device_id_for(r.core.public_key().unwrap()).unwrap(),
        peer_id
    );

    // Redeeming authorises one session and pairs nothing (PROTOCOL.md §9.8).
    let redeemer = wait_for(&s.rx, Duration::from_secs(20), "sender TicketRedeemed", |e| match e {
        CoreEvent::TicketRedeemed { peer_id, .. } => Some(peer_id.clone()),
        _ => None,
    });
    assert_eq!(redeemer, r.core.device_id().unwrap());
    let publisher = wait_for(&r.rx, Duration::from_secs(20), "receiver TicketRedeemed", |e| match e {
        CoreEvent::TicketRedeemed { peer_id, .. } => Some(peer_id.clone()),
        _ => None,
    });
    assert_eq!(publisher, s.core.device_id().unwrap());
    assert!(s.core.trusted_peers().unwrap().is_empty(), "redeeming wrote a pin");
    assert!(r.core.trusted_peers().unwrap().is_empty(), "publishing wrote a pin");

    let src = tmp.path().join("net-payload.bin");
    write_random_file(&src, 3 * MIB, 0xBEEF);
    let want = b3_of(&src);

    let tid = s
        .core
        .send(peer_id, vec![src.to_string_lossy().to_string()])
        .unwrap();

    let (rtid, fids) = wait_for(&r.rx, Duration::from_secs(30), "IncomingOffer", |e| match e {
        CoreEvent::IncomingOffer { transfer_id, files, .. } => {
            Some((transfer_id.clone(), files.iter().map(|f| f.fid).collect::<Vec<_>>()))
        }
        _ => None,
    });
    assert_eq!(rtid, tid);
    r.core.respond_to_offer(rtid.clone(), fids).unwrap();

    let staged = wait_for(&r.rx, Duration::from_secs(60), "FileReady", |e| match e {
        CoreEvent::FileReady { staged_path, .. } => Some(staged_path.clone()),
        _ => None,
    });
    assert_eq!(b3_of(Path::new(&staged)), want);

    let (ok_files, failed, bytes) =
        wait_for(&r.rx, Duration::from_secs(30), "TransferDone", |e| match e {
            CoreEvent::TransferDone { ok_files, failed_files, bytes_transferred, .. } => {
                Some((*ok_files, *failed_files, *bytes_transferred))
            }
            _ => None,
        });
    assert_eq!((ok_files, failed), (1, 0));
    assert_eq!(bytes, 3 * MIB);

    let dir = wait_for(&s.rx, Duration::from_secs(30), "TransferStarted", |e| match e {
        CoreEvent::TransferStarted { direction, .. } => Some(matches!(direction, TransferDirection::Send)),
        _ => None,
    });
    assert!(dir);
}

/// `PairedOnly` is the shipped default, and the internet path never pairs, so a
/// visibility check reading `trusted` alone kills an already-burned ticket.
#[test]
fn internet_ticket_transfer_works_under_paired_only() {
    let tmp = tempfile::tempdir().unwrap();
    let r = Node::start_offline_internet(tmp.path(), "po-receiver", Visibility::PairedOnly);
    let s = Node::start_offline_internet(tmp.path(), "po-sender", Visibility::PairedOnly);

    let ticket = r.core.begin_internet_ticket().unwrap();
    let peer_id = s.core.redeem_ticket(ticket).unwrap();

    wait_for(&r.rx, Duration::from_secs(20), "receiver TicketRedeemed", |e| match e {
        CoreEvent::TicketRedeemed { peer_id, .. } => Some(peer_id.clone()),
        _ => None,
    });

    let src = tmp.path().join("po-payload.bin");
    write_random_file(&src, 1 * MIB, 0x5A5A);
    let want = b3_of(&src);

    let tid = s
        .core
        .send(peer_id, vec![src.to_string_lossy().to_string()])
        .unwrap();

    // The regression: PairedOnly used to close here, so the OFFER never landed.
    let (rtid, fids) = wait_for(&r.rx, Duration::from_secs(30), "IncomingOffer", |e| match e {
        CoreEvent::IncomingOffer { transfer_id, files, .. } => {
            Some((transfer_id.clone(), files.iter().map(|f| f.fid).collect::<Vec<_>>()))
        }
        _ => None,
    });
    assert_eq!(rtid, tid);
    r.core.respond_to_offer(rtid, fids).unwrap();

    let staged = wait_for(&r.rx, Duration::from_secs(60), "FileReady", |e| match e {
        CoreEvent::FileReady { staged_path, .. } => Some(staged_path.clone()),
        _ => None,
    });
    assert_eq!(b3_of(Path::new(&staged)), want);

    assert!(s.core.trusted_peers().unwrap().is_empty());
    assert!(r.core.trusted_peers().unwrap().is_empty());
}

/// The shells publish from the sender (PROTOCOL.md §9.3); the engine must
/// permit either direction.
#[test]
fn internet_publisher_can_send_to_the_redeemer_under_paired_only() {
    let tmp = tempfile::tempdir().unwrap();
    let pubr = Node::start_offline_internet(tmp.path(), "pub-sender", Visibility::PairedOnly);
    let red = Node::start_offline_internet(tmp.path(), "red-receiver", Visibility::PairedOnly);

    let ticket = pubr.core.begin_internet_ticket().unwrap();
    let publisher_id = red.core.redeem_ticket(ticket).unwrap();
    assert_eq!(publisher_id, pubr.core.device_id().unwrap());

    let redeemer_id =
        wait_for(&pubr.rx, Duration::from_secs(20), "publisher TicketRedeemed", |e| match e {
            CoreEvent::TicketRedeemed { peer_id, .. } => Some(peer_id.clone()),
            _ => None,
        });
    assert_eq!(redeemer_id, red.core.device_id().unwrap());

    let src = tmp.path().join("pub-payload.bin");
    write_random_file(&src, 1 * MIB, 0x3C3C);
    let want = b3_of(&src);

    let tid = pubr
        .core
        .send(redeemer_id, vec![src.to_string_lossy().to_string()])
        .unwrap();

    let (rtid, fids) = wait_for(&red.rx, Duration::from_secs(30), "IncomingOffer", |e| match e {
        CoreEvent::IncomingOffer { transfer_id, files, .. } => {
            Some((transfer_id.clone(), files.iter().map(|f| f.fid).collect::<Vec<_>>()))
        }
        _ => None,
    });
    assert_eq!(rtid, tid);
    red.core.respond_to_offer(rtid, fids).unwrap();

    let staged = wait_for(&red.rx, Duration::from_secs(60), "FileReady", |e| match e {
        CoreEvent::FileReady { staged_path, .. } => Some(staged_path.clone()),
        _ => None,
    });
    assert_eq!(b3_of(Path::new(&staged)), want);

    assert!(pubr.core.trusted_peers().unwrap().is_empty());
    assert!(red.core.trusted_peers().unwrap().is_empty());
}

/// A ticket is a capability: single-use, and dead once the publisher ends it.
#[test]
fn internet_ticket_is_single_use_and_revocable() {
    let tmp = tempfile::tempdir().unwrap();
    let r = Node::start_offline_internet(tmp.path(), "cap-receiver", Visibility::Everyone);
    let s1 = Node::start_offline_internet(tmp.path(), "cap-sender-1", Visibility::Everyone);
    let s2 = Node::start_offline_internet(tmp.path(), "cap-sender-2", Visibility::Everyone);

    let ticket = r.core.begin_internet_ticket().unwrap();
    assert_eq!(s1.core.redeem_ticket(ticket.clone()).unwrap(), r.core.device_id().unwrap());

    // The room already holds two; the rendezvous turns the third away (§9.4).
    let err = s2.core.redeem_ticket(ticket).unwrap_err();
    assert!(matches!(err, WoooshError::Pairing(_)), "got {err:?}");
    expect_pairing_failure(&s2, "reused ticket");
    assert!(!r
        .core
        .trusted_peers()
        .unwrap()
        .iter()
        .any(|p| p.pubkey == s2.core.public_key().unwrap()));

    // Withdrawn: the publisher left its room, so the redeemer is told at once.
    let ticket2 = r.core.begin_internet_ticket().unwrap();
    r.core.end_internet_ticket().unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let started = Instant::now();
    let err = s2.core.redeem_ticket(ticket2).unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(5), "withdrawn ticket took {:?}", started.elapsed());
    assert!(matches!(err, WoooshError::Pairing(_)), "got {err:?}");
    expect_pairing_failure(&s2, "withdrawn ticket");
}

/// DESIGN.md §9.1: the rendezvous is configurable, can be switched off, and a
/// bad setting fails loudly at publish time rather than producing a dead code.
#[test]
fn rendezvous_url_is_settable_validated_and_switchable_off() {
    let tmp = tempfile::tempdir().unwrap();
    let r = Node::start_offline_internet(tmp.path(), "rv-cfg", Visibility::Everyone);
    assert!(r.core.begin_internet_ticket().is_ok());

    // A typo in Settings must not take the internet path down.
    let err = r.core.set_rendezvous_url(Some("not a url".into())).unwrap_err();
    assert!(matches!(err, WoooshError::InvalidArgument(_)), "got {err:?}");
    assert!(r.core.begin_internet_ticket().is_ok(), "rejected URL still changed the setting");

    r.core.set_rendezvous_url(Some(String::new())).unwrap();
    let err = r.core.begin_internet_ticket().unwrap_err();
    assert!(matches!(err, WoooshError::RendezvousUnavailable(_)), "got {err:?}");

    r.core.set_rendezvous_url(Some("http://127.0.0.1:9".into())).unwrap();
    let err = r.core.begin_internet_ticket().unwrap_err();
    assert!(matches!(err, WoooshError::RendezvousUnavailable(_)), "got {err:?}");

    r.core.set_rendezvous_url(Some(mock().url.clone())).unwrap();
    let t = wooosh_core::parse_internet_ticket(r.core.begin_internet_ticket().unwrap()).unwrap();
    assert!(!t.expired);
}

/// The relay carries a whole transfer when no direct path forms (§9.6), and the
/// per-file cap is checked on metadata before the OFFER.
#[test]
fn relayed_transfer_completes_and_enforces_the_size_cap() {
    let tmp = tempfile::tempdir().unwrap();
    let s = Node::start_offline_internet(tmp.path(), "relay-sender", Visibility::Everyone);
    let r = Node::start_offline_internet(tmp.path(), "relay-receiver", Visibility::Everyone);
    s.core.debug_force_relay(true).unwrap();
    r.core.debug_force_relay(true).unwrap();

    let ticket = s.core.begin_internet_ticket().unwrap();
    s.drain();
    r.core.redeem_ticket(ticket).unwrap();
    // The shells warn about the small limit before anything is picked.
    let relayed_peer = wait_for(&r.rx, Duration::from_secs(20), "PeerRoute relayed", |e| match e {
        CoreEvent::PeerRoute { peer_id, relayed: true } => Some(peer_id.clone()),
        _ => None,
    });
    let receiver_id = wait_for(&s.rx, Duration::from_secs(20), "TicketRedeemed", |e| match e {
        CoreEvent::TicketRedeemed { peer_id, .. } => Some(peer_id.clone()),
        _ => None,
    });
    assert_ne!(relayed_peer, receiver_id, "each side reports the other");

    let src = tmp.path().join("relayed.bin");
    write_random_file(&src, 4 * MIB, 0xACE);
    let want = b3_of(&src);
    s.core.send(receiver_id.clone(), vec![src.to_string_lossy().to_string()]).unwrap();
    let (rtid, fids) = wait_for(&r.rx, Duration::from_secs(30), "IncomingOffer", |e| match e {
        CoreEvent::IncomingOffer { transfer_id, files, .. } => {
            Some((transfer_id.clone(), files.iter().map(|f| f.fid).collect::<Vec<_>>()))
        }
        _ => None,
    });
    r.core.respond_to_offer(rtid, fids).unwrap();
    let staged = wait_for(&r.rx, Duration::from_secs(60), "relayed FileReady", |e| match e {
        CoreEvent::FileReady { staged_path, .. } => Some(staged_path.clone()),
        _ => None,
    });
    assert_eq!(b3_of(Path::new(&staged)), want);

    // Sparse: the cap is decided on metadata, so no gigabyte is ever written.
    let big = tmp.path().join("too-big.bin");
    std::fs::File::create(&big).unwrap().set_len(wooosh_core::relay_max_file_bytes() + 1).unwrap();
    let tid = s.core.send(receiver_id, vec![big.to_string_lossy().to_string()]).unwrap();
    let err = wait_for(&s.rx, Duration::from_secs(30), "relay cap TransferError", |e| match e {
        CoreEvent::TransferError { transfer_id, error, .. } if *transfer_id == tid => Some(error.clone()),
        _ => None,
    });
    assert!(err.contains("RELAY_FILE_TOO_LARGE"), "got {err}");
}

/// Production never relays Unverified clients (§9.2); with no direct path the
/// session fails with an error the shells can name, not a generic timeout.
#[test]
fn unverified_clients_are_not_relayed() {
    let tmp = tempfile::tempdir().unwrap();
    let s = Node::start_strict_internet(tmp.path(), "anon-sender", Visibility::Everyone);
    let r = Node::start_strict_internet(tmp.path(), "anon-receiver", Visibility::Everyone);
    s.core.debug_force_relay(true).unwrap();
    r.core.debug_force_relay(true).unwrap();

    let ticket = s.core.begin_internet_ticket().unwrap();
    let err = r.core.redeem_ticket(ticket).unwrap_err();
    assert!(matches!(err, WoooshError::RelayUnavailable), "got {err:?}");
}

/// The same two devices, strict rendezvous, but a direct path: no relay needed.
#[test]
fn unverified_clients_still_connect_directly() {
    let tmp = tempfile::tempdir().unwrap();
    let s = Node::start_strict_internet(tmp.path(), "anon-direct-sender", Visibility::Everyone);
    let r = Node::start_strict_internet(tmp.path(), "anon-direct-receiver", Visibility::Everyone);
    let ticket = s.core.begin_internet_ticket().unwrap();
    assert_eq!(r.core.redeem_ticket(ticket).unwrap(), s.core.device_id().unwrap());
}

/// Every outcome still reaches the host as a `PairingResult` (DESIGN.md §4).
#[test]
fn internet_ticket_rejects_bad_payloads() {
    let tmp = tempfile::tempdir().unwrap();
    let s = Node::start_offline_internet(tmp.path(), "bad-ticket-sender", Visibility::Everyone);

    let err = s.core.redeem_ticket("not-a-ticket".into()).unwrap_err();
    assert!(matches!(err, WoooshError::InvalidQrPayload(_)), "got {err:?}");
    expect_pairing_failure(&s, "garbage ticket");

    let err = s
        .core
        .redeem_ticket(s.core.begin_pairing_qr().unwrap())
        .unwrap_err();
    assert!(matches!(err, WoooshError::InvalidQrPayload(_)), "got {err:?}");
    expect_pairing_failure(&s, "QR payload as ticket");

    let expired = wooosh_core::inet::NetTicket {
        version: wooosh_core::inet::TICKET_VERSION,
        node_id: [7u8; 32],
        token: [8u8; 32],
        room: [9u8; 16],
        dn: None,
        expires_unix: 1,
    };
    let err = s.core.redeem_ticket(expired.encode()).unwrap_err();
    assert!(matches!(err, WoooshError::Pairing(_)), "got {err:?}");
    expect_pairing_failure(&s, "expired ticket");
}

/// PROTOCOL.md §4.1: a property of the channel, not of the transport.
#[test]
fn internet_paired_only_honours_a_live_ticket_and_rejects_without_one() {
    let tmp = tempfile::tempdir().unwrap();
    let r = Node::start_offline_internet(tmp.path(), "strict-receiver", Visibility::Everyone);
    let ticket = r.core.begin_internet_ticket().unwrap();
    r.core.set_visibility(Visibility::PairedOnly).unwrap();

    // A live ticket is an invitation: PairedOnly must not close before the
    // caller can present its token.
    let s = Node::start_offline_internet(tmp.path(), "strict-sender", Visibility::Everyone);
    assert_eq!(s.core.redeem_ticket(ticket.clone()).unwrap(), r.core.device_id().unwrap());
    assert!(r.core.trusted_peers().unwrap().is_empty());

    let s2 = Node::start_offline_internet(tmp.path(), "strict-sender-2", Visibility::Everyone);
    let err = s2.core.redeem_ticket(ticket).unwrap_err();
    assert!(
        matches!(err, WoooshError::PairingRequired | WoooshError::Pairing(_)),
        "got {err:?}"
    );
}

/// PROTOCOL.md §4.3 + §9.8: an internet session is the same QUIC/TLS 1.3, so
/// SAS works unchanged off-LAN.
#[test]
fn internet_sas_codes_agree() {
    let tmp = tempfile::tempdir().unwrap();
    let r = Node::start_offline_internet(tmp.path(), "sas-net-receiver", Visibility::Everyone);
    let s = Node::start_offline_internet(tmp.path(), "sas-net-sender", Visibility::Everyone);

    let ticket = r.core.begin_internet_ticket().unwrap();
    let peer_id = s.core.redeem_ticket(ticket).unwrap();
    let s_id = s.core.device_id().unwrap();

    s.core.request_sas_pairing(peer_id.clone()).unwrap();
    let a = wait_for(&s.rx, Duration::from_secs(10), "sender SAS", |e| match e {
        CoreEvent::PairingSas { code, .. } => Some(code.clone()),
        _ => None,
    });
    let b = wait_for(&r.rx, Duration::from_secs(10), "receiver SAS", |e| match e {
        CoreEvent::PairingSas { peer_id, code } if *peer_id == s_id => Some(code.clone()),
        _ => None,
    });
    assert_eq!(a, b, "SAS must agree across an internet session");
    assert_eq!(a.len(), 6);
}

#[test]
fn internet_ticket_direction_and_offer_consent_are_bound() {
    let tmp = tempfile::tempdir().unwrap();
    let publisher = Node::start_offline_internet(tmp.path(), "pub", Visibility::Everyone);
    let redeemer = Node::start_offline_internet(tmp.path(), "red", Visibility::Everyone);

    let ticket = publisher.core.begin_internet_ticket().unwrap();
    let expected_id = wooosh_core::parse_internet_ticket(ticket.clone()).unwrap().ticket_id;
    let pub_id = redeemer.core.redeem_ticket(ticket).unwrap();
    let expected_pub_id = publisher.core.device_id().unwrap();
    assert_eq!(pub_id, expected_pub_id);

    let (pub_ev_peer, pub_ev_id, pub_ev_flag) =
        wait_for(&publisher.rx, Duration::from_secs(20), "publisher TicketRedeemed", |e| match e {
            CoreEvent::TicketRedeemed { peer_id, ticket_id, published, .. } => {
                Some((peer_id.clone(), ticket_id.clone(), *published))
            }
            _ => None,
        });
    assert_eq!(pub_ev_peer, redeemer.core.device_id().unwrap());
    assert_eq!(pub_ev_id, expected_id);
    assert!(pub_ev_flag);

    let (red_ev_peer, red_ev_id, red_ev_flag) =
        wait_for(&redeemer.rx, Duration::from_secs(20), "redeemer TicketRedeemed", |e| match e {
            CoreEvent::TicketRedeemed { peer_id, ticket_id, published, .. } => {
                Some((peer_id.clone(), ticket_id.clone(), *published))
            }
            _ => None,
        });
    assert_eq!(red_ev_peer, pub_id);
    assert_eq!(red_ev_id, expected_id);
    assert!(!red_ev_flag);

    let file = tmp.path().join("sample.bin");
    write_random_file(&file, 64 * 1024, 0x11);
    let paths = vec![file.to_string_lossy().to_string()];

    publisher.core.send(pub_ev_peer.clone(), paths.clone()).unwrap();
    let (rtid, offer_ticket_id) =
        wait_for(&redeemer.rx, Duration::from_secs(20), "redeemer IncomingOffer", |e| match e {
            CoreEvent::IncomingOffer { transfer_id, ticket_id, .. } => {
                Some((transfer_id.clone(), ticket_id.clone()))
            }
            _ => None,
        });
    assert_eq!(offer_ticket_id.as_deref(), Some(expected_id.as_str()));
    redeemer.core.respond_to_offer(rtid, vec![]).unwrap();

    redeemer.core.send(pub_id.clone(), paths.clone()).unwrap();
    let (ptid, pub_offer_ticket_id) =
        wait_for(&publisher.rx, Duration::from_secs(20), "publisher IncomingOffer", |e| match e {
            CoreEvent::IncomingOffer { transfer_id, ticket_id, .. } => {
                Some((transfer_id.clone(), ticket_id.clone()))
            }
            _ => None,
        });
    assert_eq!(pub_offer_ticket_id, None);
    publisher.core.respond_to_offer(ptid, vec![]).unwrap();

    let lan_peer = publisher.core.connect_peer(redeemer.addr(), None).unwrap();
    publisher.core.send(lan_peer, paths).unwrap();
    let (ltid, lan_offer_ticket_id) =
        wait_for(&redeemer.rx, Duration::from_secs(20), "LAN IncomingOffer", |e| match e {
            CoreEvent::IncomingOffer { transfer_id, ticket_id, .. } => {
                Some((transfer_id.clone(), ticket_id.clone()))
            }
            _ => None,
        });
    assert_eq!(lan_offer_ticket_id, None);
    redeemer.core.respond_to_offer(ltid, vec![]).unwrap();
}

#[test]
fn cancelling_while_hashing_stops_offer_and_keeps_connection() {
    let tmp = tempfile::tempdir().unwrap();
    let r = Node::start(tmp.path(), "receiver", Visibility::Everyone);
    let s = Node::start(tmp.path(), "sender", Visibility::Everyone);
    let pid = s.core.connect_peer(r.addr(), None).unwrap();

    let big = tmp.path().join("big.bin");
    std::fs::File::create(&big).unwrap().set_len(1024 * MIB).unwrap();
    let small = tmp.path().join("small.txt");
    std::fs::write(&small, b"hello").unwrap();

    let cancelled_tid = s.core.send(pid.clone(), vec![big.to_string_lossy().into()]).unwrap();
    s.core.cancel(cancelled_tid.clone(), None).unwrap();
    wait_for(&s.rx, Duration::from_secs(5), "cancelled event", |e| match e {
        CoreEvent::TransferError { transfer_id, resumable: false, .. }
            if transfer_id == &cancelled_tid => Some(()),
        _ => None,
    });

    let follow_tid = s.core.send(pid, vec![small.to_string_lossy().into()]).unwrap();
    wait_for(&r.rx, Duration::from_secs(10), "follow-up offer", |e| match e {
        CoreEvent::IncomingOffer { transfer_id, .. } if transfer_id == &cancelled_tid => {
            panic!("cancelled offer arrived on receiver");
        }
        CoreEvent::IncomingOffer { transfer_id, .. } if transfer_id == &follow_tid => Some(()),
        _ => None,
    });
    r.core.respond_to_offer(follow_tid.clone(), vec![1]).unwrap();
    wait_for(&s.rx, Duration::from_secs(10), "follow-up done", |e| match e {
        CoreEvent::TransferDone { transfer_id, ok_files: 1, failed_files: 0, .. }
            if transfer_id == &follow_tid => Some(()),
        CoreEvent::TransferError { transfer_id, error, .. } if transfer_id == &follow_tid => {
            panic!("follow-up transfer failed: {error}");
        }
        _ => None,
    });

    let deadline = Instant::now() + Duration::from_millis(750);
    while let Ok(event) = r.rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        if let CoreEvent::IncomingOffer { transfer_id, .. } = event {
            assert_ne!(transfer_id, cancelled_tid, "cancelled offer arrived late");
        }
    }
}

#[test]
fn cancelling_failed_send_does_not_disrupt_next_transfer_to_unpaired_peer() {
    let tmp = tempfile::tempdir().unwrap();
    let r = Node::start(tmp.path(), "receiver", Visibility::Everyone);
    let s = Node::start(tmp.path(), "sender", Visibility::Everyone);
    let pid = s.core.connect_peer(r.addr(), None).unwrap();

    let big = tmp.path().join("big.bin");
    std::fs::File::create(&big).unwrap().set_len(256 * MIB).unwrap();
    let paths = vec![big.to_string_lossy().to_string()];

    let start_transfer = |receiver: &Node| {
        let tid = s.core.send(pid.clone(), paths.clone()).unwrap();
        wait_for(&receiver.rx, Duration::from_secs(15), "offer", |e| match e {
            CoreEvent::IncomingOffer { transfer_id, .. } if transfer_id == &tid => Some(()),
            _ => None,
        });
        receiver.core.respond_to_offer(tid.clone(), vec![1]).unwrap();
        wait_for(&s.rx, Duration::from_secs(15), "TransferStarted", |e| match e {
            CoreEvent::TransferStarted { transfer_id, .. } if transfer_id == &tid => Some(()),
            _ => None,
        });
        tid
    };

    let first_tid = start_transfer(&r);
    r.core.stop();
    drop(r);
    wait_for(&s.rx, Duration::from_secs(30), "resumable failure", |e| match e {
        CoreEvent::TransferError { transfer_id, resumable: true, .. }
            if transfer_id == &first_tid => Some(()),
        _ => None,
    });

    let r = Node::start(tmp.path(), "receiver", Visibility::Everyone);
    assert_eq!(s.core.connect_peer(r.addr(), None).unwrap(), pid);
    let second_tid = start_transfer(&r);

    s.core.cancel(first_tid, None).unwrap();
    wait_for(&s.rx, Duration::from_secs(30), "second transfer done", |e| match e {
        CoreEvent::TransferDone { transfer_id, ok_files: 1, failed_files: 0, .. }
            if transfer_id == &second_tid => Some(()),
        CoreEvent::TransferError { transfer_id, error, .. } if transfer_id == &second_tid => {
            panic!("second transfer failed after cancelling old failed send: {error}");
        }
        _ => None,
    });
}

/// The real Worker, end to end. Start it with `npm run dev` (`cf dev --mode dev`) in `Worker/`, then:
///   WOOOSH_TEST_RENDEZVOUS=http://127.0.0.1:8787 cargo test --release --test integration \
///     -- --ignored --test-threads=1 internet_ticket_via_local_worker
#[test]
#[ignore = "needs a running Worker (cf dev)"]
fn internet_ticket_via_local_worker() {
    let url = std::env::var("WOOOSH_TEST_RENDEZVOUS").expect("set WOOOSH_TEST_RENDEZVOUS");
    let tmp = tempfile::tempdir().unwrap();
    for force_relay in [false, true] {
        let s = Node::start_with(tmp.path(), &format!("wd-sender-{force_relay}"), Visibility::PairedOnly, "127.0.0.1:0", Some(url.clone()));
        let r = Node::start_with(tmp.path(), &format!("wd-receiver-{force_relay}"), Visibility::PairedOnly, "127.0.0.1:0", Some(url.clone()));
        s.core.debug_force_relay(force_relay).unwrap();
        r.core.debug_force_relay(force_relay).unwrap();

        let ticket = s.core.begin_internet_ticket().unwrap();
        s.drain();
        assert_eq!(r.core.redeem_ticket(ticket).unwrap(), s.core.device_id().unwrap());
        let receiver_id = wait_for(&s.rx, Duration::from_secs(20), "TicketRedeemed", |e| match e {
            CoreEvent::TicketRedeemed { peer_id, .. } => Some(peer_id.clone()),
            _ => None,
        });

        let src = tmp.path().join(format!("wd-{force_relay}.bin"));
        write_random_file(&src, 8 * MIB, 0xF00D);
        let want = b3_of(&src);
        s.core.send(receiver_id, vec![src.to_string_lossy().to_string()]).unwrap();
        let (rtid, fids) = wait_for(&r.rx, Duration::from_secs(60), "IncomingOffer", |e| match e {
            CoreEvent::IncomingOffer { transfer_id, files, .. } => {
                Some((transfer_id.clone(), files.iter().map(|f| f.fid).collect::<Vec<_>>()))
            }
            _ => None,
        });
        r.core.respond_to_offer(rtid, fids).unwrap();
        let staged = wait_for(&r.rx, Duration::from_secs(120), "FileReady", |e| match e {
            CoreEvent::FileReady { staged_path, .. } => Some(staged_path.clone()),
            _ => None,
        });
        assert_eq!(b3_of(Path::new(&staged)), want, "force_relay={force_relay}");
    }
}
