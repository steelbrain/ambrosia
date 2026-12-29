//! A synthetic guest, for tests: every boot object the installed and the
//! restore boots read, built in memory and none of them Apple's. The tests lay
//! each boot out and pin a digest of every byte it writes to RAM, so a change
//! meant to leave the layout as it is shows that it does: the kernel
//! collection, the Auxiliary KC, the trust caches, the device tree, the boot
//! arguments, the manifests and the carveouts.

use crate::adt::{Node, Property};
use crate::boot::{self, Files, Handoff, Memory};
use crate::config::{Config, Kext};
use crate::der;
use crate::restore::Input;
use crate::sha384::Sha384;
use crate::tree::Machine;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

/// A DER element: `tag`, its length in the short or long form, then
/// `contents`.
fn tlv(tag: &[u8], contents: &[u8]) -> Vec<u8> {
    let mut v = tag.to_vec();
    if contents.len() < 0x80 {
        v.push(contents.len() as u8);
    } else {
        let n = contents.len().to_be_bytes();
        let n = &n[n.iter().position(|&b| b != 0).unwrap()..];
        v.push(0x80 | n.len() as u8);
        v.extend_from_slice(n);
    }
    v.extend_from_slice(contents);
    v
}

/// The identifier of a constructed private element numbered `code`, as an
/// IM4M tags its entries and properties.
fn private(code: &[u8; 4]) -> Vec<u8> {
    let n = u32::from_be_bytes(*code);
    let mut v = vec![0xff];
    for shift in [28, 21, 14, 7] {
        v.push(0x80 | ((n >> shift) & 0x7f) as u8);
    }
    v.push((n & 0x7f) as u8);
    v
}

fn named(code: &[u8; 4], rest: &[u8]) -> Vec<u8> {
    let mut s = tlv(&[der::IA5_STRING], code);
    s.extend_from_slice(rest);
    tlv(&private(code), &tlv(&[der::SEQUENCE], &s))
}

fn int(code: &[u8; 4], v: u32) -> Vec<u8> {
    let b = v.to_be_bytes();
    let mut c = b[b.iter().position(|&x| x != 0).unwrap_or(3)..].to_vec();
    if c[0] & 0x80 != 0 {
        c.insert(0, 0);
    }
    named(code, &tlv(&[der::INTEGER], &c))
}

fn data(code: &[u8; 4], v: &[u8]) -> Vec<u8> {
    named(code, &tlv(&[der::OCTET_STRING], v))
}

fn boolean(code: &[u8; 4], v: bool) -> Vec<u8> {
    named(code, &tlv(&[der::BOOLEAN], &[if v { 0xff } else { 0 }]))
}

fn entry(code: &[u8; 4], props: &[Vec<u8>]) -> Vec<u8> {
    named(code, &tlv(&[der::SET], &props.concat()))
}

/// An IM4M of `entries`, with a signature of four zero bytes.
fn manifest(entries: &[Vec<u8>]) -> Vec<u8> {
    let mut m = tlv(&[der::IA5_STRING], b"IM4M");
    m.extend(tlv(&[der::INTEGER], &[0]));
    m.extend(tlv(&[der::SET], &entry(b"MANB", entries)));
    m.extend(tlv(&[der::OCTET_STRING], &[0; 4]));
    tlv(&[der::SEQUENCE], &m)
}

/// The boot manifest: the machine's chip and board, and digests for the
/// objects it names.
fn boot_manifest() -> Vec<u8> {
    manifest(&[
        entry(
            b"MANP",
            &[
                int(b"BORD", 0x20),
                int(b"CHIP", 0xfe00),
                boolean(b"CPRO", true),
                int(b"CEPO", 1),
                int(b"SDOM", 1),
                int(b"ECID", 0x0123_4567),
                data(b"BNCH", &[0x42; 48]),
            ],
        ),
        entry(b"dtre", &[data(b"DGST", &[1; 48])]),
        entry(b"krnl", &[data(b"DGST", &[2; 48]), boolean(b"EKEY", true)]),
        entry(b"trst", &[data(b"DGST", &[3; 48])]),
    ])
}

/// A raw IM4P of `kind` holding `payload`.
fn im4p(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut c = tlv(&[der::IA5_STRING], b"IM4P");
    c.extend(tlv(&[der::IA5_STRING], kind));
    c.extend(tlv(&[der::IA5_STRING], b"synthetic"));
    c.extend(tlv(&[der::OCTET_STRING], payload));
    tlv(&[der::SEQUENCE], &c)
}

/// An IMG4 of `payload` and the manifest `m`.
fn img4(payload: &[u8], m: &[u8]) -> Vec<u8> {
    let mut c = tlv(&[der::IA5_STRING], b"IMG4");
    c.extend_from_slice(payload);
    c.extend(tlv(&[0xa0], m));
    tlv(&[der::SEQUENCE], &c)
}

/// The LocalPolicy, an IMG4 whose manifest carries the policy's own
/// properties.
fn policy() -> Vec<u8> {
    let m = manifest(&[entry(
        b"MANP",
        &[
            int(b"CHIP", 0xfe00),
            int(b"BORD", 0x20),
            data(b"lpnh", &[4; 48]),
            data(b"vuid", &[5; 16]),
            boolean(b"smb0", true),
        ],
    )]);
    img4(&im4p(b"lpol", &[0; 16]), &m)
}

/// The kernel collection's lowest address.
const LO: u64 = 0xffff_fe00_0700_4000;

