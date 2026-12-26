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
    let total_bytes: UInt64
}

struct UploadStateResponse: Codable {
    let state: String
    let exists: Bool
    let size: Int64
    let is_uploaded: Bool?
    let is_uploading: Bool?
    let upload_error: String?
    let has_conflicts: Bool?
    let is_excluded: Bool?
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
            let totalNum = (attrs[.systemSize] as? NSNumber)?.uint64Value ?? 0
            emitJSON(DiskFreeResponse(free_bytes: freeNum.uint64Value, total_bytes: totalNum))
            return
        }
    } catch {
        // fallback below
    }

    var statBuf = statvfs()
    if statvfs(target, &statBuf) == 0 {
        let freeBytes = UInt64(statBuf.f_bavail) * UInt64(statBuf.f_frsize)
        let totalBytes = UInt64(statBuf.f_blocks) * UInt64(statBuf.f_frsize)
        emitJSON(DiskFreeResponse(free_bytes: freeBytes, total_bytes: totalBytes))
    } else {
        emitJSON(DiskFreeResponse(free_bytes: 0, total_bytes: 0))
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

func handleUploadState(_ path: String, expectedSize: Int64?) {
    var st = stat()
    let exists = FileManager.default.fileExists(atPath: path) && lstat(path, &st) == 0
    if !exists {
        emitJSON(UploadStateResponse(
            state: "unsupported",
            exists: false,
            size: -1,
            is_uploaded: nil,
            is_uploading: nil,
            upload_error: nil,
            has_conflicts: nil,
            is_excluded: nil
        ))
        return
    }

    let actualSize = Int64(st.st_size)
    let url = URL(fileURLWithPath: path)
    guard let values = try? url.resourceValues(
        forKeys: [
            .ubiquitousItemIsUploadedKey,
            .ubiquitousItemIsUploadingKey,
            .ubiquitousItemUploadingErrorKey,
            .ubiquitousItemHasUnresolvedConflictsKey,
            .ubiquitousItemIsExcludedFromSyncKey
        ]
    ) else {
        emitJSON(UploadStateResponse(
            state: "unsupported",
            exists: true,
            size: actualSize,
            is_uploaded: nil,
            is_uploading: nil,
            upload_error: nil,
            has_conflicts: nil,
            is_excluded: nil
        ))
        return
    }

    let isUp = values.ubiquitousItemIsUploaded
    let isUploading = values.ubiquitousItemIsUploading
    let upErr = values.ubiquitousItemUploadingError?.localizedDescription
    let hasConflicts = values.ubiquitousItemHasUnresolvedConflicts
    let isExcluded = values.ubiquitousItemIsExcludedFromSync

    // R2-BUG-6, R4-BUG-1 & R5-BUG-2:
    // 1) 업로드 오류, 미해결 동기화 충돌, 동기화 제외 항목이면 즉시 error 반환 (원본 삭제/Evict 차단)
    // 2) 덮어쓰기 중 기존 버전의 isUploaded==true가 남아 있어도 isUploading==true이면 업로드 진행 중으로 판정!
    let sizeMatches = (expectedSize == nil) || (expectedSize! < 0) || (actualSize == expectedSize!)
    let state: String
    if (upErr != nil && !upErr!.isEmpty) || hasConflicts == true || isExcluded == true {
        state = "error"
    } else if isUploading == true {
        state = "uploading"
    } else if isUp == true && sizeMatches {
        state = "uploaded"
    } else if isUp == nil && isUploading == nil {
        state = "unsupported"
    } else {
        state = "pending"
    }

    emitJSON(UploadStateResponse(
        state: state,
        exists: true,
        size: actualSize,
        is_uploaded: isUp,
        is_uploading: isUploading,
        upload_error: upErr,
        has_conflicts: hasConflicts,
        is_excluded: isExcluded
    ))
}

func isSymlink(_ path: String) -> Bool {
    var st = stat()
    if lstat(path, &st) == 0 {
        return (st.st_mode & S_IFMT) == S_IFLNK
    }
    return false
}

/// S-02 & S-05: 허용된 macOS 클라우드 로컬 브리지 내부 경로이며 심볼릭 링크가 아닌지 검증
func resolveAuthorizedBridgePath(_ rawPath: String, allowCloudStorageRoot: Bool) -> String? {
    guard !rawPath.isEmpty,
          !rawPath.contains("\0"),
          !isSymlink(rawPath),
          FileManager.default.fileExists(atPath: rawPath) else {
        return nil
    }
    let resolved = URL(fileURLWithPath: rawPath).resolvingSymlinksInPath().standardizedFileURL.path
    let home = FileManager.default.homeDirectoryForCurrentUser
    let icloudRoot = home
        .appendingPathComponent("Library")
        .appendingPathComponent("Mobile Documents")
        .appendingPathComponent("com~apple~CloudDocs")
        .resolvingSymlinksInPath().standardizedFileURL.path
    let cloudStorageRoot = home
        .appendingPathComponent("Library")
        .appendingPathComponent("CloudStorage")
        .resolvingSymlinksInPath().standardizedFileURL.path

    if resolved == icloudRoot || resolved.hasPrefix(icloudRoot + "/") {
        return resolved
    }
    if resolved.hasPrefix(cloudStorageRoot + "/") {
        return resolved
    }
    if allowCloudStorageRoot && resolved == cloudStorageRoot {
        return resolved
    }
    // 항목 7: iCloud Drive 루트의 Desktop/Documents 심볼릭 링크가 실제 ~/Desktop, ~/Documents를 가리킬 때만 예외 허용
    for linkedName in ["Desktop", "Documents"] {
        let linkPath = (icloudRoot as NSString).appendingPathComponent(linkedName)
        let homeTarget = home.appendingPathComponent(linkedName).resolvingSymlinksInPath().standardizedFileURL.path
        if isSymlink(linkPath) {
            let linkResolved = URL(fileURLWithPath: linkPath).resolvingSymlinksInPath().standardizedFileURL.path
            if linkResolved == homeTarget && (resolved == homeTarget || resolved.hasPrefix(homeTarget + "/")) {
                return resolved
            }
        }
    }
    return nil
}

func handleEvict(_ path: String) {
    guard let safePath = resolveAuthorizedBridgePath(path, allowCloudStorageRoot: false) else {
        emitJSON(EvictResponse(ok: false, error: "허용된 클라우드 로컬 브리지 경로가 아니거나 심볼릭 링크입니다."))
        return
    }
    // 규칙 준수: 절대 removeItem/unlink를 사용하지 않고 공식 evictUbiquitousItem만 호출
    let url = URL(fileURLWithPath: safePath)
    do {
        try FileManager.default.evictUbiquitousItem(at: url)
        emitJSON(EvictResponse(ok: true, error: ""))
    } catch {
        emitJSON(EvictResponse(ok: false, error: error.localizedDescription))
    }
}

func handleHydrate(_ path: String) {
    guard let safePath = resolveAuthorizedBridgePath(path, allowCloudStorageRoot: false) else {
        emitJSON(EvictResponse(ok: false, error: "허용된 클라우드 로컬 브리지 경로가 아니거나 심볼릭 링크입니다."))
        return
    }
    // 클라우드 전용(dataless) 파일을 전송 전에 macOS 공식 API로 사전 다운로드(Hydration)해
    // rclone 복사 중 발생하는 수십 나노초 mtime 변동 오류 및 대용량 타임아웃 방지
    let url = URL(fileURLWithPath: safePath)
    do {
        try FileManager.default.startDownloadingUbiquitousItem(at: url)
        emitJSON(EvictResponse(ok: true, error: ""))
    } catch {
        emitJSON(EvictResponse(ok: false, error: error.localizedDescription))
    }
}

func handleOpenFinder(_ rawPath: String) {
    // S-02: 허용된 로컬 브리지 내부의 실제 디렉터리만 Finder로 열기 ('-a Finder --'로 앱 실행/플래그 주입 차단)
    guard let safePath = resolveAuthorizedBridgePath(rawPath, allowCloudStorageRoot: true),
          isDirectory(URL(fileURLWithPath: safePath)) else {
        emitJSON(["ok": false])
        return
    }
    let task = Process()
    task.executableURL = URL(fileURLWithPath: "/usr/bin/open")
    task.arguments = ["-a", "Finder", "--", safePath]
    try? task.run()
    emitJSON(["ok": true])
}

func handleOpenSettings() {
    let task = Process()
    task.executableURL = URL(fileURLWithPath: "/usr/bin/open")
    task.arguments = ["--", "x-apple.systempreferences:com.apple.preferences.AppleIDPrefPane"]
    try? task.run()
    emitJSON(["ok": true])
}

let args = CommandLine.arguments
guard args.count >= 2 else {
    fputs("Usage: cb-macos-bridge <discover|disk-free|is-downloaded|status-batch|upload-state|evict|hydrate|open-finder|open-icloud-settings> [arg]\n", stderr)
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
    let expSize: Int64? = args.count >= 4 ? Int64(args[3]) : nil
    handleUploadState(p, expectedSize: expSize)
case "evict":
    let p = args.count >= 3 ? args[2] : ""
    handleEvict(p)
case "hydrate":
    let p = args.count >= 3 ? args[2] : ""
    handleHydrate(p)
case "open-finder":
    if args.count >= 3 {
        handleOpenFinder(args[2])
    } else {
        emitJSON(["ok": false])
    }
case "open-icloud-settings":
    handleOpenSettings()
default:
    fputs("Unknown command: \(args[1])\n", stderr)
    exit(2)
}
