//! Placing kexts in the Boot KC itself, as OpenCore injects kexts into an x86
//! kernel collection: for a kext the kernel must have before user space. The
//! Auxiliary KC ([`crate::auxkc`]) is loaded only once early user space runs,
//! which is too late for a driver the boot needs, such as one the root or data
//! volume's mount waits on. A Boot KC's kexts are known to the kernel from its
//! first moments: its early pass over the collection's chained fixups rebases
//! and signs their pointers with everyone else's, and IOKit matching starts
//! them as it starts Apple's.
//!
//! A kext's segments go in the free tails of the collection's own segments of
//! the same names (`__TEXT`, `__TEXT_EXEC`, `__DATA_CONST`, `__DATA`), from a
//! 4 KiB page boundary on plus the segment's own offset in its page, so that
//! the in-page offsets its `adrp` pairs carry still hold ([`crate::place`]
//! re-encodes the pages). Its pointers join the collection's chains: each is a
//! kernel-cache rebase at `cacheLevel` 0, and a page's existing chain is
//! extended to the kext's first slot in it. It gets an `LC_FILESET_ENTRY` in
//! the collection's header and a `_PrelinkInfoDictionary` entry with its
//! unslid addresses, as every Boot KC kext has.

use crate::auxkc::{KextInput, Own, collseg_name, kext_fixups, mapped, parse};
use crate::boot::{Error, KextError, insert_prelink, prelink_dict};
use crate::macho::Header;
use crate::place::{KMOD_INFO_FIELDS, KMOD_INFO_OUTSIDE, Placement, Seg, place_off, place_one};
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

const PAGE_4K: u64 = 0x1000;
const LC_SEGMENT_64: u32 = 0x19;
const LC_FILESET_ENTRY: u32 = 0x8000_0035;
const LC_DYLD_CHAINED_FIXUPS: u32 = 0x8000_0034;
/// The size of a `segment_command_64`, which its `section_64`s follow.
const SEGMENT_SIZE: usize = 72;
/// The size of a `section_64`.
const SECTION_SIZE: usize = 80;
/// `DYLD_CHAINED_PTR_64_KERNEL_CACHE`.
const KC_POINTER_FORMAT: u16 = 8;
/// A page with no chain.
const START_NONE: u16 = 0xffff;
/// A page with several chains, which this doesn't extend.
const START_MULTI: u16 = 0x8000;
/// Room kept after the collection's load commands for the entries added.
const LOAD_COMMAND_ROOM: u64 = 0x400;
/// The collection segments a kext's segments go in.
const SEGMENTS: [&str; 4] = ["__TEXT", "__TEXT_EXEC", "__DATA_CONST", "__DATA"];

fn u16_at(d: &[u8], at: usize) -> Option<u16> {
    d.get(at..)?.first_chunk().copied().map(u16::from_le_bytes)
}
fn u32_at(d: &[u8], at: usize) -> Option<u32> {
    d.get(at..)?.first_chunk().copied().map(u32::from_le_bytes)
}
fn u64_at(d: &[u8], at: usize) -> Option<u64> {
    d.get(at..)?.first_chunk().copied().map(u64::from_le_bytes)
}
fn put(d: &mut [u8], at: usize, v: &[u8]) -> Option<()> {
    d.get_mut(at..at.checked_add(v.len())?)?.copy_from_slice(v);
    Some(())
}

fn bad(what: &'static str) -> Error {
    Error::BootKc(what)
}

/// The error for a kext that doesn't fit what is left of the Boot KC's
/// segment `name`.
fn no_room(name: &str) -> KextError {
    KextError::Place(match name {
        "__TEXT" => "the Boot KC's __TEXT has no room left for it",
        "__TEXT_EXEC" => "the Boot KC's __TEXT_EXEC has no room left for it",
        "__DATA_CONST" => "the Boot KC's __DATA_CONST has no room left for it",
        _ => "the Boot KC's __DATA has no room left for it",
    })
}

