import Foundation
import Virtualization

private func report(_ stage: String, _ error: Error) {
    let item = error as NSError
    let text = "\(stage): \(item.domain) \(item.code) \(item.localizedDescription)\n"
    FileHandle.standardError.write(Data(text.utf8))
    if let cause = item.userInfo[NSUnderlyingErrorKey] as? NSError {
        report("underlying", cause)
    }
}

private func disk(_ url: URL, readOnly: Bool) throws -> VZVirtioBlockDeviceConfiguration {
    let attachment = try VZDiskImageStorageDeviceAttachment(
        url: url, readOnly: readOnly, cachingMode: .automatic, synchronizationMode: .full)
    let disk = VZVirtioBlockDeviceConfiguration(attachment: attachment)
    disk.blockDeviceIdentifier = readOnly ? "BERTH-SEED" : "BERTH-DISK"
    return disk
}

private func configuration(_ root: URL, _ mode: String, _ restore: Bool) throws -> VZVirtualMachineConfiguration {
    let c = VZVirtualMachineConfiguration()
    c.cpuCount = 2
    c.memorySize = 512 << 20
    let platform = VZGenericPlatformConfiguration()
    let identity = root.appendingPathComponent("machine")
    if restore {
        guard let id = VZGenericMachineIdentifier(dataRepresentation: try Data(contentsOf: identity))
        else { throw CocoaError(.fileReadCorruptFile) }
        platform.machineIdentifier = id
    } else {
        platform.machineIdentifier = VZGenericMachineIdentifier()
        try platform.machineIdentifier.dataRepresentation.write(to: identity, options: .withoutOverwriting)
    }
    c.platform = platform
    if mode == "efi" {
        let store = root.appendingPathComponent("variables")
        let boot = VZEFIBootLoader()
        boot.variableStore = restore ? VZEFIVariableStore(url: store) :
            try VZEFIVariableStore(creatingVariableStoreAt: store)
        c.bootLoader = boot
    } else {
        let boot = VZLinuxBootLoader(kernelURL: URL(fileURLWithPath: CommandLine.arguments[5]))
        boot.initialRamdiskURL = URL(fileURLWithPath: CommandLine.arguments[6])
        boot.commandLine = "console=hvc0 quiet"
        c.bootLoader = boot
    }
    let console = VZVirtioConsoleDeviceSerialPortConfiguration()
    console.attachment = VZFileHandleSerialPortAttachment(
        fileHandleForReading: .standardInput, fileHandleForWriting: .standardOutput)
    c.serialPorts = [console]
    if mode != "minimal" {
        c.storageDevices = try [
            disk(root.appendingPathComponent("disk"), readOnly: false),
            disk(root.appendingPathComponent("seed"), readOnly: true),
        ]
        c.entropyDevices = [VZVirtioEntropyDeviceConfiguration()]
        c.socketDevices = [VZVirtioSocketDeviceConfiguration()]
    }
    try c.validate()
    return c
}

private func wait(_ fd: Int32) async throws {
    // VZ must keep servicing its main queue while the guest talks over the console.
    try await withCheckedThrowingContinuation { (reply: CheckedContinuation<Void, Error>) in
        DispatchQueue.global().async {
            var byte: UInt8 = 0
            if read(fd, &byte, 1) == 1 && byte == 1 { reply.resume() }
            else { reply.resume(throwing: CocoaError(.fileReadUnknown)) }
        }
    }
}

@MainActor
private func run() async throws {
    let args = CommandLine.arguments
    guard args.count == 7, let fd = Int32(args[1]), fd > 2, VZVirtualMachine.isSupported
    else { throw CocoaError(.featureUnsupported) }
    let channel = FileHandle(fileDescriptor: fd)
    let root = URL(fileURLWithPath: args[2], isDirectory: true)
    let state = root.appendingPathComponent("guest.vzvmsave")
    let restore = args[4] == "restore"
    let config = try configuration(root, args[3], restore)
    do { try config.validateSaveRestoreSupport() }
    catch {
        report("validateSaveRestoreSupport", error)
        try channel.write(contentsOf: Data("V".utf8))
        return
    }
    let vm = VZVirtualMachine(configuration: config)
    if restore {
        try await vm.restoreMachineStateFrom(url: state)
        guard vm.state == .paused else { throw CocoaError(.fileReadCorruptFile) }
        try await vm.resume()
    } else {
        try await vm.start()
    }
    try channel.write(contentsOf: Data("R".utf8))
    try await wait(fd)
    if !restore {
        try await vm.pause()
        try Data([1]).write(to: state, options: .withoutOverwriting)
        try FileManager.default.removeItem(at: state)
        do {
            try await vm.saveMachineStateTo(url: state)
        } catch {
            report("saveMachineStateTo", error)
            guard vm.state == .paused else { throw error }
            try await vm.resume()
            try channel.write(contentsOf: Data("F".utf8))
            try await wait(fd)
        }
        if vm.state == .paused {
            try channel.write(contentsOf: Data("S".utf8))
        }
    }
    try await vm.stop()
}

Task { @MainActor in
    do { try await run(); exit(0) }
    catch { report("probe failed", error); exit(1) }
}
dispatchMain()
