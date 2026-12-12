import AppKit

/// Exercise the actual bundled CLI on an ephemeral loopback port, excluding all NTs.
@main
@MainActor
struct BridgeTests {
    static func wait(_ done: () -> Bool) async throws {
        for _ in 0..<200 {
            if done() { return }
            try await Task.sleep(for: .milliseconds(50))
        }
        fatalError("Timed out waiting for a bridge state change")
    }

    static func main() async throws {
        let executable = URL(fileURLWithPath: CommandLine.arguments[1])
        func makeBridge(_ listen: String) -> Bridge {
            Bridge(
                executable: executable,
                arguments: [
                    "--config", "/dev/null", "--nt", "no such NT", "--listen", listen,
                ])
        }
        let first = makeBridge("127.0.0.1:0")
        _ = NSApplication.shared
        let domain = "nt-bridge-test-" + UUID().uuidString
        let defaults = UserDefaults(suiteName: domain)!
        defer { defaults.removePersistentDomain(forName: domain) }
        let app = AppDelegate(bridge: first, defaults: defaults)
        app.configureMenu()
        func select(_ title: String) {
            let index = app.menu.indexOfItem(withTitle: title)
            precondition(index >= 0 && app.menu.item(at: index)!.isEnabled, "Missing action: \(title)")
            app.menu.performActionForItem(at: index)
        }
        select("Connect")
        try await wait {
            if case .running = first.state { return true }
            return false
        }
        guard case .running(let snapshot) = first.state, snapshot.nts.isEmpty else {
            fatalError("Expected an empty bridge")
        }
        precondition(app.menu.item(withTitle: "NT Bridge — Waiting for NT") != nil)
        precondition(defaults.bool(forKey: "connect"))
        let second = makeBridge(snapshot.listen)
        second.start()
        try await wait {
            if case .failed = second.state { return true }
            return false
        }
        guard case .failed(let error) = second.state, error.contains(snapshot.listen) else {
            fatalError("Expected the address in the startup error")
        }
        let url = URL(string: "http://\(snapshot.listen)/nts")!
        let (data, _) = try await URLSession.shared.data(from: url)
        precondition(data == Data("[]".utf8), "Original bridge must still be running")

        select("Disconnect")
        precondition(!defaults.bool(forKey: "connect"))
        try await wait {
            if case .off = first.state { return true }
            return false
        }
        second.start()
        try await wait {
            if case .running = second.state { return true }
            return false
        }
        second.stop()
        try await wait {
            if case .off = second.state { return true }
            return false
        }
        second.start()
        second.stop()
        try await wait {
            if case .off = second.state { return true }
            return false
        }
        print("Passed bridge startup, port conflict, disconnect, retry and cancellation")
    }
}
