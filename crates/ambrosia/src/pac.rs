//! The changes that let the kernel run on the firmware's pointer
//! authentication keys, where the hypervisor doesn't keep the guest's.
//!
//! **The PAC spins.** A vmapple kernel asks the hypervisor to manage its
//! pointer authentication keys with `hvc #0`. Hypervisor.framework's public
//! API fails those calls, and from macOS 14 on the kernel then spins:
//! `hvc #0; cbnz x0, .`. Replacing each spin with a `nop` lets the kernel run
//! on the keys the firmware set, as macOS 13's kernel does
//! (docs/boot-process.md, "The PAC nop pass").
//!
//! **The other CPUs' keys.** The kernel starts each other CPU through PSCI at
//! its reset vector, and never writes the key registers there either. The
//! vector's first instruction branches over the padding that keeps the
//! exception vectors after it in place, so code that sets the keys fits in
//! that padding (docs/boot-process.md, "The other CPUs' keys").

const HVC_0: u32 = 0xd400_0002;
const CBNZ_X0_SELF: u32 = 0xb500_0000;
const NOP: u32 = 0xd503_201f;
const ISB: u32 = 0xd503_3fdf;

/// The page the reset vector is in, which the entry point is in too: XNU
/// places `_start` so that a boot loader finds the vector from it, at
/// `_start & !0xfff`.
pub const RESET_PAGE: usize = 0x1000;

/// Where the reset vector's first exception vector is, which ends the
/// padding after its first instruction.
const FIRST_VECTOR: usize = 0x200;

/// The instructions [`set_keys_at_reset`] writes: an `adr`, an `ldp` and two
/// `msr`s for each of the five keys, an `isb` and a `b`.
const KEY_CODE: usize = 1 + 5 * 3 + 2;

/// The words it writes: the instructions, then the keys.
const KEY_WORDS: usize = KEY_CODE + 10 * 2;

/// Turns every `cbnz x0, .` that directly follows an `hvc #0` in `code` into
/// a `nop`, and gives how many it changed. `code` starts on an instruction;
/// bytes past its last whole word are left as they are.
pub fn skip_spins(code: &mut [u8]) -> usize {
    let mut n = 0;
    let mut prev = 0;
    for word in code.as_chunks_mut::<4>().0 {
        let w = u32::from_le_bytes(*word);
        if w == CBNZ_X0_SELF && prev == HVC_0 {
            *word = NOP.to_le_bytes();
            n += 1;
        }
        prev = w;
    }
    n
}

