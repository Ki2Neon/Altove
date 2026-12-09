pub(super) struct Needle {
    ascii: Option<AsciiNeedle>,
    chars: Vec<char>,
    prefix: Vec<usize>,
    ignore_case: bool,
}

impl Needle {
    pub(super) fn new(literal: &str, ignore_case: bool) -> Self {
        let chars: Vec<_> = if ignore_case {
            literal.chars().flat_map(char::to_lowercase).collect()
        } else {
            literal.chars().collect()
        };
        let ascii = (!chars.is_empty() && chars.iter().all(char::is_ascii))
            .then(|| AsciiNeedle::new(&chars, ignore_case));
        let mut prefix = vec![0; chars.len()];
        let mut matched = 0;
        for index in 1..chars.len() {
            while matched > 0 && chars[matched] != chars[index] {
                matched = prefix[matched - 1];
            }
            if chars[matched] == chars[index] {
                matched += 1;
            }
            prefix[index] = matched;
        }
        Self {
            ascii,
            chars,
            prefix,
            ignore_case,
        }
    }

    pub(super) fn matches(&self, utf16_le: &[u8]) -> bool {
        if self.chars.is_empty() {
            return false;
        }
        let bytes = &utf16_le[..utf16_le.len() & !1];
        if let Some(ascii) = &self.ascii {
            let (matched, unicode) = ascii.matches(bytes, self.ignore_case);
            if matched {
                return true;
            }
            // Unicode lowercase can produce ASCII even when the original
            // code unit was not ASCII, as with the Kelvin sign and dotted I.
            if !self.ignore_case || !unicode {
                return false;
            }
        }

        let units = bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]));
        let chars =
            char::decode_utf16(units).map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER));
        if self.ignore_case {
            self.contains(chars.flat_map(char::to_lowercase))
        } else {
            self.contains(chars)
        }
    }

    #[cfg(any(test, feature = "search-perf"))]
    pub(super) fn required_pairs(&self) -> Option<u32> {
        let pairs = self.ascii.as_ref()?.pairs;
        // A weak signature adds a memory stream without rejecting many rows.
        (pairs.count_ones() >= 8).then_some(pairs)
    }

    fn contains(&self, chars: impl Iterator<Item = char>) -> bool {
        let mut matched = 0;
        for ch in chars {
            while matched > 0 && self.chars[matched] != ch {
                matched = self.prefix[matched - 1];
            }
            if self.chars[matched] == ch {
                matched += 1;
                if matched == self.chars.len() {
                    return true;
                }
            }
        }
        false
    }
}

struct AsciiNeedle {
    bytes: Box<[u8]>,
    head: u64,
    mask: u64,
    #[cfg(any(test, feature = "search-perf"))]
    pairs: u32,
}

const LANE_ONES: u64 = 0x0001_0001_0001_0001;
const LANE_HIGH: u64 = 0x8000_8000_8000_8000;
const NON_ASCII: u64 = 0xff80_ff80_ff80_ff80;

impl AsciiNeedle {
    fn new(chars: &[char], ignore_case: bool) -> Self {
        let first = chars[0] as u8;
        let mask = if ignore_case && first.is_ascii_alphabetic() {
            !(0x20 * LANE_ONES)
        } else {
            u64::MAX
        };
        let bytes: Box<[u8]> = chars.iter().flat_map(|&ch| [ch as u8, 0]).collect();
        Self {
            #[cfg(any(test, feature = "search-perf"))]
            pairs: name_pair_mask(&bytes),
            bytes,
            head: (u64::from(first) * LANE_ONES) & mask,
            mask,
        }
    }

