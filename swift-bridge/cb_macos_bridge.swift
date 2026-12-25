import Foundation
import Darwin

// macOS APFS 클라우드 전용(dataless) 파일 플래그 — 파일을 다운로드(Hydration)시키지 않고 로컬 여부 판별
let SF_DATALESS: UInt32 = 0x40000000

struct LocalBridgeInfo: Codable {
    let provider: String
    let name: String
    let root: String
}

struct DiscoverResponse: Codable {
    let gdrive: [LocalBridgeInfo]
    let onedrive: [LocalBridgeInfo]
    let icloud: [LocalBridgeInfo]
}

struct DiskFreeResponse: Codable {
    let free_bytes: UInt64
}

struct UploadStateResponse: Codable {
    let state: String
}

struct EvictResponse: Codable {
    let ok: Bool
    let error: String
}

func emitJSON<T: Encodable>(_ value: T) {
    let encoder = JSONEncoder()
    if let data = try? encoder.encode(value),
       let text = String(data: data, encoding: .utf8) {
        print(text)
    } else {
        fputs("{\"error\":\"JSON encoding failed\"}\n", stderr)
        exit(1)
    }
}

func isDirectory(_ url: URL) -> Bool {
    var isDir: ObjCBool = false
    return FileManager.default.fileExists(atPath: url.path, isDirectory: &isDir) && isDir.boolValue
}

func handleDiscover() {
    let home = FileManager.default.homeDirectoryForCurrentUser
    let icloudRoot = home
        .appendingPathComponent("Library")
        .appendingPathComponent("Mobile Documents")
        .appendingPathComponent("com~apple~CloudDocs")
    let cloudStorageRoot = home
        .appendingPathComponent("Library")
        .appendingPathComponent("CloudStorage")

    var gdrive: [LocalBridgeInfo] = []
    var onedrive: [LocalBridgeInfo] = []
    var icloud: [LocalBridgeInfo] = []

    if isDirectory(icloudRoot) {
        icloud.append(LocalBridgeInfo(provider: "icloud", name: "iCloud Drive", root: icloudRoot.path))
    }

    if isDirectory(cloudStorageRoot),
       let entries = try? FileManager.default.contentsOfDirectory(
           at: cloudStorageRoot,
           includingPropertiesForKeys: [.isDirectoryKey],
           options: [.skipsHiddenFiles]
       ) {
        let sorted = entries.sorted { $0.lastPathComponent.lowercased() < $1.lastPathComponent.lowercased() }
        for entry in sorted {
            guard isDirectory(entry) else { continue }
            let name = entry.lastPathComponent
            let low = name.lowercased()
            if low.hasPrefix("googledrive") {
                gdrive.append(LocalBridgeInfo(provider: "gdrive", name: name, root: entry.path))
            } else if low.hasPrefix("onedrive") {
                onedrive.append(LocalBridgeInfo(provider: "onedrive", name: name, root: entry.path))
            }
        }
    }

    emitJSON(DiscoverResponse(gdrive: gdrive, onedrive: onedrive, icloud: icloud))
}

func handleDiskFree(_ pathArg: String?) {
    let homePath = FileManager.default.homeDirectoryForCurrentUser.path
    let target: String
    if let p = pathArg, !p.isEmpty, FileManager.default.fileExists(atPath: p) {
        target = p
    } else {
        target = homePath
    }

    do {
        let attrs = try FileManager.default.attributesOfFileSystem(forPath: target)
        if let freeNum = attrs[.systemFreeSize] as? NSNumber {
            emitJSON(DiskFreeResponse(free_bytes: freeNum.uint64Value))
            return
        }
    } catch {
        // fallback below
    }

    var statBuf = statvfs()
    if statvfs(target, &statBuf) == 0 {
        let freeBytes = UInt64(statBuf.f_bavail) * UInt64(statBuf.f_frsize)
        emitJSON(DiskFreeResponse(free_bytes: freeBytes))
    } else {
        emitJSON(DiskFreeResponse(free_bytes: 0))
    }
}