/// A kernel collection: an `MH_FILESET` of five 16 KiB segments, an entry
/// point and a reset vector in `__TEXT_EXEC`, an `LC_UUID`, and one member, `com.apple.kernel`,
/// whose symbols are the two the test kexts import.
fn kernel_collection() -> Vec<u8> {
    fn put32(d: &mut [u8], at: usize, v: u32) {
        d[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn put64(d: &mut [u8], at: usize, v: u64) {
        d[at..at + 8].copy_from_slice(&v.to_le_bytes());
    }
    let mut d = vec![0u8; 0x14000];
    put32(&mut d, 0, 0xfeed_facf);
    put32(&mut d, 4, 0x0100_000c);
    put32(&mut d, 8, 0x8000_0002);
    put32(&mut d, 12, 12); // MH_FILESET
    let mut at = 32;
    let mut ncmds = 0;
    for (name, off, prot) in [
        ("__TEXT", 0, 1),
        ("__TEXT_EXEC", 0x4000, 5),
        ("__DATA_CONST", 0x8000, 3),
        ("__DATA", 0xc000, 3),
        ("__LINKEDIT", 0x10000, 1),
    ] {
        put32(&mut d, at, 0x19);
        put32(&mut d, at + 4, 72);
        d[at + 8..at + 8 + name.len()].copy_from_slice(name.as_bytes());
        put64(&mut d, at + 24, LO + off);
        put64(&mut d, at + 32, 0x4000);
        put64(&mut d, at + 40, off);
        put64(&mut d, at + 48, 0x4000);
        put32(&mut d, at + 56, prot);
        put32(&mut d, at + 60, prot);
        at += 72;
        ncmds += 1;
    }
    // LC_UNIXTHREAD: ARM_THREAD_STATE64, its pc after x0 to x28, fp, lr, sp.
    put32(&mut d, at, 5);
    put32(&mut d, at + 4, 16 + 68 * 4);
    put32(&mut d, at + 8, 6);
    put32(&mut d, at + 12, 68);
    put64(&mut d, at + 16 + 32 * 8, LO + 0x4480);
    at += 16 + 68 * 4;
    ncmds += 1;
    // LC_UUID.
    put32(&mut d, at, 0x1b);
    put32(&mut d, at + 4, 24);
    d[at + 8..at + 24].copy_from_slice(&[0x5a; 16]);
    at += 24;
    ncmds += 1;
    // LC_FILESET_ENTRY for the kernel, whose header is at 0x1000.
    let name = b"com.apple.kernel\0";
    let size = (32 + name.len()).next_multiple_of(8);
    put32(&mut d, at, 0x8000_0035);
    put32(&mut d, at + 4, size as u32);
    put64(&mut d, at + 8, LO + 0x1000);
    put64(&mut d, at + 16, 0x1000);
    put32(&mut d, at + 24, 32);
    d[at + 32..at + 32 + name.len()].copy_from_slice(name);
    at += size;
    ncmds += 1;
    put32(&mut d, 16, ncmds);
    put32(&mut d, 20, (at - 32) as u32);

    // The kernel's own header: an MH_EXECUTE with one LC_SYMTAB, whose
    // table and strings are in __LINKEDIT.
    let m = 0x1000;
    put32(&mut d, m, 0xfeed_facf);
    put32(&mut d, m + 4, 0x0100_000c);
    put32(&mut d, m + 8, 0x8000_0002);
    put32(&mut d, m + 12, 2);
    put32(&mut d, m + 16, 1);
    put32(&mut d, m + 20, 24);
    let strings = b"\0_IOLog\0_kprintf\0";
    for (o, v) in [
        (32, 2),
        (36, 24),
        (40, 0x10000),
        (44, 2),
        (48, 0x10040),
        (52, strings.len() as u32),
    ] {
        put32(&mut d, m + o, v);
    }
    for (i, (strx, value)) in [(1u32, LO + 0x4200), (8, LO + 0x4300)].iter().enumerate() {
        let e = 0x10000 + 16 * i;
        put32(&mut d, e, *strx);
        d[e + 4] = 0x0f; // N_SECT | N_EXT
        d[e + 5] = 2;
        put64(&mut d, e + 8, *value);
    }
    d[0x10040..0x10040 + strings.len()].copy_from_slice(strings);
    // The reset vector: a branch to the reset code at 0x4400, then nops.
    for at in (0x4000..0x4200).step_by(4) {
        put32(&mut d, at, 0xd503_201f);
    }
    put32(&mut d, 0x4000, 0x1400_0100);
    // Some code: the two functions, the reset code and the entry point
    // return.
    for at in [0x4200, 0x4300, 0x4400, 0x4480] {
        put32(&mut d, at, 0xd65f_03c0);
    }
    d
}

fn node(name: &str, props: &[(&str, &[u8])], children: Vec<Node>) -> Node {
    let mut n = Node::default();
    n.set_str("name", name);
    for (k, v) in props {
        n.set(k, v);
    }
    n.children = children;
    n
}

fn cells(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|c| c.to_le_bytes()).collect()
}

/// A device tree template with every node the boots fill, a directive for
/// the serial number, the devices the boots drop or keep, and more CPUs than
/// the machine has.
fn template() -> Vec<u8> {
    let chosen = node(
        "chosen",
        &[],
        [
            "manifest-properties",
            "manifest-object-properties",
            "boot-object-manifests",
            "secure-boot-hashes",
            "asmb",
            "memory-map",
            "carveout-memory-map",
        ]
        .iter()
        .map(|n| node(n, &[], Vec::new()))
        .collect(),
    );
    let cpus = node(
        "cpus",
        &[],
        (0..4u32)
            .map(|i| {
                let mut c = node(&alloc::format!("cpu{i}"), &[], Vec::new());
                c.set_u32("cpu-id", i);
                c
            })
            .collect(),
    );
    let pcie = node(
        "pcie",
        &[(
            "ranges",
            &cells(&[0x0200_0000, 0x5000_0000, 0, 0x4000_0000, 0, 0x2fff_0000, 0]),
        )],
        Vec::new(),
    );
    let arm_io = node(
        "arm-io",
        &[("ranges", &cells(&[0, 0, 0x1000_0000, 0, 0x7000_0000, 0]))],
        vec![
            pcie,
            node("gfx", &[], Vec::new()),
            node("avp-ctrr", &[], Vec::new()),
            node("avp-rtc", &[], Vec::new()),
            node("pl031-rtc", &[], Vec::new()),
            node(
                "uart0",
                &[("reg", &cells(&[0x2000_0000, 0x4000]))],
                Vec::new(),
            ),
        ],
    );
    let util = node(
        "util",
        &[("regions", &cells(&[2, 0xa0_0000, 0x10_0000]))],
        Vec::new(),
    );
    let mut root = node(
        "device-tree",
        &[
            ("compatible", b"Synthetic1,1\0"),
            ("model", b"Synthetic1,1\0"),
            ("platform-name", &[0; 32]),
        ],
        vec![
            chosen,
            cpus,
            arm_io,
            node("pram", &[], Vec::new()),
            node("vram", &[], Vec::new()),
            node("product", &[], vec![util]),
            node("osenvironments", &[], Vec::new()),
        ],
    );
    root.properties.push(Property {
        name: "serial-number".into(),
        flag: true,
        value: b"syscfg/SrNm/0x20".to_vec(),
    });
    root.serialize()
}

/// A valid NVRAM bank of `size` bytes with the given generation: the header
/// partition's signature and magic, the generation at +0x14, and an Adler-32
/// over the bytes from +0x14 on at +0x10.
fn nvram_bank(size: usize, generation: u32) -> Vec<u8> {
    let mut v = vec![0u8; size];
    v[0] = 0x5a;
    v[4..9].copy_from_slice(b"nvram");
    v[0x14..0x18].copy_from_slice(&generation.to_le_bytes());
    let (mut a, mut b) = (1u32, 0u32);
    for &x in &v[0x14..] {
        a = (a + u32::from(x)) % 65521;
        b = (b + a) % 65521;
    }
    v[0x10..0x14].copy_from_slice(&((b << 16) | a).to_le_bytes());
    v
}

/// A root hash payload: u32 {2, 0, 1, 0x20}, then three 64-byte slots.
fn root_hash(fill: u8) -> Vec<u8> {
    let mut v = cells(&[2, 0, 1, 0x20]);
    v.extend((0..192).map(|i| fill ^ i as u8));
    v
}

fn machine() -> Machine {
    Machine {
        ram_base: 0x1_0000_0000,
        ram_size: 0x2_0000_0000,
        pcie_window: (0x5000_0000, 0x1fff_0000),
        cpus: 2,
        timebase_hz: 0,
        ecid: 0x0123_4567,
        rnd: 0x6a5a_78a3,
        serial: "SYNTH0001".into(),
        model: "VM0001".into(),
        region: "LL/A".into(),
        soc_name: "Synthetic SoC".into(),
        platform_name: "vmapple2".into(),
        chip_id: 0xfe00,
        board_id: 0x20,
        display: None,
        display_nodes: Vec::new(),
        avp_rtc: true,
        hypervisor_keys: false,
    }
}

/// Guest RAM as two sparse regions: the kernel's static memory from RAM's
/// base, and the carveouts at its top.
struct Ram {
    base: u64,
    low: Vec<u8>,
    high_at: u64,
    high: Vec<u8>,
}

impl Ram {
    fn new(m: &Machine) -> Ram {
        Ram {
            base: m.ram_base,
            low: vec![0; 48 << 20],
            high_at: m.ram_base + m.ram_size - (8 << 20),
            high: vec![0; 8 << 20],
        }
    }
}

impl Memory for Ram {
    fn bytes(&mut self, pa: u64, len: usize) -> Option<&mut [u8]> {
        let end = pa.checked_add(len as u64)?;
        for (at, mem) in [(self.base, &mut self.low), (self.high_at, &mut self.high)] {
            if pa >= at && end <= at + mem.len() as u64 {
                let o = (pa - at) as usize;
                return Some(&mut mem[o..o + len]);
            }
        }
        None
    }
}

/// SHA-384, in hex, of what a boot wrote: the entry, the boot arguments'
/// address, and each range it wrote with its bytes.
fn digest(ram: &mut Ram, h: &Handoff) -> String {
    let mut s = Sha384::new();
    s.update(&h.entry.to_le_bytes());
    s.update(&h.boot_args.to_le_bytes());
    for (at, len) in h.written {
        s.update(&at.to_le_bytes());
        s.update(&len.to_le_bytes());
        s.update(ram.bytes(at, len as usize).unwrap());
    }
    s.finalize()
        .iter()
        .map(|b| alloc::format!("{b:02x}"))
        .collect()
}

/// The bundle's place, which the kernel's static memory must end below.
const LIMIT: u64 = 0x1_2000_0000;

/// The installed boot's objects.
struct Objects {
    manifest: Vec<u8>,
    kernel: Vec<u8>,
    device_tree: Vec<u8>,
    root_hash: Vec<u8>,
    base_root_hash: Vec<u8>,
    static_trust_cache: Vec<u8>,
    base_trust_cache: Vec<u8>,
    policy: Vec<u8>,
    sfr_manifest: Vec<u8>,
    nvram: Vec<u8>,
}

impl Objects {
    fn new() -> Objects {
        let mut nvram = nvram_bank(0x8000, 3);
        nvram.extend(nvram_bank(0x8000, 7));
        let sfr = manifest(&[entry(
            b"MANP",
            &[int(b"CHIP", 0xfe00), int(b"BORD", 0x20), int(b"SDOM", 1)],
        )]);
        Objects {
            manifest: boot_manifest(),
            kernel: im4p(b"krnl", &kernel_collection()),
            device_tree: img4(&im4p(b"dtre", &template()), &boot_manifest()),
            root_hash: im4p(b"isys", &root_hash(0x11)),
            base_root_hash: im4p(b"csys", &root_hash(0x22)),
            static_trust_cache: im4p(b"trst", &[0x33; 0x180]),
            base_trust_cache: im4p(b"bstc", &[0x44; 0x80]),
            policy: policy(),
            sfr_manifest: sfr,
            nvram,
        }
    }

    fn files(&self) -> Files<'_> {
        Files {
            volume_group: "11111111-2222-3333-4444-555555555555",
            boot_dir: "ABCDEF",
            manifest: &self.manifest,
            kernel: &self.kernel,
            device_tree: &self.device_tree,
            root_hash: &self.root_hash,
            base_root_hash: &self.base_root_hash,
            static_trust_cache: &self.static_trust_cache,
            base_trust_cache: &self.base_trust_cache,
            policy: &self.policy,
            sfr_manifest: &self.sfr_manifest,
            nvram_region: &self.nvram,
        }
    }
}

