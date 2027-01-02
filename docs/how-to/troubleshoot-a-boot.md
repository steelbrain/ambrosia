# Reading the boot log and troubleshooting a boot

Ambrosia logs each step of the boot to the machine's UART.
`scripts/run-guest.sh` prints it to the terminal, or writes it to a file
with `-s FILE`. On a guest with a display the screen shows the log too, once
the boot stops. This page explains what a normal log says, each error that
stops the boot, and what to look at when a guest doesn't come up.

## A normal boot

A plain 27.0.1 guest's log, with the guest's identifiers replaced:

```text
ambrosia: Ambrosia 0.1.7
ambrosia: 4 CPUs, RAM 0x100000000-0x300000000, ECID 0x<ECID>, timebase 24000000 Hz
ambrosia: macOS <volume group UUID>, boot objects <manifest hash>
ambrosia: NVRAM bank 1 of 2, generation 260
ambrosia: NVRAM has no RTC offset: set it to zero
ambrosia: kernel collection: 216 entries, 0x4dac000 bytes at 0x100a70000
ambrosia: 19 PAC spins made nops
ambrosia: PAC keys set at the reset vector, 0x103920000
ambrosia: physBase 0x100000000 virtBase 0xfffffe0020000000 top 0x1058b0000 memSize 0x1ffb38000 slide 0x19a6c000
ambrosia: entering the kernel at 0x103920480
```

Line by line:

