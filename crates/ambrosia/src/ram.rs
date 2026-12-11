//! How the firmware uses guest RAM until the kernel runs, and so which RAM
//! the boot may write.
//!
//! QEMU's generic loader puts a configuration bundle 512 MiB into RAM, and a
//! restore ramdisk 2 GiB into it, and the firmware's heap takes RAM's second
//! GiB. The boot lays the kernel out around them: its static memory below the
//! bundle, and the carveouts at the top of RAM above the heap. The firmware
//! gives RAM's base and size, makes the heap and reads the bundle where the
//! [`Plan`] says, and hands the boot only RAM the plan lets it write.

/// How far into RAM QEMU's generic loader puts a configuration bundle. The
/// firmware, which knows where RAM starts, asserts the address that makes.
pub const BUNDLE_OFFSET: u64 = 512 << 20;
/// How far into RAM the heap starts, right after the most a bundle takes.
pub const HEAP_OFFSET: u64 = 1 << 30;
/// The heap's size, where RAM holds it.
pub const HEAP_SIZE: u64 = 1 << 30;
/// How much of the top of RAM the heap leaves free, for the carveouts there.
pub const TOP_ROOM: u64 = 64 << 20;
/// How far into RAM QEMU's generic loader puts a restore ramdisk: just above
/// the heap on the 8 GiB guest a restore boot runs on. The firmware asserts
/// the address that makes.
pub const RAMDISK_OFFSET: u64 = 2 << 30;

// The bundle's room, up to the heap, is the most the bundle's reader takes.
const _: () = assert!(BUNDLE_OFFSET + crate::bundle::MAX_LEN as u64 == HEAP_OFFSET);

/// Guest RAM as the firmware uses it. Each range is `[start, end)`, and an
/// empty range has its end at its start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    /// All of guest RAM.
    pub ram: (u64, u64),
    /// Where a configuration bundle can be: from where the loader puts it to
    /// the heap, cut short where RAM ends first.
    pub bundle: (u64, u64),
    /// The heap: RAM's second GiB, or up to [`TOP_ROOM`] below RAM's end if
    /// that is lower. It is empty on a guest with too little RAM for one,
    /// so every allocation fails and the boot stops rather than write over
    /// what the heap would hold.
    pub heap: (u64, u64),
    /// Where a restore ramdisk's loader object can be: from where the loader
    /// puts it to RAM's end. The object's IM4P bounds the bytes that matter.
    pub ramdisk: (u64, u64),
    /// The ramdisk's loader object, which the boot may not write while it
    /// unpacks from it, once [`keep_ramdisk`](Self::keep_ramdisk) gives it.
    kept_ramdisk: (u64, u64),
}

impl Plan {
    /// The plan for `ram_size` bytes of RAM from `ram_base`. A guest too
    /// small for a part gets that part empty.
    pub fn new(ram_base: u64, ram_size: u64) -> Plan {
        let end = ram_base.saturating_add(ram_size);
        // A range from `start` to `end`, empty where `end` is below `start`.
        let range = |start: u64, end: u64| (start, end.max(start));
        let bundle_at = ram_base.saturating_add(BUNDLE_OFFSET);
        let heap_at = ram_base.saturating_add(HEAP_OFFSET);
        let heap_end = heap_at
            .saturating_add(HEAP_SIZE)
            .min(end.saturating_sub(TOP_ROOM));
        Plan {
            ram: (ram_base, end),
            bundle: range(bundle_at, heap_at.min(end)),
            heap: range(heap_at, heap_end),
            ramdisk: range(ram_base.saturating_add(RAMDISK_OFFSET), end),
            kept_ramdisk: (0, 0),
        }
    }

    /// Keeps the first `len` bytes of [`ramdisk`](Self::ramdisk), the restore
    /// ramdisk's loader object, from the boot's writes. The restore boot
    /// unpacks the ramdisk from there after it writes the carveouts at the
    /// top of RAM, which on a small guest would land on it.
    pub fn keep_ramdisk(&mut self, len: u64) {
        let (at, end) = self.ramdisk;
        self.kept_ramdisk = (at, at.saturating_add(len).min(end));
    }

    /// Where the kernel's static memory must end: at the bundle, which the
    /// boot reads its configuration and restore objects from as it places
    /// them.
    pub fn limit(&self) -> u64 {
        self.bundle.0
    }