fn info(id: &str) -> Vec<u8> {
    alloc::format!(
        "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict>\
         <key>CFBundleIdentifier</key><string>{id}</string>\
         <key>CFBundleExecutable</key><string>Synthetic</string>\
         <key>IOKitPersonalities</key><dict><key>p</key><dict>\
         <key>IOClass</key><string>Synthetic</string></dict></dict>\
         </dict></plist>"
    )
    .into_bytes()
}

/// The installed boot of the synthetic guest writes what it wrote when the
/// digest was taken, and logs the same lines.
#[test]
fn installed_boot_writes_the_same_bytes() {
    let o = Objects::new();
    let m = machine();
    let mut ram = Ram::new(&m);
    let mut log = Vec::new();
    let h = boot::prepare(
        &m,
        &o.files(),
        &Config::default(),
        &mut ram,
        LIMIT,
        &[7; 48],
        &mut |a| log.push(alloc::format!("{a}")),
    )
    .unwrap();
    assert_eq!(
        digest(&mut ram, &h),
        "0c083c509f5e9cf3ceddf5825e1f8210ed73a52f8fd217ce89bb889ddf910b535b0ba34a7e09ea0d1af3f1de9c505848"
    );
    assert_eq!(
        log,
        [
            "NVRAM bank 1 of 2, generation 7",
            "kernel collection: 1 entries, 0x14000 bytes at 0x10001c000",
            "0 PAC spins made nops",
            "PAC keys set at the reset vector, 0x100020000",
            "physBase 0x100000000 virtBase 0xfffffe0020000000 top 0x100044000 \
             memSize 0x1ffb38000 slide 0x19018000",
        ]
    );
}

