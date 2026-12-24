import AppKit

// Launch Services sends URLs as events. Keep them out of shell command strings.
final class Launcher: NSObject, NSApplicationDelegate {
    private var receivedURLs = false

    func applicationWillFinishLaunching(_ notification: Notification) {
        NSAppleEventManager.shared().setEventHandler(
            self, andSelector: #selector(openURL(_:withReplyEvent:)),
            forEventClass: AEEventClass(kInternetEventClass), andEventID: AEEventID(kAEGetURL)
        )
    }

    @objc private func openURL(_ event: NSAppleEventDescriptor,
                               withReplyEvent reply: NSAppleEventDescriptor) {
        receivedURLs = true
        if let url = event.paramDescriptor(forKeyword: keyDirectObject)?.stringValue {
            launch([url])
        }
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        // Let AppKit drain launch events before treating this as a menu launch.
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.25) {
            if !self.receivedURLs { self.launch([]) }
            NSApp.terminate(nil)
        }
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
