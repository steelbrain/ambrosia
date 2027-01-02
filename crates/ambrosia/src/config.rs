//! Ambrosia's configuration: the bundle's `config.plist`, which names the
//! kexts to add, the patches to apply, the functions to redirect and the
//! graphics driver module to start.
//!
//! ```text
//! <dict>
//!   <key>BootArgs</key>          <string>-v</string>  (optional, default none)
//!   <key>CsrActiveConfig</key>   <integer>0</integer> (optional, default the
//!                                                     guest's own)
//!   <key>Kernel</key>
//!   <dict>
//!     <key>Add</key>
//!     <array>
//!       <dict>
//!         <key>BundlePath</key>  <string>Kexts/Example.kext</string>
//!         <key>Enabled</key>     <true/>           (optional, default true)
//!       </dict>
//!     </array>
//!     <key>Patch</key>
//!     <array>
//!       <dict>
//!         <key>Identifier</key>  <string>com.apple.kernel</string>
//!         <key>Find</key>        <data>...</data>
//!         <key>Replace</key>     <data>...</data> (as long as Find)
//!         <key>Count</key>       <integer>1</integer> (optional; 0, the
//!                                                     default, is every match)
//!         <key>Expect</key>      <integer>1</integer> (optional; the boot
//!                                                     stops unless this many
//!                                                     matched)
//!         <key>Enabled</key>     <true/>           (optional, default true)
//!       </dict>
//!     </array>
//!     <key>Redirect</key>                         (optional)
//!     <array>
//!       <dict>
//!         <key>Identifier</key>  <string>com.apple.kernel</string>
//!         <key>Symbol</key>      <string>_function</string>
//!         <key>To</key>          <string>_replacement</string> (a placed
//!                                                     kext's export)
//!         <key>Enabled</key>     <true/>           (optional, default true)
//!       </dict>
//!     </array>
//!     <key>ExportVtableDiscriminators</key>       (optional)
//!     <array>
//!       <string>__ZTV9IOService</string>
//!     </array>
//!   </dict>
//!   <key>Graphics</key>                           (optional)
//!   <dict>
//!     <key>Driver</key>  <string>Drivers/display.elf</string> (optional,
//!                                                     default none)
//!     <key>DisplayNode</key> <string>display0</string> (optional,
//!                                                     default none;
//!                                                     or an array of them)
//!   </dict>
//! </dict>
//! ```
//!
//! `BootArgs` is the kernel's command line. A guest needs none, but they help
//! in debugging: `serial=3 -v` puts the kernel's log on the UART.
//!
//! `CsrActiveConfig` is the guest's SIP flags, XNU's `csr_config_t`: 0 is SIP
//! fully on. Without it the guest's own LocalPolicy gives them, which is SIP
//! on unless someone turned it off there.
//!
//! A kext's `BundlePath` is its bundle's directory in the configuration
//! bundle. Its Info.plist is at `Contents/Info.plist` there, and its
//! executable, which it must have, is the `CFBundleExecutable` the
//! Info.plist names, under `Contents/MacOS/`. A patch's `Identifier` names the kernel
//! collection entry it applies to, by the entry's bundle identifier
//! (`com.apple.kernel` for the kernel itself).
//!
//! `Kernel` > `ExportVtableDiscriminators` lists vtable symbols of the
//! kernel collection whose per-slot pointer authentication discriminators
//! Ambrosia hands over to injected code under `/chosen/ambrosia`
//! (`vtdisc.rs`; docs/internals/handover.md, "Vtable discriminators").
//!
//! `Graphics` > `Driver` is the path in the bundle of the graphics driver
//! module to start: an ELF file in the format `elf.rs` loads, with the
//! interface `graphics.rs` gives (docs/graphics-drivers.md). It drives a
//! display device, on which Ambrosia's log then shows as an early console,
//! and which the kernel is handed. With no driver, the log goes only to the
//! UART.
//!
//! `Graphics` > `DisplayNode` names the device tree nodes that Ambrosia adds
//! under `/arm-io` for the displays the driver's device drives, with
//! `device_type` `display-subsystem`, for a kernel display driver that
//! attaches to them (`tree.rs`). It is one name, display 0's, or an array of
//! names, display 0's first. Ambrosia adds a node for each display the device
//! drives, as far as the names go, and only when the driver drives a display.

use crate::bundle::{self, Bundle};
use crate::plist::{self, Value};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt;

/// A kext to add, read from the bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kext<'a> {
    /// Its `BundlePath`.
    pub path: String,
    /// Its `CFBundleIdentifier`.
    pub id: String,
    /// Its Info.plist, as the bundle holds it.
    pub info: &'a [u8],
    /// Its executable, which its Info.plist names: of a universal binary,
    /// the arm64e slice.
    pub executable: &'a [u8],
    /// Whether the kernel registers it with its own kexts, before user space
    /// (`Early`), or with the Auxiliary KC's, once user space asks.
    pub early: bool,
}

/// A patch to apply to one kernel collection entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Patch {
    /// The bundle identifier of the entry it applies to.
    pub identifier: String,
    /// The bytes to find.
    pub find: Vec<u8>,
    /// The bytes to put in their place, as many as `find`.
    pub replace: Vec<u8>,
    /// How many matches to replace, from the entry's start: 0 is all.
    pub count: u64,
    /// The number of matches the patch must replace, or the boot stops:
    /// `None`, with no `Expect` key, replaces what it finds and never stops.
    pub expect: Option<u64>,
}

/// A function of the kernel collection whose callers go to a placed kext's
/// function instead, from `Kernel` > `Redirect`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redirect {
    /// The bundle identifier of the entry that defines `symbol`.
    pub identifier: String,
    /// The function's symbol in the kernel collection.
    pub symbol: String,
    /// The symbol, exported by a placed kext, that takes its calls.
    pub to: String,
}

/// The graphics driver module to start, read from the bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Driver<'a> {
    /// Its path in the bundle.
    pub path: String,
    /// Its ELF file.
    pub elf: &'a [u8],
}

