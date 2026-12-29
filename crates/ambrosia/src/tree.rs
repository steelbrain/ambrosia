//! The device tree the kernel gets: the guest's template, `devicetree.img4`,
//! filled in as iBoot fills it.
//!
//! docs/internals/replacing-iboot.md, "The device tree", says what iBoot adds
//! to the template. Ambrosia writes the same, from the same inputs: the machine's
//! config block, the boot objects and manifests on the guest's disks, NVRAM,
//! and the memory layout. What it leaves out on purpose is said where it
//! happens.

use crate::adt::Node;
use crate::graphics::Framebuffer;
use crate::im4m::{self, Entry, Manifest, Value};
use crate::sha384::{Sha384, sha384};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

/// The machine: its fixed layout, its config block, and the display a
/// graphics driver module set up.
#[derive(Debug, Clone)]
pub struct Machine {
    /// Where RAM starts.
    pub ram_base: u64,
    /// How much RAM there is, in bytes.
    pub ram_size: u64,
    /// The PCIe MMIO window, as its base and size.
    pub pcie_window: (u64, u64),
    /// How many CPUs the machine has.
    pub cpus: u32,
    /// The generic timer's frequency in Hz, as `CNTFRQ_EL0` gives it in 32
    /// bits, or 0 if nothing has set that register.
    pub timebase_hz: u32,
    /// The VM's ECID, its unique chip ID.
    pub ecid: u64,
    /// The random value the VMM draws for the VM.
    pub rnd: u32,
    /// The serial number, `SrNm` in the system configuration.
    pub serial: String,
    /// The model number, `Mod#` in the system configuration.
    pub model: String,
    /// The region, `Regn` in the system configuration.
    pub region: String,
    /// The SoC's name, for `/product/product-soc-name`.
    pub soc_name: String,
    /// The platform's name, which iBoot writes to the root's
    /// `platform-name`.
    pub platform_name: String,
    /// The chip's ID, for `/chosen/chip-id`. The boot manifest's `CHIP`
    /// must be this: Apple personalizes a manifest for one chip and board.
    pub chip_id: u32,
    /// The board's ID, for `/chosen/board-id`, which the boot manifest's
    /// `BORD` must be.
    pub board_id: u32,
    /// The display a graphics driver module set up, if any (`graphics.rs`),
    /// which the kernel's console takes over. It says how many displays the
    /// module's device drives.
    pub display: Option<Framebuffer>,
    /// The names of the displays' nodes under `/arm-io`, display 0's first,
    /// from the configuration (`Graphics` > `DisplayNode`). Only those for
    /// the displays the device drives are written, and only with a display
    /// ([`display_nodes`]).
    pub display_nodes: Vec<String>,
    /// Whether the machine has avp-rtc, the clock macOS keeps its offset to
    /// calendar time with: its ID register reads 0xf001, which is how iBoot
    /// tells.
    pub avp_rtc: bool,
    /// Whether the hypervisor keeps the guest's pointer authentication keys:
    /// it takes the kernel's own calls for them, which most refuse.
    pub hypervisor_keys: bool,
}

/// What Ambrosia read from the guest's disks, besides the kernel.
pub struct Objects<'a> {
    /// The volume group's UUID, as text.
    pub volume_group: &'a str,
    /// The boot directory's name: the boot manifest's SHA-384, in hex.
    pub boot_dir: &'a str,
    /// `apticket.der`, the manifest of every boot object.
    pub manifest: &'a [u8],
    /// The LocalPolicy's manifest.
    pub policy: &'a [u8],
    /// The system firmware's manifest, `SFR/current/apticket.der`.
    pub sfr_manifest: &'a [u8],
    /// The `isys` payload: the root hash of the OS.
    pub root_hash: &'a [u8],
    /// The `csys` payload: the root hash of BaseSystem.
    pub base_root_hash: &'a [u8],
    /// The current NVRAM bank's contents.
    pub nvram: &'a [u8],
    /// The current NVRAM bank's index.
    pub nvram_bank: u32,
    /// How many banks NVRAM has.
    pub nvram_banks: u32,
    /// The size of an NVRAM bank, in bytes.
    pub nvram_bank_size: u32,
}

/// Where things are in memory, as the tree records them. Each range is a
/// physical address and a size in bytes.
#[derive(Debug, Clone, Copy, Default)]
pub struct Placement {
    /// The device tree.
    pub device_tree: (u64, u64),
    /// The trust caches.
    pub trust_cache: (u64, u64),
    /// The boot arguments.
    pub boot_args: (u64, u64),
    /// SEPFW, which is empty.
    pub sepfw: (u64, u64),
    /// The kernel collection's read-only part.
    pub kc_ro: (u64, u64),
    /// The kernel collection's writable part.
    pub kc_rw: (u64, u64),
    /// The kernel collection's `__LINKEDIT`.
    pub kc_le: (u64, u64),
    /// The kernel collection's entry point, as a slid virtual address.
    pub kc_entry: u64,
    /// The kernel collection's base, as a slid virtual address.
    pub kc_virt: u64,
    /// The boot manifest, for `/chosen/boot-object-manifests`.
    pub manifest: (u64, u64),
    /// The LocalPolicy's manifest, for `/chosen/boot-object-manifests`.
    pub policy: (u64, u64),
    /// The system firmware's manifest, for `/chosen/boot-object-manifests`.
    pub sfr_manifest: (u64, u64),
    /// The carveout at the top of RAM that holds the manifests.
    pub manifests_region: (u64, u64),
    /// The panic log's carveout.
    pub pram: (u64, u64),
    /// The framebuffer's carveout.
    pub vram: (u64, u64),
    /// The kernel's memory: from its physical base to the carveouts.
    pub kernel_memory: (u64, u64),
    /// A boot-placed Auxiliary KC, below the Boot KC, advertised as
    /// `/chosen/memory-map/AuxKC-mach_header`. Zero size when none.
    pub aux_kc: (u64, u64),
    /// The restore ramdisk, advertised as `/chosen/memory-map/RAMDisk` so the
    /// restore kernel mounts it as `md0`. Zero size on an installed-system
    /// boot, which places no ramdisk.
    pub ramdisk: (u64, u64),
    /// The rate the kernel counts at, in Hz: the counter's own, or a Mac's
    /// where its code was made to scale the count ([`crate::counter`]). 0
    /// leaves the template's.
    pub timebase_hz: u32,
}

