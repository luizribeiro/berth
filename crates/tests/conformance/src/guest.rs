//! A guest of 900 bytes that speaks over its serial port. A real system would take longer to boot
//! than most cases take, and would hide what the machine itself does.
//!
//! It counts its boots in an NVRAM variable, says `berth guest, boot N`, and then obeys single
//! letters: `?` says it again, `p` powers off, `r` resets, `c` reports a crash, `h` stops reacting to
//! anything, and `W` writes a sector of its disk and says `W` when it is written. `D` writes to the end
//! of every disk, and answers with `D`, a `+` for each that took it and a `-` for each other one, and
//! behind it how many GiB that disk has, up to 9. `V` answers with `V` and four of these: whether the CPU says that it has the virtualization of AMD and
//! that of Intel, and whether each can be switched on. It powers off when somebody presses the power
//! button, and echoes everything else.
//!
//! The machine code is written out, so that the runner needs no assembler.

use berth_types::PciAddr;

pub const GREETING: &str = "berth guest, boot ";
/// Any other letter is echoed.
pub const HELLO: u8 = b'?';
pub const POWER_OFF: u8 = b'p';
pub const RESET: u8 = b'r';
pub const CRASH: u8 = b'c';
pub const HANG: u8 = b'h';
pub const WRITE: u8 = b'W';
pub const WRITE_EVERYWHERE: u8 = b'D';
pub const VIRTUALIZATION: u8 = b'V';
pub const YES: char = '+';
pub const NO: char = '-';

const VARIABLE: &str = "BerthBoots";
const VENDOR: [u8; 16] = *b"berth-conformanc";

/// `EFI_BLOCK_IO_PROTOCOL_GUID`
const BLOCK_IO: [u8; 16] = [
    0x21, 0x5b, 0x4e, 0x96, 0x59, 0x64, 0xd2, 0x11, 0x8e, 0x39, 0, 0xa0, 0xc9, 0x69, 0x72, 0x3b,
];
/// Behind the file system, where the image has nothing yet.
const UNUSED_SECTOR: u32 = 1 << 16;

