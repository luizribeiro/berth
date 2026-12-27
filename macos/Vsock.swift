import Virtualization

private let guestAPI: UInt32 = 1083

private func localSocket(_ path: String, listening: Bool) throws -> Int32 {
    var address = sockaddr_un()
    let name = Array(path.utf8) + [0]
    guard path.hasPrefix("/"), name.count <= MemoryLayout.size(ofValue: address.sun_path)
    else { throw POSIXError(.EINVAL) }
    address.sun_family = sa_family_t(AF_UNIX)
    address.sun_len = UInt8(MemoryLayout<sockaddr_un>.size)
    withUnsafeMutableBytes(of: &address.sun_path) { $0.copyBytes(from: name) }

    let fd = socket(AF_UNIX, SOCK_STREAM, 0)
    guard fd >= 0 else { throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO) }
    let size = socklen_t(address.sun_len)
    let ok = withUnsafePointer(to: &address) {
        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { pointer in
            guard fcntl(fd, F_SETFL, O_NONBLOCK) == 0 else { return false }
            if listening {
                return bind(fd, pointer, size) == 0 && chmod(path, 0o600) == 0 && listen(fd, 32) == 0
            }
            return connect(fd, pointer, size) == 0
        }
    }
    guard ok else {
        let error = errno
        close(fd)
        throw POSIXError(POSIXErrorCode(rawValue: error) ?? .EIO)
    }
    return fd
}

final class Vsock: NSObject, VZVirtioSocketListenerDelegate {
    private let device: VZVirtioSocketDevice
    private let api: String
    private let listener = VZVirtioSocketListener()
    private let incoming: DispatchSourceRead
    // Requests from a guest cannot consume the slots the agent needs.
    private let fromHost = DispatchSemaphore(value: 32)
    private let fromGuest = DispatchSemaphore(value: 16)

    init(device: VZVirtioSocketDevice, path: String) throws {
        self.device = device
        api = path + "_\(guestAPI)"
        guard api.utf8.count < MemoryLayout.size(ofValue: sockaddr_un().sun_path)
        else { throw POSIXError(.ENAMETOOLONG) }
        let fd = try localSocket(path, listening: true)
        incoming = DispatchSource.makeReadSource(fileDescriptor: fd, queue: .main)
        super.init()
        signal(SIGPIPE, SIG_IGN)
        incoming.setCancelHandler { close(fd) }
        incoming.setEventHandler { [weak self] in
            guard let self else { return }
            let client = accept(fd, nil, nil)
            guard client >= 0 else { return }
            guard self.fromHost.wait(timeout: .now()) == .success else {
                close(client)
                return
            }
            Relay(host: client, slots: self.fromHost).dial(self.device)
        }
        incoming.resume()
        listener.delegate = self
        device.setSocketListener(listener, forPort: guestAPI)
    }

    deinit { incoming.cancel() }

    func listener(_ listener: VZVirtioSocketListener,
                  shouldAcceptNewConnection connection: VZVirtioSocketConnection,
                  from socketDevice: VZVirtioSocketDevice) -> Bool {
        guard fromGuest.wait(timeout: .now()) == .success else { return false }
        guard let client = try? localSocket(api, listening: false) else {
            fromGuest.signal()
            return false
        }
        Relay(host: client, slots: fromGuest).attach(connection)
        return true
    }
}

private final class Relay {
    private let host: Int32
    private let slots: DispatchSemaphore
    // The VZ connection owns the descriptor until both directions finish.
    private var guest: VZVirtioSocketConnection?
    private var readers: [Int32] = []

    init(host: Int32, slots: DispatchSemaphore) {
        self.host = host
        self.slots = slots
    }

    deinit {
        for fd in readers where fd >= 0 { close(fd) }
        close(host)
        slots.signal()
    }

    private func abort() {
        shutdown(host, SHUT_RDWR)
        if let guest { shutdown(guest.fileDescriptor, SHUT_RDWR) }
    }

    func dial(_ device: VZVirtioSocketDevice) {
        DispatchQueue.main.asyncAfter(deadline: .now() + 3) { [weak self] in
            if self?.guest == nil { self?.abort() }
        }
        handshake(device, line: [])
    }

    private func handshake(_ device: VZVirtioSocketDevice, line: [UInt8]) {
        // Read exactly one hybrid-vsock command, preserving any pipelined payload.
        let length = "CONNECT 1000\n".utf8.count
        DispatchIO.read(fromFileDescriptor: host, maxLength: length - line.count,
                        runningHandlerOn: .main) { data, error in
            guard error == 0, !data.isEmpty else { return }
            let request = line + data
            if request.count < length {
                self.handshake(device, line: request)
                return
            }
            let port: UInt32
            switch String(decoding: request, as: UTF8.self) {
            case "CONNECT 1000\n": port = 1000
            case "CONNECT 1001\n": port = 1001
            default: return
            }
            device.connect(toPort: port) { result in
                guard case let .success(connection) = result else { return }
                let reply = Array("OK \(connection.sourcePort)\n".utf8)
                let bytes = reply.withUnsafeBytes { DispatchData(bytes: $0) }
                DispatchIO.write(toFileDescriptor: self.host, data: bytes,
                                 runningHandlerOn: .main) { _, status in
                    if status == 0 { self.attach(connection) }
                }
            }
        }
    }

    func attach(_ connection: VZVirtioSocketConnection) {
        guest = connection
        // A blocking write can stall the opposite reader when both buffers fill.
        for fd in [host, connection.fileDescriptor] {
            let flags = fcntl(fd, F_GETFL)
            guard flags >= 0, fcntl(fd, F_SETFL, flags | O_NONBLOCK) == 0 else { return }
        }
        // DispatchIO serializes operations on one descriptor. An idle reader
        // must not hold up replies in the other direction.
        readers = [dup(host), dup(connection.fileDescriptor)]
        guard !readers.contains(-1) else { return }
        pump(readers[0], connection.fileDescriptor)
        pump(readers[1], host)
    }

    private func pump(_ source: Int32, _ destination: Int32) {
        DispatchIO.read(fromFileDescriptor: source, maxLength: 32768,
                        runningHandlerOn: .main) { bytes, error in
            guard error == 0 else { self.abort(); return }
            guard !bytes.isEmpty else {
                shutdown(destination, SHUT_WR)
                return
            }
            // Keep only one chunk in flight per direction if the peer stops reading.
            DispatchIO.write(toFileDescriptor: destination, data: bytes,
                             runningHandlerOn: .main) { _, status in
                guard status == 0 else { self.abort(); return }
                self.pump(source, destination)
            }
        }
    }
}