/// The installed boot with two kexts, so an Auxiliary KC, writes what it
/// wrote when the digest was taken, and logs the same lines.
#[test]
fn installed_boot_with_kexts_writes_the_same_bytes() {
    use crate::kext::tests::{kext, with_data_in_code};
    let o = Objects::new();
    let m = machine();
    let (one, two) = (kext(), with_data_in_code(&[(0x1800, 4), (0x1900, 8)]));
    let (info_one, info_two) = (
        info("org.example.synthetic.one"),
        info("org.example.synthetic.two"),
    );
    let config = Config {
        command_line: "-v serial=3".into(),
        kexts: vec![
            Kext {
                path: "Kexts/One.kext".into(),
                id: "org.example.synthetic.one".into(),
                info: &info_one,
                executable: &one,
                early: false,
            },
            Kext {
                path: "Kexts/Two.kext".into(),
                id: "org.example.synthetic.two".into(),
                info: &info_two,
                executable: &two,
                early: false,
            },
        ],
        ..Config::default()
    };
    let mut ram = Ram::new(&m);
    let mut log = Vec::new();
    let h = boot::prepare(
        &m,
        &o.files(),
        &config,
        &mut ram,
        LIMIT,
        &[7; 48],
        &mut |a| log.push(alloc::format!("{a}")),
    )
    .unwrap();
    assert_eq!(
        digest(&mut ram, &h),
        "62f2b0139c40cccc0f66823ab2e04bf48ad01d0cdf824deec61964edf29a5545b777306cc8982823f6e1394eadf8817c"
    );
    assert_eq!(
        log,
        [
            "NVRAM bank 1 of 2, generation 7",
            "kernel collection: 1 entries, 0x14000 bytes at 0x100100000",
            "0 PAC spins made nops",
            "PAC keys set at the reset vector, 0x100104000",
            "AuxKC: 98304 bytes, 2 kext(s), 8 fixups, \
             BootKCID <data>WlpaWlpaWlpaWlpaWlpaWg==</data>",
            "AuxKC: kext org.example.synthetic.one at 0x4000 (slid 0xfffffe00200e8000), \
             code 0x4000, kmod 0x6000",
            "AuxKC: kext org.example.synthetic.two at 0x8000 (slid 0xfffffe00200ec000), \
             code 0x4000, kmod 0xa000",
            "AuxKC placed at phys 0x1000e4000, virt 0xfffffe00200e4000, 0x18000 bytes, \
             2 kext(s)",
            "physBase 0x100000000 virtBase 0xfffffe0020000000 top 0x100128000 \
             memSize 0x1ffb38000 slide 0x190fc000",
        ]
    );
}

