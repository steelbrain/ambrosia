//! The boot, from the files Ambrosia read to what the kernel finds at entry:
//! the kernel collection, trust caches, device tree, manifests and boot
//! arguments placed in RAM, as iBoot places them.
//!
//! The layout, upward from a random page in RAM's first 32 MiB:
//!
//! | what | size |
//! |---|---|
//! | Auxiliary KC, if a kext is added | its own, to 16 KiB |
//! | trust caches | theirs, to 16 KiB |
//! | kernel collection | its span |
//! | SEPFW (empty) | 16 KiB |
//! | device tree | its own, to 16 KiB |
//! | boot arguments | 16 KiB |
//!
//! That is the kernel's static memory, from `physBase`, the start of RAM, to
//! `topOfKernelData`, and it must end below `limit`. The rest of RAM is the
//! kernel's, except the carveouts at its top: the framebuffer, the panic log
//! and the manifests (docs/boot-process.md, "The memory layout").
//!
//! The boot arguments' video fields give the kernel's console the display a
//! graphics driver module set up, if there is one, and otherwise that
//! framebuffer in RAM, which nothing shows. Its carveout stays either way.

use crate::adt::{self, Node};
use crate::bootargs::{self, BootArgs, Video};
use crate::config::{self, Config};
use crate::counter;
use crate::graphics::Framebuffer;
use crate::img4::{self, Payload};
use crate::kext;
use crate::macho::{self, Header};
use crate::pac;
use crate::sha384::Sha384;
use crate::tree::{self, Machine, Objects, PlacedKext, Placement};
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

const PAGE: u64 = 0x4000;
/// The size of the blocks the kernel maps itself with.
const BLOCK: u64 = 32 << 20;

/// Checks that RAM starts on a 32 MiB boundary. The layout puts the kernel
/// collection, and the trust caches right below it, in RAM's first 32 MiB,
/// so that they share one of the 32 MiB blocks the kernel maps itself in:
/// 26.6.2 and later map nothing below the collection's block early on.
fn check_ram_base(m: &Machine) -> Result<(), Error> {
    if m.ram_base.is_multiple_of(BLOCK) {
        Ok(())
    } else {
        Err(Error::RamBase(m.ram_base))
    }
}

/// Rounds `n` up to a whole number of 16 KiB pages, or `None` on overflow.
fn page_up(n: u64) -> Option<u64> {
    n.checked_next_multiple_of(PAGE)
}

/// The RAM the boot writes, which the firmware gives.
pub trait Memory {
    /// The bytes at `[pa, pa + len)`, or `None` if they aren't RAM the boot
    /// may write.
    fn bytes(&mut self, pa: u64, len: usize) -> Option<&mut [u8]>;
}

/// The files the boot reads, whole, as the guest's disks hold them.
pub struct Files<'a> {
    /// The UUID of the install's volume group, which names its directories
    /// in both Preboot volumes.
    pub volume_group: &'a str,
    /// The name of the boot directory, as `/<volume_group>/boot/active`
    /// gives it.
    pub boot_dir: &'a str,
    /// `System/Library/Caches/apticket.der`
    pub manifest: &'a [u8],
    /// `System/Library/Caches/com.apple.kernelcaches/kernelcache`
    pub kernel: &'a [u8],
    /// `usr/standalone/firmware/devicetree.img4`
    pub device_tree: &'a [u8],
    /// `usr/standalone/firmware/root_hash.img4`
    pub root_hash: &'a [u8],
    /// `usr/standalone/firmware/base_system_root_hash.img4`
    pub base_root_hash: &'a [u8],
    /// `usr/standalone/firmware/FUD/StaticTrustCache.img4`
    pub static_trust_cache: &'a [u8],
    /// `usr/standalone/firmware/FUD/BaseSystemTrustCache.img4`
    pub base_trust_cache: &'a [u8],
    /// The LocalPolicy, from the system container's Preboot.
    pub policy: &'a [u8],
    /// `SFR/current/apticket.der`, from the system container's Preboot.
    pub sfr_manifest: &'a [u8],
    /// The aux drive's NVRAM region.
    pub nvram_region: &'a [u8],
}

/// What can go wrong while preparing the boot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// A named IMG4 image could not be parsed or unpacked.
    Image(&'static str, img4::Error),
    /// The device tree template could not be parsed.
    Tree(adt::Error),
    /// Filling the device tree failed.
    Populate(tree::Error),
    /// The kernel collection's Mach-O header could not be parsed.
    Kernel(macho::Error),
    /// The image's IMG4 carries no manifest where one is needed.
    NoManifest(&'static str),
    /// The device tree template names no NVRAM region on the aux disk; the
    /// string says what it lacks. [`crate::files`] gives it after
    /// `no NVRAM region: `.
    NoNvramRegion(&'static str),
    /// The guest's NVRAM region has no current bank.
    Nvram(crate::nvram::Error),
    /// The layout doesn't fit; the string says what runs into what.
    NoRoom(String),
    /// RAM the boot may write doesn't hold this, where the layout puts it.
    NoMemory(&'static str),
    /// The Auxiliary KC's prelink info, as [`crate::auxkc`] sized it, has no
    /// room for the placed kexts' entries.
    NoPrelinkRoom,
    /// The Boot KC's prelink info has no room for the early kexts' entries.
    NoEarlyRoom,
    /// A patch names an entry the kernel collection doesn't have.
    NoEntry(String),
    /// A segment the PAC nop pass or a patch reads is not all within the
    /// kernel collection's unpacked bytes: the identifier of the entry it
    /// belongs to, or `None` for one of the collection's own segments, and
    /// the segment's name.
    SegmentOutside(Option<String>, String),
    /// A patch with an `Expect` replaced a number of matches other than the
    /// number it requires: the entry's identifier, the number required, and
    /// the number replaced.
    PatchExpect {
        /// The patch's `Identifier`.
        id: String,
        /// Its `Expect`: the number of matches it must replace.
        expect: u64,
        /// The number of matches it did replace.
        done: u64,
    },
    /// A redirect can't be made; the string says which and why.
    Redirect(String),
    /// A kext the configuration names can't be placed: its bundle
    /// identifier, and why.
    Kext(String, KextError),
    /// The AuxKC's load commands, a fileset entry for each kext among them,
    /// don't fit in its header page.
    NoHeaderRoom,
    /// Building the Auxiliary KC failed for no one kext; the string says how.
    Place(&'static str),
    /// The prelink info has no `_PrelinkInfoDictionary` array to add to.
    NoPrelinkArray,
    /// An address or size computation overflowed or underflowed, from a
    /// malformed kernel collection or a RAM layout that doesn't fit. The
    /// string names the computation.
    Overflow(&'static str),
    /// Reading a donor vtable's PAC discriminators for the handover failed.
    Vtdisc(crate::vtdisc::Error),
    /// RAM starts at this address, which is not on a 32 MiB boundary.
    RamBase(u64),
    /// The page of the kernel's entry point, at this link address, doesn't
    /// start with the reset vector Ambrosia knows.
    ResetVector(u64),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Image(name, e) => write!(f, "{name}: {e}"),
            Error::Tree(e) => write!(f, "the device tree template doesn't parse: {e}"),
            Error::Populate(e) => write!(f, "{e}"),
            Error::Kernel(e) => write!(f, "the kernel collection can't be read: {e}"),
            Error::NoManifest(name) => write!(f, "{name} carries no manifest"),
            Error::NoNvramRegion(what) => f.write_str(what),
            Error::Nvram(e) => write!(f, "{e}"),
            Error::NoRoom(what) => write!(f, "the layout doesn't fit: {what}"),
            Error::NoMemory(what) => write!(
                f,
                "RAM the boot may write doesn't hold {what} where the layout puts it"
            ),
            Error::NoEarlyRoom => {
                f.write_str("the Boot KC's prelink info has no room for the early kexts' entries")
            }
            Error::NoPrelinkRoom => {
                f.write_str("the Auxiliary KC's prelink info has no room for the kexts' entries")
            }
            Error::NoEntry(id) => write!(
                f,
                "Kernel.Patch names {id}, which is not an entry of the kernel collection"
            ),
            Error::SegmentOutside(None, segment) => write!(
                f,
                "the kernel collection's segment {segment} is not within its unpacked bytes"
            ),
            Error::SegmentOutside(Some(id), segment) => write!(
                f,
                "the kernel collection's entry {id} has a segment {segment} that is not \
                 within the collection's unpacked bytes"
            ),
            Error::PatchExpect { id, expect, done } => write!(
                f,
                "Kernel.Patch for {id} replaced {done} matches, not the {expect} it requires"
            ),
            Error::Kext(id, e) => write!(f, "kext {id}: {e}"),
            Error::NoHeaderRoom => f.write_str(
                "the Auxiliary KC's load commands, a fileset entry for each kext among them, \
                 don't fit in its 16 KiB header",
            ),
            Error::Place(what) => write!(f, "can't build the Auxiliary KC: {what}"),
            Error::Redirect(what) => write!(f, "Kernel.Redirect {what}"),
            Error::NoPrelinkArray => f.write_str(
                "the prelink info has no _PrelinkInfoDictionary array to add the kexts to",
            ),
            Error::Overflow(what) => write!(f, "an address or size is out of range: {what}"),
            Error::Vtdisc(e) => write!(f, "{e}"),
            Error::RamBase(at) => write!(
                f,
                "RAM starts at {at:#x}, which is not on a 32 MiB boundary, so its first 32 MiB \
                 are not one of the blocks the kernel maps itself in"
            ),
            Error::ResetVector(entry) => write!(
                f,
                "the page of the kernel's entry point, {entry:#x}, doesn't start with the \
                 reset vector that sets the other CPUs' pointer authentication keys"
            ),
        }
    }
}

/// Why a kext can't be placed in the Auxiliary KC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KextError {
    /// Its executable is not one Ambrosia reads.
    Exe(kext::Error),
    /// It imports a symbol, named here, that neither the kernel collection
    /// nor the other placed kexts define.
    NoSymbol(String),
    /// It has a segment with contents, named here, that the Auxiliary KC
    /// doesn't hold.
    Segment(String),
    /// Its layout, fixups or Info.plist can't be placed; the string says how.
    Place(&'static str),
}

impl fmt::Display for KextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KextError::Exe(e) => write!(f, "{e}"),
            KextError::NoSymbol(name) => write!(
                f,
                "it imports {name}, which neither the kernel collection nor the other kexts \
                 define"
            ),
            KextError::Segment(name) => write!(
                f,
                "it has a segment named {name}; Ambrosia places only __TEXT, __TEXT_EXEC, \
                 __DATA_CONST, __OBJC_CONST and __DATA"
            ),
            KextError::Place(what) => f.write_str(what),
        }
    }
}