/// Machine code for x86_64 with jumps to labels.
#[derive(Default)]
struct Code {
    bytes: Vec<u8>,
    labels: Vec<(&'static str, usize)>,
    /// Places of 32-bit distances to a label.
    references: Vec<(usize, &'static str)>,
}

impl Code {
    fn label(&mut self, name: &'static str) {
        self.labels.push((name, self.bytes.len()));
    }

    /// `_text` says what the bytes mean.
    fn op(&mut self, _text: &str, bytes: &[u8]) {
        self.bytes.extend(bytes);
    }

    /// An instruction that ends with the distance to a label.
    fn to(&mut self, text: &str, bytes: &[u8], label: &'static str) {
        self.op(text, bytes);
        self.references.push((self.bytes.len(), label));
        self.bytes.extend([0; 4]);
    }

    fn port(&mut self, port: u16) {
        self.op("mov dx, port", &[0x66, 0xba]);
        self.bytes.extend(port.to_le_bytes());
    }

    /// Writes 16 bits to a port.
    fn out16(&mut self, port: u16, value: u16) {
        self.port(port);
        self.op("mov ax, value", &[0x66, 0xb8]);
        self.bytes.extend(value.to_le_bytes());
        self.op("out dx, ax", &[0x66, 0xef]);
    }

    /// Selects a register of a PCI device and leaves dx at the data port.
    fn pci(&mut self, addr: PciAddr, register: u8) {
        let select = 1 << 31
            | u32::from(addr.bus) << 16
            | u32::from(addr.device) << 11
            | u32::from(addr.function) << 8
            | u32::from(register);
        self.port(0xcf8);
        self.op("mov eax, select", &[0xb8]);
        self.bytes.extend(select.to_le_bytes());
        self.op("out dx, eax", &[0xef]);
        self.port(0xcfc);
    }

    fn finish(mut self) -> Vec<u8> {
        for (at, label) in &self.references {
            let target = self.labels.iter().find(|(name, _)| name == label);
            let target = target.unwrap_or_else(|| panic!("no label {label}")).1;
            let distance = target.wrapping_sub(at + 4) as u32;
            self.bytes[*at..at + 4].copy_from_slice(&distance.to_le_bytes());
        }
        self.bytes
    }
}

/// Registers of an ICH9 where OVMF puts them, and of the first serial port.
mod port {
    pub const PM1_STATUS: u16 = 0x600;
    pub const PM1_ENABLE: u16 = 0x602;
    pub const PM1_CONTROL: u16 = 0x604;
    pub const RESET: u16 = 0xcf9;
    pub const COM1: u16 = 0x3f8;
    pub const COM1_STATUS: u16 = 0x3fd;
}
const PCI_COMMAND: u8 = 0x04;
const PCI_BAR: u8 = 0x10;
/// Of a bridge: the upper 12 bits of the first and the last address, 16 bits each.
const PCI_WINDOW: u8 = 0x20;

/// `pvpanic` and the root port it is behind.
fn code(pvpanic: PciAddr, bridge: PciAddr) -> Vec<u8> {
    let mut code = Code::default();
    boot_count(&mut code);
    code.op("cli", &[0xfa]);
    code.out16(port::PM1_ENABLE, 1 << 8);

    code.label("greet");
    code.to("lea rsi, [greeting]", &[0x48, 0x8d, 0x35], "greeting");
    code.label("text");
    code.op("lodsb", &[0xac]);
    code.op("test al, al", &[0x84, 0xc0]);
    code.to("jz number", &[0x0f, 0x84], "number");
    code.to("call put", &[0xe8], "put");
    code.to("jmp text", &[0xe9], "text");
    code.label("number");
    code.op("mov al, bl; add al, '0'", &[0x88, 0xd8, 0x04, b'0']);
    code.to("call put", &[0xe8], "put");
    code.op("mov al, '\\n'", &[0xb0, b'\n']);
    code.to("call put", &[0xe8], "put");

    code.label("wait");
    code.port(port::PM1_STATUS);
    code.op("in ax, dx", &[0x66, 0xed]);
    code.op("test ah, 1", &[0xf6, 0xc4, 0x01]);
    code.to("jnz off", &[0x0f, 0x85], "off");
    code.port(port::COM1_STATUS);
    code.op("in al, dx; test al, 1", &[0xec, 0xa8, 0x01]);
    code.to("jz wait", &[0x0f, 0x84], "wait");
    code.port(port::COM1);
    code.op("in al, dx", &[0xec]);
    for (letter, label) in [
        (HELLO, "greet"),
        (POWER_OFF, "off"),
        (RESET, "reset"),
        (CRASH, "crash"),
        (HANG, "hang"),
        (WRITE, "write"),
        (WRITE_EVERYWHERE, "write everywhere"),
        (VIRTUALIZATION, "virtualization"),
    ] {
        code.op("cmp al, letter", &[0x3c, letter]);
        code.to("je label", &[0x0f, 0x84], label);
    }
    code.to("call put", &[0xe8], "put");
    code.to("jmp wait", &[0xe9], "wait");

    code.label("off");
    code.out16(port::PM1_CONTROL, 1 << 13);
    code.label("hang");
    code.op("hlt", &[0xf4]);
    code.to("jmp hang", &[0xe9], "hang");

    code.label("reset");
    code.port(port::RESET);
    code.op("mov al, 6; out dx, al", &[0xb0, 0x06, 0xee]);
    code.to("jmp hang", &[0xe9], "hang");

    code.label("crash");
    // Firmware gives this device no address and leaves it switched off, so it goes to the start of the
    // window that the port has for it.
    code.pci(bridge, PCI_WINDOW);
    code.op("in eax, dx", &[0xed]);
    code.op("and eax, 0xfff0", &[0x25, 0xf0, 0xff, 0, 0]);
    code.op("shl eax, 16; mov ecx, eax", &[0xc1, 0xe0, 16, 0x89, 0xc1]);
    code.pci(pvpanic, PCI_BAR);
    code.op("mov eax, ecx; out dx, eax", &[0x89, 0xc8, 0xef]);
    for device in [bridge, pvpanic] {
        code.pci(device, PCI_COMMAND);
        code.op("mov al, 7; out dx, al", &[0xb0, 0x07, 0xee]);
    }
    code.op("mov byte [rcx], 1", &[0xc6, 0x01, 0x01]);
    code.to("jmp hang", &[0xe9], "hang");

    code.label("write");
    write_sector(&mut code);
    code.op("test rax, rax", &[0x48, 0x85, 0xc0]);
    code.to("jnz hang", &[0x0f, 0x85], "hang");
    code.op("mov al, letter", &[0xb0, WRITE]);
    code.to("call put", &[0xe8], "put");
    code.to("jmp wait", &[0xe9], "wait");

    code.label("write everywhere");
    write_everywhere(&mut code);
    code.to("jmp wait", &[0xe9], "wait");

    code.label("virtualization");
    virtualization(&mut code);

    put_byte(&mut code);
    code.label("greeting");
    code.bytes.extend(GREETING.bytes().chain([0]));
    code.label("name");
    code.bytes.extend(
        VARIABLE
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes),
    );
    code.label("vendor");
    code.bytes.extend(VENDOR);
    code.label("block io");
    code.bytes.extend(BLOCK_IO);
    code.finish()
}

/// A function that writes al to the serial port when there is room.
fn put_byte(code: &mut Code) {
    code.label("put");
    code.op("push rax", &[0x50]);
    code.port(port::COM1_STATUS);
    code.label("full");
    code.op("in al, dx; test al, 0x20", &[0xec, 0xa8, 0x20]);
    code.to("jz full", &[0x0f, 0x84], "full");
    code.op("pop rax", &[0x58]);
    code.port(port::COM1);
    code.op("out dx, al; ret", &[0xee, 0xc3]);
}

/// Reads the variable, adds one, writes it back and leaves the number in bl, and the table of boot
/// services in r12. The firmware calls the guest with its system table in rdx.
fn boot_count(code: &mut Code) {
    // Offsets of functions in the table of runtime services.
    const GET_VARIABLE: u8 = 0x48;
    const SET_VARIABLE: u8 = 0x58;
    let call = |code: &mut Code, function: u8| {
        code.to("lea rcx, [name]", &[0x48, 0x8d, 0x0d], "name");
        code.to("lea rdx, [vendor]", &[0x48, 0x8d, 0x15], "vendor");
        code.op("lea rax, [rsp+0x30]", &[0x48, 0x8d, 0x44, 0x24, 0x30]);
        code.op("mov [rsp+0x20], rax", &[0x48, 0x89, 0x44, 0x24, 0x20]);
        code.op("call [rbx+function]", &[0xff, 0x53, function]);
    };
    code.op("push rbx; sub rsp, 0x40", &[0x53, 0x48, 0x83, 0xec, 0x40]);
    code.op("mov r12, [rdx+0x60]", &[0x4c, 0x8b, 0x62, 0x60]);
    code.op("mov rbx, [rdx+0x58]", &[0x48, 0x8b, 0x5a, 0x58]);
    code.op(
        "mov qword [rsp+0x28], 1",
        &[0x48, 0xc7, 0x44, 0x24, 0x28, 1, 0, 0, 0],
    );
    code.op(
        "mov qword [rsp+0x30], 0",
        &[0x48, 0xc7, 0x44, 0x24, 0x30, 0, 0, 0, 0],
    );
    code.op("xor r8d, r8d", &[0x45, 0x31, 0xc0]);
    code.op("lea r9, [rsp+0x28]", &[0x4c, 0x8d, 0x4c, 0x24, 0x28]);
    call(code, GET_VARIABLE);
    code.op("inc byte [rsp+0x30]", &[0xfe, 0x44, 0x24, 0x30]);
    // Non-volatile, and accessible before and after the firmware handed over.
    code.op("mov r8d, 7", &[0x41, 0xb8, 7, 0, 0, 0]);
    code.op("mov r9d, 1", &[0x41, 0xb9, 1, 0, 0, 0]);
    call(code, SET_VARIABLE);
    code.op("mov bl, [rsp+0x30]", &[0x8a, 0x5c, 0x24, 0x30]);
}

/// Writes to the first disk through the firmware's driver, and leaves its status in rax.
fn write_sector(code: &mut Code) {
    code.to("lea rcx, [block io]", &[0x48, 0x8d, 0x0d], "block io");
    code.op("xor edx, edx", &[0x31, 0xd2]);
    code.op("lea r8, [rsp+0x30]", &[0x4c, 0x8d, 0x44, 0x24, 0x30]);
    code.op(
        "call [r12+0x140] (LocateProtocol)",
        &[0x41, 0xff, 0x94, 0x24, 0x40, 1, 0, 0],
    );
    code.op("mov rcx, [rsp+0x30]", &[0x48, 0x8b, 0x4c, 0x24, 0x30]);
    code.op("mov rax, [rcx+8]", &[0x48, 0x8b, 0x41, 0x08]);
    code.op("mov edx, [rax]", &[0x8b, 0x10]);
    code.op("mov r8d, sector", &[0x41, 0xb8]);
    code.bytes.extend(UNUSED_SECTOR.to_le_bytes());
    code.op("mov r9d, 512", &[0x41, 0xb9, 0, 2, 0, 0]);
    code.to("lea rax, [greeting]", &[0x48, 0x8d, 0x05], "greeting");
    code.op("mov [rsp+0x20], rax", &[0x48, 0x89, 0x44, 0x24, 0x20]);
    code.op("call [rcx+0x20] (WriteBlocks)", &[0xff, 0x51, 0x20]);
    // The firmware switches interrupts on again.
    code.op("cli", &[0xfa]);
}

/// Firmware connects only what it may boot from, so the guest connects the rest itself.
fn write_everywhere(code: &mut Code) {
    const PLUS: u8 = YES as u8;
    const MINUS: u8 = NO as u8;
    // With the kind of search in ecx and the protocol in rdx. The number of handles ends up in r14,
    // and the list of them in r13.
    let find = |code: &mut Code| {
        code.op("xor r8d, r8d", &[0x45, 0x31, 0xc0]);
        code.op("lea r9, [rsp+0x28]", &[0x4c, 0x8d, 0x4c, 0x24, 0x28]);
        code.op("lea rax, [rsp+0x30]", &[0x48, 0x8d, 0x44, 0x24, 0x30]);
        code.op("mov [rsp+0x20], rax", &[0x48, 0x89, 0x44, 0x24, 0x20]);
        code.op(
            "call [r12+0x138] (LocateHandleBuffer)",
            &[0x41, 0xff, 0x94, 0x24, 0x38, 1, 0, 0],
        );
        code.op("mov r14, [rsp+0x28]", &[0x4c, 0x8b, 0x74, 0x24, 0x28]);
        code.op("mov r13, [rsp+0x30]", &[0x4c, 0x8b, 0x6c, 0x24, 0x30]);
    };
    // Leaves the next handle in rcx.
    let next = |code: &mut Code, done: &'static str| {
        code.op("test r14, r14", &[0x4d, 0x85, 0xf6]);
        code.to("jz done", &[0x0f, 0x84], done);
        code.op("mov rcx, [r13]", &[0x49, 0x8b, 0x4d, 0]);
        code.op("add r13, 8", &[0x49, 0x83, 0xc5, 8]);
        code.op("dec r14", &[0x49, 0xff, 0xce]);
    };

