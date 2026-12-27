import Security
import Virtualization

private func report(_ text: String) {
    FileHandle.standardError.write(Data((text + "\n").utf8))
}

private func fail(_ text: String) -> Never {
    report("berth-vz: " + text)
    exit(1)
}

private let mib: UInt64 = 1024 * 1024
private typealias Config = VZVirtualMachineConfiguration

private func nestedSupported() -> Bool {
    #if BERTH_VZ_NESTED
    if #available(macOS 15, *) {
        return VZGenericPlatformConfiguration.isNestedVirtualizationSupported
    }
    #endif
    return false
}

private struct Limits: Encodable {
    let efi = true
    let vsock = true
    let seed = true
    let pause = true
    let nested = nestedSupported()
    let minVcpus = Config.minimumAllowedCPUCount
    let maxVcpus = Config.maximumAllowedCPUCount
    let minMemoryMiB = Config.minimumAllowedMemorySize / mib
    let maxMemoryMiB = Config.maximumAllowedMemorySize / mib
}

private func stateFile(_ fd: Int32, _ name: String, _ path: String) -> FileHandle {
    guard fd >= 0 else { fail("cannot lock \(name) \(path): \(String(cString: strerror(errno)))") }
    var info = stat()
    guard fstat(fd, &info) == 0, info.st_mode & S_IFMT == S_IFREG,
        info.st_nlink == 1, info.st_uid == geteuid()
    else { fail("expected an owned, regular, single-link file for \(name) at \(path)") }
    return FileHandle(fileDescriptor: fd, closeOnDealloc: true)
}

private func lockIdentity(_ path: String, requireExisting: Bool,
                         platform: VZGenericPlatformConfiguration) throws -> FileHandle {
    // A replacement runner can start while the previous helper is still stopping.
    let flags = O_EXLOCK | O_CLOEXEC | O_NONBLOCK | O_NOFOLLOW
    var fd = requireExisting ? -1 : open(path, flags | O_WRONLY | O_CREAT | O_EXCL, 0o600)
    let fresh = fd >= 0
    if requireExisting || (!fresh && errno == EEXIST) { fd = open(path, flags | O_RDONLY) }
    let file = stateFile(fd, "machine identifier", path)
    if fresh {
        platform.machineIdentifier = VZGenericMachineIdentifier()
        try file.write(contentsOf: platform.machineIdentifier.dataRepresentation)
        try file.synchronize()
    } else {
        guard let bytes = try file.readToEnd(),
            let id = VZGenericMachineIdentifier(dataRepresentation: bytes)
        else { fail("invalid machine identifier in \(path)") }
        platform.machineIdentifier = id
    }
    return file
}

private func efiTemplate() throws -> Data {
    let files = FileManager.default
    let dir = files.temporaryDirectory.appendingPathComponent(UUID().uuidString)
    try files.createDirectory(at: dir, withIntermediateDirectories: false,
                              attributes: [.posixPermissions: 0o700])
    defer { try? files.removeItem(at: dir) }
    let url = dir.appendingPathComponent("variables")
    _ = try VZEFIVariableStore(creatingVariableStoreAt: url, options: [])
    let data = try Data(contentsOf: url)
    guard data.count >= 56, data[40..<44] == Data("_FVH".utf8) else {
        throw NSError(domain: "berth-vz", code: 1, userInfo: [
            NSLocalizedDescriptionKey: "unsupported VZ EFI firmware volume format"
        ])
    }
    return data
}

private func efiLoader(_ path: String) throws -> VZEFIBootLoader {
    guard path.hasPrefix("/") else { fail("--efi-variable-store requires an absolute path") }
    let fd = open(path, O_RDWR | O_CLOEXEC | O_NONBLOCK | O_NOFOLLOW)
    let file = stateFile(fd, "EFI variable store", path)
    // VZEFIVariableStore(url:) accepts even a zero-filled volume. Compare the firmware
    // volume and variable store headers, leaving guest-written variables unrestricted.
    let template = try efiTemplate()
    let volumeHeader = Int(template[48]) + 256 * Int(template[49])
    let header = volumeHeader + 28
    guard volumeHeader >= 56, header <= template.count else {
        fail("unsupported VZ EFI variable store layout")
    }
    guard try file.seekToEnd() == template.count else { fail("invalid EFI variable store size at \(path)") }
    try file.seek(toOffset: 0)
    guard try file.read(upToCount: header) == template.prefix(header)
    else { fail("invalid EFI variable store header at \(path)") }
    let boot = VZEFIBootLoader()
    boot.variableStore = VZEFIVariableStore(url: URL(fileURLWithPath: path))
    return boot
}