/// Why the template couldn't be filled in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// A node the template must have, by its path.
    Missing(&'static str),
    /// A manifest doesn't parse: which, the boot manifest or the
    /// LocalPolicy's, and why.
    Manifest(&'static str, im4m::Error),
    /// A root hash payload that isn't the 208-byte form.
    BadRootHash,
    /// arm-io's `ranges` aren't the one range every template has, don't
    /// start below the PCIe window, or run past the end of the address space.
    BadArmIoRanges,
    /// A CPU's `timebase-frequency` is this many bytes long, neither 4 nor 8.
    BadTimebase(usize),
    /// A template directive asks for a value longer than 4 KiB, which no
    /// template's directives do.
    BadDirective,
    /// `/arm-io` already has a child named as a display's node: the
    /// display's index.
    DisplayNodeTaken(usize),
    /// The boot manifest has no such property, `CHIP` or `BORD`, so it
    /// names no chip or board it was personalized for.
    NoMachineId(&'static str),
    /// The boot manifest was personalized for another machine: its `CHIP`
    /// or `BORD`, as it gives it, is not the machine's.
    OtherMachine {
        /// The property, `CHIP` or `BORD`.
        property: &'static str,
        /// The manifest's value.
        manifest: u64,
        /// The machine's.
        machine: u32,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Missing(path) => write!(f, "the device tree template has no {path} node"),
            Error::Manifest(which, e) => write!(f, "{which} doesn't parse: {e}"),
            Error::BadRootHash => f.write_str("a root hash is not 208 bytes long"),
            Error::BadArmIoRanges => f.write_str(
                "/arm-io's ranges are not one range that starts at or below the PCIe window \
                 and ends in the address space",
            ),
            Error::BadTimebase(len) => write!(
                f,
                "a CPU's timebase-frequency in the device tree template is {len} bytes long, \
                 not 4 or 8"
            ),
            Error::BadDirective => {
                f.write_str("a directive in the device tree template asks for more than 4 KiB")
            }
            Error::DisplayNodeTaken(i) => write!(
                f,
                "/arm-io already has a node with display {i}'s name in Graphics.DisplayNode"
            ),
            Error::NoMachineId(property) => write!(
                f,
                "the boot manifest has no {property}, so it names no machine it was personalized for"
            ),
            Error::OtherMachine {
                property,
                manifest,
                machine,
            } => write!(
                f,
                "the boot manifest's {property} is {manifest:#x}, not the machine's {machine:#x}, \
                 so it was personalized for another machine"
            ),
        }
    }
}

/// The panic log carveout's size, `/chosen/embedded-panic-log-size`.
pub const PRAM_SIZE: u64 = 0x1fc000;

/// Ambrosia's version. The core's unit tests take a fixed one, so that the
/// digests they pin of what a boot writes hold from one release to the next.
const VERSION: &str = if cfg!(test) {
    "0.0.0"
} else {
    env!("CARGO_PKG_VERSION")
};

/// The firmware's name, where iBoot gives its version.
pub fn firmware_version() -> String {
    format!("Ambrosia-{VERSION}")
}

/// `b` in upper-case hex.
fn hex_upper(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02X}")).collect()
}

/// A range as the tree holds it: its address, then its size, each 64 bits.
fn range(r: (u64, u64)) -> [u8; 16] {
    let mut v = [0u8; 16];
    v[..8].copy_from_slice(&r.0.to_le_bytes());
    v[8..].copy_from_slice(&r.1.to_le_bytes());
    v
}

/// A field of `len` bytes holding `s` and zeroes, `s` cut to leave at least
/// one zero.
fn padded(s: &str, len: usize) -> Vec<u8> {
    let mut v = alloc::vec![0u8; len];
    let n = s.len().min(len.saturating_sub(1));
    v[..n].copy_from_slice(&s.as_bytes()[..n]);
    v
}

/// `n` bytes of the VM's random value, repeated, as iBoot fills its random
/// fields.
fn repeated(rnd: u32, n: usize) -> Vec<u8> {
    rnd.to_le_bytes().iter().copied().cycle().take(n).collect()
}

