//! The Ambrosia image. vmapple runs it in place of AVPBooter, from its
//! firmware region at 0x00100000, on the boot CPU at EL1 with the MMU off.

#![no_std]
#![no_main]

extern crate alloc;

#[macro_use]
mod uart;
mod bdif;
mod driver;
mod heap;
mod keys;
mod mmio;
mod mmu;
mod screen;

use ambrosia::boot::{self, Memory};
use ambrosia::bundle::Bundle;
use ambrosia::config::Config;
use ambrosia::files;
use ambrosia::logo::Logo;
use ambrosia::ram::{self, Plan};
use ambrosia::restore;
use ambrosia::tree::Machine;
use core::arch::{asm, global_asm};

global_asm!(include_str!("start.s"));

// The linker script reaches the linker through .cargo/config.toml, which
// cargo doesn't watch. Including it here makes cargo relink when it changes.
const _: &str = include_str!("../link.ld");

unsafe extern "C" {
    fn enter_kernel(entry: u64, boot_args: u64) -> !;
}

// QEMU's generic loader puts a bundle at 0x120000000
// (`-device loader,file=<bundle>,addr=0x120000000,force-raw=on`) and a restore
// ramdisk at 0x180000000 (`-device loader,file=<ramdisk>,addr=0x180000000,
// force-raw=on`), where the plan in `ambrosia::ram` looks for them.
const _: () = assert!(mmu::RAM_BASE + ram::BUNDLE_OFFSET == 0x1_2000_0000);
const _: () = assert!(mmu::RAM_BASE + ram::RAMDISK_OFFSET == 0x1_8000_0000);

#[global_allocator]
static HEAP: heap::Bump = heap::Bump::new();

/// vmapple's PCIe ECAM, buses 0 to 255: base and size.
const ECAM: (u64, u64) = (0x4000_0000, 0x1000_0000);

/// vmapple's PCIe MMIO window: base and size. The kernel places every BAR
/// below 4 GiB, aligned to its size, so the window runs from the end of ECAM
/// up to RAM, which starts at 4 GiB.
const PCIE_WINDOW: (u64, u64) = (0x5000_0000, mmu::RAM_BASE - 0x5000_0000);

/// vmapple's platform name, which iBoot writes to the device tree root's
/// `platform-name`.
const PLATFORM_NAME: &str = "vmapple2";

/// vmapple's chip ID and board ID, which iBoot writes to `/chosen`, and the
/// `CHIP` and `BORD` of every manifest Apple personalizes for the machine.
const CHIP_ID: u32 = 0xfe00;
const BOARD_ID: u32 = 0x20;

/// Whether the machine has avp-rtc, the clock macOS keeps its offset to
/// calendar time with, at 0x30240000: its ID register, at +0x40, reads
/// 0xf001, the value on which iBoot keeps it in the device tree. A machine
/// without it reads 0 there, and the guest keeps the PL031
/// (docs/machine.md, "avp-rtc").
fn avp_rtc() -> bool {
    // SAFETY: device memory in the identity map; the read has no effect.
    unsafe { mmio::read32(0x3024_0040) == 0xf001 }
}

/// The machine's config block (QEMU's `hw/vmapple/cfg.c`).
mod cfg {
    use alloc::string::String;

    const BASE: usize = 0x0040_0000;

    fn read<T: Copy>(off: usize) -> T {
        // SAFETY: the config block is 64 KiB of RAM the machine fills.
        unsafe { core::ptr::read_volatile((BASE + off) as *const T) }
    }

    /// A NUL-padded string field of 32 bytes.
    fn string(off: usize) -> String {
        let b: [u8; 32] = read(off);
        let end = b.iter().position(|&c| c == 0).unwrap_or(32);
        String::from_utf8_lossy(&b[..end]).into()
    }

    /// The number of CPUs the machine has.
    pub fn nr_cpus() -> u32 {
        read(0x04)
    }
    /// The machine's ECID, its unique chip identifier.
    pub fn ecid() -> u64 {
        read(0x18)
    }
    /// The size of guest RAM in bytes.
    pub fn ram_size() -> u64 {
        read(0x20)
    }
    /// The machine's random seed, drawn once per VM process.
    pub fn rnd() -> u32 {
        read(0x38)
    }
    /// The machine's serial number.
    pub fn serial() -> String {
        string(0x500)
    }
    /// The machine's region code.
    pub fn region() -> String {
        string(0x520)
    }
    /// The machine's model string, such as `VM0001`.
    pub fn model() -> String {
        string(0x540)
    }
    /// The SoC name, such as `Apple M1 (Virtual)`.
    pub fn soc_name() -> String {
        string(0x584)
    }
}

