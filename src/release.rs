//! What a release says it contains, signed: the update checks it before it installs anything.
//!
//! Every release from 0.12.20 on carries `reason-network-manifest.jws`, a compact JWS (RS256, `typ`
//! `reason-network-release`) whose claims name the release and the SHA-256 of each of its archives:
//!
//! ```json
//! {"version": "0.12.20", "tag": "v0.12.20", "assets": {"reason-network-<target>.tar.gz": "<sha256, hex>", …}}
//! ```
//!
//! It is signed with a release key of its own, one that isn't Reason's proof key (a sign-in proof, or anything else
//! that key signs, is no manifest: the `typ` and the key list differ), and only the release job on `main` can use it.
//! Without it, whoever can change a release's files can change its checksums to match, so a checksum file next to the
//! archive proves nothing.
//!
//! An update that finds a manifest it can check takes the archive checksums from it, not from the `.sha256` files next
//! to the archives, and only from the release the manifest names. Whatever the manifest says that isn't right (another
//! release's, an older version, a checksum that isn't one) refuses the update, and a signature that doesn't verify does
//! too. What isn't checked yet, and installs as before: no manifest, or one signed with a key this build doesn't know.
//! `REQUIRED` ends that.

use anyhow::{Result, anyhow, bail};
use serde::Deserialize;
use std::{collections::BTreeMap, time::Duration};

use crate::proof::{self, Key};

/// The manifest's file name in a release.
const FILE: &str = "reason-network-manifest.jws";
const TYPE: &str = "reason-network-release";
/// Refused beyond this, fetched or not. A manifest of a dozen archives signed with a 3072-bit key is under 2 KB.
const MAX_LEN: usize = 16 << 10;
/// More archives than a release has: the sums go to the install script in an environment variable.
const MAX_ASSETS: usize = 64;

/// The release keys: key id, then the RSA modulus `n` and exponent `e` in base64url (as in a JWK). Like Reason's proof
/// keys these are never removed, and a new key is added next to the old.
///
/// `release-1` is a KMS key that only the release job on `main` can sign with, made on 2026-12-27.
/// `the_release_key_is_pinned` pins it to a hash of its modulus. In tests `trusted` adds a key of their own.
const KEYS: &[(&str, &str, &str)] = &[(
    "release-1",
    "s-kgJ68Jknzh8iZGjUgvgsZzPa8FGW5E8VZe3DJo-lwNgtp35M3lW4SlSCeEiUlLSwG9q6F585KjNOVnHNt1ZR2ox9HlUpQGE29ZMMRzR6rrmYt4LEYEBKBsNKVmqcTQ3pQyY0SFyKA_4LkiOTu7hPw_yAPwj3FQdvpaNCuDG0SQWgJDDcaCyjp-WSAvTMrCuo_N6J4uFbTMoNyukONtMkjFqvwtyThYNIUsqPeJVmqMnpiJIvoXwhNlHEu0uuPhmT-g23h94MqF1tUHU69c0JJWrNg-mV4hMcx5PTfXd2C2_RRfAT9STA0pza4GT04dUuLGzYa2Sy76SS8aBIeFfa8zIkla_Q2fRpN_83HAnLMBRrxpYsdialx3CqRgpgPVAseMZw29S1J-teOrXXNKYGJFaILuXiUtpknLf5e78v9bdE4n66dqCAAOhU-fMaojybba_0zq6Hw5wSsTk8eIAPSwBfuRAiUpsBfTw1oKNMMXGGNFbKJs2_yh2j0UZTZV",
    "AQAB",
)];

/// Whether an update needs a manifest this build can check: no manifest, or one signed with a key this build doesn't
/// know, refuses it. It binds only the builds made with it on: older ones go on updating either way. Off until a build
/// that has the key has updated to a signed release: with it on, a release whose manifest is missing or can't be
/// checked leaves every install where it is.
const REQUIRED: bool = false;

/// What the manifest claims. Anything it says beyond these is ignored: the signature covers all of it.
#[derive(Deserialize)]
struct Manifest {
    version: String,
    tag: String,
    assets: BTreeMap<String, String>,
}