/// The system configuration keys the config block gives, each with its
/// value.
fn syscfg(m: &Machine) -> [(&'static [u8; 4], &str); 3] {
    [
        (b"SrNm", &m.serial),
        (b"Mod#", &m.model),
        (b"Regn", &m.region),
    ]
}

/// The system configuration iBoot builds from the config block, as
/// `/chosen/syscfg-v2-data`: an `SCfg` header, one `CNTB` record per key,
/// then each value in a 32-byte slot.
fn syscfg_v2(m: &Machine) -> Vec<u8> {
    let keys = syscfg(m);
    let data_at = 0xa4u32;
    let size = data_at + 32 * keys.len() as u32;
    let mut v = Vec::with_capacity(size as usize);
    v.extend(b"gfCS");
    v.extend(size.to_le_bytes());
    v.extend(size.to_le_bytes());
    v.extend([2, 0, 2, 0, 0, 0, 0, 0]);
    v.extend((keys.len() as u32).to_le_bytes());
    for (i, (key, value)) in keys.iter().enumerate() {
        v.extend(b"BTNC");
        let mut k = **key;
        k.reverse();
        v.extend(k);
        v.extend((value.len() as u32).to_le_bytes());
        v.extend((data_at + 32 * i as u32).to_le_bytes());
        v.extend([0; 4]);
    }
    v.resize(data_at as usize, 0);
    for (_, value) in keys {
        v.extend(padded(value, 32));
    }
    v
}

/// The longest value a template directive may ask for. The templates'
/// directives ask for 64 bytes at most, so a longer length is a corrupt
/// template, which Ambrosia would otherwise allocate for.
const DIRECTIVE_MAX: usize = 0x1000;

/// A directive's length, in hex, if it is one.
fn directive_len(s: &str) -> Result<Option<usize>, Error> {
    match usize::from_str_radix(s.trim_start_matches("0x"), 16) {
        Ok(len) if len > DIRECTIVE_MAX => Err(Error::BadDirective),
        Ok(len) => Ok(Some(len)),
        Err(_) => Ok(None),
    }
}

/// A template directive: `syscfg/<key>[/<len>][,zeroes/<len>]`, or
/// `macaddr/<name>,syscfg/<key>/6`. Gives the value to set, or `None` to
/// drop the property, as iBoot drops one it has no value for.
fn directive(spec: &[u8], m: &Machine) -> Result<Option<Vec<u8>>, Error> {
    let spec = spec.split(|&b| b == 0).next().unwrap_or_default();
    let Ok(spec) = core::str::from_utf8(spec) else {
        return Ok(None);
    };
    for part in spec.split(',') {
        let mut f = part.split('/');
        match (f.next(), f.next(), f.next()) {
            (Some("syscfg"), Some(key), len) => {
                let Some((_, value)) = syscfg(m)
                    .into_iter()
                    .find(|(k, _)| k.as_slice() == key.as_bytes())
                else {
                    continue;
                };
                let len = match len {
                    Some(len) => directive_len(len)?,
                    None => None,
                };
                return Ok(Some(padded(value, len.unwrap_or(value.len() + 1))));
            }
            (Some("zeroes"), Some(len), None) => {
                return Ok(directive_len(len)?.map(|len| alloc::vec![0; len]));
            }
            _ => {}
        }
    }
    Ok(None)
}

/// Checks that the boot manifest's `CHIP` and `BORD` are the machine's
/// chip and board IDs, which iBoot writes to `/chosen`: the kernel checks
/// the manifest against them, and a manifest without them, or with others,
/// is not one personalized for this machine.
fn check_machine_ids(manifest: &Manifest<'_>, m: &Machine) -> Result<(), Error> {
    for (property, machine) in [("CHIP", m.chip_id), ("BORD", m.board_id)] {
        let code = property.as_bytes().try_into().unwrap();
        match manifest.get(code) {
            Some(Value::Int(v)) if v == u64::from(machine) => {}
            Some(Value::Int(v)) => {
                return Err(Error::OtherMachine {
                    property,
                    manifest: v,
                    machine,
                });
            }
            _ => return Err(Error::NoMachineId(property)),
        }
    }
    Ok(())
}

/// A manifest property as iBoot writes it into the tree: a boolean as 32
/// bits, an integer as 64, data and strings as their bytes.
fn manifest_value(v: Value<'_>) -> Vec<u8> {
    match v {
        Value::Bool(b) => u32::from(b).to_le_bytes().to_vec(),
        Value::Int(i) => i.to_le_bytes().to_vec(),
        Value::Data(d) | Value::String(d) => d.to_vec(),
    }
}

/// The LocalPolicy property `key` as `/chosen/asmb` holds it: a boolean as one
/// byte, as iBoot writes `hrlp`, an integer as 64 bits, data as its bytes. The
/// kernel reads `lp-sip1` and `lp-sip2` as 32-bit booleans as it starts, and
/// panics on another size, so those two get 32 bits.
fn policy_value(key: &[u8; 4], v: Value<'_>) -> Vec<u8> {
    match v {
        Value::Bool(b) if matches!(key, b"sip1" | b"sip2") => u32::from(b).to_le_bytes().to_vec(),
        Value::Bool(b) => alloc::vec![u8::from(b)],
        Value::Int(i) => i.to_le_bytes().to_vec(),
        Value::Data(d) | Value::String(d) => d.to_vec(),
    }
}

/// The LocalPolicy properties iBoot passes on as `lp-<code>`. The `sip*`
/// and `smb*` ones carry a policy below Full Security, and are passed on when
/// a policy has them.
const POLICY_KEYS: &[&[u8; 4]] = &[
    b"nsih", b"spih", b"stng", b"lpnh", b"rpnh", b"hrlp", b"sip0", b"sip1", b"sip2", b"sip3",
    b"smb0", b"smb1", b"smb2", b"smb3", b"smb4", b"auxp", b"auxi", b"auxr", b"coih",
];

/// Values iBoot writes into `/chosen` that depend on nothing it reads: this
/// machine's security state with Full Security, and its fixed facts.
const CHOSEN_U32: &[(&str, u32)] = &[
    ("mix-n-match-prevention-status", 1),
    ("secure-boot", 1),
    ("gid-aes-key", 1),
    ("uid-aes-key", 1),
    ("system-trusted", 1),
    ("sepfw-load-at-boot", 0),
    ("certificate-security-mode", 1),
    ("production-cert", 1),
    ("effective-production-status-ap", 1),
    ("effective-security-mode-ap", 1),
    ("certificate-production-status", 1),
    ("recovery-snag-key-pressed", 1),
    ("display-scale", 2),
    ("override-platform-only-code", 0),
    ("boot-command", 1),
    ("internal-use-only-unit", 0),
    ("engineering-use-only-unit", 0),
    ("factory-prerelease-global-trust", 0),
    ("sfr-internal-use-only-sw", 0),
    ("kernel-ctrr-to-be-enabled", 1),
    ("security-domain", 1),
    ("chip-epoch", 1),
    ("use-ddi-secure-boot", 1),
    ("allow-ecid-mismatch", 1),
    ("external-boot", 0),
    ("enable-avp-fairplay", 0),
    ("avp-features", 0),
    ("guest_amx_version", 0),
    ("sepfw-never-boot", 1),
    ("syscfg-late-kbgs-allow-load", 0),
    ("syscfg-late-kbgs-allow-unsealed", 0),
    ("syscfg-late-kbgs-format", 7),
    ("syscfg-late-kbgs-storage", 4),
    ("syscfg-late-kbgs-load-status", 4),
];

/// The system keybag description iBoot gives, as pairs of 32-bit values.
const CHOSEN_U32_PAIRS: &[(&str, [u32; 2])] = &[
    ("syscfg-keybag-ids-providers", [7, 1]),
    ("syscfg-erly-kbgs-allow-load", [1, 1]),
    ("syscfg-erly-kbgs-allow-unsealed", [1, 1]),
    ("syscfg-erly-kbgs-format", [2, 1]),
    ("syscfg-erly-kbgs-storage", [1, 1]),
    ("syscfg-erly-kbgs-load-status", [0, 4]),
];

/// The keybag strings iBoot gives, without a NUL.
const CHOSEN_STR: &[(&str, &str)] = &[
    ("syscfg-keybag-ids", "raVgADDA"),
    ("syscfg-erly-kbgs-data-class", "vpmvADDA"),
    ("syscfg-late-kbgs-data-class", "raVg"),
];

/// The range iBoot gives a memory map entry for something it didn't place:
/// all ones.
const NO_RANGE: [u8; 16] = [0xff; 16];

/// The objects this machine doesn't have, which the memory map lists with
/// [`NO_RANGE`] under their names and each of their parts'.
const ABSENT: &[&str] = &["AuxKC", "TXM", "CL4", "SPTM"];
/// The parts the memory map lists for an object, as `<object>-<part>`.
const PARTS: &[&str] = &[
    "rx",
    "ro",
    "rm",
    "rs",
    "bx",
    "rw",
    "le",
    "entry",
    "virt",
    "exception",
];

/// The boot objects iBoot loads, in its order. `logo` and `lpol` come with
/// their own manifests; the rest come with the boot manifest.
const OBJECTS: &[&str] = &["ibot", "dtre", "isys", "csys", "bstc", "trst", "krnl"];

/// The name of the sealed snapshot the system volume boots from. The root
/// hash payload is u32 {2, 0, 1, 0x20}, then three 64-byte slots, and slot
/// 0's first 32 bytes name the snapshot.
fn root_snapshot(root_hash: &[u8]) -> Result<String, Error> {
    if root_hash.len() != 208 {
        return Err(Error::BadRootHash);
    }
    Ok(format!(
        "com.apple.os.update-{}",
        hex_upper(&root_hash[16..48])
    ))
}

/// The node at `path` from the root of `tree`, which the template must have.
fn find<'a>(tree: &'a mut Node, path: &'static str) -> Result<&'a mut Node, Error> {
    tree.find_mut(path).ok_or(Error::Missing(path))
}

/// A kext Ambrosia placed, for the `/chosen/ambrosia` handover: the identifier
/// injected code looks it up by, and where it landed, as slid virtual
/// addresses that agree with what the kernel's OSKext reports.
pub struct PlacedKext<'a> {
    /// The kext's `CFBundleIdentifier`.
    pub id: &'a str,
    /// The slid virtual address of the kext's sub-header (its `mach_header`).
    pub base: u64,
    /// The kext's vmsize: the span of its placed segments.
    pub size: u64,
}