/// Guest RAM, as the boot writes it: identity mapped, less what the plan
/// keeps for the firmware itself.
struct Ram(Plan);

impl Memory for Ram {
    fn bytes(&mut self, pa: u64, len: usize) -> Option<&mut [u8]> {
        if !self.0.writable(pa, len as u64) {
            return None;
        }
        // SAFETY: RAM the firmware owns until the kernel runs, outside the
        // bundle and the heap, which are all it reads or writes otherwise;
        // the boot asks for each range while it holds no other slice of it.
        Some(unsafe { core::slice::from_raw_parts_mut(pa as *mut u8, len) })
    }
}

fn timer() -> u64 {
    let t: u64;
    // SAFETY: reads the virtual counter.
    unsafe { asm!("mrs {}, cntvct_el0", out(reg) t) };
    t
}

/// The generic timer's frequency in Hz. `CNTFRQ_EL0` holds it in its low 32
/// bits; the rest are reserved.
fn timer_hz() -> u32 {
    let hz: u64;
    // SAFETY: reads the counter's frequency register.
    unsafe { asm!("mrs {}, cntfrq_el0", out(reg) hz) };
    hz as u32
}

#[unsafe(no_mangle)]
extern "C" fn main() -> ! {
    log!("Ambrosia {}", env!("CARGO_PKG_VERSION"));
    let plan = Plan::new(mmu::RAM_BASE, cfg::ram_size());
    let (ram_base, ram_end) = plan.ram;
    let timebase_hz = timer_hz();
    log!(
        "{} CPUs, RAM {:#x}-{:#x}, ECID {:#x}, timebase {} Hz",
        cfg::nr_cpus(),
        ram_base,
        ram_end,
        cfg::ecid(),
        timebase_hz
    );
    mmu::enable(ram_end);

    // RAM's base is built in and its size is the config block's, but nothing
    // on the machine says RAM is there. A vmapple that keeps RAM at
    // 0x70000000 has none past 0x70000000 plus its size, so the carveouts
    // the boot writes at the top of RAM would be lost and the kernel would
    // stop later, at an address that names nothing. Check both ends once,
    // before anything writes RAM: that finds a wrong base and a short size.
    // A hole between the ends goes unchecked; no vmapple has one.
    for at in [ram_base, ram_end - 4] {
        if !ram_answers(at) {
            log!(
                "no RAM at {at:#x}: the config block gives RAM {ram_base:#x}-{ram_end:#x}, but a \
                 word written there doesn't read back; the machine must give RAM at 4 GiB"
            );
            halt()
        }
    }

    // The heap: the kernel's static memory fits below it, and the carveouts
    // at the top of RAM above it. On a guest with less RAM than the firmware
    // needs it is empty, and every allocation fails, which halts the boot
    // rather than corrupting memory.
    // SAFETY: called once, here, before the first allocation.
    unsafe { HEAP.init(plan.heap.0 as usize, plan.heap.1 as usize) };

    // The machine, as the boot takes it. A graphics driver module fills in
    // the display below; a restore boot has none.
    let mut m = Machine {
        ram_base,
        ram_size: ram_end - ram_base,
        pcie_window: PCIE_WINDOW,
        cpus: cfg::nr_cpus(),
        timebase_hz,
        ecid: cfg::ecid(),
        rnd: cfg::rnd(),
        serial: cfg::serial(),
        model: cfg::model(),
        region: cfg::region(),
        soc_name: cfg::soc_name(),
        platform_name: PLATFORM_NAME.into(),
        chip_id: CHIP_ID,
        board_id: BOARD_ID,
        display: None,
        display_nodes: alloc::vec::Vec::new(),
        avp_rtc: avp_rtc(),
        hypervisor_keys: keys::hypervisor_keeps(),
    };

    // The bundle's stretch of RAM, up to the heap. Nothing writes it while
    // the configuration borrows from it: the heap is above it, and `Ram`
    // refuses the boot any range in it.
    let (bundle_at, bundle_end) = plan.bundle;
    // SAFETY: mapped RAM, as above, which nothing changes while the slice
    // lives.
    let bundle_mem = unsafe {
        core::slice::from_raw_parts(bundle_at as *const u8, (bundle_end - bundle_at) as usize)
    };
    let bundle = match Bundle::find(bundle_mem) {
        None => None,
        Some(Ok(b)) => Some(b),
        Some(Err(e)) => {
            log!("bad configuration bundle: {e}");
            halt()
        }
    };

    // A restore bundle boots the installer's restore OS in place of the
    // installed system: Ambrosia does iBEC's part, placing the restore objects
    // and entering the restore kernel, which runs its OS on the ramdisk so
    // Apple's restored writes the guest's LocalPolicies. It carries no
    // configuration, so this diverges before the configuration path below.
    if let Some(bundle) = bundle.as_ref().filter(|b| restore::present(b)) {
        restore_boot(bundle, plan, &m);
    }

    let config = match bundle.as_ref().map(|b| (Config::read(b), b.len)) {
        None => Config::default(),
        Some((Ok(c), len)) => {
            log!(
                "configuration: {len} bytes, {} kexts, {} patches, graphics driver {}",
                c.kexts.len(),
                c.patches.len(),
                c.driver.as_ref().map_or("none", |d| &d.path)
            );
            c
        }
        Some((Err(e), _)) => {
            log!("bad configuration: {e}");
            halt()
        }
    };

    // The graphics driver, before any disk read, so the early console shows
    // the rest of the boot.
    let framebuffer = match &config.driver {
        None => None,
        Some(d) => match driver::start(d, ECAM, PCIE_WINDOW) {
            Ok(fb) => fb,
            Err(e) => {
                log!("bad graphics driver {}: {e}", d.path);
                halt()
            }
        },
    };
    if let Some(fb) = &framebuffer {
        // SAFETY: `driver::start` returns a framebuffer only once it has
        // passed `console::check` for the PCIe window.
        unsafe { screen::start(fb) };
        log!(
            "Ambrosia {}: early console, {}x{} at {:#x}",
            env!("CARGO_PKG_VERSION"),
            fb.width,
            fb.height,
            fb.base
        );
    }

    m.display = framebuffer;
    m.display_nodes = config.display_nodes.clone();

    let found = match files::read_all(
        &mut bdif::Disk(bdif::Drive::Root),
        &mut bdif::Disk(bdif::Drive::Aux),
        &mut |a| log!("{a}"),
    ) {
        Ok(f) => f,
        Err(e) => {
            log!("can't read the boot objects: {e}");
            halt()
        }
    };
    // The logo comes on the screen last of all. An error that stops the boot
    // before then draws the log (`halt`), and so does a boot without a logo.
    let logo = match (&framebuffer, &found.logo) {
        (None, _) => None,
        (Some(_), None) => {
            log!("no boot logo: macOS keeps none in its Preboot volume");
            None
        }
        (Some(fb), Some(file)) => match Logo::read(file, fb.scale()) {
            Ok(logo) => Some(logo),
            Err(e) => {
                log!("no boot logo: {e}");
                None
            }
        },
    };
    let seed = boot::seed(m.rnd, timer());
    let mut ram = Ram(plan);

    // The kernel and every process run on these keys. The firmware uses no
    // pointer authentication itself, so changing the keys under it is
    // harmless.
    keys::set(&boot::pac_keys(&seed));
    let handoff = match boot::prepare(
        &m,
        &found.files(),
        &config,
        &mut ram,
        plan.limit(),
        &seed,
        &mut |a| log!("{a}"),
    ) {
        Ok(h) => h,
        Err(e) => {
            log!("boot failed: {e}");
            halt()
        }
    };

    for (start, len) in handoff.written {
        mmu::clean(start, len);
    }
    let (start, high) = HEAP.used();
    mmu::clean(start as u64, (high - start) as u64);
    log!("entering the kernel at {:#x}", handoff.entry);
    match &logo {
        Some(logo) => screen::show(logo),
        None => screen::draw_log(),
    }
    // SAFETY: the kernel is placed and its memory clean; this never returns.
    unsafe { enter_kernel(handoff.entry, handoff.boot_args) }
}