    code.op("xor ecx, ecx; xor edx, edx", &[0x31, 0xc9, 0x31, 0xd2]);
    find(code);
    code.label("connect");
    next(code, "connected");
    code.op("xor edx, edx", &[0x31, 0xd2]);
    code.op("xor r8d, r8d", &[0x45, 0x31, 0xc0]);
    code.op("mov r9d, 1", &[0x41, 0xb9, 1, 0, 0, 0]);
    code.op(
        "call [r12+0x108] (ConnectController)",
        &[0x41, 0xff, 0x94, 0x24, 8, 1, 0, 0],
    );
    code.to("jmp connect", &[0xe9], "connect");

    code.label("connected");
    code.op("mov al, letter", &[0xb0, WRITE_EVERYWHERE]);
    code.to("call put", &[0xe8], "put");
    code.op("mov ecx, 2 (ByProtocol)", &[0xb9, 2, 0, 0, 0]);
    code.to("lea rdx, [block io]", &[0x48, 0x8d, 0x15], "block io");
    find(code);
    code.label("each disk");
    next(code, "written");
    code.to("lea rdx, [block io]", &[0x48, 0x8d, 0x15], "block io");
    code.op("lea r8, [rsp+0x30]", &[0x4c, 0x8d, 0x44, 0x24, 0x30]);
    code.op(
        "call [r12+0x98] (HandleProtocol)",
        &[0x41, 0xff, 0x94, 0x24, 0x98, 0, 0, 0],
    );
    code.op("mov rcx, [rsp+0x30]", &[0x48, 0x8b, 0x4c, 0x24, 0x30]);
    code.op("mov rax, [rcx+8]", &[0x48, 0x8b, 0x41, 8]);
    code.op("mov edx, [rax]", &[0x8b, 0x10]);
    code.op("mov r8, [rax+0x18] (LastBlock)", &[0x4c, 0x8b, 0x40, 0x18]);
    code.op("mov r9d, [rax+0xc] (BlockSize)", &[0x44, 0x8b, 0x48, 0xc]);
    code.op("mov r15, r8", &[0x4d, 0x89, 0xc7]);
    code.to("lea rax, [greeting]", &[0x48, 0x8d, 0x05], "greeting");
    code.op("mov [rsp+0x20], rax", &[0x48, 0x89, 0x44, 0x24, 0x20]);
    code.op("call [rcx+0x20] (WriteBlocks)", &[0xff, 0x51, 0x20]);
    code.op("test rax, rax", &[0x48, 0x85, 0xc0]);
    code.op("mov al, '+'", &[0xb0, PLUS]);
    code.to("jz tell", &[0x0f, 0x84], "tell");
    code.op("mov al, '-'", &[0xb0, MINUS]);
    code.label("tell");
    code.to("call put", &[0xe8], "put");
    code.op("lea rax, [r15+1]", &[0x49, 0x8d, 0x47, 1]);
    code.op("shr rax, 21 (GiB)", &[0x48, 0xc1, 0xe8, 21]);
    code.op("add al, '0'", &[0x04, b'0']);
    code.to("call put", &[0xe8], "put");
    code.to("jmp each disk", &[0xe9], "each disk");