func isDownloadedLocally(_ path: String) -> Bool {
    guard FileManager.default.fileExists(atPath: path) else {
        return false
    }

    var st = stat()
    if lstat(path, &st) == 0 {
        if (st.st_flags & SF_DATALESS) != 0 {
            return false
        }
    }

    let url = URL(fileURLWithPath: path)
    if let values = try? url.resourceValues(forKeys: [.ubiquitousItemDownloadingStatusKey]),
       let status = values.ubiquitousItemDownloadingStatus {
        return status == .current
    }
    return true
}

func handleStatusBatch() {
    let stdinData = FileHandle.standardInput.readDataToEndOfFile()
    guard let paths = try? JSONDecoder().decode([String].self, from: stdinData) else {
        emitJSON([String: Bool]())
        return
    }
    var result: [String: Bool] = [:]
    result.reserveCapacity(paths.count)
    for p in paths {
        result[p] = isDownloadedLocally(p)
    }
    emitJSON(result)
}

func handleUploadState(_ path: String) {
    guard FileManager.default.fileExists(atPath: path) else {
        emitJSON(UploadStateResponse(state: "unsupported"))
        return
    }

    let url = URL(fileURLWithPath: path)
    guard let values = try? url.resourceValues(
        forKeys: [.ubiquitousItemIsUploadedKey, .ubiquitousItemIsUploadingKey]
    ) else {
        emitJSON(UploadStateResponse(state: "unsupported"))
        return
    }

    let isUp = values.ubiquitousItemIsUploaded
    let isUploading = values.ubiquitousItemIsUploading

    if isUp == nil && isUploading == nil {
        emitJSON(UploadStateResponse(state: "unsupported"))
    } else if isUploading == true {
        emitJSON(UploadStateResponse(state: "uploading"))
    } else if isUp == true {
        emitJSON(UploadStateResponse(state: "uploaded"))
    } else {
        emitJSON(UploadStateResponse(state: "pending"))
    }
}

func handleEvict(_ path: String) {
    guard FileManager.default.fileExists(atPath: path) else {
        emitJSON(EvictResponse(ok: false, error: "파일이 존재하지 않습니다."))
        return
    }
    // 규칙 준수: 절대 removeItem/unlink를 사용하지 않고 공식 evictUbiquitousItem만 호출
    let url = URL(fileURLWithPath: path)
    do {
        try FileManager.default.evictUbiquitousItem(at: url)
        emitJSON(EvictResponse(ok: true, error: ""))
    } catch {
        emitJSON(EvictResponse(ok: false, error: error.localizedDescription))
    }
}

func handleOpen(_ target: String) {
    let task = Process()
    task.executableURL = URL(fileURLWithPath: "/usr/bin/open")
    task.arguments = [target]
    try? task.run()
    emitJSON(["ok": true])
}

let args = CommandLine.arguments
guard args.count >= 2 else {
    fputs("Usage: cb-macos-bridge <discover|disk-free|is-downloaded|status-batch|upload-state|evict|open-finder|open-icloud-settings> [arg]\n", stderr)
    exit(2)
}

switch args[1] {
case "discover":
    handleDiscover()
case "disk-free":
    handleDiskFree(args.count >= 3 ? args[2] : nil)
case "is-downloaded":
    let p = args.count >= 3 ? args[2] : ""
    emitJSON(["downloaded": isDownloadedLocally(p)])
case "status-batch":
    handleStatusBatch()
case "upload-state":
    let p = args.count >= 3 ? args[2] : ""
    handleUploadState(p)
case "evict":
    let p = args.count >= 3 ? args[2] : ""
    handleEvict(p)
case "open-finder":
    if args.count >= 3, FileManager.default.fileExists(atPath: args[2]) {
        handleOpen(args[2])
    } else {
        emitJSON(["ok": false])
    }
case "open-icloud-settings":
    handleOpen("x-apple.systempreferences:com.apple.preferences.AppleIDPrefPane")
default:
    fputs("Unknown command: \(args[1])\n", stderr)
    exit(2)
}
