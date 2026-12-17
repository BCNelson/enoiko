//! An order-independent checksum over a set of BLAKE3 hashes.
//!
//! Answers "does this bundle hold the blobs its dump references?" with 32
//! bytes, where the alternative was a per-blob digest (~320 MB at 10M blobs) or
//! a Merkle root (needs the hashes sorted, or a tree in memory).
//!
//! # Addition, not XOR
//!
//! XOR is the obvious order-independent aggregate and is **wrong for this**:
//! `h ^ h == 0`, so a hash counted twice disappears — blinding exactly the case
//! this exists to catch, where one chunk is referenced twice while another is
//! absent and the COUNTS still agree. Modular addition keeps multiplicity.
//!
//! # It is a checksum, not a commitment
//!
//! An additive aggregate is not collision-resistant against someone who WANTS a
//! collision: given a target sum, a different multiset reaching it is easy to
//! construct. That is fine here — the threat is bit-rot and an interrupted
//! copy, and anyone who can rewrite a bundle's objects can rewrite the manifest
//! sitting beside them. Tamper-evidence would mean signing the manifest, which
//! is a different feature. Do not reach for this one to get it.

/// 256 bits, the width of the BLAKE3 hashes it sums.
const WIDTH: usize = 32;

/// The running sum of a set of hashes, modulo 2^256.
///
/// Accumulated as the bundle is written — one `add` per blob, no buffering, no
/// sort — and recomputed by whoever verifies it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HashSum([u8; WIDTH]);

impl HashSum {
    pub fn new() -> Self {
        Self([0u8; WIDTH])
    }

    /// Add one hex-encoded hash. A malformed one is IGNORED rather than
    /// rejected.
    ///
    /// Returns whether it counted, so a caller that cares can refuse. The
    /// default is lenient because the sum's job is to answer "is the set
    /// intact", and failing a whole backup over one unparseable name would
    /// trade a 32-byte diagnostic for the backup itself. A name that is not a
    /// hash is a different finding, raised where names are read.
    pub fn add_hex(&mut self, hex: &str) -> bool {
        let Some(bytes) = decode_hex(hex) else {
            return false;
        };
        self.add_bytes(&bytes);
        true
    }

    /// Add raw hash bytes, big-endian, with wraparound.
    pub fn add_bytes(&mut self, bytes: &[u8; WIDTH]) {
        let mut carry = 0u16;
        // Big-endian: least significant byte last, so add from the back.
        for i in (0..WIDTH).rev() {
            let sum = u16::from(self.0[i]) + u16::from(bytes[i]) + carry;
            self.0[i] = (sum & 0xff) as u8;
            carry = sum >> 8;
        }
        // The final carry falls off the end, which IS the modulo.
    }