    code.label("written");
    code.op("mov al, '\\n'", &[0xb0, b'\n']);
    code.to("call put", &[0xe8], "put");
    // The firmware switches interrupts on again.
    code.op("cli", &[0xfa]);
}

/// Asks the CPU, and then does not believe it. Nothing but a fault says that a feature is really gone,
/// so the guest needs a handler for those, in a table of its own on the stack.
fn virtualization(code: &mut Code) {
    // Says yes unless the zero flag is set.
    let say = |code: &mut Code| code.to("call say", &[0xe8], "say");
    let works = |code: &mut Code, told: &'static str, no: &'static str| {
        code.op("test rsp, rsp (not zero)", &[0x48, 0x85, 0xe4]);
        code.to("jmp told", &[0xe9], told);
        code.label(no);
        code.op("xor eax, eax (zero)", &[0x31, 0xc0]);
        code.label(told);
        say(code);
    };

    code.op("push rbx", &[0x53]);
    code.op("sub rsp, 0x100", &[0x48, 0x81, 0xec, 0, 1, 0, 0]);
    code.op("mov al, letter", &[0xb0, VIRTUALIZATION]);
    code.to("call put", &[0xe8], "put");
    code.op("mov eax, 0x80000001", &[0xb8, 1, 0, 0, 0x80]);
    code.op("cpuid; test cl, SVM", &[0x0f, 0xa2, 0xf6, 0xc1, 1 << 2]);
    say(code);
    code.op("mov eax, 1", &[0xb8, 1, 0, 0, 0]);
    code.op("cpuid; test cl, VMX", &[0x0f, 0xa2, 0xf6, 0xc1, 1 << 5]);
    say(code);

    // The gate of exception 13. The first ones are never used, so the registers go there.
    code.to("lea rax, [fault]", &[0x48, 0x8d, 0x05], "fault");
    code.op(
        "mov [rsp+0xd0], ax",
        &[0x66, 0x89, 0x84, 0x24, 0xd0, 0, 0, 0],
    );
    code.op("mov [rsp+0xd2], cs", &[0x8c, 0x8c, 0x24, 0xd2, 0, 0, 0]);
    code.op(
        "mov word [rsp+0xd4], 0x8e00 (interrupt gate)",
        &[0x66, 0xc7, 0x84, 0x24, 0xd4, 0, 0, 0, 0, 0x8e],
    );
    code.op("shr rax, 16", &[0x48, 0xc1, 0xe8, 16]);
    code.op(
        "mov [rsp+0xd6], ax",
        &[0x66, 0x89, 0x84, 0x24, 0xd6, 0, 0, 0],
    );
    code.op("shr rax, 16", &[0x48, 0xc1, 0xe8, 16]);
    code.op("mov [rsp+0xd8], eax", &[0x89, 0x84, 0x24, 0xd8, 0, 0, 0]);
    code.op(
        "mov dword [rsp+0xdc], 0",
        &[0xc7, 0x84, 0x24, 0xdc, 0, 0, 0, 0, 0, 0, 0],
    );
    code.op("sidt [rsp]", &[0x0f, 0x01, 0x0c, 0x24]);
    code.op(
        "mov word [rsp+0x10], 0xdf",
        &[0x66, 0xc7, 0x44, 0x24, 0x10, 0xdf, 0],
    );
    code.op("mov [rsp+0x12], rsp", &[0x48, 0x89, 0x64, 0x24, 0x12]);
    code.op("lidt [rsp+0x10]", &[0x0f, 0x01, 0x5c, 0x24, 0x10]);

    code.to("lea r15, [no svm]", &[0x4c, 0x8d, 0x3d], "no svm");
    code.op("mov ecx, EFER", &[0xb9, 0x80, 0, 0, 0xc0]);
    code.op("rdmsr; mov esi, eax", &[0x0f, 0x32, 0x89, 0xc6]);
    code.op("or eax, SVME", &[0x0d, 0, 0x10, 0, 0]);
    code.op("wrmsr", &[0x0f, 0x30]);
    code.op("mov eax, esi; wrmsr", &[0x89, 0xf0, 0x0f, 0x30]);
    works(code, "svm told", "no svm");

    code.to("lea r15, [no vmx]", &[0x4c, 0x8d, 0x3d], "no vmx");
    code.op("mov rsi, cr4", &[0x0f, 0x20, 0xe6]);
    code.op("mov rax, rsi", &[0x48, 0x89, 0xf0]);
    code.op("or rax, VMXE", &[0x48, 0x0d, 0, 0x20, 0, 0]);
    code.op("mov cr4, rax", &[0x0f, 0x22, 0xe0]);
    code.op("mov cr4, rsi", &[0x0f, 0x22, 0xe6]);
    works(code, "vmx told", "no vmx");

    code.op("lidt [rsp]", &[0x0f, 0x01, 0x1c, 0x24]);
    code.op("mov al, '\\n'", &[0xb0, b'\n']);
    code.to("call put", &[0xe8], "put");
    code.op("add rsp, 0x100", &[0x48, 0x81, 0xc4, 0, 1, 0, 0]);
    code.op("pop rbx", &[0x5b]);
    code.to("jmp wait", &[0xe9], "wait");

    // Goes on at r15.
    code.label("fault");
    code.op("add rsp, 8 (error code)", &[0x48, 0x83, 0xc4, 8]);
    code.op("mov [rsp], r15", &[0x4c, 0x89, 0x3c, 0x24]);
    code.op("iretq", &[0x48, 0xcf]);

    code.label("say");
    code.op("setnz al; add al, al", &[0x0f, 0x95, 0xc0, 0x00, 0xc0]);
    code.op("neg al; add al, '-'", &[0xf6, 0xd8, 0x04, NO as u8]);
    code.to("jmp put", &[0xe9], "put");
}