/// What the configuration asks for. With no bundle, it is the default: no
/// command line, SIP flags, kexts, patches or graphics driver.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Config<'a> {
    /// The kernel's command line, from `BootArgs`.
    pub command_line: String,
    /// The guest's SIP flags, from `CsrActiveConfig`. `None`, with no such
    /// key, leaves them to the guest's LocalPolicy.
    pub csr_active_config: Option<u32>,
    /// The enabled kexts of `Kernel` > `Add`, in order.
    pub kexts: Vec<Kext<'a>>,
    /// The enabled patches of `Kernel` > `Patch`, in order.
    pub patches: Vec<Patch>,
    /// The enabled redirects of `Kernel` > `Redirect`, in order.
    pub redirects: Vec<Redirect>,
    /// The graphics driver module `Graphics` > `Driver` names, if any.
    pub driver: Option<Driver<'a>>,
    /// The names of the displays' device tree nodes, from `Graphics` >
    /// `DisplayNode`, display 0's first: each not empty, without a `/`, and
    /// different from the others. Empty when the key is absent.
    pub display_nodes: Vec<String>,
    /// The donor vtable symbols of `Kernel` > `ExportVtableDiscriminators`,
    /// whose per-slot PAC discriminators Ambrosia hands over for injected code.
    pub export_vtable_disc: Vec<String>,
}

/// Why the configuration can't be used, with the file, key or path that is
/// wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// A file that doesn't parse as a property list: its path in the bundle,
    /// `config.plist` or a kext's Info.plist, and why.
    Plist(String, plist::Error),
    /// `config.plist`'s top level is not a dictionary.
    NotADict,
    /// A key holds the wrong type, or a required key is missing.
    Key {
        /// The property list's path in the bundle: `config.plist`, or a
        /// kext's Info.plist.
        file: String,
        /// The key's path in it, such as `Kernel.Add[0].BundlePath`.
        key: String,
    },
    /// `CsrActiveConfig` is negative or more than 32 bits: its 64 bits.
    CsrActiveConfig(u64),
    /// A patch whose `Find` is empty, or not as long as its `Replace`: its
    /// index in `Kernel` > `Patch`.
    PatchLength(usize),
    /// A name in `Graphics` > `DisplayNode` is empty or holds a `/`, or the
    /// array is empty: the key's path, such as `Graphics.DisplayNode[1]`.
    DisplayNode(String),
    /// `Graphics` > `DisplayNode` gives two displays this name.
    DisplayNodeTwice(String),
    /// Two enabled entries of `Kernel` > `Add` name kexts with this
    /// `CFBundleIdentifier`.
    KextTwice(String),
    /// An early kext whose `OSBundleLibraries` names a kext of the
    /// configuration that isn't early: the two identifiers, in that order.
    LateLibrary(String, String),
    /// A kext's `CFBundleIdentifier` holds a NUL character: the path of its
    /// Info.plist. The Auxiliary KC names the kext by a string a NUL ends, so
    /// the kernel would find it under part of its name.
    IdNul(String),
    /// A kext whose Info.plist is not in the bundle: its `BundlePath`.
    NoKext(String),
    /// A kext's executable, which its Info.plist names, is not in the bundle:
    /// the executable's path.
    NoExecutable(String),
    /// A kext's Info.plist names no executable: the kext's `BundlePath`.
    /// Ambrosia places a kext's code; a kext of personalities alone would
    /// otherwise be dropped with nothing said.
    NoCode(String),
    /// The graphics driver module `Graphics` > `Driver` names is not in the
    /// bundle: its path.
    NoDriver(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let config = bundle::CONFIG;
        match self {
            Error::Plist(file, e) => write!(f, "{file} doesn't parse as a property list: {e}"),
            Error::NotADict => write!(f, "{config}: its top level is not a dictionary"),
            Error::Key { file, key } => {
                write!(f, "{file}: {key} is missing or has the wrong type")
            }
            Error::CsrActiveConfig(v) => write!(
                f,
                "{config}: CsrActiveConfig is {v:#x}, but the SIP flags are 32 bits"
            ),
            Error::PatchLength(i) => write!(
                f,
                "{config}: Kernel.Patch[{i}]: Find is empty or not as long as Replace"
            ),
            Error::DisplayNode(key) => write!(f, "{config}: {key} is empty or holds a /"),
            Error::DisplayNodeTwice(name) => {
                write!(f, "{config}: Graphics.DisplayNode names {name} twice")
            }
            Error::KextTwice(id) => write!(
                f,
                "{config}: Kernel.Add names two kexts whose CFBundleIdentifier is {id}"
            ),
            Error::LateLibrary(id, library) => write!(
                f,
                "{config}: Kernel.Add sets Early for {id} but not for {library}, which its \
                 OSBundleLibraries names"
            ),
            Error::IdNul(file) => write!(
                f,
                "{file}: CFBundleIdentifier holds a NUL character, which would end the kext's \
                 name in the Auxiliary KC"
            ),
            Error::NoKext(path) => write!(
                f,
                "{config}: Kernel.Add names {path}, but the bundle has no \
                 {path}/Contents/Info.plist"
            ),
            Error::NoExecutable(path) => write!(
                f,
                "the bundle has no {path}, which a kext's CFBundleExecutable names"
            ),
            Error::NoCode(path) => write!(
                f,
                "{path}/Contents/Info.plist names no CFBundleExecutable; Ambrosia places only \
                 kexts with an executable"
            ),
            Error::NoDriver(path) => write!(
                f,
                "{config}: Graphics.Driver names {path}, but the bundle has no such file"
            ),
        }
    }
}

/// The key path `key` in `config.plist`.
fn config_key(key: String) -> Error {
    Error::Key {
        file: bundle::CONFIG.into(),
        key,
    }
}

/// Where a key is: the property list's path in the bundle, and the key path
/// to the dictionary that holds it, with its separator, such as
/// `Kernel.Add[0].`.
struct At<'p> {
    file: &'p str,
    path: String,
}

impl At<'_> {
    /// The error for `key`, here.
    fn key(&self, key: &str) -> Error {
        Error::Key {
            file: self.file.into(),
            key: format!("{}{key}", self.path),
        }
    }
}

