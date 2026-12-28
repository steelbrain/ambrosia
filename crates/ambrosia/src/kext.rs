//! A kext Ambrosia places into a kernel collection: an `MH_KEXT_BUNDLE` arm64e
//! Mach-O built against the macOS SDK's Kernel.framework alone, with chained
//! fixups and flat-namespace binds for its KPI imports. This reads its
//! segments, its `kmod_info`, and its fixups, so [`crate::auxkc`] can copy it
//! into the collection, resolve its imports against the collection's kernel
//! symbol table, and make its pointers right (docs/boot-process.md,
//! "Placing the kexts").
//!
//! The fixups are `DYLD_CHAINED_PTR_ARM64E_KERNEL` (stride 4): every pointer
//! carries its auth key, diversity and address-diversity bit inline, and a
//! `next` delta to the following fixup. Any other chained-fixup form is
//! refused.

use crate::bytes;
use crate::macho::{
    LC_CODE_SIGNATURE, LC_DATA_IN_CODE, LC_DYLD_CHAINED_FIXUPS, LC_DYLD_EXPORTS_TRIE,
    LC_FILESET_ENTRY, LC_FUNCTION_STARTS, LC_SEGMENT_64, LC_SEGMENT_SPLIT_INFO, LC_SYMTAB,
    LC_UNIXTHREAD, MH_KEXT_BUNDLE, MH_MAGIC_64,
};
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

/// What can go wrong while parsing a kext.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Not a 64-bit little-endian Mach-O.
    BadMagic,
    /// A universal binary without an arm64e slice within the file
    /// ([`arm64e_slice`] takes the slice of one that has it).
    Universal,
    /// A Mach-O for another architecture than arm64e, the one kernel code
    /// on Apple silicon is built for.
    NotArm64e(Arch),
    /// Not an `MH_KEXT_BUNDLE`.
    NotKext,
    /// A load command or table runs past the file.
    Truncated,
    /// A load command shorter than what it holds: under 8 bytes, an
    /// `LC_SEGMENT_64` too short for its sections, or a command whose
    /// offsets placing the kext rewrites too short for them.
    ShortCommand,
    /// The header's `sizeofcmds` is not what the load commands take: the
    /// header's value, and the commands' total size. The kernel and the
    /// handover read the placed header by it.
    CommandsSize {
        /// The header's `sizeofcmds`.
        sizeofcmds: u64,
        /// What the load commands take.
        commands: u64,
    },
    /// A load command no kext has, which the message names: an
    /// `LC_UNIXTHREAD`, an entry point, or an `LC_FILESET_ENTRY`, a member
    /// of a set of files. The static linker writes neither in a kext.
    NotKextCommand(&'static str),
    /// Two segments with contents whose bytes overlap in the file, in file
    /// order. Placing the kext copies each segment's bytes to a place of its
    /// own and finds the segment an offset is in by file offset, so the
    /// segments' file ranges must be apart.
    Overlap {
        /// The segment that starts first in the file.
        first: String,
        /// The one that starts in it.
        second: String,
    },
    /// The Mach-O header and load commands don't lie in the file bytes of a
    /// segment at file offset 0, from which placing the kext copies them.
    HeaderOutside,
    /// A segment whose bytes run past the file, whose file size exceeds its
    /// memory size, or whose end is past the end of the address space.
    BadSegment,
    /// A segment that takes memory but has no bytes in the file: its name
    /// and its memory size. The Auxiliary KC reserves memory for a kext's
    /// segments with contents, each with its zero-fill tail, so a segment
    /// that is all zero-fill would get none, and the kext's references to it
    /// would land outside it.
    NoContents {
        /// The segment's name.
        segment: String,
        /// Its memory size.
        vmsize: u64,
    },
    /// A segment with contents, other than `__LINKEDIT`, whose file offset
    /// is not its address. Placing the kext finds the segment a fixup's
    /// offset falls in by file offset, while the fixups and the `adrp`s
    /// count in addresses, so the two must agree.
    FileOffset {
        /// The segment's name.
        segment: String,
        /// Its file offset.
        fileoff: u64,
        /// Its address, from the kext's base.
        vmaddr: u64,
    },
    /// A segment with contents, other than `__LINKEDIT`, whose address is
    /// not on a 4 KiB boundary. The Auxiliary KC puts each segment on a
    /// 16 KiB boundary and re-encodes only each `adrp`'s page, so the low 12
    /// bits of every address in a segment must stay as they are.
    Unaligned {
        /// The segment's name.
        segment: String,
        /// Its address, from the kext's base.
        vmaddr: u64,
    },
    /// A chained fixup's slot, at this offset from the kext's base, that is
    /// not 4-byte aligned. The collection's chains count the distance from
    /// one slot to the next in 4-byte strides.
    UnalignedSlot(u64),
    /// An `LC_DATA_IN_CODE` range that runs past the end of the executable.
    DataInCodeOutside {
        /// The range's offset from the kext's base.
        at: u64,
        /// Its length in bytes.
        len: u64,
    },
    /// A chained-fixup page start Ambrosia doesn't handle (multi-start).
    MultiStart,
    /// A chained-fixup form Ambrosia doesn't handle, which the message names.
    /// It reads only what the static linker writes for a kext: 4-byte imports
    /// with plain names, `DYLD_CHAINED_PTR_ARM64E_KERNEL` pointers, and no
    /// addends.
    Unsupported(&'static str),
    /// No `_kmod_info` symbol, or no symbol table to find it in.
    NoKmodInfo,
    /// No `LC_DYLD_CHAINED_FIXUPS`, so no fixups to apply.
    NoFixups,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::BadMagic => f.write_str("the executable is not a 64-bit little-endian Mach-O"),
            Error::Universal => {
                f.write_str("the executable is a universal binary with no arm64e slice")
            }
            Error::NotArm64e(arch) => write!(f, "the executable is built for {arch}, not arm64e"),
            Error::NotKext => f.write_str("the executable is not a kext, an MH_KEXT_BUNDLE"),
            Error::Truncated => {
                f.write_str("a load command, table or name in the executable runs past its end")
            }
            Error::ShortCommand => {
                f.write_str("a load command in the executable is too short for what it holds")
            }
            Error::CommandsSize {
                sizeofcmds,
                commands,
            } => write!(
                f,
                "the executable's header gives its load commands {sizeofcmds} bytes, but they \
                 take {commands}"
            ),
            Error::NotKextCommand(cmd) => write!(
                f,
                "the executable has an {cmd} load command, which a kext doesn't have"
            ),
            Error::Overlap { first, second } => {
                write!(f, "segments {first} and {second} overlap in the executable")
            }
            Error::HeaderOutside => f.write_str(
                "the executable's header and load commands are not in a segment at file offset 0",
            ),
            Error::BadSegment => f.write_str(
                "a segment's contents run past the end of the executable or are larger than \
                 the segment, or the segment ends past the top of the address space",
            ),
            Error::NoContents { segment, vmsize } => write!(
                f,
                "segment {segment} takes {vmsize:#x} bytes of memory but has no contents in the \
                 executable; Ambrosia places only segments with contents"
            ),
            Error::FileOffset {
                segment,
                fileoff,
                vmaddr,
            } => write!(
                f,
                "segment {segment} is at file offset {fileoff:#x} but address {vmaddr:#x}; \
                 Ambrosia places only segments whose file offset is their address"
            ),
            Error::Unaligned { segment, vmaddr } => write!(
                f,
                "segment {segment} starts at {vmaddr:#x}, which is not on a 4 KiB boundary"
            ),
            Error::UnalignedSlot(at) => {
                write!(f, "a chained fixup's slot at {at:#x} is not 4-byte aligned")
            }
            Error::DataInCodeOutside { at, len } => write!(
                f,
                "the executable's data-in-code range at {at:#x}, {len} bytes long, runs past \
                 its end"
            ),
            Error::MultiStart => f.write_str(
                "a page of the executable's chained fixups has more than one chain start",
            ),
            Error::Unsupported(what) => write!(
                f,
                "the executable's chained fixups have {what}, which Ambrosia doesn't read"
            ),
            Error::NoKmodInfo => f.write_str("the executable has no _kmod_info symbol"),
            Error::NoFixups => f.write_str("the executable has no chained fixups"),
        }
    }
}