fn put(image: &mut [u8], at: usize, bytes: &[u8]) {
    image[at..at + bytes.len()].copy_from_slice(bytes);
}

/// The smallest program that UEFI accepts: one section, and no relocations because the code does
/// not depend on its address.
fn executable(code: &[u8]) -> Vec<u8> {
    const PE: usize = 0x40;
    const OPTIONAL: usize = PE + 24;
    const OPTIONAL_SIZE: u16 = 0x70 + 16 * 8;
    const SECTION: usize = OPTIONAL + OPTIONAL_SIZE as usize;
    const HEADERS: usize = 0x400;
    const ADDRESS: u32 = 0x1000;
    let size = code.len().next_multiple_of(0x200);
    let raw = size as u32;
    let mut image = vec![0; HEADERS + size];
    let mut put = |at: usize, bytes: &[u8]| put(&mut image, at, bytes);

    put(0, b"MZ");
    put(0x3c, &(PE as u32).to_le_bytes());
    put(PE, b"PE\0\0");
    put(PE + 4, &0x8664u16.to_le_bytes()); // x86_64
    put(PE + 6, &1u16.to_le_bytes()); // sections
    put(PE + 20, &OPTIONAL_SIZE.to_le_bytes());
    put(PE + 22, &0x0022u16.to_le_bytes()); // executable, large addresses

    put(OPTIONAL, &0x020bu16.to_le_bytes()); // PE32+
    put(OPTIONAL + 4, &raw.to_le_bytes()); // size of code
    put(OPTIONAL + 16, &ADDRESS.to_le_bytes()); // entry point
    put(OPTIONAL + 20, &ADDRESS.to_le_bytes()); // base of code
    put(OPTIONAL + 32, &0x1000u32.to_le_bytes()); // section alignment
    put(OPTIONAL + 36, &0x200u32.to_le_bytes()); // file alignment
    put(OPTIONAL + 56, &(ADDRESS + 0x1000).to_le_bytes()); // size of the image
    put(OPTIONAL + 60, &(HEADERS as u32).to_le_bytes());
    put(OPTIONAL + 68, &10u16.to_le_bytes()); // EFI application
    put(OPTIONAL + 108, &16u32.to_le_bytes()); // data directories, all empty

    put(SECTION, b".text\0\0\0");
    put(SECTION + 8, &raw.to_le_bytes());
    put(SECTION + 12, &ADDRESS.to_le_bytes());
    put(SECTION + 16, &raw.to_le_bytes());
    put(SECTION + 20, &(HEADERS as u32).to_le_bytes());
    put(SECTION + 36, &0x6000_0020u32.to_le_bytes()); // code, readable, executable
    put(HEADERS, code);
    image
}