/// The value under `key` in `dict`, as `as_type` reads it, or `None` if
/// `dict` has no `key`. A value `as_type` can't read is an error, named by
/// `at` and `key`.
fn optional<'v, T>(
    dict: &'v Value,
    at: &At<'_>,
    key: &str,
    as_type: impl FnOnce(&'v Value) -> Option<T>,
) -> Result<Option<T>, Error> {
    match dict.get(key) {
        None => Ok(None),
        Some(v) => as_type(v).map(Some).ok_or_else(|| at.key(key)),
    }
}

/// As [`optional`], for a key `dict` must have.
fn required<'v, T>(
    dict: &'v Value,
    at: &At<'_>,
    key: &str,
    as_type: impl FnOnce(&'v Value) -> Option<T>,
) -> Result<T, Error> {
    optional(dict, at, key, as_type)?.ok_or_else(|| at.key(key))
}

/// `v`, if it is a dictionary.
fn dict(v: &Value) -> Option<&Value> {
    matches!(v, Value::Dict(_)).then_some(v)
}

/// The names `Graphics` > `DisplayNode`, `v`, gives the displays' device tree
/// nodes, display 0's first: one string, or an array of them. Each must be a
/// node's name, not empty and without a `/`, which would make it a path, and
/// no name may come twice, since each display has a node of its own.
fn display_nodes(v: &Value) -> Result<Vec<String>, Error> {
    const KEY: &str = "Graphics.DisplayNode";
    let names = match v {
        Value::String(s) => alloc::vec![(String::from(KEY), s.as_str())],
        Value::Array(a) if a.is_empty() => return Err(Error::DisplayNode(KEY.into())),
        Value::Array(a) => a
            .iter()
            .enumerate()
            .map(|(i, e)| {
                let key = format!("{KEY}[{i}]");
                match e.as_str() {
                    Some(s) => Ok((key, s)),
                    None => Err(config_key(key)),
                }
            })
            .collect::<Result<Vec<_>, _>>()?,
        _ => return Err(config_key(KEY.into())),
    };
    let mut out: Vec<String> = Vec::with_capacity(names.len());
    for (key, name) in names {
        if name.is_empty() || name.contains('/') {
            return Err(Error::DisplayNode(key));
        }
        if out.iter().any(|n| n == name) {
            return Err(Error::DisplayNodeTwice(name.into()));
        }
        out.push(name.into());
    }
    Ok(out)
}