    /// Hex, for the manifest.
    pub fn to_hex(self) -> String {
        self.0.iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn is_zero(self) -> bool {
        self.0.iter().all(|b| *b == 0)
    }
}

fn decode_hex(hex: &str) -> Option<[u8; WIDTH]> {
    if hex.len() != WIDTH * 2 {
        return None;
    }
    let mut out = [0u8; WIDTH];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(seed: &[u8]) -> String {
        blake3::hash(seed).to_hex().to_string()
    }

    /// The property the whole design rests on: the order blobs are copied in
    /// must not change the sum, because `copy_blobs` pages by hash and a
    /// verifier walks 256 shard directories.
    #[test]
    fn order_does_not_matter() {
        let (a, b, c) = (h(b"a"), h(b"b"), h(b"c"));

        let mut forward = HashSum::new();
        for x in [&a, &b, &c] {
            forward.add_hex(x);
        }
        let mut backward = HashSum::new();
        for x in [&c, &b, &a] {
            backward.add_hex(x);
        }
        assert_eq!(forward, backward);
    }

    /// THE reason this is addition and not XOR.
    ///
    /// With XOR, `h ^ h == 0`: a blob referenced twice cancels itself, and a
    /// bundle missing one blob while double-counting another would check out.
    /// That is precisely the failure this field exists to catch, so the test
    /// asserts the duplicate is VISIBLE.
    #[test]
    fn a_duplicate_does_not_cancel() {
        let a = h(b"a");

        let mut once = HashSum::new();
        once.add_hex(&a);
        let mut twice = HashSum::new();
        twice.add_hex(&a);
        twice.add_hex(&a);

        assert_ne!(once, twice, "XOR would have made these equal");
        assert!(
            !twice.is_zero(),
            "and the second would have cancelled the first"
        );
    }

    /// A missing element changes the sum — the base case.
    #[test]
    fn a_missing_element_is_detected() {
        let (a, b) = (h(b"a"), h(b"b"));

        let mut both = HashSum::new();
        both.add_hex(&a);
        both.add_hex(&b);

        let mut one = HashSum::new();
        one.add_hex(&a);

        assert_ne!(both, one);
    }

    /// A substituted element changes it too: same count, different set, which
    /// `blob_referenced_count` alone cannot see.
    #[test]
    fn a_substitution_is_detected_where_a_count_would_not_be() {
        let (a, b, c) = (h(b"a"), h(b"b"), h(b"c"));

        let mut original = HashSum::new();
        original.add_hex(&a);
        original.add_hex(&b);

        let mut swapped = HashSum::new();
        swapped.add_hex(&a);
        swapped.add_hex(&c);

        assert_ne!(
            original, swapped,
            "two elements either way — the count agrees and the set does not"
        );
    }

    /// Wraparound is the modulo, and it must not panic or saturate.
    #[test]
    fn it_wraps_instead_of_overflowing() {
        let max = [0xffu8; WIDTH];
        let mut sum = HashSum::new();
        sum.add_bytes(&max);
        sum.add_bytes(&max);
        // 2^256-1 + 2^256-1 = 2^257-2, which mod 2^256 is 2^256-2: all `ff`
        // except a final `fe`.
        let mut expected = [0xffu8; WIDTH];
        expected[WIDTH - 1] = 0xfe;
        assert_eq!(sum.0, expected);
    }

    /// Carry propagates across byte boundaries — the arithmetic bug that would
    /// make two different sets collide for boring reasons.
    #[test]
    fn carry_crosses_byte_boundaries() {
        let mut one = [0u8; WIDTH];
        one[WIDTH - 1] = 0xff;
        let mut sum = HashSum::new();
        sum.add_bytes(&one);
        sum.add_bytes(&one);

        let mut expected = [0u8; WIDTH];
        expected[WIDTH - 1] = 0xfe;
        expected[WIDTH - 2] = 0x01;
        assert_eq!(sum.0, expected, "0xff + 0xff must carry into the next byte");
    }

    /// An unparseable name does not count and does not panic. Lenient on
    /// purpose: see `add_hex`.
    #[test]
    fn a_malformed_hash_is_ignored_and_says_so() {
        let mut sum = HashSum::new();
        assert!(!sum.add_hex("not-a-hash"));
        assert!(!sum.add_hex(""));
        assert!(!sum.add_hex(&"ff".repeat(31)), "too short");
        assert!(sum.is_zero(), "nothing counted");
        assert!(sum.add_hex(&h(b"a")), "and a real one still does");
    }

    /// Hex round-trips at the width the manifest stores.
    #[test]
    fn hex_is_sixty_four_characters() {
        let mut sum = HashSum::new();
        sum.add_hex(&h(b"a"));
        let hex = sum.to_hex();
        assert_eq!(hex.len(), 64);
        assert!(hex.chars().all(|c| c.is_ascii_hexdigit()));
    }

    /// A single hash sums to itself, so a one-blob bundle's checksum is
    /// readable by eye against the object's filename.
    #[test]
    fn one_hash_sums_to_itself() {
        let a = h(b"a");
        let mut sum = HashSum::new();
        sum.add_hex(&a);
        assert_eq!(sum.to_hex(), a);
    }
}
