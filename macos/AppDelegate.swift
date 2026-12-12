import AppKit
import ServiceManagement

@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate, NSMenuDelegate {
    private let bridge: Bridge
    private let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
    let menu = NSMenu()
    private let login = NSMenuItem(title: "Open at Login", action: #selector(toggleLogin), keyEquivalent: "")
    private let defaults: UserDefaults
    private var quitting = false

    init(bridge: Bridge, defaults: UserDefaults = .standard) {
        self.bridge = bridge
        self.defaults = defaults
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        configureMenu()
        let arguments = CommandLine.arguments
        if arguments.contains("--open-at-login"), SMAppService.mainApp.status != .enabled {
            toggleLogin()
        }
        if arguments.contains("--connect") || defaults.bool(forKey: "connect") {
            bridge.start()
        }
    }

    // Spotlight can reach the controls even on a crowded menu bar.
    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows: Bool) -> Bool {
        menu.popUp(positioning: nil, at: NSEvent.mouseLocation, in: nil)
        return false
    }

    func configureMenu() {
        menu.autoenablesItems = false
        menu.delegate = self
        item.menu = menu
        item.button?.title = "NT"
        item.button?.imagePosition = .imageLeading
        item.button?.setAccessibilityLabel("NT Bridge")
        login.target = self
        bridge.onChange = { [weak self] state in self?.update(state) }
        update(.off)
    }

    private func label(_ title: String) {
        menu.addItem(withTitle: title, action: nil, keyEquivalent: "").isEnabled = false
    }

    private func update(_ state: Bridge.State) {
        var symbol = "circle"
        var action = "Connect"
        var title = "Disconnected"
        var details: [String] = []
        var enabled = true
        switch state {
        case .off:
            if quitting {
                NSApp.reply(toApplicationShouldTerminate: true)
                return
            }
        case .failed(let error):
            symbol = "exclamationmark.triangle"
            title = "Connection failed"
            details = [String(error.prefix(85))]
            action = "Retry Connection"
        case .starting:
            symbol = "circle.dashed"
            title = "Starting…"
            action = "Cancel"
        case .running(let snapshot):
            defaults.set(true, forKey: "connect")
            let connected = snapshot.nts.contains { $0.status == "connected" }
            symbol = connected ? "checkmark.circle.fill" : "circle.dashed"
            title = connected ? "Connected" : "Waiting for NT"
            if snapshot.nts.contains(where: { $0.status == "unsupported" }) && !connected {
                title = "MIDI only"
            }
            details = snapshot.nts.map(\.label) + [snapshot.listen]
            action = "Disconnect"
        case .stopping:
            symbol = "circle.dashed"
            title = "Disconnecting…"
            action = "Disconnect"
            enabled = false
        }
        item.button?.image = NSImage(systemSymbolName: symbol, accessibilityDescription: title)
        item.button?.toolTip = (["NT Bridge — \(title)"] + details).joined(separator: "\n")

        menu.removeAllItems()
        label("NT Bridge — \(title)")
        details.forEach(label)
        menu.addItem(.separator())
        let toggle = menu.addItem(withTitle: action, action: #selector(toggleBridge), keyEquivalent: "")
        toggle.target = self
        toggle.isEnabled = enabled
        menu.addItem(login)
        menu.addItem(.separator())
        menu.addItem(
            withTitle: "Quit NT Bridge", action: #selector(NSApplication.terminate(_:)),
            keyEquivalent: "q"
        ).target = NSApp
    }

    @objc private func toggleBridge() {
        switch bridge.state {
        case .off, .failed:
            bridge.start()
        case .starting, .running:
            defaults.set(false, forKey: "connect")
            bridge.stop()
        case .stopping: break
        }
    }

    func menuWillOpen(_ menu: NSMenu) {
        let status = SMAppService.mainApp.status
        login.state = status == .enabled ? .on : .off
        login.title = status == .requiresApproval ? "Allow Login in System Settings…" : "Open at Login"
    }

    @objc private func toggleLogin() {
        let service = SMAppService.mainApp
        do {
            switch service.status {
            case .enabled: try service.unregister()
            case .requiresApproval: SMAppService.openSystemSettingsLoginItems()
            default:
                try service.register()
                if service.status == .requiresApproval { SMAppService.openSystemSettingsLoginItems() }
            }
        } catch {
            let alert = NSAlert(error: error)
            alert.messageText = "Couldn’t change Open at Login"
            NSApp.activate(ignoringOtherApps: true)
            alert.runModal()
        }
    }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        switch bridge.state {
        case .off, .failed: return .terminateNow
        default:
            quitting = true
            bridge.stop()
            return .terminateLater
        }
    }
}