/// The synthetic collection with a prelink info after its last segment, one
/// page that `info`'s text begins.
fn collection_with_prelink_info(info: &str) -> Vec<u8> {
    let mut d = kernel_collection();
    let (off, u32_at) = (d.len() as u64, |d: &[u8], at: usize| {
        u32::from_le_bytes(d[at..at + 4].try_into().unwrap())
    });
    let (ncmds, size) = (u32_at(&d, 16), u32_at(&d, 20));
    let at = 32 + size as usize;
    let mut lc = vec![0u8; 72];
    lc[..4].copy_from_slice(&0x19u32.to_le_bytes());
    lc[4..8].copy_from_slice(&72u32.to_le_bytes());
    lc[8..22].copy_from_slice(b"__PRELINK_INFO");
    for (o, v) in [(24, LO + off), (32, 0x4000), (40, off), (48, 0x4000)] {
        lc[o..o + 8].copy_from_slice(&v.to_le_bytes());
    }
    d[at..at + 72].copy_from_slice(&lc);
    d[16..20].copy_from_slice(&(ncmds + 1).to_le_bytes());
    d[20..24].copy_from_slice(&(size + 72).to_le_bytes());
    d.resize(off as usize + 0x4000, 0);
    d[off as usize..off as usize + info.len()].copy_from_slice(info.as_bytes());
    d
}

/// An early kext is named by the Boot KC's prelink info, at its run-time
/// address less the slide the kernel adds to what it reads there, and not by
/// the Auxiliary KC's; one that is not early is named by that alone.
#[test]
fn early_kext_is_registered_with_the_kernels_own() {
    let (one, two) = ("org.example.synthetic.one", "org.example.synthetic.two");
    let mut o = Objects::new();
    let own = "<dict><key>_PrelinkInfoDictionary</key><array><dict/></array></dict>";
    o.kernel = im4p(b"krnl", &collection_with_prelink_info(own));
    let (m, exe) = (machine(), crate::kext::tests::kext());
    let infos = [info(one), info(two)];
    let kext = |id: &str, info, early| Kext {
        path: alloc::format!("Kexts/{id}.kext"),
        id: id.into(),
        info,
        executable: &exe,
        early,
    };
    let config = Config {
        kexts: vec![kext(one, &infos[0], true), kext(two, &infos[1], false)],
        ..Config::default()
    };
    let (mut ram, mut log) = (Ram::new(&m), Vec::new());
    let h = boot::prepare(
        &m,
        &o.files(),
        &config,
        &mut ram,
        LIMIT,
        &[7; 48],
        &mut |a| {
            log.push(alloc::format!("{a}"));
        },
    )
    .unwrap();
    // An address the log gives after `key`.
    let logged = |key: &str| {
        let l = log.iter().find(|l| l.contains(key)).unwrap();
        let v = &l[l.find(key).unwrap() + key.len()..];
        u64::from_str_radix(v.split([',', ' ', ')']).next().unwrap(), 16).unwrap()
    };
    let (aux_pa, aux_va, slide) = (
        logged("AuxKC placed at phys 0x"),
        logged(", virt 0x"),
        logged("slide 0x"),
    );
    let (at, len) = h.written[0];
    let mem = ram.bytes(at, len as usize).unwrap();
    // The dicts of the two prelink infos that name `id`, by where they are.
    let named = |id: &str| -> Vec<(u64, String)> {
        let name = alloc::format!("<string>{id}</string>").into_bytes();
        mem.windows(name.len())
            .enumerate()
            .filter(|(_, w)| *w == name)
            .map(|(i, _)| {
                let rest = &mem[i..];
                let end = rest.windows(8).position(|w| w == b"</array>").unwrap();
                let text = core::str::from_utf8(&rest[..end]).unwrap().into();
                (at + i as u64, text)
            })
            .collect()
    };
    let value = |dict: &str, key: &str| -> u64 {
        let v = &dict[dict.find(key).unwrap() + key.len()..];
        let v = v.strip_prefix("</key><integer>").unwrap();
        v[..v.find('<').unwrap()].parse::<i64>().unwrap() as u64
    };
    let kc = logged("bytes at 0x");
    let (first, second) = (named(one), named(two));
    assert_eq!((first.len(), second.len()), (1, 1));
    assert!(
        first[0].0 > kc && second[0].0 < kc,
        "{kc:#x}: {first:?} {second:?}"
    );
    // Both are laid out alike, a kext's 16 KiB apart.
    let load = |d: &str| value(d, "_PrelinkExecutableLoadAddr");
    let kmod = |d: &str| value(d, "_PrelinkKmodInfo");
    assert_eq!(load(&second[0].1), 0x8000);
    assert_eq!(load(&first[0].1).wrapping_add(slide), aux_va + 0x4000);
    assert_eq!(
        kmod(&first[0].1).wrapping_add(slide),
        aux_va + kmod(&second[0].1) - 0x4000
    );
    // The kernel takes a kmod_info's address from the dict where it is 0,
    // and slides it by its collection's slide where it is not.
    let address = |kmod_info: u64| {
        let i = (aux_pa - at + kmod_info + 0x9c) as usize;
        u64::from_le_bytes(mem[i..i + 8].try_into().unwrap())
    };
    assert_eq!(address(kmod(&second[0].1)), 0x8000);
    assert_eq!(address(kmod(&second[0].1) - 0x4000), 0);
    assert!(log.contains(&"Boot KC: 1 kext(s) registered with the kernel's own".to_string()));
}

