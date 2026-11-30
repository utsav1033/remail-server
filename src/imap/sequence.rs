//! IMAP sequence sets: `1`, `2:4`, `5:*`, `1,3:5,9` (RFC 3501, section 9).

use std::ops::RangeInclusive;

/// `*` means "the largest number in use". We store it as `u32::MAX` and
/// replace it once we know the mailbox size (see [`SequenceSet::resolve`]).
const STAR: u32 = u32::MAX;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SequenceSet(Vec<RangeInclusive<u32>>);

impl SequenceSet {
    /// Parses a set. Returns `None` on bad syntax (including `0`, since
    /// sequence numbers and UIDs start at 1).
    pub fn parse(text: &str) -> Option<Self> {
        let mut ranges = Vec::with_capacity(text.split(',').count());
        for part in text.split(',') {
            let range = match part.split_once(':') {
                Some((lo, hi)) => number(lo)?..=number(hi)?,
                None => {
                    let n = number(part)?;
                    n..=n
                }
            };
            ranges.push(range);
        }
        Some(Self(ranges))
    }

    /// Yields concrete ranges with `*` replaced by `largest`, always ordered
    /// low..=high (the RFC says `4:2` means the same as `2:4`).
    pub fn resolve(&self, largest: u32) -> impl Iterator<Item = RangeInclusive<u32>> + '_ {
        self.0.iter().map(move |range| {
            let fix = |n: u32| if n == STAR { largest } else { n };
            let (a, b) = (fix(*range.start()), fix(*range.end()));
            a.min(b)..=a.max(b)
        })
    }
}

fn number(text: &str) -> Option<u32> {
    if text == "*" {
        return Some(STAR);
    }
    // `parse` alone would accept "+5"; IMAP numbers are digits only.
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok().filter(|&n| n != 0 && n != STAR)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolved(text: &str, largest: u32) -> Vec<RangeInclusive<u32>> {
        SequenceSet::parse(text).unwrap().resolve(largest).collect()
    }

    #[test]
    fn parses_single_ranges_and_lists() {
        assert_eq!(resolved("1", 10), [1..=1]);
        assert_eq!(resolved("2:4", 10), [2..=4]);
        assert_eq!(resolved("1,3:5,9", 10), [1..=1, 3..=5, 9..=9]);
    }

    #[test]
    fn star_means_largest() {
        assert_eq!(resolved("1:*", 7), [1..=7]);
        assert_eq!(resolved("*", 7), [7..=7]);
        // `n:*` with n > largest is `largest:n` per the RFC.
        assert_eq!(resolved("9:*", 7), [7..=9]);
    }

    #[test]
    fn reversed_ranges_are_normalised() {
        assert_eq!(resolved("4:2", 10), [2..=4]);
    }

    #[test]
    fn rejects_bad_syntax() {
        for bad in ["", "0", "a", "1:", ":2", "1,,2", "+1", "1:0", "4294967296"] {
            assert_eq!(SequenceSet::parse(bad), None, "{bad:?} should be rejected");
        }
    }
}