private func networkAttachment(_ argument: String, control: String?) -> VZNetworkDeviceAttachment {
    var kind: Int32 = 0
    var length = socklen_t(MemoryLayout.size(ofValue: kind))
    guard let fd = Int32(argument), fd >= 3, fd != control.flatMap(Int32.init),
        getsockopt(fd, SOL_SOCKET, SO_TYPE, &kind, &length) == 0, kind == SOCK_DGRAM
    else { fail("expected a separate datagram socket for --network-fd") }
    for lookup in [getsockname, getpeername] {
        var address = sockaddr_un()
        length = socklen_t(MemoryLayout.size(ofValue: address))
        let result = withUnsafeMutablePointer(to: &address) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { lookup(fd, $0, &length) }
        }
        guard result == 0, address.sun_family == AF_UNIX, address.sun_path.0 == 0
        else { fail("--network-fd requires a connected, unnamed Unix datagram pair") }
    }
    let handle = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
    return VZFileHandleNetworkDeviceAttachment(fileHandle: handle)
}

private func machine(_ arguments: ArraySlice<String>, parent: pid_t) throws -> Machine {
    var args = arguments.makeIterator()
    var options: [String: String] = [:]
    var requireIdentity = false
    var nested = false
    var disks: [VZVirtioBlockDeviceConfiguration] = []
    func next(_ key: String) -> String {
        guard let value = args.next(), !value.isEmpty else { fail("missing value for \(key)") }
        return value
    }
    while let key = args.next() {
        switch key {
        case "--nested":
            guard !nested else { fail("duplicate \(key)") }
            nested = true
        case "--require-machine-id":
            guard !requireIdentity else { fail("duplicate \(key)") }
            requireIdentity = true
        case "--kernel", "--initrd", "--vcpus", "--memory-mib", "--cmdline", "--mac",
            "--machine-id", "--parent-pid", "--efi-variable-store", "--vsock",
            "--control-fd", "--network-fd":
            guard options[key] == nil else { fail("duplicate \(key)") }
            options[key] = next(key)
        case "--disk":
            let serial = next(key)
            let mode = next(key)
            let url = URL(fileURLWithPath: next(key))
            guard mode == "ro" || mode == "rw" else { fail("disk access must be ro or rw") }
            try VZVirtioBlockDeviceConfiguration.validateBlockDeviceIdentifier(serial)
            guard !disks.contains(where: { $0.blockDeviceIdentifier == serial }) else {
                fail("duplicate disk serial \(serial)")
            }
            let attachment = try VZDiskImageStorageDeviceAttachment(
                url: url, readOnly: mode == "ro", cachingMode: .automatic, synchronizationMode: .full)
            let disk = VZVirtioBlockDeviceConfiguration(attachment: attachment)
            disk.blockDeviceIdentifier = serial
            disks.append(disk)
        default:
            fail("unknown option \(key)")
        }
    }
    func required(_ key: String) -> String {
        guard let value = options[key] else { fail("missing \(key)") }
        return value
    }
    guard parent > 1, pid_t(required("--parent-pid")) == parent, getppid() == parent
    else { fail("missing or incorrect runner PID") }
    let limits = Limits()
    guard !nested || limits.nested else {
        fail("nested virtualization requires a macOS 15 SDK build and support from this Mac")
    }
    guard let cpus = Int(required("--vcpus")), (limits.minVcpus...limits.maxVcpus).contains(cpus)
    else { fail("vCPUs must be in \(limits.minVcpus)...\(limits.maxVcpus)") }
    guard let memory = UInt64(required("--memory-mib")),
        (limits.minMemoryMiB...limits.maxMemoryMiB).contains(memory)
    else { fail("memory in MiB must be in \(limits.minMemoryMiB)...\(limits.maxMemoryMiB)") }

    let config = Config()
    config.cpuCount = cpus
    config.memorySize = memory * mib
    if let store = options["--efi-variable-store"] {
        guard options["--kernel"] == nil, options["--initrd"] == nil, options["--cmdline"] == nil
        else { fail("EFI cannot be combined with --kernel, --initrd or --cmdline") }
        guard !disks.isEmpty else { fail("EFI requires a boot disk") }
        config.bootLoader = try efiLoader(store)
    } else {
        let kernel = URL(fileURLWithPath: required("--kernel"))
        let image = try FileHandle(forReadingFrom: kernel)
        try image.seek(toOffset: 56)
        guard try image.read(upToCount: 4) == Data("ARMd".utf8) else {
            fail("expected an uncompressed ARM64 Linux Image at \(kernel.path)")
        }
        let boot = VZLinuxBootLoader(kernelURL: kernel)
        boot.initialRamdiskURL = URL(fileURLWithPath: required("--initrd"))
        boot.commandLine = options["--cmdline"] ?? "console=hvc0"
        config.bootLoader = boot
    }
    config.storageDevices = disks
    config.entropyDevices = [VZVirtioEntropyDeviceConfiguration()]
    let console = VZVirtioConsoleDeviceSerialPortConfiguration()
    console.attachment = VZFileHandleSerialPortAttachment(
        fileHandleForReading: .standardInput, fileHandleForWriting: .standardOutput)
    config.serialPorts = [console]
    if options["--vsock"] != nil {
        config.socketDevices = [VZVirtioSocketDeviceConfiguration()]
    }
    if let address = options["--mac"] {
        guard let mac = VZMACAddress(string: address), mac.isUnicastAddress else {
            fail("expected a unicast MAC address")
        }
        let nic = VZVirtioNetworkDeviceConfiguration()
        nic.macAddress = mac
        if let fd = options["--network-fd"] {
            nic.attachment = networkAttachment(fd, control: options["--control-fd"])
        } else {
            nic.attachment = VZNATNetworkDeviceAttachment()
        }
        config.networkDevices = [nic]
    } else if options["--network-fd"] != nil {
        fail("--network-fd requires --mac")
    }
    let platform = VZGenericPlatformConfiguration()
    #if BERTH_VZ_NESTED
    if #available(macOS 15, *), nested {
        platform.isNestedVirtualizationEnabled = true
        guard platform.isNestedVirtualizationEnabled else { fail("cannot enable nested virtualization") }
    }
    #endif
    let lock = try lockIdentity(required("--machine-id"), requireExisting: requireIdentity, platform: platform)
    config.platform = platform
    try config.validate()
    let machine = Machine(config, lock: lock, vsockPath: options["--vsock"])
    if let control = options["--control-fd"] {
        guard let fd = Int32(control), fd >= 3, fcntl(fd, F_SETFL, O_NONBLOCK) == 0
        else { fail("invalid control descriptor") }
        machine.control(fd)
    }
    return machine
}

