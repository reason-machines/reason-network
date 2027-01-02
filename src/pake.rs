//! Proving to each other that both know a four-word code, without giving anyone a way to check a guess: CPace
//! (draft-irtf-cfrg-cpace-21, suite CPACE-RISTR255-SHA512, the joiner starting), then each side confirms its key. What
//! crosses the wire says nothing about the code; one run lets whoever is on the other end test one guess.

use curve25519_dalek::{RistrettoPoint, Scalar, ristretto::CompressedRistretto, traits::IsIdentity};
use iroh::EndpointId;
use sha2::{Digest, Sha512};

const DSI: &[u8] = b"CPaceRistretto255";
const DSI_ISK: &[u8] = b"CPaceRistretto255_ISK";
/// SHA-512's input block.
const BLOCK: usize = 128;

/// One side of one run: its secret, used up by `finish`, and the share it sends.
pub struct Half {
    y: Scalar,
    sid: [u8; 32],
    pub share: [u8; 32],
}

/// What each side sends to show it has the key. (Compared as `blake3::Hash`es, which takes the same time either way.)
pub struct Confirm {
    pub joiner: blake3::Hash,
    pub inviter: blake3::Hash,
}

impl Half {
    /// `joiner` and `meeting` as the connection proved them, and `sid` its own: someone between two honest sides has
    /// two connections, and can't pass one's messages off on the other.
    pub fn new(code: &str, joiner: &EndpointId, meeting: &EndpointId, sid: [u8; 32]) -> Half {
        let mut raw = [0u8; 64];
        getrandom::fill(&mut raw).expect("system randomness");
        let y = Scalar::from_bytes_mod_order_wide(&raw);
        let ci = lv_cat(&[b"reason-network code 1", joiner.as_bytes(), meeting.as_bytes()]);
        let share = (y * generator(code.as_bytes(), &ci, &sid)).compress().to_bytes();
        Half { y, sid, share }
    }

    /// With the other side's share; none if that is no usable point. `joined`: this side is the joiner.
    pub fn finish(self, theirs: &[u8; 32], joined: bool) -> Option<Confirm> {
        let k = shared(&self.y, theirs)?;
        let (ya, yb) = if joined { (&self.share, theirs) } else { (theirs, &self.share) };
        let isk = isk(&self.sid, &k, (ya, b""), (yb, b""));
        let key = |who: &str| blake3::Hash::from(blake3::derive_key(who, &isk));
        Some(Confirm {
            joiner: key("reason-network 2026 code: the joiner confirms"),
            inviter: key("reason-network 2026 code: the inviter confirms"),
        })
    }
}

/// Each part with its length (LEB128) before it.
fn lv_cat(parts: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for part in parts {
        let mut n = part.len();
        while n >= 0x80 {
            out.push(n as u8 | 0x80);
            n >>= 7;
        }
        out.push(n as u8);
        out.extend_from_slice(part);
    }
    out
}

fn generator(prs: &[u8], ci: &[u8], sid: &[u8]) -> RistrettoPoint {
    let pad = BLOCK.saturating_sub(1 + lv_cat(&[prs]).len() + lv_cat(&[DSI]).len());
    let hash = Sha512::digest(lv_cat(&[DSI, prs, &vec![0; pad], ci, sid]));
    RistrettoPoint::from_uniform_bytes(&hash.into())
}

/// The point both sides reach; none if `theirs` isn't a point's one encoding, or gives nothing of ours to it.
fn shared(y: &Scalar, theirs: &[u8; 32]) -> Option<[u8; 32]> {
    let k = y * CompressedRistretto(*theirs).decompress()?;
    (!k.is_identity()).then(|| k.compress().to_bytes())
}

