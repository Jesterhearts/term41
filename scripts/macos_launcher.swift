import AppKit

// Launch Services sends URLs as events. Keep them out of shell command strings.
final class Launcher: NSObject, NSApplicationDelegate {
    private var receivedURLs = false

    func application(_ application: NSApplication, open urls: [URL]) {
        receivedURLs = true
        for url in urls {
            launch([url.absoluteString])
        }
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        if !receivedURLs { launch([]) }
        NSApp.terminate(nil)
    }

    private func launch(_ arguments: [String]) {
        let child = Process()
        child.executableURL = Bundle.main.bundleURL.appendingPathComponent("Contents/MacOS/term41")
        child.arguments = ["--terminal-uri"] + arguments
        child.currentDirectoryURL = FileManager.default.homeDirectoryForCurrentUser
        do {
            try child.run()
        } catch {
            NSAlert(error: error).runModal()
        }
    }
}

let launcher = Launcher()
let app = NSApplication.shared
app.delegate = launcher
app.run()
