// SpotiSnatch desktop app: launches the local server (if not running), opens
// the web UI in the default browser, and forwards spotisnatch:// links.
import AppKit
import Foundation

let home = FileManager.default.homeDirectoryForCurrentUser.path
let bin = "\(home)/.local/bin/spotisnatch"
let port = 7891
let base = URL(string: "http://127.0.0.1:\(port)")!

func logLine(_ s: String) {
    let p = "\(home)/Library/Logs/spotisnatch-app.log"
    let line = "\(ISO8601DateFormatter().string(from: Date())) \(s)\n"
    if let h = FileHandle(forWritingAtPath: p) {
        h.seekToEndOfFile(); h.write(line.data(using: .utf8)!); try? h.close()
    } else {
        try? line.write(toFile: p, atomically: true, encoding: .utf8)
    }
}

func serverUp() -> Bool {
    let sem = DispatchSemaphore(value: 0)
    var ok = false
    var req = URLRequest(url: base.appendingPathComponent("api/status"))
    req.timeoutInterval = 1.5
    URLSession.shared.dataTask(with: req) { _, resp, _ in
        if let h = resp as? HTTPURLResponse { ok = h.statusCode == 200 }
        sem.signal()
    }.resume()
    _ = sem.wait(timeout: .now() + 2)
    return ok
}

/// The downloadable app carries the server inside it (Contents/Helpers). Put it
/// where the installer and the self-updater expect it, unless the copy already
/// there is as new or newer.
func installBundledServer() {
    let fm = FileManager.default
    let src = Bundle.main.bundleURL.appendingPathComponent("Contents/Helpers/spotisnatch")
    guard fm.fileExists(atPath: src.path),
          let bundled = Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String else { return }
    if installedVersion().compare(bundled, options: .numeric) != .orderedAscending { return }
    if serverUp() {
        var req = URLRequest(url: base.appendingPathComponent("api/quit"))
        req.httpMethod = "POST"
        URLSession.shared.dataTask(with: req).resume()
        for _ in 0..<20 where serverUp() { Thread.sleep(forTimeInterval: 0.25) }
    }
    do {
        try fm.createDirectory(atPath: "\(home)/.local/bin", withIntermediateDirectories: true)
        let tmp = bin + ".new"
        try? fm.removeItem(atPath: tmp)
        try fm.copyItem(atPath: src.path, toPath: tmp)
        // The person already approved this app; its helper shouldn't ask again.
        removexattr(tmp, "com.apple.quarantine", 0)
        guard rename(tmp, bin) == 0 else { logLine("install failed: errno \(errno)"); return }
        logLine("installed server \(bundled)")
    } catch {
        logLine("install failed: \(error)")
    }
}

/// "0" when nothing is installed (or it predates the version command).
func installedVersion() -> String {
    guard FileManager.default.isExecutableFile(atPath: bin) else { return "0" }
    let p = Process(), out = Pipe()
    p.executableURL = URL(fileURLWithPath: bin)
    p.arguments = ["version"]
    p.standardOutput = out
    p.standardError = FileHandle.nullDevice
    guard (try? p.run()) != nil else { return "0" }
    let data = out.fileHandleForReading.readDataToEndOfFile()
    p.waitUntilExit()
    guard p.terminationStatus == 0, let v = String(data: data, encoding: .utf8)?.split(whereSeparator: \.isWhitespace).last else { return "0" }
    return String(v)
}

func ensureServer() {
    installBundledServer()
    if serverUp() { return }
    let p = Process()
    p.executableURL = URL(fileURLWithPath: bin)
    p.arguments = ["serve", "--no-open"]
    p.standardOutput = FileHandle(forWritingAtPath: "\(home)/Library/Logs/spotisnatch.log")
    p.standardError = FileHandle(forWritingAtPath: "\(home)/Library/Logs/spotisnatch.log")
    do {
        try p.run()
        logLine("started server pid=\(p.processIdentifier)")
    } catch {
        logLine("failed to start server: \(error)")
    }
    for _ in 0..<40 {
        if serverUp() { return }
        Thread.sleep(forTimeInterval: 0.25)
    }
}

func openUI() {
    NSWorkspace.shared.open(base)
}

func postLink(_ link: String) {
    var req = URLRequest(url: base.appendingPathComponent("api/download"))
    req.httpMethod = "POST"
    req.setValue("application/json", forHTTPHeaderField: "Content-Type")
    req.httpBody = try? JSONSerialization.data(withJSONObject: ["url": link])
    let sem = DispatchSemaphore(value: 0)
    URLSession.shared.dataTask(with: req) { _, _, _ in sem.signal() }.resume()
    _ = sem.wait(timeout: .now() + 3)
}

func handleURL(_ url: URL) {
    let link = url.absoluteString.replacingOccurrences(of: "spotisnatch://", with: "")
    logLine("handleURL \(url.absoluteString)")
    ensureServer()
    postLink(link)
    openUI()
}

class AppDelegate: NSObject, NSApplicationDelegate {
    func applicationDidFinishLaunching(_ notification: Notification) {
        let args = CommandLine.arguments
        if let i = args.firstIndex(of: "--url"), i + 1 < args.count, let u = URL(string: args[i + 1]) {
            handleURL(u)
        } else {
            ensureServer()
            openUI()
        }
        // A launcher has no dock presence; quit shortly after.
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.6) {
            NSApp.terminate(nil)
        }
    }
    func application(_ application: NSApplication, open urls: [URL]) {
        urls.forEach(handleURL)
    }
}

let delegate = AppDelegate()
let app = NSApplication.shared
app.setActivationPolicy(.prohibited)
app.delegate = delegate
app.run()