/// Where the kernel starts, and what the firmware must clean to the point
/// of coherency before it turns its caches off.
#[derive(Debug, Clone, Copy)]
pub struct Handoff {
    /// The physical address of the kernel's entry point, where the firmware
    /// jumps once the collection is placed and its memory clean.
    pub entry: u64,
    /// The physical address of the boot arguments page.
    pub boot_args: u64,
    /// The `(start, len)` physical ranges the firmware must clean to the
    /// point of coherency before it turns its caches off: the kernel's
    /// static memory, and the carveouts at the top of RAM.
    pub written: [(u64, u64); 2],
}

/// The framebuffer iBoot carves out of RAM: 640 by 1136 at 32 bits, drawn at
/// twice its size. Bits 16 to 23 of the depth hold the scale less 1.
const FB_WIDTH: u64 = 640;
const FB_HEIGHT: u64 = 1136;
const FB_DEPTH: u64 = 32 | (1 << 16);

/// The boot arguments' video fields: the display a graphics driver module
/// set up, at depth 32 and its scale, or else iBoot's framebuffer at `vram_at`.
fn video(display: Option<&Framebuffer>, vram_at: u64) -> Video {
    match display {
        Some(fb) => Video {
            base: fb.base,
            display: 1,
            row_bytes: u64::from(fb.stride),
            width: u64::from(fb.width),
            height: u64::from(fb.height),
            depth: 32 | (u64::from(fb.scale() - 1) << 16),
        },
        None => Video {
            base: vram_at,
            display: 1,
            row_bytes: FB_WIDTH * 4,
            width: FB_WIDTH,
            height: FB_HEIGHT,
            depth: FB_DEPTH,
        },
    }
}

/// The bytes of segment `s` in `kc`, the collection unpacked with its lowest
/// address `lo` at its start. A segment not all within `kc` is an error that
/// names it and `entry`, the entry it belongs to, if any. A segment of no
/// bytes has none outside, wherever its address is.
fn segment_bytes<'k>(
    kc: &'k mut [u8],
    lo: u64,
    s: &macho::Segment,
    entry: Option<&str>,
) -> Result<&'k mut [u8], Error> {
    if s.vmsize == 0 {
        return Ok(&mut []);
    }
    let at = s.vmaddr.checked_sub(lo).map(usize::try_from);
    let len = usize::try_from(s.vmsize);
    match (at, len) {
        (Some(Ok(at)), Ok(len)) => at.checked_add(len).and_then(|end| kc.get_mut(at..end)),
        _ => None,
    }
    .ok_or_else(|| Error::SegmentOutside(entry.map(String::from), s.name.clone()))
}

fn payload<'a>(name: &'static str, file: &'a [u8]) -> Result<Payload<'a>, Error> {
    img4::parse(file).map_err(|e| Error::Image(name, e))
}

fn unpack(name: &'static str, file: &[u8]) -> Result<Vec<u8>, Error> {
    payload(name, file)?
        .unpack()
        .map_err(|e| Error::Image(name, e))
}

/// Writes `data`, which errors name `what`, to RAM at `pa`.
fn write(mem: &mut impl Memory, pa: u64, data: &[u8], what: &'static str) -> Result<(), Error> {
    mem.bytes(pa, data.len())
        .ok_or(Error::NoMemory(what))?
        .copy_from_slice(data);
    Ok(())
}

/// The boot's entropy: the VM's random value and a timer reading, hashed.
/// The VMM draws the random value once per VM process, so the timer is what
/// tells boots of one process apart.
pub fn seed(rnd: u32, timer: u64) -> [u8; 48] {
    let mut h = Sha384::new();
    h.update(b"Ambrosia boot seed");
    h.update(&rnd.to_le_bytes());
    h.update(&timer.to_le_bytes());
    h.finalize()
}

/// The pointer authentication keys the kernel and every process run on,
/// from the boot's seed: the five 128-bit keys, IA, IB, DA, DB and GA, each
/// as its low then its high half. XNU on vmapple never sets the keys
/// (docs/boot-process.md, "The pointer authentication keys"), so these are
/// the guest's for its life.
pub fn pac_keys(seed: &[u8; 48]) -> [u64; 10] {
    let mut bytes = [0u8; 96];
    for (i, half) in bytes.as_chunks_mut::<48>().0.iter_mut().enumerate() {
        let mut h = Sha384::new();
        h.update(b"Ambrosia PAC keys");
        h.update(seed);
        h.update(&[i as u8]);
        half.copy_from_slice(&h.finalize());
    }
    let mut keys = [0u64; 10];
    for (k, b) in keys.iter_mut().zip(bytes.as_chunks::<8>().0) {
        *k = u64::from_le_bytes(*b);
    }
    keys
}

/// NVRAM's banks: two, as `/chosen/nvram-bank-count` gives them.
const NVRAM_BANKS: usize = 2;

/// The variable macOS's avp-rtc driver keeps its clock's offset to calendar
/// time in, in microseconds as `0x%llx`, in NVRAM's `common` partition. It
/// stores 1 for an offset of 0, which timed would take for a reset clock.
const RTC_OFFSET: &[u8] = b"com.apple.System.rtc-offset";

/// Where the aux drive keeps NVRAM, in bytes from its start: the template's
/// `/product/util` `regions` table lists the aux drive's regions as (id,
/// offset, size) triples of 32 bits, and NVRAM is region 2.
pub fn nvram_location(device_tree: &[u8]) -> Result<(u64, u64), Error> {
    let template = unpack("devicetree", device_tree)?;
    let (dt, _) = Node::parse(&template).map_err(Error::Tree)?;
    let regions = dt
        .find("product/util")
        .and_then(|n| n.get("regions"))
        .ok_or(Error::NoNvramRegion(
            "the device tree template has no /product/util regions",
        ))?;
    regions
        .as_chunks::<12>()
        .0
        .iter()
        .map(|t| {
            let w = |i: usize| u64::from(u32::from_le_bytes(t[i..i + 4].try_into().unwrap()));
            (w(0), w(4), w(8))
        })
        .find(|&(id, _, _)| id == 2)
        .map(|(_, off, size)| (off, size))
        .ok_or(Error::NoNvramRegion(
            "the device tree template's /product/util regions list no region 2",
        ))
}

/// The serialized trust caches the kernel reads from the memory map's
/// `TrustCache`: a count, each module's offset, then the modules.
fn trust_caches(modules: &[&[u8]]) -> Vec<u8> {
    let header = 4 + 4 * modules.len();
    let mut v = Vec::with_capacity(header + modules.iter().map(|m| m.len()).sum::<usize>());
    v.extend((modules.len() as u32).to_le_bytes());
    let mut at = header;
    for m in modules {
        v.extend((at as u32).to_le_bytes());
        at += m.len();
    }
    for m in modules {
        v.extend_from_slice(m);
    }
    v
}

/// The carveouts at the top of RAM, from the top down: the boot manifest,
/// the LocalPolicy's and the SFR manifest, each 64-byte aligned, in one
/// region; the panic log; then the framebuffer, where the kernel's memory
/// ends.
struct Carveouts {
    /// The manifests' region, `(address, size)`.
    manifests: (u64, u64),
    /// The panic log's address; it is [`tree::PRAM_SIZE`] long.
    pram: u64,
    /// The framebuffer carveout, `(address, size)`.
    vram: (u64, u64),
}

impl Carveouts {
    /// The carveouts below `ram_end` for `manifests`.
    fn new(ram_end: u64, manifests: &[&[u8]; 3]) -> Result<Carveouts, Error> {
        let manifests_len = page_up(manifests.iter().map(|x| x.len() as u64 + 64).sum())
            .ok_or(Error::Overflow("manifests region"))?;
        let manifests_at = ram_end
            .checked_sub(manifests_len)
            .ok_or(Error::Overflow("manifests region below RAM end"))?;
        let pram = manifests_at
            .checked_sub(tree::PRAM_SIZE)
            .ok_or(Error::Overflow("panic log below the manifests"))?;
        let fb_len = page_up(FB_WIDTH * 4 * FB_HEIGHT).ok_or(Error::Overflow("framebuffer"))?;
        let vram_at = pram
            .checked_sub(fb_len)
            .ok_or(Error::Overflow("framebuffer below the panic log"))?;
        Ok(Carveouts {
            manifests: (manifests_at, manifests_len),
            pram,
            vram: (vram_at, fb_len),
        })
    }

    /// Writes `manifests`, 64-byte aligned in their region, and gives where
    /// each one went.
    fn write_manifests(
        &self,
        mem: &mut impl Memory,
        manifests: &[&[u8]; 3],
    ) -> Result<[(u64, u64); 3], Error> {
        let mut man_at = self.manifests.0;
        let mut ranges = [(0, 0); 3];
        for (i, man) in manifests.iter().enumerate() {
            write(mem, man_at, man, "the manifests")?;
            ranges[i] = (man_at, man.len() as u64);
            man_at = (man_at + man.len() as u64).next_multiple_of(64);
        }
        Ok(ranges)
    }
}

/// The 64-bit value at byte `at` of the boot's seed.
fn random(seed: &[u8; 48], at: usize) -> u64 {
    u64::from_le_bytes(seed[at..at + 8].try_into().unwrap())
}

/// The kernel collection, placed, unpacked and slid.
struct Collection {
    /// Where RAM, and the kernel's memory, starts: `physBase`.
    phys_base: u64,
    /// The collection's physical address.
    at: u64,
    /// Its size, as its image gives it.
    size: u64,
    /// Its lowest address, as it is linked.
    lo: u64,
    /// Where its pages end: the SEPFW page's address.
    end: u64,
    /// The KASLR slide.
    slide: u64,
    /// Its slid virtual address.
    virt: u64,
    /// `virtBase`, the virtual address of `phys_base`.
    virt_base: u64,
}

/// Where the kernel collection of `size` bytes goes: a random page in RAM's
/// first 32 MiB, a block since RAM starts on one, with `below` bytes under it
/// in the block for what rides there. It must end below `limit`, which is
/// checked now because the collection is unpacked first. `too_much_below`
/// says what takes the room when `below` leaves none. Gives the collection's
/// address and the end of its pages.
fn place_collection(
    phys_base: u64,
    below: u64,
    size: u64,
    limit: u64,
    seed: &[u8; 48],
    too_much_below: impl FnOnce() -> String,
) -> Result<(u64, u64), Error> {
    if below >= BLOCK {
        return Err(Error::NoRoom(too_much_below()));
    }
    let at = phys_base + below + random(seed, 32) % ((BLOCK - below) / PAGE) * PAGE;
    let end = at
        .checked_add(page_up(size).ok_or(Error::Overflow("kernel collection size"))?)
        .ok_or(Error::Overflow("kernel collection end"))?;
    if end > limit {
        return Err(Error::NoRoom(alloc::format!(
            "the kernel collection ends at {end:#x}, past {limit:#x}, where the kernel's \
             static memory must end"
        )));
    }
    Ok((at, end))
}