/// The restore boot's objects but NVRAM and the manifests, which it shares
/// with the installed boot's.
struct RestoreObjects {
    kernelcache: Vec<u8>,
    device_tree: Vec<u8>,
    trust_cache: Vec<u8>,
    ramdisk: Vec<u8>,
}

impl RestoreObjects {
    fn new() -> RestoreObjects {
        let rd: Vec<u8> = (0..0x10000u32).map(|i| (i * 7 % 251) as u8).collect();
        RestoreObjects {
            kernelcache: im4p(b"krnl", &kernel_collection()),
            device_tree: im4p(b"dtre", &template()),
            trust_cache: im4p(b"rtsc", &[0x55; 0x100]),
            ramdisk: im4p(b"rdsk", &rd),
        }
    }

    fn input<'a>(&'a self, o: &'a Objects) -> Input<'a> {
        let parse = |d| crate::img4::parse_im4p(d).unwrap();
        Input {
            kernelcache: parse(&self.kernelcache),
            device_tree: parse(&self.device_tree),
            trust_cache: parse(&self.trust_cache),
            ramdisk: parse(&self.ramdisk),
            ramdisk_len: self.ramdisk.len(),
            apticket: &o.manifest,
            policy: &o.policy,
            nonce: &[0x66; 32],
            boot_args: "rd=md0 -restore",
        }
    }
}

/// The restore boot of the synthetic guest writes what it wrote when the
/// digest was taken, and logs the same lines.
#[test]
fn restore_boot_writes_the_same_bytes() {
    let (o, r) = (Objects::new(), RestoreObjects::new());
    let m = machine();
    let mut ram = Ram::new(&m);
    let mut log = Vec::new();
    let h = boot::prepare_restore(
        &m,
        &r.input(&o),
        &o.nvram,
        &mut ram,
        LIMIT,
        &[9; 48],
        &mut |a| log.push(alloc::format!("{a}")),
    )
    .unwrap();
    assert_eq!(
        digest(&mut ram, &h),
        "4bf9d7cdce7be0e3dfd759e81913c42ea366f5a61a9efcd7426a832968e4a87d85d506b1c711912bfb6f35f9e825b72b"
    );
    assert_eq!(
        log,
        [
            "restore NVRAM: bank 1 of 2, generation 7",
            "restore kernel collection: 1 entries, 0x14000 bytes at 0x100dd8000",
            "0 PAC spins made nops",
            "PAC keys set at the reset vector, 0x100ddc000",
            "ramdisk 0x10000 bytes at 0x100e00000, trust cache at 0x100dd4000",
            "physBase 0x100000000 virtBase 0xfffffe0022000000 top 0x100e10000 \
             memSize 0x1ffb38000 slide 0x1bdd4000",
        ]
    );
}

/// Both boots leave the keys the firmware sets on the boot CPU, as
/// [`boot::pac_keys`] derives them, at the kernel's reset vector, and stop
/// at a kernel whose vector they don't know.
#[test]
fn both_boots_set_the_keys_at_the_reset_vector() {
    let (mut o, mut r) = (Objects::new(), RestoreObjects::new());
    let m = machine();
    let seed = [3; 48];
    let run = |o: &Objects, r: &RestoreObjects, restore: bool| {
        let mut ram = Ram::new(&m);
        let mut log = |_: fmt::Arguments<'_>| {};
        let done = if restore {
            boot::prepare_restore(&m, &r.input(o), &o.nvram, &mut ram, LIMIT, &seed, &mut log)
        } else {
            boot::prepare(
                &m,
                &o.files(),
                &Config::default(),
                &mut ram,
                LIMIT,
                &seed,
                &mut log,
            )
        };
        // The instructions take the first 72 bytes of the entry's page.
        done.map(|h| ram.bytes((h.entry & !0xfff) + 72, 80).unwrap().to_vec())
    };
    let keys: Vec<u8> = boot::pac_keys(&seed)
        .iter()
        .flat_map(|k| k.to_le_bytes())
        .collect();
    for restore in [false, true] {
        assert_eq!(run(&o, &r, restore).unwrap(), keys);
    }
    let mut kc = kernel_collection();
    kc[0x4004..0x4008].fill(0);
    o.kernel = im4p(b"krnl", &kc);
    r.kernelcache = im4p(b"krnl", &kc);
    for restore in [false, true] {
        assert_eq!(
            run(&o, &r, restore).unwrap_err().to_string(),
            "the page of the kernel's entry point, 0xfffffe0007008480, doesn't start with the \
             reset vector that sets the other CPUs' pointer authentication keys"
        );
    }
}

