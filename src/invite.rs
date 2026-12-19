//! Invite codes: four words, like `plum-tiger-lake-orbit`. The code itself derives a temporary iroh key that
//! the inviting machine listens on, and the secret the joiner proves, so joining needs nothing but the code: no
//! server of ours, no long string to paste. Four words from 1295 give ~41 bits; a code works once, for a day,
//! while the inviting machine is online.
//!
//! Words: the EFF short wordlist (https://www.eff.org/dice), CC BY 3.0 US.

use data_encoding::HEXLOWER;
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

/// The key the inviting machine listens on while the code is valid. Kept out of the debug log, even in part: the code
/// is short enough to find from it offline.
pub fn key(code: &str) -> SecretKey {
    let key = SecretKey::from_bytes(&blake3::derive_key("tincan 2026 invite endpoint", code.as_bytes()));
    crate::debuglog::hide(&key.public());
    crate::debuglog::hide_text(code);
    crate::debuglog::hide_text(&code.replace('-', " "));
    key
}

/// The invite secret the joiner proves (its hash is in the team state, like any invite's). Kept out of the debug log
/// too.
pub fn secret(code: &str) -> String {
    let secret = HEXLOWER.encode(&blake3::derive_key("tincan 2026 invite secret", code.as_bytes())[..16]);
    crate::debuglog::hide_text(&secret);
    secret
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
        assert_eq!(key(&c).public(), key(&c).public());
        assert_ne!(key("acid-acorn-acre-acid").public(), key(&c).public());
        assert_eq!(secret(&c).len(), 32);
        assert_eq!(words().len(), 1295);
    }

    /// A team stores these digests and a code has to give the same key and secret on every version, so a hashing
    /// crate update that changed one would lock out every outstanding invite. The values are fixed here.
    #[test]
    fn a_code_gives_the_same_key_and_secret_on_every_version() {
        let code = "acid-acorn-acre-acid";
        assert_eq!(secret(code), "b98e3e7a92673d1c0b4502549c978b50");
        assert_eq!(key(code).public().to_string(), "8aeb3652f6c8691d7a1fd93ba244a4fe49b6800c2c7368ebe3169aaccb340e72");
        assert_eq!(
            crate::team::hash(&secret(code)),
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
}
