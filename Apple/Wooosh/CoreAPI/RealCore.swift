import Foundation
import os
import WoooshCoreFFI

/// Adapts the generated FFI object to the app's seam (DESIGN.md §4). The core's
/// callback thread only yields; translation happens after, on the main actor.
/// Commands that `block_on` inside the core go off the main actor.
@MainActor
final class RealCore: WoooshCore {
    let events: AsyncStream<CoreEvent>
    private let continuation: AsyncStream<CoreEvent>.Continuation

    private let ffi = WoooshCoreFFI.WoooshCore()
    private let keyStore = KeychainKeyStore()
    private let logger = Logger(subsystem: "com.tsubuzaki.Wooosh", category: "core")

    private var started = false
    private var translateTask: Task<Void, Never>?
    private var peerInfo: [String: PeerRef] = [:]
    private var manifests: [String: [FileMeta]] = [:]

    private(set) var deviceID: String?
    private(set) var fingerprintPhrase: String?
    private(set) var listenAddress: String?

    init() {
        (events, continuation) = AsyncStream.makeStream(of: CoreEvent.self)
    }

    // MARK: - Lifecycle

    func start(config: CoreConfig) async throws {
        guard !started else { return }
        try FileManager.default.createDirectory(
            at: config.stagingDirectory, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(
            at: config.trustStoreURL.deletingLastPathComponent(),
            withIntermediateDirectories: true)

        let (rawEvents, rawContinuation) = AsyncStream.makeStream(of: WoooshCoreFFI.CoreEvent.self)
        let bridge = EventBridge(continuation: rawContinuation)

        let ffiConfig = WoooshCoreFFI.Config(
            deviceName: config.displayName,
            deviceType: config.deviceType.ffi,
            visibility: config.visibility.ffi,
            stagingDir: config.stagingDirectory.path,
            trustStorePath: config.trustStoreURL.path,
            listenAddr: config.listenAddress
        )
        // Off the main actor: `start` calls the KeyStore synchronously, and a
        // Keychain prompt on the main thread freezes the UI.
        let ffi = self.ffi
        let keyStore = self.keyStore
        try await Task.detached(priority: .userInitiated) {
            try ffi.start(config: ffiConfig, keyStore: keyStore, listener: bridge)
            // Without it the device is admitted as Unverified: direct paths only.
            try ffi.setAttestor(attestor: AppAttestor())
        }.value
        started = true

        deviceID = try? ffi.deviceId()
        fingerprintPhrase = try? ffi.fingerprintPhrase()
        listenAddress = try? ffi.listenAddr()
        if keyStore.usedFallback {
            logger.error("Identity is in the file fallback store, not the Keychain (unsigned build?)")
        }
        logger.info("core started: \(self.deviceID ?? "?") on \(self.listenAddress ?? "?")")

        translateTask = Task { [weak self] in
            for await raw in rawEvents {
                guard let self, !Task.isCancelled else { return }
                self.translate(raw)
            }
        }
    }

    func stop() {
        guard started else { return }
        started = false
        translateTask?.cancel()
        translateTask = nil
        // Synchronous: the core joins its callback thread here.
        ffi.stop()
    }

    // MARK: - Configuration

    func setVisibility(_ mode: Visibility) {
        perform("setVisibility") { try self.ffi.setVisibility(mode: mode.ffi) }
    }

    // MARK: - Pairing

    func beginPairingQR() -> String {
        (try? ffi.beginPairingQr()) ?? ""
    }

    /// Parse-only: a QR is one of two places the shell may learn a peer's key.
    @discardableResult
    func peerHint(forPairingPayload payload: String) -> PeerRef? {
        guard let info = try? WoooshCoreFFI.parsePairingQr(payload: payload) else { return nil }
        let ref = PeerRef(
            id: info.deviceId,
            displayName: info.deviceName ?? "Scanned Device",
            deviceType: nil,
            fingerprint: fingerprintPhrase(forPublicKey: info.pubkey) ?? "",
            publicKey: info.pubkey
        )
        peerInfo[info.deviceId] = ref
        return ref
    }

    func pairWithQR(payload: String) {
        peerHint(forPairingPayload: payload)
        let ffi = self.ffi
        Task.detached(priority: .userInitiated) {
            // A failure is already reported by the core as a PairingResult.
            _ = try? ffi.pairWithQr(payload: payload)
        }
    }

    func confirmSAS(peerID: String, accepted: Bool) {
        perform("confirmSAS") { try self.ffi.confirmSas(peerId: peerID, accepted: accepted) }
    }

    func requestSASPairing(peerID: String) {
        do {
            try ffi.requestSasPairing(peerId: peerID)
        } catch {
            let peer = peerRef(for: peerID)
            emit(.pairingResult(peer: peer, success: false, message: pairingFailureMessage(for: error)))
        }
    }

    // MARK: - Internet path (PROTOCOL.md §9)

    func beginInternetTicket() async throws -> String {
        let ffi = self.ffi
        // Off the main actor: admission may attest, a network call to Apple.
        return try await Task.detached(priority: .userInitiated) {
            try ffi.beginInternetTicket()
        }.value
    }

    func endInternetTicket() {
        perform("endInternetTicket") { try self.ffi.endInternetTicket() }
    }

    func setRendezvousURL(_ url: String?) async throws {
        let ffi = self.ffi
        try await Task.detached(priority: .userInitiated) {
            try ffi.setRendezvousUrl(url: url)
        }.value
    }

    func ticketInfo(for ticket: String) -> TicketInfo? {
        guard let info = try? WoooshCoreFFI.parseInternetTicket(ticket: ticket) else { return nil }
        return TicketInfo(
            publicKey: info.nodeId,
            deviceID: info.deviceId,
            deviceName: info.deviceName,
            expired: info.expired
        )
    }

    @discardableResult
    func peerHint(forTicket ticket: String) -> PeerRef? {
        guard let info = ticketInfo(for: ticket) else { return nil }
        let ref = PeerRef(
            id: info.deviceID,
            displayName: info.deviceName ?? "Scanned Device",
            deviceType: nil,
            fingerprint: fingerprintPhrase(forPublicKey: info.publicKey) ?? "",
            publicKey: info.publicKey
        )
        peerInfo[info.deviceID] = ref
        return ref
    }

    func redeemTicket(_ ticket: String) {
        peerHint(forTicket: ticket)
        let ffi = self.ffi
        Task.detached(priority: .userInitiated) {
            // Success arrives as TicketRedeemed: this path never pairs (§9.4).
            // A failure is already reported by the core as a PairingResult.
            _ = try? ffi.redeemTicket(ticket: ticket)
        }
    }

    // MARK: - Connections

    func connectPeer(addr: String, expectedPublicKey: Data?) async throws -> String {
        let ffi = self.ffi
        return try await Task.detached(priority: .userInitiated) {
            try ffi.connectPeer(addr: addr, expectedPubkey: expectedPublicKey)
        }.value
    }

    // MARK: - Transfers

    func send(peerID: String, urls: [URL]) -> TransferID {
        do {
            let raw = try ffi.send(peerId: peerID, files: urls.map(\.path))
            return TransferID(raw: raw)
        } catch {
            // A transfer row always appears, so fail through the event stream.
            let tid = TransferID(raw: UUID().uuidString)
            emitFailure(tid, error)
            return tid
        }
    }

    /// `transferErrorMessage` turns the core's text into copy, so this passes it on raw.
    private func emitFailure(_ transferID: TransferID, _ error: Error) {
        let message = (error as? WoooshCoreFFI.WoooshError).map(coreErrorText) ?? ""
        emit(.transferError(transferID: transferID, message: message, resumable: false))
    }

    func respondToOffer(transferID: TransferID, acceptedFileIDs: [UInt32]) {
        do {
            try ffi.respondToOffer(transferId: transferID.raw, acceptedFileIds: acceptedFileIDs)
        } catch {
            logger.error("respondToOffer failed: \(coreErrorMessage(error))")
            // The core keeps a failed offer open, so the sender would wait for an answer.
            try? ffi.respondToOffer(transferId: transferID.raw, acceptedFileIds: [])
            emitFailure(transferID, error)
        }
    }

    func cancel(transferID: TransferID) {
        perform("cancel") { try self.ffi.cancel(transferId: transferID.raw, fileId: nil) }
    }

    func revokePeer(publicKey: Data) {
        perform("revokePeer") { _ = try self.ffi.revokePeer(pubkey: publicKey) }
    }

    // MARK: - Trust store (canonical, read-through)

    func trustedPeers() -> [TrustedPeerInfo] {
        do {
            return try ffi.trustedPeers().map(TrustedPeerInfo.init(ffi:))
        } catch {
            logger.error("trustedPeers failed: \(coreErrorMessage(error))")
            return []
        }
    }

    func fingerprintPhrase(forPublicKey publicKey: Data) -> String? {
        try? WoooshCoreFFI.fingerprintPhraseFor(pubkey: publicKey)
    }

    func deviceID(forPublicKey publicKey: Data) -> String? {
        try? WoooshCoreFFI.deviceIdFor(pubkey: publicKey)
    }

    // MARK: - Event translation (main actor)

    private func translate(_ raw: WoooshCoreFFI.CoreEvent) {
        switch raw {
        case .peerConnected(let peerId, let peerPubkey, let deviceName, let deviceType,
                            let fingerprint, let trusted):
            let ref = PeerRef(
                id: peerId,
                displayName: deviceName.isEmpty ? (peerInfo[peerId]?.displayName ?? "Unknown Device") : deviceName,
                deviceType: deviceType?.appType ?? peerInfo[peerId]?.deviceType,
                fingerprint: fingerprint,
                publicKey: peerPubkey
            )
            peerInfo[peerId] = ref
            emit(.peerConnected(peer: ref, trusted: trusted))

        case .peerDisconnected(let peerId):
            emit(.peerDisconnected(peerID: peerId))

        case .peerRoute(let peerId, let relayed):
            emit(.peerRoute(peerID: peerId, relayed: relayed))

        case .pairingSas(let peerId, let code):
            emit(.pairingSAS(peer: peerRef(for: peerId), sixDigits: code))

        case .ticketRedeemed(let peerId, let peerPubkey, let deviceName):
            let ref = PeerRef(
                id: peerId,
                displayName: deviceName.isEmpty ? L.t("peer_unnamed") : deviceName,
                deviceType: peerInfo[peerId]?.deviceType,
                fingerprint: fingerprintPhrase(forPublicKey: peerPubkey) ?? "",
                publicKey: peerPubkey
            )
            peerInfo[peerId] = ref
            emit(.ticketRedeemed(peer: ref))

        case .pairingResult(let peerId, let peerPubkey, let fingerprint,
                            let success, let message):
            var ref = peerRef(for: peerId)
            ref.fingerprint = fingerprint
            ref.publicKey = peerPubkey
            // On success the core puts the peer's device name in `message`.
            if success, let name = message, !name.isEmpty {
                ref.displayName = name
            }
            peerInfo[peerId] = ref
            emit(.pairingResult(peer: ref, success: success,
                                message: success ? nil : pairingFailureMessage(message)))

        case .incomingOffer(let transferId, let peerId, let peerPubkey, let fromName,
                            let deviceType, let trusted, let fingerprint, let files, _):
            let ref = PeerRef(
                id: peerId,
                displayName: fromName,
                deviceType: deviceType?.appType ?? peerInfo[peerId]?.deviceType,
                fingerprint: fingerprint,
                publicKey: peerPubkey
            )
            peerInfo[peerId] = ref
            let manifest = files.map(FileMeta.init(ffi:))
            manifests[transferId] = manifest
            emit(.incomingOffer(transferID: TransferID(raw: transferId), from: ref,
                                trusted: trusted, manifest: manifest))

        case .transferStarted(let transferId, let peerId, let direction, let files, _):
            let manifest = files.map(FileMeta.init(ffi:))
            manifests[transferId] = manifest
            emit(.transferStarted(transferID: TransferID(raw: transferId), peerID: peerId,
                                  outgoing: direction == .send, manifest: manifest))

        case .progress(let transferId, let fileId, let bytesDone, let totalBytes,
                       let rateBps, let etaSecs):
            emit(.progress(transferID: TransferID(raw: transferId), fileID: fileId,
                           bytes: Int64(clamping: bytesDone),
                           totalBytes: Int64(clamping: totalBytes),
                           rate: Double(rateBps), eta: TimeInterval(etaSecs)))

        case .fileReady(let transferId, let fileId, let stagedPath, let kind):
            emit(.fileReady(transferID: TransferID(raw: transferId), fileID: fileId,
                            stagedURL: URL(fileURLWithPath: stagedPath), kind: kind.appKind))

        case .transferDone(let transferId, let okFiles, _, let bytesTransferred, let durationMs):
            manifests[transferId] = nil
            emit(.transferDone(
                transferID: TransferID(raw: transferId),
                summary: TransferSummary(fileCount: Int(okFiles),
                                         totalBytes: Int64(clamping: bytesTransferred),
                                         duration: Double(durationMs) / 1000)))

        case .transferError(let transferId, let error, let resumable):
            emit(.transferError(transferID: TransferID(raw: transferId),
                                message: error, resumable: resumable))

        case .keyChanged(let peerId, let expectedPubkey, let presentedPubkey):
            var ref = peerRef(for: peerId)
            // The pin identifies the peer the user trusted, not the answerer.
            ref.publicKey = expectedPubkey
            ref.fingerprint = fingerprintPhrase(forPublicKey: expectedPubkey) ?? ref.fingerprint
            emit(.keyChanged(peer: ref, expectedPublicKey: expectedPubkey,
                             presentedPublicKey: presentedPubkey))
        }
    }

    private func peerRef(for peerID: String) -> PeerRef {
        if let known = peerInfo[peerID] { return known }
        if let pinned = trustedPeers().first(where: { $0.deviceID == peerID }) {
            let ref = PeerRef(
                id: peerID,
                displayName: pinned.displayName,
                deviceType: pinned.deviceType,
                fingerprint: pinned.fingerprint,
                publicKey: pinned.publicKey
            )
            peerInfo[peerID] = ref
            return ref
        }
        let ref = PeerRef(id: peerID, displayName: "Unknown Device",
                          deviceType: nil, fingerprint: "")
        peerInfo[peerID] = ref
        return ref
    }

    private func emit(_ event: CoreEvent) {
        continuation.yield(event)
    }

    private func perform(_ label: String, _ body: () throws -> Void) {
        do {
            try body()
        } catch {
            logger.error("\(label) failed: \(coreErrorMessage(error))")
        }
    }
}

// MARK: - Event bridge (core thread → main actor)

/// On the core's callback thread: blocking here stalls every later event.
private final class EventBridge: WoooshCoreFFI.CoreEventListener, @unchecked Sendable {
    private let continuation: AsyncStream<WoooshCoreFFI.CoreEvent>.Continuation

