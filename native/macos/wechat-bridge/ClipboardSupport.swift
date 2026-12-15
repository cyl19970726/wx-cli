import AppKit
import Foundation

struct ClipboardFailure: Error, CustomStringConvertible {
    let description: String
    init(_ message: String) { description = message }
}

struct ClipboardSnapshot {
    let items: [[(NSPasteboard.PasteboardType, Data)]]
    let changeCount: Int
    let board: NSPasteboard

    static func capture(board: NSPasteboard = .general) throws -> ClipboardSnapshot {
        let count = board.changeCount
        var saved: [[(NSPasteboard.PasteboardType, Data)]] = []
        var byteCount = 0
        let sourceItems = board.pasteboardItems
        guard sourceItems != nil || (board.types ?? []).isEmpty else {
            throw ClipboardFailure("Clipboard has types but its items are unavailable")
        }
        for item in sourceItems ?? [] {
            guard !item.types.isEmpty else { throw ClipboardFailure("Clipboard item has no readable types") }
            var savedItem: [(NSPasteboard.PasteboardType, Data)] = []
            for type in item.types {
                guard let data = item.data(forType: type) else { throw ClipboardFailure("Cannot snapshot a clipboard item") }
                byteCount += data.count
                guard byteCount <= 16_000_000 else { throw ClipboardFailure("Clipboard snapshot exceeds 16 MB") }
                savedItem.append((type, data))
            }
            saved.append(savedItem)
        }
        guard board.changeCount == count else { throw ClipboardFailure("Clipboard changed during snapshot") }
        return ClipboardSnapshot(items: saved, changeCount: count, board: board)
    }

    func restore(ifCurrentCount count: Int) throws {
        guard VisualParameters.mayRestoreClipboard(ownedCount: count, currentCount: board.changeCount) else {
            throw ClipboardFailure("Clipboard changed externally; preserving its current contents")
        }
        var objects: [NSPasteboardItem] = []
        for saved in items {
            let item = NSPasteboardItem()
            for (type, data) in saved {
                guard item.setData(data, forType: type) else { throw ClipboardFailure("Cannot rebuild clipboard item") }
            }
            objects.append(item)
        }
        guard board.changeCount == count else { throw ClipboardFailure("Clipboard changed before restoration") }
        board.clearContents()
        let clearedCount = board.changeCount
        if !objects.isEmpty {
            guard board.changeCount == clearedCount else { throw ClipboardFailure("Clipboard changed before item restoration") }
            guard board.writeObjects(objects) else { throw ClipboardFailure("Could not restore original clipboard") }
        }
    }
}

/// How a composer read left the clipboard.
enum ClipboardRestoration: Equatable {
    /// The snapshot taken before the read is back exactly.
    case restored
    /// Copy was never pressed and the clipboard changed outside the helper;
    /// that change is kept.
    case keptExternal
    /// The snapshot could not be put back; the helper's neutral text is there.
    case neutral
}

/// Fixed plain text left in place of a snapshot that cannot be put back. It
/// holds nothing from the composer, and the next send can snapshot it.
let clipboardNeutralText = "WX-BRIDGE-CLIPBOARD-RESET"

/// The helper's ownership of the clipboard for one composer read, in a fixed
/// order: snapshot the clipboard, put the helper's sentinel in, read (press
/// Copy and inspect what it wrote), restore, and only then return the read's
/// verdict or rethrow its refusal.
///
/// Once Copy is pressed the clipboard holds what the helper's own Copy wrote:
/// WeChat's rich-text draft when the composer was not empty, which a later
/// snapshot cannot read ("Cannot snapshot a clipboard item"). So after Copy the
/// snapshot always goes back, whatever the read found; if it cannot go back
/// exactly, the neutral text goes in its place and the caller records that in
/// the attempt. Before Copy only an unchanged sentinel is replaced, so a change
/// made outside the helper is kept.
final class ComposerClipboard {
    let snapshot: ClipboardSnapshot
    let sentinel: String
    let ownedCount: Int
    private(set) var copyPressed = false

