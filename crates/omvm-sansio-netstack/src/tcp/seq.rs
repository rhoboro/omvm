use std::ops::{Add, Sub};

/// A TCP sequence number, which wraps. It has no `Ord`: compare with `after`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seq(pub u32);

impl Seq {
    pub fn after(self, other: Self) -> bool {
        (self.0.wrapping_sub(other.0) as i32) > 0
    }

    /// The octets from `start` up to this number. Wraps to a huge count if `start` is after it.
    pub fn since(self, start: Self) -> usize {
        self.0.wrapping_sub(start.0) as usize
    }
}

impl Add<usize> for Seq {
    type Output = Self;

    fn add(self, octets: usize) -> Self {
        Self(self.0.wrapping_add(octets as u32))
    }
}

impl Sub<usize> for Seq {
    type Output = Self;

    fn sub(self, octets: usize) -> Self {
        Self(self.0.wrapping_sub(octets as u32))
    }
}

#[cfg(test)]
#[test]
fn sequence_numbers_wrap() {
    let last = Seq(u32::MAX);
    assert_eq!(last + 2, Seq(1));
    assert_eq!(Seq(1) - 2, last);
    assert_eq!(Seq(1).since(last), 2);
    assert!(Seq(1).after(last));
    assert!(!last.after(Seq(1)));
    assert!(!last.after(last));
}
