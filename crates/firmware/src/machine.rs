//! The machine the image runs on: where its RAM, its config block, its disk
//! interface, its UART and its PCIe are, and what iBoot calls it. Nothing on
//! the machine reports these, so the image has them built in (docs/machine.md,
//! "Memory map").

use ambrosia::ram;

/// Where RAM starts: at 4 GiB, above the PCIe window.
pub const RAM_BASE: u64 = 0x1_0000_0000;

/// Below this, memory is the firmware region and the config block, RAM in
/// the first 2 MiB blocks; above it, up to RAM, devices and the PCIe window.
pub const LOW_RAM_END: u64 = 0x0060_0000;

/// The firmware disk interface, vmapple's "backdoor" (QEMU's
/// `hw/vmapple/bdif.c`).
pub const BDIF: usize = 0x3000_0000;

/// The PL011 the log goes to.
pub const UART: usize = 0x2001_0000;

/// The machine's config block (QEMU's `hw/vmapple/cfg.c`).
pub const CFG: usize = 0x0040_0000;

/// avp-rtc, the clock macOS keeps its offset to calendar time with.
pub const AVP_RTC: usize = 0x3024_0000;

/// The PCIe ECAM, buses 0 to 255: base and size.
pub const ECAM: (u64, u64) = (0x4000_0000, 0x1000_0000);

/// The PCIe MMIO window: base and size. The kernel places every BAR below
/// 4 GiB, aligned to its size, so the window runs from the end of ECAM up to
/// RAM, which starts at 4 GiB.
pub const PCIE_WINDOW: (u64, u64) = (0x5000_0000, RAM_BASE - 0x5000_0000);

/// The machine's platform name, which iBoot writes to the device tree
/// root's `platform-name`.
pub const PLATFORM_NAME: &str = "vmapple2";

/// The machine's chip ID and board ID, which iBoot writes to `/chosen`, and
/// the `CHIP` and `BORD` of every manifest Apple personalizes for the
/// machine.
pub const CHIP_ID: u32 = 0xfe00;
pub const BOARD_ID: u32 = 0x20;

// QEMU's generic loader puts a bundle at 0x120000000
// (`-device loader,file=<bundle>,addr=0x120000000,force-raw=on`) and a restore
// ramdisk at 0x180000000 (`-device loader,file=<ramdisk>,addr=0x180000000,
// force-raw=on`), where the plan in `ambrosia::ram` looks for them.
const _: () = assert!(RAM_BASE + ram::BUNDLE_OFFSET == 0x1_2000_0000);
const _: () = assert!(RAM_BASE + ram::RAMDISK_OFFSET == 0x1_8000_0000);
