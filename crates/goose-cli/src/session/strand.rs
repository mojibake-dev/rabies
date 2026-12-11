//! The startup strand: a half-turn of DNA whose bases are read from the session
//! id, so a session always shows the same sequence. A pairs with T, G with C.

use console::style;

/// Ordered so a base's partner is at `index ^ 1`.
const BASES: [char; 4] = ['A', 'T', 'G', 'C'];

/// FNV-1a, then MurmurHash3's fmix64. FNV alone barely moves the high bits on a
/// last-byte change, and session ids differ only at the end (20261211_2, _3).
/// std's DefaultHasher is not guaranteed stable across Rust releases.
pub fn seed(id: &str) -> u64 {
    let mut h = id.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ b as u64).wrapping_mul(0x0100_0000_01b3)
    });
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^= h >> 33;
    h = h.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    h ^ (h >> 33)
}

/// Five rows: wide, narrowing, the crossing (one base in front), widening, wide.
pub fn strand(seed: u64) -> [String; 5] {
    let idx = |i: u32| ((seed >> (62 - 2 * i)) & 3) as usize;
    let pair = |i: u32, rung: &str| format!("{}{rung}{}", BASES[idx(i)], BASES[idx(i) ^ 1]);
    [
        pair(0, "---"),
        format!(" {}", pair(1, "-")),
        format!("  {}", BASES[idx(2)]),
        format!(" {}", pair(3, "-")),
        pair(4, "---"),
    ]
}

/// Bases green, rungs dim. Pads to the strand's width before styling so the
/// escape codes don't throw off the column beside it.
pub fn paint(row: &str) -> String {
    format!("{row:<5}")
        .chars()
        .map(|c| match c {
            ' ' => c.to_string(),
            '-' => style(c).dim().to_string(),
            _ => style(c).green().to_string(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_id_same_strand() {
        assert_eq!(strand(seed("20261211_1")), strand(seed("20261211_1")));
    }

    #[test]
    fn neighboring_ids_differ() {
        let strands: Vec<_> = (1..=9)
            .map(|n| strand(seed(&format!("20261211_{n}"))))
            .collect();
        for w in strands.windows(2) {
            assert_ne!(w[0], w[1]);
        }
    }

    #[test]
    fn pairs_are_complementary() {
        for id in ["20261211_1", "20261211_2", "x"] {
            for row in strand(seed(id)) {
                let bases: Vec<char> = row.chars().filter(|c| c.is_alphabetic()).collect();
                if let [l, r] = bases[..] {
                    assert!(matches!(
                        (l, r),
                        ('A', 'T') | ('T', 'A') | ('G', 'C') | ('C', 'G')
                    ));
                }
            }
        }
    }
}
