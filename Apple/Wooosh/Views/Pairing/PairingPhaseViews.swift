import SwiftUI

/// Must always offer a way out: a user who cannot cancel a long connect force-quits.
struct PairingProgress: View {
    let peerName: String?
    let message: String

    @Environment(AppModel.self) private var model

    var body: some View {
        VStack(spacing: 0) {
            Spacer(minLength: 0)
            VStack(spacing: 16) {
                ProgressView()
                    .controlSize(.large)
                Text(peerName.map { L.f("transfer_connecting_to", $0) } ?? L.t("transfer_connecting_generic"))
                    .font(.title3.weight(.semibold))
                    .multilineTextAlignment(.center)
                Text(message)
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .multilineTextAlignment(.center)
            }
            .frame(maxWidth: 420)
            .padding(.horizontal, 24)
            Spacer(minLength: 0)
            SheetActions {
                EmptyView()
            } secondary: {
                CancelButton { model.cancelPairing() }
            }
        }
    }
}

struct PairingFailure: View {
    let message: String
    let onRetry: () -> Void

    @Environment(AppModel.self) private var model

    var body: some View {
        PairingResult(
            symbol: "xmark.octagon.fill",
            tint: .red,
            title: L.t("pairing_failed_title"),
            message: message
        ) {
            Button(L.t("action_try_again")) {
                model.resetPairingPhase()
                onRetry()
            }
        }
    }
}

struct PairingResult<Action: View>: View {
    let symbol: String
    let tint: Color
    let title: String
    let message: String
    @ViewBuilder let action: Action

    var body: some View {
        VStack(spacing: 0) {
            Spacer(minLength: 0)
            VStack(spacing: 16) {
                Image(systemName: symbol)
                    .font(.system(size: 56))
                    .foregroundStyle(tint)
                Text(title)
                    .font(.title3.weight(.semibold))
                    .multilineTextAlignment(.center)
                Text(message)
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .multilineTextAlignment(.center)
            }
            .frame(maxWidth: 420)
            .padding(.horizontal, 24)
            Spacer(minLength: 0)
            SheetActions { action }
        }
    }
}
