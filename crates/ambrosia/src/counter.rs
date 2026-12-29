//! The counter at a Mac's rate, on a machine whose counter runs faster.
//!
//! macOS for Apple silicon knows a counter of 24 MHz alone: every Mac's runs
//! so, and code all over macOS takes it for granted. KVM gives a guest the
//! host's counter as it is, which runs at 1 GHz on some Apple silicon. So the
//! kernel's code is changed to work in ticks of 24 MHz: each read of the
//! counter gives the count scaled down, and each time it sets its timer, the
//! ticks scaled up. The kernel is told 24 MHz, and tells user space to ask it
//! for the time instead of reading the counter.
//!
//! An instruction that reads the counter (`mrs xN, cntvct_el0`) has no room
//! for the arithmetic, so it becomes a branch to a few instructions of its
//! own, which end in a branch back. They go into room the kernel's own code has
//! to spare, where it was filled up to an alignment after an instruction that
//! nothing runs on past: runs of `nop`s, which no data is, and runs of zeros
//! that end where a page does, which a table of zeros has no reason to.
//!
//! The scaled count is one product of the count alone, so it is the same on
//! every CPU, never goes back where the count doesn't, and is at most a tick
//! behind the exact quotient however long the machine runs.

use alloc::vec::Vec;
use core::fmt;

/// The rate macOS counts at, in Hz.
pub const MAC_HZ: u32 = 24_000_000;

const NOP: u32 = 0xd503_201f;
/// `mrs xN, cntvct_el0`, with N 0.
const READ: u32 = 0xd53b_e040;
/// `msr cntv_tval_el0, xN`, with N 0.
const SET_TIMER: u32 = 0xd51b_e300;
/// `mov w8, #1; strb w8, [x9, #0x90]`: the kernel says in the commpage that
/// user space reads the counter itself.
const USER_READS: [u32; 2] = [0x5280_0028, 0x3902_4128];
/// `strb wzr, [x9, #0x90]`: user space asks the kernel.
const USER_ASKS: u32 = 0x3902_413f;

/// The instructions for one read, with a register it may use and without one,
/// and for one setting of the timer.
const READ_WORDS: usize = 4;
const READ_SAVING_WORDS: usize = 6;
const TIMER_WORDS: usize = 17;
/// The least run that is taken for room, in words: a page's end or an
/// exception vector's, and not the few between two functions.
const LEAST_ROOM: usize = 16;
/// The words of a page, 4 KiB: a run of zeros is room only up to a page's end.
const PAGE_WORDS: usize = 1024;

/// What [`scale`] changed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Scaled {
    /// Reads of the counter.
    pub reads: usize,
    /// Settings of the timer.
    pub timers: usize,
    /// Words to user space that it may read the counter.
    pub user: usize,
}

/// Why the code can't be changed. It is as it was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The spare room holds this many of the places that need some.
    Room(usize, usize),
    /// A place is further from its instructions than a branch reaches.
    Far,
    /// There is no read of the counter, no setting of the timer, or not one
    /// word to user space, as every kernel has: this many of each.
    Unknown(usize, usize, usize),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Room(n, of) => write!(f, "its code has spare room for {n} of {of} changes"),
            Error::Far => f.write_str("its spare room is out of a branch's reach"),
            Error::Unknown(reads, timers, user) => write!(
                f,
                "it has {reads} reads of the counter, {timers} settings of the timer and \
                 {user} words to user space about the counter"
            ),
        }
    }
}

/// Whether nothing runs on past `w`: `b`, `br`, `ret` and `eret` and their
/// authenticated forms, and `brk`.
fn ends(w: u32) -> bool {
    w >> 26 == 0b00_0101
        || w & 0xfe00_0000 == 0xd600_0000 && w & 0x0060_0000 != 0x0020_0000
        || w >> 21 == 0b110_1010_0001
}