/// Fills in `tree`, the template, for this machine and these objects. `placed`
/// is the kexts Ambrosia placed, empty for a plain guest, which it records in
/// `/chosen/ambrosia` for injected code to read back from the device tree.
/// `restore` fills it for a restore boot instead of an installed-system one:
/// it keeps the `avp-ctrr` node, leaves out the sealed-system-volume fields
/// the ramdisk boot has none of, and names the ramdisk in the memory map
/// (through `at`). Its objects are the restore manifest and policy, and its
/// root hashes are empty.
// Each argument is a distinct input the fill needs; grouping them would not
// make the call clearer.
#[allow(clippy::too_many_arguments)]
pub fn populate(
    tree: &mut Node,
    m: &Machine,
    o: &Objects<'_>,
    at: &Placement,
    placed: &[PlacedKext<'_>],
    vtables: &[crate::vtdisc::Table],
    seed: &[u8; 48],
    restore: bool,
) -> Result<(), Error> {
    let manifest =
        Manifest::parse(o.manifest).map_err(|e| Error::Manifest("the boot manifest", e))?;
    let policy =
        Manifest::parse(o.policy).map_err(|e| Error::Manifest("the LocalPolicy's manifest", e))?;
    let boot_hash = sha384(o.manifest);

    fill_directives(tree, m)?;
    tree.set("platform-name", &padded(&m.platform_name, 32));

    chosen(
        find(tree, "/chosen")?,
        m,
        o,
        &manifest,
        &boot_hash,
        seed,
        restore,
    )?;
    copy_properties(
        find(tree, "/chosen/manifest-properties")?,
        manifest.entry(b"MANP"),
    );
    copy_properties(
        find(tree, "/chosen/manifest-object-properties")?,
        manifest.entry(b"krnl"),
    );
    boot_object_manifests(find(tree, "/chosen/boot-object-manifests")?, at);
    // Only when Ambrosia placed kexts or exported discriminators, so a plain
    // guest's tree is untouched.
    if !placed.is_empty() || !vtables.is_empty() {
        ambrosia(find(tree, "/chosen")?, at.kc_virt, placed, vtables);
    }
    secure_boot_hashes(find(tree, "/chosen/secure-boot-hashes")?, o, &boot_hash);
    local_policy(find(tree, "/chosen/asmb")?, &policy);
    memory_map(find(tree, "/chosen/memory-map")?, at);
    carveouts(find(tree, "/chosen/carveout-memory-map")?, at);

    // Only the CPUs the machine has.
    let cpus = find(tree, "/cpus")?;
    cpus.set_u32("max_cpus", cpus.children.len() as u32);
    cpus.children
        .retain(|c| c.get_u32("cpu-id").is_some_and(|id| id < m.cpus));
    set_timebase(cpus, at.timebase_hz)?;

    // A restore boot keeps avp-ctrr; an installed-system boot has no CTRR
    // device and removes it.
    arm_io(find(tree, "/arm-io")?, m, restore)?;
    find(tree, "/pram")?.set("reg", &range(at.pram));
    find(tree, "/vram")?.set("reg", &range(at.vram));
    let product = find(tree, "/product")?;
    product.set_u32("allow-hactivation", 1);
    product.set_str("product-soc-name", &m.soc_name);
    // The recovery overlays apply to a recovery boot, which this isn't.
    tree.remove_child("osenvironments");
    Ok(())
}

/// Gives each CPU's `timebase-frequency` the rate the kernel counts at, `hz`,
/// in the width the template has it. XNU turns the timer's ticks into time by
/// it. A frequency of 0 is none, and leaves the template's.
fn set_timebase(cpus: &mut Node, hz: u32) -> Result<(), Error> {
    if hz == 0 {
        return Ok(());
    }
    let key = "timebase-frequency";
    for cpu in &mut cpus.children {
        match cpu.get(key).map(<[u8]>::len) {
            Some(4) => cpu.set_u32(key, hz),
            Some(8) => cpu.set_u64(key, hz.into()),
            Some(len) => return Err(Error::BadTimebase(len)),
            None => {}
        }
    }
    Ok(())
}

/// Fills in or drops each flagged property anywhere in the tree, as its
/// directive says.
fn fill_directives(tree: &mut Node, m: &Machine) -> Result<(), Error> {
    tree.walk_mut(&mut |n| -> Result<(), Error> {
        let flagged = n
            .properties
            .iter()
            .filter(|p| p.flag)
            .map(|p| Ok((p.name.clone(), directive(&p.value, m)?)))
            .collect::<Result<Vec<_>, Error>>()?;
        for (name, value) in flagged {
            match value {
                Some(v) => n.set(&name, &v),
                None => n.remove(&name),
            }
        }
        Ok(())
    })
}

/// `n` bytes from the boot's seed: the SHA-384 of the seed and a counter
/// byte, for the counter at 0, 1 and on, end to end.
fn seed_bytes(seed: &[u8; 48], n: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(n.next_multiple_of(48));
    let mut counter = 0u8;
    while v.len() < n {
        let mut h = Sha384::new();
        h.update(seed);
        h.update(&[counter]);
        v.extend(h.finalize());
        counter += 1;
    }
    v.truncate(n);
    v
}

/// The properties of `/chosen` itself: the security state, the machine's
/// identity, the random fields, where the boot objects are, NVRAM and the
/// memory, and the `handoff` node.
fn chosen(
    c: &mut Node,
    m: &Machine,
    o: &Objects<'_>,
    manifest: &Manifest<'_>,
    boot_hash: &[u8; 48],
    seed: &[u8; 48],
    restore: bool,
) -> Result<(), Error> {
    check_machine_ids(manifest, m)?;
    let (chip, board) = (m.chip_id, m.board_id);
    let version = firmware_version();

    for &(name, v) in CHOSEN_U32 {
        c.set_u32(name, v);
    }
    for &(name, [a, b]) in CHOSEN_U32_PAIRS {
        let mut v = [0u8; 8];
        v[..4].copy_from_slice(&a.to_le_bytes());
        v[4..].copy_from_slice(&b.to_le_bytes());
        c.set(name, &v);
    }
    for &(name, s) in CHOSEN_STR {
        c.set(name, s.as_bytes());
    }
    c.set_str("boot-nonce-hash-method", "sha2-384");
    for i in 0..4 {
        c.set_u64(&format!("restore-security-overrides{i}"), 0);
    }
    c.set_u64("unique-chip-id", m.ecid);
    let mut udid = [0u8; 16];
    udid[..8].copy_from_slice(&m.ecid.to_le_bytes());
    udid[8..12].copy_from_slice(&chip.to_le_bytes());
    c.set("unique-device-id", &udid);
    c.set_u32("chip-id", chip);
    c.set_u32("board-id", board);
    c.set("dram-vendor", &padded("Unknown", 16));
    // bootp-response: iBoot's network boot reply, its first byte a BOOTP
    // reply opcode, the rest empty for a local boot.
    let mut bootp = [0u8; 300];
    bootp[0] = 2;
    c.set("bootp-response", &bootp);
    c.set("firmware-version", &padded(&version, 256));
    c.set_str("system-firmware-version", &version);
    c.set_str("iboot-stage-one-tag", &version);
    c.set_str("iboot-stage-two-tag", &version);

    // The random fields. iBoot fills them with the VM's 32-bit random
    // value repeated; Ambrosia gives the seeds from its own entropy and
    // keeps the boot nonce iBoot's way, since update tickets name it.
    let random = seed_bytes(seed, 448);
    c.set("random-seed", &random[..256]);
    c.set("cl4-entropy", &random[256..]);
    c.set("boot-nonce", &repeated(m.rnd, 8));

    c.set("boot-manifest-hash", boot_hash);
    // The sealed-system-volume fields, which a restore boot has none of: it
    // boots the ramdisk as `md0`, not a snapshot of a signed system volume.
    if !restore {
        c.set_str("apfs-preboot-uuid", o.volume_group);
        c.set_str("boot-uuid", o.volume_group);
        c.set_str(
            "boot-objects-path",
            &format!("/{}/boot/{}", o.volume_group, o.boot_dir),
        );
        c.set("system-volume-auth-blob", o.root_hash);
        c.set_str("root-snapshot-name", &root_snapshot(o.root_hash)?);
    } else {
        // A restore boot is a remote boot of the installer's OS. These mark it
        // as iBEC's restore would, so the kernel's boot policy takes its restore
        // path — booting the ramdisk and skipping the installed OS's
        // local-policy evaluation — rather than a normal OS boot. `boot-command`
        // drives the boot mode the policy reads, `boot-type` and the handoff's
        // `boot_type` name the remote boot, and `osenvironment` is the upgrade
        // environment a restore runs in. The snapshot name is the boot
        // manifest's, since a restore has no sealed system volume.
        c.set_u32("boot-command", 7);
        c.set_str("boot-type", "remote");
        c.set_str("osenvironment", "upgrade");
        c.set_u32("security-downgradable", 1);
        c.set_str(
            "root-snapshot-name",
            &format!("com.apple.os.update-{}", hex_upper(boot_hash)),
        );
    }

    c.set_u32("nvram-bank-size", o.nvram_bank_size);
    c.set_u32("nvram-bank-count", o.nvram_banks);
    c.set_u32("nvram-current-bank", o.nvram_bank);
    c.set("nvram-proxy-data", o.nvram);

    c.set_u64("dram-base", m.ram_base);
    c.set_u64("dram-size", m.ram_size);
    c.set_u32("embedded-panic-log-size", PRAM_SIZE as u32);
    c.set("syscfg-v2-data", &syscfg_v2(m));
    c.set("syscfg-keybag-fallback-allowed", &[0, 0]);
    c.set("syscfg-keybag-fallback-used", &[0, 0]);

    if c.child("handoff").is_none() {
        let mut h = Node::default();
        h.set_str("name", "handoff");
        h.set_u32("boot_type", 1);
        c.children.push(h);
    }
    // A restore boot hands off as a remote boot.
    if restore && let Some(h) = c.child_mut("handoff") {
        h.set_u32("boot_type", 7);
    }
    Ok(())
}

/// Copies a manifest entry's properties into `node`, each named by its code.
fn copy_properties(node: &mut Node, entry: Option<&Entry<'_>>) {
    for p in entry.into_iter().flat_map(|e| &e.properties) {
        node.set(
            core::str::from_utf8(&p.code).unwrap_or("????"),
            &manifest_value(p.value),
        );
    }
}

/// `/chosen/boot-object-manifests`: where the manifest of each boot object
/// is in memory.
fn boot_object_manifests(bom: &mut Node, at: &Placement) {
    bom.set("logo", &range(at.sfr_manifest));
    bom.set("lpol", &range(at.policy));
    for name in OBJECTS {
        bom.set(name, &range(at.manifest));
    }
}

/// `/chosen/ambrosia`: Ambrosia's documented handover. `/chosen` survives into
/// the IODeviceTree plane, so injected code reads this at runtime to find each
/// kext Ambrosia placed, by the same slid addresses the kernel's OSKext
/// reports. `boot-kc-base` is the Boot KC's `mach_header`; each child is a
/// placed kext, with its `bundle-id`, `base` and `size`, and `vtable-disc`
/// holds the exported vtable discriminators. Any framework can read it; it
/// names none. Written only when kexts were placed or discriminators
/// exported (docs/internals/handover.md).
fn ambrosia(
    chosen: &mut Node,
    kc_base: u64,
    placed: &[PlacedKext<'_>],
    vtables: &[crate::vtdisc::Table],
) {
    let mut node = Node::default();
    node.set_str("name", "ambrosia");
    node.set_u64("boot-kc-base", kc_base);
    for k in placed {
        let mut child = Node::default();
        child.set_str("name", k.id);
        child.set_str("bundle-id", k.id);
        child.set_u64("base", k.base);
        child.set_u64("size", k.size);
        node.children.push(child);
    }
    // One `vtable-disc` child per donor vtable the configuration asked to
    // export, each holding its slid base and packed per-slot discriminators.
    if !vtables.is_empty() {
        let mut vd = Node::default();
        vd.set_str("name", "vtable-disc");
        for t in vtables {
            let mut child = Node::default();
            child.set_str("name", &t.symbol);
            child.set_str("symbol", &t.symbol);
            child.set_u64("vtable-base", t.base);
            child.set_u32("first-slot", u32::from(t.first_slot));
            child.set("slots", &crate::vtdisc::blob(t));
            vd.children.push(child);
        }
        node.children.push(vd);
    }
    chosen.children.push(node);
}

/// `/chosen/secure-boot-hashes`: the hash of each boot object's manifest,
/// and the root hashes.
fn secure_boot_hashes(sbh: &mut Node, o: &Objects<'_>, boot_hash: &[u8; 48]) {
    let sfr_hash = sha384(o.sfr_manifest);
    sbh.set("sfr-manifest-hash", &sfr_hash);
    sbh.set("logo", &sfr_hash);
    sbh.set("lpol", &sha384(o.policy));
    for name in OBJECTS {
        sbh.set(name, boot_hash);
    }
    sbh.set("system-volume-auth-blob", o.root_hash);
    sbh.set("base-system-volume-auth-blob", o.base_root_hash);
}

/// `/chosen/asmb`: the LocalPolicy properties iBoot passes on.
fn local_policy(asmb: &mut Node, policy: &Manifest<'_>) {
    let Some(p) = policy.entry(b"MANP") else {
        return;
    };
    for key in POLICY_KEYS {
        if let Some(v) = p.get(key) {
            let name = format!("lp-{}", core::str::from_utf8(*key).unwrap());
            asmb.set(&name, &policy_value(key, v));
        }
    }
}

/// The SIP flag that lets the root volume be one its seal doesn't vouch for,
/// XNU's `CSR_ALLOW_UNAUTHENTICATED_ROOT`.
const ALLOW_UNAUTHENTICATED_ROOT: u32 = 1 << 11;

/// Gives the kernel the SIP flags `flags`, XNU's `csr_config_t`, in place of
/// the LocalPolicy's. The kernel takes them from `/chosen/asmb`'s `lp-sip0`,
/// all but the one for an unauthenticated root volume, which it takes from
/// `lp-sip1` alone.
///
/// The policy's security level, `smb0` and `smb1`, stays as it is, though a
/// Mac's SIP is off only under Permissive Security. Below Full Security macOS
/// takes its cryptexes' global manifest, and the policy's `spih` names the
/// personalized one, so a level the policy doesn't have stops the boot.
pub fn set_sip_flags(tree: &mut Node, flags: u32) -> Result<(), Error> {
    let asmb = find(tree, "/chosen/asmb")?;
    asmb.set_u64("lp-sip0", flags.into());
    let root = flags & ALLOW_UNAUTHENTICATED_ROOT != 0;
    asmb.set_u32("lp-sip1", root.into());
    Ok(())
}

/// `/chosen/memory-map`: where each boot object is in memory.
fn memory_map(mm: &mut Node, at: &Placement) {
    mm.set("SEPFW", &range(at.sepfw));
    mm.set("TrustCache", &range(at.trust_cache));
    mm.set("DeviceTree", &range(at.device_tree));
    mm.set("BootArgs", &range(at.boot_args));
    // The kernel collection's parts. iBoot gives the parts this layout
    // lacks as empty ranges where the writable part starts.
    let empty = (at.kc_rw.0, 0);
    mm.set("BootKC-rx", &range(empty));
    mm.set("BootKC-ro", &range(at.kc_ro));
    mm.set("BootKC-rm", &NO_RANGE);
    mm.set("BootKC-rs", &range(empty));
    mm.set("BootKC-bx", &range(empty));
    mm.set("BootKC-rw", &range(at.kc_rw));
    mm.set("BootKC-le", &range(at.kc_le));
    mm.set("BootKC-entry", &range((at.kc_entry, 0)));
    mm.set("BootKC-virt", &range((at.kc_virt, 0)));
    mm.set("BootKC-exception", &NO_RANGE);
    let no_parts = |mm: &mut Node, object: &str| {
        for part in PARTS {
            mm.set(&format!("{object}-{part}"), &NO_RANGE);
        }
    };
    for object in ABSENT {
        mm.set(object, &NO_RANGE);
        no_parts(mm, object);
    }
    // The trust caches and the device tree have ranges, set above, but no
    // parts.
    no_parts(mm, "TrustCache");
    no_parts(mm, "DeviceTree");
    mm.set("BootKC", &NO_RANGE);
    mm.set("RTBuddySeg", &NO_RANGE);
    mm.set("CL4-dummypage", &NO_RANGE);
    // The boot-placed AuxKC, when the configuration added a kext. The kernel's
    // early VM bootstrap reads both "AuxKC" (the whole collection, whose size
    // it uses to map the region) and "AuxKC-mach_header" (the header, at the
    // collection's base), translating each base through the static physmap, so
    // each must name a real physical range. The collection's base sits below
    // the Boot KC's lowest segment, as the kernel's guard requires; its split
    // parts stay absent (the kernel walks the segments from the collection
    // itself). A plain guest places no kext, so AuxKC is left absent, exactly
    // as the ABSENT loop set it.
    if at.aux_kc.1 != 0 {
        mm.set("AuxKC", &range(at.aux_kc));
        mm.set("AuxKC-mach_header", &range(at.aux_kc));
    }
    // The restore ramdisk, when a restore boot placed one. The restore kernel
    // reads this region and mounts it as `md0`, the root `rd=md0` names. An
    // installed-system boot places none, so the entry stays absent.
    if at.ramdisk.1 != 0 {
        mm.set("RAMDisk", &range(at.ramdisk));
    }
}

/// `/chosen/carveout-memory-map`: the carveouts Ambrosia keeps from the
/// kernel, by iBoot's region numbers: its memory, the panic log, the
/// framebuffer and the manifests.
fn carveouts(cmm: &mut Node, at: &Placement) {
    for (id, r) in [
        (24, at.kernel_memory),
        (98, at.pram),
        (14, at.vram),
        (76, at.manifests_region),
    ] {
        cmm.set(&format!("region-id-{id}"), &range(r));
        cmm.set(&format!("region-name-id-{id}"), &[0]);
    }
}

/// `/arm-io`: the devices the machine has, and its PCIe window. `keep_ctrr`
/// leaves the `avp-ctrr` node in place for a restore boot, where the restore
/// kernel reaches its restore OS with it; an installed-system boot removes it,
/// since the machine has no CTRR device and the kernel then skips the lockdown.
fn arm_io(io: &mut Node, m: &Machine, keep_ctrr: bool) -> Result<(), Error> {
    // The tree lists the devices the machine has. Ambrosia supports none of
    // Apple's paravirtual devices, so the paravirtual display and its
    // IOSurface mapper go (docs/machine.md). The tree keeps one clock, as
    // iBoot does: avp-rtc, the one macOS keeps its offset to calendar time
    // with, if the machine has it, and otherwise the PL031. Templates before
    // 14's have only the PL031, named rtc, and keep it. avp-sealed-registers
    // stays, though the machine has none: without the node, 27.0.1 doesn't
    // reach userspace's network.
    let other_clock = if m.avp_rtc { "pl031-rtc" } else { "avp-rtc" };
    for name in ["gfx", "iosurface-mapper", other_clock] {
        io.remove_child(name);
    }
    if !keep_ctrr {
        io.remove_child("avp-ctrr");
    }
    for name in ["fuse-revision", "tunable-revision", "chip-config-rack"] {
        io.set_u32(name, 0);
    }
    for (i, name) in display_nodes(m).iter().enumerate() {
        display_node(io, i, name)?;
    }
    pcie_window(io, m.pcie_window)
}

/// The names of the display nodes the tree gets, display 0's first: one for
/// each display the graphics driver module's device drives, as far as the
/// configuration names them, and none without a display. A process waits for
/// a framebuffer service for each node it counts, so there is never a node for
/// a display the device doesn't have.
pub fn display_nodes(m: &Machine) -> &[String] {
    match &m.display {
        None => &[],
        Some(fb) => {
            let n = usize::try_from(fb.display_count()).unwrap_or(usize::MAX);
            &m.display_nodes[..m.display_nodes.len().min(n)]
        }
    }
}

/// When the configuration names nodes for some of the displays the graphics
/// driver module's device drives, but not all: how many displays the device
/// drives, and how many the configuration names. The named ones get nodes and
/// the rest none, which the boot's log says. `None` when every display has a
/// name, or none does, which means the configuration wants no nodes.
pub fn display_shortfall(m: &Machine) -> Option<(u32, usize)> {
    let displays = m.display.as_ref()?.display_count();
    let named = m.display_nodes.len();
    let short = named != 0 && usize::try_from(displays).is_ok_and(|d| named < d);
    short.then_some((displays, named))
}

/// Adds the node a kernel display driver attaches to, for display `i` of the
/// device a graphics driver module set up, named `name`. Its `device_type`,
/// `display-subsystem`, is what macOS's IOMobileFramebuffer framework counts
/// among arm-io's children when a process first asks for a display; the
/// process then waits for as many framebuffer services as it counted. A
/// process that counts none never matches a framebuffer service, so the nodes
/// must be in the tree before WindowServer starts, which is before any placed
/// kext could add one (docs/configuration.md, "Graphics > DisplayNode").
fn display_node(io: &mut Node, i: usize, name: &str) -> Result<(), Error> {
    if io.child(name).is_some() {
        return Err(Error::DisplayNodeTaken(i));
    }
    let mut node = Node::default();
    node.set_str("name", name);
    node.set_str("device_type", "display-subsystem");
    io.children.push(node);
    Ok(())
}

/// Gives the kernel the machine's PCIe MMIO window, `(base, size)`, in place
/// of the template's, which is Virtualization.framework's.
///
/// The kernel's PCIe driver takes each entry of the PCIe node's `ranges` as
/// a memory window at the same address on the bus as in physical memory, and
/// assigns every BAR from it (docs/machine.md, "RAM at 4 GiB, and a PCIe
/// window below it"). A device's memory is its BAR's address resolved
/// through those `ranges`, then arm-io's, so arm-io's must cover the window
/// too. The template's one arm-io range stays as it is, since the 27.0.1
/// kernel stops before its first console line with it stretched to 4 GiB;
/// where the window runs past it, a second range carries on from its end.
fn pcie_window(io: &mut Node, (base, size): (u64, u64)) -> Result<(), Error> {
    let bad = Error::BadArmIoRanges;
    let r = io.get("ranges").ok_or(bad)?;
    let [child, parent, len] = match r.as_chunks::<8>() {
        (&[a, b, c], []) => [a, b, c].map(u64::from_le_bytes),
        _ => return Err(bad),
    };
    let end = base.checked_add(size).ok_or(bad)?;
    let io_end = parent.checked_add(len).ok_or(bad)?;
    // The window's address under arm-io.
    let io_base = base
        .checked_sub(parent)
        .and_then(|offset| offset.checked_add(child))
        .ok_or(bad)?;
    if end > io_end {
        let mut v = r.to_vec();
        for cell in [child.checked_add(len).ok_or(bad)?, io_end, end - io_end] {
            v.extend(cell.to_le_bytes());
        }
        io.set("ranges", &v);
    }

    // A PCI address is a space code and 64 bits, here 32-bit memory space;
    // then come the window's address under arm-io, and its size.
    let mut v = Vec::with_capacity(28);
    v.extend(0x0200_0000u32.to_le_bytes());
    for cell in [base, io_base, size] {
        v.extend(cell.to_le_bytes());
    }
    io.child_mut("pcie")
        .ok_or(Error::Missing("/arm-io/pcie"))?
        .set("ranges", &v);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine() -> Machine {
        Machine {
            ram_base: 0x7000_0000,
            ram_size: 0x2_0000_0000,
            pcie_window: (0x5000_0000, 0x1fff_0000),
            cpus: 2,
            timebase_hz: 0,
            ecid: 0x1234_5678_9abc_def0,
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

    #[test]
    fn cpu_timebases_keep_their_width() {
        let mut cpus = Node::default();
        let key = "timebase-frequency";
        let mut cpu = Node::default();
        cpu.set_u32(key, 24_000_000);
        cpu.set_u32("clock-frequency", 123);
        cpus.children.push(cpu);
        let mut cpu = Node::default();
        cpu.set_u64(key, 24_000_000);
        cpus.children.push(cpu);

        for hz in [1_000_000_000u32, 24_000_000] {
            set_timebase(&mut cpus, hz).unwrap();
            assert_eq!(cpus.children[0].get(key), Some(hz.to_le_bytes().as_slice()));
            assert_eq!(
                cpus.children[1].get(key),
                Some(u64::from(hz).to_le_bytes().as_slice())
            );
            assert_eq!(cpus.children[0].get_u32("clock-frequency"), Some(123));
        }
    }

    #[test]
    fn no_frequency_keeps_the_templates_timebase() {
        let mut cpus = Node::default();
        let key = "timebase-frequency";
        cpus.children.resize(2, Node::default());
        cpus.children[0].set_u32(key, 24_000_000);
        set_timebase(&mut cpus, 0).unwrap();
        assert_eq!(cpus.children[0].get_u32(key), Some(24_000_000));
        // A CPU the template gives no timebase gets none.
        set_timebase(&mut cpus, 1_000_000_000).unwrap();
        assert_eq!(cpus.children[0].get_u32(key), Some(1_000_000_000));
        assert_eq!(cpus.children[1].get(key), None);
    }

    #[test]
    fn a_timebase_of_another_width_is_an_error() {
        let mut cpus = Node::default();
        cpus.children.resize(1, Node::default());
        cpus.children[0].set("timebase-frequency", &[1, 2]);
        let e = set_timebase(&mut cpus, 24_000_000).unwrap_err();
        assert_eq!(e, Error::BadTimebase(2));
        assert_eq!(
            e.to_string(),
            "a CPU's timebase-frequency in the device tree template is 2 bytes long, not 4 or 8"
        );
    }

    /// The kernel panics on an `lp-sip1` or `lp-sip2` that isn't 32 bits.
    #[test]
    fn policy_properties_have_the_width_the_kernel_reads() {
        use crate::im4m::{Entry, Property};
        let property = |code: &[u8; 4], value| Property { code: *code, value };
        let policy = Manifest {
            raw: &[],
            entries: vec![Entry {
                code: *b"MANP",
                properties: vec![
                    property(b"hrlp", Value::Bool(true)),
                    property(b"sip0", Value::Int(0x7f)),
                    property(b"sip1", Value::Bool(true)),
                    property(b"sip2", Value::Bool(false)),
                    property(b"vuid", Value::Data(&[5; 16])),
                ],
            }],
        };
        let mut asmb = Node::default();
        local_policy(&mut asmb, &policy);
        for (name, want) in [
            ("lp-hrlp", Some(&[1][..])),
            ("lp-sip0", Some(&[0x7f, 0, 0, 0, 0, 0, 0, 0])),
            ("lp-sip1", Some(&[1, 0, 0, 0])),
            ("lp-sip2", Some(&[0, 0, 0, 0])),
            ("lp-vuid", None),
        ] {
            assert_eq!(asmb.get(name), want, "{name}");
        }
    }

    #[test]
    fn a_manifest_error_names_the_manifest() {
        assert_eq!(
            Error::Manifest("the LocalPolicy's manifest", im4m::Error::NotManifest).to_string(),
            "the LocalPolicy's manifest doesn't parse: its DER is not laid out as an IM4M"
        );
    }

    #[test]
    fn directives() {
        let m = machine();
        assert_eq!(
            directive(b"syscfg/SrNm/0x20,zeroes/0x20\0", &m),
            Ok(Some(padded("1234", 32)))
        );
        assert_eq!(
            directive(b"syscfg/CFG#/0x40,zeroes/0x40", &m),
            Ok(Some(vec![0; 64]))
        );
        assert_eq!(directive(b"syscfg/RMd#/0x20", &m), Ok(None));
        assert_eq!(directive(b"macaddr/wifiaddr,syscfg/WMac/6", &m), Ok(None));
        assert_eq!(directive(b"zeroes/oops", &m), Ok(None));
        assert_eq!(
            directive(b"syscfg/Regn/oops", &m),
            Ok(Some(padded("D/A", 4)))
        );
    }

    /// A directive's length past `DIRECTIVE_MAX` is an error, not an
    /// allocation of whatever it says.
    #[test]
    fn directive_too_long() {
        let m = machine();
        assert_eq!(
            directive(b"syscfg/SrNm/0x1000", &m).unwrap().unwrap().len(),
            DIRECTIVE_MAX
        );
        for spec in [
            &b"zeroes/0xffffffffffff"[..],
            b"syscfg/SrNm/0x1001,zeroes/0x20",
            b"syscfg/CFG#/0x40,zeroes/0x7fffffff",
        ] {
            assert_eq!(directive(spec, &m), Err(Error::BadDirective));
        }
    }

    /// The boot manifest's CHIP and BORD must be the machine's: one without
    /// either, or with another value, even one that agrees in its low 32
    /// bits, is refused with the property named.
    #[test]
    fn manifest_must_be_for_the_machine() {
        use crate::im4m::{Entry, Property};
        let manifest = |props: &[(&[u8; 4], Value<'static>)]| Manifest {
            raw: &[],
            entries: vec![Entry {
                code: *b"MANP",
                properties: props
                    .iter()
                    .map(|&(code, value)| Property { code: *code, value })
                    .collect(),
            }],
        };
        let m = machine();
        let (chip, bord) = (b"CHIP", b"BORD");
        let ok = manifest(&[(chip, Value::Int(0xfe00)), (bord, Value::Int(0x20))]);
        assert_eq!(check_machine_ids(&ok, &m), Ok(()));
        let other = manifest(&[(chip, Value::Int(0xfe01)), (bord, Value::Int(0x20))]);
        let e = check_machine_ids(&other, &m).unwrap_err();
        assert_eq!(
            e,
            Error::OtherMachine {
                property: "CHIP",
                manifest: 0xfe01,
                machine: 0xfe00
            }
        );
        assert_eq!(
            e.to_string(),
            "the boot manifest's CHIP is 0xfe01, not the machine's 0xfe00, so it was \
             personalized for another machine"
        );
        let wide = manifest(&[
            (chip, Value::Int(0xfe00)),
            (bord, Value::Int(0x1_0000_0020)),
        ]);
        assert_eq!(
            check_machine_ids(&wide, &m),
            Err(Error::OtherMachine {
                property: "BORD",
                manifest: 0x1_0000_0020,
                machine: 0x20
            })
        );
        let no_board = manifest(&[(chip, Value::Int(0xfe00))]);
        let e = check_machine_ids(&no_board, &m).unwrap_err();
        assert_eq!(e, Error::NoMachineId("BORD"));
        assert_eq!(
            e.to_string(),
            "the boot manifest has no BORD, so it names no machine it was personalized for"
        );
        let not_int = manifest(&[(chip, Value::Data(&[0, 0xfe])), (bord, Value::Int(0x20))]);
        assert_eq!(
            check_machine_ids(&not_int, &m),
            Err(Error::NoMachineId("CHIP"))
        );
    }

    #[test]
    fn syscfg_layout() {
        let v = syscfg_v2(&machine());
        assert_eq!(v.len(), 260);
        assert_eq!(&v[..4], b"gfCS");
        assert_eq!(&v[24..32], b"BTNCmNrS");
        assert_eq!(&v[0xa4..0xa8], b"1234");
        assert_eq!(&v[0xc4..0xca], b"VM0001");
        assert_eq!(&v[0xe4..0xe7], b"D/A");
    }

    fn cells(v: &[u8]) -> Vec<u32> {
        v.chunks(4)
            .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
            .collect()
    }

    fn bytes(cells: &[u32]) -> Vec<u8> {
        cells.iter().flat_map(|c| c.to_le_bytes()).collect()
    }

    /// arm-io and its PCIe node as every template has them.
    fn arm_io() -> Node {
        let mut pcie = Node::default();
        pcie.set_str("name", "pcie");
        pcie.set(
            "ranges",
            &bytes(&[0x0200_0000, 0x5000_0000, 0, 0x4000_0000, 0, 0x2fff_0000, 0]),
        );
        let mut io = Node::default();
        io.set_str("name", "arm-io");
        io.set("ranges", &bytes(&[0, 0, 0x1000_0000, 0, 0x7000_0000, 0]));
        io.children.push(pcie);
        io
    }

    #[test]
    fn pcie_window_below_ram() {
        let mut io = arm_io();
        pcie_window(&mut io, (0x5000_0000, 0x1fff_0000)).unwrap();
        assert_eq!(
            cells(io.child("pcie").unwrap().get("ranges").unwrap()),
            [0x0200_0000, 0x5000_0000, 0, 0x4000_0000, 0, 0x1fff_0000, 0]
        );
        // arm-io already reaches past it.
        assert_eq!(
            cells(io.get("ranges").unwrap()),
            [0, 0, 0x1000_0000, 0, 0x7000_0000, 0]
        );
    }

    #[test]
    fn pcie_window_up_to_4_gib() {
        let mut io = arm_io();
        pcie_window(&mut io, (0x5000_0000, 0xb000_0000)).unwrap();
        assert_eq!(
            cells(io.child("pcie").unwrap().get("ranges").unwrap()),
            [0x0200_0000, 0x5000_0000, 0, 0x4000_0000, 0, 0xb000_0000, 0]
        );
        // arm-io keeps its range and gets one from its end to 4 GiB.
        assert_eq!(
            cells(io.get("ranges").unwrap()),
            [
                0,
                0,
                0x1000_0000,
                0,
                0x7000_0000,
                0, //
                0x7000_0000,
                0,
                0x8000_0000,
                0,
                0x8000_0000,
                0
            ]
        );
    }

    #[test]
    fn pcie_window_needs_arm_io_ranges() {
        let mut io = arm_io();
        io.set("ranges", &[0; 48]);
        assert_eq!(
            pcie_window(&mut io, (0x5000_0000, 0x1fff_0000)),
            Err(Error::BadArmIoRanges)
        );
        let mut io = arm_io();
        assert_eq!(
            pcie_window(&mut io, (0x800_0000, 0x1000)),
            Err(Error::BadArmIoRanges)
        );
        // Ranges whose ends, or whose address for the window, wrap past the
        // end of the address space.
        for ranges in [
            [0, 0x4000_0000, u64::MAX],
            [u64::MAX - 0x1000, 0, 0x1000_0000],
            [u64::MAX - 0x1000, 0, 0x1_0000_0000],
            [u64::MAX - 0x5800_0000, 0, 0x6000_0000],
        ] {
            let mut io = arm_io();
            let v: Vec<u8> = ranges.iter().flat_map(|c| c.to_le_bytes()).collect();
            io.set("ranges", &v);
            assert_eq!(
                pcie_window(&mut io, (0x5000_0000, 0x1fff_0000)),
                Err(Error::BadArmIoRanges),
                "{ranges:x?}"
            );
        }
    }

    /// A restore boot keeps avp-ctrr; an installed-system boot removes it.
    /// Both remove the paravirtual display and its IOSurface mapper.
    #[test]
    fn restore_keeps_avp_ctrr() {
        let with_devices = || {
            let mut io = arm_io();
            for name in ["gfx", "iosurface-mapper", "avp-ctrr"] {
                let mut n = Node::default();
                n.set_str("name", name);
                io.children.push(n);
            }
            io
        };
        let m = machine();

        let mut installed = with_devices();
        super::arm_io(&mut installed, &m, false).unwrap();
        assert!(installed.child("gfx").is_none());
        assert!(installed.child("iosurface-mapper").is_none());
        assert!(installed.child("avp-ctrr").is_none());

        let mut restore = with_devices();
        super::arm_io(&mut restore, &m, true).unwrap();
        assert!(restore.child("gfx").is_none());
        assert!(restore.child("iosurface-mapper").is_none());
        assert!(
            restore.child("avp-ctrr").is_some(),
            "restore keeps avp-ctrr"
        );
    }

    /// The display's node is added only when there is a display and the
    /// configuration names one, and never over a node arm-io has.
    #[test]
    fn display_node_with_a_display() {
        let fb = Framebuffer {
            base: 0x8040_0000,
            width: 1920,
            height: 1080,
            stride: 7680,
            displays: 0,
        };
        let named = Machine {
            display_nodes: vec!["display0".into()],
            ..machine()
        };
        let mut io = arm_io();
        super::arm_io(&mut io, &named, false).unwrap();
        assert!(io.child("display0").is_none(), "no display, no node");

        let m = Machine {
            display: Some(fb),
            ..named
        };
        let mut io = arm_io();
        super::arm_io(&mut io, &m, false).unwrap();
        let node = io.child("display0").unwrap();
        assert_eq!(node.get("name"), Some(&b"display0\0"[..]));
        assert_eq!(node.get("device_type"), Some(&b"display-subsystem\0"[..]));
        assert_eq!(node.properties.len(), 2);

        let mut io = arm_io();
        let unnamed = Machine {
            display_nodes: Vec::new(),
            ..m.clone()
        };
        super::arm_io(&mut io, &unnamed, false).unwrap();
        assert_eq!(io.children.len(), 1, "only pcie");

        let mut io = arm_io();
        let pcie = Machine {
            display_nodes: vec!["pcie".into()],
            ..m
        };
        assert_eq!(
            super::arm_io(&mut io, &pcie, false),
            Err(Error::DisplayNodeTaken(0))
        );
    }

    /// A device with several displays gets a node for each, in the order the
    /// configuration names them, as far as the names go. Names past the
    /// device's count get no node, and a module that left `displays` zero, as
    /// one written for revision 1 does, drives one.
    #[test]
    fn display_nodes_for_each_display() {
        let names: Vec<String> = ["d0", "d1", "d2", "d3"].map(String::from).into();
        let with = |displays: u32, n: usize| Machine {
            display: Some(Framebuffer {
                base: 0x8040_0000,
                width: 1920,
                height: 1080,
                stride: 7680,
                displays,
            }),
            display_nodes: names[..n].to_vec(),
            ..machine()
        };
        let added = |m: &Machine| {
            let mut io = arm_io();
            super::arm_io(&mut io, m, false).unwrap();
            io.children
                .iter()
                .filter(|c| c.get("device_type") == Some(&b"display-subsystem\0"[..]))
                .map(|c| String::from_utf8(c.get("name").unwrap().to_vec()).unwrap())
                .collect::<Vec<_>>()
        };
        for (displays, n, want) in [
            (0, 4, &["d0\0"][..]),
            (1, 4, &["d0\0"]),
            (2, 4, &["d0\0", "d1\0"]),
            (4, 4, &["d0\0", "d1\0", "d2\0", "d3\0"]),
            (4, 2, &["d0\0", "d1\0"]),
            (u32::MAX, 3, &["d0\0", "d1\0", "d2\0"]),
            (4, 0, &[]),
        ] {
            let m = with(displays, n);
            assert_eq!(added(&m), want, "{displays} displays, {n} names");
            assert_eq!(display_nodes(&m).len(), want.len());
            let short = (n != 0 && n < displays.max(1) as usize).then_some((displays.max(1), n));
            assert_eq!(
                display_shortfall(&m),
                short,
                "{displays} displays, {n} names"
            );
        }
        let none = Machine {
            display: None,
            ..with(4, 2)
        };
        assert!(display_nodes(&none).is_empty());
        assert_eq!(display_shortfall(&none), None);

        // The second display's name is taken.
        let m = Machine {
            display_nodes: vec!["d0".into(), "pcie".into()],
            ..with(2, 0)
        };
        assert_eq!(
            super::arm_io(&mut arm_io(), &m, false),
            Err(Error::DisplayNodeTaken(1))
        );
    }

    /// The memory map's size depends on whether an AuxKC is placed, not on
    /// where anything is, so the boot can measure the tree with placeholders.
    #[test]
    fn memory_map_size() {
        let size = |at: &Placement| {
            let mut mm = Node::default();
            memory_map(&mut mm, at);
            mm.size()
        };
        let placed = Placement {
            kc_rw: (0x1_0100_0000, 0x40_0000),
            kc_entry: 0xffff_fe00_0710_0000,
            aux_kc: (0x1_0000_4000, 0x8000),
            ..Placement::default()
        };
        let placeholder = Placement {
            aux_kc: (0, 0x8000),
            ..Placement::default()
        };
        assert_eq!(size(&placeholder), size(&placed));
        assert!(size(&Placement::default()) < size(&placed));
    }

    #[test]
    fn snapshot_name() {
        let mut h = vec![0u8; 208];
        h[16] = 0x9a;
        h[47] = 0x39;
        let n = root_snapshot(&h).unwrap();
        assert!(n.starts_with("com.apple.os.update-9A00"));
        assert!(n.ends_with("0039"));
        assert_eq!(root_snapshot(&h[..100]), Err(Error::BadRootHash));
    }
}
