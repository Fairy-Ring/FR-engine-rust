/// A region's slot and generation, so a saved UID does not resolve to the
/// next occupant of a freed slot. Scripts hold it as an int.
///
/// Bit layout: `(generation << 12) | slot`
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct RegionUid(u32);

impl RegionUid {
    /// Leave room for `region_uid + 1` in the fight caves' 24-bit varp field.
    /// Allocation wraps from this generation back to 1.
    pub const MAX_GENERATION: u32 = 0xFFE;

    #[inline(always)]
    pub const fn new(slot: u16, generation: u32) -> Self {
        Self((generation << 12) | slot as u32)
    }

    /// Rebuilds a uid from the int a script holds it as.
    #[inline(always)]
    pub const fn from_packed(packed: u32) -> Self {
        Self(packed)
    }

    /// Returns the raw `u32` a script holds as an int.
    #[inline(always)]
    pub const fn packed(&self) -> u32 {
        self.0
    }

    #[inline(always)]
    pub const fn slot(&self) -> u16 {
        (self.0 & 0xFFF) as u16
    }

    #[inline(always)]
    pub const fn generation(&self) -> u32 {
        self.0 >> 12
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_and_generation_round_trip() {
        let uid = RegionUid::new(0xFFF, RegionUid::MAX_GENERATION);
        assert_eq!(uid.slot(), 0xFFF);
        assert_eq!(uid.generation(), RegionUid::MAX_GENERATION);
        assert!(uid.packed() < 0xFF_FFFF);
        assert_eq!(RegionUid::from_packed(uid.packed()), uid);
        assert_ne!(uid, RegionUid::new(0xFFF, 7));
    }
}