/// The register that `next`, a load after a read into `reg`, writes and
/// doesn't read: nothing needs what it holds in between.
fn free(next: u32, reg: u32) -> Option<u32> {
    let (to, base) = (next & 31, next >> 5 & 31);
    // ldr wN/xN, [xB, #imm]
    (next & 0xbfc0_0000 == 0xb940_0000 && to != base && to != reg && to != 31).then_some(to)
}

/// `b` from word `from` to word `to`.
fn branch(from: usize, to: usize) -> Result<u32, Error> {
    let by = to as i64 - from as i64;
    if by.abs() >= 1 << 25 {
        return Err(Error::Far);
    }
    Ok(0x1400_0000 | by as u32 & 0x03ff_ffff)
}

/// Makes `code`, the kernel's own `__TEXT_EXEC`, count at [`MAC_HZ`] on a
/// counter of `hz`, which is faster. On an error nothing is changed.
pub fn scale(code: &mut [u8], hz: u32) -> Result<Scaled, Error> {
    let words = code.as_chunks_mut::<4>().0;
    let get = |words: &[[u8; 4]], i: usize| u32::from_le_bytes(words[i]);
    let mut done = Scaled::default();
    let mut places = Vec::new();
    let mut user = Vec::new();
    // Room: its first word and how many.
    let mut room: Vec<(usize, usize)> = Vec::new();
    let (mut i, end) = (0, words.len());
    while i < end {
        let w = get(words, i);
        if matches!(w & !31, READ | SET_TIMER) && w & 31 != 31 {
            places.push(i);
            *if w & !31 == READ {
                &mut done.reads
            } else {
                &mut done.timers
            } += 1;
        } else if w == USER_READS[1] && i > 0 && get(words, i - 1) == USER_READS[0] {
            user.push(i);
        } else if matches!(w, 0 | NOP) {
            let from = i;
            while i < end && get(words, i) == w {
                i += 1;
            }
            let padding = w == NOP || i.is_multiple_of(PAGE_WORDS);
            if padding && i - from >= LEAST_ROOM && from > 0 && ends(get(words, from - 1)) {
                // A literal of two words, on 8 bytes, comes first.
                let first = from.next_multiple_of(2);
                room.push((first, i - first));
            }
            continue;
        }
        i += 1;
    }
    done.user = user.len();
    if done.reads == 0 || done.timers == 0 || done.user != 1 {
        return Err(Error::Unknown(done.reads, done.timers, done.user));
    }
    // The last first: the kernel's first page, which holds the code a CPU
    // resets into, is used only where the rest is full.
    room.reverse();
    // 2^64 * 24 MHz / hz, rounded down: the high half of its product with
    // the count is the count at 24 MHz.
    let k = ((u128::from(MAC_HZ) << 64) / u128::from(hz)) as u64;
    let mut new: Vec<(usize, u32)> = user.iter().map(|&i| (i, USER_ASKS)).collect();
    let (mut r, mut at) = (0, None::<(usize, usize)>);
    let total = places.len();
    for (n, &p) in places.iter().enumerate() {
        let w = get(words, p);
        let (reg, read) = (w & 31, w & !31 == READ);
        let spare = free(words.get(p + 1).map_or(0, |_| get(words, p + 1)), reg);
        let need = match (read, spare) {
            (true, Some(_)) => READ_WORDS,
            (true, None) => READ_SAVING_WORDS,
            (false, _) => TIMER_WORDS,
        };
        let (literal, start) = loop {
            let &(first, len) = room.get(r).ok_or(Error::Room(n, total))?;
            let (literal, next) = *at.get_or_insert_with(|| {
                new.push((first, k as u32));
                new.push((first + 1, (k >> 32) as u32));
                (first, first + 2)
            });
            // `ldr` reaches 1 MiB back.
            if next + need <= first + len && next + need - literal < 1 << 18 {
                break (literal, next);
            }
            r += 1;
            at = None;
        };
        let mut i = start;
        let mut put = |w: u32| {
            new.push((i, w));
            i += 1;
        };
        let load = |a: u32, i: usize| {
            0x5800_0000 | ((literal as i64 - i as i64) as u32 & 0x7_ffff) << 5 | a
        };
        if let (true, Some(a)) = (read, spare) {
            put(w);
            put(load(a, start + 1)); // ldr xA, literal
            put(0x9bc0_7c00 | a << 16 | reg << 5 | reg); // umulh xN, xN, xA
        } else if read {
            let a = u32::from(reg == 0);
            put(0xf81f_0fe0 | a); // str xA, [sp, #-16]!
            put(load(a, start + 1)); // ldr xA, literal
            put(w);
            put(0x9bc0_7c00 | a << 16 | reg << 5 | reg); // umulh xN, xN, xA
            put(0xf841_07e0 | a); // ldr xA, [sp], #16
        } else {
            let a = u32::from(reg == 0);
            let b = if reg <= 1 { 2 } else { 1 };
            let (num, den) = reduced(hz);
            put(0xa9bf_03e0 | b << 10 | a); // stp xA, xB, [sp, #-16]!
            // A time already past, below 0, is set as it is.
            put(0x36f8_0060 | reg); // tbz wN, #31, over the next two
            put(w);
            put(0x1400_000c); // b to the ldp
            put(0x5280_0000 | (num & 0xffff) << 5 | a); // movz wA, #num
            put(0x72a0_0000 | (num >> 16) << 5 | a); // movk wA, #num, lsl #16
            put(0x9ba0_7c00 | a << 16 | reg << 5 | a); // umull xA, wN, wA
            put(0x5280_0000 | (den & 0xffff) << 5 | b); // movz wB, #den
            put(0x72a0_0000 | (den >> 16) << 5 | b); // movk wB, #den, lsl #16
            put(0x9ac0_0800 | b << 16 | a << 5 | a); // udiv xA, xA, xB
            put(0x9100_0400 | a << 5 | a); // add xA, xA, #1
            put(0xd35f_fc00 | a << 5 | b); // lsr xB, xA, #31
            put(0xb400_0040 | b); // cbz xB, over the next
            put(0x12b0_0000 | a); // mov wA, #0x7fffffff
            put(SET_TIMER | a);
            put(0xa8c1_03e0 | b << 10 | a); // ldp xA, xB, [sp], #16
        }
        put(branch(start + need - 1, p + 1)?);
        new.push((p, branch(p, start)?));
        at = Some((literal, start + need));
    }
    for (i, w) in new {
        words[i] = w.to_le_bytes();
    }
    Ok(done)
}