private final class Machine: NSObject, VZVirtualMachineDelegate {
    private let vm: VZVirtualMachine
    private let identityLock: FileHandle
    private let vsockPath: String?
    private var vsock: Vsock?
    private var signals: [DispatchSourceSignal] = []
    private var parent: DispatchSourceProcess?
    private var pendingStop: Int32?
    private var commands: DispatchSourceRead?
    private var transitioning = false

    init(_ config: Config, lock: FileHandle, vsockPath: String?) {
        identityLock = lock
        self.vsockPath = vsockPath
        vm = VZVirtualMachine(configuration: config)
        super.init()
        vm.delegate = self
    }

    func control(_ fd: Int32) {
        signal(SIGPIPE, SIG_IGN)
        let source = DispatchSource.makeReadSource(fileDescriptor: fd, queue: .main)
        source.setCancelHandler { close(fd) }
        source.setEventHandler {
            var byte: UInt8 = 0
            let n = recv(fd, &byte, 1, 0)
            if n < 0 && (errno == EINTR || errno == EAGAIN) { return }
            guard n == 1 else {
                source.cancel()
                self.stop(SIGTERM)
                return
            }
            self.transition(byte, fd: fd)
        }
        source.resume()
        commands = source
    }

    private func transition(_ byte: UInt8, fd: Int32) {
        let pause = byte == UInt8(ascii: "P")
        func reply(_ success: Bool) {
            guard self.commands?.isCancelled == false else { return }
            var result = success ? byte : UInt8(ascii: "!")
            if send(fd, &result, 1, 0) != 1 { self.stop(SIGTERM) }
        }
        guard !transitioning, pendingStop == nil,
            (pause && vm.canPause) || (byte == UInt8(ascii: "R") && vm.canResume)
        else { reply(false); return }
        transitioning = true
        let complete: (Result<Void, Error>) -> Void = { result in
            self.transitioning = false
            if case let .failure(error) = result {
                report("VZ transition failed: \(error)")
                reply(false)
            } else {
                reply(self.pendingStop == nil && self.vm.state == (pause ? .paused : .running))
            }
            if let number = self.pendingStop { self.stop(number) }
        }
        if pause { vm.pause(completionHandler: complete) }
        else { vm.resume(completionHandler: complete) }
    }