/// Makes the reset vector in `page`, the kernel's [`RESET_PAGE`], set the
/// five pointer authentication keys `keys`, IA, IB, DA, DB and GA, each as
/// its low then its high half, before the kernel's own reset code runs. That
/// code reads nothing the CPU was started with, so this may use x0 to x2.
///
/// The vector starts with a branch to the reset code, then `nop`s up to its
/// first exception vector. Both are checked, so that nothing else is
/// overwritten: false says the page holds something else, and is unchanged.
#[must_use]
pub fn set_keys_at_reset(page: &mut [u8], keys: &[u64; 10]) -> bool {
    let Some(vector) = page.get_mut(..FIRST_VECTOR) else {
        return false;
    };
    let words = vector.as_chunks_mut::<4>().0;
    let first = u32::from_le_bytes(words[0]);
    // An unconditional `b` forward, past the exception vectors.
    let ahead = (first & 0x03ff_ffff) as usize;
    if first >> 26 != 0b00_0101
        || !(FIRST_VECTOR / 4..RESET_PAGE / 4).contains(&ahead)
        || words[1..].iter().any(|w| *w != NOP.to_le_bytes())
    {
        return false;
    }
    let mut code = [0u32; KEY_WORDS];
    // adr x0, keys
    code[0] = 0x1000_0000 | (KEY_CODE as u32) << 5;
    for (i, c) in code[1..1 + 5 * 3]
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .enumerate()
    {
        // The key registers are s3_0_c2_c1_0 to s3_0_c2_c3_1, two for each
        // key, four to a CRm.
        let msr = |half: usize| {
            let (crm, op2) = (1 + i / 2, 2 * (i % 2) + half);
            0xd518_2000 | (crm as u32) << 8 | (op2 as u32) << 5 | (1 + half as u32)
        };
        // ldp x1, x2, [x0], #16; msr <key>lo_el1, x1; msr <key>hi_el1, x2
        *c = [0xa8c1_0801, msr(0), msr(1)];
    }
    code[KEY_CODE - 2] = ISB;
    // b <the reset code>
    code[KEY_CODE - 1] = 0x1400_0000 | (ahead - (KEY_CODE - 1)) as u32;
    for (c, k) in code[KEY_CODE..].as_chunks_mut::<2>().0.iter_mut().zip(keys) {
        *c = [*k as u32, (k >> 32) as u32];
    }
    for (w, c) in words.iter_mut().zip(code) {
        *w = c.to_le_bytes();
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_spins_after_hvc() {
        let words = [HVC_0, CBNZ_X0_SELF, CBNZ_X0_SELF, NOP, HVC_0, CBNZ_X0_SELF];
        let mut code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        assert_eq!(skip_spins(&mut code), 2);
        let back: Vec<u32> = code
            .chunks(4)
            .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
            .collect();
        assert_eq!(back, [HVC_0, NOP, CBNZ_X0_SELF, NOP, HVC_0, NOP]);
    }

    /// A reset vector as XNU lays it out: a branch to the reset code at
    /// 0x400, `nop`s, an exception vector that spins, and the entry point.
    fn reset_page() -> Vec<u8> {
        let mut page: Vec<u8> = NOP.to_le_bytes().repeat(RESET_PAGE / 4);
        let mut at = |off: usize, w: u32| page[off..off + 4].copy_from_slice(&w.to_le_bytes());
        at(0, 0x1400_0100);
        at(0x200, 0x1400_0000);
        at(0x400, 0xd510_109f);
        at(0x480, 0x1400_0efc);
        page
    }

    #[test]
    fn the_reset_vector_sets_the_keys_and_goes_on() {
        let keys: [u64; 10] = core::array::from_fn(|i| 0x1111_2222_3333_0000 + i as u64);
        let mut page = reset_page();
        assert!(set_keys_at_reset(&mut page, &keys));
        let words: Vec<u32> = page
            .chunks(4)
            .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
            .collect();
        // As llvm-mc assembles it.
        assert_eq!(
            words[..18],
            [
                0x1000_0240, // adr x0, #72
                0xa8c1_0801, // ldp x1, x2, [x0], #16
                0xd518_2101, // msr APIAKEYLO_EL1, x1
                0xd518_2122, // msr APIAKEYHI_EL1, x2
                0xa8c1_0801,
                0xd518_2141, // msr APIBKEYLO_EL1, x1
                0xd518_2162, // msr APIBKEYHI_EL1, x2
                0xa8c1_0801,
                0xd518_2201, // msr APDAKEYLO_EL1, x1
                0xd518_2222, // msr APDAKEYHI_EL1, x2
                0xa8c1_0801,
                0xd518_2241, // msr APDBKEYLO_EL1, x1
                0xd518_2262, // msr APDBKEYHI_EL1, x2
                0xa8c1_0801,
                0xd518_2301, // msr APGAKEYLO_EL1, x1
                0xd518_2322, // msr APGAKEYHI_EL1, x2
                0xd503_3fdf, // isb
                0x1400_00ef, // b 0x400, from 0x44
            ]
        );
        for (i, k) in keys.iter().enumerate() {
            let at = 72 + 8 * i;
            assert_eq!(page[at..at + 8], k.to_le_bytes());
        }
        // Nothing past the keys changes.
        assert_eq!(page[72 + 80..], reset_page()[72 + 80..]);
    }

    #[test]
    fn an_unknown_reset_vector_is_left_alone() {
        let refuses = |at: usize, w: u32| {
            let mut page = reset_page();
            page[at..at + 4].copy_from_slice(&w.to_le_bytes());
            let before = page.clone();
            assert!(!set_keys_at_reset(&mut page, &[1; 10]));
            assert_eq!(page, before);
        };
        refuses(0, NOP); // no branch
        refuses(0, 0x9400_0100); // bl
        refuses(0, 0x1400_0010); // into the padding
        refuses(0, 0x17ff_ffff); // backward
        refuses(0, 0x1400_0400); // past the page
        refuses(4, 0); // code or data in the padding
        refuses(0x1fc, HVC_0);
        assert!(!set_keys_at_reset(&mut reset_page()[..0x100], &[1; 10]));
    }
}