    /// Whether the boot may write `[pa, pa + len)`: RAM outside the bundle's
    /// room, the heap and a kept ramdisk.
    pub fn writable(&self, pa: u64, len: u64) -> bool {
        let Some(end) = pa.checked_add(len) else {
            return false;
        };
        let overlaps = |(start, stop): (u64, u64)| pa < stop && end > start;
        pa >= self.ram.0
            && end <= self.ram.1
            && !overlaps((self.bundle.0, self.heap.1.max(self.bundle.1)))
            && !overlaps(self.kept_ramdisk)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: u64 = 0x1_0000_0000;
    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;

    /// The plan for an 8 GiB guest, the size a restore boot runs on: the
    /// bundle's room, then the heap, then the ramdisk right above it.
    #[test]
    fn eight_gib_guest() {
        let p = Plan::new(BASE, 8 * GIB);
        assert_eq!(p.ram, (BASE, BASE + 8 * GIB));
        assert_eq!(p.bundle, (0x1_2000_0000, 0x1_4000_0000));
        assert_eq!(p.heap, (0x1_4000_0000, 0x1_8000_0000));
        assert_eq!(p.ramdisk, (0x1_8000_0000, BASE + 8 * GIB));
        assert_eq!(p.limit(), 0x1_2000_0000);
    }

    /// The boot may write RAM below the bundle and above the heap, and not
    /// the bundle, the heap, or past RAM.
    #[test]
    fn writable_ram_is_outside_the_bundle_and_heap() {
        let p = Plan::new(BASE, 8 * GIB);
        let end = BASE + 8 * GIB;
        assert!(p.writable(BASE, 0x2000_0000));
        assert!(!p.writable(BASE, 0x2000_0001));
        assert!(!p.writable(0x1_3000_0000, 1));
        assert!(!p.writable(0x1_7fff_ffff, 1));
        assert!(p.writable(0x1_8000_0000, 0x1000));
        assert!(p.writable(end - 0x1000, 0x1000));
        assert!(!p.writable(end - 0x1000, 0x1001));
        assert!(!p.writable(BASE - 1, 1));
        assert!(!p.writable(u64::MAX, 2));
    }

    /// A kept ramdisk's loader object is not RAM the boot may write: on a
    /// guest whose RAM ends just past it, the carveouts at the top of RAM
    /// would land on it. RAM past the object is still the boot's.
    #[test]
    fn a_kept_ramdisk_is_not_writable() {
        // The carveouts take about 5 MiB at the top of RAM.
        let top = |p: &Plan| (p.ram.1 - 5 * MIB, 5 * MIB);
        let mut p = Plan::new(BASE, 2 * GIB + 100 * MIB);
        let (at, len) = top(&p);
        assert!(p.writable(at, len));
        p.keep_ramdisk(100 * MIB);
        assert!(!p.writable(at, len));
        assert!(!p.writable(BASE + 2 * GIB, 1));

        let mut p = Plan::new(BASE, 2 * GIB + 200 * MIB);
        p.keep_ramdisk(100 * MIB);
        let (at, len) = top(&p);
        assert!(p.writable(at, len));
        assert!(p.writable(BASE + 2 * GIB + 100 * MIB, 0x1000));
        assert!(!p.writable(BASE + 2 * GIB + 100 * MIB - 1, 2));
        // A length past RAM's end keeps up to RAM's end.
        p.keep_ramdisk(u64::MAX);
        assert!(!p.writable(at, len));
        assert!(p.writable(BASE, 0x1000));
    }

    /// On a guest of less than 2 GiB and 64 MiB, the heap stops 64 MiB
    /// below RAM's end, and on one of less than 1 GiB and 64 MiB it is
    /// empty, as is the bundle's room on one of 512 MiB or less.
    #[test]
    fn small_guests_get_parts_cut_short_or_empty() {
        let p = Plan::new(BASE, GIB + 100 * MIB);
        assert_eq!(p.heap, (BASE + GIB, BASE + GIB + 36 * MIB));
        assert_eq!(p.bundle, (BASE + 512 * MIB, BASE + GIB));
        assert_eq!(p.ramdisk, (BASE + 2 * GIB, BASE + 2 * GIB));
        let p = Plan::new(BASE, GIB);
        assert_eq!(p.heap, (BASE + GIB, BASE + GIB));
        let p = Plan::new(BASE, 256 * MIB);
        assert_eq!(p.bundle, (BASE + 512 * MIB, BASE + 512 * MIB));
        assert!(p.writable(BASE, 256 * MIB));
    }
}
