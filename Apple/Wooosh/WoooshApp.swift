import SwiftUI
#if os(iOS)
import UIKit
#else
import AppKit
#endif

@main
struct WoooshApp: App {

    #if DEBUG && ATELIER_SCREENSHOTS && os(macOS)
    init() {
        ScreenshotWindow.listen()
    }
    #endif
    @State private var model = AppModel()

    private var terminationNotification: Notification.Name {
        #if os(iOS)
        UIApplication.willTerminateNotification
        #else
        NSApplication.willTerminateNotification
        #endif
    }

    private var root: some View {
        DeviceListView()
            .environment(model)
            .task {
                await model.start()
            }
            // Explicit teardown: releasing the FFI object implicitly drops the
            // tokio runtime at an arbitrary moment, which is how FFI apps hang on quit.
            .onReceive(NotificationCenter.default.publisher(for: terminationNotification)) { _ in
                model.shutdown()
            }
        #if os(iOS)
            .modifier(ReceivedFilePreview())
        #endif
    }

    #if DEBUG && ATELIER_SCREENSHOTS && os(macOS)
    @ViewBuilder
    private var screenshotContent: some View {
        if ScreenshotStage.current == .pair {
            let japanese = Locale.preferredLanguages.first?.hasPrefix("ja") == true
            let peer = PeerRef(id: "SAMPLE", displayName: japanese ? "ヒマリのiPad Pro" : "Himari’s iPad Pro",
                               deviceType: .tablet, fingerprint: "")
            SASSheet(request: SASRequest(peer: peer, sixDigits: "317028", startedAt: .now))
                .environment(model)
                .frame(minWidth: 500, minHeight: 560)
                .allowsHitTesting(false)
        } else if ScreenshotStage.current == .trusted {
            PairDeviceView()
                .environment(model)
                .frame(minWidth: 500, minHeight: 620)
        } else if ScreenshotStage.current == .settings {
            SettingsView()
                .environment(model)
                .frame(minWidth: 540, minHeight: 670)
                .task { await model.start() }
        } else if ScreenshotStage.current == .outgoing {
            Group {
                if let transfer = model.transfers.transfers.first {
                    TransferProgressView(transfer: transfer)
                } else {
                    ProgressView()
                }
            }
            .environment(model)
            .frame(minWidth: 500, minHeight: 600)
            .task { await model.start() }
        } else if ScreenshotStage.current != .devices {
            Group {
                if let transfer = model.transfers.pendingOffer {
                    IncomingOfferSheet(offer: transfer)
                } else {
                    ProgressView()
                }
            }
            .environment(model)
            .frame(minWidth: 500, minHeight: 600)
            .task { await model.start() }
        } else {
            root.frame(minWidth: 500, minHeight: 620)
        }
    }
    #endif

    #if os(macOS)
    var body: some Scene {
        WindowGroup {
            #if DEBUG && ATELIER_SCREENSHOTS
            screenshotContent
            #else
            root
            #endif
        }
        // The window is a device list, not a canvas. The minimum comes from
        // `DeviceListView`'s frame, so the list and its sheets cannot be clipped.
        .defaultSize(width: 460, height: 620)
        .windowResizability(.contentMinSize)
        .windowToolbarStyle(.unified)

        // Mac settings live behind ⌘, in the app menu; iOS keeps the sheet.
        Settings {
            SettingsView()
                .environment(model)
        }
    }
    #else
    var body: some Scene {
        WindowGroup {
            root
        }
    }
    #endif
}
