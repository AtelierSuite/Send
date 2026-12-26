import SwiftUI

/// The sending half of the internet path (PROTOCOL.md §9). Nothing is paired: the code
/// authorises one transfer, and no fingerprint is shown because there is nothing to check.
struct SendOverInternetView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss

    @State private var picking = false
    @State private var ticket: String?
    @State private var minting = false
    @State private var failed = false
    @State private var recipientID: String?

    var body: some View {
        content
        .fileImporter(isPresented: $picking, allowedContentTypes: [.item],
                      allowsMultipleSelection: true) { result in
            guard case .success(let urls) = result, !urls.isEmpty else { return }
            guard model.stageInternetSend(urls: urls) else {
                failed = true
                return
            }
            mint()
        }
        // A live capability, so it dies with the screen rather than lingering until expiry.
        .onDisappear { if recipientID == nil && (ticket != nil || minting || failed) { model.endInternetTicket() } }
        .onChange(of: model.ticketRedeemedPeerID) { _, peerID in
            guard let peerID, recipientID == nil else { return }
            recipientID = peerID
            model.completeInternetSend(to: peerID)
        }
    }

    @ViewBuilder
    private var content: some View {
        VStack(spacing: 0) {
            ScrollView {
                VStack(spacing: 16) {
                    if let recipientID {
                        status(symbol: "checkmark.circle.fill", tint: .green,
                               title: L.t("internet_send_started_title"),
                               body: L.t("internet_send_started_body"))
                        if model.isRelayed(peerID: recipientID) {
                            Text(L.f("internet_relayed_limit", RelayLimit.text))
                                .font(.callout)
                                .foregroundStyle(.secondary)
                                .multilineTextAlignment(.center)
                        }
                    } else if let ticket {
                        QRCodeView(payload: ticket, accessibilityKey: "internet_qr_a11y")
                            .frame(width: 240, height: 240)
                            .padding(14)
                            .background(.white, in: .rect(cornerRadius: 20))
                        Text(L.t("internet_send_ready_body"))
                            .font(.callout)
                            .foregroundStyle(.secondary)
                            .multilineTextAlignment(.center)
                        ProgressView()
                            .controlSize(.small)
                        Text(L.t("internet_send_waiting"))
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                    } else if minting {
                        ProgressView()
                            .controlSize(.large)
                            .padding(.top, 40)
                        Text(L.t("internet_preparing"))
                            .font(.callout)
                            .foregroundStyle(.secondary)
                    } else {
                        status(symbol: "globe", tint: .secondary,
                               title: L.t("internet_send_title"),
                               body: L.t("internet_send_intro_body"))
                        Text(L.t("internet_service_note"))
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                            .multilineTextAlignment(.center)
                    }
                    if failed {
                        Text(L.t("error_ticket_failed"))
                            .font(.callout)
                            .foregroundStyle(.red)
                            .multilineTextAlignment(.center)
                    }
                }
                .frame(maxWidth: 420)
                .frame(maxWidth: .infinity)
                .padding(.horizontal, 20)
                .padding(.top, 8)
            }
            .scrollBounceBehavior(.basedOnSize)

            SheetActions {
                if recipientID != nil {
                    DoneButton { dismiss() }
                } else if ticket == nil {
                    Button(L.t("action_choose_files"), systemImage: "doc.badge.plus") {
                        picking = true
                    }
                    .disabled(minting)
                } else {
                    CancelButton { dismiss() }
                }
            }
        }
    }

    private func status(symbol: String, tint: Color, title: String, body: String) -> some View {
        VStack(spacing: 16) {
            Image(systemName: symbol)
                .font(.system(size: 56))
                .foregroundStyle(tint)
                .padding(.top, 16)
            Text(title)
                .font(.title3.weight(.semibold))
                .multilineTextAlignment(.center)
            Text(body)
                .font(.callout)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
        }
    }

    private func mint() {
        minting = true
        failed = false
        Task {
            defer { minting = false }
            do {
                ticket = try await model.beginInternetTicket()
            } catch {
                failed = true
            }
        }
    }
}
