//! Invite codes: four words, like `plum-tiger-lake-orbit`. Joining needs nothing but the code: no server of ours, no
//! long string to paste. Four words from 1295 give ~41 bits, few enough to try them all against anything made from
//! them. So half of the bits only say where to meet (`meeting`), and there the two machines prove to each other that
//! they know all four words in a way that gives nobody anything to try guesses against (`pake`). A code works once, for
//! a day, while the inviting machine is online, and takes three wrong tries.
//!
//! Words: the EFF short wordlist (https://www.eff.org/dice), CC BY 3.0 US.

use iroh::SecretKey;

const WORDS: &str = include_str!("words.txt");
const LEN: usize = 4;

fn words() -> Vec<&'static str> {
    WORDS.lines().filter(|w| !w.is_empty()).collect()
}

pub fn generate() -> String {
    let words = words();
    let n = words.len() as u32;
    let mut out = Vec::with_capacity(LEN);
    while out.len() < LEN {
        let mut b = [0u8; 4];
        getrandom::fill(&mut b).expect("system randomness");
        let r = u32::from_le_bytes(b);
        // Rejection sampling keeps every word equally likely.
        if r < u32::MAX - u32::MAX % n {
            out.push(words[(r % n) as usize]);
        }
    }
    out.join("-")
}

/// `Plum Tiger lake-ORBIT` -> `plum-tiger-lake-orbit`, if it is four known words.
pub fn normalize(input: &str) -> Option<String> {
    let words = words();
    let parts: Vec<String> = input
        .split(|c: char| !c.is_ascii_alphabetic())
        .filter(|p| !p.is_empty())
        .map(|p| p.to_ascii_lowercase())
        .collect();
    (parts.len() == LEN && parts.iter().all(|p| words.contains(&p.as_str()))).then(|| parts.join("-"))
}

/// How much of a code is public, to find the machine that made it by; the rest of its ~41 bits is what a guess is up
/// against. Codes open at once anywhere that agree on it get in each other's way, so not much less.
const TAG_BITS: u32 = 20;

/// The last release whose codes can be searched, and whose machines look for a code's maker elsewhere: the last one
/// without `meeting`.
pub const LAST_SEARCHABLE: &str = "0.12.21";

fn tag(code: &str) -> u32 {
    let hash = blake3::derive_key("reason-network 2026 code tag", code.as_bytes());
    u32::from_be_bytes([hash[0], hash[1], hash[2], hash[3]]) >> (32 - TAG_BITS)
}

/// The key of the meeting point for `code`, where the inviting machine listens and the joiner looks. Anyone can have it:
/// it comes from the code's public bits alone, and proves nothing.
pub fn meeting(code: &str) -> SecretKey {
    crate::debuglog::hide_text(code);
    crate::debuglog::hide_text(&code.replace('-', " "));
    SecretKey::from_bytes(&blake3::derive_key("reason-network 2026 code meeting point", &tag(code).to_be_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes() {
        let c = generate();
        assert_eq!(c.split('-').count(), 4);
        assert_eq!(normalize(&c.to_uppercase().replace('-', " ")).as_deref(), Some(c.as_str()));
        assert_eq!(normalize("acid acorn acre"), None);
        assert_eq!(normalize("acid acorn acre notaword"), None);
        assert_eq!(words().len(), 1295);
    }

    /// The two machines of a code have to meet at the same point, and a team stores digests of its invites' secrets: a
    /// hashing crate update that changed one would lock out every outstanding invite. The values are fixed here.
    #[test]
    fn a_code_and_an_invite_hash_the_same_on_every_version() {
        assert_eq!(
            meeting("acid-acorn-acre-acid").public().to_string(),
            "47b52a739972a800b667559e0597e758178e60148d583a5674f54aef25f6a93b"
        );
        assert_eq!(
            crate::team::hash("b98e3e7a92673d1c0b4502549c978b50"),
            "4413305a827e7eeb9097aa53ce76060569c182290964bcbfee3038a10ee906ec"
        );
        assert_eq!(crate::team::hash(""), "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262");
    }

    /// Setup keeps digests of the files it wrote and mail keys its retries by one, so a long input has to hash the
    /// same too. Short inputs never reach the vectorised code; these lengths do, on every platform CI runs.
    #[test]
    fn a_long_input_hashes_the_same_on_every_version() {
        let input: Vec<u8> = (0..102_400u32).map(|i| (i % 251) as u8).collect();
        for (len, digest) in [
            (1025, "d00278ae47eb27b34faecf67b4fe263f82d5412916c1ffd97c8cb7fb814b8444"),
            (31_744, "62b6960e1a44bcc1eb1a611a8d6235b6b4b78f32e7abc4fb4c6cdcce94895c47"),
            (102_400, "bc3e3d41a1146b069abffad3c0d44860cf664390afce4d9661f7902e7943e085"),
        ] {
            assert_eq!(blake3::hash(&input[..len]).to_hex().as_str(), digest, "{len} bytes");
        }
    }
    #[test]
    fn a_meeting_point_gives_away_only_the_public_bits() {
        // Codes with the same public bits (one in a million pairs, so a few among these) meet at the same point.
        let mut seen = std::collections::HashMap::new();
        let met = (0..6000).map(|_| generate()).find_map(|c| {
            let other = seen.insert(tag(&c), c.clone())?;
            (other != c).then_some((other, c))
        });
        let (a, b) = met.expect("two codes with the same public bits");
        assert_eq!(meeting(&a).public(), meeting(&b).public());
        assert_ne!(meeting(&a).public(), meeting(&generate()).public());
    }
}