impl<'a> Config<'a> {
    /// Reads the configuration in `bundle`, and each kext it names.
    pub fn read(bundle: &Bundle<'a>) -> Result<Config<'a>, Error> {
        let root =
            plist::parse(bundle.config()).map_err(|e| Error::Plist(bundle::CONFIG.into(), e))?;
        if dict(&root).is_none() {
            return Err(Error::NotADict);
        }
        let config_at = |path: &str| At {
            file: bundle::CONFIG,
            path: path.into(),
        };
        let (top, kernel_at, graphics_at) =
            (config_at(""), config_at("Kernel."), config_at("Graphics."));
        // A missing Kernel or Graphics reads as an empty dictionary.
        let empty = Value::Dict(Vec::new());
        let kernel = optional(&root, &top, "Kernel", dict)?.unwrap_or(&empty);
        let mut config = Config {
            command_line: optional(&root, &top, "BootArgs", Value::as_str)?
                .unwrap_or_default()
                .to_string(),
            csr_active_config: optional(&root, &top, "CsrActiveConfig", Value::as_u64)?
                .map(|v| u32::try_from(v).map_err(|_| Error::CsrActiveConfig(v)))
                .transpose()?,
            ..Config::default()
        };

        let add = optional(kernel, &kernel_at, "Add", Value::as_array)?.unwrap_or_default();
        for (i, e) in add.iter().enumerate() {
            let at = config_at(&format!("Kernel.Add[{i}]."));
            if optional(e, &at, "Enabled", Value::as_bool)? == Some(false) {
                continue;
            }
            let path = required(e, &at, "BundlePath", Value::as_str)?;
            let mut k = kext(bundle, path.trim_end_matches('/'))?;
            k.early = optional(e, &at, "Early", Value::as_bool)?.unwrap_or(false);
            // The kernel holds one kext by a name.
            if config.kexts.iter().any(|o| o.id == k.id) {
                return Err(Error::KextTwice(k.id));
            }
            config.kexts.push(k);
        }
        early_libraries(&config.kexts)?;

        let patches = optional(kernel, &kernel_at, "Patch", Value::as_array)?.unwrap_or_default();
        for (i, e) in patches.iter().enumerate() {
            let at = config_at(&format!("Kernel.Patch[{i}]."));
            if optional(e, &at, "Enabled", Value::as_bool)? == Some(false) {
                continue;
            }
            let identifier = required(e, &at, "Identifier", Value::as_str)?.to_string();
            let find = required(e, &at, "Find", Value::as_data)?.to_vec();
            let replace = required(e, &at, "Replace", Value::as_data)?.to_vec();
            if find.is_empty() || find.len() != replace.len() {
                return Err(Error::PatchLength(i));
            }
            let count = optional(e, &at, "Count", Value::as_u64)?.unwrap_or(0);
            let expect = optional(e, &at, "Expect", Value::as_u64)?;
            config.patches.push(Patch {
                identifier,
                find,
                replace,
                count,
                expect,
            });
        }

        let redirects =
            optional(kernel, &kernel_at, "Redirect", Value::as_array)?.unwrap_or_default();
        for (i, e) in redirects.iter().enumerate() {
            let at = config_at(&format!("Kernel.Redirect[{i}]."));
            if optional(e, &at, "Enabled", Value::as_bool)? == Some(false) {
                continue;
            }
            config.redirects.push(Redirect {
                identifier: required(e, &at, "Identifier", Value::as_str)?.to_string(),
                symbol: required(e, &at, "Symbol", Value::as_str)?.to_string(),
                to: required(e, &at, "To", Value::as_str)?.to_string(),
            });
        }

        let graphics = optional(&root, &top, "Graphics", dict)?.unwrap_or(&empty);
        if let Some(path) = optional(graphics, &graphics_at, "Driver", Value::as_str)? {
            let elf = bundle
                .file(path)
                .ok_or_else(|| Error::NoDriver(path.to_string()))?;
            config.driver = Some(Driver {
                path: path.to_string(),
                elf,
            });
        }
        if let Some(v) = graphics.get("DisplayNode") {
            config.display_nodes = display_nodes(v)?;
        }

        let exports = optional(
            kernel,
            &kernel_at,
            "ExportVtableDiscriminators",
            Value::as_array,
        )?
        .unwrap_or_default();
        for (i, e) in exports.iter().enumerate() {
            let sym = e
                .as_str()
                .ok_or_else(|| config_key(format!("Kernel.ExportVtableDiscriminators[{i}]")))?;
            config.export_vtable_disc.push(sym.to_string());
        }
        Ok(config)
    }
}

/// The keys [`Config::read`] reads, by where they are: the top level,
/// `Kernel`, an entry of `Kernel` > `Add`, `Patch` and `Redirect`, and
/// `Graphics`.
const TOP_KEYS: &[&str] = &["BootArgs", "CsrActiveConfig", "Kernel", "Graphics"];
const KERNEL_KEYS: &[&str] = &["Add", "Patch", "Redirect", "ExportVtableDiscriminators"];
const ADD_KEYS: &[&str] = &["BundlePath", "Enabled", "Early"];
const PATCH_KEYS: &[&str] = &[
    "Identifier",
    "Find",
    "Replace",
    "Count",
    "Expect",
    "Enabled",
];
const REDIRECT_KEYS: &[&str] = &["Identifier", "Symbol", "To", "Enabled"];
const GRAPHICS_KEYS: &[&str] = &["Driver", "DisplayNode"];

/// The keys of `config.plist`, whose top level is `root`, that Ambrosia
/// doesn't read, as key paths such as `Kernel.Add[0].Enable`. The firmware
/// ignores them; `ambrosia-bundle` warns of them, since a misspelt key is
/// otherwise ignored with nothing said.
pub fn unknown_keys(root: &Value) -> Vec<String> {
    fn unknown(v: &Value, at: &str, known: &[&str], out: &mut Vec<String>) {
        if let Value::Dict(d) = v {
            for (k, _) in d {
                if !known.contains(&k.as_str()) {
                    out.push(format!("{at}{k}"));
                }
            }
        }
    }
    let mut out = Vec::new();
    unknown(root, "", TOP_KEYS, &mut out);
    if let Some(kernel) = root.get("Kernel") {
        unknown(kernel, "Kernel.", KERNEL_KEYS, &mut out);
        for (name, known) in [
            ("Add", ADD_KEYS),
            ("Patch", PATCH_KEYS),
            ("Redirect", REDIRECT_KEYS),
        ] {
            let entries = kernel
                .get(name)
                .and_then(Value::as_array)
                .unwrap_or_default();
            for (i, e) in entries.iter().enumerate() {
                unknown(e, &format!("Kernel.{name}[{i}]."), known, &mut out);
            }
        }
    }
    if let Some(graphics) = root.get("Graphics") {
        unknown(graphics, "Graphics.", GRAPHICS_KEYS, &mut out);
    }
    out
}

/// The kext whose bundle directory is `path` in `bundle`.
fn kext<'a>(bundle: &Bundle<'a>, path: &str) -> Result<Kext<'a>, Error> {
    let info_path = format!("{path}/Contents/Info.plist");
    let info = bundle
        .file(&info_path)
        .ok_or_else(|| Error::NoKext(path.to_string()))?;
    let plist = plist::parse(info).map_err(|e| Error::Plist(info_path.clone(), e))?;
    let at = At {
        file: &info_path,
        path: String::new(),
    };
    let id = required(&plist, &at, "CFBundleIdentifier", Value::as_str)?.to_string();
    // The collection's fileset entry names the kext by a C string.
    if id.contains('\0') {
        return Err(Error::IdNul(info_path));
    }
    let name = optional(&plist, &at, "CFBundleExecutable", Value::as_str)?
        .ok_or_else(|| Error::NoCode(path.to_string()))?;
    let exe = format!("{path}/Contents/MacOS/{name}");
    let executable = bundle.file(&exe).ok_or(Error::NoExecutable(exe))?;
    // A universal binary's arm64e slice, the one Apple silicon runs.
    let executable = crate::kext::arm64e_slice(executable);
    Ok(Kext {
        path: path.to_string(),
        id,
        info,
        executable,
        early: false,
    })
}