/// A Mach-O's architecture, as its header's CPU type and subtype give it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Arch {
    /// The CPU type.
    pub cputype: u32,
    /// The CPU subtype, without its capability bits, such as arm64e's
    /// pointer authentication ABI version, which say nothing of the
    /// architecture.
    pub subtype: u32,
}

const CPU_TYPE_ARM64: u32 = 0x0100_000c;
const CPU_TYPE_X86_64: u32 = 0x0100_0007;
const CPU_SUBTYPE_ARM64E: u32 = 2;
const CPU_SUBTYPE_MASK: u32 = 0xff00_0000;

/// A universal binary's magic, big-endian as all of its header is, with
/// 32-bit offsets and sizes (`fat_arch`, 20 bytes an entry) or 64-bit ones
/// (`fat_arch_64`, 32 bytes).
const FAT_MAGIC: u32 = 0xcafe_babe;
const FAT_MAGIC_64: u32 = 0xcafe_babf;

/// The big-endian `u32` at `at` in `d`, as a universal binary's header holds
/// it.
fn be32(d: &[u8], at: usize) -> Option<u32> {
    bytes::array(d, at).map(u32::from_be_bytes)
}

/// Whether `d` starts with a universal binary's magic.
fn is_universal(d: &[u8]) -> bool {
    matches!(be32(d, 0), Some(FAT_MAGIC | FAT_MAGIC_64))
}

/// The kext's arm64e Mach-O in `d`. A universal binary, which holds a Mach-O
/// for each architecture it was built for, as Xcode builds a kext for Intel
/// and Apple silicon Macs, gives its arm64e slice; any other file is given
/// as it is. A universal binary whose header names no arm64e slice within
/// the file is given as it is too, and [`Kext::parse`] refuses it.
pub fn arm64e_slice(d: &[u8]) -> &[u8] {
    let entry = match be32(d, 0) {
        Some(FAT_MAGIC) => 20,
        Some(FAT_MAGIC_64) => 32,
        _ => return d,
    };
    let count = be32(d, 4).unwrap_or(0) as usize;
    // Each entry must be in the file, so a count past it stops at its end.
    for at in (0..count).map_while(|i| i.checked_mul(entry)?.checked_add(8)) {
        let (Some(cputype), Some(subtype)) = (be32(d, at), be32(d, at + 4)) else {
            break;
        };
        if (cputype, subtype & !CPU_SUBTYPE_MASK) != (CPU_TYPE_ARM64, CPU_SUBTYPE_ARM64E) {
            continue;
        }
        let (offset, size) = if entry == 20 {
            (
                be32(d, at + 8).map(u64::from),
                be32(d, at + 12).map(u64::from),
            )
        } else {
            (
                bytes::array(d, at + 8).map(u64::from_be_bytes),
                bytes::array(d, at + 16).map(u64::from_be_bytes),
            )
        };
        let slice = offset.zip(size).and_then(|(offset, size)| {
            let start = usize::try_from(offset).ok()?;
            d.get(start..start.checked_add(usize::try_from(size).ok()?)?)
        });
        return slice.unwrap_or(d);
    }
    d
}

impl fmt::Display for Arch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.cputype, self.subtype) {
            (CPU_TYPE_ARM64, 0) => f.write_str("arm64"),
            (CPU_TYPE_ARM64, CPU_SUBTYPE_ARM64E) => f.write_str("arm64e"),
            (CPU_TYPE_X86_64, _) => f.write_str("x86_64"),
            (cputype, subtype) => write!(f, "CPU type {cputype:#x}, subtype {subtype:#x}"),
        }
    }
}

/// A segment to map, as the kext lays it out from its own base.
#[derive(Debug, Clone)]
pub struct Segment {
    /// The segment's name, such as `__TEXT` or `__DATA`.
    pub name: String,
    /// The virtual address the segment is mapped at, from the kext's base.
    pub vmaddr: u64,
    /// The size of the mapping in memory.
    pub vmsize: u64,
    /// The byte offset of the segment's contents in the file.
    pub fileoff: u64,
    /// The size of the segment's contents in the file.
    pub filesize: u64,
    /// The protection the segment starts with: read 1, write 2, execute 4.
    pub initprot: u32,
}

/// One pointer the collection's chained-fixup pass would normally make right.
/// `at` is the kext-relative offset of the 8-byte slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fixup {
    /// The kext-relative offset of the 8-byte pointer slot.
    pub at: u64,
    /// What the slot points at.
    pub kind: Kind,
}

/// What a [`Fixup`]'s slot resolves to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Points `target` bytes past the kext's base.
    Rebase {
        /// The byte offset from the kext's base.
        target: u64,
    },
    /// Points at the import of this index.
    Bind {
        /// The index into the kext's imports.
        ordinal: u32,
    },
    /// A signed pointer `target` bytes past the base.
    AuthRebase {
        /// The byte offset from the kext's base.
        target: u64,
        /// The arm64e signing key (0 IA, 1 IB, 2 DA, 3 DB).
        key: u8,
        /// Whether the signature blends in the slot's address.
        addr_div: bool,
        /// The signature's diversity.
        diversity: u16,
    },
    /// A signed pointer at the import of this index.
    AuthBind {
        /// The index into the kext's imports.
        ordinal: u32,
        /// The arm64e signing key (0 IA, 1 IB, 2 DA, 3 DB).
        key: u8,
        /// Whether the signature blends in the slot's address.
        addr_div: bool,
        /// The signature's diversity.
        diversity: u16,
    },
}

