# Configuration

Ambrosia reads its configuration from a bundle that QEMU puts in RAM. The
bundle is optional, and a guest boots without one: Ambrosia then gives the
kernel an empty command line, adds no kexts, applies no patches and starts
no graphics driver module.

## The bundle

A bundle is a cpio archive in the "newc" format that holds
`config.plist`. Ambrosia finds it by that path, wherever it is in the
archive; `ambrosia-bundle create` writes it first. The other files are
whatever the configuration names, by their paths in the archive:

```text
config.plist
Kexts/Hello.kext/Contents/Info.plist
Kexts/Hello.kext/Contents/MacOS/Hello
Drivers/display.elf
```

`ambrosia-bundle` builds one from a `config.plist`, the kexts and the
driver modules, and checks it with the same parsers the firmware uses:

```sh
ambrosia-bundle create --config config.plist \
    --kext Hello.kext --driver display.elf --output bundle.cpio
ambrosia-bundle check bundle.cpio
ambrosia-bundle list bundle.cpio
```

It puts each kext at `Kexts/<Name>.kext/` and each driver module at
`Drivers/<file>`, so `config.plist` names them by those paths.
[Building a bundle](how-to/build-a-bundle.md) covers the tool.

QEMU's generic loader puts the bundle at 0x120000000, 512 MiB into RAM:

```sh
-device loader,file=bundle.cpio,addr=0x120000000,force-raw=on
```

Ambrosia looks for a newc header there. If there is none, it boots without
a configuration. A bundle may be up to 512 MiB, the space between that
address and Ambrosia's heap. Ambrosia keeps only the archive's regular
files: directories, links and other members are skipped, and a leading
`./` is dropped from each path.