/// Where the hypervisor keeps the keys, both boots leave the kernel's calls
/// for them and its reset vector as they are, and say so. Elsewhere the same
/// kernel's spin is a `nop`.
#[test]
fn both_boots_leave_the_keys_to_a_hypervisor_that_keeps_them() {
    let (mut o, mut r) = (Objects::new(), RestoreObjects::new());
    let mut kc = kernel_collection();
    // hvc #0; cbnz x0, .
    kc[0x4600..0x4608].copy_from_slice(&[0x02, 0, 0, 0xd4, 0, 0, 0, 0xb5]);
    o.kernel = im4p(b"krnl", &kc);
    r.kernelcache = im4p(b"krnl", &kc);
    let run = |restore: bool, hypervisor_keys: bool| {
        let m = Machine {
            hypervisor_keys,
            ..machine()
        };
        let (mut ram, mut lines) = (Ram::new(&m), Vec::new());
        let seed = [3; 48];
        let mut log = |a: fmt::Arguments<'_>| lines.push(alloc::format!("{a}"));
        let h = if restore {
            boot::prepare_restore(&m, &r.input(&o), &o.nvram, &mut ram, LIMIT, &seed, &mut log)
        } else {
            boot::prepare(
                &m,
                &o.files(),
                &Config::default(),
                &mut ram,
                LIMIT,
                &seed,
                &mut log,
            )
        }
        .unwrap();
        lines.retain(|l| l.contains("PAC"));
        let code = ram.bytes(h.entry & !0xfff, 0x4000).unwrap().to_vec();
        (code, lines)
    };
    for restore in [false, true] {
        let (code, lines) = run(restore, true);
        assert!(code == kc[0x4000..0x8000]);
        assert_eq!(
            lines,
            ["the hypervisor keeps the PAC keys: the kernel's calls for them stay as they are"]
        );
        let (code, lines) = run(restore, false);
        assert_eq!(code[0x604..0x608], 0xd503_201fu32.to_le_bytes());
        assert!(code[..0x200] != kc[0x4000..0x4200]);
        assert_eq!(lines[0], "1 PAC spins made nops");
        assert_eq!(lines.len(), 2);
    }
}

/// On a counter faster than a Mac's, both boots have the kernel
/// count at 24 MHz and tell it that rate in the device tree. A kernel whose
/// code isn't as expected keeps it and is told the counter's own rate. At 24
/// MHz, or with no rate, the kernel's code stays as it is.
#[test]
fn both_boots_have_the_kernel_count_at_24_mhz() {
    let (mut o, mut r) = (Objects::new(), RestoreObjects::new());
    let key = "timebase-frequency";
    let (mut tree, _) = Node::parse(&template()).unwrap();
    for cpu in &mut tree.find_mut("cpus").unwrap().children {
        cpu.set_u32(key, 24_000_000);
    }
    o.device_tree = img4(&im4p(b"dtre", &tree.serialize()), &boot_manifest());
    r.device_tree = im4p(b"rdtr", &tree.serialize());
    // The kernel's own __TEXT_EXEC, the collection's, and in it a read of the
    // counter, a setting of the timer and the word to user space.
    let mut kc = kernel_collection();
    let put = |d: &mut [u8], at: usize, words: &[u32]| {
        for (i, w) in words.iter().enumerate() {
            d[at + 4 * i..at + 4 * i + 4].copy_from_slice(&w.to_le_bytes());
        }
    };
    put(&mut kc, 0x1010, &[2, 24 + 72]);
    let segment = kc[32 + 72..32 + 2 * 72].to_vec();
    kc[0x1000 + 56..0x1000 + 56 + 72].copy_from_slice(&segment);
    let code = [
        0xd53b_e048, // mrs x8, cntvct_el0
        0xd51b_e300, // msr cntv_tval_el0, x0
        0x5280_0028, // mov w8, #1
        0x3902_4128, // strb w8, [x9, #0x90]
        0xd65f_03c0, // ret
    ];
    let mut without = kc.clone();
    put(&mut kc, 0x4600, &code);
    put(&mut without, 0x4600, &code[1..]);
    // The same collection, whose kernel goes by another name.
    let mut unnamed = kc.clone();
    let name = b"com.apple.kernel\0";
    let at = unnamed.windows(name.len()).position(|w| w == name).unwrap();
    unnamed[at] = b'x';

    let mut run = |kc: &[u8], timebase_hz: u32, restore: bool| {
        o.kernel = im4p(b"krnl", kc);
        r.kernelcache = im4p(b"krnl", kc);
        let m = Machine {
            timebase_hz,
            hypervisor_keys: true,
            ..machine()
        };
        let (mut ram, mut lines) = (Ram::new(&m), Vec::new());
        let seed = [3; 48];
        let mut log = |a: fmt::Arguments<'_>| lines.push(alloc::format!("{a}"));
        let h = if restore {
            boot::prepare_restore(&m, &r.input(&o), &o.nvram, &mut ram, LIMIT, &seed, &mut log)
        } else {
            boot::prepare(
                &m,
                &o.files(),
                &Config::default(),
                &mut ram,
                LIMIT,
                &seed,
                &mut log,
            )
        }
        .unwrap();
        lines.retain(|l| l.contains("counter"));
        let code = ram.bytes(h.entry & !0xfff, 0x4000).unwrap().to_vec();
        let args = ram.bytes(h.boot_args, 0x70).unwrap();
        let word = |at: usize| u64::from_le_bytes(args[at..at + 8].try_into().unwrap());
        let (at, len) = (word(0x60) - word(8) + word(16), word(0x68) as u32);
        let (tree, _) = Node::parse(ram.bytes(at, len as usize).unwrap()).unwrap();
        let cpus = &tree.find("cpus").unwrap().children;
        assert_eq!(cpus.len(), 2);
        assert_eq!(cpus[0].get_u32(key), cpus[1].get_u32(key));
        (code, cpus[0].get_u32(key).unwrap(), lines)
    };
    let own = |kc: &[u8]| kc[0x4000..0x8000].to_vec();
    for restore in [false, true] {
        for (hz, want) in [
            (0, 24_000_000),
            (24_000_000, 24_000_000),
            (19_200_000, 19_200_000),
        ] {
            let (code, told, lines) = run(&kc, hz, restore);
            assert!(code == own(&kc) && told == want && lines.is_empty());
        }
        let (code, told, lines) = run(&kc, 1_000_000_000, restore);
        assert!(code[0x600..0x614] != kc[0x4600..0x4614] && told == 24_000_000);
        assert!(code[..0x600] == kc[0x4000..0x4600]);
        assert_eq!(
            lines,
            [
                "the counter runs at 1000000000 Hz: the kernel's 1 reads of it and 1 settings of \
              its timer now count at 24 MHz"
            ]
        );
        let (code, told, lines) = run(&without, 1_000_000_000, restore);
        assert!(code == own(&without) && told == 1_000_000_000);
        assert_eq!(
            lines,
            [
                "the counter runs at 1000000000 Hz, and macOS expects 24 MHz: the kernel can't be \
              made to count so, as it has 0 reads of the counter, 1 settings of the timer and 1 \
              words to user space about the counter"
            ]
        );
        let (code, told, lines) = run(&unnamed, 1_000_000_000, restore);
        assert!(code == own(&unnamed) && told == 1_000_000_000);
        assert!(lines[0].contains("0 reads of the counter, 0 settings of the timer"));
    }
}