/// Refuses an early kext whose identifier is taken: by a member of the
/// Boot KC `h`, or by another kext the configuration adds, early or not.
/// The kernel would find two kexts by that name.
pub fn refuse_taken_ids(
    h: &Header,
    early: &[KextInput<'_>],
    aux: &[KextInput<'_>],
) -> Result<(), Error> {
    for (i, k) in early.iter().enumerate() {
        if h.entries.iter().any(|e| e.id == k.id) {
            return Err(Error::Kext(
                k.id.into(),
                KextError::Place("the Boot KC already has an entry with its identifier"),
            ));
        }
        if early[..i].iter().chain(aux).any(|o| o.id == k.id) {
            return Err(Error::Kext(
                k.id.into(),
                KextError::Place("another kext under Kernel.Add has its identifier"),
            ));
        }
    }
    Ok(())
}

/// Adds the early kexts' `exports`, at their unslid addresses, to `symbols`,
/// the Boot KC's, for the Auxiliary KC's kexts to bind against: placed in the
/// Boot KC, they are bound to as its members are. A name the collection
/// already defines keeps its definition.
pub fn add_exports(symbols: &mut BTreeMap<String, u64>, exports: &BTreeMap<String, u64>) {
    for (name, &va) in exports {
        symbols.entry(name.clone()).or_insert(va);
    }
}

/// A collection segment's span and where its free tail starts.
struct Free {
    name: &'static str,
    end: u64,
    next: u64,
}

/// A fileset member's segment, as its load command gives it.
struct MemberSeg {
    name: String,
    va: u64,
    vs: u64,
    /// Where its last section ends, if it has sections.
    sections_end: Option<u64>,
}

/// The segments of the fileset member whose header is at file offset `fo` in
/// `kc`. Each load command must lie within the header's `sizeofcmds`, and a
/// segment's sections within its command.
fn member_segments(kc: &[u8], fo: u64) -> Result<Vec<MemberSeg>, Error> {
    let truncated = || bad("a fileset member's load commands are truncated");
    let d = usize::try_from(fo)
        .ok()
        .and_then(|fo| kc.get(fo..))
        .ok_or_else(truncated)?;
    let ncmds = u32_at(d, 16).ok_or_else(truncated)?;
    let end = 32 + u32_at(d, 20).ok_or_else(truncated)? as usize;
    if end > d.len() {
        return Err(truncated());
    }
    let mut segs = Vec::new();
    let mut at = 32;
    for _ in 0..ncmds {
        let cmd = u32_at(d, at).ok_or_else(truncated)?;
        let size = u32_at(d, at + 4).ok_or_else(truncated)? as usize;
        if size < 8 || at + size > end {
            return Err(truncated());
        }
        if cmd == LC_SEGMENT_64 {
            let nsects = u32_at(d, at + 64).ok_or_else(truncated)? as usize;
            if size < SEGMENT_SIZE + SECTION_SIZE * nsects {
                return Err(truncated());
            }
            let mut sections_end: Option<u64> = None;
            for i in 0..nsects {
                let sect = at + SEGMENT_SIZE + SECTION_SIZE * i;
                let addr = u64_at(d, sect + 32).ok_or_else(truncated)?;
                let len = u64_at(d, sect + 40).ok_or_else(truncated)?;
                let e = addr.checked_add(len).ok_or(bad(
                    "a fileset member's section ends past the address space",
                ))?;
                sections_end = Some(sections_end.map_or(e, |m| m.max(e)));
            }
            let name = d.get(at + 8..at + 24).ok_or_else(truncated)?;
            let len = name.iter().position(|&b| b == 0).unwrap_or(name.len());
            segs.push(MemberSeg {
                name: String::from_utf8_lossy(&name[..len]).into_owned(),
                va: u64_at(d, at + 24).ok_or_else(truncated)?,
                vs: u64_at(d, at + 32).ok_or_else(truncated)?,
                sections_end,
            });
        }
        at += size;
    }
    Ok(segs)
}

/// Where the used part of the collection segment `[lo_va, hi_va)` ends: past
/// the last section of every fileset member's segment in it (its memory size
/// if it has none: the linker rounds the last member's segment up to the
/// collection segment's end, over the padding), and past its last non-zero
/// byte.
fn used_end(kc: &[u8], lo: u64, h: &Header, lo_va: u64, hi_va: u64) -> Result<u64, Error> {
    let mut end = lo_va;
    for e in &h.entries {
        for s in member_segments(kc, e.fileoff)? {
            if s.vs > 0 && s.va >= lo_va && s.va < hi_va {
                let seg_end = match s.sections_end {
                    Some(e) => e.max(s.va),
                    None => s.va.checked_add(s.vs).ok_or(bad(
                        "a fileset member's segment ends past the address space",
                    ))?,
                };
                end = end.max(seg_end);
            }
        }
    }
    let offset = |va: u64| va.checked_sub(lo).and_then(|o| usize::try_from(o).ok());
    let bytes = offset(lo_va)
        .zip(offset(hi_va))
        .and_then(|(a, b)| kc.get(a..b))
        .ok_or(bad("a Boot KC segment runs past the collection"))?;
    if let Some(last) = bytes.iter().rposition(|&c| c != 0) {
        end = end.max(lo_va + last as u64 + 1);
    }
    Ok(end)
}

/// The fileset member's segment `name`: its address and size.
fn member_segment(kc: &[u8], fo: u64, name: &str) -> Result<Option<(u64, u64)>, Error> {
    Ok(member_segments(kc, fo)?
        .into_iter()
        .find(|s| s.name == name)
        .map(|s| (s.va, s.vs)))
}

/// Where in the collection's `__TEXT_EXEC`, `[seg.0, seg.1)`, kext code may
/// go: the part the kernel maps executable for its kexts, `segPLKTEXTEXEC`
/// in XNU's arm_vm_init.c. With the kernel's own `__TEXT_EXEC` at the
/// segment's start, the kexts' code follows the kernel's `__LAST`; otherwise
/// (macOS 26) it comes before the kernel's code. Past either is the kernel's
/// own code and `__LAST`, which it maps non-executable once it has booted.
fn kext_text_exec(kc: &[u8], h: &Header, seg: (u64, u64)) -> Result<(u64, u64), Error> {
    let k = h
        .entries
        .iter()
        .find(|e| e.id == "com.apple.kernel")
        .ok_or(bad("the Boot KC has no com.apple.kernel"))?;
    let text = member_segment(kc, k.fileoff, "__TEXT_EXEC")?
        .ok_or(bad("the kernel has no __TEXT_EXEC"))?;
    if text.0 == seg.0 {
        let last =
            member_segment(kc, k.fileoff, "__LAST")?.ok_or(bad("the kernel has no __LAST"))?;
        let from = last
            .0
            .checked_add(last.1)
            .ok_or(bad("the kernel's __LAST ends past the address space"))?;
        Ok((from, seg.1))
    } else {
        Ok((seg.0, text.0))
    }
}

/// The collection's chained-fixups table: its file offset and size.
fn chained_fixups(kc: &[u8]) -> Result<(usize, usize), Error> {
    let ncmds = u32_at(kc, 16).ok_or(bad("the Boot KC's header is truncated"))? as usize;
    let mut at = 32;
    for _ in 0..ncmds {
        let cmd = u32_at(kc, at).ok_or(bad("the Boot KC's load commands are truncated"))?;
        let size = u32_at(kc, at + 4).ok_or(bad("the Boot KC's load commands are truncated"))?;
        if cmd == LC_DYLD_CHAINED_FIXUPS {
            let off = u32_at(kc, at + 8).ok_or(bad("bad LC_DYLD_CHAINED_FIXUPS"))?;
            let len = u32_at(kc, at + 12).ok_or(bad("bad LC_DYLD_CHAINED_FIXUPS"))?;
            return Ok((off as usize, len as usize));
        }
        if size < 8 {
            return Err(bad("the Boot KC's load commands are truncated"));
        }
        at += size as usize;
    }
    Err(bad("the Boot KC has no LC_DYLD_CHAINED_FIXUPS"))
}

/// Threads `fx`, (file offset, word without `next`), into the collection's
/// chains: per page, the kext slots chain to each other in order, and the
/// page's last existing slot to the first of them, or the page starts with
/// them if it had none.
fn join_chains(kc: &mut [u8], mut fx: Vec<(u64, u64)>) -> Result<(), Error> {
    let (table, len) = chained_fixups(kc)?;
    // The chained fixups count the collection's LC_SEGMENT_64s in load-command
    // order: (file offset, file size).
    let segs: Vec<(u64, u64)> = Header::parse(kc)
        .map_err(Error::Kernel)?
        .segments
        .iter()
        .map(|s| (s.fileoff, s.filesize))
        .collect();
    let t = |o: usize| table + o;
    let truncated = || bad("the Boot KC's chained fixups are truncated");
    if table + len > kc.len() {
        return Err(truncated());
    }
    let starts = u32_at(kc, t(4)).ok_or_else(truncated)? as usize;
    let seg_count = u32_at(kc, t(starts)).ok_or_else(truncated)? as usize;
    fx.sort_unstable_by_key(|&(pos, _)| pos);
    let mut i = 0;
    while i < fx.len() {
        let pos = fx[i].0;
        let si = segs
            .iter()
            .position(|&(o, s)| pos.checked_sub(o).is_some_and(|into| into < s))
            .filter(|&si| si < seg_count)
            .ok_or(bad("a kext slot is in no Boot KC segment"))?;
        let info = u32_at(kc, t(starts + 4 + 4 * si)).ok_or_else(truncated)? as usize;
        if info == 0 {
            return Err(bad(
                "a kext slot is in a Boot KC segment without chained fixups",
            ));
        }
        let s = t(starts + info);
        let page_size = u64::from(u16_at(kc, s + 4).ok_or_else(truncated)?);
        if u16_at(kc, s + 6) != Some(KC_POINTER_FORMAT) || page_size == 0 {
            return Err(bad(
                "the Boot KC's chained fixups are not kernel-cache pointers",
            ));
        }
        let seg_off = u64_at(kc, s + 8).ok_or_else(truncated)?;
        let page_count = u64::from(u16_at(kc, s + 20).ok_or_else(truncated)?);
        let page = pos
            .checked_sub(seg_off)
            .map(|into| into / page_size)
            .filter(|&page| page < page_count)
            .ok_or(bad(
                "a kext slot is outside its segment's chained-fixup pages",
            ))?;
        let page_lo = seg_off + page * page_size;
        // This page's kext slots.
        let mut j = i;
        while j < fx.len() && fx[j].0 < page_lo + page_size {
            j += 1;
        }
        let ps_at = s + 22 + 2 * page as usize;
        let ps = u16_at(kc, ps_at).ok_or_else(truncated)?;
        let first = fx[i].0;
        if ps == START_NONE {
            put(kc, ps_at, &((first - page_lo) as u16).to_le_bytes()).ok_or_else(truncated)?;
        } else if ps & START_MULTI != 0 {
            return Err(bad("a Boot KC page the kext shares has several chains"));
        } else {
            let mut cur = page_lo + u64::from(ps);
            loop {
                let w = u64_at(kc, cur as usize).ok_or_else(truncated)?;
                let next = (w >> 51) & 0xfff;
                if next == 0 {
                    if first <= cur || (first - cur) / 4 > 0xfff {
                        return Err(bad("a kext slot can't join its page's chain"));
                    }
                    let w = w | (((first - cur) / 4) << 51);
                    put(kc, cur as usize, &w.to_le_bytes()).ok_or_else(truncated)?;
                    break;
                }
                cur += 4 * next;
            }
        }
        for k in i..j {
            let (pos, word) = fx[k];
            let next = if k + 1 < j {
                (fx[k + 1].0 - pos) / 4
            } else {
                0
            };
            put(
                kc,
                pos as usize,
                &(word | ((next & 0xfff) << 51)).to_le_bytes(),
            )
            .ok_or_else(truncated)?;
        }
        i = j;
    }
    Ok(())
}

/// Adds an `LC_FILESET_ENTRY` naming `id`, whose header is at `va`.
fn add_fileset_entry(kc: &mut [u8], lo: u64, id: &str, va: u64) -> Result<(), Error> {
    let short = || bad("the Boot KC's header has no room for another fileset entry");
    let ncmds = u32_at(kc, 16).ok_or_else(short)?;
    let sizeofcmds = u32_at(kc, 20).ok_or_else(short)?;
    let at = 32 + sizeofcmds as usize;
    let size = (32 + id.len() + 1).next_multiple_of(8);
    let mut c = alloc::vec![0u8; size];
    c[0..4].copy_from_slice(&LC_FILESET_ENTRY.to_le_bytes());
    c[4..8].copy_from_slice(&(size as u32).to_le_bytes());
    c[8..16].copy_from_slice(&va.to_le_bytes());
    c[16..24].copy_from_slice(&(va - lo).to_le_bytes());
    c[24..28].copy_from_slice(&32u32.to_le_bytes());
    c[32..32 + id.len()].copy_from_slice(id.as_bytes());
    if kc
        .get(at..at + size)
        .is_none_or(|room| room.iter().any(|&b| b != 0))
    {
        return Err(short());
    }
    put(kc, at, &c).ok_or_else(short)?;
    put(kc, 16, &(ncmds + 1).to_le_bytes()).ok_or_else(short)?;
    put(kc, 20, &(sizeofcmds + size as u32).to_le_bytes()).ok_or_else(short)?;
    Ok(())
}

/// A kext placed in the Boot KC.
pub struct Placed {
    /// Its `CFBundleIdentifier`.
    pub id: String,
    /// Its header's unslid address.
    pub base: u64,
    /// The span of its segments.
    pub size: u64,
}

/// Places `kexts` in the Boot KC `kc`, whose file offsets are its virtual
/// addresses less `lo`, binding their imports against `symbols` (unslid).
/// Gives the placed kexts and their exports at their unslid addresses.
pub fn inject(
    kc: &mut [u8],
    lo: u64,
    kexts: &[KextInput<'_>],
    symbols: &BTreeMap<String, u64>,
    log: &mut dyn FnMut(fmt::Arguments<'_>),
) -> Result<(Vec<Placed>, BTreeMap<String, u64>), Error> {
    let h = Header::parse(kc).map_err(Error::Kernel)?;
    let sizeofcmds = u64::from(u32_at(kc, 20).ok_or(bad("the Boot KC's header is truncated"))?);
    let mut free: Vec<Free> = Vec::new();
    for name in SEGMENTS {
        let s = h
            .segments
            .iter()
            .find(|s| s.name == name)
            .ok_or(bad("the Boot KC lacks a segment a kext goes in"))?;
        let end = s
            .vmaddr
            .checked_add(s.vmsize)
            .ok_or(bad("a Boot KC segment ends past the address space"))?;
        let (from, to) = if name == "__TEXT_EXEC" {
            kext_text_exec(kc, &h, (s.vmaddr, end))?
        } else {
            (s.vmaddr, end)
        };
        let mut used = used_end(kc, lo, &h, from, to)?;
        if name == "__TEXT" {
            let commands = lo
                .checked_add(32 + sizeofcmds + LOAD_COMMAND_ROOM)
                .ok_or(bad(
                    "the Boot KC's load commands end past the address space",
                ))?;
            used = used.max(commands);
        }
        free.push(Free {
            name,
            end: to,
            next: used,
        });
    }
    // The room each segment has from the first 4 KiB boundary past its used
    // part, where a kext's segment would start.
    let room = |f: &Free| {
        f.next
            .checked_next_multiple_of(PAGE_4K)
            .map_or(0, |at| f.end.saturating_sub(at))
    };
    log(format_args!(
        "Boot KC room: __TEXT {:#x}, __TEXT_EXEC {:#x}, __DATA_CONST {:#x}, __DATA {:#x}",
        room(&free[0]),
        room(&free[1]),
        room(&free[2]),
        room(&free[3])
    ));

    // Lay each kext's segments in the tails.
    let mut parsed = Vec::with_capacity(kexts.len());
    for ki in kexts {
        let k = parse(ki)?;
        let mut p = Placement {
            segs: Vec::new(),
            load_addr: 0,
            code_size: 0,
            kmod_addr: 0,
        };
        let (mut lo_va, mut hi_va) = (u64::MAX, 0);
        for s in mapped(&k) {
            let name = collseg_name(&s.name).ok_or_else(|| {
                Error::Kext(
                    ki.id.into(),
                    KextError::Place("it has a segment no collection holds"),
                )
            })?;
            let f = free
                .iter_mut()
                .find(|f| f.name == name)
                .ok_or(bad("no such segment"))?;
            // Its contents, not the linker's whole pages: the tails are
            // smaller than a page, and a copy past them would overwrite what
            // follows.
            let va = f
                .next
                .checked_next_multiple_of(PAGE_4K)
                .and_then(|at| at.checked_add(s.fileoff % PAGE_4K));
            let (va, end) = match va.and_then(|va| Some((va, va.checked_add(s.extent)?))) {
                Some((va, end)) if end <= f.end => (va, end),
                _ => return Err(Error::Kext(ki.id.into(), no_room(name))),
            };
            f.next = end;
            p.segs.push(Seg {
                fileoff: s.fileoff,
                filesize: s.filesize.min(s.extent),
                vmsize: s.extent,
                pos: va - lo,
                va,
            });
            lo_va = lo_va.min(va);
            hi_va = hi_va.max(end);
        }
        let id = ki.id;
        p.load_addr = place_off(&p, 0)
            .ok_or_else(|| Error::Kext(id.into(), KextError::Place("its header is not placed")))?
            .0;
        p.code_size = hi_va - lo_va;
        p.kmod_addr = place_off(&p, k.kmod_info)
            .filter(|_| place_off(&p, k.kmod_info + KMOD_INFO_FIELDS - 1).is_some())
            .ok_or_else(|| Error::Kext(id.into(), KMOD_INFO_OUTSIDE))?
            .0;
        parsed.push((ki, k, p));
    }

    // Every placed kext's exports, unslid, and as Boot-KC targets for binds
    // between them.
    let mut exports: BTreeMap<String, u64> = BTreeMap::new();
    for (_, k, p) in &parsed {
        for (name, value) in k.exports() {
            if let Some((va, _)) = place_off(p, value) {
                exports.entry(name).or_insert(va);
            }
        }
    }
    let targets: BTreeMap<String, u64> = exports
        .iter()
        .map(|(n, &va)| (n.clone(), va - lo))
        .collect();

    let own = Own { level: 0, base: lo };
    let mut fx = Vec::new();
    let mut placed = Vec::with_capacity(parsed.len());
    let mut dicts = Vec::with_capacity(parsed.len());
    for (ki, k, p) in &parsed {
        let id = ki.id;
        place_one(kc, p, k, ki.exe).map_err(|e| Error::Kext(id.into(), e))?;
        fx.extend(
            kext_fixups(p, k, symbols, &targets, lo, own).map_err(|e| Error::Kext(id.into(), e))?,
        );
        add_fileset_entry(kc, lo, id, p.load_addr)?;
        dicts.push(
            prelink_dict(ki.info, p.load_addr, p.code_size, p.kmod_addr)
                .map_err(|e| Error::Kext(id.into(), e))?,
        );
        log(format_args!(
            "Boot KC: kext {id} at {:#x}, {:#x} bytes, kmod {:#x}",
            p.load_addr, p.code_size, p.kmod_addr
        ));
        placed.push(Placed {
            id: id.into(),
            base: p.load_addr,
            size: p.code_size,
        });
    }
    join_chains(kc, fx)?;
    let pi = h
        .segments
        .iter()
        .find(|s| s.name == "__PRELINK_INFO")
        .ok_or(Error::NoPrelinkArray)?;
    insert_prelink(kc, (pi.fileoff, pi.filesize), &dicts).map_err(|e| match e {
        Error::NoRoom => bad("its prelink info has no room left for the kexts' dictionaries"),
        e => e,
    })?;
    Ok((placed, exports))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A collection of one 32 KiB `__DATA` segment at 0x4000 (two 16 KiB
    /// pages) whose chained fixups, at 0xc000, start page 0 at 0x10 and
    /// leave page 1 without a chain; page 0's chain is 0x4010 -> 0x4020.
    fn collection() -> Vec<u8> {
        let mut kc = vec![0u8; 0x10000];
        put(&mut kc, 0, &0xfeed_facfu32.to_le_bytes());
        put(&mut kc, 16, &2u32.to_le_bytes());
        put(&mut kc, 20, &(72u32 + 16).to_le_bytes());
        // LC_SEGMENT_64 __DATA
        put(&mut kc, 32, &LC_SEGMENT_64.to_le_bytes());
        put(&mut kc, 36, &72u32.to_le_bytes());
        put(&mut kc, 40, b"__DATA");
        put(&mut kc, 56, &0x4000u64.to_le_bytes()); // vmaddr
        put(&mut kc, 64, &0x8000u64.to_le_bytes()); // vmsize
        put(&mut kc, 72, &0x4000u64.to_le_bytes()); // fileoff
        put(&mut kc, 80, &0x8000u64.to_le_bytes()); // filesize
        // LC_DYLD_CHAINED_FIXUPS
        put(&mut kc, 104, &LC_DYLD_CHAINED_FIXUPS.to_le_bytes());
        put(&mut kc, 108, &16u32.to_le_bytes());
        put(&mut kc, 112, &0xc000u32.to_le_bytes());
        put(&mut kc, 116, &0x100u32.to_le_bytes());
        // dyld_chained_fixups_header: starts at +0x20
        put(&mut kc, 0xc004, &0x20u32.to_le_bytes());
        // starts_in_image: one segment, its starts at +8 from the image's
        put(&mut kc, 0xc020, &1u32.to_le_bytes());
        put(&mut kc, 0xc024, &8u32.to_le_bytes());
        let s = 0xc028;
        put(&mut kc, s, &26u32.to_le_bytes());
        put(&mut kc, s + 4, &0x4000u16.to_le_bytes());
        put(&mut kc, s + 6, &KC_POINTER_FORMAT.to_le_bytes());
        put(&mut kc, s + 8, &0x4000u64.to_le_bytes());
        put(&mut kc, s + 20, &2u16.to_le_bytes());
        put(&mut kc, s + 22, &0x10u16.to_le_bytes());
        put(&mut kc, s + 24, &START_NONE.to_le_bytes());
        put(&mut kc, 0x4010, &(0x111u64 | (4 << 51)).to_le_bytes());
        put(&mut kc, 0x4020, &0x222u64.to_le_bytes());
        kc
    }

    fn word(kc: &[u8], at: usize) -> u64 {
        u64_at(kc, at).unwrap()
    }

    #[test]
    fn joins_a_pages_chain_and_starts_an_empty_one() {
        let mut kc = collection();
        join_chains(
            &mut kc,
            vec![(0x8008, 0x333), (0x4108, 0x555), (0x4100, 0x444)],
        )
        .unwrap();
        // The page's last slot now leads to the kext's first, which leads on.
        assert_eq!(word(&kc, 0x4010), 0x111 | (4 << 51));
        assert_eq!(word(&kc, 0x4020), 0x222 | (((0x4100 - 0x4020) / 4) << 51));
        assert_eq!(word(&kc, 0x4100), 0x444 | (2 << 51));
        assert_eq!(word(&kc, 0x4108), 0x555);
        // Page 1 had no chain: it starts with the kext's slot.
        assert_eq!(u16_at(&kc, 0xc028 + 24), Some(8));
        assert_eq!(word(&kc, 0x8008), 0x333);
    }

    #[test]
    fn refuses_a_slot_before_the_pages_chain_ends() {
        let mut kc = collection();
        assert!(join_chains(&mut kc, vec![(0x4018, 0x444)]).is_err());
    }

    #[test]
    fn refuses_a_slot_outside_the_chained_segments() {
        let mut kc = collection();
        assert!(join_chains(&mut kc, vec![(0x100, 0x444)]).is_err());
    }

    #[test]
    fn refuses_a_slot_before_its_segments_chained_fixup_pages() {
        // The table says the segment's pages start past the slot, which its
        // load command puts in the segment: an error, not a wrapped page.
        let mut kc = collection();
        put(&mut kc, 0xc028 + 8, &0x6000u64.to_le_bytes());
        assert_eq!(
            join_chains(&mut kc, vec![(0x4100, 0x444)]),
            Err(Error::BootKc(
                "a kext slot is outside its segment's chained-fixup pages"
            ))
        );
    }

    #[test]
    fn refuses_a_members_load_commands_that_overrun() {
        let truncated = "a fileset member's load commands are truncated";
        // A segment that claims a section its command has no room for.
        let mut kc = collection();
        put(&mut kc, 32 + 64, &1u32.to_le_bytes());
        assert_eq!(
            member_segments(&kc, 0).err(),
            Some(Error::BootKc(truncated))
        );
        // A command of size 0, which would be read again and again.
        let mut kc = collection();
        put(&mut kc, 16, &u32::MAX.to_le_bytes());
        put(&mut kc, 36, &0u32.to_le_bytes());
        assert_eq!(
            member_segments(&kc, 0).err(),
            Some(Error::BootKc(truncated))
        );
        // A member header past the collection.
        assert_eq!(
            member_segments(&kc, u64::MAX).err(),
            Some(Error::BootKc(truncated))
        );
    }

    #[test]
    fn adds_a_fileset_entry() {
        let mut kc = collection();
        add_fileset_entry(
            &mut kc,
            0xffff_0000_0000_0000,
            "org.example.k",
            0xffff_0000_0000_9000,
        )
        .unwrap();
        assert_eq!(u32_at(&kc, 16), Some(3));
        let at = 32 + 88;
        assert_eq!(u32_at(&kc, at), Some(LC_FILESET_ENTRY));
        assert_eq!(u32_at(&kc, at + 4), Some(48));
        assert_eq!(u32_at(&kc, 20), Some(88 + 48));
        assert_eq!(u64_at(&kc, at + 8), Some(0xffff_0000_0000_9000));
        assert_eq!(u64_at(&kc, at + 16), Some(0x9000));
        assert_eq!(&kc[at + 32..at + 45], b"org.example.k");
        // The header has no room past bytes that are not zero.
        let mut full = collection();
        put(&mut full, 32 + 88 + 40, &[1]);
        assert!(add_fileset_entry(&mut full, 0, "org.example.k", 0x9000).is_err());
    }

    #[test]
    fn refuses_an_early_kext_whose_identifier_is_taken() {
        let mut kc = collection();
        add_fileset_entry(&mut kc, 0, "org.example.member", 0x9000).unwrap();
        let h = Header::parse(&kc).unwrap();
        let kext = |id| KextInput {
            id,
            info: b"",
            exe: b"",
        };
        let taken = |id: &str, why| Err(Error::Kext(id.into(), KextError::Place(why)));
        assert_eq!(
            refuse_taken_ids(&h, &[kext("org.example.member")], &[]),
            taken(
                "org.example.member",
                "the Boot KC already has an entry with its identifier"
            )
        );
        let another = "another kext under Kernel.Add has its identifier";
        assert_eq!(
            refuse_taken_ids(&h, &[kext("org.example.a"), kext("org.example.a")], &[]),
            taken("org.example.a", another)
        );
        assert_eq!(
            refuse_taken_ids(&h, &[kext("org.example.a")], &[kext("org.example.a")]),
            taken("org.example.a", another)
        );
        assert_eq!(
            refuse_taken_ids(&h, &[kext("org.example.a")], &[kext("org.example.b")]),
            Ok(())
        );
    }

    /// A segment of a test member: its name, address and size, and its one
    /// section's address and size, if it has one.
    type TestSeg<'a> = (&'a str, u64, u64, Option<(u64, u64)>);

    /// Writes a fileset member's header at file offset `at` of `kc`, a
    /// collection linked at 0, with these segments, and adds its fileset
    /// entry as `id`.
    fn member(kc: &mut [u8], id: &str, at: usize, segs: &[TestSeg<'_>]) {
        let mut c = Vec::new();
        for &(name, va, vs, sect) in segs {
            let size = SEGMENT_SIZE + SECTION_SIZE * usize::from(sect.is_some());
            let mut cmd = vec![0u8; size];
            put(&mut cmd, 0, &LC_SEGMENT_64.to_le_bytes());
            put(&mut cmd, 4, &(size as u32).to_le_bytes());
            put(&mut cmd, 8, name.as_bytes());
            put(&mut cmd, 24, &va.to_le_bytes());
            put(&mut cmd, 32, &vs.to_le_bytes());
            if let Some((addr, len)) = sect {
                put(&mut cmd, 64, &1u32.to_le_bytes());
                put(&mut cmd, SEGMENT_SIZE + 32, &addr.to_le_bytes());
                put(&mut cmd, SEGMENT_SIZE + 40, &len.to_le_bytes());
            }
            c.extend(cmd);
        }
        put(kc, at, &0xfeed_facfu32.to_le_bytes());
        put(kc, at + 16, &(segs.len() as u32).to_le_bytes());
        put(kc, at + 20, &(c.len() as u32).to_le_bytes());
        put(kc, at + 32, &c);
        add_fileset_entry(kc, 0, id, at as u64).unwrap();
    }

    #[test]
    fn measures_the_used_part_of_a_segment() {
        let mut kc = collection();
        // A member whose __DATA the linker rounded to 0x4000 bytes holds
        // 0x123 bytes of sections, and a second segment has no sections.
        member(
            &mut kc,
            "org.example.m",
            0x200,
            &[
                ("__DATA", 0x4000, 0x4000, Some((0x4000, 0x123))),
                ("__DATA_X", 0x8000, 0x800, None),
            ],
        );
        let h = Header::parse(&kc).unwrap();
        // Its sections end it, not its size; a segment with none ends at its
        // size.
        assert_eq!(used_end(&kc, 0, &h, 0x4000, 0xc000), Ok(0x8800));
        assert_eq!(used_end(&kc, 0, &h, 0x4000, 0x8000), Ok(0x4123));
        // A byte that isn't zero past them is used too.
        put(&mut kc, 0x6000, &[1]);
        assert_eq!(used_end(&kc, 0, &h, 0x4000, 0x8000), Ok(0x6001));
        // A range past the collection is an error.
        assert!(used_end(&kc, 0, &h, 0x4000, 0x20000).is_err());
    }

    #[test]
    fn finds_where_kext_code_may_go() {
        // The kernel's code at the segment's start: the kexts' follows its
        // __LAST.
        let mut kc = collection();
        member(
            &mut kc,
            "com.apple.kernel",
            0x200,
            &[
                ("__TEXT_EXEC", 0x4000, 0x2000, None),
                ("__LAST", 0x6000, 0x1000, None),
            ],
        );
        let h = Header::parse(&kc).unwrap();
        assert_eq!(
            kext_text_exec(&kc, &h, (0x4000, 0xc000)),
            Ok((0x7000, 0xc000))
        );
        // The kernel's code after the kexts', as on macOS 26: the kexts' is
        // what comes before it.
        let mut kc = collection();
        member(
            &mut kc,
            "com.apple.kernel",
            0x200,
            &[
                ("__TEXT_EXEC", 0x8000, 0x3000, None),
                ("__LAST", 0xb000, 0x1000, None),
            ],
        );
        let h = Header::parse(&kc).unwrap();
        assert_eq!(
            kext_text_exec(&kc, &h, (0x4000, 0xc000)),
            Ok((0x4000, 0x8000))
        );
        // A collection without a kernel.
        let kc = collection();
        let h = Header::parse(&kc).unwrap();
        assert_eq!(
            kext_text_exec(&kc, &h, (0x4000, 0xc000)),
            Err(Error::BootKc("the Boot KC has no com.apple.kernel"))
        );
    }

    /// A kext to place early, as the static linker lays one out, its
    /// segments 16 KiB apart: `__TEXT` with its header and load commands
    /// and a 0x20-byte section after them; `__TEXT_EXEC` with `export` at 0x4000, an `adrp` to its
    /// `__DATA_CONST` page and a `ret`; `__DATA_CONST` with a rebase to
    /// 0x4000 and a bind to `_IOLog`, chained; `__DATA` with its
    /// `kmod_info`; and `__LINKEDIT` with the chained fixups, the import and
    /// the symbols.
    fn early_kext(export: &str) -> Vec<u8> {
        const LINKEDIT: usize = 0x10000;
        let mut d = vec![0u8; LINKEDIT + 0x100];
        for (at, v) in [
            (0, 0xfeed_facfu32),
            (4, 0x0100_000c),
            (8, 0x8000_0002),
            (12, 11),
        ] {
            put(&mut d, at, &v.to_le_bytes());
        }
        let segs = [
            ("__TEXT", 0x0u64, 1u32, "__cstring", 0x400u64, 0x20u64),
            ("__TEXT_EXEC", 0x4000, 5, "__text", 0x4000, 0x10),
            ("__DATA_CONST", 0x8000, 1, "__const", 0x8000, 0x10),
            ("__DATA", 0xc000, 3, "__data", 0xc000, 0xc4),
        ];
        let mut at = 32;
        for (name, va, prot, sect, addr, len) in segs {
            put(&mut d, at, &LC_SEGMENT_64.to_le_bytes());
            put(&mut d, at + 4, &152u32.to_le_bytes());
            put(&mut d, at + 8, name.as_bytes());
            for (o, v) in [(24, va), (32, 0x4000), (40, va), (48, 0x4000)] {
                put(&mut d, at + o, &v.to_le_bytes());
            }
            for (o, v) in [(56, prot), (60, prot), (64, 1)] {
                put(&mut d, at + o, &v.to_le_bytes());
            }
            put(&mut d, at + 72, sect.as_bytes());
            put(&mut d, at + 88, name.as_bytes());
            put(&mut d, at + 104, &addr.to_le_bytes());
            put(&mut d, at + 112, &len.to_le_bytes());
            put(&mut d, at + 120, &(addr as u32).to_le_bytes());
            at += 152;
        }
        put(&mut d, at, &LC_SEGMENT_64.to_le_bytes());
        put(&mut d, at + 4, &72u32.to_le_bytes());
        put(&mut d, at + 8, b"__LINKEDIT");
        for (o, v) in [(24, 0x10000u64), (32, 0x4000), (40, 0x10000), (48, 0x100)] {
            put(&mut d, at + o, &v.to_le_bytes());
        }
        put(&mut d, at + 60, &1u32.to_le_bytes());
        at += 72;
        let le = LINKEDIT as u32;
        for (o, v) in [(0, LC_DYLD_CHAINED_FIXUPS), (4, 16), (8, le), (12, 0x80)] {
            put(&mut d, at + o, &v.to_le_bytes());
        }
        at += 16;
        let symtab = [
            (0, 0x2u32),
            (4, 24),
            (8, le + 0x80),
            (12, 2),
            (16, le + 0xa0),
            (20, 0x20),
        ];
        for (o, v) in symtab {
            put(&mut d, at + o, &v.to_le_bytes());
        }
        at += 24;
        put(&mut d, 16, &7u32.to_le_bytes());
        put(&mut d, 20, &(at as u32 - 32).to_le_bytes());
        // adrp x0, the __DATA_CONST page 4 pages on; ret.
        put(&mut d, 0x4000, &0x9000_0020u32.to_le_bytes());
        put(&mut d, 0x4004, &0xd65f_03c0u32.to_le_bytes());
        // A rebase to the export, then a bind to import 0, 8 bytes on.
        put(&mut d, 0x8000, &(0x4000u64 | 2 << 51).to_le_bytes());
        put(&mut d, 0x8008, &(1u64 << 62).to_le_bytes());
        // The chained fixups: their header, the starts of the five segments
        // with only __DATA_CONST's set, one flat-lookup import.
        let l = LINKEDIT;
        for (o, v) in [(4, 0x20u32), (8, 0x60), (12, 0x68), (16, 1), (20, 1)] {
            put(&mut d, l + o, &v.to_le_bytes());
        }
        put(&mut d, l + 0x20, &5u32.to_le_bytes());
        put(&mut d, l + 0x20 + 4 + 4 * 2, &0x20u32.to_le_bytes());
        put(&mut d, l + 0x40, &24u32.to_le_bytes());
        put(&mut d, l + 0x44, &0x4000u16.to_le_bytes());
        put(&mut d, l + 0x46, &7u16.to_le_bytes());
        put(&mut d, l + 0x48, &0x8000u64.to_le_bytes());
        put(&mut d, l + 0x54, &1u16.to_le_bytes());
        put(&mut d, l + 0x60, &(0xfeu32 | 1 << 9).to_le_bytes());
        put(&mut d, l + 0x68, b"\0_IOLog\0");
        // _kmod_info at 0xc000 and the export at 0x4000.
        for (i, (strx, value)) in [(1u32, 0xc000u64), (12, 0x4000)].into_iter().enumerate() {
            let e = l + 0x80 + 16 * i;
            put(&mut d, e, &strx.to_le_bytes());
            put(&mut d, e + 4, &[0x0f, 1]);
            put(&mut d, e + 8, &value.to_le_bytes());
        }
        put(&mut d, l + 0xa0, b"\0_kmod_info\0");
        put(&mut d, l + 0xac, export.as_bytes());
        d
    }

    /// A Boot KC linked at 0: `__TEXT` to 0x8000, `__TEXT_EXEC` to 0x18000,
    /// `__DATA_CONST` to 0x20000, `__DATA` to 0x28000, its prelink info to
    /// 0x30000, and `__LINKEDIT` with its chained fixups. The kernel's code
    /// starts `__TEXT_EXEC` and its `__LAST` ends at 0xd000. A member,
    /// com.example.apple, has 0x100 bytes of code there, `data_const` bytes
    /// of `__DATA_CONST`, whose first page has a chain of two slots from
    /// 0x18010, and 0x30 bytes of `__DATA`.
    fn boot_kc(data_const: u64) -> Vec<u8> {
        let mut kc = vec![0u8; 0x40000];
        let segs = [
            ("__TEXT", 0x0u64, 0x8000u64, 1u32),
            ("__TEXT_EXEC", 0x8000, 0x10000, 5),
            ("__DATA_CONST", 0x18000, 0x8000, 1),
            ("__DATA", 0x20000, 0x8000, 3),
            ("__PRELINK_INFO", 0x28000, 0x8000, 3),
            ("__LINKEDIT", 0x30000, 0x10000, 1),
        ];
        let mut at = 32;
        for (name, va, vs, prot) in segs {
            put(&mut kc, at, &LC_SEGMENT_64.to_le_bytes());
            put(&mut kc, at + 4, &72u32.to_le_bytes());
            put(&mut kc, at + 8, name.as_bytes());
            for (o, v) in [(24, va), (32, vs), (40, va), (48, vs)] {
                put(&mut kc, at + o, &v.to_le_bytes());
            }
            put(&mut kc, at + 56, &prot.to_le_bytes());
            put(&mut kc, at + 60, &prot.to_le_bytes());
            at += 72;
        }
        for (o, v) in [
            (0, LC_DYLD_CHAINED_FIXUPS),
            (4, 16),
            (8, 0x30000),
            (12, 0x100),
        ] {
            put(&mut kc, at + o, &v.to_le_bytes());
        }
        at += 16;
        put(&mut kc, 0, &0xfeed_facfu32.to_le_bytes());
        put(&mut kc, 12, &12u32.to_le_bytes());
        put(&mut kc, 16, &7u32.to_le_bytes());
        put(&mut kc, 20, &(at as u32 - 32).to_le_bytes());
        member(
            &mut kc,
            "com.apple.kernel",
            0x1000,
            &[
                ("__TEXT_EXEC", 0x8000, 0x4000, None),
                ("__LAST", 0xc000, 0x1000, None),
            ],
        );
        member(
            &mut kc,
            "com.example.apple",
            0x1800,
            &[
                ("__TEXT_EXEC", 0xd000, 0x1000, Some((0xd000, 0x100))),
                ("__DATA_CONST", 0x18000, 0x4000, Some((0x18000, data_const))),
                ("__DATA", 0x20000, 0x1000, Some((0x20000, 0x30))),
            ],
        );
        put(&mut kc, 0x18010, &(0x111u64 | 4 << 51).to_le_bytes());
        put(&mut kc, 0x18020, &0x222u64.to_le_bytes());
        // The chained fixups: six segments, __DATA_CONST's and __DATA's
        // starts set, each two 16 KiB pages.
        let t = 0x30000;
        put(&mut kc, t + 4, &0x20u32.to_le_bytes());
        put(&mut kc, t + 0x20, &6u32.to_le_bytes());
        put(&mut kc, t + 0x20 + 4 + 4 * 2, &0x20u32.to_le_bytes());
        put(&mut kc, t + 0x20 + 4 + 4 * 3, &0x40u32.to_le_bytes());
        for (s, seg_off, first) in [
            (t + 0x40, 0x18000u64, 0x10u16),
            (t + 0x60, 0x20000, START_NONE),
        ] {
            put(&mut kc, s, &26u32.to_le_bytes());
            put(&mut kc, s + 4, &0x4000u16.to_le_bytes());
            put(&mut kc, s + 6, &KC_POINTER_FORMAT.to_le_bytes());
            put(&mut kc, s + 8, &seg_off.to_le_bytes());
            put(&mut kc, s + 20, &2u16.to_le_bytes());
            put(&mut kc, s + 22, &first.to_le_bytes());
            put(&mut kc, s + 24, &START_NONE.to_le_bytes());
        }
        put(
            &mut kc,
            0x28000,
            b"<dict><key>_PrelinkInfoDictionary</key><array><dict>APPLE</dict></array></dict>",
        );
        kc
    }

    fn info(id: &str) -> String {
        format!("<dict><key>CFBundleIdentifier</key><string>{id}</string></dict>")
    }

    #[test]
    fn places_two_kexts_in_the_tails() {
        let mut kc = boot_kc(0x1010);
        let (a, b) = (early_kext("_a_fn"), early_kext("_b_fn"));
        let (info_a, info_b) = (info("org.example.a"), info("org.example.b"));
        let kexts = [
            KextInput {
                id: "org.example.a",
                info: info_a.as_bytes(),
                exe: &a,
            },
            KextInput {
                id: "org.example.b",
                info: info_b.as_bytes(),
                exe: &b,
            },
        ];
        let mut symbols = BTreeMap::new();
        symbols.insert("_IOLog".to_string(), 0x8100u64);
        let mut lines = Vec::new();
        let (placed, exports) = inject(&mut kc, 0, &kexts, &symbols, &mut |a| {
            lines.push(a.to_string());
        })
        .unwrap();

        // Each segment goes in its tail from the first 4 KiB boundary past
        // what is used, the second kext's after the first's.
        assert_eq!(
            lines[0],
            "Boot KC room: __TEXT 0x6000, __TEXT_EXEC 0xa000, __DATA_CONST 0x6000, __DATA 0x7000"
        );
        let span = 0x210c4 - 0x2000;
        assert_eq!(
            placed
                .iter()
                .map(|p| (p.id.as_str(), p.base, p.size))
                .collect::<Vec<_>>(),
            [
                ("org.example.a", 0x2000, span),
                ("org.example.b", 0x3000, span)
            ]
        );
        assert_eq!(exports.get("_a_fn"), Some(&0xe000));
        assert_eq!(exports.get("_b_fn"), Some(&0xf000));
        // Each kext's adrp reaches its own __DATA_CONST page, 12 pages on.
        assert_eq!(u32_at(&kc, 0xe000), Some(0x9000_0060));
        assert_eq!(u32_at(&kc, 0xf000), Some(0x9000_0060));
        // Its header gives its placed addresses; its kmod_info its base and
        // span.
        assert_eq!(u64_at(&kc, 0x2000 + 32 + 24), Some(0x2000));
        assert_eq!(u64_at(&kc, 0x2000 + 32 + 152 + 24), Some(0xe000));
        assert_eq!(u64_at(&kc, 0x21000 + 0x9c), Some(0x2000));
        assert_eq!(u64_at(&kc, 0x21000 + 0xa4), Some(span));

        // The page's chain runs on from its last slot through both kexts'
        // slots: rebases to their code and binds to _IOLog, at level 0.
        assert_eq!(u16_at(&kc, 0x30040 + 22), Some(0x10));
        assert_eq!(word(&kc, 0x18010), 0x111 | 4 << 51);
        assert_eq!(word(&kc, 0x18020), 0x222 | ((0x1a000 - 0x18020) / 4) << 51);
        assert_eq!(word(&kc, 0x1a000), 0xe000 | 2 << 51);
        assert_eq!(word(&kc, 0x1a008), 0x8100 | ((0x1b000 - 0x1a008) / 4) << 51);
        assert_eq!(word(&kc, 0x1b000), 0xf000 | 2 << 51);
        assert_eq!(word(&kc, 0x1b008), 0x8100);

        // A fileset entry for each, and their prelink dictionaries ahead of
        // the collection's own.
        let h = Header::parse(&kc).unwrap();
        let added: Vec<_> = h.entries[2..]
            .iter()
            .map(|e| (e.id.as_str(), e.vmaddr))
            .collect();
        assert_eq!(
            added,
            [("org.example.a", 0x2000), ("org.example.b", 0x3000)]
        );
        let text = core::str::from_utf8(&kc[0x28000..0x29000]).unwrap();
        let (pa, pb, apple) = (
            text.find("org.example.a").unwrap(),
            text.find("org.example.b").unwrap(),
            text.find("APPLE").unwrap(),
        );
        assert!(pa < pb && pb < apple, "{text}");
        assert!(text.contains("<key>_PrelinkExecutableLoadAddr</key><integer>8192</integer>"));
    }

    #[test]
    fn refuses_a_kext_a_tail_has_no_room_for() {
        // The member's __DATA_CONST leaves nothing past its last 4 KiB
        // boundary: the kext is refused and the collection left as it was.
        let mut kc = boot_kc(0x7f00);
        let before = kc.clone();
        let a = early_kext("_a_fn");
        let info_a = info("org.example.a");
        let kexts = [KextInput {
            id: "org.example.a",
            info: info_a.as_bytes(),
            exe: &a,
        }];
        let Err(e) = inject(&mut kc, 0, &kexts, &BTreeMap::new(), &mut |_| {}) else {
            panic!("the kext was placed");
        };
        assert_eq!(
            e.to_string(),
            "kext org.example.a: the Boot KC's __DATA_CONST has no room left for it"
        );
        assert!(kc == before);
    }

    #[test]
    fn finds_a_members_segment() {
        let kc = collection();
        assert_eq!(
            member_segment(&kc, 0, "__DATA").unwrap(),
            Some((0x4000, 0x8000))
        );
        assert_eq!(member_segment(&kc, 0, "__TEXT").unwrap(), None);
    }
}