    init(board: NSPasteboard = .general, sentinel: String) throws {
        snapshot = try ClipboardSnapshot.capture(board: board)
        self.sentinel = sentinel
        ownedCount = try setClipboardString(sentinel, snapshot: snapshot)
    }

    /// Call immediately before pressing Copy.
    func pressingCopy() {
        copyPressed = true
    }

    func settle(restore: (ClipboardSnapshot, Int) throws -> Void = { try $0.restore(ifCurrentCount: $1) })
        -> ClipboardRestoration {
        let board = snapshot.board
        if !copyPressed && board.changeCount != ownedCount {
            return .keptExternal
        }
        do {
            try restore(snapshot, board.changeCount)
            return .restored
        } catch {
            board.clearContents()
            _ = board.setString(clipboardNeutralText, forType: .string)
            return .neutral
        }
    }

    /// Restore the clipboard, report how, then return the read's value or
    /// rethrow its refusal. A read that succeeded still fails when the
    /// snapshot could not be put back.
    func finish<T>(_ outcome: Result<T, Error>,
                   restore: (ClipboardSnapshot, Int) throws -> Void = { try $0.restore(ifCurrentCount: $1) },
                   record: (ClipboardRestoration) -> Void) throws -> T {
        let settled = settle(restore: restore)
        record(settled)
        let value = try outcome.get()
        guard settled == .restored else {
            throw ClipboardFailure("Could not restore original clipboard")
        }
        return value
    }
}

func setClipboardString(_ value: String, snapshot: ClipboardSnapshot) throws -> Int {
    let board = snapshot.board
    guard board.changeCount == snapshot.changeCount else { throw ClipboardFailure("Clipboard changed before helper write") }
    board.clearContents()
    let clearedCount = board.changeCount
    guard board.changeCount == clearedCount else { throw ClipboardFailure("Clipboard changed before temporary text write") }
    guard board.setString(value, forType: .string) else {
        try? snapshot.restore(ifCurrentCount: clearedCount)
        throw ClipboardFailure("Could not set temporary plain text clipboard")
    }
    return board.changeCount
}

func setClipboardImage(_ image: LoadedImage, snapshot: ClipboardSnapshot) throws -> Int {
    let board = snapshot.board
    guard board.changeCount == snapshot.changeCount else {
        throw ClipboardFailure("Clipboard changed before image write")
    }
    // Both representations contain the already validated decoded image. A
    // file URL would invite the receiver to open a path after our validation.
    let png = try MediaSupport.pngData(image.image)
    guard png.count <= MediaSupport.maximumBytes * 12,
          let tiff = NSBitmapImageRep(cgImage: image.image).tiffRepresentation,
          tiff.count <= MediaSupport.maximumBytes * 12 else {
        throw ClipboardFailure("Native image representation is too large")
    }
    let item = NSPasteboardItem()
    guard item.setData(png, forType: .png), item.setData(tiff, forType: .tiff) else {
        throw ClipboardFailure("Cannot create native image pasteboard item")
    }
    board.clearContents()
    let clearedCount = board.changeCount
    guard board.changeCount == clearedCount, board.writeObjects([item]) else {
        try? snapshot.restore(ifCurrentCount: clearedCount)
        throw ClipboardFailure("Could not write native image pasteboard item")
    }
    do {
        _ = try MediaSupport.copiedImage(from: board, expected: image.pixels)
    } catch {
        try? snapshot.restore(ifCurrentCount: board.changeCount)
        throw error
    }
    return board.changeCount
}

// A Copy may change pasteboard ownership more than once. Prove the final
// raster, not a particular number of ownership changes.
func copiedImageReplacingSentinel(from board: NSPasteboard, ownedCount: Int,
                                  sentinel: String, expected: ImagePixels) throws -> (String, Int) {
    let count = board.changeCount
    guard count > ownedCount, board.string(forType: .string) != sentinel,
          board.changeCount == count else {
        throw ClipboardFailure("Image Copy did not replace sentinel with stable clipboard ownership (before: \(ownedCount), after: \(count))")
    }
    let type = try MediaSupport.copiedImage(from: board, expected: expected)
    guard board.changeCount == count else {
        throw ClipboardFailure("Clipboard changed during image decoding")
    }
    return (type, count)
}