    fn matches(&self, bytes: &[u8], ignore_case: bool) -> (bool, bool) {
        let (words, tail) = bytes.as_chunks::<8>();
        let mut code_bits = 0;
        let at = |start| {
            bytes
                .get(start..start + self.bytes.len())
                .is_some_and(|name| {
                    if ignore_case {
                        name.eq_ignore_ascii_case(&self.bytes)
                    } else {
                        name == &*self.bytes
                    }
                })
        };
        for (index, word) in words.iter().enumerate() {
            let word = u64::from_le_bytes(*word);
            code_bits |= word;
            let differences = (word & self.mask) ^ self.head;
            // A carry can include a neighbouring lane. Confirm every hit
            // against the entire needle, including its UTF-16 alignment.
            let mut lanes = differences.wrapping_sub(LANE_ONES) & !differences & LANE_HIGH;
            while lanes != 0 {
                let lane = lanes.trailing_zeros() as usize / 16;
                if at(index * 8 + lane * 2) {
                    return (true, false);
                }
                lanes &= lanes - 1;
            }
        }
        for (offset, pair) in tail.chunks_exact(2).enumerate() {
            let unit = u64::from(u16::from_le_bytes([pair[0], pair[1]]));
            code_bits |= unit;
            if unit & self.mask == self.head & 0xffff && at(words.len() * 8 + offset * 2) {
                return (true, false);
            }
        }
        (false, code_bits & NON_ASCII != 0)
    }
}

/// A folded signature for rejecting ASCII names before touching the matcher.
/// Unicode and ill-formed UTF-16 must reach the full matcher.
#[cfg(any(test, feature = "search-perf"))]
pub(super) fn name_pair_mask(name: &[u8]) -> u32 {
    let (units, tail) = name.as_chunks::<2>();
    if !tail.is_empty() {
        return u32::MAX;
    }
    let Some((&[first, high], rest)) = units.split_first() else {
        return 0;
    };
    if high != 0 || !first.is_ascii() {
        return u32::MAX;
    }
    let mut previous = first.to_ascii_lowercase();
    let mut pairs = 0;
    for &[low, high] in rest {
        if high != 0 || !low.is_ascii() {
            return u32::MAX;
        }
        let next = low.to_ascii_lowercase();
        let pair = (u32::from(previous) << 7) | u32::from(next);
        let bit = pair.wrapping_mul(0x9e37_79b9) >> 27;
        pairs |= 1 << bit;
        previous = next;
    }
    pairs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference(name: &[u8], literal: &str, ignore_case: bool) -> bool {
        let units = name
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]));
        let name: String = char::decode_utf16(units)
            .map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect();
        if ignore_case {
            let name: String = name.chars().flat_map(char::to_lowercase).collect();
            let literal: String = literal.chars().flat_map(char::to_lowercase).collect();
            name.contains(&literal)
        } else {
            name.contains(literal)
        }
    }

    #[test]
    fn mft_name_matcher_matches_reference_at_unicode_and_utf16_boundaries() {
        let literals = [
            "mid", "AB", "k", "i", "i\u{307}", "資料", "𐐨", "�", "Σ", "\0", ".TXT",
        ];
        let mut names = ["", "pre-MiD-post", "ABCD", "Kİ資料𐐀", "ΟΣ", "report.TXT"]
            .into_iter()
            .map(|name| {
                name.encode_utf16()
                    .flat_map(u16::to_le_bytes)
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        // A byte search can find AB at an odd offset in these UTF-16 units.
        names.push(
            [0x4100_u16, 0x4200, 0]
                .into_iter()
                .flat_map(u16::to_le_bytes)
                .collect(),
        );
        names.push(
            [0xd800_u16, b'A' as u16, 0xdc00]
                .into_iter()
                .flat_map(u16::to_le_bytes)
                .collect(),
        );
        names.push(vec![b'A', 0, b'B']);
        for ignore_case in [false, true] {
            for literal in literals {
                let needle = Needle::new(literal, ignore_case);
                for name in &names {
                    assert_eq!(
                        needle.matches(name),
                        reference(name, literal, ignore_case),
                        "{literal:?} {name:?} {ignore_case}"
                    );
                }
            }
        }
        assert!(!Needle::new("", false).matches(&[b'A', 0]));
    }

    #[test]
    fn mft_ascii_name_matcher_is_equivalent_across_every_single_utf16_unit() {
        for literal in ["k", "i", "a", "z", "é", "�"] {
            let needle = Needle::new(literal, true);
            for unit in 0..=u16::MAX {
                let name = unit.to_le_bytes();
                assert_eq!(
                    needle.matches(&name),
                    reference(&name, literal, true),
                    "{literal:?} {unit:04x}"
                );
            }
        }
    }
}
