// A small client for the Docker API on Portal's Unix socket: plain blocking
// sockets, used from background queues. URLSession cannot talk to a Unix
// socket, and this is all the HTTP the app needs.

import Foundation

struct DockerError: LocalizedError {
    let message: String
    var errorDescription: String? { message }
}

/// One HTTP exchange on one connection.
final class Connection {
    private let fd: Int32
    private var buffer = Data()
    private enum Body {
        case none
        case length(Int)
        case chunked, untilClose
    }
    private var body = Body.none
    private(set) var status = 0

    init(socketPath: String) throws {
        fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else { throw DockerError(message: "Cannot create a socket") }
        var address = sockaddr_un()
        address.sun_family = sa_family_t(AF_UNIX)
        let path = Array(socketPath.utf8)
        guard path.count < MemoryLayout.size(ofValue: address.sun_path) else {
            close(fd)
            throw DockerError(message: "The socket path is too long")
        }
        withUnsafeMutableBytes(of: &address.sun_path) { $0.copyBytes(from: path) }
        let size = socklen_t(MemoryLayout<sockaddr_un>.size)
        let result = withUnsafePointer(to: &address) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { Darwin.connect(fd, $0, size) }
        }
        guard result == 0 else {
            close(fd)
            throw DockerError(message: "Portal is not running")
        }
        var on: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &on, socklen_t(MemoryLayout<Int32>.size))
    }

    deinit { close(fd) }

    /// Unblocks a reader on another thread; the stream then ends.
    func cancel() { shutdown(fd, SHUT_RDWR) }

    func send(_ method: String, _ path: String, json: Data? = nil) throws {
        var head = "\(method) \(path) HTTP/1.1\r\nHost: portal\r\nUser-Agent: PortalApp\r\n"
        if let json {
            head += "Content-Type: application/json\r\nContent-Length: \(json.count)\r\n"
        }
        var request = Data((head + "\r\n").utf8)
        if let json { request.append(json) }
        try request.withUnsafeBytes { raw in
            var sent = 0
            while sent < raw.count {
                let n = write(fd, raw.baseAddress! + sent, raw.count - sent)
                if n <= 0 { throw DockerError(message: "The connection to Portal was lost") }
                sent += n
            }
        }
        try readHead(method: method)
    }

    private func fill() -> Bool {
        var chunk = [UInt8](repeating: 0, count: 64 * 1024)
        let n = read(fd, &chunk, chunk.count)
        if n <= 0 { return false }
        buffer.append(contentsOf: chunk[0..<n])
        return true
    }

    private func line() -> String? {
        while true {
            if let end = buffer.range(of: Data([13, 10])) {
                let text = String(decoding: buffer[buffer.startIndex..<end.lowerBound], as: UTF8.self)
                buffer.removeSubrange(buffer.startIndex..<end.upperBound)
                return text
            }
            if !fill() { return nil }
        }
    }

    private func take(_ count: Int) -> Data? {
        while buffer.count < count {
            if !fill() { return nil }
        }
        let data = buffer.prefix(count)
        buffer.removeFirst(count)
        return Data(data)
    }

    private func readHead(method: String) throws {
        guard let first = line() else { throw DockerError(message: "Portal closed the connection") }
        status = Int(first.split(separator: " ").dropFirst().first ?? "") ?? 0
        var headers: [String: String] = [:]
        while let header = line(), !header.isEmpty {
            if let colon = header.firstIndex(of: ":") {
                let name = header[..<colon].lowercased()
                headers[name] = header[header.index(after: colon)...].trimmingCharacters(in: .whitespaces)
            }
        }
        if method == "HEAD" || status == 204 || status == 304 {
            body = .none
        } else if headers["transfer-encoding"]?.lowercased().contains("chunked") == true {
            body = .chunked
        } else if let length = headers["content-length"].flatMap({ Int($0) }) {
            body = .length(length)
        } else {
            body = .untilClose
        }
    }

    /// The next piece of the response body; nil when it is complete.
    func next() -> Data? {
        switch body {
        case .none:
            return nil
        case .length(let left):
            if left == 0 { return nil }
            if buffer.isEmpty && !fill() { return nil }
            let data = Data(buffer.prefix(left))
            buffer.removeFirst(data.count)
            body = .length(left - data.count)
            return data
        case .chunked:
            guard let sizeLine = line(), let size = Int(sizeLine.split(separator: ";").first ?? "", radix: 16) else {
                return nil
            }
            if size == 0 {
                body = .none
                return nil
            }
            let data = take(size)
            _ = line()
            return data
        case .untilClose:
            if buffer.isEmpty && !fill() { return nil }
            let data = buffer
            buffer = Data()
            return data
        }
    }

    func all() -> Data {
        var data = Data()
        while let piece = next() { data.append(piece) }
        return data
    }
}

struct Docker {
    let socketPath: String

    static var home: String {
        ProcessInfo.processInfo.environment["PORTAL_HOME"] ?? NSHomeDirectory() + "/.portal"
    }

    init() { socketPath = Docker.home + "/docker.sock" }

    /// A request whose answer is read whole. Failures carry Docker's message.
    @discardableResult
    func call(_ method: String, _ path: String, body: Any? = nil) throws -> Data {
        let connection = try Connection(socketPath: socketPath)
        let json = try body.map { try JSONSerialization.data(withJSONObject: $0) }
        try connection.send(method, path, json: json)
        let data = connection.all()
        guard (200..<400).contains(connection.status) else {
            let message = (try? JSONSerialization.jsonObject(with: data) as? [String: Any])?["message"] as? String
            throw DockerError(message: message ?? "Portal returned HTTP status \(connection.status)")
        }
        return data
    }

    func list(_ path: String) throws -> [[String: Any]] {
        (try JSONSerialization.jsonObject(with: call("GET", path)) as? [[String: Any]]) ?? []
    }

    func object(_ path: String, method: String = "GET", body: Any? = nil) throws -> [String: Any] {
        (try JSONSerialization.jsonObject(with: call(method, path, body: body)) as? [String: Any]) ?? [:]
    }

    /// A response that keeps coming (events, followed logs). Read it with
    /// `next()`; end it from another thread with `cancel()`.
    func open(_ path: String, method: String = "GET") throws -> Connection {
        let connection = try Connection(socketPath: socketPath)
        try connection.send(method, path)
        guard connection.status == 200 else {
            throw DockerError(message: "Portal returned HTTP status \(connection.status)")
        }
        return connection
    }
}

/// Splits Docker's multiplexed log stream (8-byte header per frame) back
/// into text. Containers with a terminal send plain bytes instead.
struct LogDecoder {
    let raw: Bool
    private var pending = Data()

    init(raw: Bool) { self.raw = raw }

    mutating func feed(_ data: Data) -> String {
        if raw { return String(decoding: data, as: UTF8.self) }
        pending.append(data)
        var text = ""
        while pending.count >= 8 {
            let head = [UInt8](pending.prefix(8))
            let length = Int(head[4]) << 24 | Int(head[5]) << 16 | Int(head[6]) << 8 | Int(head[7])
            guard pending.count >= 8 + length else { break }
            text += String(decoding: pending.dropFirst(8).prefix(length), as: UTF8.self)
            pending.removeFirst(8 + length)
        }
        return text
    }
}