/// `CsrActiveConfig` reaches `/chosen/asmb` in the two properties the kernel
/// reads, over the policy's own, and is logged. Without it the policy's stay.
/// The policy's security level, `smb0` and `smb1`, stays either way.
#[test]
fn the_sip_flags_reach_the_device_tree() {
    let mut o = Objects::new();
    let m = machine();
    // The tree's lp-sip0, lp-sip1, lp-smb0 and lp-smb1, and the log's line.
    let run = |o: &Objects, flags: Option<u32>| {
        let mut ram = Ram::new(&m);
        let mut logged = Vec::new();
        let config = Config {
            csr_active_config: flags,
            ..Config::default()
        };
        let h = boot::prepare(
            &m,
            &o.files(),
            &config,
            &mut ram,
            LIMIT,
            &[7; 48],
            &mut |a| logged.push(alloc::format!("{a}")),
        )
        .unwrap();
        // The boot arguments give the tree's virtual address and length.
        let args = ram.bytes(h.boot_args, 0x70).unwrap();
        let word = |at: usize| u64::from_le_bytes(args[at..at + 8].try_into().unwrap());
        let (at, len) = (word(0x60) - word(8) + word(16), word(0x68) as u32);
        let (tree, _) = Node::parse(ram.bytes(at, len as usize).unwrap()).unwrap();
        let asmb = tree.find("chosen/asmb").unwrap();
        logged.retain(|l| l.starts_with("SIP"));
        let given = ["lp-sip0", "lp-sip1", "lp-smb0", "lp-smb1"]
            .map(|name| asmb.get(name).map(<[u8]>::to_vec));
        (given, logged.pop())
    };
    let line = |flags: u32| Some(alloc::format!("SIP flags {flags:#x}, from CsrActiveConfig"));
    let sip = |sip0: u64, sip1: u32| {
        (
            Some(sip0.to_le_bytes().to_vec()),
            Some(sip1.to_le_bytes().to_vec()),
        )
    };
    let yes = || Some(vec![1]);

    // The synthetic policy has smb0 alone, Reduced Security.
    assert_eq!(run(&o, None), ([None, None, yes(), None], None));
    for (flags, root) in [(0x7f, 0), (0x87f, 1), (0, 0)] {
        let (sip0, sip1) = sip(flags.into(), root);
        let want = [sip0, sip1, yes(), None];
        assert_eq!(run(&o, Some(flags)), (want, line(flags)));
    }

    // A guest whose own policy has SIP off and an unauthenticated root.
    let own = manifest(&[entry(
        b"MANP",
        &[
            int(b"sip0", 0x7f),
            boolean(b"sip1", true),
            boolean(b"smb0", true),
        ],
    )]);
    o.policy = img4(&im4p(b"lpol", &[0; 16]), &own);
    let (sip0, sip1) = sip(0x7f, 1);
    assert_eq!(run(&o, None), ([sip0, sip1, yes(), None], None));
    let (sip0, sip1) = sip(0, 0);
    let on = [sip0, sip1, yes(), None];
    assert_eq!(run(&o, Some(0)), (on, line(0)));
}

/// Both boots check that the kernel collection ends below the limit before
/// they unpack it, and stop with a line that says where it ends.
#[test]
fn a_collection_past_the_limit_stops_both_boots_before_unpacking() {
    let (o, r) = (Objects::new(), RestoreObjects::new());
    let m = machine();
    let limit = m.ram_base + 0x8000;
    let past = |e: boot::Error| match e {
        boot::Error::NoRoom(s) => {
            s.starts_with("the kernel collection ends at ")
                && s.ends_with(", past 0x100008000, where the kernel's static memory must end")
        }
        _ => false,
    };
    let mut ram = Ram::new(&m);
    let e = boot::prepare(
        &m,
        &o.files(),
        &Config::default(),
        &mut ram,
        limit,
        &[7; 48],
        &mut |_| {},
    )
    .unwrap_err();
    assert!(past(e.clone()), "{e}");
    // Nothing of the collection was unpacked.
    assert!(ram.low.iter().all(|&b| b == 0));
    let mut ram = Ram::new(&m);
    let e = boot::prepare_restore(
        &m,
        &r.input(&o),
        &o.nvram,
        &mut ram,
        limit,
        &[9; 48],
        &mut |_| {},
    )
    .unwrap_err();
    assert!(past(e.clone()), "{e}");
    // Nothing of the collection was unpacked.
    assert!(ram.low.iter().all(|&b| b == 0));
}