/// Checks that each kext of `kexts` that an early one's `OSBundleLibraries`
/// names is early too: the kernel has to have it registered to start the
/// early one.
fn early_libraries(kexts: &[Kext<'_>]) -> Result<(), Error> {
    for k in kexts.iter().filter(|k| k.early) {
        let info = plist::parse(k.info)
            .map_err(|e| Error::Plist(format!("{}/Contents/Info.plist", k.path), e))?;
        let Some(libraries) = info.get("OSBundleLibraries") else {
            continue;
        };
        if let Some(late) = kexts
            .iter()
            .find(|o| !o.early && libraries.get(&o.id).is_some())
        {
            return Err(Error::LateLibrary(k.id.clone(), late.id.clone()));
        }
    }
    Ok(())
}

/// Applies `patch` to `bytes`, part of the entry it names, replacing at most
/// `limit` matches, or all of them if `limit` is 0, and returns how many it
/// replaced. A patch whose `find` is empty, or not as long as its `replace`,
/// which [`Config::read`] never gives, replaces nothing.
pub fn apply(patch: &Patch, bytes: &mut [u8], limit: u64) -> u64 {
    let n = patch.find.len();
    // An empty `find` would match at every byte without moving past it.
    if n == 0 || patch.replace.len() != n {
        return 0;
    }
    let mut done = 0;
    let mut at = 0;
    while at + n <= bytes.len() && (limit == 0 || done < limit) {
        if bytes[at..at + n] == patch.find[..] {
            bytes[at..at + n].copy_from_slice(&patch.replace);
            done += 1;
            at += n;
        } else {
            at += 1;
        }
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bundle::tests::archive;

    const KEXT_INFO: &[u8] = br#"<plist version="1.0"><dict>
        <key>CFBundleIdentifier</key><string>org.example.T</string>
        <key>CFBundleExecutable</key><string>T</string>
    </dict></plist>"#;

    /// [`KEXT_INFO`] with `ID` for its identifier.
    const KEXT_INFO_ID: &str = r#"<plist version="1.0"><dict>
        <key>CFBundleIdentifier</key><string>ID</string>
        <key>CFBundleExecutable</key><string>T</string>
    </dict></plist>"#;

    fn config(text: &str, extra: &[(&str, u32, &[u8])]) -> Vec<u8> {
        let mut m: Vec<(&str, u32, &[u8])> = vec![("config.plist", 0o100644, text.as_bytes())];
        m.extend_from_slice(extra);
        archive(&m)
    }

    #[test]
    fn reads_redirects() {
        let a = config(
            r#"<dict><key>Kernel</key><dict>
            <key>Redirect</key><array>
              <dict><key>Identifier</key><string>com.apple.kernel</string>
                <key>Symbol</key><string>_f</string><key>To</key><string>_g</string></dict>
              <dict><key>Identifier</key><string>com.apple.kernel</string>
                <key>Symbol</key><string>_h</string><key>To</key><string>_i</string>
                <key>Enabled</key><false/></dict>
            </array></dict></dict>"#,
            &[],
        );
        let b = Bundle::parse(&a).unwrap();
        let c = Config::read(&b).unwrap();
        assert_eq!(
            c.redirects,
            [Redirect {
                identifier: "com.apple.kernel".into(),
                symbol: "_f".into(),
                to: "_g".into(),
            }]
        );
    }

    #[test]
    fn reads_early() {
        // Early marks one kext, is false where it is left out, and is a
        // boolean or an error: a kext meant to start before user space must
        // not start later with nothing said.
        let read = |entry: &str| {
            let a = config(
                &format!(
                    "<dict><key>Kernel</key><dict><key>Add</key><array>\
                     <dict><key>BundlePath</key><string>Kexts/T.kext</string>{entry}</dict>\
                     </array></dict></dict>"
                ),
                &[
                    ("Kexts/T.kext/Contents/Info.plist", 0o100644, KEXT_INFO),
                    ("Kexts/T.kext/Contents/MacOS/T", 0o100755, b"MACHO"),
                ],
            );
            Config::read(&Bundle::parse(&a).unwrap()).map(|c| c.kexts[0].early)
        };
        assert_eq!(read(""), Ok(false));
        assert_eq!(read("<key>Early</key><false/>"), Ok(false));
        assert_eq!(read("<key>Early</key><true/>"), Ok(true));
        assert!(matches!(
            read("<key>Early</key><string>yes</string>"),
            Err(Error::Key { key, .. }) if key == "Kernel.Add[0].Early"
        ));
    }

    #[test]
    fn an_early_kexts_libraries_are_early() {
        // T names U, and a kext of the kernel, in its OSBundleLibraries.
        let t = br#"<plist version="1.0"><dict>
            <key>CFBundleIdentifier</key><string>org.example.T</string>
            <key>CFBundleExecutable</key><string>T</string>
            <key>OSBundleLibraries</key><dict>
              <key>com.apple.kpi.iokit</key><string>8.0</string>
              <key>org.example.U</key><string>1.0</string></dict>
            </dict></plist>"#;
        let u = br#"<plist version="1.0"><dict>
            <key>CFBundleIdentifier</key><string>org.example.U</string>
            <key>CFBundleExecutable</key><string>U</string></dict></plist>"#;
        let read = |t_keys: &str, u_keys: &str| {
            let a = config(
                &format!(
                    "<dict><key>Kernel</key><dict><key>Add</key><array>\
                     <dict><key>BundlePath</key><string>Kexts/T.kext</string>{t_keys}</dict>\
                     <dict><key>BundlePath</key><string>Kexts/U.kext</string>{u_keys}</dict>\
                     </array></dict></dict>"
                ),
                &[
                    ("Kexts/T.kext/Contents/Info.plist", 0o100644, t),
                    ("Kexts/T.kext/Contents/MacOS/T", 0o100755, b"MACHO"),
                    ("Kexts/U.kext/Contents/Info.plist", 0o100644, u),
                    ("Kexts/U.kext/Contents/MacOS/U", 0o100755, b"MACHO"),
                ],
            );
            Config::read(&Bundle::parse(&a).unwrap()).map(|c| c.kexts.len())
        };
        let early = "<key>Early</key><true/>";
        let e = read(early, "").unwrap_err();
        let (t_id, u_id) = ("org.example.T".into(), "org.example.U".into());
        assert_eq!(e, Error::LateLibrary(t_id, u_id));
        assert_eq!(
            e.to_string(),
            "config.plist: Kernel.Add sets Early for org.example.T but not for org.example.U, \
             which its OSBundleLibraries names"
        );
        // Both early, neither, or the library alone: the kernel has it in time.
        for (t_keys, u_keys) in [(early, early), ("", ""), ("", early)] {
            assert_eq!(read(t_keys, u_keys), Ok(2));
        }
        // A kext that is switched off isn't one of the configuration's.
        assert_eq!(read(early, "<key>Enabled</key><false/>"), Ok(1));
    }

    #[test]
    fn refuses_two_kexts_with_one_identifier() {
        // Two bundles whose Info.plists give one CFBundleIdentifier.
        let a = config(
            r#"<dict><key>Kernel</key><dict><key>Add</key><array>
              <dict><key>BundlePath</key><string>Kexts/T.kext</string></dict>
              <dict><key>BundlePath</key><string>Kexts/U.kext</string></dict>
            </array></dict></dict>"#,
            &[
                ("Kexts/T.kext/Contents/Info.plist", 0o100644, KEXT_INFO),
                ("Kexts/T.kext/Contents/MacOS/T", 0o100755, b"MACHO"),
                ("Kexts/U.kext/Contents/Info.plist", 0o100644, KEXT_INFO),
                ("Kexts/U.kext/Contents/MacOS/T", 0o100755, b"MACHO"),
            ],
        );
        let b = Bundle::parse(&a).unwrap();
        let e = Config::read(&b).unwrap_err();
        assert_eq!(e, Error::KextTwice("org.example.T".into()));
        assert_eq!(
            e.to_string(),
            "config.plist: Kernel.Add names two kexts whose CFBundleIdentifier is org.example.T"
        );
    }

    #[test]
    fn refuses_an_identifier_with_a_nul() {
        // As a character reference, which the plist decodes, and as a byte.
        for id in ["org.example&#0;.T", "org.example\0.T"] {
            let info = KEXT_INFO_ID.replace("ID", id);
            let a = config(
                r#"<dict><key>Kernel</key><dict><key>Add</key><array>
                  <dict><key>BundlePath</key><string>Kexts/T.kext</string></dict>
                </array></dict></dict>"#,
                &[
                    (
                        "Kexts/T.kext/Contents/Info.plist",
                        0o100644,
                        info.as_bytes(),
                    ),
                    ("Kexts/T.kext/Contents/MacOS/T", 0o100755, b"MACHO"),
                ],
            );
            let b = Bundle::parse(&a).unwrap();
            let e = Config::read(&b).unwrap_err();
            assert_eq!(
                e,
                Error::IdNul("Kexts/T.kext/Contents/Info.plist".into()),
                "{id}"
            );
            assert_eq!(
                e.to_string(),
                "Kexts/T.kext/Contents/Info.plist: CFBundleIdentifier holds a NUL character, \
                 which would end the kext's name in the Auxiliary KC"
            );
        }
    }

    #[test]
    fn finds_the_keys_it_doesnt_read() {
        let root = plist::parse(
            br#"<dict><key>BootArg</key><string>-v</string>
            <key>Kernel</key><dict>
              <key>Add</key><array><dict><key>BundlePath</key><string>K</string>
                <key>Enable</key><false/></dict></array>
              <key>Patch</key><array><dict><key>Identifier</key><string>x</string>
                <key>Expected</key><integer>1</integer></dict></array>
              <key>Redirect</key><array><dict><key>Symbol</key><string>_f</string>
                <key>Target</key><string>_g</string></dict></array>
              <key>Quirks</key><dict/>
            </dict>
            <key>Graphics</key><dict><key>Drivers</key><string>d.elf</string></dict>
            </dict>"#,
        )
        .unwrap();
        assert_eq!(
            unknown_keys(&root),
            [
                "BootArg",
                "Kernel.Quirks",
                "Kernel.Add[0].Enable",
                "Kernel.Patch[0].Expected",
                "Kernel.Redirect[0].Target",
                "Graphics.Drivers",
            ]
        );
        // Every key Config::read reads is known.
        let all = br#"<dict><key>BootArgs</key><string>-v</string>
            <key>CsrActiveConfig</key><integer>0</integer>
            <key>Kernel</key><dict>
              <key>Add</key><array><dict><key>BundlePath</key><string>K</string>
                <key>Enabled</key><false/><key>Early</key><false/></dict></array>
              <key>Patch</key><array><dict><key>Identifier</key><string>x</string>
                <key>Find</key><data>AQ==</data><key>Replace</key><data>Ag==</data>
                <key>Count</key><integer>1</integer><key>Expect</key><integer>1</integer>
                <key>Enabled</key><true/></dict></array>
              <key>Redirect</key><array><dict><key>Identifier</key><string>x</string>
                <key>Symbol</key><string>_f</string><key>To</key><string>_g</string>
                <key>Enabled</key><true/></dict></array>
              <key>ExportVtableDiscriminators</key><array/>
            </dict>
            <key>Graphics</key><dict><key>Driver</key><string>d.elf</string>
              <key>DisplayNode</key><string>display0</string></dict>
            </dict>"#;
        assert!(unknown_keys(&plist::parse(all).unwrap()).is_empty());
    }

    #[test]
    fn reads_the_sip_flags() {
        let read = |value: &str| {
            let text = format!("<dict><key>CsrActiveConfig</key>{value}</dict>");
            Config::read(&Bundle::parse(&config(&text, &[])).unwrap()).map(|c| c.csr_active_config)
        };
        for (value, flags) in [
            ("<integer>0</integer>", 0),
            ("<integer>127</integer>", 0x7f),
            ("<integer>0x87f</integer>", 0x87f),
            ("<integer>0xffffffff</integer>", u32::MAX),
        ] {
            assert_eq!(read(value), Ok(Some(flags)));
        }
        let none = config("<dict/>", &[]);
        let none = Config::read(&Bundle::parse(&none).unwrap()).unwrap();
        assert_eq!(none.csr_active_config, None);
        // OpenCore's form of the value, four bytes of data, is refused.
        assert_eq!(
            read("<data>fwgAAA==</data>"),
            Err(config_key("CsrActiveConfig".into()))
        );
        for (value, bits) in [
            ("<integer>0x100000000</integer>", 1 << 32),
            ("<integer>-1</integer>", u64::MAX),
        ] {
            assert_eq!(read(value), Err(Error::CsrActiveConfig(bits)));
        }
        assert_eq!(
            Error::CsrActiveConfig(1 << 32).to_string(),
            "config.plist: CsrActiveConfig is 0x100000000, but the SIP flags are 32 bits"
        );
    }

    #[test]
    fn refuses_a_kext_with_no_executable() {
        let a = config(
            r#"<dict><key>Kernel</key><dict><key>Add</key><array>
              <dict><key>BundlePath</key><string>Kexts/P.kext</string></dict>
            </array></dict></dict>"#,
            &[(
                "Kexts/P.kext/Contents/Info.plist",
                0o100644,
                br#"<dict><key>CFBundleIdentifier</key><string>org.example.P</string></dict>"#,
            )],
        );
        let b = Bundle::parse(&a).unwrap();
        let e = Config::read(&b).unwrap_err();
        assert_eq!(e, Error::NoCode("Kexts/P.kext".into()));
        assert_eq!(
            e.to_string(),
            "Kexts/P.kext/Contents/Info.plist names no CFBundleExecutable; Ambrosia places \
             only kexts with an executable"
        );
    }

    #[test]
    fn reads_kexts_and_patches() {
        let a = config(
            r#"<dict><key>BootArgs</key><string>serial=3 -v</string><key>Kernel</key><dict>
            <key>Add</key><array>
              <dict><key>BundlePath</key><string>Kexts/T.kext/</string></dict>
              <dict><key>BundlePath</key><string>Kexts/Off.kext</string><key>Enabled</key><false/></dict>
            </array>
            <key>Patch</key><array>
              <dict><key>Identifier</key><string>com.apple.kernel</string>
                <key>Find</key><data>AQID</data><key>Replace</key><data>BAUG</data>
                <key>Count</key><integer>1</integer><key>Expect</key><integer>1</integer></dict>
            </array></dict></dict>"#,
            &[
                ("Kexts/T.kext/Contents/Info.plist", 0o100644, KEXT_INFO),
                ("Kexts/T.kext/Contents/MacOS/T", 0o100755, b"MACHO"),
            ],
        );
        let b = Bundle::parse(&a).unwrap();
        let c = Config::read(&b).unwrap();
        assert_eq!(c.command_line, "serial=3 -v");
        assert_eq!(c.kexts.len(), 1);
        assert_eq!(c.kexts[0].path, "Kexts/T.kext");
        assert_eq!(c.kexts[0].id, "org.example.T");
        assert_eq!(c.kexts[0].executable, b"MACHO");
        assert_eq!(
            c.patches,
            [Patch {
                identifier: "com.apple.kernel".into(),
                find: vec![1, 2, 3],
                replace: vec![4, 5, 6],
                count: 1,
                expect: Some(1)
            }]
        );
    }

    /// A kext whose executable is a universal binary is read as the binary's
    /// arm64e slice.
    #[test]
    fn reads_a_universal_executable_as_its_arm64e_slice() {
        let mut fat = Vec::new();
        for word in [0xcafe_babe_u32, 1, 0x0100_000c, 0x8000_0002, 28, 5, 2] {
            fat.extend(word.to_be_bytes());
        }
        fat.extend(b"MACHO");
        let a = config(
            r#"<dict><key>Kernel</key><dict><key>Add</key><array>
              <dict><key>BundlePath</key><string>Kexts/T.kext</string></dict>
            </array></dict></dict>"#,
            &[
                ("Kexts/T.kext/Contents/Info.plist", 0o100644, KEXT_INFO),
                ("Kexts/T.kext/Contents/MacOS/T", 0o100755, &fat),
            ],
        );
        let b = Bundle::parse(&a).unwrap();
        let c = Config::read(&b).unwrap();
        assert_eq!(c.kexts[0].executable, b"MACHO");
    }

    #[test]
    fn reads_export_vtable_discriminators() {
        let a = config(
            r#"<dict><key>Kernel</key><dict>
            <key>ExportVtableDiscriminators</key><array>
              <string>__ZTV25IOMobileFramebufferLegacy</string>
              <string>__ZTV9IOService</string>
            </array></dict></dict>"#,
            &[],
        );
        let c = Config::read(&Bundle::parse(&a).unwrap()).unwrap();
        assert_eq!(
            c.export_vtable_disc,
            ["__ZTV25IOMobileFramebufferLegacy", "__ZTV9IOService"].map(|s| s.to_string())
        );
    }

    #[test]
    fn empty_and_wrong() {
        let a = config("<dict/>", &[]);
        assert_eq!(
            Config::read(&Bundle::parse(&a).unwrap()).unwrap(),
            Config::default()
        );
        let a = config("<array/>", &[]);
        assert_eq!(
            Config::read(&Bundle::parse(&a).unwrap()).unwrap_err(),
            Error::NotADict
        );
        for (text, want) in [
            ("<dict><key>Kernel</key><array/></dict>", "Kernel"),
            (
                "<dict><key>BootArgs</key><integer>1</integer></dict>",
                "BootArgs",
            ),
            (
                "<dict><key>Kernel</key><dict><key>Add</key><dict/></dict></dict>",
                "Kernel.Add",
            ),
            (
                "<dict><key>Kernel</key><dict><key>Add</key><array><dict><key>Enabled</key><string>no</string></dict></array></dict></dict>",
                "Kernel.Add[0].Enabled",
            ),
            (
                "<dict><key>Kernel</key><dict><key>Patch</key><array><dict><key>Identifier</key><string>x</string></dict></array></dict></dict>",
                "Kernel.Patch[0].Find",
            ),
            (
                "<dict><key>Kernel</key><dict><key>Patch</key><array><dict><key>Identifier</key><string>x</string><key>Find</key><data>AQ==</data><key>Replace</key><data>Ag==</data><key>Count</key><true/></dict></array></dict></dict>",
                "Kernel.Patch[0].Count",
            ),
            (
                "<dict><key>Kernel</key><dict><key>Add</key><array><dict/></array></dict></dict>",
                "Kernel.Add[0].BundlePath",
            ),
        ] {
            let a = config(text, &[]);
            assert_eq!(
                Config::read(&Bundle::parse(&a).unwrap()).unwrap_err(),
                config_key(want.into())
            );
        }
        let a = config(
            "<dict><key>Kernel</key><dict><key>Patch</key><array><dict><key>Identifier</key><string>x</string><key>Find</key><data>AQ==</data><key>Replace</key><data>AQI=</data></dict></array></dict></dict>",
            &[],
        );
        assert_eq!(
            Config::read(&Bundle::parse(&a).unwrap()).unwrap_err(),
            Error::PatchLength(0)
        );
        let a = config(
            "<dict><key>Kernel</key><dict><key>Add</key><array><dict><key>BundlePath</key><string>K.kext</string></dict></array></dict></dict>",
            &[],
        );
        assert_eq!(
            Config::read(&Bundle::parse(&a).unwrap()).unwrap_err(),
            Error::NoKext("K.kext".into())
        );
        let info = b"<dict><key>CFBundleIdentifier</key><string>T</string>\
                     <key>CFBundleExecutable</key><true/></dict>";
        let a = config(
            "<dict><key>Kernel</key><dict><key>Add</key><array><dict><key>BundlePath</key><string>K.kext</string></dict></array></dict></dict>",
            &[("K.kext/Contents/Info.plist", 0o100644, info)],
        );
        assert_eq!(
            Config::read(&Bundle::parse(&a).unwrap()).unwrap_err(),
            Error::Key {
                file: "K.kext/Contents/Info.plist".into(),
                key: "CFBundleExecutable".into()
            }
        );
        let info = b"<dict><key>CFBundleIdentifier</key><string>T</string>\
                     <key>CFBundleExecutable</key><string>T</string></dict>";
        let a = config(
            "<dict><key>Kernel</key><dict><key>Add</key><array><dict><key>BundlePath</key><string>K.kext</string></dict></array></dict></dict>",
            &[("K.kext/Contents/Info.plist", 0o100644, info)],
        );
        assert_eq!(
            Config::read(&Bundle::parse(&a).unwrap()).unwrap_err(),
            Error::NoExecutable("K.kext/Contents/MacOS/T".into())
        );
        let a = config(
            "<dict><key>Kernel</key><dict><key>Add</key><array><dict><key>BundlePath</key><string>K.kext</string></dict></array></dict></dict>",
            &[("K.kext/Contents/Info.plist", 0o100644, b"<dict>")],
        );
        assert!(matches!(
            Config::read(&Bundle::parse(&a).unwrap()).unwrap_err(),
            Error::Plist(file, _) if file == "K.kext/Contents/Info.plist"
        ));
    }

    #[test]
    fn reads_the_display_nodes() {
        let read = |value: &str| {
            let text = format!(
                "<dict><key>Graphics</key><dict><key>DisplayNode</key>{value}</dict></dict>"
            );
            Config::read(&Bundle::parse(&config(&text, &[])).unwrap()).map(|c| c.display_nodes)
        };
        let names = |n: &[&str]| Ok(n.iter().map(|s| String::from(*s)).collect::<Vec<_>>());
        // One name, or an array of them, display 0's first.
        assert_eq!(read("<string>display0</string>"), names(&["display0"]));
        assert_eq!(
            read("<array><string>d0</string><string>d1</string><string>d2</string></array>"),
            names(&["d0", "d1", "d2"])
        );
        assert_eq!(
            Config::read(&Bundle::parse(&config("<dict/>", &[])).unwrap()).map(|c| c.display_nodes),
            names(&[])
        );
        let key = |k: &str| String::from(k);
        for (value, want) in [
            // Neither a string nor an array of strings.
            ("<true/>", config_key(key("Graphics.DisplayNode"))),
            (
                "<array><string>d0</string><integer>1</integer></array>",
                config_key(key("Graphics.DisplayNode[1]")),
            ),
            // Empty, or with a `/`, which would make it a path.
            (
                "<string></string>",
                Error::DisplayNode(key("Graphics.DisplayNode")),
            ),
            (
                "<string>a/b</string>",
                Error::DisplayNode(key("Graphics.DisplayNode")),
            ),
            ("<array/>", Error::DisplayNode(key("Graphics.DisplayNode"))),
            (
                "<array><string>d0</string><string></string></array>",
                Error::DisplayNode(key("Graphics.DisplayNode[1]")),
            ),
            (
                "<array><string>a/b</string></array>",
                Error::DisplayNode(key("Graphics.DisplayNode[0]")),
            ),
            // One node for two displays.
            (
                "<array><string>d0</string><string>d1</string><string>d0</string></array>",
                Error::DisplayNodeTwice(key("d0")),
            ),
        ] {
            assert_eq!(read(value).unwrap_err(), want, "{value}");
        }
        assert_eq!(
            Error::DisplayNode(key("Graphics.DisplayNode[1]")).to_string(),
            "config.plist: Graphics.DisplayNode[1] is empty or holds a /"
        );
        assert_eq!(
            Error::DisplayNodeTwice(key("d0")).to_string(),
            "config.plist: Graphics.DisplayNode names d0 twice"
        );
    }

    #[test]
    fn reads_the_driver() {
        let text = "<dict><key>Graphics</key><dict><key>Driver</key><string>Drivers/d.elf</string></dict></dict>";
        let a = config(text, &[("Drivers/d.elf", 0o100644, b"\x7fELF")]);
        let b = Bundle::parse(&a).unwrap();
        assert_eq!(
            Config::read(&b).unwrap().driver,
            Some(Driver {
                path: "Drivers/d.elf".into(),
                elf: b"\x7fELF"
            })
        );
        let a = config(text, &[]);
        assert_eq!(
            Config::read(&Bundle::parse(&a).unwrap()).unwrap_err(),
            Error::NoDriver("Drivers/d.elf".into())
        );
        let a = config("<dict><key>Graphics</key><dict/></dict>", &[]);
        assert_eq!(
            Config::read(&Bundle::parse(&a).unwrap()).unwrap().driver,
            None
        );
        for (text, want) in [
            (
                "<dict><key>Graphics</key><string>x</string></dict>",
                "Graphics",
            ),
            (
                "<dict><key>Graphics</key><dict><key>Driver</key><true/></dict></dict>",
                "Graphics.Driver",
            ),
        ] {
            let a = config(text, &[]);
            assert_eq!(
                Config::read(&Bundle::parse(&a).unwrap()).unwrap_err(),
                config_key(want.into())
            );
        }
    }

    #[test]
    fn patches_count() {
        let p = Patch {
            identifier: String::new(),
            find: vec![1, 1],
            replace: vec![2, 2],
            count: 0,
            expect: None,
        };
        let mut b = [1, 1, 1, 0, 1, 1];
        assert_eq!(apply(&p, &mut b, 0), 2);
        assert_eq!(b, [2, 2, 1, 0, 2, 2]);
        let mut b = [1, 1, 1, 0, 1, 1];
        assert_eq!(apply(&p, &mut b, 1), 1);
        assert_eq!(b, [2, 2, 1, 0, 1, 1]);
        for (find, replace) in [(vec![], vec![]), (vec![1], vec![2, 2])] {
            let p = Patch {
                find,
                replace,
                ..p.clone()
            };
            let mut b = [1, 1];
            assert_eq!(apply(&p, &mut b, 0), 0);
            assert_eq!(b, [1, 1]);
        }
    }
}
