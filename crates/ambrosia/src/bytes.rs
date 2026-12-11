//! Little-endian integers at byte offsets in a slice, as the Mach-O readers
//! and writers (`macho`, `kext`, `place`, `auxkc`, `vtdisc`) read and write
//! them. Each access is checked against the slice: one that runs past its
//! end gives `None`, never a panic or a wrapped offset, and the caller turns
//! that into its own error.

/// The `N` bytes at `at` in `d`, if `d` holds them.
pub(crate) fn array<const N: usize>(d: &[u8], at: usize) -> Option<[u8; N]> {
    d.get(at..)?.first_chunk().copied()
}

/// The `u16` at `at` in `d`, if `d` holds it.
pub(crate) fn u16_at(d: &[u8], at: usize) -> Option<u16> {
    array(d, at).map(u16::from_le_bytes)
}

/// The `u32` at `at` in `d`, if `d` holds it.
pub(crate) fn u32_at(d: &[u8], at: usize) -> Option<u32> {
    array(d, at).map(u32::from_le_bytes)
}

/// The `u64` at `at` in `d`, if `d` holds it.
pub(crate) fn u64_at(d: &[u8], at: usize) -> Option<u64> {
    array(d, at).map(u64::from_le_bytes)
}

/// Writes `v` at `at` in `d`, if `d` holds it.
pub(crate) fn put_u32(d: &mut [u8], at: usize, v: u32) -> Option<()> {
    *d.get_mut(at..)?.first_chunk_mut()? = v.to_le_bytes();
    Some(())
}

/// Writes `v` at `at` in `d`, if `d` holds it.
pub(crate) fn put_u64(d: &mut [u8], at: usize, v: u64) -> Option<()> {
    *d.get_mut(at..)?.first_chunk_mut()? = v.to_le_bytes();
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_and_writes_inside_the_slice_only() {
        let mut d = [0u8; 12];
        assert_eq!(put_u32(&mut d, 0, 0x0403_0201), Some(()));
        assert_eq!(put_u64(&mut d, 4, 0x0c0b_0a09_0807_0605), Some(()));
        assert_eq!(d, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
        assert_eq!(u16_at(&d, 10), Some(0x0c0b));
        assert_eq!(u32_at(&d, 8), Some(0x0c0b_0a09));
        assert_eq!(u64_at(&d, 4), Some(0x0c0b_0a09_0807_0605));
        assert_eq!(u32_at(&d, 9), None);
        assert_eq!(u64_at(&d, usize::MAX), None);
        assert_eq!(put_u32(&mut d, 9, 0), None);
        assert_eq!(put_u64(&mut d, usize::MAX, 0), None);
        assert_eq!(d[9..], [10, 11, 12]);
    }
}