/// The keys a manifest may be signed with.
fn trusted() -> &'static [(String, Key)] {
    static KEYS_: std::sync::OnceLock<Vec<(String, Key)>> = std::sync::OnceLock::new();
    KEYS_.get_or_init(|| {
        #[allow(unused_mut)]
        let mut out: Vec<(String, Key)> =
            KEYS.iter().filter_map(|(kid, n, e)| Some((kid.to_string(), proof::key(n, e)?))).collect();
        #[cfg(test)]
        out.push((tests::KID.into(), tests::public()));
        out
    })
}

/// What the check of a release comes to, when it isn't a refusal.
#[derive(Debug, PartialEq)]
pub enum Checked {
    /// What the release is signed to contain, as the lines `<sha256>  <archive>` a checksum file has them.
    Signed(String),
    /// This build can't tell (and why): the update goes on as it did before there were manifests.
    Unchecked(String),
}

/// Checks the release `version`, which `running` is to be updated to. An error: the release is not what it is signed
/// to be, or is to be signed and can't be shown to be, and must not be installed.
pub async fn check_release(version: &str, running: &str) -> Result<Checked> {
    if trusted().is_empty() && !REQUIRED {
        return Ok(Checked::Unchecked("this version has no release key yet".into()));
    }
    let doc = fetch(version).await;
    check(doc.as_deref().map_err(|e| anyhow!("{e:#}")), trusted(), version, running, REQUIRED)
}

/// The manifest of the release `version`, from where the release is: over HTTPS only, at most `MAX_LEN` bytes.
async fn fetch(version: &str) -> Result<String> {
    // Goes into the address: only what a version is made of.
    if version.is_empty() || !version.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-') {
        bail!("{version:?} is no version");
    }
    let url = format!("https://github.com/{}/releases/download/v{version}/{FILE}", crate::REPO);
    let out = crate::util::no_window(tokio::process::Command::new("curl"))
        .args(["-fsSL", "--proto", "=https", "--proto-redir", "=https", "--max-time", "50", "--max-filesize"])
        .arg(MAX_LEN.to_string())
        .arg(&url)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(60), out).await??;
    if !out.status.success() {
        bail!("no manifest at {url}");
    }
    String::from_utf8(out.stdout).map_err(|_| anyhow!("the manifest at {url} isn't text"))
}

