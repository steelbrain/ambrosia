# Changelog

Every release of Ambrosia, newest first. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions
follow [Semantic Versioning](https://semver.org/spec/v2.0.0.html). Each
release's image is published with the release.

## Unreleased

- A configuration in which an early kext's `OSBundleLibraries` names a kext
  of the same configuration that isn't early stops the boot with
  `Kernel.Add sets Early for <id> but not for <library>, ...`, and
  `ambrosia-bundle` refuses it. Neither checked this before
  ([docs/configuration.md](docs/configuration.md#kernel--add)).

## 0.1.7 - Fast counters and universal kexts

- On a hypervisor that keeps the guest's pointer authentication keys, one
  that answers the kernel's own calls for them, Ambrosia leaves the kernel's
  calls and its reset vector as they are. The log then has the line
  `the hypervisor keeps the PAC keys: ...`. HVF's public API and TCG refuse
  the calls, and nothing changes there
  ([docs/boot-process.md](docs/boot-process.md#who-keeps-the-keys)).
- A kext whose executable is a universal binary, as Xcode builds a kext for
  Intel and Apple silicon Macs, is placed from its arm64e slice, where the
  boot stopped with `the executable is not a 64-bit little-endian Mach-O`
  and `ambrosia-bundle` asked for `lipo -thin arm64e`. One without an
  arm64e slice stops the boot with
  `the executable is a universal binary with no arm64e slice`
  ([docs/configuration.md](docs/configuration.md#kernel--add)).
- On a machine whose counter runs faster than a Mac's 24 MHz, as KVM's does
  on a host that counts at 1 GHz, the kernel now counts at 24 MHz. macOS
  relies on that rate: at 1 GHz it played no sound, and Swift's sleeps ended
  at once. The log then has the line `the counter runs at <n> Hz: ...`
  ([docs/boot-process.md](docs/boot-process.md#a-counter-faster-than-a-macs)).
  It was run with a counter of 1 GHz on a hypervisor of an x86-64 host, with
  macOS 14.6.1, 26.6.2 and 27.3, and 15.6.1 to its login screen. It was not
  run under KVM. At 24 MHz nothing changes.
- `Early`, new in 0.1.6, has since been booted with macOS 27.3 under
  Hypervisor.framework.

## 0.1.6 - Kexts that start before user space

- `Early` in an entry of `Kernel` > `Add` has the kernel register that kext
  with its own, before user space, instead of once macOS's `kernelmanagerd`
  has checked the kexts on the disk. Under emulation that took over a
  minute, longer than WindowServer waits for a display. The entry's kext
  stays in the Auxiliary KC, and SIP stays on. An `Early` key stopped the
  boot before ([docs/configuration.md](docs/configuration.md#kernel--add)).
- `Early` was booted under emulation with macOS 14, 15 and 26, and on a Mac
  under Hypervisor.framework with macOS 14. It has not been run with
  macOS 27, or under KVM. A bundle without the key boots as it did.

## 0.1.5 - The boot logo and SIP flags

- A guest with a display boots with the Apple logo on the screen, as a Mac
  does. Ambrosia's log is no longer drawn before it: a boot that stops, or
  finds no logo, draws the log so far. The picture is macOS's own, from the
  guest's Preboot volume; without one the log gains the line
  `no boot logo: ...`
  ([docs/boot-process.md](docs/boot-process.md#the-boot-logo)).
- On a display of 1600 rows or more the kernel draws its progress bar at
  scale 2, the size macOS's first picture has it in. It was half as large.
- `CsrActiveConfig` in `config.plist` gives the guest its SIP flags, the
  number OpenCore's `csr-active-config` holds, for a guest that is to run
  with SIP off: `0x7f` turns it off. SIP stays on without the key. The log
  gains the line `SIP flags <flags>, from CsrActiveConfig`
  ([docs/configuration.md](docs/configuration.md#csractiveconfig)).
- A guest whose LocalPolicy has `sip1` or `sip2`, the flags for an
  unauthenticated root volume and for a writable kernel text, gets them in
  the device tree as 32-bit booleans. Ambrosia wrote one byte, on which the
  kernel panics before its first log line
  ([docs/boot-process.md](docs/boot-process.md#the-device-tree)).

## 0.1.4 - PAC keys, the timebase and redirects

- The device tree gives each CPU the generic timer's own frequency, from
  `CNTFRQ_EL0`, where it had the template's 24 MHz whatever the machine's
  timer counted at. On a 1 GHz timer the guest's clock ran about 42 times
  too fast. The log's second line ends with the frequency, as
  `timebase <n> Hz`
  ([docs/machine.md](docs/machine.md#a-build-without-hvf-and-the-generic-timer-under-tcg)).
- Each CPU the kernel starts sets the boot CPU's pointer authentication keys
  itself, with code Ambrosia writes into the kernel's reset vector. The VMM
  no longer has to start a CPU on the keys of the CPU that started it, so
  every CPU comes up where PSCI's `CPU_ON` is the host kernel's or stock
  QEMU's. The log gains the line
  `PAC keys set at the reset vector, <address>`, and a kernel with another
  vector stops the boot with a line that says so
  ([docs/boot-process.md](docs/boot-process.md#the-other-cpus-keys)).
- The boot checks that RAM answers at both ends of the range it takes for
  RAM, and on a machine without RAM there, such as a `vmapple` that keeps
  RAM at 0x70000000, stops with `no RAM at <address>: ...` before it writes
  RAM. Such a boot used to run on until the kernel touched the missing RAM
  ([docs/machine.md](docs/machine.md#ram-at-4-gib-and-a-pcie-window-below-it)).
- `Kernel` > `Redirect` sends a kernel collection function's callers to a
  placed kext's function, with a jump in place of the function's first
  instructions. The jump works before user space too, from the time the
  kernel has set up its memory
  ([docs/configuration.md](docs/configuration.md#kernel--redirect)).
- Two enabled kexts under `Kernel` > `Add` with one `CFBundleIdentifier`
  stop the boot with a configuration error, and `ambrosia-bundle` refuses
  them, since the kernel holds one kext by a name
  ([docs/configuration.md](docs/configuration.md#kernel--add)).
- A kext whose `CFBundleIdentifier` holds a NUL character, as a byte or as
  `&#0;`, stops the boot with
  `bad configuration: <path>/Contents/Info.plist: CFBundleIdentifier holds a NUL character, which would end the kext's name in the Auxiliary KC`,
  and `ambrosia-bundle` refuses it, where the boot stopped later with
  `kext <id>: the Auxiliary KC has no fileset entry for it`
  ([docs/configuration.md](docs/configuration.md#kernel--add)).
- An entry under `Kernel` > `Add` with an `Early` key stops the boot with
  `config.plist: Kernel.Add[<i>] has an Early key, but Ambrosia places every kext in the Auxiliary KC and has no Early`,
  and `ambrosia-bundle` refuses it, so that a kext meant to start before
  user space doesn't start later with nothing said
  ([docs/configuration.md](docs/configuration.md#kernel--add)).
- An APFS container whose latest checkpoint's superblock gives more blocks
  than its GPT partition holds stops the boot with
  `APFS: bad superblock: block count <n> is more than the partition's <m> blocks`,
  so no read leaves the partition. A partition entry from LBA 0 to the
  last LBA stops the boot with
  `the <kind> partition holds 2^64 sectors, more than a sector count holds`
  ([docs/boot-process.md](docs/boot-process.md#reading-the-boot-objects)).
- An APFS error's line names where the reader was: the container, its
  Preboot volume, or the path being looked up, listed or read, as in
  `/<group>/boot/active in the main container's Preboot volume: APFS: ...`
  ([docs/how-to/troubleshoot-a-boot.md](docs/how-to/troubleshoot-a-boot.md#when-the-boot-stops)).
- A container without exactly one volume of a role the boot needs stops
  the boot with a line that names the container and says whether it has
  none or how many, as `the main container has no System volume` or
  `the iBoot system container has 2 Preboot volumes, not one`
  ([docs/how-to/troubleshoot-a-boot.md](docs/how-to/troubleshoot-a-boot.md#when-the-boot-stops)).
- An executable segment of the kernel collection, or a segment of an entry
  a patch names, that isn't all within the unpacked collection stops the
  boot with a line that names it, such as
  `the kernel collection's segment <name> is not within its unpacked bytes`,
  rather than skipping it
  ([docs/how-to/troubleshoot-a-boot.md](docs/how-to/troubleshoot-a-boot.md#when-the-boot-stops)).
- A kext whose placed segment's file offset isn't its address, whose placed
  segment isn't on a 4 KiB boundary, or whose chained fixup slot isn't
  4-byte aligned stops the boot with a line that names the segment or
  slot, rather than being placed at wrong addresses
  ([docs/configuration.md](docs/configuration.md#kernel--add)).
- Placing a kext leaves alone the words its `LC_DATA_IN_CODE` marks as
  data, where re-encoding the `adrp`s rewrote any data word with an
  `adrp`'s bits
  ([docs/internals/replacing-iboot.md](docs/internals/replacing-iboot.md#the-auxiliary-kernel-collection)).
  A data-in-code range that runs past the end of the executable stops the
  boot with
  `kext <id>: the executable's data-in-code range at <offset>, <n> bytes long, runs past its end`,
  and `ambrosia-bundle` refuses it
  ([docs/configuration.md](docs/configuration.md#kernel--add)).
- A kext whose header's `sizeofcmds` isn't what its load commands take
  stops the boot with
  `kext <id>: the executable's header gives its load commands <n> bytes, but they take <m>`,
  and `ambrosia-bundle` refuses it. One whose commands took more stopped
  later, with a line about the kernel collection, and one that gave more
  was placed as it was
  ([docs/configuration.md](docs/configuration.md#kernel--add)).
- A kext whose executable has an `LC_UNIXTHREAD` or `LC_FILESET_ENTRY`
  load command stops the boot with
  `kext <id>: the executable has an <command> load command, which a kext doesn't have`,
  and `ambrosia-bundle` refuses it, since the static linker writes neither
  in a kext. One whose arm64 thread command was too short for its state or
  gave an entry point in none of its placed segments, or whose fileset
  entry's name lay past the command, stopped later with a line about the
  kernel collection, and any other was placed
  ([docs/configuration.md](docs/configuration.md#kernel--add)).
- A kext whose executable has two segments with contents whose bytes
  overlap in the file stops the boot with
  `kext <id>: segments <name> and <name> overlap in the executable`, and
  `ambrosia-bundle` refuses it. Such a kext was placed, each segment copied
  from the shared bytes, and where two started at one file offset the
  handover gave the kext a size other than its segments' span
  ([docs/configuration.md](docs/configuration.md#kernel--add)).
- A kext with a segment that takes memory but has no bytes in the file
  stops the boot with
  `kext <id>: segment <name> takes <size> bytes of memory but has no contents in the executable; Ambrosia places only segments with contents`,
  and `ambrosia-bundle` refuses it. The Auxiliary KC gave such a segment no
  memory: a chained fixup into it stopped the boot, but an `adrp` into it
  was left pointing outside the kext, and where its file offset was a
  placed segment's, the kext's header gave it that segment's address
  ([docs/configuration.md](docs/configuration.md#kernel--add)).
- A kernel collection one of whose members has a `sizeofcmds` that runs
  past the end of the collection, load commands that run past its
  `sizeofcmds`, or an `LC_SYMTAB` too short for its fields stops a boot
  that reads the collection's symbols, for `Kernel` > `Add`, `Redirect` or
  `ExportVtableDiscriminators`, with
  `the kernel collection can't be read: a load command, symbol or name runs past the end of its header or file`,
  where the member's `sizeofcmds` wasn't read and its symbols were read
  from the bytes past its commands. An `LC_UUID` too
  short to hold its 16 bytes is passed over, where the bytes past it were
  taken for the collection's identity; with no other, a boot with kexts
  stops with
  `can't build the Auxiliary KC: the kernel collection has no LC_UUID`.
- A kext executable built for another architecture than arm64e stops the
  boot with `kext <id>: the executable is built for <arch>, not arm64e`
  ([docs/configuration.md](docs/configuration.md#kernel--add)).
- A layout that doesn't fit stops the boot with a line that says what
  runs into what, with its addresses, as
  `the layout doesn't fit: the kernel collection ends at <address>, past <address>, ...`;
  RAM that can't hold a part of the layout, and an Auxiliary KC prelink
  info with no room for the kexts' entries, each have a line of their own.
  One line covered all of these
  ([docs/how-to/troubleshoot-a-boot.md](docs/how-to/troubleshoot-a-boot.md#when-the-boot-stops)).
  A restore boot checks that its kernel collection ends below the bundle
  before it unpacks it, as the installed boot does, where it unpacked it and
  stopped later with the line for the ramdisk's end.
- NVRAM that can't be used stops the boot with a line that says why: the
  template's `/product/util` `regions` are missing or list no NVRAM
  region, or the region has no valid bank, with the check each bank fails,
  as `no bank of the NVRAM region is valid: bank 0 has no nvram header, bank 1 fails its checksum`
  ([docs/how-to/troubleshoot-a-boot.md](docs/how-to/troubleshoot-a-boot.md#when-the-boot-stops)).
- A manifest that doesn't parse stops the boot with a line that names it,
  `the boot manifest doesn't parse: ...` or
  `the LocalPolicy's manifest doesn't parse: ...`, where one line named
  both.
- A restore boot doesn't write over the ramdisk's loader object before it
  unpacks the ramdisk from it. On a guest whose RAM ended less than about
  5 MiB past the object, the carveouts at the top of RAM landed on it; such
  a guest now stops with
  `RAM the boot may write doesn't hold <what> where the layout puts it`,
  naming the first carveout that would have landed on it
  ([docs/restore.md](docs/restore.md#the-restore-bundle)).
- RAM that doesn't start on a 32 MiB boundary stops the boot with
  `RAM starts at <address>, which is not on a 32 MiB boundary, so its first 32 MiB are not one of the blocks the kernel maps itself in`,
  where the layout took RAM's first 32 MiB for one of the kernel's blocks
  without a check
  ([docs/boot-process.md](docs/boot-process.md#the-memory-layout)).
- A boot manifest without a `CHIP` or `BORD`, or with one that isn't the
  machine's, 0xfe00 and 0x20 on vmapple, stops the boot with
  `the boot manifest has no <property>, so it names no machine it was personalized for`
  or
  `the boot manifest's <property> is <value>, not the machine's <value>, so it was personalized for another machine`,
  where `/chosen` took the manifest's value, or vmapple's where it had none
  ([docs/boot-process.md](docs/boot-process.md#the-device-tree)).
- A kext under `Kernel` > `Add` whose Info.plist names no
  `CFBundleExecutable` stops the boot with
  `<path>/Contents/Info.plist names no CFBundleExecutable; Ambrosia places only kexts with an executable`,
  and `ambrosia-bundle` refuses it, where such a kext was read and then
  dropped with nothing said
  ([docs/configuration.md](docs/configuration.md#kernel--add)).
- `ambrosia-bundle` warns of each key of `config.plist` the firmware
  doesn't read, such as a misspelt one, by its key path; the firmware still
  ignores such keys
  ([crates/ambrosia-bundle/README.md](crates/ambrosia-bundle/README.md)).

## 0.1.3 - Restore boot and multiple displays

- A graphics device can drive more than one display. Revision 2 of the
  graphics driver interface lets a module say how many displays its device
  drives, in the framebuffer's `displays`, the word that was `reserved` in
  revision 1; a revision 1 module, which leaves it zero, drives one.
  `Graphics` > `DisplayNode` takes an array of node names as well as one
  name, display 0's first, and Ambrosia adds a `/arm-io` node for each
  display the device drives, as far as the names go. Names past the
  device's number of displays get no node, so one configuration serves a
  device with any number of displays up to the names it gives. A
  `/arm-io` node already named as a display's now stops the boot with
  `/arm-io already has a node with display <i>'s name in Graphics.DisplayNode`
  ([docs/graphics-drivers.md](docs/graphics-drivers.md#the-framebuffer),
  [docs/configuration.md](docs/configuration.md#graphics--displaynode)).
- A restore bundle boots the installer's restore OS instead of the installed
  system. When the bundle in RAM holds the restore objects — a restore
  kernelcache, device tree and trust cache, the AP ticket, the LocalPolicy,
  the nonce and the boot arguments, with the ramdisk on its own loader object
  — Ambrosia places them as iBEC would, with the trust cache below the
  collection and the ramdisk below the end of the kernel's data, names the
  ramdisk `RAMDisk` in the device tree's memory map so the kernel mounts it as
  `md0`, reads the guest's NVRAM from the aux disk, and enters the restore
  kernel. It applies no configuration on this path. A restore boot needs a
  machine with a USB device controller ([docs/restore.md](docs/restore.md)).
- A `Kernel` > `Patch` can carry an `Expect`, the number of matches it must
  replace. The boot stops, with `Kernel.Patch for <id> replaced <n>
  matches, not the <expect> it requires`, when the patch replaces a
  different number, so a patch that must land fails loudly on a kernel
  collection it no longer fits rather than booting unpatched. Without
  `Expect`, a patch that matches nothing still doesn't stop the boot.

## 0.1.2 - macOS 27.2.1

- macOS 27.2.1 (26B131) guests boot under HVF and under TCG with SIP
  enabled, and with kexts added.
- The boot arguments are written in both of XNU's layouts. The 12.6 and
  13.6 kernels read 736 bytes. The kernels from 14.6.1 on read 1152 bytes,
  with a 1024-byte command line, so their `bootFlags` and `memSizeActual`
  lie at 1136 and 1144. Ambrosia wrote only the shorter layout, and the
  27.2.1 kernel, which compares `memSizeActual` with `/chosen/dram-size`,
  read 0 and panicked with `inconsistent DRAM size reported by iBoot`.
  `memSizeActual` is now all of RAM, the value `/chosen/dram-size` has.
- A boot directory without `System/Library/Caches/apticket.der` boots:
  Ambrosia takes the boot manifest from the `apticket.*.im4m` in
  `/<group>/restore/` whose SHA-384 is the boot directory's name, and logs
  which file it read. The Preboot volume keeps a copy of the manifest
  there, and a disk built without macOS's installer, such as one macOS
  27.2.1 (26B131) guest image, can have only that copy.
- A `Kernel` > `Patch` on `com.apple.kernel` applies. It stopped the boot
  with
  `the kernel collection can't be read: its entry point is in no segment`:
  reading the kernel member to patch it checked the member's own
  `LC_UNIXTHREAD`, whose address is in none of its segments in the
  collections of macOS 14.6.1, 15.6.1, 26.6.2 and 27.0.1. Only the
  collection's entry point is checked now.
- The graphics driver interface's rule for device registers is the one the
  CPU has: each access one load or store of one general-purpose register,
  with no writeback, which the CPU reports to the hypervisor with a
  syndrome. The docs said a volatile access was enough, but a compiler may
  make one a pre- or post-indexed load, which a VMM must decode itself:
  QEMU on KVM, without such a decoder, injects an abort, which stops the
  boot in the module. The example module makes its accesses in inline
  assembly, in `src/mmio.rs`, the firmware makes its own the same way, and
  the docs show it in C.

## 0.1.1 - Automatic Release by CI

- CI builds and publishes each release. Pushing a tag `vX.Y.Z` builds the
  release on Linux and on macOS, checks that both machines built the same
  bytes, and creates the tag's GitHub release with this changelog's section
  as its notes and `ambrosia-X.Y.Z.zip` attached.
- Each release is one zip, `ambrosia-X.Y.Z.zip`, holding the image, its
  `SHA256SUMS`, the third-party license notices, the commit it was built
  from and Ambrosia's license texts. `scripts/internal/release-zip.sh`
  builds it, the same bytes on any host, so a downloaded zip can be checked
  by rebuilding it from its tag.

## 0.1.0 - Initial release

- Boots arm64 macOS on QEMU's `vmapple` machine in place of AVPBooter, with
  iBoot never running: guests of 12.6, 13.6, 14.6.1, 15.6.1, 26.6.2 and
  27.0.1 boot under HVF, and of 13.6 to 27.0.1 under TCG, with SIP enabled
  and no boot arguments.
- Reads the guest's disks through the machine's firmware disk interface,
  with read-only GPT and APFS readers, and unpacks the boot objects from
  their Image4 containers.
- Writes the device tree from the guest's own template and the kernel's
  boot arguments as iBoot does, for the devices the machine has.
- Sets the pointer authentication keys for the kernel and every process,
  and turns into `nop`s the loops where macOS 14 and later spin when the
  hypervisor refuses their pointer authentication calls.
- Adds kexts named in a configuration bundle in an Auxiliary kernel
  collection it builds in memory, which the kernel starts with SIP on, and
  records where each went under `/chosen/ambrosia` for injected code.
- A configuration bundle, loaded by QEMU at `0x120000000`, whose
  `config.plist` sets boot arguments, adds kexts, patches kernel collection
  entries, exports vtable discriminators and names a graphics driver
  module.
- `ambrosia-bundle`, which builds and checks configuration bundles.
- The graphics driver module interface, revision 1, with an example module
  for QEMU's `bochs-display` that shows the boot's log as an early console.
- A log of each step on the machine's UART, and an error line that names
  the problem when the boot can't go on.
- `scripts/run-guest.sh`, which boots a guest from a VM directory and an
  ECID.
- A reproducible build: a commit builds the same image on any host, and
  `make verify-release` checks a release against its commit.
