import Foundation

struct Module: Decodable {
    let name: String
    let status: String

    var label: String {
        let state = status == "unsupported" ? "MIDI only" : status.capitalized
        return "\(name)  ·  \(state)"
    }
}

struct Snapshot: Decodable {
    let listen: String
    let nts: [Module]
}

@MainActor
final class Bridge {
    enum State {
        case off, starting
        case running(Snapshot)
        case stopping
        case failed(String)
    }

    private(set) var state = State.off {
        didSet { onChange(state) }
    }
    var onChange: (State) -> Void = { _ in }
    private var input: FileHandle?
    private let executable: URL
    private let arguments: [String]

    init(executable: URL, arguments: [String] = []) {
        self.executable = executable
        self.arguments = arguments
    }

    func start() {
        switch state {
        case .off, .failed: break
        default: return
        }
        let process = Process()
        let control = Pipe()
        let output = Pipe()
        process.executableURL = executable
        process.arguments = ["serve", "--menu-bar"] + arguments
        process.standardInput = control
        process.standardOutput = output
        do {
            try process.run()
        } catch {
            state = .failed(error.localizedDescription)
            return
        }

        input = control.fileHandleForWriting
        state = .starting
        // Read on a dedicated worker. Foundation's async file byte reader
        // can serialize unrelated pipes behind one idle long-running child.
        DispatchQueue.global(qos: .utility).async {
            let decoder = JSONDecoder()
            var buffer = Data()
            var failure = "NT Bridge stopped unexpectedly."
            while true {
                let chunk = output.fileHandleForReading.availableData
                if chunk.isEmpty { break }
                buffer.append(chunk)
                while let end = buffer.firstIndex(of: 10) {
                    let line = buffer[..<end]
                    buffer.removeSubrange(...end)
                    if let snapshot = try? decoder.decode(Snapshot.self, from: line) {
                        DispatchQueue.main.async {
                            if self.input != nil { self.state = .running(snapshot) }
                        }
                    } else if let message = try? decoder.decode([String: String].self, from: line) {
                        failure = message["error"] ?? failure
                    }
                }
            }
            // Keep Connect disabled until the old process releases MIDI and TCP.
            process.waitUntilExit()
            DispatchQueue.main.async { [failure] in
                let stopped = self.input == nil
                self.input = nil
                self.state = stopped ? .off : .failed(failure)
            }
        }
    }

    func stop() {
        guard let input else { return }
        self.input = nil
        state = .stopping
        try? input.close()
    }
}