1. The firmware's version.
2. What the machine's config block reports, the CPU count, the RAM range
   and the ECID, then the generic timer's frequency
   ([the machine](../machine.md#a-build-without-hvf-and-the-generic-timer-under-tcg)).
3. The macOS install found on the root disk, by its volume group, and the
   directory of its boot objects, named for its boot manifest's SHA-384.
4. The current NVRAM bank on the aux disk.
5. Only when NVRAM has no clock offset for `avp-rtc`: Ambrosia adds the
   offset for zero
   ([boot process](../boot-process.md#nvram-and-the-clock)).
6. The kernel collection, unpacked and placed.
7. How many of the kernel's PAC spins were made `nop`s. The 12.6 and 13.6
   kernels have none, and those of 14.6.1 to 27.2.1 have 19 each.
8. Where the other CPUs start, which now sets their keys
   ([boot process](../boot-process.md#the-other-cpus-keys)). On a
   hypervisor that keeps the guest's keys itself, one line that says so
   stands in place of this one and the last
   ([boot process](../boot-process.md#who-keeps-the-keys)).
9. The memory layout written into the boot arguments, and the kernel's
   slide.
10. The jump into the kernel.

Where the boot directory has no `System/Library/Caches/apticket.der`, the
boot manifest comes from the Preboot volume's `restore` directory, and a
line after the third says which file it was:
`boot manifest: /<group>/restore/<file>, whose SHA-384 names the boot directory`
([boot process](../boot-process.md#reading-the-boot-objects)).

A configuration bundle adds lines of its own:

- `configuration: <bytes> bytes, <n> kexts, <n> patches, graphics driver <path>`,
  after the second line;
- the graphics driver module's lines, and the early console's
  ([graphics drivers](../graphics-drivers.md#a-boot-with-the-example));
- `vtable-disc: ...` and `display node ...`, when the configuration asks
  for them, and `graphics driver: <n> displays, but Graphics.DisplayNode
  names nodes for only <m>` when the device drives more displays than the
  configuration names nodes for;
- `no boot logo: ...`, when there is a display and the guest's disk has no
  logo to show on it ([the boot logo](../boot-process.md#the-boot-logo));
- `SIP flags <flags>, from CsrActiveConfig`, when the configuration sets
  them;
- `patch for <identifier>: <n> replaced`, one for each patch;
- `AuxKC: ...` lines for the kexts it placed
  ([placing the kexts](../boot-process.md#placing-the-kexts));
- `redirect <symbol> -> <to> at <address>`, one for each redirect, where
  `<address>` is the run-time address the jump goes to
  ([redirects](../boot-process.md#redirects)).

## After the log ends

After `entering the kernel at ...` the serial port stays quiet: without
boot arguments macOS logs nothing there. The boot has worked when the guest
answers SSH, and `csrutil status` in it reports System Integrity Protection
enabled, unless the configuration's `CsrActiveConfig` turned it off:

```sh
ssh -p 10022 user@127.0.0.1 csrutil status
```

Under HVF that takes about 10 to 25 seconds from QEMU's start, and under
TCG one to two and a half minutes.

## Seeing the kernel's log

To see what macOS does after Ambrosia, boot with a bundle whose `BootArgs`
puts the kernel's log on the serial port:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
  <key>BootArgs</key>
  <string>serial=3 -v</string>
</dict>
</plist>
```

```sh
ambrosia-bundle create --config config.plist --output debug.cpio
scripts/run-guest.sh -e "$ECID" -f target/ambrosia.bin -b debug.cpio \
    -s serial.log path/to/vm
```

The kernel's log follows Ambrosia's in `serial.log`, panics included.

## When the boot stops

On an error Ambrosia logs one line, and the boot CPU halts. Nothing else
runs, and QEMU keeps running until it is stopped.

**The configuration.** These come before any disk is read.
[Configuration](../configuration.md#errors) explains each, and
`ambrosia-bundle check` finds the same problems on the host.

- `bad configuration bundle: ...`: the archive can't be read.
- `bad configuration: ...`: `config.plist` or a kext's Info.plist can't be
  read, a key is wrong, or a file it names isn't in the bundle. The error
  names the key's path or the file.
- `bad graphics driver <path>: ...`: the loader refused the driver module.

**The disks.** `can't read the boot objects: ...` means a disk couldn't be
read, or a partition, volume or file isn't where Ambrosia looks for it.

- `GPT: no header signature at LBA 1`: the root disk has no partition
  table. Check the order of the two `if=pflash` drives: the first is the aux
  disk, the second the root disk.
- `the disk has no single APFS partition`, or `... iBoot system container
  partition`: the root disk isn't a macOS disk, or holds more than one
  container of that kind. Ambrosia boots a disk with one macOS install.
- `the main container has no System volume`, or
  `... has <n> System volumes, not one`, or another container or role: the
  APFS container has no such volume, or more than one. The main container
  must have one System volume and one Preboot volume, and the iBoot system
  container one Preboot volume.
- `<where>: APFS: ...`: the APFS reader found something it can't read,
  such as a block that fails its checksum, a container larger than its
  partition, or an encrypted or compressed file. `<where>` names the
  container, `the main container` or `the iBoot system container`; its
  Preboot volume, as `the main container's Preboot volume`, when opening
  the volume failed; or the path being looked up, listed or read, as
  `/<group>/boot/active in the main container's Preboot volume`.
- `no NVRAM region: ...`: the guest's device tree template gives no NVRAM
  region on the aux disk: it has no `/product/util` `regions`, or they
  list no region 2.
- `the aux disk failed to read NVRAM: ...`: the aux disk couldn't be read
  where the template puts NVRAM. Check that the first `if=pflash` drive is
  the trimmed aux image, `aux.img.trimmed`.

**Laying out the kernel.** `boot failed: ...` means the boot objects were
read but couldn't be laid out:

- `Kernel.Patch names <id>, which is not an entry of the kernel collection`:
  a patch's `Identifier` names no entry of the kernel collection.
- `the kernel collection's segment <name> is not within its unpacked bytes`,
  or `the kernel collection's entry <id> has a segment <name> that is not
  within the collection's unpacked bytes`: an executable segment the PAC
  nop pass reads, or a segment of an entry a patch names, lies outside the
  collection. The kernel collection is damaged.
- `Kernel.Redirect <symbol> -> <to>: ...`: a redirect can't be made, for
  the reason the line gives: its entry, its symbol or its target is
  missing, or the jump wouldn't fit the function
  ([Kernel > Redirect](../configuration.md#kernel--redirect)).
- `kext <id>: ...`: the configured kext whose `CFBundleIdentifier` is
  `<id>` can't be placed, for the reason the line gives
  ([Kernel > Add](../configuration.md#kernel--add)).
- `can't build the Auxiliary KC: ...`: the kexts can't be placed together,
  such as when their chained fixups don't fit.
- `Kernel.ExportVtableDiscriminators names <symbol>, which the kernel collection doesn't define`:
  an exported vtable symbol isn't in the kernel collection.
- `the boot manifest doesn't parse: ...` or
  `the LocalPolicy's manifest doesn't parse: ...`: that manifest, as read
  from the disk, is not an IM4M Ambrosia can read.
- `the boot manifest has no <property>, so it names no machine it was personalized for`
  or
  `the boot manifest's <property> is <value>, not the machine's <value>, so it was personalized for another machine`:
  the boot manifest's `CHIP` or `BORD` is missing or isn't the machine's,
  0xfe00 or 0x20, so the manifest was not personalized for a vmapple
  guest. In a restore boot, the boot manifest is the bundle's
  `apticket.der`.
- `a CPU's timebase-frequency in the device tree template is <n> bytes long, not 4 or 8`:
  the guest's device tree has the property in a form Ambrosia can't write
  the timer's frequency in, so the guest's macOS needs a newer Ambrosia.
- `the counter runs at <n> Hz, and macOS expects 24 MHz: the kernel can't be made to count so, as ...`:
  the kernel's code isn't as Ambrosia knows it, so it is left as it is and
  told the counter's own rate. The boot goes on, but macOS may play no
  sound, and some of its programs may never rest
  ([boot process](../boot-process.md#a-counter-faster-than-a-macs)).
- `/arm-io already has a node with display <i>'s name in Graphics.DisplayNode`:
  `/arm-io` already has a node by the name `DisplayNode` gives display
  `<i>`, counting from 0.
- `the layout doesn't fit: ...`: the rest of the line says what runs into
  what. `the trust caches and the Auxiliary KC take <n> bytes, and the
  kernel collection must start above them in the same 32 MiB block` means
  the kexts are too large; place fewer. A line that the kernel's static
  memory or the kernel collection ends past an address means the guest's
  RAM is too small; give it more.
- `RAM starts at <address>, which is not on a 32 MiB boundary, so its first 32 MiB are not one of the blocks the kernel maps itself in`:
  the machine's RAM doesn't start where vmapple's does, at 4 GiB, or at
  another multiple of 32 MiB.
- `the page of the kernel's entry point, <address>, doesn't start with the reset vector that sets the other CPUs' pointer authentication keys`:
  the kernel's reset vector is not the branch and `nop`s Ambrosia writes
  the keys into ([boot process](../boot-process.md#the-other-cpus-keys)),
  so the guest's macOS needs a newer Ambrosia.
- `no RAM at <address>: the config block gives RAM <base>-<end>, but a word written there doesn't read back; the machine must give RAM at 4 GiB`:
  the machine has no RAM at one end of the range Ambrosia takes for RAM:
  from 4 GiB, as large as the config block says. A QEMU whose `vmapple`
  keeps RAM at 0x70000000, as stock QEMU's does, stops here. Run a QEMU
  whose `vmapple` gives RAM at 4 GiB ([the machine](../machine.md)).
- `RAM the boot may write doesn't hold <what> where the layout puts it`:
  the layout puts `<what>`, such as the device tree or the ramdisk, where
  RAM ends or where the firmware keeps the bundle and its heap, or, in a
  restore boot, where the ramdisk's loader object is. Give the guest more
  memory.
- `the Auxiliary KC's prelink info has no room for the kexts' entries`:
  the room Ambrosia reserved in the Auxiliary KC for the kexts' prelink
  entries, from their Info.plists' sizes, is too small for them. The
  reserve is meant to always fit, so this line points at Ambrosia.
- `the Boot KC's prelink info has no room for the early kexts' entries`:
  the Info.plists of the kexts marked `Early` are larger than what the
  kernel collection's list of kexts can take
  ([`Kernel` > `Add`](../configuration.md#kernel--add)). Shorten them, or
  mark fewer kexts.
- `no bank of the NVRAM region is valid: ...`: no bank of the aux disk's
  NVRAM region has an `nvram` header and a matching checksum. The line
  says which check each bank fails. `the NVRAM region's <n> bytes make <m>
  banks of under 0x20 bytes, ...` means the region is too small to hold
  them.

**Faults.** `exception N: ESR ... ELR ... FAR ...`, then the registers,
means the firmware or a driver module took an exception.
[Reading an exception](../../crates/firmware/README.md#reading-an-exception)
shows how to find the code at `ELR`. A data abort in a graphics driver
module, with a `FAR` in the ECAM or one of its device's BARs, can be an
access the VMM couldn't emulate
([accessing device registers](../graphics-drivers.md#accessing-device-registers)).
Under TCG, a `FAR` of `0x30240040` means the machine has no avp-rtc
([running under TCG](run-under-tcg.md#problems-you-may-meet)).
`panic: ...` means the firmware panicked, and says where.

## Checking that a kext started

When the configuration adds kexts, Ambrosia's log has an `AuxKC: kext ...`
line for each. Once the guest answers SSH, `kmutil` lists each one the
kernel loaded, and the kernel's log has the lines the kext wrote with
`IOLog`:

```sh
kmutil showloaded --bundle-identifier ai.aneesiqbal.ambrosia.example.hello
/usr/bin/log show --last boot --style syslog \
    --predicate 'process == "kernel" AND eventMessage CONTAINS "ai.aneesiqbal.ambrosia.example.hello"'
```

The log gives `kernel` as the sender of a kext's `IOLog` lines, so match on
the text the kext writes. Give `log` its full path: zsh, the default shell
on macOS, has a `log` builtin of its own. `dmesg` doesn't show the lines on
27.0.1. [Adding a kext](add-a-kext.md#checking-the-guest) shows the output
for the example kext.

## When the guest doesn't come up

The log ends with `entering the kernel at ...`, but SSH never answers.

- **The log starts again.** With no boot arguments a kernel panic shows
  only as a reset: the guest reboots, and Ambrosia's lines appear again.
  Boot with `serial=3 -v` ([above](#seeing-the-kernels-log)) to read the
  panic.
- **The kernel's log stops at launchd's `(keystore-init) Doing boot task`,**
  with no panic. A kext of the configuration may drive a device that macOS
  needs by then, such as the aux disk. The kernel registers the
  configuration's kexts only later, unless they set `Early`, so set it for
  that kext ([code that runs before user
  space](add-a-kext.md#code-that-runs-before-user-space)).
- **SSH is refused or times out.** Check that Remote Login is on in the
  guest, and that you connect to the port `-p` gave, 10022 by default.
- **The guest has no network on some boots.** A machine that offers
  virtio-net with a control queue leaves about one boot in ten of 26.6.2 or
  27.0.1 without a network
  ([the machine](../machine.md#virtio-net-without-its-control-queue)).
- **A macOS 27 guest hangs.** macOS 27 never starts a virtio device whose
  capabilities are linked from high offsets to low, so the machine's
  virtio devices must link them in ascending order
  ([the machine](../machine.md#the-rest)).
- **Under TCG**, see
  [running under TCG](run-under-tcg.md#problems-you-may-meet) for SME and
  the DMA config doorbell.

## Known behavior

- **No desktop.** A guest runs its services and answers SSH, but
  WindowServer waits for a Metal device it has a driver for, so the login
  session never starts.
- **13.6's clock.** 13.6 has no `avp-rtc` driver, and its timed sets the
  clock back to the disk's last write on each boot, until it reaches a time
  server. Later builds keep calendar time through `avp-rtc`.