    func run(parentPID: pid_t) -> Never {
        // VZ requires lifecycle calls on the queue that owns the VM.
        for number in [SIGUSR1, SIGTERM] {
            signal(number, SIG_IGN)
            let source = DispatchSource.makeSignalSource(signal: number, queue: .main)
            source.setEventHandler { self.stop(number) }
            source.resume()
            signals.append(source)
        }
        // The parent can exit between getppid() and the kernel registering the watch.
        let watch = DispatchSource.makeProcessSource(identifier: parentPID, eventMask: .exit, queue: .main)
        watch.setEventHandler { self.stop(SIGTERM) }
        watch.setRegistrationHandler {
            guard getppid() == parentPID else { fail("runner exited during startup") }
            self.start()
        }
        watch.resume()
        parent = watch
        dispatchMain()
    }

    private func start() {
        vm.start { result in
            if case let .failure(error) = result { fail("start failed: \(error)") }
            if let path = self.vsockPath {
                guard let device = self.vm.socketDevices.first as? VZVirtioSocketDevice
                else { fail("missing virtio socket device") }
                do { self.vsock = try Vsock(device: device, path: path) }
                catch { fail("cannot open vsock bridge at \(path): \(error)") }
            }
            report("ready")
            if let number = self.pendingStop { self.stop(number) }
        }
    }

    private func stop(_ number: Int32) {
        if pendingStop != SIGTERM { pendingStop = number }
        if transitioning || vm.state == .starting || vm.state == .stopped { return }
        if pendingStop == SIGTERM {
            if vm.canStop {
                vm.stop { error in
                    if let error { fail("stop failed: \(error)") }
                    exit(0)
                }
            }
        } else if vm.canResume {
            // A paused guest cannot handle its power button.
            transitioning = true
            vm.resume { result in
                self.transitioning = false
                if case let .failure(error) = result {
                    report("cannot resume to stop: \(error)")
                    if self.pendingStop == SIGTERM { self.stop(SIGTERM) }
                    return
                }
                self.stop(SIGUSR1)
            }
        } else {
            do { try vm.requestStop() }
            catch { report("requestStop failed: \(error)") }
        }
    }

    func guestDidStop(_ virtualMachine: VZVirtualMachine) { exit(0) }

    func virtualMachine(_ virtualMachine: VZVirtualMachine, didStopWithError error: Error) {
        fail("VM failed: \(error)")
    }
}

do {
    let entitlement = "com.apple.security.virtualization" as CFString
    guard let task = SecTaskCreateFromSelf(nil),
        SecTaskCopyValueForEntitlement(task, entitlement, nil) as? Bool == true
    else { fail("missing com.apple.security.virtualization entitlement, rebuild with scripts/build-vz") }
    guard VZVirtualMachine.isSupported else {
        fail("Virtualization.framework unavailable, check Apple Silicon hardware and sandbox policy")
    }
    let args = CommandLine.arguments.dropFirst()
    switch args.first {
    case "probe" where args.count == 1:
        FileHandle.standardOutput.write(try JSONEncoder().encode(Limits()))
    case "efi-template" where args.count == 1:
        try FileHandle.standardOutput.write(contentsOf: efiTemplate())
    case "run":
        let parent = getppid()
        try machine(args.dropFirst(), parent: parent).run(parentPID: parent)
    default:
        fail("expected probe, efi-template or run")
    }
} catch {
    fail("\(error)")
}