const SECTOR: usize = 512;
const SECTORS: usize = 8192;
const FAT_SECTORS: usize = 32;
const FATS: usize = 2;
const ROOT_ENTRIES: usize = 512;
const ROOT: usize = 1 + FATS * FAT_SECTORS;
const DATA: usize = ROOT + ROOT_ENTRIES * 32 / SECTOR;

/// A FAT16 file system of 4 MiB with `file` as what firmware starts by default.
fn disk(file: &[u8]) -> Vec<u8> {
    let mut image = vec![0; SECTORS * SECTOR];
    put(&mut image, 0, &[0xeb, 0x3c, 0x90]);
    put(&mut image, 3, b"BERTH   ");
    put(&mut image, 11, &(SECTOR as u16).to_le_bytes());
    put(&mut image, 13, &[1]); // sectors per cluster
    put(&mut image, 14, &1u16.to_le_bytes()); // reserved sectors
    put(&mut image, 16, &[FATS as u8]);
    put(&mut image, 17, &(ROOT_ENTRIES as u16).to_le_bytes());
    put(&mut image, 19, &(SECTORS as u16).to_le_bytes());
    put(&mut image, 21, &[0xf8]); // fixed disk
    put(&mut image, 22, &(FAT_SECTORS as u16).to_le_bytes());
    put(&mut image, 38, &[0x29]); // the next three fields exist
    put(&mut image, 43, b"BERTH TEST ");
    put(&mut image, 54, b"FAT16   ");
    put(&mut image, 510, &[0x55, 0xaa]);

    // Cluster 2 is \EFI, 3 is \EFI\BOOT, and the file starts at 4.
    let clusters = file.len().div_ceil(SECTOR);
    let last = 4 + clusters - 1;
    for fat in 0..FATS {
        let base = (1 + fat * FAT_SECTORS) * SECTOR;
        let mut entry = |cluster: usize, value: u16| {
            put(&mut image, base + 2 * cluster, &value.to_le_bytes());
        };
        for cluster in [0, 1, 2, 3, last] {
            entry(cluster, 0xffff);
        }
        for cluster in 4..last {
            entry(cluster, cluster as u16 + 1);
        }
    }
    let at = |cluster: usize| (DATA + cluster - 2) * SECTOR;
    let mut entry = |at: usize, name: &[u8; 11], cluster: u16, size: Option<usize>| {
        let attributes = if size.is_some() { 0x20 } else { 0x10 };
        put(&mut image, at, name);
        put(&mut image, at + 11, &[attributes]);
        put(&mut image, at + 26, &cluster.to_le_bytes());
        put(
            &mut image,
            at + 28,
            &(size.unwrap_or(0) as u32).to_le_bytes(),
        );
    };
    entry(ROOT * SECTOR, b"EFI        ", 2, None);
    entry(at(2), b".          ", 2, None);
    entry(at(2) + 32, b"..         ", 0, None);
    entry(at(2) + 64, b"BOOT       ", 3, None);
    entry(at(3), b".          ", 3, None);
    entry(at(3) + 32, b"..         ", 2, None);
    entry(at(3) + 64, b"BOOTX64 EFI", 4, Some(file.len()));
    put(&mut image, at(4), file);
    image
}

