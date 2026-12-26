//! The pointer authentication keys. XNU on vmapple never sets them itself: it
//! asks the hypervisor to. Where the hypervisor refuses, the kernel and every
//! process run on the keys the firmware leaves. This finds out which it is,
//! and sets the keys on the boot CPU; the kernel's reset vector sets the same
//! ones on each other CPU (docs/boot-process.md, "The pointer authentication
//! keys").

use core::arch::asm;

/// Sets all five keys on this CPU: `keys` holds IA, IB, DA, DB and GA, each
/// as its low then its high half, as `boot::pac_keys` gives them.
pub fn set(keys: &[u64; 10]) {
    // The keys by their encodings, which need no assembler feature.
    // SAFETY: the firmware uses no pointer authentication itself, so
    // changing the keys under it is harmless.
    unsafe {
        asm!(
            "msr s3_0_c2_c1_0, {0}", // APIAKEYLO_EL1
            "msr s3_0_c2_c1_1, {1}", // APIAKEYHI_EL1
            "msr s3_0_c2_c1_2, {2}", // APIBKEYLO_EL1
            "msr s3_0_c2_c1_3, {3}", // APIBKEYHI_EL1
            "msr s3_0_c2_c2_0, {4}", // APDAKEYLO_EL1
            "msr s3_0_c2_c2_1, {5}", // APDAKEYHI_EL1
            "msr s3_0_c2_c2_2, {6}", // APDBKEYLO_EL1
            "msr s3_0_c2_c2_3, {7}", // APDBKEYHI_EL1
            "msr s3_0_c2_c3_0, {8}", // APGAKEYLO_EL1
            "msr s3_0_c2_c3_1, {9}", // APGAKEYHI_EL1
            "isb",
            in(reg) keys[0],
            in(reg) keys[1],
            in(reg) keys[2],
            in(reg) keys[3],
            in(reg) keys[4],
            in(reg) keys[5],
            in(reg) keys[6],
            in(reg) keys[7],
            in(reg) keys[8],
            in(reg) keys[9],
        );
    }
}

/// Whether the hypervisor keeps the guest's pointer authentication keys: it
/// answers 0, which the kernel takes for success, to the call the kernel
/// makes first on each CPU (docs/machine.md, "The PAC hypercalls").
pub fn hypervisor_keeps() -> bool {
    /// The function ID of the call that sets a CPU's initial keys.
    const SET_INITIAL_STATE: u64 = 0xc100_0000;
    let refused: u64;
    // SAFETY: the kernel starts its CPUs with the same instruction (PSCI), so
    // the machine has a hypervisor or its stand-in behind it. The call can
    // change the keys of this CPU, which the firmware doesn't use, and the
    // registers the SMC calling convention lets it, all given here.
    unsafe {
        asm!(
            "hvc #0",
            inout("x0") SET_INITIAL_STATE => refused,
            inout("x1") 0u64 => _,
            inout("x2") 0u64 => _,
            inout("x3") 0u64 => _,
            lateout("x4") _, lateout("x5") _, lateout("x6") _, lateout("x7") _,
            lateout("x8") _, lateout("x9") _, lateout("x10") _, lateout("x11") _,
            lateout("x12") _, lateout("x13") _, lateout("x14") _, lateout("x15") _,
            lateout("x16") _, lateout("x17") _,
        );
    }
    refused == 0
}