/// Boots the installer's restore OS from a restore bundle. Ambrosia places the
/// restore objects as iBEC would and enters the restore kernel; it reads no
/// disk, applies no configuration, and never returns.
fn restore_boot(bundle: &Bundle<'_>, mut plan: Plan, m: &Machine) -> ! {
    // The ramdisk's loader object, up to the end of RAM. Its IM4P header
    // bounds the payload, so the slice need only cover it.
    let (ramdisk_at, ramdisk_end) = plan.ramdisk;
    // SAFETY: mapped RAM above the heap. Nothing changes the IM4P's bytes,
    // which are all the boot reads of it, while the slice lives: the plan
    // keeps them from the boot's writes once the IM4P gives their length,
    // and the boot asks for each range while it holds no other slice of it.
    let ramdisk = unsafe {
        core::slice::from_raw_parts(ramdisk_at as *const u8, (ramdisk_end - ramdisk_at) as usize)
    };
    let input = match restore::Input::from(bundle, ramdisk) {
        Ok(i) => i,
        Err(e) => {
            log!("bad restore bundle: {e}");
            halt()
        }
    };
    // The boot unpacks the ramdisk after it writes the carveouts at the top
    // of RAM, which on a small guest would land on its IM4P.
    plan.keep_ramdisk(input.ramdisk_len as u64);

    // The guest's NVRAM, from the aux disk, which the restore device tree
    // locates. The restore kernel needs it, and it is the one disk a restore
    // boot reads.
    let nvram = match files::read_nvram_region(
        &mut bdif::Disk(bdif::Drive::Aux),
        bundle.file(restore::DEVICE_TREE).unwrap_or_default(),
    ) {
        Ok(n) => n,
        Err(e) => {
            log!("can't read NVRAM: {e}");
            halt()
        }
    };

    let seed = boot::seed(m.rnd, timer());
    let mut ram = Ram(plan);

    // The kernel and every process run on these keys. The firmware uses no
    // pointer authentication itself, so changing the keys under it is harmless.
    keys::set(&boot::pac_keys(&seed));
    let mut logger = |a: core::fmt::Arguments<'_>| log!("{a}");
    let handoff = match boot::prepare_restore(
        m,
        &input,
        &nvram,
        &mut ram,
        plan.limit(),
        &seed,
        &mut logger,
    ) {
        Ok(h) => h,
        Err(e) => {
            log!("restore boot failed: {e}");
            halt()
        }
    };

    for (start, len) in handoff.written {
        mmu::clean(start, len);
    }
    let (start, high) = HEAP.used();
    mmu::clean(start as u64, (high - start) as u64);
    log!("entering the restore kernel at {:#x}", handoff.entry);
    // SAFETY: the kernel is placed and its memory clean; this never returns.
    unsafe { enter_kernel(handoff.entry, handoff.boot_args) }
}