/// A raw disk image that boots the guest. It finds pvpanic where the VM's ABI says it is.
pub fn image(pvpanic: PciAddr, bridge: PciAddr) -> Vec<u8> {
    disk(&executable(&code(pvpanic, bridge)))
}

/// A raw disk image that boots another system. It says so and stays, so that firmware does not go on
/// to the next disk.
pub fn stranger() -> Vec<u8> {
    let mut code = Code::default();
    code.op("cli", &[0xfa]);
    code.to("lea rsi, [text]", &[0x48, 0x8d, 0x35], "text");
    code.label("next");
    code.op("lodsb", &[0xac]);
    code.op("test al, al", &[0x84, 0xc0]);
    code.to("jz stay", &[0x0f, 0x84], "stay");
    code.to("call put", &[0xe8], "put");
    code.to("jmp next", &[0xe9], "next");
    code.label("stay");
    code.op("hlt", &[0xf4]);
    code.to("jmp stay", &[0xe9], "stay");
    put_byte(&mut code);
    code.label("text");
    code.bytes.extend(b"another system\n\0");
    disk(&executable(&code.finish()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_guest_is_where_firmware_looks() {
        let addr = PciAddr {
            bus: 3,
            device: 0,
            function: 0,
        };
        let code = code(addr, addr);
        let program = executable(&code);
        let image = image(addr, addr);
        assert_eq!(image.len(), 4 << 20);
        assert_eq!(&image[510..512], [0x55, 0xaa]);
        let file = (DATA + 2) * SECTOR;
        assert_eq!(&image[file..file + program.len()], program);
        assert_eq!(&program[0x400..0x400 + code.len()], code);
        let last = 4 + program.len().div_ceil(SECTOR) - 1;
        assert_eq!(&image[SECTOR + 2 * last..][..4], [0xff, 0xff, 0, 0]);
    }
}