/// A parsed `MH_KEXT_BUNDLE`: its segments, fixups, imports and `kmod_info`.
#[derive(Debug, Clone)]
pub struct Kext<'a> {
    data: &'a [u8],
    /// The kext's segments, in load-command order.
    pub segments: Vec<Segment>,
    /// The kext's chained fixups, in order.
    pub fixups: Vec<Fixup>,
    /// The flat-namespace import symbol names, by ordinal.
    pub imports: Vec<String>,
    /// The kext-relative offset of `_kmod_info`.
    pub kmod_info: u64,
    /// The ranges of its code that `LC_DATA_IN_CODE` marks as data, as
    /// `(offset, length)` from the kext's base: sorted by offset, disjoint,
    /// none empty, and each within the executable. Placing the kext
    /// re-encodes no `adrp` in them, since a data word there can have an
    /// `adrp`'s bit pattern.
    pub data_in_code: Vec<(u64, u64)>,
    /// The symbol table's `(symoff, nsyms, stroff)`, for [`Kext::exports`].
    symtab: (usize, usize, usize),
}

/// The size of an `LC_SEGMENT_64` with no sections, and of each section.
const SEGMENT_SIZE: u64 = 72;
const SECTION_SIZE: u64 = 80;

/// The size of the load command `cmd`, at the least, as placing a kext reads
/// and rewrites its fields (`place::rewrite_sub_header`): `symtab_command`,
/// and `linkedit_data_command` for the tables it empties. Any command is at
/// least 8 bytes, its `cmd` and `cmdsize`.
fn least_size(cmd: u32) -> u64 {
    match cmd {
        LC_SEGMENT_64 => SEGMENT_SIZE,
        LC_SYMTAB => 24,
        LC_DYLD_CHAINED_FIXUPS
        | LC_FUNCTION_STARTS
        | LC_DATA_IN_CODE
        | LC_SEGMENT_SPLIT_INFO
        | LC_DYLD_EXPORTS_TRIE
        | LC_CODE_SIGNATURE => 16,
        _ => 8,
    }
}

// The integer at `at`, or `Truncated` if the file ends first.
fn u16_at(d: &[u8], at: usize) -> Result<u16, Error> {
    bytes::u16_at(d, at).ok_or(Error::Truncated)
}
fn u32_at(d: &[u8], at: usize) -> Result<u32, Error> {
    bytes::u32_at(d, at).ok_or(Error::Truncated)
}
fn u64_at(d: &[u8], at: usize) -> Result<u64, Error> {
    bytes::u64_at(d, at).ok_or(Error::Truncated)
}

/// The NUL-terminated string at `at`, without its NUL.
fn cstr_at(d: &[u8], at: usize) -> Result<&[u8], Error> {
    let s = d.get(at..).ok_or(Error::Truncated)?;
    let len = s.iter().position(|&b| b == 0).ok_or(Error::Truncated)?;
    Ok(&s[..len])
}

