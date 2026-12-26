import Foundation
#if os(iOS)
import os
import Photos
#endif

/// Destinations for a verified staged file (DESIGN.md §6): iOS sends media to
/// Photos (add-only) and documents, plus media Photos will not take, to Documents/
/// (Files via UIFileSharingEnabled),
/// macOS everything to ~/Downloads. Collisions append " (2)", never overwrite,
/// and staging is only cleared once the file has really landed.
enum StorageRouter {
    enum RoutingError: Error {
        case photosPermissionDenied
        case destinationUnavailable
    }

    /// `url` is nil for Photos insertions: the app may keep no path for those.
    struct Placement {
        let label: String
        let url: URL?
    }

    static func route(stagedURL: URL, kind: FileKind) async throws -> Placement {
        #if os(iOS)
        if kind != .document {
            do {
                try await saveToPhotoLibrary(stagedURL: stagedURL, kind: kind)
                try? FileManager.default.removeItem(at: stagedURL)
                return Placement(label: L.t("storage_location_photos"), url: nil)
            } catch {
                // Photos denied or refused it; staging is out of the user's reach, Files is not.
                logger.error("Photos refused a received file, saving to Files: \(error)")
            }
        }
        guard let documents = FileManager.default.urls(
            for: .documentDirectory, in: .userDomainMask).first else {
            throw RoutingError.destinationUnavailable
        }
        let url = try moveAvoidingCollision(from: stagedURL, intoDirectory: documents)
        return Placement(label: L.t("storage_location_files"), url: url)
        #else
        guard let downloads = FileManager.default.urls(
            for: .downloadsDirectory, in: .userDomainMask).first else {
            throw RoutingError.destinationUnavailable
        }
        let url = try moveAvoidingCollision(from: stagedURL, intoDirectory: downloads)
        return Placement(label: L.t("storage_location_downloads"), url: url)
        #endif
    }

    #if os(iOS)
    private static let logger = Logger(subsystem: "com.tsubuzaki.Wooosh", category: "storage")

    private static func saveToPhotoLibrary(stagedURL: URL, kind: FileKind) async throws {
        let status = await PHPhotoLibrary.requestAuthorization(for: .addOnly)
        guard status == .authorized || status == .limited else {
            throw RoutingError.photosPermissionDenied
        }
        try await PHPhotoLibrary.shared().performChanges {
            let request = PHAssetCreationRequest.forAsset()
            let options = PHAssetResourceCreationOptions()
            options.shouldMoveFile = false
            request.addResource(
                with: kind == .video ? .video : .photo,
                fileURL: stagedURL,
                options: options
            )
        }
    }
    #endif

    @discardableResult
    static func moveAvoidingCollision(from source: URL, intoDirectory directory: URL) throws -> URL {
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        let destination = uniqueDestination(for: source.lastPathComponent, in: directory)
        try FileManager.default.moveItem(at: source, to: destination)
        return destination
    }

    static func uniqueDestination(for filename: String, in directory: URL) -> URL {
        let base = (filename as NSString).deletingPathExtension
        let ext = (filename as NSString).pathExtension
        var candidate = directory.appendingPathComponent(filename)
        var counter = 2
        while FileManager.default.fileExists(atPath: candidate.path) {
            let name = ext.isEmpty ? "\(base) (\(counter))" : "\(base) (\(counter)).\(ext)"
            candidate = directory.appendingPathComponent(name)
            counter += 1
        }
        return candidate
    }
}