    init(continuation: AsyncStream<WoooshCoreFFI.CoreEvent>.Continuation) {
        self.continuation = continuation
    }

    func onEvent(event: WoooshCoreFFI.CoreEvent) {
        continuation.yield(event)
    }
}

// MARK: - Type bridging

private extension FileMeta {
    init(ffi: WoooshCoreFFI.OfferedFile) {
        self.init(id: ffi.fid, name: ffi.name,
                  size: Int64(clamping: ffi.size), mime: ffi.mime)
    }
}

private extension WoooshCoreFFI.FileKind {
    var appKind: FileKind {
        switch self {
        case .photo: .photo
        case .video: .video
        case .document: .document
        }
    }
}

private extension TrustedPeerInfo {
    init(ffi: WoooshCoreFFI.TrustedPeer) {
        self.init(
            publicKey: ffi.pubkey,
            deviceID: ffi.deviceId,
            displayName: ffi.deviceName,
            deviceType: ffi.deviceType?.appType,
            fingerprint: ffi.fingerprint,
            pairedAt: Date(timeIntervalSince1970: TimeInterval(ffi.pairedAt)),
            lastSeen: Date(timeIntervalSince1970: TimeInterval(ffi.lastSeen))
        )
    }
}

extension WoooshCoreFFI.DeviceType {
    var appType: DeviceType {
        switch self {
        case .phone: .phone
        case .tablet: .tablet
        case .laptop: .laptop
        case .desktop: .desktop
        }
    }
}

extension DeviceType {
    var ffi: WoooshCoreFFI.DeviceType {
        switch self {
        case .phone: .phone
        case .tablet: .tablet
        case .laptop: .laptop
        case .desktop: .desktop
        }
    }
}

extension Visibility {
    var ffi: WoooshCoreFFI.Visibility {
        switch self {
        case .everyone: .everyone
        case .pairedOnly: .pairedOnly
        case .off: .off
        }
    }
}

// MARK: - Errors

/// Reporting a close code such as `PAIRING_REQUIRED` as a generic transport
/// failure is a conformance bug. The raw text stays in the log.
enum RelayLimit {
    /// Formatted once: the value is a compile-time constant in the core.
    static let text = ByteCountFormatter.string(
        fromByteCount: Int64(clamping: WoooshCoreFFI.relayMaxFileBytes()),
        countStyle: .file
    )
}

func coreErrorMessage(_ error: Error) -> String {
    if let error = error as? AppModel.ConnectionError { return error.localizedDescription }
    guard let error = error as? WoooshCoreFFI.WoooshError else {
        return L.t("error_transfer_failed")
    }
    switch error {
    case .PairingRequired: return L.t("error_pairing_required")
    case .VersionMismatch: return L.t("error_version_mismatch")
    case .KeyChanged: return L.t("error_key_changed")
    case .QrKeyMismatch: return L.t("error_qr_key_mismatch")
    case .InvalidQrPayload: return L.t("error_invalid_qr")
    case .Pairing(let message):
        return message.contains("expired") ? L.t("error_pairing_expired") : L.t("error_pairing_failed")
    case .RelayFileTooLarge:
        return L.f("error_relay_file_too_large", RelayLimit.text)
    case .RelayUnavailable: return L.t("error_relay_unavailable")
    case .RendezvousQuota: return L.t("error_internet_quota")
    case .RendezvousUnavailable, .RendezvousRetry: return L.t("error_internet_unavailable")
    case .Connect: return L.t("error_connect")
    case .UnknownPeer: return L.t("error_unknown_peer")
    case .NotStarted: return L.t("error_not_started")
    case .AlreadyStarted: return L.t("error_already_started")
    case .Crypto: return L.t("error_crypto")
    case .Io: return L.t("error_io")
    case .Transfer(let message), .Protocol(let message), .InvalidArgument(let message):
        return transferErrorMessage(message)
    case .UnknownTransfer: return L.t("error_unknown_transfer")
    }
}

/// Rendezvous outcomes reach events as the core's error text (PROTOCOL.md §9).
private func internetErrorMessage(_ text: String) -> String? {
    if text.contains("relay_file_too_large") { return L.f("error_relay_file_too_large", RelayLimit.text) }
    if text.contains("relay_unavailable") { return L.t("error_relay_unavailable") }
    if text.contains("rendezvous_quota") { return L.t("error_internet_quota") }
    if text.contains("rendezvous_unavailable") { return L.t("error_internet_unavailable") }
    return nil
}

/// Every pairing failure, from an event or a thrown call, arrives as the core's English text.
/// Close-code tokens come first: their prose also contains words the later cases match.
func pairingFailureMessage(_ raw: String?) -> String {
    let text = (raw ?? "").lowercased()
    if let internet = internetErrorMessage(text) { return internet }
    let key: String
    if text.contains("pairing_required") { key = "error_pairing_needs_code" }
    else if text.contains("qr_key_mismatch") { key = "error_qr_key_mismatch" }
    else if text.contains("key_changed") { key = "error_key_changed" }
    else if text.contains("version_mismatch") { key = "error_version_mismatch" }
    else if text.contains("token_invalid") { key = "error_pairing_code_rejected" }
    else if text.contains("invalid qr payload") { key = "error_invalid_qr" }
    else if text.contains("expired") { key = "error_pairing_code_expired_detail" }
    else if text.contains("sas confirmation timed out") { key = "error_sas_timeout" }
    else if text.contains("timed out") { key = "error_pairing_timeout" }
    else if text.contains("rejected locally") { key = "error_pairing_failed" }
    else if text.contains("rejected") { key = "error_pairing_declined" }
    else if text.contains("closed") { key = "error_pairing_dropped" }
    else if text.hasPrefix("connect failed") || text.hasPrefix("i/o error") { key = "error_pairing_timeout" }
    else { key = "error_pairing_failed" }
    return L.t(key)
}

/// A thrown pairing call: the same mapping, from the error's own core text.
func pairingFailureMessage(for error: Error) -> String {
    guard let error = error as? WoooshCoreFFI.WoooshError else { return coreErrorMessage(error) }
    return pairingFailureMessage(coreErrorText(error))
}

private func coreErrorText(_ error: WoooshCoreFFI.WoooshError) -> String {
    // `localizedDescription` is UniFFI's `String(reflecting:)`, which wraps the text in the case name.
    switch error {
    case .NotStarted(let message), .AlreadyStarted(let message), .Io(let message),
         .Crypto(let message), .Connect(let message), .UnknownPeer(let message),
         .KeyChanged(let message), .QrKeyMismatch(let message), .PairingRequired(let message),
         .VersionMismatch(let message), .Pairing(let message), .InvalidQrPayload(let message),
         .Transfer(let message), .UnknownTransfer(let message), .Protocol(let message),
         .InvalidArgument(let message), .RelayFileTooLarge(let message),
         .RelayUnavailable(let message), .RendezvousQuota(let message),
         .RendezvousUnavailable(let message), .RendezvousRetry(let message):
        return message
    }
}

/// The core's outcome tokens are internal English; answer them with real copy.
func transferErrorMessage(_ raw: String) -> String {
    let text = raw.lowercased()
    if let internet = internetErrorMessage(text) { return internet }
    if text.contains("declined") || text.contains("rejected") {
        return L.t("error_declined_by_peer")
    }
    if text.contains("cancelled by peer") || text.contains("canceled by peer") {
        return L.t("error_cancelled_by_peer")
    }
    if text.contains("cancel") { return L.t("transfer_state_cancelled") }
    if text.contains("timed out") || text.contains("timeout") { return L.t("error_no_answer") }
    if text.contains("pairing_required") { return L.t("error_pairing_required") }
    if text.contains("version_mismatch") { return L.t("error_version_mismatch") }
    if text.contains("key_changed") { return L.t("error_key_changed") }
    if text.hasPrefix("i/o error") { return L.t("error_io") }
    if text.hasPrefix("unknown transfer") { return L.t("error_unknown_transfer") }
    if text.hasPrefix("unknown peer") { return L.t("error_unknown_peer") }
    return L.t("error_transfer_failed")
}