/// Unpacks the kernel collection `image`, which errors name `name`, to `at`
/// as `place_collection` placed it, reads its header and logs it as `label`,
/// and gives the collection with the KASLR slide: one from 32 MiB to 512 MiB,
/// of 16 KiB pages, that puts its virtual address where its physical one is
/// in its 32 MiB block. Gives the collection's bytes too, for the passes over
/// them.
#[allow(clippy::too_many_arguments)]
fn unpack_collection<'m>(
    mem: &'m mut impl Memory,
    phys_base: u64,
    (at, end): (u64, u64),
    image: &Payload<'_>,
    name: &'static str,
    label: &str,
    seed: &[u8; 48],
    log: &mut dyn FnMut(fmt::Arguments<'_>),
) -> Result<(Collection, Header, &'m mut [u8]), Error> {
    let size = image.size.ok_or(Error::Image(name, img4::Error::BadSize))? as u64;
    let kc = mem
        .bytes(at, size as usize)
        .ok_or(Error::NoMemory("the kernel collection"))?;
    image.unpack_into(kc).map_err(|e| Error::Image(name, e))?;
    let h = Header::parse(kc).map_err(Error::Kernel)?;
    let (lo, _) = h.vm_range();
    log(format_args!(
        "{label}: {} entries, {:#x} bytes at {:#x}",
        h.entries.len(),
        size,
        at
    ));
    let slide = at.wrapping_sub(lo) % BLOCK + (1 + random(seed, 40) % 15) * BLOCK;
    let virt = lo + slide;
    let c = Collection {
        phys_base,
        at,
        size,
        lo,
        end,
        slide,
        virt,
        virt_base: virt - (at - phys_base),
    };
    Ok((c, h, kc))
}

