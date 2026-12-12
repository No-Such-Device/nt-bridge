import AppKit

let app = NSApplication.shared
let executable = Bundle.main.bundleURL.appendingPathComponent("Contents/MacOS/nt-bridge")
let delegate = AppDelegate(bridge: Bridge(executable: executable))
app.delegate = delegate
app.run()