`make bochs-display-bundle` builds an example, `target/bochs-display.cpio`,
whose `config.plist` starts the example graphics driver module
([building](building.md#bochs-display-and-bochs-display-bundle)).

## config.plist

An XML property list whose top level is a dictionary. Binary property lists
are not read. Every top-level key is optional. Within an entry of
`Kernel` > `Add`, `Patch` or `Redirect`, the keys marked required below
must be there. Keys not listed here are ignored; `ambrosia-bundle`
warns of each one, by its key path, since a misspelt key is otherwise
ignored with nothing said. Integers may be decimal or `0x` hexadecimal,
and `<data>` is base64.

```xml
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
  <key>BootArgs</key>
  <string>serial=3 -v</string>
  <key>Kernel</key>
  <dict>
    <key>Add</key>
    <array>
      <dict>
        <key>BundlePath</key>
        <string>Kexts/Hello.kext</string>
      </dict>
    </array>
    <key>Patch</key>
    <array>
      <dict>
        <key>Identifier</key>
        <string>com.apple.kernel</string>
        <key>Find</key>
        <data>RGFyd2luIEtlcm5lbCBWZXJzaW9uIA==</data>
        <key>Replace</key>
        <data>QW1icm9zaWEtcGF0Y2hlZCBrZXJuIA==</data>
        <key>Count</key>
        <integer>1</integer>
      </dict>
    </array>
  </dict>
  <key>Graphics</key>
  <dict>
    <key>Driver</key>
    <string>Drivers/bochs-display.elf</string>
  </dict>
</dict>
</plist>
```

This configuration puts the kernel's log on the serial port, adds the kext
the bundle holds at `Kexts/Hello.kext`, replaces the first
"Darwin Kernel Version " in the kernel with "Ambrosia-patched kern ", so
that the kernel's first log line starts with it, and starts the
bochs-display module, which the bundle must hold at
`Drivers/bochs-display.elf`.

### BootArgs

A string: the kernel's command line. The default is empty, and a guest
needs none. Ambrosia writes it into the boot arguments' command line
field, cut to 607 bytes if longer: the 12.6 and 13.6 kernels' field is 608
bytes, the later kernels' 1024
([the boot arguments](boot-process.md#the-boot-arguments)).

For debugging, `serial=3 -v` puts the kernel's log on the UART, after
Ambrosia's own.

### CsrActiveConfig

An integer: the guest's System Integrity Protection flags, for a guest
that is to run with SIP off, or with part of it off. Leave the key out to
keep SIP on: without it the flags are those of the guest's own
LocalPolicy, which has none unless someone turned SIP off in the guest.
Neither Ambrosia nor a kext it adds needs SIP off.

```xml
<key>CsrActiveConfig</key>
<integer>0x7f</integer>
```

The value is the kernel's `csr_config_t`, as `bsd/sys/csr.h` in Apple's
XNU source defines it. `0x7f` turns SIP off, and `0` turns it on whatever
the guest's policy says. Each bit allows one thing:

| Bit | Allows |
|---|---|
| `0x1` | Kexts that aren't trusted. The kernel then also allows a kernel debugger. |
| `0x2` | Changes to protected files. |
| `0x4` | Attaching to any process. |
| `0x8` | A kernel debugger. |
| `0x10` | Apple's internal features. The kernel clears it on every Mac but Apple's own. |
| `0x20` | DTrace without restrictions. |
| `0x40` | Changes to protected NVRAM variables. |
| `0x80` | Device configuration, which macOS gives its recovery system. |
| `0x100` | Any recovery system. |
| `0x200` | Kexts no one approved. |
| `0x400` | Overriding the policy on which programs may run. |
| `0x800` | A root volume its seal doesn't vouch for, what `csrutil authenticated-root disable` allows. |
| `0x1000` | Research guests. |

The kernel ignores a bit its version doesn't know. OpenCore's
`csr-active-config` is the same number, written as four bytes of data with
the lowest first: its `7F080000` is `0x87f` here.

The flags hold for this boot alone and change nothing on the guest's
disks: the next boot takes them from its own configuration. Ambrosia gives
them to the kernel in the device tree
([the device tree](boot-process.md#the-device-tree)) and logs them:

```text
ambrosia: SIP flags 0x7f, from CsrActiveConfig
```

`csrutil status` in the guest still says `enabled`. It goes by the
security level of the guest's LocalPolicy, which Ambrosia leaves alone, and
looks at the flags only under Permissive Security
([why it stays](internals/lessons-learned.md#the-machine)). DTrace asks the
kernel: `sudo dtrace -n 'BEGIN { exit(0) }'` prints
`system integrity protection is on` unless the flags have `0x20`.

A value of more than 32 bits, or a negative one, stops the boot with
`bad configuration: config.plist: CsrActiveConfig is <value>, but the SIP flags are 32 bits`.

### Kernel > Add

An array of kexts to add, each a dictionary:

- `BundlePath`, a string, required: the kext bundle's directory in the
  archive, such as `Kexts/Hello.kext`. A trailing `/` is ignored. The
  bundle must hold `Contents/Info.plist` there, an XML property list with a
  `CFBundleIdentifier` and a `CFBundleExecutable`, and
  `Contents/MacOS/<name>`, the executable that names.
- `Enabled`, a boolean, default true. An entry set to false is skipped.
- `Early`, a boolean, default false. The kernel registers an entry set to
  true with its own kexts, before user space, instead of with the
  Auxiliary KC's, once user space asks.

Each enabled entry's kext must have a `CFBundleIdentifier` of its own,
since the kernel holds one kext by a name: two with one identifier stop
the boot with
`bad configuration: config.plist: Kernel.Add names two kexts whose CFBundleIdentifier is <id>`.
An identifier with a NUL character in it, as a byte or as `&#0;`, stops
the boot with
`bad configuration: <path>/Contents/Info.plist: CFBundleIdentifier holds a NUL character, which would end the kext's name in the Auxiliary KC`.

Ambrosia places every enabled kext that has an executable in one Auxiliary
kernel collection that it builds in memory, and the kernel loads it and
starts the kexts with SIP on and nothing done in the guest. No kext
signature or trust-cache entry is needed: the guest runs with developer
mode force-enabled, as the `vmapple` machine reports it. A placed kext's
`IOKitPersonalities` and `OSBundleLibraries` carry through, so the kernel
matches, links and starts it as it would any Auxiliary-KC kext. A kext
with no executable is read but not placed.

The kernel registers an Auxiliary KC's kexts only when macOS's
`kernelmanagerd` asks it to, after its checks of the kexts on the disk.
Under emulation those can take a minute, and what looks for a kext's driver
before then doesn't find it. `Early` is for such a kext, a display's
driver among them. Its code is in the Auxiliary KC like any other's, but
Ambrosia names it in the Boot KC's list of kexts, so the kernel registers
it, and matches its `IOKitPersonalities`, as it does its own kexts'. Its
start routine and drivers then run before user space, the BSD part of the
kernel or the root volume is there, so it must not count on them. Code
that must run sooner still can take the calls of a kernel function
([`Kernel` > `Redirect`](#kernel--redirect)).

A configuration can have early kexts and others. Each kext of the
configuration that an early kext's `OSBundleLibraries` names must be early
too, since the kernel has to have it registered to start the one that
needs it. One that isn't stops the boot with
`bad configuration: config.plist: Kernel.Add sets Early for <id> but not for <library>, which its OSBundleLibraries names`.

The list has room for about 9 KB of the early kexts' Info.plists on macOS
14, and for more on later releases. Where that isn't enough, Ambrosia takes
out the `NSHumanReadableCopyright` strings of as many of the kernel's kexts
as it needs, about 17 KB in all, which the kernel doesn't read.

A kext's executable may be a universal binary, as Xcode builds a kext
for Intel and Apple silicon Macs, and Ambrosia then takes its arm64e
slice; it reads the header's 32-bit and 64-bit forms.

The executable, or its slice, must be an arm64e `MH_KEXT_BUNDLE` with
chained fixups (linked with `-fixup_chains`), a `_kmod_info` symbol, and
no `LC_UNIXTHREAD` or `LC_FILESET_ENTRY` load command. Its `__TEXT`
segment must come first in the file, and its other segments with
contents, but `__LINKEDIT`, must be `__TEXT_EXEC`, `__DATA_CONST`,
`__OBJC_CONST` or `__DATA`. Each of those segments must sit at a file
offset equal to its address, on a 4 KiB boundary, no two segments with
contents may overlap in the file, and each chained fixup's slot must be
4-byte aligned, as the static linker lays a kext out. A segment that
takes memory must have bytes in the file: Ambrosia gives a segment
memory for its bytes and its zero-fill tail, so one that is all
zero-fill would get none.
A kext built against the macOS SDK's Kernel.framework, with no KDK, can
meet all of this. [Adding a kext](how-to/add-a-kext.md) walks through
building one, and
[`examples/hello-kext`](../examples/hello-kext/README.md) is a minimal kext
to start from.

List the kexts in the order the kernel should consider them. An imported
symbol resolves against every member of the kernel collection, the kernel
and its kexts, and then against the other kexts in the same configuration,
so a configuration can add a base kext together with the plugins that
import its symbols, the way OpenCore and Lilu load on x86-64.

Each placed kext is recorded in the device tree for code that runs in the
kernel to find ([the handover](internals/handover.md)). A kext Ambrosia
can't place stops the boot with `boot failed: kext <id>: <why>`, where
`<id>` is the kext's `CFBundleIdentifier` and `<why>` is one of these:

- The executable isn't a kext Ambrosia can read:
  - `the executable is not a 64-bit little-endian Mach-O`
  - `the executable is a universal binary with no arm64e slice`, or one
    whose arm64e slice runs past the end of the file
  - `the executable is built for <arch>, not arm64e`, where `<arch>` is
    `arm64`, `x86_64`, or the header's CPU type and subtype
  - `the executable is not a kext, an MH_KEXT_BUNDLE`
  - `a load command, table or name in the executable runs past its end`
  - `a load command in the executable is too short for what it holds`
  - `the executable's header gives its load commands <n> bytes, but they take <m>`
  - `the executable has an <command> load command, which a kext doesn't have`,
    where `<command>` is `LC_UNIXTHREAD` or `LC_FILESET_ENTRY`
  - `the executable's header and load commands are not in a segment at file offset 0`
  - `a segment's contents run past the end of the executable or are larger than the segment, or the segment ends past the top of the address space`
  - `segment <name> is at file offset <offset> but address <address>; Ambrosia places only segments whose file offset is their address`
  - `segment <name> starts at <address>, which is not on a 4 KiB boundary`
  - `segments <name> and <name> overlap in the executable`
  - `segment <name> takes <size> bytes of memory but has no contents in the executable; Ambrosia places only segments with contents`
  - `the executable's data-in-code range at <offset>, <n> bytes long, runs past its end`
  - `the executable has no chained fixups`
  - `the executable has no _kmod_info symbol`
- The executable's chained fixups take a form Ambrosia doesn't read. It
  reads what the static linker writes for a kext linked with
  `-fixup_chains`: 4-byte imports with plain names,
  `DYLD_CHAINED_PTR_ARM64E_KERNEL` pointers, and no addends.
  - `a page of the executable's chained fixups has more than one chain start`
  - `a chained fixup's slot at <offset> is not 4-byte aligned`
  - `the executable's chained fixups have <form>, which Ambrosia doesn't read`
- `it imports <symbol>, which neither the kernel collection nor the other kexts define`:
  an imported symbol that neither the kernel collection nor the other
  configured kexts define.
- `it has a segment named <name>; Ambrosia places only __TEXT, __TEXT_EXEC, __DATA_CONST, __OBJC_CONST and __DATA`.
- Another reason Ambrosia can't lay the kext out, such as
  `its first segment with contents is not at file offset 0` or
  `its _kmod_info is not wholly inside a segment Ambrosia places`.

### Kernel > Patch

An array of find-and-replace patches, each on one entry of the kernel
collection, each a dictionary:

- `Identifier`, a string, required: the bundle identifier of the entry to
  patch, `com.apple.kernel` for the kernel itself.
- `Find`, data, required: the bytes to find. It must not be empty.
- `Replace`, data, required: the bytes to put in their place, as many as
  `Find` has.
- `Count`, an integer, default 0: how many matches to replace, counting
  from the start of the entry. 0 replaces every match.
- `Expect`, an integer, optional: the number of matches the patch must
  replace. With it set, the boot stops unless the patch replaced exactly
  that many. Without it, the patch replaces what it finds and a mismatch
  is not an error.
- `Enabled`, a boolean, default true. A patch set to false is skipped.

Patches apply in the order they are listed, after the kernel collection is
unpacked in place, its PAC spins are made `nop`s and its reads of a fast
counter are scaled
([boot process](boot-process.md#a-counter-faster-than-a-macs)), and before
the kernel runs. A patch searches each segment of its entry in turn, all but
`__LINKEDIT`, which every entry shares, and replaces matches that don't
overlap. A match can't span two segments. The bytes are the collection's
as it is stored, before the kernel applies its chained fixups, so a pointer
in a data segment is in its chained fixup form, not its final address.

Each patch logs how many matches it replaced:

```text
ambrosia: patch for com.apple.kernel: 1 replaced
```

A patch without `Expect` that matches nothing doesn't stop the boot. A
patch with `Expect` that replaces a different number of matches does, with
`boot failed: Kernel.Patch for <id> replaced <n> matches, not the <expect> it requires`.
Set `Expect` for a patch that must land, so a kernel collection the patch
no longer fits stops the boot with a named error instead of booting
unpatched. A patch whose `Identifier` names no entry stops the boot too,
with `boot failed: Kernel.Patch names <id>, which is not an entry of the kernel collection`.

### Kernel > Redirect

An array of functions of the kernel collection whose callers go to a
placed kext's function instead, each a dictionary:

- `Identifier`, a string, required: the bundle identifier of the entry
  that defines the function, `com.apple.kernel` for the kernel itself.
- `Symbol`, a string, required: the function's symbol, as the kernel
  collection's symbol tables name it, such as
  `__ZN12ExampleClass7examineEPv`.
- `To`, a string, required: the symbol of the function that takes its
  calls, which a kext under `Kernel` > `Add` exports, such as
  `_example_examine`.
- `Enabled`, a boolean, default true. A redirect set to false is skipped.

Ambrosia replaces the function's first 16 bytes with a jump to the kext's
function at its run-time address: `ldr x16, #8`, then `br x16`, then the
address. It looks `Symbol` up in the symbol table of the entry
`Identifier` names, not in the whole collection, since two entries can
define the same name. The 16 bytes must all lie in one of that entry's
executable segments, and no other symbol of the entry may start among
them, so a function shorter than 16 bytes can't be redirected. The
redirects are made after the PAC nop pass and the `Kernel` > `Patch`
entries, so a redirect replaces whatever those wrote in the function's
first 16 bytes. The kext's function takes the same arguments and returns
what the function would.

The kext's function can run long before the kernel starts the kext. As the
kernel sets up its memory, it rebases and signs the pointers of the
Auxiliary KC and maps its code executable. That comes before it starts
another CPU or a driver and before it mounts the root volume. From then on
a redirected function's callers can jump to the kext. Only once early user
space runs does the kernel run the kext's C++ constructors and start
routine and match its personalities. So a function that is called before
then needs a target that does without them: it can use the kext's constants
and its variables as they are initialized in the file, and call the
kernel's functions
([code that runs before user space](how-to/add-a-kext.md#code-that-runs-before-user-space)).

Don't redirect a function the kernel calls before it has set up its
memory, such as `_kprintf`. The kext's pointers, its imports' addresses
among them, are not final until then, and a store to one breaks those the
kernel has yet to rebase.

Each redirect logs where it jumps:

```text
ambrosia: redirect __ZN12ExampleClass7examineEPv -> _example_examine at 0xfffffe0028a59000
```

A redirect whose `Identifier` names no entry, whose `Symbol` that entry
doesn't define, whose 16 bytes aren't all in that entry's code or hold
the start of another symbol, or whose `To` no placed kext exports stops
the boot with `boot failed: Kernel.Redirect <symbol> -> <to>: <why>`.

### Kernel > ExportVtableDiscriminators

An array of C++ vtable symbol strings, such as
`__ZTV25IOMobileFramebufferLegacy`. For each, Ambrosia reads the vtable's
per-slot pointer-authentication discriminators from the kernel collection
and records them in the device tree, for injected code that defines a
subclass of that class and must sign its inherited vtable slots.
Ambrosia names no class itself: the configuration names the symbols.
[The handover](internals/handover.md#vtable-discriminators) gives the
records' layout.

A slot's discriminator for a method the subclass implements is the one in
the vtable of the most-base class that has that slot. A class that declares
an inherited method pure again signs that slot of its own vtable with a
different discriminator, which callers do not use. So list the base classes'
vtables too, for example `__ZTV19IOMobileFramebuffer` beside
`__ZTV25IOMobileFramebufferLegacy`, and take each slot from the most-base
table that has it.

A symbol the kernel collection does not define stops the boot with
`boot failed: Kernel.ExportVtableDiscriminators names <symbol>, which the kernel collection doesn't define`.

### Graphics > Driver

A string: the path in the bundle of a graphics driver module to start, an
ELF file in the format [graphics drivers](graphics-drivers.md) describes.
Ambrosia loads it and calls it once, after it reads the configuration and
before it reads the guest's disks. The module sets up a display, on which
Ambrosia then shows its log, and which it hands to the kernel. Without a
driver the log goes only to the UART.

If the module finds no device it drives, the boot goes on without a
console. If the loader refuses the file, the boot stops with
`bad graphics driver <path>: ...`.

### Graphics > DisplayNode

The names of the device tree nodes that Ambrosia adds under `/arm-io` for
the displays the driver module's device drives, for a kernel display
driver to attach to: a string, display 0's node, or an array of strings,
one for each display, display 0's first. Set it only when the
configuration also adds that driver, as a kext under `Kernel` > `Add`.

```xml
<key>Graphics</key>
<dict>
  <key>Driver</key>
  <string>Drivers/example.elf</string>
  <key>DisplayNode</key>
  <string>example-display0</string>
</dict>
```

Each node has two properties: `name`, its name, and `device_type`,
`display-subsystem`. macOS's IOMobileFramebuffer framework counts the
`display-subsystem` nodes under `/arm-io` the first time a process asks
for a display. A process that counts none never looks for a framebuffer
driver, and one that counts some waits up to 30 seconds for as many
framebuffer services as it counted. WindowServer asks before any added
kext starts, so a kext's own node comes too late for it. With the nodes in
the tree from the start, WindowServer finds the displays once the kext
publishes a framebuffer for each.

Ambrosia adds the nodes only when the module drives a display. The module
says how many displays its device drives
([graphics drivers](graphics-drivers.md#the-framebuffer)), and Ambrosia
adds a node for each of them, in order, as far as the names go. Names past
the device's number of displays get no node, so no process waits for a
display the device doesn't have, and one configuration can name nodes for
as many displays as the device can have:

```xml
<key>DisplayNode</key>
<array>
  <string>example-display0</string>
  <string>example-display1</string>
  <string>example-display2</string>
  <string>example-display3</string>
</array>
```

Ambrosia logs each node it adds. With that array and a device that drives
two displays:

```text
ambrosia: display node /arm-io/example-display0, a display-subsystem
ambrosia: display node /arm-io/example-display1, a display-subsystem
```

When the device drives more displays than the configuration names, the
named ones get nodes, the rest none, and Ambrosia logs it:

```text
ambrosia: graphics driver: 4 displays, but Graphics.DisplayNode names nodes for only 2
```

Each name must not be empty or hold a `/`, and an array must not be
empty, or the boot stops with
`bad configuration: config.plist: Graphics.DisplayNode is empty or holds a /`,
or, for the second name of an array,
`bad configuration: config.plist: Graphics.DisplayNode[1] is empty or holds a /`.
A name given twice stops the boot with
`bad configuration: config.plist: Graphics.DisplayNode names <name> twice`.
A name `/arm-io` already has stops the boot with
`boot failed: /arm-io already has a node with display <i>'s name in Graphics.DisplayNode`,
where `<i>` is the display's number, 0 for the first.

## Errors

A bundle or configuration Ambrosia can't use stops the boot before the
disks are read, with one of these lines. `ambrosia-bundle check` finds
the same problems on the host, with the firmware's own parsers.

- `bad configuration bundle: the archive member at byte <n> has no newc header`,
  `... runs past the end of the bundle's space` or
  `... has a path that is not UTF-8`: the archive member at byte offset `<n>`
  is not one Ambrosia reads.
- `bad configuration: <file> doesn't parse as a property list: <why> at byte <n>`:
  `config.plist` or a kext's Info.plist, `<file>`, is not an XML property
  list Ambrosia reads. Parsing stopped at byte offset `<n>`.
- `bad configuration: config.plist: its top level is not a dictionary`.
- `bad configuration: <file>: <key> is missing or has the wrong type`: a
  required key is missing, or a key has the wrong type. `<key>` is the
  key's path, such as `Kernel.Add[0].BundlePath`, and `<file>` is
  `config.plist` or a kext's Info.plist, such as
  `Kexts/Hello.kext/Contents/Info.plist` for its `CFBundleIdentifier`.
- `bad configuration: config.plist: CsrActiveConfig is <value>, but the SIP flags are 32 bits`:
  the value is negative or larger than that.
- `bad configuration: config.plist: Kernel.Patch[<i>]: Find is empty or not as long as Replace`.
- `bad configuration: config.plist: Graphics.DisplayNode is empty or holds a /`,
  or `Graphics.DisplayNode[<i>]` for a name in an array: a node name is
  empty or holds a `/`, or the array is empty.
- `bad configuration: config.plist: Graphics.DisplayNode names <name> twice`.
- `bad configuration: config.plist: Kernel.Add names two kexts whose CFBundleIdentifier is <id>`:
  two enabled entries of `Kernel` > `Add` name kexts with one identifier.
- `bad configuration: config.plist: Kernel.Add sets Early for <id> but not for <library>, which its OSBundleLibraries names`:
  the early kext `<id>` needs the kext `<library>` of the same
  configuration, which must be early too.
- `bad configuration: <path>/Contents/Info.plist: CFBundleIdentifier holds a NUL character, which would end the kext's name in the Auxiliary KC`.
- `bad configuration: config.plist: Kernel.Add names <path>, but the bundle has no <path>/Contents/Info.plist`:
  the kext's `BundlePath` is not a kext in the bundle.
- `bad configuration: the bundle has no <path>, which a kext's CFBundleExecutable names`:
  a kext's executable is not at `Contents/MacOS/<name>` in its bundle.
- `bad configuration: <path>/Contents/Info.plist names no CFBundleExecutable; Ambrosia places only kexts with an executable`:
  the kext has no code. Ambrosia doesn't carry a kext of personalities
  alone.
- `bad configuration: config.plist: Graphics.Driver names <path>, but the bundle has no such file`.
