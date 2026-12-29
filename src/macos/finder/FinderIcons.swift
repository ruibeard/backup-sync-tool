import Cocoa
import FinderSync

/// Draws the synced / syncing icons in Finder. The app writes what is not
/// synced yet to `finder/status.json` (see `src/sync/badges.rs`).
@objc(FinderIcons)
final class FinderIcons: FIFinderSync {
    private struct Status: Decodable {
        let root: String
        let checked: Double
        let pending: Set<String>
        let done: [String: Double]
        let skipped: Set<String>
    }

    private static let synced = "synced"
    private static let syncing = "syncing"

    private var status: Status?
    /// The watch folder, without a slash at the end.
    private var root = URL(fileURLWithPath: "/")
    /// Every folder that holds a pending file.
    private var busyFolders = Set<String>()
    /// The icon of each item that Finder shows now.
    private var shown = [URL: String]()
    private var watcher: DispatchSourceFileSystemObject?

    /// The real home folder: `NSHomeDirectory` is the sandbox container here.
    private let folder = URL(fileURLWithPath: String(cString: getpwuid(getuid()).pointee.pw_dir))
        .appendingPathComponent("Library/Application Support/BackupSyncTool/finder")

    override init() {
        super.init()
        let finder = FIFinderSyncController.default()
        finder.setBadgeImage(Self.icon("checkmark.circle.fill", .systemGreen), label: "Synced", forBadgeIdentifier: Self.synced)
        finder.setBadgeImage(Self.icon("arrow.triangle.2.circlepath.circle.fill", .systemBlue), label: "Waiting to sync", forBadgeIdentifier: Self.syncing)
        watch()
    }

    private static func icon(_ symbol: String, _ color: NSColor) -> NSImage {
        let style = NSImage.SymbolConfiguration(pointSize: 64, weight: .regular)
            .applying(.init(paletteColors: [.white, color]))
        return NSImage(systemSymbolName: symbol, accessibilityDescription: nil)?
            .withSymbolConfiguration(style) ?? NSImage()
    }

    /// The app replaces the status file in one step, so the folder changes each time.
    private func watch() {
        let fd = open(folder.path, O_EVTONLY)
        guard fd >= 0 else {
            // The app has not synced yet.
            DispatchQueue.main.asyncAfter(deadline: .now() + 5) { [weak self] in self?.watch() }
            return
        }
        let source = DispatchSource.makeFileSystemObjectSource(fileDescriptor: fd, eventMask: .write, queue: .main)
        source.setEventHandler { [weak self] in self?.load() }
        source.setCancelHandler { close(fd) }
        source.resume()
        watcher = source
        load()
    }

    private func load() {
        let data = try? Data(contentsOf: folder.appendingPathComponent("status.json"))
        status = data.flatMap { try? JSONDecoder().decode(Status.self, from: $0) }
        busyFolders = []
        for path in status?.pending ?? [] {
            for parent in Self.parents(of: path) where !busyFolders.insert(parent).inserted { break }
        }
        root = URL(fileURLWithPath: status?.root ?? "/", isDirectory: true)
        let roots: Set<URL> = status == nil ? [] : [root]
        if FIFinderSyncController.default().directoryURLs != roots {
            FIFinderSyncController.default().directoryURLs = roots
        }
        for (url, old) in shown {
            let new = icon(for: url)
            if new != old { show(new, on: url) }
        }
    }

    /// "a/b/c.txt" -> "a/b", "a", "" (the watch folder).
    private static func parents(of path: String) -> [String] {
        var out = [String]()
        var rest = Substring(path)
        while let slash = rest.lastIndex(of: "/") {
            rest = rest[..<slash]
            out.append(String(rest))
        }
        return path.isEmpty ? [] : out + [""]
    }

    private func icon(for url: URL) -> String {
        guard let status = status, url.path == root.path || url.path.hasPrefix(root.path + "/") else { return "" }
        let path = String(url.path.dropFirst(root.path.count + 1))
        let parents = Self.parents(of: path)
        guard !status.skipped.contains(path), status.skipped.isDisjoint(with: parents),
              !url.lastPathComponent.hasPrefix("~$") else { return "" }
        if status.pending.contains(path) || busyFolders.contains(path) { return Self.syncing }

        let keys: Set<URLResourceKey> = [.isDirectoryKey, .isRegularFileKey, .contentModificationDateKey, .addedToDirectoryDateKey]
        guard let file = try? url.resourceValues(forKeys: keys) else { return "" }
        let isFolder = file.isDirectory == true
        guard isFolder || file.isRegularFile == true else { return "" }
        if path.isEmpty { return Self.synced }
        // Changed, or put here, after the app last looked: not synced yet.
        let moved = status.done[path]
        let edited = isFolder ? 0 : Self.ms(file.contentModificationDate)
        if max(edited, Self.ms(file.addedToDirectoryDate)) > moved ?? status.checked { return Self.syncing }
        // The same for a folder that was put here with this item in it.
        let isNew = moved == nil && parents.contains { parent in
            let added = try? root.appendingPathComponent(parent).resourceValues(forKeys: [.addedToDirectoryDateKey])
            return !parent.isEmpty && Self.ms(added?.addedToDirectoryDate) > status.checked
        }
        return isNew ? Self.syncing : Self.synced
    }

    private static func ms(_ date: Date?) -> Double {
        (date?.timeIntervalSince1970 ?? 0) * 1000
    }

    private func show(_ icon: String, on url: URL) {
        shown[url] = icon
        FIFinderSyncController.default().setBadgeIdentifier(icon, for: url)
    }

    override func requestBadgeIdentifier(for url: URL) {
        show(icon(for: url), on: url)
    }

    override func endObservingDirectory(at url: URL) {
        shown = shown.filter { $0.key.deletingLastPathComponent().path != url.path }
    }
}