/// Lets the kernel run on the keys the firmware set, where the hypervisor
/// doesn't keep the guest's: `pac_pass`, then `reset_keys`. Where it does, the
/// kernel's calls succeed on every CPU, and its code stays as it is.
fn kernel_keys(
    kc: &mut [u8],
    c: &Collection,
    h: &Header,
    m: &Machine,
    seed: &[u8; 48],
    log: &mut dyn FnMut(fmt::Arguments<'_>),
) -> Result<(), Error> {
    if m.hypervisor_keys {
        log(format_args!(
            "the hypervisor keeps the PAC keys: the kernel's calls for them stay as they are"
        ));
        return Ok(());
    }
    pac_pass(kc, c, h, log)?;
    reset_keys(kc, c, h, &pac_keys(seed), log)
}

/// Makes the kernel count at a Mac's 24 MHz where the machine's counter runs
/// faster ([`counter`]), and logs what changed. Returns the rate the
/// kernel is to be told: 24 MHz, or the counter's own where the kernel's code
/// isn't as expected and stays as it is.
fn counter_rate(
    kc: &mut [u8],
    c: &Collection,
    h: &Header,
    m: &Machine,
    log: &mut dyn FnMut(fmt::Arguments<'_>),
) -> Result<u32, Error> {
    let hz = m.timebase_hz;
    if hz <= counter::MAC_HZ {
        return Ok(hz);
    }
    // Only the kernel itself reads the counter, and its code's own spare room
    // is mapped for as long as it runs, which not all of the collection's is.
    let id = "com.apple.kernel";
    let e = h
        .entries
        .iter()
        .find(|e| e.id == id)
        .ok_or_else(|| Error::NoEntry(id.into()))?;
    let at = (e.vmaddr.checked_sub(c.lo)).ok_or(Error::Kernel(macho::Error::Truncated))?;
    let kernel =
        Header::parse_member(kc.get(at as usize..).unwrap_or(&[])).map_err(Error::Kernel)?;
    let code = match kernel.segment("__TEXT_EXEC") {
        Some(s) => segment_bytes(kc, c.lo, s, Some(id))?,
        None => &mut [],
    };
    Ok(match counter::scale(code, hz) {
        Ok(done) => {
            log(format_args!(
                "the counter runs at {hz} Hz: the kernel's {} reads of it and {} settings of its \
                 timer now count at 24 MHz",
                done.reads, done.timers
            ));
            counter::MAC_HZ
        }
        Err(e) => {
            log(format_args!(
                "the counter runs at {hz} Hz, and macOS expects 24 MHz: the kernel can't be made \
                 to count so, as {e}"
            ));
            hz
        }
    })
}

/// Makes the PAC spins in the collection's executable segments `nop`s, and
/// logs how many.
fn pac_pass(
    kc: &mut [u8],
    c: &Collection,
    h: &Header,
    log: &mut dyn FnMut(fmt::Arguments<'_>),
) -> Result<(), Error> {
    let mut spins = 0;
    for s in h.segments.iter().filter(|s| s.initprot & 4 != 0) {
        spins += pac::skip_spins(segment_bytes(kc, c.lo, s, None)?);
    }
    log(format_args!("{spins} PAC spins made nops"));
    Ok(())
}

/// Makes every CPU the kernel starts set the keys `keys` first, at the
/// kernel's reset vector, and logs the vector's physical address. The kernel
/// gives PSCI that address for each other CPU, and a CPU started without the
/// boot CPU's keys faults on the first pointer the boot CPU signed.
fn reset_keys(
    kc: &mut [u8],
    c: &Collection,
    h: &Header,
    keys: &[u64; 10],
    log: &mut dyn FnMut(fmt::Arguments<'_>),
) -> Result<(), Error> {
    let entry = h.entry.ok_or(Error::Kernel(macho::Error::NoEntry))?;
    let at = (entry & !(pac::RESET_PAGE as u64 - 1))
        .checked_sub(c.lo)
        .ok_or(Error::ResetVector(entry))?;
    let set = usize::try_from(at)
        .ok()
        .and_then(|at| kc.get_mut(at..at.checked_add(pac::RESET_PAGE)?))
        .is_some_and(|page| pac::set_keys_at_reset(page, keys));
    if !set {
        return Err(Error::ResetVector(entry));
    }
    log(format_args!(
        "PAC keys set at the reset vector, {:#x}",
        c.at + at
    ));
    Ok(())
}

/// The collection's entry and its parts, as the memory map gives them:
/// read-only from its start up to the first writable segment, writable up to
/// `__LINKEDIT`, then `__LINKEDIT`.
struct Parts {
    /// The entry point, at its link address.
    entry: u64,
    /// The entry point's physical address.
    entry_pa: u64,
    /// The read-only part, `(address, size)`.
    ro: (u64, u64),
    /// The writable part.
    rw: (u64, u64),
    /// `__LINKEDIT`.
    le: (u64, u64),
}

impl Parts {
    fn new(c: &Collection, h: &Header) -> Result<Parts, Error> {
        let entry = h.entry.ok_or(Error::Kernel(macho::Error::NoEntry))?;
        let entry_pa =
            c.at.checked_add(
                entry
                    .checked_sub(c.lo)
                    .ok_or(Error::Overflow("entry below the collection"))?,
            )
            .ok_or(Error::Overflow("entry above RAM"))?;
        let first_rw = h
            .segments
            .iter()
            .filter(|s| s.initprot & 2 != 0)
            .map(|s| s.vmaddr)
            .min()
            .unwrap_or(c.lo);
        let le = h
            .segment("__LINKEDIT")
            .map(|s| (s.vmaddr, s.vmsize))
            .unwrap_or((c.lo.saturating_add(c.size), 0));
        let pa = |va: u64| {
            c.at.checked_add(
                va.checked_sub(c.lo)
                    .ok_or(Error::Overflow("address below the collection"))?,
            )
            .ok_or(Error::Overflow("address above RAM"))
        };
        let rw_size =
            le.0.checked_sub(first_rw)
                .ok_or(Error::Overflow("__LINKEDIT below the writable segments"))?;
        Ok(Parts {
            entry,
            entry_pa,
            ro: (c.at, first_rw - c.lo),
            rw: (pa(first_rw)?, rw_size),
            le: (pa(le.0)?, le.1),
        })
    }
}

/// The size, in whole pages, of the device tree `dt` as `fill` fills it,
/// which the real fill must fit: the boot arguments follow the tree.
fn measure_tree(
    dt: &Node,
    fill: impl FnOnce(&mut Node) -> Result<(), Error>,
) -> Result<u64, Error> {
    let mut sized = dt.clone();
    fill(&mut sized)?;
    page_up(sized.size() as u64).ok_or(Error::Overflow("device tree"))
}

/// The placement both boots fill the device tree from: the collection's
/// parts, the carveouts, and where the tree, the trust caches, the boot
/// arguments and the SEPFW page went. A boot with an Auxiliary KC or a
/// ramdisk sets where it went.
fn placement(
    c: &Collection,
    parts: &Parts,
    carve: &Carveouts,
    manifests: [(u64, u64); 3],
    tree: (u64, u64),
    trust_cache: (u64, u64),
    args_at: u64,
) -> Placement {
    Placement {
        device_tree: tree,
        trust_cache,
        boot_args: (args_at, PAGE),
        sepfw: (c.end, 0x2000),
        kc_ro: parts.ro,
        kc_rw: parts.rw,
        kc_le: parts.le,
        kc_entry: parts.entry + c.slide,
        kc_virt: c.virt,
        manifest: manifests[0],
        policy: manifests[1],
        sfr_manifest: manifests[2],
        manifests_region: carve.manifests,
        pram: (carve.pram, tree::PRAM_SIZE),
        vram: carve.vram,
        kernel_memory: (c.phys_base, carve.vram.0 - c.phys_base),
        aux_kc: (0, 0),
        ramdisk: (0, 0),
        timebase_hz: 0,
    }
}

/// Writes the filled device tree `dt` where `at` puts it, then the trust
/// caches `tc`, which errors name `tc_name`, and zeroes the SEPFW page, the
/// framebuffer carveout and the panic log.
fn write_tree_and_fills(
    mem: &mut impl Memory,
    dt: &Node,
    at: &Placement,
    tc: &[u8],
    tc_name: &'static str,
) -> Result<(), Error> {
    let (dt_at, dt_len) = at.device_tree;
    let dt_bytes = dt.serialize();
    let dt_mem = mem
        .bytes(dt_at, dt_len as usize)
        .ok_or(Error::NoMemory("the device tree"))?;
    dt_mem.fill(0);
    dt_mem
        .get_mut(..dt_bytes.len())
        .ok_or(Error::Overflow("device tree larger than measured"))?
        .copy_from_slice(&dt_bytes);

    let tc_mem = mem
        .bytes(at.trust_cache.0, at.trust_cache.1 as usize)
        .ok_or(Error::NoMemory(tc_name))?;
    tc_mem.fill(0);
    tc_mem[..tc.len()].copy_from_slice(tc);
    mem.bytes(at.sepfw.0, PAGE as usize)
        .ok_or(Error::NoMemory("the SEPFW page"))?
        .fill(0);
    mem.bytes(at.vram.0, at.vram.1 as usize)
        .ok_or(Error::NoMemory("the framebuffer carveout"))?
        .fill(0);
    mem.bytes(at.pram.0, at.pram.1 as usize)
        .ok_or(Error::NoMemory("the panic log"))?
        .fill(0);
    Ok(())
}

/// Writes the boot arguments, with the kernel's command line, to their page,
/// where `at` puts them, and logs the layout they give. Their memory ends at
/// the framebuffer carveout, and the kernel's static memory at `top`.
fn write_boot_args(
    mem: &mut impl Memory,
    m: &Machine,
    c: &Collection,
    at: &Placement,
    top: u64,
    command_line: &str,
    log: &mut dyn FnMut(fmt::Arguments<'_>),
) -> Result<(), Error> {
    let (phys_base, virt_base) = (c.phys_base, c.virt_base);
    let args = BootArgs {
        virt_base,
        phys_base,
        mem_size: at.vram.0 - phys_base,
        top_of_kernel_data: top,
        video: video(m.display.as_ref(), at.vram.0),
        machine_type: 0,
        device_tree: virt_base + (at.device_tree.0 - phys_base),
        device_tree_length: at.device_tree.1 as u32,
        // All of RAM, the value /chosen/dram-size has (`populate` in
        // tree.rs), which the kernel checks it against.
        mem_size_actual: m.ram_size,
    };
    let args_mem = mem
        .bytes(at.boot_args.0, PAGE as usize)
        .ok_or(Error::NoMemory("the boot arguments"))?;
    args_mem.fill(0);
    args.write(
        command_line,
        (&mut args_mem[..bootargs::SIZE]).try_into().unwrap(),
    );
    log(format_args!(
        "physBase {phys_base:#x} virtBase {virt_base:#x} top {top:#x} memSize {:#x} slide {:#x}",
        args.mem_size, c.slide
    ));
    Ok(())
}

/// Places everything for the kernel, below `limit`, and gives the handoff.
/// `config` gives the kernel's command line, the kexts to place and the
/// patches to apply. `seed` is the entropy the kernel's random seed and the
/// KASLR slide come from. `log` takes progress lines for the boot log.
pub fn prepare(
    m: &Machine,
    f: &Files<'_>,
    config: &Config<'_>,
    mem: &mut impl Memory,
    limit: u64,
    seed: &[u8; 48],
    log: &mut dyn FnMut(fmt::Arguments<'_>),
) -> Result<Handoff, Error> {
    check_ram_base(m)?;
    let ram_end = m.ram_base + m.ram_size;

    let template = unpack("devicetree", f.device_tree)?;
    let (mut dt, _) = Node::parse(&template).map_err(Error::Tree)?;
    let root_hash = unpack("root_hash", f.root_hash)?;
    let base_root_hash = unpack("base_system_root_hash", f.base_root_hash)?;
    let tc = trust_caches(&[
        &unpack("StaticTrustCache", f.static_trust_cache)?,
        &unpack("BaseSystemTrustCache", f.base_trust_cache)?,
    ]);
    let policy = img4::parse_img4(f.policy)
        .map_err(|e| Error::Image("LocalPolicy", e))?
        .manifest
        .ok_or(Error::NoManifest("LocalPolicy"))?;

    let banks = NVRAM_BANKS;
    let nvram = crate::nvram::current(f.nvram_region, banks).map_err(Error::Nvram)?;
    log(format_args!(
        "NVRAM bank {} of {banks}, generation {}",
        nvram.index, nvram.generation
    ));
    // macOS keeps the offset from avp-rtc's counter to calendar time in
    // NVRAM, from the first time the guest sets its clock. Until then the
    // offset is zero, and timed takes the clock for reset and sets it back
    // to the last write to the guest's disk. The machine's counter counts
    // calendar time, so a guest without an offset gets the one its driver
    // stores for zero.
    let mut nvram_data = nvram.data.to_vec();
    if m.avp_rtc
        && dt.find("arm-io/avp-rtc").is_some()
        && crate::nvram::add_if_absent(&mut nvram_data, RTC_OFFSET, b"0x1")
    {
        log(format_args!("NVRAM has no RTC offset: set it to zero"));
    }

    let kernel = payload("kernelcache", f.kernel)?;
    let kc_size = kernel
        .size
        .ok_or(Error::Image("kernelcache", img4::Error::BadSize))? as u64;

    // The carveouts at the top of RAM: the manifests, the panic log, then
    // the framebuffer. The kernel's memory ends below them.
    let manifests = [f.manifest, policy, f.sfr_manifest];
    let carve = Carveouts::new(ram_end, &manifests)?;

    let objects = Objects {
        volume_group: f.volume_group,
        boot_dir: f.boot_dir,
        manifest: f.manifest,
        policy,
        sfr_manifest: f.sfr_manifest,
        root_hash: &root_hash,
        base_root_hash: &base_root_hash,
        nvram: &nvram_data,
        nvram_bank: nvram.index,
        nvram_banks: banks as u32,
        nvram_bank_size: nvram_data.len() as u32,
    };

    // Placeholder entries for the `/chosen/ambrosia` handover's per-kext nodes,
    // for the sizing pass below. The tree's size doesn't depend on the addresses
    // in them, which aren't computed yet.
    let sizing_kexts: Vec<PlacedKext<'_>> = config
        .kexts
        .iter()
        .map(|k| PlacedKext {
            id: &k.id,
            base: 0,
            size: 0,
        })
        .collect();

    // The kernel maps itself in 32 MiB blocks, so its virtual and physical
    // addresses must agree modulo 32 MiB, as iBoot's do. The trust caches go
    // right below the collection, in its block: 26.6.2 and later panic on
    // trust caches above the collection. The device tree goes above it:
    // early on, 14.6.1 maps nothing below the collection, and 26.6.2 nothing
    // below its block. So the collection goes at a random page in RAM's
    // first 32 MiB (a block, since RAM starts on one, as `check_ram_base`
    // made sure) that leaves room for the trust caches, and the slide (below)
    // matches it there.
    let phys_base = m.ram_base;
    // Every configured kext rides in one Auxiliary KC,
    // placed below the Boot KC so its lowest segment lies below the Boot KC's
    // (the two guard panics in arm_vm_init). Reserve page-aligned room for the
    // whole collection in the block below it, under the trust caches.
    let aux_kexts: Vec<crate::auxkc::KextInput<'_>> = config
        .kexts
        .iter()
        .map(|k| crate::auxkc::KextInput {
            id: k.id.as_str(),
            info: k.info,
            exe: k.executable,
            early: k.early,
        })
        .collect();
    let aux_reserve = if aux_kexts.is_empty() {
        0
    } else {
        page_up(crate::auxkc::size(&aux_kexts)?).ok_or(Error::Overflow("AuxKC reserve"))?
    };
    let tc_room = page_up(tc.len() as u64).ok_or(Error::Overflow("trust caches"))?;
    let below = tc_room
        .checked_add(aux_reserve)
        .ok_or(Error::Overflow("reserve below the collection"))?;
    let place = place_collection(phys_base, below, kc_size, limit, seed, || {
        alloc::format!(
            "the trust caches and the Auxiliary KC take {below:#x} bytes, and the kernel \
             collection must start above them in the same 32 MiB block"
        )
    })?;
    let (kc_at, sepfw_at) = place;
    let tc_at = kc_at - tc_room;
    let aux_at = tc_at - aux_reserve;
    let dt_at = sepfw_at + PAGE;

    // The kernel collection, unpacked where it runs, and its slide, computed
    // now because the AuxKC's load address depends on it.
    let (c, h, kc) = unpack_collection(
        mem,
        phys_base,
        place,
        &kernel,
        "kernelcache",
        "kernel collection",
        seed,
        log,
    )?;
    let (lo, slide, virt_base) = (c.lo, c.slide, c.virt_base);

    // The donor vtable PAC discriminators to export (Kernel >
    // ExportVtableDiscriminators), read inline from the Boot KC's chained-fixup
    // words before the kernel consumes them, for the /chosen/ambrosia handover.
    let vtables = if config.export_vtable_disc.is_empty() {
        Vec::new()
    } else {
        let syms = h.all_symbols(kc).map_err(Error::Kernel)?;
        crate::vtdisc::export(kc, &syms, slide, &config.export_vtable_disc)
            .map_err(Error::Vtdisc)?
    };
    if !vtables.is_empty() {
        let slots: usize = vtables.iter().map(|t| t.slots.len()).sum();
        log(format_args!(
            "vtable-disc: {} donor vtable(s), {slots} slot(s) in the handover",
            vtables.len()
        ));
    }
    for name in tree::display_nodes(m) {
        log(format_args!(
            "display node /arm-io/{name}, a display-subsystem"
        ));
    }
    if let Some((displays, named)) = tree::display_shortfall(m) {
        log(format_args!(
            "graphics driver: {displays} displays, but Graphics.DisplayNode names nodes for only {named}"
        ));
    }

    if let Some(flags) = config.csr_active_config {
        log(format_args!("SIP flags {flags:#x}, from CsrActiveConfig"));
    }

    // Measure the device tree, now that the handover's nodes are known, from a
    // copy filled with placeholder addresses: its byte length is what the real
    // fill must fit, and the kernel's boot arguments follow it in memory. The
    // memory map names an AuxKC only when one is placed, so the placeholder
    // has one when the real fill will.
    let fill = |tree: &mut Node, at: &Placement, placed: &[PlacedKext<'_>]| {
        tree::populate(tree, m, &objects, at, placed, &vtables, seed, false)
            .and_then(|()| match config.csr_active_config {
                Some(flags) => tree::set_sip_flags(tree, flags),
                None => Ok(()),
            })
            .map_err(Error::Populate)
    };
    let placeholder = Placement {
        aux_kc: (0, aux_reserve),
        ..Placement::default()
    };
    let dt_len = measure_tree(&dt, |t| fill(t, &placeholder, &sizing_kexts))?;
    let args_at = dt_at + dt_len;
    let top = args_at + PAGE;
    if top > limit || top > carve.vram.0 {
        return Err(Error::NoRoom(alloc::format!(
            "the kernel's static memory, through the boot arguments, ends at {top:#x}, past \
             {:#x}",
            limit.min(carve.vram.0)
        )));
    }

    kernel_keys(kc, &c, &h, m, seed, log)?;
    let timebase_hz = counter_rate(kc, &c, &h, m, log)?;

    // The configuration's patches, each over the segments of the entry it
    // names, but the __LINKEDIT they all share.
    for p in &config.patches {
        let e = h
            .entries
            .iter()
            .find(|e| e.id == p.identifier)
            .ok_or_else(|| Error::NoEntry(p.identifier.clone()))?;
        let at = e
            .vmaddr
            .checked_sub(lo)
            .ok_or(Error::Kernel(macho::Error::Truncated))?;
        let entry =
            Header::parse_member(kc.get(at as usize..).unwrap_or(&[])).map_err(Error::Kernel)?;
        let mut done = 0;
        for s in entry.segments.iter().filter(|s| s.name != "__LINKEDIT") {
            let limit = match p.count {
                0 => 0,
                n if done < n => n - done,
                _ => break,
            };
            let bytes = segment_bytes(kc, lo, s, Some(&p.identifier))?;
            done += config::apply(p, bytes, limit);
        }
        log(format_args!("patch for {}: {done} replaced", p.identifier));
        if let Some(expect) = p.expect
            && done != expect
        {
            return Err(Error::PatchExpect {
                id: p.identifier.clone(),
                expect,
                done,
            });
        }
    }

    // Build the Auxiliary KC for every configured kext, from the Boot KC's
    // identity and symbols: the kexts' binds resolve against the whole
    // collection, the kernel and its kexts both, and the AuxKC's _BootKCID is
    // the Boot KC's LC_UUID. An AuxKC is linked at base zero. The kernel
    // rebases every structural address by the collection's load address, which
    // it takes from phystokv(AuxKC-mach_header): aux_va, the linear-map virtual
    // address of aux_at. So the collection's vmaddrs are offsets from its
    // start, and each kext's own pointers are left as raw kernel-cache chain
    // words for the kernel to rebase and sign as it maps the collection: a
    // rebase targets this collection by its zero-based offset, a bind the Boot
    // KC by the resolved symbol's offset from `lo`. The handover records where
    // each kext landed, and the AuxKC kexts' exports are what redirects jump to.
    let aux_va = aux_at - phys_base + virt_base;
    let mut aux_exports: BTreeMap<String, u64> = BTreeMap::new();
    let (aux_image, placed): (Option<Vec<u8>>, Vec<PlacedKext<'_>>) = if aux_kexts.is_empty() {
        (None, Vec::new())
    } else {
        let boot = Header::parse(kc).map_err(Error::Kernel)?;
        let boot_uuid = boot
            .uuid
            .ok_or(Error::Place("the kernel collection has no LC_UUID"))?;
        let symbols = boot.all_symbols(kc).map_err(Error::Kernel)?;
        // Each kext's slid sub-header address and the span of its segments,
        // for the handover, as the build placed them: the kernel loads the
        // AuxKC at aux_va, so a kext's runtime header is aux_va plus its
        // base-zero sub-header address.
        let built = crate::auxkc::build(&aux_kexts, aux_va, lo, slide, &boot_uuid, &symbols, log)?;
        register_early(kc, lo, &h, &built.early, log)?;
        aux_exports = built.exports;
        log(format_args!(
            "AuxKC placed at phys {aux_at:#x}, virt {aux_va:#x}, {:#x} bytes, {} kext(s)",
            built.image.len(),
            built.kexts.len(),
        ));
        (Some(built.image), built.kexts)
    };
    // The configuration's redirects: each function's first instructions
    // become a jump to a placed kext's function at its runtime address, where
    // the kernel maps the AuxKC in arm_vm_init, long before it starts the kext.
    for r in &config.redirects {
        let to = aux_exports
            .get(&r.to)
            .map(|o| aux_va + o)
            .ok_or_else(|| redirect_error(r, "no placed kext exports the target"))?;
        redirect(kc, lo, &h, r, to)?;
        log(format_args!("redirect {} -> {} at {to:#x}", r.symbol, r.to));
    }
    if let Some(aux) = &aux_image {
        // The collection must fit the room reserved for it from `size`, or it
        // would overrun up into the trust caches and the Boot KC placed just
        // above it. `size` and `build` take the same layout, so this holds;
        // the check keeps a mistake in that from corrupting memory.
        if aux.len() as u64 > aux_reserve {
            return Err(Error::Overflow("AuxKC larger than its reserve"));
        }
        write(mem, aux_at, aux, "the Auxiliary KC")?;
    }

    let parts = Parts::new(&c, &h)?;
    let man_ranges = carve.write_manifests(mem, &manifests)?;
    let at = Placement {
        aux_kc: match &aux_image {
            Some(aux) => (aux_at, aux.len() as u64),
            None => (0, 0),
        },
        timebase_hz,
        ..placement(
            &c,
            &parts,
            &carve,
            man_ranges,
            (dt_at, dt_len),
            (tc_at, tc_room),
            args_at,
        )
    };
    fill(&mut dt, &at, &placed)?;
    write_tree_and_fills(mem, &dt, &at, &tc, "the trust caches")?;
    write_boot_args(mem, m, &c, &at, top, &config.command_line, log)?;

    Ok(Handoff {
        entry: parts.entry_pa,
        boot_args: args_at,
        written: [
            (phys_base, top - phys_base),
            (carve.vram.0, ram_end - carve.vram.0),
        ],
    })
}

/// Places everything for the restore kernel, below `limit`, and gives the
/// handoff. A restore boot has no configuration: no patches and no kexts. It
/// lays the restore objects out as iBEC would and enters the installer's
/// restore kernel, which mounts the ramdisk as `md0` and runs the restore OS,
/// so Apple's `restored` writes the guest's LocalPolicies. `nvram_region` is
/// the guest's NVRAM, read from the aux disk as the installed boot reads it;
/// the restore OS needs it, and clears and rewrites it.
///
/// The layout follows the installed system's, which the restore kernel checks
/// the same way: the trust cache sits right below the collection (the kernel
/// panics on one above it), and the ramdisk follows the boot arguments, below
/// the end of the kernel's data, since the kernel frees the pages above
/// `topOfKernelData`:
///
/// | what | size |
/// |---|---|
/// | trust cache | its own, below the collection |
/// | kernel collection | its span |
/// | SEPFW (empty) | 16 KiB |
/// | device tree | its own |
/// | boot arguments | 16 KiB |
/// | ramdisk | its own |
///
/// `limit` is the bundle's address: the kernel's static memory must end below
/// it, since the restore objects are read from the bundle as they are placed.
pub fn prepare_restore(
    m: &Machine,
    input: &crate::restore::Input<'_>,
    nvram_region: &[u8],
    mem: &mut impl Memory,
    limit: u64,
    seed: &[u8; 48],
    log: &mut dyn FnMut(fmt::Arguments<'_>),
) -> Result<Handoff, Error> {
    check_ram_base(m)?;
    let ram_end = m.ram_base + m.ram_size;
    let phys_base = m.ram_base;

    let template = input
        .device_tree
        .unpack()
        .map_err(|e| Error::Image("restore devicetree", e))?;
    let (mut dt, _) = Node::parse(&template).map_err(Error::Tree)?;
    let policy = img4::parse_img4(input.policy)
        .map_err(|e| Error::Image("restore policy", e))?
        .manifest
        .ok_or(Error::NoManifest("restore policy"))?;
    let tc = trust_caches(&[input
        .trust_cache
        .unpack()
        .map_err(|e| Error::Image("restore trustcache", e))?
        .as_slice()]);

    let kc_size = input
        .kernelcache
        .size
        .ok_or(Error::Image("restore kernelcache", img4::Error::BadSize))? as u64;
    let rd_size = input
        .ramdisk
        .size
        .ok_or(Error::Image("restore ramdisk", img4::Error::BadSize))? as u64;

    // The guest's NVRAM: the current bank from the aux disk, as the installed
    // boot reads it. The restore OS clears and rewrites NVRAM from here. A blank
    // aux has no valid bank; rather than hand the kernel an unparseable one (its
    // NVRAM parser walks the bank's partitions and faults on a zeroed one), the
    // boot stops, as the installed path does. The restore tooling writes a valid
    // bank to the aux before the restore boot.
    let banks = NVRAM_BANKS;
    let nvram = crate::nvram::current(nvram_region, banks).map_err(Error::Nvram)?;
    log(format_args!(
        "restore NVRAM: bank {} of {banks}, generation {}",
        nvram.index, nvram.generation
    ));
    let nvram_data = nvram.data.to_vec();
    let nvram_bank = nvram.index;

    // The restore manifest is the AP ticket; it is also the SFR manifest in a
    // restore boot. The restore boot has no sealed system volume, so its root
    // hashes are empty.
    let objects = Objects {
        volume_group: "",
        boot_dir: "",
        manifest: input.apticket,
        policy,
        sfr_manifest: input.apticket,
        root_hash: &[],
        base_root_hash: &[],
        nvram: &nvram_data,
        nvram_bank,
        nvram_banks: banks as u32,
        nvram_bank_size: nvram_data.len() as u32,
    };

    // The carveouts at the top of RAM: the manifests, the panic log, then the
    // framebuffer. The kernel's memory ends below them.
    let manifests = [input.apticket, policy, input.apticket];
    let carve = Carveouts::new(ram_end, &manifests)?;

    // The trust cache goes right below the collection, in its block, as the
    // installed system's does: the kernel panics on a trust cache above the
    // collection ("TrustCache region is in an unexpected place", arm_vm_init).
    // So the collection goes at a random page in RAM's first 32 MiB that
    // leaves room for the trust cache below it; a restore boot places no
    // Auxiliary KC, so nothing else rides below the collection.
    let tc_room = page_up(tc.len() as u64).ok_or(Error::Overflow("trust cache"))?;
    let place = place_collection(phys_base, tc_room, kc_size, limit, seed, || {
        alloc::format!(
            "the trust cache takes {tc_room:#x} bytes, and the kernel collection must start \
             above it in the same 32 MiB block"
        )
    })?;
    let (kc_at, sepfw_at) = place;
    let tc_at = kc_at - tc_room;
    let (c, h, kc) = unpack_collection(
        mem,
        phys_base,
        place,
        &input.kernelcache,
        "restore kernelcache",
        "restore kernel collection",
        seed,
        log,
    )?;

    // The PAC spins are in the collection's executable segments, and the
    // other CPUs start at its reset vector, as in the installed system's.
    kernel_keys(kc, &c, &h, m, seed, log)?;
    let timebase_hz = counter_rate(kc, &c, &h, m, log)?;
    let parts = Parts::new(&c, &h)?;
    let dt_at = sepfw_at + PAGE;

    // Measure the device tree, filled as it will be, so the trust cache can
    // start exactly where it ends. The memory map names the ramdisk, so the
    // placeholder has a ramdisk for the size to match.
    let fill = |tree: &mut Node, at: &Placement| {
        tree::populate(tree, m, &objects, at, &[], &[], seed, true).map_err(Error::Populate)
    };
    let placeholder = Placement {
        ramdisk: (0, rd_size),
        ..Placement::default()
    };
    let dt_len = measure_tree(&dt, |t| fill(t, &placeholder))?;

    // The boot arguments follow the device tree, then the ramdisk, below the
    // end of the kernel's data, which the kernel frees above.
    let args_at = dt_at + dt_len;
    let rd_at = args_at + PAGE;
    let rd_room = page_up(rd_size).ok_or(Error::Overflow("ramdisk"))?;
    let top = rd_at
        .checked_add(rd_room)
        .ok_or(Error::Overflow("ramdisk end"))?;
    if top > limit || top > carve.vram.0 {
        return Err(Error::NoRoom(alloc::format!(
            "the kernel's static memory, through the ramdisk, ends at {top:#x}, past {:#x}",
            limit.min(carve.vram.0)
        )));
    }

    let man_ranges = carve.write_manifests(mem, &manifests)?;
    let at = Placement {
        ramdisk: (rd_at, rd_room),
        timebase_hz,
        ..placement(
            &c,
            &parts,
            &carve,
            man_ranges,
            (dt_at, dt_len),
            (tc_at, tc_room),
            args_at,
        )
    };
    fill(&mut dt, &at)?;
    write_tree_and_fills(mem, &dt, &at, &tc, "the trust cache")?;

    // The ramdisk, unpacked where the kernel mounts it from.
    let rd_mem = mem
        .bytes(rd_at, rd_size as usize)
        .ok_or(Error::NoMemory("the ramdisk"))?;
    input
        .ramdisk
        .unpack_into(rd_mem)
        .map_err(|e| Error::Image("restore ramdisk", e))?;
    log(format_args!(
        "ramdisk {rd_size:#x} bytes at {rd_at:#x}, trust cache at {tc_at:#x}"
    ));

    write_boot_args(mem, m, &c, &at, top, input.boot_args, log)?;

    Ok(Handoff {
        entry: parts.entry_pa,
        boot_args: args_at,
        written: [
            (phys_base, top - phys_base),
            (carve.vram.0, ram_end - carve.vram.0),
        ],
    })
}

/// The length of the jump a redirect writes: `ldr x16, #8`, `br x16`, then
/// the 8-byte address the `ldr` loads.
const REDIRECT_LEN: u64 = 16;

/// The error for the redirect `r`, which can't be made for the reason `why`.
fn redirect_error(r: &config::Redirect, why: &str) -> Error {
    Error::Redirect(alloc::format!("{} -> {}: {why}", r.symbol, r.to))
}

/// Writes the jump of the redirect `r` to `to` over the first 16 bytes of its
/// function, in the collection `kc`, whose file offsets are its addresses
/// less `lo`. The function is the symbol as the entry `r.identifier` defines
/// it, since another member may define the same name. Its 16 bytes must lie
/// in one of that entry's executable segments, and no other symbol of the
/// entry may start among them: the jump would otherwise overwrite data, or
/// the start of the function that follows a shorter one.
fn redirect(
    kc: &mut [u8],
    lo: u64,
    h: &Header,
    r: &config::Redirect,
    to: u64,
) -> Result<(), Error> {
    let fail = |why: &str| redirect_error(r, why);
    let id = &r.identifier;
    let e = h.entries.iter().find(|e| e.id == *id).ok_or_else(|| {
        fail(&alloc::format!(
            "{id} is not an entry of the kernel collection"
        ))
    })?;
    let header = e
        .vmaddr
        .checked_sub(lo)
        .and_then(|at| usize::try_from(at).ok())
        .and_then(|at| kc.get(at..))
        .ok_or_else(|| {
            fail(&alloc::format!(
                "{id}'s header is not in the kernel collection"
            ))
        })?;
    let member = Header::parse_member(header).map_err(Error::Kernel)?;
    let symbols = e.symbols(kc).map_err(Error::Kernel)?;
    let from = *symbols
        .get(&r.symbol)
        .ok_or_else(|| fail(&alloc::format!("{id} doesn't define the symbol")))?;
    let end = from
        .checked_add(REDIRECT_LEN)
        .ok_or_else(|| fail("the symbol's address is out of range"))?;
    let in_code = member.segments.iter().any(|s| {
        s.initprot & 4 != 0
            && s.vmaddr <= from
            && s.vmaddr.checked_add(s.vmsize).is_some_and(|e| end <= e)
    });
    if !in_code {
        return Err(fail(&alloc::format!(
            "its first 16 bytes are not all in one of {id}'s executable segments"
        )));
    }
    if let Some((name, _)) = symbols.iter().find(|&(_, &v)| from < v && v < end) {
        return Err(fail(&alloc::format!(
            "{name} starts within its first 16 bytes, which the jump takes"
        )));
    }
    let stub = from
        .checked_sub(lo)
        .and_then(|at| usize::try_from(at).ok())
        .and_then(|at| kc.get_mut(at..at.checked_add(REDIRECT_LEN as usize)?))
        .ok_or_else(|| fail("the function is not in the kernel collection"))?;
    stub[0..4].copy_from_slice(&0x5800_0050u32.to_le_bytes()); // ldr x16, #8
    stub[4..8].copy_from_slice(&0xd61f_0200u32.to_le_bytes()); // br x16
    stub[8..16].copy_from_slice(&to.to_le_bytes());
    Ok(())
}

/// Where `needle` first appears in `hay`.
fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// The prelink dict for a placed kext: its Info.plist's own keys, plus the
/// addresses the kernel needs. The Info.plist's `IOKitPersonalities` and
/// `OSBundleLibraries` carry through, so the kernel matches and starts it.
pub(crate) fn prelink_dict(
    info: &[u8],
    load_addr: u64,
    size: u64,
    kmod: u64,
) -> Result<String, KextError> {
    let text =
        core::str::from_utf8(info).map_err(|_| KextError::Place("its Info.plist is not UTF-8"))?;
    let no_dict = || KextError::Place("its Info.plist has no top-level <dict>");
    let open = text.find("<dict>").ok_or_else(no_dict)? + "<dict>".len();
    let close = text
        .rfind("</dict>")
        .filter(|&close| close >= open)
        .ok_or_else(no_dict)?;
    let inner = &text[open..close];
    Ok(alloc::format!(
        "<dict>{inner}\
         <key>_PrelinkExecutableLoadAddr</key><integer>{load}</integer>\
         <key>_PrelinkExecutableSourceAddr</key><integer>{load}</integer>\
         <key>_PrelinkExecutableSize</key><integer>{size}</integer>\
         <key>_PrelinkKmodInfo</key><integer>{kmod}</integer></dict>",
        load = load_addr as i64,
        kmod = kmod as i64,
    ))
}

/// Names the early kexts in the Boot KC's prelink info, so that the kernel
/// registers them with its own kexts, before it starts a driver, from where
/// it maps the Auxiliary KC.
fn register_early(
    kc: &mut [u8],
    lo: u64,
    h: &Header,
    dicts: &[String],
    log: &mut dyn FnMut(fmt::Arguments<'_>),
) -> Result<(), Error> {
    if dicts.is_empty() {
        return Ok(());
    }
    let s = h
        .segments
        .iter()
        .find(|s| s.name == "__PRELINK_INFO")
        .ok_or(Error::NoPrelinkArray)?;
    let seg = segment_bytes(kc, lo, s, None)?;
    let len = seg.len() as u64;
    drop_copyrights(seg, dicts.iter().map(|d| d.len()).sum());
    insert_prelink(seg, (0, len), dicts).map_err(|e| match e {
        Error::NoPrelinkRoom => Error::NoEarlyRoom,
        e => e,
    })?;
    log(format_args!(
        "Boot KC: {} kext(s) registered with the kernel's own",
        dicts.len()
    ));
    Ok(())
}

/// Makes room for `add` more bytes in the prelink info, where its slack is
/// less: takes out as many `NSHumanReadableCopyright` strings as that needs,
/// which nothing in the kernel reads.
fn drop_copyrights(seg: &mut [u8], add: usize) {
    const KEY: &[u8] = b"<key>NSHumanReadableCopyright</key>";
    const END: &[u8] = b"</string>";
    let used = seg.iter().position(|&b| b == 0).unwrap_or(seg.len());
    let need = (used + add + 1).saturating_sub(seg.len());
    let (mut read, mut write) = (0, 0);
    while read < used {
        let rest = &seg[read..used];
        // The key, blanks, and a string of its own: one with attributes
        // could be what another string refers to, and stays.
        if read - write < need
            && rest.starts_with(KEY)
            && rest[KEY.len()..]
                .trim_ascii_start()
                .starts_with(b"<string>")
            && let Some(end) = find(rest, END)
        {
            read += end + END.len();
            continue;
        }
        seg[write] = seg[read];
        read += 1;
        write += 1;
    }
    seg[write..used].fill(0);
}

/// Inserts the placed kexts' dicts at the front of `_PrelinkInfoDictionary`,
/// in the prelink info's slack. The info is XML text ended by a NUL.
pub(crate) fn insert_prelink(
    kc: &mut [u8],
    prelink: (u64, u64),
    dicts: &[String],
) -> Result<(), Error> {
    let (fo, size) = (prelink.0 as usize, prelink.1 as usize);
    let seg = fo
        .checked_add(size)
        .and_then(|end| kc.get_mut(fo..end))
        .ok_or(Error::NoPrelinkArray)?;
    // The text runs up to its NUL, and the array must be in it.
    let used = seg.iter().position(|&b| b == 0).unwrap_or(seg.len());
    let text = &seg[..used];
    let marker = find(text, b"_PrelinkInfoDictionary").ok_or(Error::NoPrelinkArray)?;
    let array = find(&text[marker..], b"<array>").ok_or(Error::NoPrelinkArray)? + marker;
    let at = array + "<array>".len();
    let add: usize = dicts.iter().map(|d| d.len()).sum();
    // The text grows by `add` and keeps its NUL, which the shift moves past
    // the old one: the slack after it needn't be zero.
    if used + add >= seg.len() {
        return Err(Error::NoPrelinkRoom);
    }
    seg.copy_within(at..used, at + add);
    seg[used + add] = 0;
    let mut w = at;
    for d in dicts {
        seg[w..w + d.len()].copy_from_slice(d.as_bytes());
        w += d.len();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RAM that holds nothing: the boot may write none of it.
    struct NoRam;

    impl Memory for NoRam {
        fn bytes(&mut self, _: u64, _: usize) -> Option<&mut [u8]> {
            None
        }
    }

    fn machine(ram_base: u64) -> Machine {
        Machine {
            ram_base,
            ram_size: 0x2_0000_0000,
            pcie_window: (0x5000_0000, 0x1fff_0000),
            cpus: 4,
            timebase_hz: 0,
            ecid: 1,
            rnd: 0x6a5a_78a3,
            serial: "1234".into(),
            model: "VM0001".into(),
            region: "D/A".into(),
            soc_name: "Apple M1 (Virtual)".into(),
            platform_name: "vmapple2".into(),
            chip_id: 0xfe00,
            board_id: 0x20,
            display: None,
            display_nodes: Vec::new(),
            avp_rtc: true,
            hypervisor_keys: false,
        }
    }

    /// RAM that doesn't start on a 32 MiB boundary stops both boots before
    /// they read anything, with the address named; RAM that does goes on to
    /// read the files, here empty.
    #[test]
    fn ram_must_start_on_a_32_mib_boundary() {
        let files = Files {
            volume_group: "",
            boot_dir: "",
            manifest: &[],
            kernel: &[],
            device_tree: &[],
            root_hash: &[],
            base_root_hash: &[],
            static_trust_cache: &[],
            base_trust_cache: &[],
            policy: &[],
            sfr_manifest: &[],
            nvram_region: &[],
        };
        let config = Config::default();
        let boot = |base| {
            prepare(
                &machine(base),
                &files,
                &config,
                &mut NoRam,
                0,
                &[0; 48],
                &mut |_| {},
            )
            .map(|_| ())
        };
        assert_eq!(boot(0x1_0000_4000), Err(Error::RamBase(0x1_0000_4000)));
        assert_eq!(boot(0x1_0100_0000), Err(Error::RamBase(0x1_0100_0000)));
        assert!(matches!(
            boot(0x1_0000_0000),
            Err(Error::Image("devicetree", _))
        ));
        assert!(matches!(
            boot(0x7000_0000),
            Err(Error::Image("devicetree", _))
        ));

        let empty = Payload {
            kind: *b"krnl",
            description: &[],
            data: &[],
            packing: img4::Packing::Raw,
            size: None,
        };
        let input = crate::restore::Input {
            kernelcache: empty,
            device_tree: empty,
            trust_cache: empty,
            ramdisk: empty,
            ramdisk_len: 0,
            apticket: &[],
            policy: &[],
            nonce: &[],
            boot_args: "",
        };
        let restore = |base| {
            prepare_restore(
                &machine(base),
                &input,
                &[],
                &mut NoRam,
                0,
                &[0; 48],
                &mut |_| {},
            )
            .map(|_| ())
        };
        assert_eq!(restore(0x1_0000_4000), Err(Error::RamBase(0x1_0000_4000)));
        assert_eq!(
            restore(0x1_0000_0000),
            Err(Error::Image("restore devicetree", img4::Error::BadSize))
        );
        assert_eq!(
            Error::RamBase(0x1_0000_4000).to_string(),
            "RAM starts at 0x100004000, which is not on a 32 MiB boundary, so its first 32 MiB \
             are not one of the blocks the kernel maps itself in"
        );
    }

    #[test]
    fn pac_keys_differ() {
        let k = pac_keys(&seed(0x6a5a_78a3, 1));
        assert_eq!(k, pac_keys(&seed(0x6a5a_78a3, 1)));
        assert_ne!(k, pac_keys(&seed(0x6a5a_78a3, 2)));
        for (i, a) in k.iter().enumerate() {
            assert!(k[i + 1..].iter().all(|b| b != a));
        }
    }

    #[test]
    fn video_fields() {
        let fb = Framebuffer {
            base: 0x5000_0000,
            width: 1024,
            height: 768,
            stride: 4096,
            displays: 0,
        };
        assert_eq!(
            video(Some(&fb), 0x2_fdc0_0000),
            Video {
                base: 0x5000_0000,
                display: 1,
                row_bytes: 4096,
                width: 1024,
                height: 768,
                depth: 32
            }
        );
        let large = |height| video(Some(&Framebuffer { height, ..fb }), 0).depth;
        assert_eq!((large(1599), large(1600)), (32, 0x1_0020));
        assert_eq!(
            video(None, 0x2_fdc0_0000),
            Video {
                base: 0x2_fdc0_0000,
                display: 1,
                row_bytes: 2560,
                width: 640,
                height: 1136,
                depth: 0x1_0020
            }
        );
    }

    #[test]
    fn prelink_dict_carries_personalities_and_addresses() {
        let info = br#"<?xml version="1.0"?>
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>org.example.test.kext</string>
<key>IOKitPersonalities</key><dict><key>t</key><dict/></dict>
</dict></plist>"#;
        let d = prelink_dict(info, 0xfffffe000bdb0000, 0x1c000, 0xfffffe000bdb80b0).unwrap();
        assert!(d.starts_with("<dict>") && d.ends_with("</dict>"));
        assert!(d.contains("IOKitPersonalities") && d.contains("org.example.test.kext"));
        assert!(d.contains(&alloc::format!(
            "<integer>{}</integer>",
            0xfffffe000bdb0000u64 as i64
        )));
        assert!(d.contains("_PrelinkKmodInfo"));
    }

    #[test]
    fn prelink_dict_needs_a_dict() {
        for info in [
            &b"<plist></plist>"[..],
            b"</dict><dict>",
            b"<dict>\xff</dict>",
        ] {
            assert!(
                matches!(prelink_dict(info, 0, 0, 0), Err(KextError::Place(_))),
                "{}",
                String::from_utf8_lossy(info)
            );
        }
    }

    #[test]
    fn insert_prelink_adds_entries() {
        let mut seg = alloc::vec![0u8; 256];
        let plist = b"<key>_PrelinkInfoDictionary</key><array><dict><key>old</key></dict></array>";
        seg[..plist.len()].copy_from_slice(plist);
        insert_prelink(&mut seg, (0, 256), &["<dict>NEW</dict>".into()]).unwrap();
        let text = core::str::from_utf8(&seg[..seg.iter().position(|&b| b == 0).unwrap()]).unwrap();
        assert_eq!(
            text,
            "<key>_PrelinkInfoDictionary</key><array><dict>NEW</dict><dict><key>old</key></dict></array>"
        );
        // An array past the text's end is none.
        let mut seg = alloc::vec![0u8; 256];
        seg[..12].copy_from_slice(b"<plist>\0<key");
        seg[12..12 + plist.len()].copy_from_slice(plist);
        assert_eq!(
            insert_prelink(&mut seg, (0, 256), &["<dict/>".into()]),
            Err(Error::NoPrelinkArray)
        );
    }

    /// Room for the early kexts comes from copyright strings, as many as it
    /// takes and no more, and the text stays whole and ended by its NUL.
    #[test]
    fn copyrights_make_room() {
        let one = "<key>NSHumanReadableCopyright</key>\n\t<string>Copyright A</string>";
        let shared = "<key>NSHumanReadableCopyright</key><string ID=\"3\">B</string>";
        let text = alloc::format!(
            "<dict><key>_PrelinkInfoDictionary</key><array><dict>{shared}{one}<key>K</key>\
             <string>v</string></dict><dict>{one}</dict></array></dict>"
        );
        let kept = |n: usize| text.replacen(one, "", n);
        for (slack, add, gone) in [
            (9, 8, 0),
            (9, 9, 1),
            (1, one.len(), 1),
            (1, one.len() + 1, 2),
        ] {
            let mut seg = text.clone().into_bytes();
            seg.resize(text.len() + slack, 0);
            drop_copyrights(&mut seg, add);
            let used = seg.iter().position(|&b| b == 0).unwrap();
            assert_eq!(
                core::str::from_utf8(&seg[..used]).unwrap(),
                kept(gone),
                "{slack} {add}"
            );
            assert!(seg[used..].iter().all(|&b| b == 0) && seg.len() - used > add);
        }
    }

    #[test]
    fn insert_prelink_keeps_the_nul() {
        let plist = b"<key>_PrelinkInfoDictionary</key><array></array>";
        let add = "<dict/>";
        // Room for the text, the dictionary and the NUL, with the slack past
        // the old NUL not zero: the text still ends in a NUL.
        let len = plist.len() + add.len() + 1;
        let mut seg = alloc::vec![0xffu8; len];
        seg[..plist.len()].copy_from_slice(plist);
        seg[plist.len()] = 0;
        insert_prelink(&mut seg, (0, len as u64), &[add.into()]).unwrap();
        assert_eq!(
            &seg[..],
            b"<key>_PrelinkInfoDictionary</key><array><dict/></array>\0"
        );
        // One byte less fits the text but not its NUL.
        let mut seg = alloc::vec![0u8; len - 1];
        seg[..plist.len()].copy_from_slice(plist);
        assert_eq!(
            insert_prelink(&mut seg, (0, len as u64 - 1), &[add.into()]),
            Err(Error::NoPrelinkRoom)
        );
    }

    /// Some of the lines the docs quote, as the firmware prints them.
    #[test]
    fn error_messages() {
        let placing = |e| Error::Kext("org.example.test.kext".into(), e).to_string();
        assert_eq!(
            placing(KextError::Exe(kext::Error::NoKmodInfo)),
            "kext org.example.test.kext: the executable has no _kmod_info symbol"
        );
        assert_eq!(
            placing(KextError::Exe(kext::Error::Unsupported(
                "a bind with an addend"
            ))),
            "kext org.example.test.kext: the executable's chained fixups have a \
             bind with an addend, which Ambrosia doesn't read"
        );
        assert_eq!(
            placing(KextError::NoSymbol("_IOLog".into())),
            "kext org.example.test.kext: it imports _IOLog, which neither the \
             kernel collection nor the other kexts define"
        );
        assert_eq!(
            Error::NoEntry("com.example.none".into()).to_string(),
            "Kernel.Patch names com.example.none, which is not an entry of the kernel \
             collection"
        );
        assert_eq!(
            Error::PatchExpect {
                id: "com.apple.kernel".into(),
                expect: 1,
                done: 0,
            }
            .to_string(),
            "Kernel.Patch for com.apple.kernel replaced 0 matches, not the 1 it requires"
        );
        assert_eq!(
            Error::Image("kernelcache", img4::Error::Encrypted).to_string(),
            "kernelcache: its payload is encrypted"
        );
        assert_eq!(
            Error::Populate(tree::Error::DisplayNodeTaken(1)).to_string(),
            "/arm-io already has a node with display 1's name in Graphics.DisplayNode"
        );
        assert_eq!(
            Error::NoRoom("the kernel collection ends at 0x121000000, past 0x120000000".into())
                .to_string(),
            "the layout doesn't fit: the kernel collection ends at 0x121000000, past 0x120000000"
        );
        assert_eq!(
            crate::files::Error::<&str>::Nvram(Error::NoNvramRegion(
                "the device tree template has no /product/util regions"
            ))
            .to_string(),
            "no NVRAM region: the device tree template has no /product/util regions"
        );
        assert_eq!(
            Error::NoMemory("the ramdisk").to_string(),
            "RAM the boot may write doesn't hold the ramdisk where the layout puts it"
        );
        assert_eq!(
            Error::NoPrelinkRoom.to_string(),
            "the Auxiliary KC's prelink info has no room for the kexts' entries"
        );
        assert_eq!(
            Error::NoEarlyRoom.to_string(),
            "the Boot KC's prelink info has no room for the early kexts' entries"
        );
    }

    #[test]
    fn a_segment_outside_the_collection_is_named() {
        let mut kc = alloc::vec![0u8; 0x3000];
        let seg = |name: &str, vmaddr: u64, vmsize: u64| macho::Segment {
            name: name.into(),
            vmaddr,
            vmsize,
            fileoff: 0,
            filesize: vmsize,
            initprot: 5,
        };
        // A segment ending at the collection's end is within it.
        let s = seg("__TEXT_EXEC", BASE + 0x1000, 0x2000);
        assert_eq!(
            segment_bytes(&mut kc, BASE, &s, None).unwrap().len(),
            0x2000
        );
        // One that runs past the end, starts below the lowest address, or
        // whose end overflows is outside, and the error names it.
        for s in [
            seg("__TEXT_EXEC", BASE + 0x1000, 0x2001),
            seg("__TEXT_EXEC", BASE - 0x1000, 0x1000),
            seg("__TEXT_EXEC", BASE + 0x1000, u64::MAX),
        ] {
            assert_eq!(
                segment_bytes(&mut kc, BASE, &s, None).unwrap_err(),
                Error::SegmentOutside(None, "__TEXT_EXEC".into())
            );
        }
        // A segment of no bytes is within, wherever it starts.
        for at in [BASE - 0x1000, BASE + 0x4000, u64::MAX] {
            let s = seg("__TEXT_EXEC", at, 0);
            assert_eq!(segment_bytes(&mut kc, BASE, &s, None).unwrap().len(), 0);
        }
        let s = seg("__DATA", BASE + 0x4000, 0x1000);
        let e = segment_bytes(&mut kc, BASE, &s, Some("com.example.k")).unwrap_err();
        assert_eq!(
            e,
            Error::SegmentOutside(Some("com.example.k".into()), "__DATA".into())
        );
        assert_eq!(
            e.to_string(),
            "the kernel collection's entry com.example.k has a segment __DATA that is not \
             within the collection's unpacked bytes"
        );
        assert_eq!(
            Error::SegmentOutside(None, "__TEXT_EXEC".into()).to_string(),
            "the kernel collection's segment __TEXT_EXEC is not within its unpacked bytes"
        );
    }

    #[test]
    fn trust_cache_header() {
        let v = trust_caches(&[&[1, 2, 3, 4], &[5, 6]]);
        assert_eq!(&v[..12], &[2, 0, 0, 0, 12, 0, 0, 0, 16, 0, 0, 0]);
        assert_eq!(&v[12..], &[1, 2, 3, 4, 5, 6]);
    }

    /// Where the redirect tests' collection is linked; its file offsets are
    /// its addresses less this.
    const BASE: u64 = 0xffff_0000_0000_0000;

    /// A Mach-O header of `filetype` followed by `cmds`.
    fn mach(filetype: u32, cmds: &[Vec<u8>]) -> Vec<u8> {
        let size: usize = cmds.iter().map(Vec::len).sum();
        let mut d = Vec::new();
        for v in [
            0xfeed_facfu32,
            0x0100_000c,
            2,
            filetype,
            cmds.len() as u32,
            size as u32,
            0,
            0,
        ] {
            d.extend(v.to_le_bytes());
        }
        cmds.iter().for_each(|c| d.extend(c));
        d
    }

    /// An `LC_SEGMENT_64` with no sections, at its file offset in the
    /// collection.
    fn segment_cmd(name: &str, vmaddr: u64, vmsize: u64, initprot: u32) -> Vec<u8> {
        let mut c = Vec::new();
        c.extend(0x19u32.to_le_bytes());
        c.extend(72u32.to_le_bytes());
        let mut n = [0u8; 16];
        n[..name.len()].copy_from_slice(name.as_bytes());
        c.extend(n);
        for v in [vmaddr, vmsize, vmaddr - BASE, vmsize] {
            c.extend(v.to_le_bytes());
        }
        for v in [initprot, initprot, 0, 0] {
            c.extend(v.to_le_bytes());
        }
        c
    }

    /// An `LC_FILESET_ENTRY` naming the member whose header is at `fileoff`.
    fn entry_cmd(id: &str, fileoff: u64) -> Vec<u8> {
        let mut c = Vec::new();
        c.extend(0x8000_0035u32.to_le_bytes());
        c.extend(0u32.to_le_bytes());
        c.extend((BASE + fileoff).to_le_bytes());
        c.extend(fileoff.to_le_bytes());
        c.extend(32u32.to_le_bytes());
        c.extend(0u32.to_le_bytes());
        c.extend(id.as_bytes());
        c.push(0);
        c.resize(c.len().next_multiple_of(8), 0);
        let size = c.len() as u32;
        c[4..8].copy_from_slice(&size.to_le_bytes());
        c
    }

    /// An `LC_SYMTAB` whose tables are at these offsets in the collection.
    fn symtab_cmd(symoff: u32, nsyms: u32, stroff: u32) -> Vec<u8> {
        let mut c = Vec::new();
        for v in [0x2u32, 24, symoff, nsyms, stroff, 0x100] {
            c.extend(v.to_le_bytes());
        }
        c
    }

    /// A collection of two members. `com.example.k` has code at 0x1000 to
    /// 0x2000 and data after it, and defines `_f` (a function of 0x80
    /// bytes), `_short` (8 bytes, `_next` after it), `_d` in its data, and
    /// `_edge` 8 bytes before its code ends. `com.apple.kernel` has code at
    /// 0x3000 and defines a `_f` of its own there.
    fn redirect_collection() -> Vec<u8> {
        let mut kc = alloc::vec![0u8; 0x7000];
        let mut at = |off: usize, bytes: &[u8]| kc[off..off + bytes.len()].copy_from_slice(bytes);
        at(
            0,
            &mach(
                12,
                &[
                    segment_cmd("__TEXT", BASE, 0x7000, 5),
                    entry_cmd("com.example.k", 0x400),
                    entry_cmd("com.apple.kernel", 0x800),
                ],
            ),
        );
        at(
            0x400,
            &mach(
                11,
                &[
                    segment_cmd("__TEXT_EXEC", BASE + 0x1000, 0x1000, 5),
                    segment_cmd("__DATA", BASE + 0x2000, 0x1000, 3),
                    symtab_cmd(0x5000, 5, 0x6000),
                ],
            ),
        );
        at(
            0x800,
            &mach(
                11,
                &[
                    segment_cmd("__TEXT_EXEC", BASE + 0x3000, 0x1000, 5),
                    symtab_cmd(0x5100, 1, 0x6000),
                ],
            ),
        );
        let nlist = |strx: u32, value: u64| {
            let mut e = Vec::new();
            e.extend(strx.to_le_bytes());
            e.extend([0x0f, 1, 0, 0]);
            e.extend(value.to_le_bytes());
            e
        };
        let k = [
            (1, 0x1000),
            (4, 0x1080),
            (11, 0x1088),
            (17, 0x2000),
            (20, 0x1ff8),
        ];
        for (i, (strx, off)) in k.into_iter().enumerate() {
            at(0x5000 + 16 * i, &nlist(strx, BASE + off));
        }
        at(0x5100, &nlist(1, BASE + 0x3000));
        at(0x6000, b"\0_f\0_short\0_next\0_d\0_edge\0");
        kc
    }

    fn redirect_to(identifier: &str, symbol: &str) -> config::Redirect {
        config::Redirect {
            identifier: identifier.into(),
            symbol: symbol.into(),
            to: "_g".into(),
        }
    }

    #[test]
    fn redirect_writes_a_jump_over_the_named_entrys_function() {
        let mut kc = redirect_collection();
        let h = Header::parse(&kc).unwrap();
        let to = 0xffff_fe00_1234_5678u64;
        redirect(&mut kc, BASE, &h, &redirect_to("com.example.k", "_f"), to).unwrap();
        assert_eq!(&kc[0x1000..0x1004], &0x5800_0050u32.to_le_bytes());
        assert_eq!(&kc[0x1004..0x1008], &0xd61f_0200u32.to_le_bytes());
        assert_eq!(&kc[0x1008..0x1010], &to.to_le_bytes());
        // The kernel's own _f, which wins the collection's symbol union, is
        // not the one named.
        assert!(kc[0x3000..0x3010].iter().all(|&b| b == 0));
        redirect(
            &mut kc,
            BASE,
            &h,
            &redirect_to("com.apple.kernel", "_f"),
            to,
        )
        .unwrap();
        assert_eq!(&kc[0x3008..0x3010], &to.to_le_bytes());
    }

    #[test]
    fn redirect_refuses_what_its_jump_would_overrun() {
        let kc = redirect_collection();
        let h = Header::parse(&kc).unwrap();
        let fails = |id: &str, symbol: &str| {
            let mut kc = kc.clone();
            let e = redirect(&mut kc, BASE, &h, &redirect_to(id, symbol), 0x1234).unwrap_err();
            assert_eq!(kc, redirect_collection(), "{e}");
            e.to_string()
        };
        assert_eq!(
            fails("com.example.k", "_short"),
            "Kernel.Redirect _short -> _g: _next starts within its first 16 bytes, which the \
             jump takes"
        );
        let not_code = "its first 16 bytes are not all in one of com.example.k's executable \
                        segments";
        assert_eq!(
            fails("com.example.k", "_d"),
            alloc::format!("Kernel.Redirect _d -> _g: {not_code}")
        );
        assert_eq!(
            fails("com.example.k", "_edge"),
            alloc::format!("Kernel.Redirect _edge -> _g: {not_code}")
        );
        assert_eq!(
            fails("com.example.k", "_none"),
            "Kernel.Redirect _none -> _g: com.example.k doesn't define the symbol"
        );
        assert_eq!(
            fails("com.example.none", "_f"),
            "Kernel.Redirect _f -> _g: com.example.none is not an entry of the kernel collection"
        );
    }
}