/// Whether RAM answers at `at`: whether the inverse of the word there,
/// written to it, reads back. The original word goes back afterwards.
///
/// Under HVF an address with no RAM drops a write and reads one fixed value,
/// so the inverse of what it read never reads back, whatever that value
/// is. The accesses are `mmio`'s single loads and stores, which a VMM is
/// handed decoded.
fn ram_answers(at: u64) -> bool {
    // SAFETY: `at` is 4-aligned and in the RAM `mmu::enable` mapped. Only
    // this CPU runs, and the word that was there is written back.
    unsafe {
        let was = mmio::read32(at as usize);
        mmio::write32(at as usize, !was);
        let now = mmio::read32(at as usize);
        mmio::write32(at as usize, was);
        now == !was
    }
}

/// Ends a boot that can't go on, with the log on the screen to read.
fn halt() -> ! {
    screen::draw_log();
    loop {
        // SAFETY: waits for an interrupt, which never comes.
        unsafe { asm!("wfi") };
    }
}

/// Reports an exception the image took, from `start.s`'s vectors.
#[unsafe(no_mangle)]
extern "C" fn exception(index: u64, regs: *const [u64; 31]) -> ! {
    let (esr, elr, far): (u64, u64, u64);
    // SAFETY: reads the exception's syndrome registers.
    unsafe {
        asm!("mrs {}, esr_el1", out(reg) esr);
        asm!("mrs {}, elr_el1", out(reg) elr);
        asm!("mrs {}, far_el1", out(reg) far);
    }
    log!("exception {index}: ESR {esr:#x} ELR {elr:#x} FAR {far:#x}");
    // SAFETY: the vector saved x0 to x30 there.
    let regs = unsafe { &*regs };
    for (i, pair) in regs.chunks(2).enumerate() {
        match pair {
            [a, b] => log!("x{:<2} {a:#018x}  x{:<2} {b:#018x}", 2 * i, 2 * i + 1),
            [a] => log!("x{:<2} {a:#018x}", 2 * i),
            _ => {}
        }
    }
    halt()
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    log!("panic: {info}");
    halt()
}
