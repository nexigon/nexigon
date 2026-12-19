//! Encode bytes for IDs and fingerprints using a divide-and-conquer variant
//! of the NTRU Prime encoding. The split points and digit order are part of
//! the identifier format.

/// Encode bytes with the specified alphabet.
pub(crate) fn encode(alphabet: &[char], bytes: &[u8]) -> String {
    // Each half must fit in 16 bits before its radix is multiplied by the other.
    const LIMIT: u32 = u16::MAX as u32;
    fn emit_digit(out: &mut String, alphabet: &[char], digit: u32, base: u32) -> (u32, u32) {
        let alphabet_base = alphabet.len() as u32;
        out.push(alphabet[(digit % alphabet_base) as usize]);
        (digit / alphabet_base, base.div_ceil(alphabet_base))
    }

    fn encode_rec(out: &mut String, alphabet: &[char], bytes: &[u8]) -> (u32, u32) {
        match bytes.len() {
            0 => (0, 0),
            1 => (bytes[0] as u32, 256),
            _ => {
                let mid = bytes.len() / 2;
                let (first_digit, first_base) = encode_rec(out, alphabet, &bytes[..mid]);
                let (second_digit, second_base) = encode_rec(out, alphabet, &bytes[mid..]);
                let mut base = first_base * second_base;
                let mut digit = first_digit + second_digit * first_base;
                while base >= LIMIT {
                    (digit, base) = emit_digit(out, alphabet, digit, base);
                }
                (digit, base)
            }
        }
    }

    let mut out = String::new();
    let (mut digit, mut base) = encode_rec(&mut out, alphabet, bytes);
    while base > 1 {
        (digit, base) = emit_digit(&mut out, alphabet, digit, base);
    }
    out
}