impl<'a> Kext<'a> {
    /// Parses the `MH_KEXT_BUNDLE` at the start of `d`.
    pub fn parse(d: &'a [u8]) -> Result<Kext<'a>, Error> {
        if is_universal(d) {
            return Err(Error::Universal);
        }
        if u32_at(d, 0).map_err(|_| Error::BadMagic)? != MH_MAGIC_64 {
            return Err(Error::BadMagic);
        }
        let arch = Arch {
            cputype: u32_at(d, 4)?,
            subtype: u32_at(d, 8)? & !CPU_SUBTYPE_MASK,
        };
        if (arch.cputype, arch.subtype) != (CPU_TYPE_ARM64, CPU_SUBTYPE_ARM64E) {
            return Err(Error::NotArm64e(arch));
        }
        if u32_at(d, 12)? != MH_KEXT_BUNDLE {
            return Err(Error::NotKext);
        }
        let ncmds = u32_at(d, 16)? as usize;
        let sizeofcmds = u64::from(u32_at(d, 20)?);
        let mut segments = Vec::new();
        let mut chained = None;
        let mut symtab = None;
        let mut data_in_code = Vec::new();
        let mut at = 32;
        for _ in 0..ncmds {
            let cmd = u32_at(d, at)?;
            let size = u32_at(d, at + 4)? as usize;
            if (size as u64) < least_size(cmd) {
                return Err(Error::ShortCommand);
            }
            if at + size > d.len() {
                return Err(Error::Truncated);
            }
            match cmd {
                LC_SEGMENT_64 => {
                    let nsects = u64::from(u32_at(d, at + 64)?);
                    if SEGMENT_SIZE + SECTION_SIZE * nsects > size as u64 {
                        return Err(Error::ShortCommand);
                    }
                    let name = d.get(at + 8..at + 24).ok_or(Error::Truncated)?;
                    let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
                    let s = Segment {
                        name: String::from_utf8_lossy(&name[..end]).into_owned(),
                        vmaddr: u64_at(d, at + 24)?,
                        vmsize: u64_at(d, at + 32)?,
                        fileoff: u64_at(d, at + 40)?,
                        filesize: u64_at(d, at + 48)?,
                        initprot: u32_at(d, at + 60)?,
                    };
                    // Placing the kext copies each segment's file bytes and
                    // reserves its memory size, so both must make sense.
                    let in_file = s.filesize == 0
                        || s.fileoff
                            .checked_add(s.filesize)
                            .is_some_and(|end| end <= d.len() as u64);
                    if !in_file || s.filesize > s.vmsize || s.vmaddr.checked_add(s.vmsize).is_none()
                    {
                        return Err(Error::BadSegment);
                    }
                    // The collection gives a segment memory for its bytes
                    // and its zero-fill tail, so one without bytes gets none.
                    if s.filesize == 0 && s.vmsize > 0 {
                        return Err(Error::NoContents {
                            segment: s.name,
                            vmsize: s.vmsize,
                        });
                    }
                    // The segments placed, those with contents but
                    // __LINKEDIT, are found by file offset and moved by
                    // address, to 16 KiB boundaries.
                    if s.filesize > 0 && s.name != "__LINKEDIT" {
                        if s.fileoff != s.vmaddr {
                            return Err(Error::FileOffset {
                                segment: s.name,
                                fileoff: s.fileoff,
                                vmaddr: s.vmaddr,
                            });
                        }
                        if !s.vmaddr.is_multiple_of(0x1000) {
                            return Err(Error::Unaligned {
                                segment: s.name,
                                vmaddr: s.vmaddr,
                            });
                        }
                    }
                    segments.push(s);
                }
                // A kext has no entry point and is no set of files; the
                // placed header keeps its commands for the kernel to read.
                LC_UNIXTHREAD => return Err(Error::NotKextCommand("LC_UNIXTHREAD")),
                LC_FILESET_ENTRY => return Err(Error::NotKextCommand("LC_FILESET_ENTRY")),
                LC_DYLD_CHAINED_FIXUPS => {
                    chained = Some((u32_at(d, at + 8)? as usize, u32_at(d, at + 12)? as usize));
                }
                LC_SYMTAB => {
                    symtab = Some((
                        u32_at(d, at + 8)? as usize,  // symoff
                        u32_at(d, at + 12)? as usize, // nsyms
                        u32_at(d, at + 16)? as usize, // stroff
                    ));
                }
                LC_DATA_IN_CODE => {
                    // data_in_code_entry: a 32-bit file offset, which is the
                    // address in a segment Ambrosia places, a 16-bit length
                    // and a 16-bit kind.
                    let off = u32_at(d, at + 8)? as usize;
                    let size = u32_at(d, at + 12)? as usize;
                    let table = d.get(off..off + size).ok_or(Error::Truncated)?;
                    for e in table.as_chunks::<8>().0 {
                        let start = u64::from(u32::from_le_bytes([e[0], e[1], e[2], e[3]]));
                        let len = u64::from(u16::from_le_bytes([e[4], e[5]]));
                        if start + len > d.len() as u64 {
                            return Err(Error::DataInCodeOutside { at: start, len });
                        }
                        if len > 0 {
                            data_in_code.push((start, len));
                        }
                    }
                }
                _ => {}
            }
            at += size;
        }
        // The placed header keeps sizeofcmds, which the kernel and the
        // handover read it by, so it must be what the commands take.
        let commands = at as u64 - 32;
        if commands != sizeofcmds {
            return Err(Error::CommandsSize {
                sizeofcmds,
                commands,
            });
        }
        // Each segment with contents is copied to a place of its own, and an
        // offset is matched to one segment by file offset. The ranges are
        // within the file, as checked above, so their ends don't overflow.
        let mut with_contents: Vec<&Segment> = segments.iter().filter(|s| s.filesize > 0).collect();
        with_contents.sort_by_key(|s| s.fileoff);
        if let Some(w) = with_contents
            .windows(2)
            .find(|w| w[1].fileoff < w[0].fileoff + w[0].filesize)
        {
            return Err(Error::Overlap {
                first: w[0].name.clone(),
                second: w[1].name.clone(),
            });
        }
        // Placing the kext copies the segment at file offset 0, and rewrites
        // the header and load commands in that copy.
        let header_in = |s: &Segment| s.fileoff == 0 && s.filesize >= at as u64;
        if !segments.iter().any(header_in) {
            return Err(Error::HeaderOutside);
        }
        let (fixups, imports) = parse_chained(d, chained.ok_or(Error::NoFixups)?)?;
        // Sorted and with overlapping and touching ranges merged, so that the
        // first range that ends past a word is the only one that can hold it.
        data_in_code.sort_unstable();
        data_in_code.dedup_by(|&mut (at, len), (prev_at, prev_len)| {
            let joins = at <= *prev_at + *prev_len;
            if joins {
                *prev_len = (*prev_len).max(at + len - *prev_at);
            }
            joins
        });
        let (symoff, nsyms, stroff) = symtab.ok_or(Error::NoKmodInfo)?;
        let kmod_info =
            find_symbol(d, symoff, nsyms, stroff, b"_kmod_info")?.ok_or(Error::NoKmodInfo)?;
        Ok(Kext {
            data: d,
            segments,
            fixups,
            imports,
            kmod_info,
            data_in_code,
            symtab: (symoff, nsyms, stroff),
        })
    }

    /// The kext's defined, externally visible symbols, as `(name, value)` with
    /// `value` the symbol's address from the kext's base. These are what a
    /// sibling kext in the same collection resolves its imports against: an
    /// `OSBundleLibraries` dependency on another placed kext — a plugin that
    /// imports its base kext's symbols — binds to these, as
    /// a within-collection reference, rather than against the Boot KC. Stab
    /// (debug) entries and private externals are excluded, matching what the
    /// static linker lets another image bind.
    pub fn exports(&self) -> Vec<(String, u64)> {
        const N_STAB: u8 = 0xe0;
        const N_PEXT: u8 = 0x10;
        const N_TYPE: u8 = 0x0e;
        const N_EXT: u8 = 0x01;
        const N_SECT: u8 = 0x0e;
        let (symoff, nsyms, stroff) = self.symtab;
        let d = self.data;
        let mut out = Vec::new();
        for i in 0..nsyms {
            let e = symoff + 16 * i;
            let (Ok(strx), Some(&n_type), Ok(value)) =
                (u32_at(d, e), d.get(e + 4), u64_at(d, e + 8))
            else {
                break;
            };
            if n_type & N_STAB != 0
                || n_type & N_EXT == 0
                || n_type & N_PEXT != 0
                || n_type & N_TYPE != N_SECT
                || value == 0
            {
                continue;
            }
            let name_at = stroff + strx as usize;
            let Some(rest) = d.get(name_at..) else {
                continue;
            };
            let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
            if end != 0 {
                out.push((String::from_utf8_lossy(&rest[..end]).into_owned(), value));
            }
        }
        out
    }
}

/// Finds a symbol's value in a Mach-O symbol table (`nlist_64`, 16 bytes).
fn find_symbol(
    d: &[u8],
    symoff: usize,
    nsyms: usize,
    stroff: usize,
    want: &[u8],
) -> Result<Option<u64>, Error> {
    for i in 0..nsyms {
        let e = symoff + 16 * i;
        let strx = u32_at(d, e)? as usize;
        let value = u64_at(d, e + 8)?;
        if cstr_at(d, stroff + strx)? == want {
            return Ok(Some(value));
        }
    }
    Ok(None)
}

const DYLD_CHAINED_IMPORT: u32 = 1;
const DYLD_CHAINED_PTR_ARM64E_KERNEL: u16 = 7;

/// Parses the chained-fixup linkedit: the fixups in order and the import
/// symbol names. Handles `DYLD_CHAINED_PTR_ARM64E_KERNEL` (stride 4) with
/// `DYLD_CHAINED_IMPORT` imports, and refuses any other form rather than
/// misread it.
fn parse_chained(
    d: &[u8],
    (off, _size): (usize, usize),
) -> Result<(Vec<Fixup>, Vec<String>), Error> {
    let starts_off = off + u32_at(d, off + 4)? as usize;
    let imports_off = off + u32_at(d, off + 8)? as usize;
    let syms_off = off + u32_at(d, off + 12)? as usize;
    let imports_count = u32_at(d, off + 16)? as usize;
    if imports_count > 0 {
        // The other import formats are 8 and 16 bytes and carry an addend,
        // which a bind's target would need added.
        if u32_at(d, off + 20)? != DYLD_CHAINED_IMPORT {
            return Err(Error::Unsupported("imports other than DYLD_CHAINED_IMPORT"));
        }
        if u32_at(d, off + 24)? != 0 {
            return Err(Error::Unsupported("compressed import names"));
        }
    }

    // The count is the file's, so it reserves no more than the file can hold.
    let mut imports = Vec::with_capacity(imports_count.min(d.len() / 4));
    for i in 0..imports_count {
        // DYLD_CHAINED_IMPORT: lib_ordinal:8, weak:1, name_offset:23.
        let v = u32_at(d, imports_off + 4 * i)?;
        let name = cstr_at(d, syms_off + (v >> 9) as usize)?;
        imports.push(String::from_utf8_lossy(name).into_owned());
    }

    let seg_count = u32_at(d, starts_off)? as usize;
    let mut fixups = Vec::new();
    for s in 0..seg_count {
        let so = u32_at(d, starts_off + 4 + 4 * s)? as usize;
        if so == 0 {
            continue;
        }
        let base = starts_off + so;
        let page_size = u64::from(u16_at(d, base + 4)?);
        if u16_at(d, base + 6)? != DYLD_CHAINED_PTR_ARM64E_KERNEL {
            return Err(Error::Unsupported(
                "pointers other than DYLD_CHAINED_PTR_ARM64E_KERNEL",
            ));
        }
        let seg_off = u64_at(d, base + 8)?;
        let page_count = u16_at(d, base + 20)? as usize;
        for p in 0..page_count {
            let start = u16_at(d, base + 22 + 2 * p)?;
            if start == 0xffff {
                continue; // DYLD_CHAINED_PTR_START_NONE
            }
            if start & 0x8000 != 0 {
                return Err(Error::MultiStart);
            }
            let mut loc = seg_off
                .checked_add(p as u64 * page_size + u64::from(start))
                .ok_or(Error::Truncated)?;
            loop {
                if !loc.is_multiple_of(4) {
                    return Err(Error::UnalignedSlot(loc));
                }
                let raw = u64_at(d, loc as usize)?;
                let auth = raw >> 63 & 1 != 0;
                let bind = raw >> 62 & 1 != 0;
                let next = raw >> 51 & 0x7ff;
                let kind = match (auth, bind) {
                    (false, false) if raw >> 43 & 0xff != 0 => {
                        return Err(Error::Unsupported("a rebase with a high byte"));
                    }
                    (false, false) => Kind::Rebase {
                        target: raw & 0x7ff_ffff_ffff,
                    },
                    (false, true) if raw >> 32 & 0x7_ffff != 0 => {
                        return Err(Error::Unsupported("a bind with an addend"));
                    }
                    (false, true) => Kind::Bind {
                        ordinal: (raw & 0xffff) as u32,
                    },
                    (true, false) => Kind::AuthRebase {
                        target: raw & 0xffff_ffff,
                        key: (raw >> 49 & 3) as u8,
                        addr_div: raw >> 48 & 1 != 0,
                        diversity: (raw >> 32 & 0xffff) as u16,
                    },
                    (true, true) => Kind::AuthBind {
                        ordinal: (raw & 0xffff) as u32,
                        key: (raw >> 49 & 3) as u8,
                        addr_div: raw >> 48 & 1 != 0,
                        diversity: (raw >> 32 & 0xffff) as u16,
                    },
                };
                fixups.push(Fixup { at: loc, kind });
                if next == 0 {
                    break;
                }
                // The ARM64E_KERNEL stride is 4 bytes.
                loc = loc.checked_add(next * 4).ok_or(Error::Truncated)?;
            }
        }
    }
    Ok((fixups, imports))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const LINKEDIT: usize = 0x4000;
    /// The fixups blob's header fields, from the start of `__LINKEDIT`.
    const IMPORTS_FORMAT: usize = LINKEDIT + 20;
    const SYMBOLS_FORMAT: usize = LINKEDIT + 24;
    /// The one segment's `pointer_format`, in its `starts_in_segment`.
    const POINTER_FORMAT: usize = LINKEDIT + 0x30 + 6;
    /// The chain of four pointer slots in `__TEXT`, 8 bytes apart.
    const SLOTS: usize = 0x1000;

    const REBASE: u64 = 0x3000 | 2 << 51;
    const BIND: u64 = 1 | 2 << 51 | 1 << 62;
    const AUTH_REBASE: u64 = 0x2000 | 0x1234 << 32 | 1 << 48 | 2 << 49 | 2 << 51 | 1 << 63;
    const AUTH_BIND: u64 = 0xbeef << 32 | 3 << 62;

    /// A kext as the static linker lays one out: `__TEXT` holding a chain of a
    /// rebase, a bind, an auth-rebase and an auth-bind, and `__LINKEDIT`
    /// holding its chained fixups, two imports and a `_kmod_info` symbol.
    pub(crate) fn kext() -> Vec<u8> {
        fn put(d: &mut [u8], at: usize, b: &[u8]) {
            d[at..at + b.len()].copy_from_slice(b);
        }
        fn segment(d: &mut [u8], at: usize, name: &[u8], start: u64, size: u64, file: u64) {
            put(d, at, &LC_SEGMENT_64.to_le_bytes());
            put(d, at + 4, &72u32.to_le_bytes());
            put(d, at + 8, name);
            for (o, v) in [(24, start), (32, size), (40, start), (48, file)] {
                put(d, at + o, &v.to_le_bytes());
            }
            put(d, at + 60, &1u32.to_le_bytes());
        }
        let mut d = vec![0u8; LINKEDIT + 0x90];
        put(&mut d, 0, &MH_MAGIC_64.to_le_bytes());
        put(&mut d, 4, &CPU_TYPE_ARM64.to_le_bytes());
        // arm64e, with the pointer authentication ABI bit.
        put(&mut d, 8, &(CPU_SUBTYPE_ARM64E | 0x8000_0000).to_le_bytes());
        put(&mut d, 12, &MH_KEXT_BUNDLE.to_le_bytes());
        put(&mut d, 16, &4u32.to_le_bytes());
        put(&mut d, 20, &184u32.to_le_bytes()); // sizeofcmds
        segment(&mut d, 32, b"__TEXT", 0, 0x4000, 0x4000);
        segment(&mut d, 104, b"__LINKEDIT", 0x4000, 0x4000, 0x90);
        let lc = 176;
        put(&mut d, lc, &LC_DYLD_CHAINED_FIXUPS.to_le_bytes());
        put(&mut d, lc + 4, &16u32.to_le_bytes());
        put(&mut d, lc + 8, &(LINKEDIT as u32).to_le_bytes());
        put(&mut d, lc + 12, &0x69u32.to_le_bytes());
        put(&mut d, lc + 16, &LC_SYMTAB.to_le_bytes());
        put(&mut d, lc + 20, &24u32.to_le_bytes());
        for (o, v) in [
            (24, LINKEDIT + 0x70),
            (28, 1),
            (32, LINKEDIT + 0x80),
            (36, 12),
        ] {
            put(&mut d, lc + o, &(v as u32).to_le_bytes());
        }

        for (i, w) in [REBASE, BIND, AUTH_REBASE, AUTH_BIND].iter().enumerate() {
            put(&mut d, SLOTS + 8 * i, &w.to_le_bytes());
        }

        // dyld_chained_fixups_header: starts, imports and names, two imports.
        let h = LINKEDIT;
        for (o, v) in [(4, 0x20u32), (8, 0x50), (12, 0x58), (16, 2)] {
            put(&mut d, h + o, &v.to_le_bytes());
        }
        put(&mut d, IMPORTS_FORMAT, &DYLD_CHAINED_IMPORT.to_le_bytes());
        // dyld_chained_starts_in_image: two segments, only __TEXT has fixups.
        put(&mut d, h + 0x20, &2u32.to_le_bytes());
        put(&mut d, h + 0x24, &0x10u32.to_le_bytes());
        // dyld_chained_starts_in_segment: one 16 KiB page, its chain at SLOTS.
        put(&mut d, h + 0x30, &24u32.to_le_bytes());
        put(&mut d, h + 0x34, &0x4000u16.to_le_bytes());
        put(
            &mut d,
            POINTER_FORMAT,
            &DYLD_CHAINED_PTR_ARM64E_KERNEL.to_le_bytes(),
        );
        put(&mut d, h + 0x44, &1u16.to_le_bytes());
        put(&mut d, h + 0x46, &(SLOTS as u16).to_le_bytes());
        // DYLD_CHAINED_IMPORT: flat lookup (0xfe), names at 1 and 8.
        put(&mut d, h + 0x50, &(0xfeu32 | 1 << 9).to_le_bytes());
        put(&mut d, h + 0x54, &(0xfeu32 | 8 << 9).to_le_bytes());
        put(&mut d, h + 0x58, b"\0_IOLog\0_kprintf\0");
        // nlist_64: _kmod_info, external in section 1, at 0x2000.
        put(&mut d, h + 0x70, &1u32.to_le_bytes());
        put(&mut d, h + 0x74, &[0x0f, 1]);
        put(&mut d, h + 0x78, &0x2000u64.to_le_bytes());
        put(&mut d, h + 0x80, b"\0_kmod_info\0");
        d
    }

    /// [`kext`] with a fifth load command, `LC_DATA_IN_CODE`, whose table of
    /// `(offset, length)` entries follows the file's bytes.
    pub(crate) fn with_data_in_code(entries: &[(u32, u16)]) -> Vec<u8> {
        let mut d = kext();
        let table = d.len() as u32;
        let size = 8 * entries.len() as u32;
        // The fifth command goes after the four, which end at 216.
        for (at, v) in [
            (16, 5),
            (20, 200),
            (216, LC_DATA_IN_CODE),
            (220, 16),
            (224, table),
            (228, size),
        ] {
            d[at..at + 4].copy_from_slice(&v.to_le_bytes());
        }
        for &(at, len) in entries {
            d.extend(at.to_le_bytes());
            d.extend(len.to_le_bytes());
            d.extend(1u16.to_le_bytes()); // DICE_KIND_DATA
        }
        d
    }

    /// The data-in-code ranges come out sorted and disjoint: overlapping
    /// and touching ranges merged, and empty ones dropped.
    #[test]
    fn data_in_code_ranges_are_sorted_and_disjoint() {
        let d = with_data_in_code(&[
            (0x400, 4),
            (0x104, 4),
            (0x300, 0),
            (0x200, 8),
            (0x100, 0x100),
        ]);
        let k = Kext::parse(&d).unwrap();
        assert_eq!(k.data_in_code, [(0x100, 0x108), (0x400, 4)]);
    }

    /// A kext with an `LC_UNIXTHREAD` or an `LC_FILESET_ENTRY` is refused,
    /// whatever the command holds: the static linker writes neither in a
    /// kext.
    #[test]
    fn a_thread_or_fileset_entry_command_is_refused() {
        // The fixture's LC_DYLD_CHAINED_FIXUPS at 176 and LC_SYMTAB at 192,
        // each turned into one of the two.
        for (at, cmd, name) in [
            (192, LC_UNIXTHREAD, "LC_UNIXTHREAD"),
            (176, LC_FILESET_ENTRY, "LC_FILESET_ENTRY"),
        ] {
            let mut d = kext();
            d[at..at + 4].copy_from_slice(&cmd.to_le_bytes());
            let e = Kext::parse(&d).map(|_| ()).unwrap_err();
            assert_eq!(e, Error::NotKextCommand(name));
            assert_eq!(
                e.to_string(),
                alloc::format!(
                    "the executable has an {name} load command, which a kext doesn't have"
                )
            );
        }
    }

    /// A segment that takes memory but has no bytes in the file is refused
    /// by name, and an empty one is not.
    #[test]
    fn a_segment_of_zero_fill_alone_is_refused() {
        // __LINKEDIT, whose command is at 104, renamed and given no file
        // bytes; its vmsize, at +32, is 0x4000.
        let mut d = kext();
        d[104 + 8..104 + 24].copy_from_slice(b"__BSS\0\0\0\0\0\0\0\0\0\0\0");
        d[104 + 48..104 + 56].copy_from_slice(&0u64.to_le_bytes());
        let e = Kext::parse(&d).map(|_| ()).unwrap_err();
        assert_eq!(
            e,
            Error::NoContents {
                segment: "__BSS".into(),
                vmsize: 0x4000,
            }
        );
        assert_eq!(
            e.to_string(),
            "segment __BSS takes 0x4000 bytes of memory but has no contents in the executable; \
             Ambrosia places only segments with contents"
        );
        // With no memory either, it is read.
        d[104 + 32..104 + 40].copy_from_slice(&0u64.to_le_bytes());
        assert!(Kext::parse(&d).is_ok());
    }

    /// Two segments with contents whose bytes overlap in the file are refused
    /// by name, and ones that only touch are not.
    #[test]
    fn segments_with_overlapping_contents_are_refused() {
        // __LINKEDIT's file offset, in its command at 104, moved into
        // __TEXT's 0x4000 bytes; the fixture has it right after them.
        let mut d = kext();
        d[144..152].copy_from_slice(&0x3ff8u64.to_le_bytes());
        let e = Kext::parse(&d).map(|_| ()).unwrap_err();
        assert_eq!(
            e,
            Error::Overlap {
                first: "__TEXT".into(),
                second: "__LINKEDIT".into(),
            }
        );
        assert_eq!(
            e.to_string(),
            "segments __TEXT and __LINKEDIT overlap in the executable"
        );
        // An empty segment at that offset is no overlap.
        let mut d = kext();
        d[136..144].copy_from_slice(&0u64.to_le_bytes());
        d[144..152].copy_from_slice(&0x3ff8u64.to_le_bytes());
        d[152..160].copy_from_slice(&0u64.to_le_bytes());
        assert!(!matches!(
            Kext::parse(&d).map(|_| ()),
            Err(Error::Overlap { .. })
        ));
    }

    /// A header whose sizeofcmds isn't what the load commands take, smaller,
    /// larger, or past the end of the file, is refused with both sizes.
    #[test]
    fn sizeofcmds_must_be_what_the_commands_take() {
        let good = kext();
        assert!(Kext::parse(&good).is_ok());
        let with = |n: u32| {
            let mut d = good.clone();
            d[20..24].copy_from_slice(&n.to_le_bytes());
            Kext::parse(&d).err()
        };
        let past = good.len() as u32;
        for (n, want) in [(180, 180), (200, 200), (past, past)] {
            assert_eq!(
                with(n),
                Some(Error::CommandsSize {
                    sizeofcmds: u64::from(want),
                    commands: 184
                })
            );
        }
        assert_eq!(
            Error::CommandsSize {
                sizeofcmds: 180,
                commands: 184
            }
            .to_string(),
            "the executable's header gives its load commands 180 bytes, but they take 184"
        );
    }

    /// A data-in-code range past the end of the executable is refused,
    /// while one that ends at the end is read.
    #[test]
    fn data_in_code_range_past_the_file_is_an_error() {
        // Two entries make the file 0x4090 + 16 bytes long.
        let end = 0x40a0;
        let d = with_data_in_code(&[(end - 8, 8), (0x100, 4)]);
        assert_eq!(d.len(), end as usize);
        assert!(Kext::parse(&d).is_ok());
        let d = with_data_in_code(&[(end - 8, 9), (0x100, 4)]);
        assert_eq!(
            Kext::parse(&d).err(),
            Some(Error::DataInCodeOutside {
                at: u64::from(end) - 8,
                len: 9
            })
        );
        assert_eq!(
            Error::DataInCodeOutside { at: 0x4098, len: 9 }.to_string(),
            "the executable's data-in-code range at 0x4098, 9 bytes long, runs past its end"
        );
    }

    #[test]
    fn reads_arm64e_kernel_fixups() {
        let d = kext();
        let k = Kext::parse(&d).unwrap();
        assert_eq!(k.kmod_info, 0x2000);
        assert_eq!(k.imports, ["_IOLog", "_kprintf"]);
        let at = |i: u64| SLOTS as u64 + 8 * i;
        assert_eq!(
            k.fixups,
            [
                Fixup {
                    at: at(0),
                    kind: Kind::Rebase { target: 0x3000 },
                },
                Fixup {
                    at: at(1),
                    kind: Kind::Bind { ordinal: 1 },
                },
                Fixup {
                    at: at(2),
                    kind: Kind::AuthRebase {
                        target: 0x2000,
                        key: 2,
                        addr_div: true,
                        diversity: 0x1234,
                    },
                },
                Fixup {
                    at: at(3),
                    kind: Kind::AuthBind {
                        ordinal: 0,
                        key: 0,
                        addr_div: false,
                        diversity: 0xbeef,
                    },
                },
            ]
        );
    }

    /// A header and load commands that run past the segment at file offset
    /// 0, which placing the kext copies and rewrites them in, are refused.
    #[test]
    fn refuses_a_header_past_its_segment() {
        let mut d = kext();
        // __TEXT's filesize, which its load command, at 32, gives at +48:
        // less than the 216 bytes of the header and load commands.
        d[32 + 48..32 + 56].copy_from_slice(&0xd0u64.to_le_bytes());
        assert_eq!(Kext::parse(&d).unwrap_err(), Error::HeaderOutside);
        // No segment at file offset 0 at all: __TEXT moved to 0x1000, in the
        // file and in memory.
        let mut d = kext();
        d[32 + 24..32 + 32].copy_from_slice(&0x1000u64.to_le_bytes());
        d[32 + 40..32 + 48].copy_from_slice(&0x1000u64.to_le_bytes());
        d[32 + 48..32 + 56].copy_from_slice(&0x3000u64.to_le_bytes());
        assert_eq!(Kext::parse(&d).unwrap_err(), Error::HeaderOutside);
        // Just enough is enough.
        let mut d = kext();
        d[32 + 48..32 + 56].copy_from_slice(&0xd8u64.to_le_bytes());
        assert!(Kext::parse(&d).is_ok());
    }

    /// A placed segment whose file offset is not its address, or whose
    /// address is not on a 4 KiB boundary, is refused, and so is a chain
    /// slot that is not 4-byte aligned. `__LINKEDIT`, which isn't placed,
    /// may be anywhere.
    #[test]
    fn refuses_a_layout_placing_would_move_wrongly() {
        let put = |d: &mut [u8], at: usize, v: u64| d[at..at + 8].copy_from_slice(&v.to_le_bytes());
        // __TEXT's command is at 32 and __LINKEDIT's at 104; a segment's
        // vmaddr is at +24, its vmsize at +32, fileoff +40, filesize +48.
        let mut d = kext();
        put(&mut d, 32 + 24, 0x1000);
        assert_eq!(
            Kext::parse(&d).unwrap_err(),
            Error::FileOffset {
                segment: "__TEXT".into(),
                fileoff: 0,
                vmaddr: 0x1000
            }
        );
        // __LINKEDIT's address may differ from its file offset.
        let mut d = kext();
        put(&mut d, 104 + 24, 0x8000);
        assert!(Kext::parse(&d).is_ok());
        // __LINKEDIT renamed __DATA and moved to 0x2800 in the file and in
        // memory, where it would be placed.
        let mut d = kext();
        d[104 + 8..104 + 24].copy_from_slice(b"__DATA\0\0\0\0\0\0\0\0\0\0");
        for (o, v) in [(24, 0x2800), (32, 0x100), (40, 0x2800), (48, 0x100)] {
            put(&mut d, 104 + o, v);
        }
        assert_eq!(
            Kext::parse(&d).unwrap_err(),
            Error::Unaligned {
                segment: "__DATA".into(),
                vmaddr: 0x2800
            }
        );
        // On a 4 KiB boundary after __TEXT's bytes, with its own 0x90 bytes
        // at the end of the file, it is placed.
        put(&mut d, 104 + 24, 0x4000);
        put(&mut d, 104 + 40, 0x4000);
        put(&mut d, 104 + 48, 0x90);
        assert!(Kext::parse(&d).is_ok());
        // The chain starting 2 bytes into its first slot.
        let mut d = kext();
        let start = LINKEDIT + 0x46;
        d[start..start + 2].copy_from_slice(&(SLOTS as u16 + 2).to_le_bytes());
        assert_eq!(
            Kext::parse(&d).unwrap_err(),
            Error::UnalignedSlot(SLOTS as u64 + 2)
        );
        assert_eq!(
            Error::FileOffset {
                segment: "__TEXT".into(),
                fileoff: 0,
                vmaddr: 0x1000
            }
            .to_string(),
            "segment __TEXT is at file offset 0x0 but address 0x1000; Ambrosia places only \
             segments whose file offset is their address"
        );
        assert_eq!(
            Error::Unaligned {
                segment: "__DATA".into(),
                vmaddr: 0x2800
            }
            .to_string(),
            "segment __DATA starts at 0x2800, which is not on a 4 KiB boundary"
        );
        assert_eq!(
            Error::UnalignedSlot(0x1002).to_string(),
            "a chained fixup's slot at 0x1002 is not 4-byte aligned"
        );
    }

    /// A Mach-O for another architecture is refused, and the error names it.
    #[test]
    fn refuses_another_architecture() {
        let arch = |cputype: u32, subtype: u32| {
            let mut d = kext();
            d[4..8].copy_from_slice(&cputype.to_le_bytes());
            d[8..12].copy_from_slice(&subtype.to_le_bytes());
            Kext::parse(&d).map(|_| ()).map_err(|e| e.to_string())
        };
        assert_eq!(
            arch(CPU_TYPE_ARM64, 0),
            Err("the executable is built for arm64, not arm64e".into())
        );
        assert_eq!(
            arch(CPU_TYPE_X86_64, 3),
            Err("the executable is built for x86_64, not arm64e".into())
        );
        assert_eq!(
            arch(7, 3),
            Err("the executable is built for CPU type 0x7, subtype 0x3, not arm64e".into())
        );
        // The capability bits don't matter.
        assert_eq!(arch(CPU_TYPE_ARM64, CPU_SUBTYPE_ARM64E), Ok(()));
        assert_eq!(
            arch(CPU_TYPE_ARM64, CPU_SUBTYPE_ARM64E | 0x8100_0000),
            Ok(())
        );
    }

    /// A universal binary of `slices`, each a CPU type and subtype and the
    /// bytes of its Mach-O, in the 32-bit form or, with `wide`, the 64-bit
    /// one. Each slice starts on a 16 KiB boundary, as `lipo` aligns them.
    fn universal(wide: bool, slices: &[(u32, u32, &[u8])]) -> Vec<u8> {
        let mut d = Vec::new();
        d.extend(if wide { FAT_MAGIC_64 } else { FAT_MAGIC }.to_be_bytes());
        d.extend((slices.len() as u32).to_be_bytes());
        let mut at = 0x4000u64;
        let mut body = Vec::new();
        for &(cputype, subtype, bytes) in slices {
            d.extend(cputype.to_be_bytes());
            d.extend(subtype.to_be_bytes());
            if wide {
                d.extend(at.to_be_bytes());
                d.extend((bytes.len() as u64).to_be_bytes());
                d.extend(14u32.to_be_bytes());
                d.extend(0u32.to_be_bytes());
            } else {
                d.extend((at as u32).to_be_bytes());
                d.extend((bytes.len() as u32).to_be_bytes());
                d.extend(14u32.to_be_bytes());
            }
            body.push((at, bytes));
            at = (at + bytes.len() as u64).next_multiple_of(0x4000);
        }
        for (at, bytes) in body {
            d.resize(at as usize, 0);
            d.extend_from_slice(bytes);
        }
        d
    }

    /// A universal binary gives its arm64e slice, in either form and in any
    /// place among the slices, with or without the subtype's capability
    /// bits, and the slice parses as the kext it is. A thin file is given as
    /// it is.
    #[test]
    fn takes_the_arm64e_slice_of_a_universal_binary() {
        let k = kext();
        let x86 = [0xcf, 0xfa, 0xed, 0xfe, 7, 0, 0, 1];
        let arm64 = [0xcf, 0xfa, 0xed, 0xfe, 0xc, 0, 0, 1];
        for wide in [false, true] {
            for subtype in [CPU_SUBTYPE_ARM64E, CPU_SUBTYPE_ARM64E | 0x8000_0000] {
                let d = universal(
                    wide,
                    &[
                        (CPU_TYPE_X86_64, 3, &x86),
                        (CPU_TYPE_ARM64, 0, &arm64),
                        (CPU_TYPE_ARM64, subtype, &k),
                    ],
                );
                assert_eq!(arm64e_slice(&d), &k[..]);
                assert!(Kext::parse(arm64e_slice(&d)).is_ok());
            }
        }
        assert_eq!(arm64e_slice(&k), &k[..]);
        assert_eq!(arm64e_slice(&[]), &[] as &[u8]);
    }

    /// A universal binary without an arm64e slice in the file is given as it
    /// is, and refused as one: with none named, with one past the file's
    /// end, and with a count of slices past the header's end.
    #[test]
    fn refuses_a_universal_binary_without_an_arm64e_slice() {
        let k = kext();
        let refused = |d: &[u8]| {
            assert_eq!(arm64e_slice(d), d);
            let e = Kext::parse(arm64e_slice(d)).map(|_| ()).unwrap_err();
            assert_eq!(e, Error::Universal);
            assert_eq!(
                e.to_string(),
                "the executable is a universal binary with no arm64e slice"
            );
        };
        refused(&universal(false, &[(CPU_TYPE_X86_64, 3, &k)]));
        refused(&universal(true, &[(CPU_TYPE_ARM64, 0, &k)]));
        let mut past = universal(false, &[(CPU_TYPE_ARM64, CPU_SUBTYPE_ARM64E, &k)]);
        past.truncate(past.len() - 1);
        refused(&past);
        let mut many = universal(false, &[(CPU_TYPE_X86_64, 3, &k)]);
        many[4..8].copy_from_slice(&u32::MAX.to_be_bytes());
        refused(&many);
        refused(&FAT_MAGIC.to_be_bytes());
    }

    /// A load command too short for what it holds is refused: an
    /// `LC_SEGMENT_64` whose sections run past it, a symbol table command
    /// shorter than its fields, and a command under 8 bytes.
    #[test]
    fn refuses_short_commands() {
        let edit = |at: usize, v: u32| {
            let mut d = kext();
            d[at..at + 4].copy_from_slice(&v.to_le_bytes());
            Kext::parse(&d).map(|_| ())
        };
        // __TEXT's nsects, at +64 of its 72-byte command, which holds none.
        assert_eq!(edit(32 + 64, 1), Err(Error::ShortCommand));
        // LC_SYMTAB's cmdsize, 24, at 196.
        assert_eq!(edit(196, 16), Err(Error::ShortCommand));
        // LC_DYLD_CHAINED_FIXUPS's cmdsize, 16, at 180.
        assert_eq!(edit(180, 4), Err(Error::ShortCommand));
        assert_eq!(edit(32 + 64, 0), Ok(()));
    }

    /// Each form the static linker can write but Ambrosia doesn't read is
    /// refused, rather than misread as the form it does.
    #[test]
    fn refuses_other_fixup_forms() {
        let word = |at: usize, w: u64| (at, w.to_le_bytes().to_vec());
        let cases = [
            // DYLD_CHAINED_IMPORT_ADDEND and DYLD_CHAINED_IMPORT_ADDEND64.
            (IMPORTS_FORMAT, 2u32.to_le_bytes().to_vec()),
            (IMPORTS_FORMAT, 3u32.to_le_bytes().to_vec()),
            // zlib-compressed import names.
            (SYMBOLS_FORMAT, 1u32.to_le_bytes().to_vec()),
            // DYLD_CHAINED_PTR_ARM64E, whose stride is 8 bytes.
            (POINTER_FORMAT, 1u16.to_le_bytes().to_vec()),
            // A rebase with a high byte, and a bind with an addend.
            word(SLOTS, REBASE | 0x80 << 43),
            word(SLOTS + 8, BIND | 4 << 32),
        ];
        for (at, bytes) in cases {
            let mut d = kext();
            d[at..at + bytes.len()].copy_from_slice(&bytes);
            assert!(
                matches!(Kext::parse(&d), Err(Error::Unsupported(_))),
                "{at:#x} = {bytes:x?}"
            );
        }
    }
}
