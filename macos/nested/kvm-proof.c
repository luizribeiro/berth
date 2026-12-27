#include <fcntl.h>
#include <linux/kvm.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <unistd.h>

static int check(int result, const char *operation) {
    if (result < 0) {
        perror(operation);
        exit(1);
    }
    return result;
}

static void set_register(int cpu, uint64_t index, uint64_t value) {
    struct kvm_one_reg reg = {
        .id = KVM_REG_ARM64 | KVM_REG_SIZE_U64 | KVM_REG_ARM_CORE | index,
        .addr = (uintptr_t)&value,
    };
    check(ioctl(cpu, KVM_SET_ONE_REG, &reg), "KVM_SET_ONE_REG");
}

extern const unsigned char inner[];
asm(".pushsection .rodata\n"
    ".balign 4\n"
    "inner:\n"
    "add x1, x1, #1\n"
    "str x1, [x0]\n"
    ".popsection\n");

int main(void) {
    alarm(5);
    int kvm = check(open("/dev/kvm", O_RDWR), "/dev/kvm");
    if (check(ioctl(kvm, KVM_GET_API_VERSION, 0), "KVM_GET_API_VERSION") != KVM_API_VERSION)
        return 1;
    int vm = check(ioctl(kvm, KVM_CREATE_VM, 0), "KVM_CREATE_VM");
    size_t page = getpagesize();
    void *memory = mmap(NULL, page, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (memory == MAP_FAILED) {
        perror("guest RAM");
        return 1;
    }
    memcpy(memory, inner, 8);
    struct kvm_userspace_memory_region ram = {
        .guest_phys_addr = 0x40000000,
        .memory_size = page,
        .userspace_addr = (uintptr_t)memory,
    };
    check(ioctl(vm, KVM_SET_USER_MEMORY_REGION, &ram), "KVM_SET_USER_MEMORY_REGION");
    struct kvm_vcpu_init init = {0};
    check(ioctl(vm, KVM_ARM_PREFERRED_TARGET, &init), "KVM_ARM_PREFERRED_TARGET");
    int cpu = check(ioctl(vm, KVM_CREATE_VCPU, 0), "KVM_CREATE_VCPU");
    check(ioctl(cpu, KVM_ARM_VCPU_INIT, &init), "KVM_ARM_VCPU_INIT");
    int size = check(ioctl(kvm, KVM_GET_VCPU_MMAP_SIZE, 0), "KVM_GET_VCPU_MMAP_SIZE");
    struct kvm_run *run = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, cpu, 0);
    if (run == MAP_FAILED) {
        perror("KVM run state");
        return 1;
    }

    // The store must target an unmapped page for KVM to return it to userspace.
    const uint64_t port = 0x10000000;
    set_register(cpu, KVM_REG_ARM_CORE_REG(regs.pc), ram.guest_phys_addr);
    set_register(cpu, KVM_REG_ARM_CORE_REG(regs.regs[0]), port);
    set_register(cpu, KVM_REG_ARM_CORE_REG(regs.regs[1]), 41);
    check(ioctl(cpu, KVM_RUN, 0), "KVM_RUN");
    uint64_t answer;
    memcpy(&answer, run->mmio.data, sizeof(answer));
    if (run->exit_reason != KVM_EXIT_MMIO || !run->mmio.is_write ||
        run->mmio.phys_addr != port || run->mmio.len != sizeof(answer) || answer != 42) {
        fprintf(stderr, "unexpected KVM exit %u or missing result\n", run->exit_reason);
        return 1;
    }
    puts("KVM-PASS arm64 MMIO 42");
    return 0;
}