/// `hz` over [`MAC_HZ`] in its lowest terms: 125 over 3 for 1 GHz.
fn reduced(hz: u32) -> (u32, u32) {
    let (mut a, mut b) = (hz, MAC_HZ);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    (hz / a, MAC_HZ / a)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RET: u32 = 0xd65f_03c0;

    fn bytes(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    /// Runs `code` from word `pc` until it returns, on a counter that reads
    /// `count`: the registers and what the timer was set to.
    fn run(code: &[u8], mut pc: usize, x: &mut [u64; 32], count: u64) -> Option<u32> {
        let w = |i: usize| u32::from_le_bytes(code[i * 4..i * 4 + 4].try_into().unwrap());
        let (mut stack, mut set) = (Vec::new(), None);
        for _ in 0..200 {
            let i = w(pc);
            let (d, n, m2, m) = (
                (i & 31) as usize,
                (i >> 5 & 31) as usize,
                (i >> 10 & 31) as usize,
                (i >> 16 & 31) as usize,
            );
            let imm = u64::from(i >> 5 & 0xffff);
            pc += 1;
            match i {
                RET => return set,
                _ if i >> 26 == 5 => {
                    pc = (pc as i64 - 1 + i64::from((i << 6) as i32 >> 6)) as usize;
                }
                _ if i & !31 == 0xf81f_0fe0 => stack.push((x[d], 0)),
                _ if i & !31 == 0xf841_07e0 => x[d] = stack.pop().unwrap().0,
                _ if i & 0xffff_83e0 == 0xa9bf_03e0 => stack.push((x[d], x[m2])),
                _ if i & 0xffff_83e0 == 0xa8c1_03e0 => (x[d], x[m2]) = stack.pop().unwrap(),
                _ if i >> 24 == 0x58 => {
                    let at = (pc as i64 - 1 + i64::from((i << 8) as i32 >> 13)) as usize;
                    assert_eq!(at % 2, 0);
                    x[d] = u64::from(w(at)) | u64::from(w(at + 1)) << 32;
                }
                _ if i & 0xffc0_0000 == 0xf940_0000 => x[d] = 0xabcd,
                _ if i & !31 == READ => x[d] = count,
                _ if i & !31 == SET_TIMER => set = Some(x[d] as u32),
                _ if i & 0xffe0_fc00 == 0x9bc0_7c00 => {
                    x[d] = ((u128::from(x[n]) * u128::from(x[m])) >> 64) as u64;
                }
                _ if i & 0xffe0_fc00 == 0x9ba0_7c00 => {
                    x[d] = u64::from(x[n] as u32) * u64::from(x[m] as u32);
                }
                _ if i & 0xffe0_fc00 == 0x9ac0_0800 => x[d] = x[n] / x[m],
                _ if i & 0xffff_fc00 == 0x9100_0400 => x[d] = x[n] + 1,
                _ if i & 0xffff_fc00 == 0xd35f_fc00 => x[d] = x[n] >> 31,
                _ if i & !31 == 0xb400_0040 => pc += usize::from(x[d] == 0),
                _ if i & !31 == 0x36f8_0060 => pc += 2 * usize::from(x[d] >> 31 & 1 == 0),
                _ if i & !31 == 0x12b0_0000 => x[d] = 0x7fff_ffff,
                _ if i & 0xffe0_0000 == 0x5280_0000 => x[d] = imm,
                _ if i & 0xffe0_0000 == 0x72a0_0000 => x[d] = x[d] & 0xffff | imm << 16,
                NOP => {}
                _ => panic!("{i:08x} at word {}", pc - 1),
            }
        }
        panic!("no return");
    }

    /// A kernel around `code`: a setting of the timer and a word to user
    /// space, which every one has, then room. The timer's place is at 0.
    fn kernel(code: &[u32]) -> (Vec<u8>, usize) {
        let mut words = Vec::from([SET_TIMER, RET, USER_READS[0], USER_READS[1], RET]);
        let at = words.len();
        words.extend(code);
        words.push(RET);
        words.extend([NOP; 31 * READ_SAVING_WORDS + 64]);
        (bytes(&words), at)
    }

    fn scaled(code: &mut [u8]) -> Result<Scaled, Error> {
        scale(code, 1_000_000_000)
    }

    /// Every register's read of the counter gives the count at 24 MHz and
    /// leaves the others as they were, on a counter of 1 GHz: with a load
    /// after it, whose register it uses, and without.
    #[test]
    fn a_read_gives_the_count_at_24_mhz() {
        for load in [None, Some(11), Some(12)] {
            let next = |reg| load.map(|to| 0xf940_2c00 | 9 << 5 | if to == reg { 13 } else { to });
            let words: Vec<u32> = (0..31)
                .flat_map(|r| [READ | r, next(r).unwrap_or(NOP), RET])
                .collect();
            let (mut code, at) = kernel(&words);
            assert_eq!(
                scaled(&mut code),
                Ok(Scaled {
                    reads: 31,
                    timers: 1,
                    user: 1
                })
            );
            for reg in 0..31 {
                for count in [0, 41, 42, 1_000_000_000, 123_456_789_012_345_678] {
                    let mut x: [u64; 32] = core::array::from_fn(|i| 0x1111 * i as u64);
                    let mut before = x;
                    if let Some(n) = next(reg) {
                        before[n as usize & 31] = 0xabcd;
                    }
                    run(&code, at + reg as usize * 3, &mut x, count);
                    let want = (u128::from(count) * 3 / 125) as u64;
                    let got = core::mem::replace(&mut x[reg as usize], before[reg as usize]);
                    assert!(want - got <= 1, "x{reg}: {count} gave {got} for {want}");
                    assert_eq!(x, before, "x{reg}");
                }
            }
        }
    }

    /// The scaled count never goes back, and is a tick behind at the most
    /// after years.
    #[test]
    fn the_count_never_goes_back() {
        let (mut code, at) = kernel(&[READ | 3]);
        scaled(&mut code).unwrap();
        for start in [0, 1 << 32, 365 * 86_400 * 1_000_000_000 * 20] {
            let mut last = 0;
            for count in start..start + 500 {
                let mut x = [0; 32];
                run(&code, at, &mut x, count);
                assert!(x[3] >= last && u128::from(count) * 3 / 125 - u128::from(x[3]) <= 1);
                last = x[3];
            }
        }
    }

    /// A timer set to some ticks of 24 MHz fires no sooner on a faster
    /// counter, one past what the register holds at the most it holds, and
    /// one for a time already past at once.
    #[test]
    fn a_timer_is_set_in_the_counter_s_ticks() {
        for reg in [0, 1, 2, 8, 30] {
            let (code, at) = kernel(&[SET_TIMER | reg, RET, READ]);
            for hz in [1_000_000_000, 1_050_000_000, 54_000_000, 24_000_001] {
                let mut code = code.clone();
                assert_eq!(scale(&mut code, hz).unwrap().timers, 2);
                for ticks in [
                    0,
                    3,
                    10,
                    24_000_000,
                    0x7fff_ffff,
                    0x8000_0000,
                    0xffff_fff6u32,
                ] {
                    let mut x = [7; 32];
                    x[reg as usize] = ticks.into();
                    let before = x;
                    let want = match ticks {
                        0x8000_0000.. => ticks,
                        _ => (u64::from(ticks) * u64::from(hz) / u64::from(MAC_HZ) + 1)
                            .min(0x7fff_ffff) as u32,
                    };
                    assert_eq!(run(&code, at, &mut x, 0), Some(want), "{ticks} at {hz}");
                    assert_eq!(x, before);
                }
            }
        }
    }

    /// Room is `nop`s, or zeros up to a page's end, after an instruction that
    /// nothing runs on past. Without enough of it, or without one of the
    /// things every kernel has, the code stays as it is.
    #[test]
    fn only_padding_is_room() {
        let start = [READ, SET_TIMER, RET, USER_READS[0], USER_READS[1]];
        let try_with = |before: u32, fill: u32, len: usize| {
            let mut words = start.to_vec();
            words.push(before);
            words.resize(len, fill);
            words.push(RET);
            let mut code = bytes(&words);
            let was = code.clone();
            let got = scaled(&mut code);
            assert_eq!(got.is_err(), code == was);
            got.err()
        };
        let none = Some(Error::Room(0, 2));
        assert_eq!(try_with(RET, NOP, 100), None);
        assert_eq!(try_with(RET, 0, PAGE_WORDS), None);
        // Zeros that end within a page may be a table.
        assert_eq!(try_with(RET, 0, 100), none);
        assert_eq!(try_with(RET, 0, PAGE_WORDS + 4), none);
        // Code runs on into these.
        assert_eq!(try_with(READ, NOP, 100), Some(Error::Room(0, 3)));
        assert_eq!(try_with(0x9100_0400, 0, PAGE_WORDS), none);
        // Too few for the timer's.
        assert_eq!(try_with(RET, NOP, 28), Some(Error::Room(1, 2)));
        let mut code = bytes(&[SET_TIMER, RET, USER_READS[0], USER_READS[1], RET]);
        assert_eq!(scaled(&mut code), Err(Error::Unknown(0, 1, 1)));
    }

    /// The kernel's word to user space becomes: ask me.
    #[test]
    fn user_space_asks_the_kernel() {
        let (mut code, _) = kernel(&[READ]);
        scaled(&mut code).unwrap();
        assert_eq!(code[12..16], USER_ASKS.to_le_bytes());
    }
}