/// The session key, of each side's share and the data that goes with it, the joiner's first.
fn isk(sid: &[u8], k: &[u8; 32], a: (&[u8; 32], &[u8]), b: (&[u8; 32], &[u8])) -> [u8; 64] {
    let mut all = lv_cat(&[DSI_ISK, sid, k]);
    all.extend(lv_cat(&[a.0, a.1]));
    all.extend(lv_cat(&[b.0, b.1]));
    Sha512::digest(all).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use data_encoding::HEXLOWER;
    use iroh::SecretKey;

    fn hex<const N: usize>(s: &str) -> [u8; N] {
        HEXLOWER.decode(s.as_bytes()).unwrap().try_into().unwrap()
    }

    /// The draft's appendix B.3, and A.1.4 for the lengths.
    #[test]
    fn the_drafts_test_vectors() {
        assert_eq!(lv_cat(&[b"1234", b"5", b"", b"678"]), hex::<12>("043132333401350003363738"));
        let long: Vec<u8> = (0..128).collect();
        assert_eq!(lv_cat(&[&long])[..4], [0x80, 0x01, 0x00, 0x01]);

        let sid: [u8; 16] = hex("7e4b4791d6a8ef019b936c79fb7f2c57");
        let g = generator(b"Password", b"\x0bA_initiator\x0bB_responder", &sid);
        let encoded = |p: RistrettoPoint| p.compress().to_bytes();
        assert_eq!(encoded(g), hex("222b6b195fe84b1652badb6f6a3ae3d24341e7306967f0b8115b40d5698c7e56"));
        let scalar = |s| Scalar::from_canonical_bytes(hex(s)).unwrap();
        let ya = scalar("da3d23700a9e5699258aef94dc060dfda5ebb61f02a5ea77fad53f4ff0976d08");
        let yb = scalar("d2316b454718c35362d83d69df6320f38578ed5984651435e2949762d900b80d");
        let (a, b) = (encoded(ya * g), encoded(yb * g));
        assert_eq!(a, hex("d6bac480f2c386c394efc7c47adb9925dcd2630b64f240c50f8d0eec482b9157"));
        assert_eq!(b, hex("3ea7e0b19560d7c0b0f5734f63b955286dfa8232b5ebe63324e2d9e7433f7258"));
        let k = hex("80b69a8a76457ab6a4d7f887a4bf6b55a2f80ac19c333f917a05fc9887c8b40f");
        assert_eq!((shared(&ya, &b), shared(&yb, &a)), (Some(k), Some(k)));
        assert_eq!(
            isk(&sid, &k, (&a, b"ADa"), (&b, b"ADb")),
            hex::<64>(
                "b69effbf61b51d56401c0f65601abe428de8206feaaf0e32198896dcae7b35cd\
                 2b38950a39dfd5d4a79164614c2984f7daa460b588c1e80c3fa2068af7900447"
            )
        );
    }

    #[test]
    fn a_share_that_is_no_point_or_the_identity_is_refused() {
        let id = SecretKey::generate().public();
        let half = || Half::new("acid-acorn-acre-acid", &id, &id, [7; 32]);
        // The identity; a number past the field's; a negative one; one that is no point; the draft's own (B.3.11).
        let past = hex("00ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff");
        let negative = hex("0100000000000000000000000000000000000000000000000000000000000000");
        let none = hex("26948d35ca62e643e26a83177332e6b6afeb9d08e4268b650f1f5bbd8d81d371");
        let drafts = hex("2b3c6b8c4f3800e7aef6864025b4ed79bd599117e427c41bd47d93d654b4a51c");
        for bad in [[0; 32], past, negative, none, drafts] {
            assert!(half().finish(&bad, true).is_none() && half().finish(&bad, false).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn both_sides_agree_only_on_the_same_code_machines_and_connection() {
        let (j, m, other) = (SecretKey::generate().public(), SecretKey::generate().public(), [8; 32]);
        let code = "acid-acorn-acre-acid";
        let agree = |inviter: Half| {
            let joiner = Half::new(code, &j, &m, [7; 32]);
            let (a, b) = (joiner.share, inviter.share);
            assert_ne!(a, Half::new(code, &j, &m, [7; 32]).share, "a secret of its own each run");
            let (a, b) = (joiner.finish(&b, true).unwrap(), inviter.finish(&a, false).unwrap());
            assert_ne!(a.joiner, a.inviter, "one side's word can't be sent back as the other's");
            assert_eq!(a.joiner == b.joiner, a.inviter == b.inviter);
            a.joiner == b.joiner
        };
        assert!(agree(Half::new(code, &j, &m, [7; 32])));
        assert!(!agree(Half::new("acid-acorn-acre-aged", &j, &m, [7; 32])));
        assert!(!agree(Half::new(code, &m, &m, [7; 32])));
        assert!(!agree(Half::new(code, &j, &j, [7; 32])));
        assert!(!agree(Half::new(code, &j, &m, other)));
    }
}