/// The check of the release `version`, which `running` is to be updated to, by its manifest `doc` (the error: why there
/// is none), as far as `keys` can tell. With `required`, a manifest that can't be checked is an error too.
fn check(
    doc: std::result::Result<&str, anyhow::Error>,
    keys: &[(String, Key)],
    version: &str,
    running: &str,
    required: bool,
) -> Result<Checked> {
    let unchecked =
        |why: String| if required { Err(anyhow!("{why}; not installing")) } else { Ok(Checked::Unchecked(why)) };
    let doc = match doc {
        Ok(doc) => doc,
        Err(e) => return unchecked(format!("can't check this release ({e:#})")),
    };
    // A manifest signed with a key this build has never heard of can't be checked, but one that is damaged, or that a
    // key it knows didn't sign, is not that.
    if let Some(kid) = proof::key_id(doc)
        && !keys.iter().any(|(k, _)| *k == kid)
    {
        return unchecked(format!("this release's manifest is signed with a key this version doesn't know ({kid})"));
    }
    let claims = proof::signed_claims(doc, TYPE, "release manifest", MAX_LEN, keys)?;
    let m: Manifest = serde_json::from_slice(&claims).map_err(|_| anyhow!("this release manifest is damaged"))?;
    // The manifest of another release, signed as well as this one, is the way back to an old build.
    if m.version != version || m.tag != format!("v{version}") {
        bail!("this is the manifest of {} ({}), not of {version}; not installing", m.version, m.tag);
    }
    if !crate::daemon::update::newer(&m.version, running) {
        bail!("the manifest says {}, which is not newer than {running}; not installing", m.version);
    }
    if m.assets.is_empty() || m.assets.len() > MAX_ASSETS {
        bail!("the release manifest lists {} archives (1 to {MAX_ASSETS} expected)", m.assets.len());
    }
    let mut sums = String::new();
    for (name, sum) in &m.assets {
        // What goes into a line of the sums, and into the install script: a name or a sum with more in it could say
        // something of its own there.
        let name_ok = !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b));
        let sum_ok = sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !name_ok || !sum_ok {
            bail!("this release manifest is damaged ({name:?})");
        }
        sums.push_str(&format!("{sum}  {name}\n"));
    }
    Ok(Checked::Signed(sums))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proof::tests::{forger, public as public_of, sign_with, signer};
    use ring::signature::RsaKeyPair;
    use serde_json::json;
    use std::sync::OnceLock;

    pub const KID: &str = "release-test";

    /// The release key test builds trust (see `trusted`), standing in for Reason's: a 3072-bit RSA key made for these
    /// tests, which is not the key that signs sign-in proofs.
    fn release_signer() -> &'static RsaKeyPair {
        static K: OnceLock<RsaKeyPair> = OnceLock::new();
        K.get_or_init(|| RsaKeyPair::from_pkcs8(include_bytes!("testdata/release-signer.pk8")).expect("a test key"))
    }

    pub fn public() -> Key {
        public_of(release_signer())
    }

    fn keys() -> Vec<(String, Key)> {
        vec![(KID.into(), public())]
    }

    fn header() -> serde_json::Value {
        json!({"alg": "RS256", "kid": KID, "typ": TYPE})
    }

    const SUM1: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const SUM2: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

    fn claims() -> serde_json::Value {
        json!({"version": "0.12.20", "tag": "v0.12.20", "assets": {
            "reason-network-aarch64-apple-darwin.tar.gz": SUM1,
            "reason-network-x86_64-pc-windows-msvc.zip": SUM2,
        }})
    }

    fn manifest(claims: serde_json::Value) -> String {
        sign_with(release_signer(), header(), claims)
    }

    /// `check` of `doc` for 0.12.20, running 0.12.18: the checksums it gives, `None` where it can't be checked.
    fn checked(doc: &str, required: bool) -> Result<Option<String>> {
        sums_of(check(Ok(doc), &keys(), "0.12.20", "0.12.18", required))
    }

    fn sums_of(checked: Result<Checked>) -> Result<Option<String>> {
        checked.map(|c| match c {
            Checked::Signed(sums) => Some(sums),
            Checked::Unchecked(_) => None,
        })
    }

    fn refused(doc: &str) -> String {
        for required in [false, true] {
            assert!(checked(doc, required).is_err(), "required: {required}");
        }
        checked(doc, false).unwrap_err().to_string()
    }

    #[test]
    fn a_manifest_signed_with_the_release_key_gives_its_checksums_as_a_checksum_file_has_them() {
        let sums = checked(&manifest(claims()), false).unwrap().unwrap();
        assert_eq!(
            sums,
            format!(
                "{SUM1}  reason-network-aarch64-apple-darwin.tar.gz\n{SUM2}  reason-network-x86_64-pc-windows-msvc.zip\n"
            )
        );
        assert_eq!(checked(&manifest(claims()), true).unwrap().unwrap(), sums);
        // Whitespace around it, as a downloaded file may have; and more in the claims than are read.
        let mut more = claims();
        more["built"] = json!("2026-12-22");
        assert_eq!(checked(&format!("{}\n", manifest(more)), true).unwrap().unwrap(), sums);
    }

    #[test]
    fn the_release_key_is_not_the_proof_key_and_a_proof_is_no_manifest() {
        let der = |k: &RsaKeyPair| k.public().as_ref().to_vec();
        assert_ne!(der(signer()), der(release_signer()));
        // A sign-in proof, signed with the key that signs those.
        let proof =
            sign_with(signer(), json!({"alg": "RS256", "kid": "test-1", "typ": "reason-network-proof"}), claims());
        assert_eq!(checked(&proof, false).unwrap(), None);
        assert!(checked(&proof, true).is_err());
        // The proof key's id on a manifest the release key signed.
        let as_proof = sign_with(release_signer(), json!({"alg": "RS256", "kid": "test-1", "typ": TYPE}), claims());
        assert_eq!(checked(&as_proof, false).unwrap(), None);
        // Another kind of document, signed with the release key.
        let other =
            sign_with(release_signer(), json!({"alg": "RS256", "kid": KID, "typ": "reason-network-proof"}), claims());
        assert!(refused(&other).contains("not a Reason Network release manifest"));
    }

    #[test]
    fn the_release_key_is_pinned() {
        // SHA-256 of the modulus, as KMS gave it for `alias/network-release-signing` on 2026-12-27: an accidental edit
        // to `KEYS` fails here.
        let pins = [("release-1", "52e6f8f4d16f8e557d020023dbf611343662abee4834232e800f0e9f72632784")];
        assert_eq!(KEYS.len(), pins.len());
        for ((kid, n, e), (pinned_kid, pinned)) in KEYS.iter().zip(pins) {
            assert_eq!(*kid, pinned_kid);
            let k = proof::key(n, e).expect("an RSA key of at least 2048 bits");
            let hash = data_encoding::HEXLOWER.encode(ring::digest::digest(&ring::digest::SHA256, &k.n).as_ref());
            assert_eq!(hash, pinned, "{kid}");
            assert_eq!(k.e, [1, 0, 1], "{kid}");
            // The one an update checks with; and a manifest that only says it is signed with it is refused.
            assert!(trusted().iter().any(|(t, _)| t == kid));
            let forged = sign_with(forger(), json!({"alg": "RS256", "kid": kid, "typ": TYPE}), claims());
            let err = check(Ok(&forged), trusted(), "0.12.20", "0.12.18", false).unwrap_err().to_string();
            assert!(err.contains("signature doesn't verify"), "{err}");
        }
    }

    /// The manifest 0.12.20 was published with, checked as an update does it, with a manifest required.
    #[test]
    fn a_published_manifest_passes_with_the_release_key() {
        let doc = include_str!("testdata/release-0.12.20.jws");
        let sums = sums_of(check(Ok(doc), trusted(), "0.12.20", "0.12.19", true)).unwrap().unwrap();
        // One line for each archive the install scripts ask for.
        let archives: Vec<&str> = sums.lines().map(|l| l.split_once("  ").unwrap().1).collect();
        let targets = [
            "aarch64-apple-darwin.tar.gz",
            "aarch64-pc-windows-msvc.zip",
            "aarch64-unknown-linux-musl.tar.gz",
            "x86_64-apple-darwin.tar.gz",
            "x86_64-pc-windows-msvc.zip",
            "x86_64-unknown-linux-musl.tar.gz",
        ];
        assert_eq!(archives, targets.map(|t| format!("reason-network-{t}")));
        // For no other release.
        let err = check(Ok(doc), trusted(), "0.12.21", "0.12.19", true).unwrap_err().to_string();
        assert!(err.contains("manifest of 0.12.20"), "{err}");
    }

    #[test]
    fn a_manifest_the_release_key_didnt_sign_is_refused() {
        let forged = sign_with(forger(), header(), claims());
        assert!(refused(&forged).contains("signature doesn't verify"));
        // A good signature over other claims.
        let good = manifest(claims());
        let mut changed = claims();
        changed["assets"]["reason-network-aarch64-apple-darwin.tar.gz"] = json!(SUM2);
        let other = manifest(changed);
        let mixed = format!(
            "{}.{}.{}",
            good.split('.').next().unwrap(),
            other.split('.').nth(1).unwrap(),
            good.split('.').nth(2).unwrap()
        );
        assert!(refused(&mixed).contains("signature doesn't verify"));
        // Not a signature at all, or too long to be one.
        assert!(refused("<html>a page, not a manifest</html>").contains("damaged"));
        assert!(refused("").contains("damaged"));
        assert!(refused(&"a".repeat(MAX_LEN + 1)).contains("too long"));
    }

    #[test]
    fn a_key_this_build_doesnt_know_leaves_an_update_as_it_was_until_one_is_required() {
        let new_key = sign_with(release_signer(), json!({"alg": "RS256", "kid": "release-9", "typ": TYPE}), claims());
        assert_eq!(checked(&new_key, false).unwrap(), None);
        let err = checked(&new_key, true).unwrap_err().to_string();
        assert!(err.contains("release-9") && err.contains("not installing"), "{err}");
        // No manifest in the release, or none to be had.
        let none = check(Err(anyhow!("404")), &keys(), "0.12.20", "0.12.18", false).unwrap();
        assert_eq!(none, Checked::Unchecked("can't check this release (404)".into()));
        let err = check(Err(anyhow!("404")), &keys(), "0.12.20", "0.12.18", true).unwrap_err().to_string();
        assert!(err.contains("404") && err.contains("not installing"), "{err}");
        // A build with no keys at all can check none.
        let signed = manifest(claims());
        assert_eq!(sums_of(check(Ok(&signed), &[], "0.12.20", "0.12.18", false)).unwrap(), None);
        assert!(check(Ok(&signed), &[], "0.12.20", "0.12.18", true).is_err());
    }

    /// A manifest the key signed that is for another release, or an older one, is the way back to a build with a hole
    /// in it: signed, and still not what is being installed.
    #[test]
    fn a_manifest_of_another_release_or_not_a_later_one_is_refused() {
        let with = |change: &dyn Fn(&mut serde_json::Value)| {
            let mut c = claims();
            change(&mut c);
            manifest(c)
        };
        let old = with(&|c| {
            c["version"] = json!("0.12.18");
            c["tag"] = json!("v0.12.18");
        });
        assert!(refused(&old).contains("manifest of 0.12.18 (v0.12.18), not of 0.12.20"));
        assert!(refused(&with(&|c| c["tag"] = json!("v0.12.19"))).contains("not of 0.12.20"));
        assert!(refused(&with(&|c| c["tag"] = json!("0.12.20"))).contains("not of 0.12.20"));
        assert!(refused(&with(&|c| c["version"] = json!("0.12.21"))).contains("not of 0.12.20"));
        // The release asked for is the one the update found, but this build is not older than it.
        for running in ["0.12.20", "0.12.21", "1.0.0"] {
            let err = check(Ok(&manifest(claims())), &keys(), "0.12.20", running, false).unwrap_err().to_string();
            assert!(err.contains("not newer"), "{running}: {err}");
        }
    }

    #[test]
    fn checksums_and_names_that_are_not_are_refused() {
        let with = |name: &str, sum: &str| {
            let mut c = claims();
            c["assets"][name] = json!(sum);
            manifest(c)
        };
        let archive = "reason-network-x86_64-unknown-linux-musl.tar.gz";
        assert!(checked(&with(archive, SUM1), true).unwrap().unwrap().contains(&format!("{SUM1}  {archive}\n")));
        let not_sums = [
            String::new(),
            "abc".into(),
            SUM1.to_uppercase(),
            SUM1[1..].into(),
            format!("{SUM1}0"),
            SUM1.replace('0', "g"),
            format!("{} ", &SUM1[1..]),
            format!("{SUM1}\n{SUM2}"),
        ];
        for sum in &not_sums {
            assert!(refused(&with(archive, sum)).contains("damaged"), "{sum:?}");
        }
        for name in ["", "a b", "a\nb", "a/b", "../a", "a;b", "a$(b)", "a\u{e9}"] {
            assert!(refused(&with(name, SUM1)).contains("damaged"), "{name:?}");
        }
        let none = manifest(json!({"version": "0.12.20", "tag": "v0.12.20", "assets": {}}));
        assert!(refused(&none).contains("0 archives"));
        let many: serde_json::Map<_, _> = (0..=MAX_ASSETS).map(|i| (format!("a{i}"), json!(SUM1))).collect();
        let many = manifest(json!({"version": "0.12.20", "tag": "v0.12.20", "assets": many}));
        assert!(refused(&many).contains("archives"));
        // Not what a manifest is made of.
        for c in [json!({"version": "0.12.20"}), json!({"version": 12, "tag": "v12", "assets": {}}), json!([])] {
            assert!(refused(&manifest(c)).contains("damaged"));
        }
    }

    #[tokio::test]
    async fn only_what_a_version_is_made_of_goes_into_an_address() {
        for bad in ["", "1.0/../x", "1.0?x", "1.0#x", "1 0", "1.0\n", "1.0%2f"] {
            assert!(fetch(bad).await.unwrap_err().to_string().contains("is no version"), "{bad:?}");
        }
    }
}
