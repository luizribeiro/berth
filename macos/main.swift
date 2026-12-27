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

private struct Limits: Encodable {
    let minVcpus = Config.minimumAllowedCPUCount
    let maxVcpus = Config.maximumAllowedCPUCount
    let minMemoryMiB = Config.minimumAllowedMemorySize / mib
    let maxMemoryMiB = Config.maximumAllowedMemorySize / mib
}

private func lockIdentity(_ path: String, platform: VZGenericPlatformConfiguration) throws -> FileHandle {
    // A replacement runner can start while the previous helper is still stopping.
    let flags = O_EXLOCK | O_CLOEXEC | O_NONBLOCK | O_NOFOLLOW
    var fd = open(path, flags | O_WRONLY | O_CREAT | O_EXCL, 0o600)
    let fresh = fd >= 0
    if fd < 0 && errno == EEXIST { fd = open(path, flags | O_RDONLY) }
    guard fd >= 0 else { fail("cannot lock machine identifier \(path): \(String(cString: strerror(errno)))") }
    let file = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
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

private func machine(_ arguments: ArraySlice<String>, parent: pid_t) throws -> Machine {
    var args = arguments.makeIterator()
    var options: [String: String] = [:]
    var disks: [VZVirtioBlockDeviceConfiguration] = []
    func next(_ key: String) -> String {
        guard let value = args.next(), !value.isEmpty else { fail("missing value for \(key)") }
        return value
    }
    while let key = args.next() {
        switch key {
        case "--kernel", "--initrd", "--vcpus", "--memory-mib", "--cmdline", "--mac", "--machine-id", "--parent-pid":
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
    guard let cpus = Int(required("--vcpus")), (limits.minVcpus...limits.maxVcpus).contains(cpus)
    else { fail("vCPUs must be in \(limits.minVcpus)...\(limits.maxVcpus)") }
    guard let memory = UInt64(required("--memory-mib")),
        (limits.minMemoryMiB...limits.maxMemoryMiB).contains(memory)
    else { fail("memory in MiB must be in \(limits.minMemoryMiB)...\(limits.maxMemoryMiB)") }

    let config = Config()
    config.cpuCount = cpus
    config.memorySize = memory * mib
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
    config.storageDevices = disks
    config.entropyDevices = [VZVirtioEntropyDeviceConfiguration()]
    let console = VZVirtioConsoleDeviceSerialPortConfiguration()
    console.attachment = VZFileHandleSerialPortAttachment(
        fileHandleForReading: .standardInput, fileHandleForWriting: .standardOutput)
    config.serialPorts = [console]
    if let address = options["--mac"] {
        guard let mac = VZMACAddress(string: address), mac.isUnicastAddress else {
            fail("expected a unicast MAC address")
        }
        let nic = VZVirtioNetworkDeviceConfiguration()
        nic.macAddress = mac
        nic.attachment = VZNATNetworkDeviceAttachment()
        config.networkDevices = [nic]
    }
    let platform = VZGenericPlatformConfiguration()
    let lock = try lockIdentity(required("--machine-id"), platform: platform)
    config.platform = platform
    try config.validate()
    return Machine(config, lock: lock)
}

private final class Machine: NSObject, VZVirtualMachineDelegate {
    private let vm: VZVirtualMachine
    private let identityLock: FileHandle
    private var signals: [DispatchSourceSignal] = []
    private var parent: DispatchSourceProcess?
    private var pendingStop: Int32?

    init(_ config: Config, lock: FileHandle) {
        identityLock = lock
        vm = VZVirtualMachine(configuration: config)
        super.init()
        vm.delegate = self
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
            report("ready")
            if let number = self.pendingStop { self.stop(number) }
        }
    }

    private func stop(_ number: Int32) {
        if vm.state == .starting || vm.state == .stopped {
            if pendingStop != SIGTERM { pendingStop = number }
        } else if number == SIGTERM {
            if vm.canStop {
                vm.stop { error in
                    if let error { fail("stop failed: \(error)") }
                    exit(0)
                }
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
    else { fail("missing com.apple.security.virtualization entitlement, rebuild with macos/build") }
    guard VZVirtualMachine.isSupported else {
        fail("Virtualization.framework unavailable, check Apple Silicon hardware and sandbox policy")
    }
    let args = CommandLine.arguments.dropFirst()
    switch args.first {
    case "probe" where args.count == 1:
        FileHandle.standardOutput.write(try JSONEncoder().encode(Limits()))
    case "run":
        let parent = getppid()
        try machine(args.dropFirst(), parent: parent).run(parentPID: parent)
    default:
        fail("expected probe or run")
    }
} catch {
    fail("\(error)")
}
