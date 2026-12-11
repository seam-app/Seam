use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use argon2::{Algorithm, Argon2, Params, Version};
use rand::Rng;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::Zeroize;

use crate::NetError;

/// Crockford Base32 alphabet (excludes I, L, O, U to avoid ambiguity).
const CROCKFORD_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Fixed domain-separation salt for v0.2 Argon2id Space PSK derivation (`SPEC §C`).
const SPACE_KDF_SALT: &[u8] = b"seam-space-v2";

/// Domain-separation prefix of the discovery tag that 0.8.4 and older advertise as TXT `join`:
/// one SHA-256 of the code. A recorded tag lets anyone search the 50-bit code offline
/// (SEAM-08-22), so nothing advertises it any more; a joiner still recognises it, to find an
/// owner that has not updated.
const LEGACY_CODE_TAG_DOMAIN: &[u8] = b"seam-code-tag-v2\0";

/// Salt of the discovery tag advertised since 0.8.5 as TXT `jt` (never mixed with the password,
/// so the record cannot be used to test passwords).
const CODE_TAG_SALT: &[u8] = b"seam-code-tag-v3";

/// Bytes of the Argon2id output that are advertised. Four bytes cannot confirm a guessed code:
/// about 2^18 of the 2^50 codes share any tag, and telling them apart takes an online join
/// attempt each. A joiner that meets another Space with the same tag only fails one extra
/// handshake against it.
pub const CODE_TAG_LEN: usize = 4;

/// Argon2id cost of the discovery tag: 64 MiB, 3 passes, 1 lane. Deliberately heavier than the
/// join key, because the tag is public: about 0.15 s once per code on the development PC
/// (measured, release build), against 2^50 such computations for an offline search.
const CODE_TAG_M_COST_KIB: u32 = 64 * 1024;
const CODE_TAG_T_COST: u32 = 3;
const CODE_TAG_P_COST: u32 = 1;

/// Number of Crockford Base32 characters in a join code (50 bits of entropy).
pub const JOIN_CODE_CHARS: usize = 10;

/// Moderate Argon2id cost parameters: 16 MiB RAM, 2 iterations, 1 lane.
const ARGON2_M_COST_KIB: u32 = 16 * 1024;
const ARGON2_T_COST: u32 = 2;
const ARGON2_P_COST: u32 = 1;

/// Maximum cached entries in the process-lifetime KDF cache (keyed by SHA-256 digest so
/// plaintext passwords are never stored in memory).
const MAX_PSK_CACHE_ENTRIES: usize = 32;

/// Tags already computed in this process, keyed by a digest of the code.
fn tag_cache() -> &'static Mutex<HashMap<[u8; 32], [u8; CODE_TAG_LEN]>> {
    static CACHE: OnceLock<Mutex<HashMap<[u8; 32], [u8; CODE_TAG_LEN]>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn psk_cache() -> &'static Mutex<HashMap<[u8; 32], [u8; 32]>> {
    static CACHE: OnceLock<Mutex<HashMap<[u8; 32], [u8; 32]>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Generate a fresh random 10-character Crockford Base32 join code formatted as `XXXXX-XXXXX`
/// using the OS cryptographic RNG directly.
pub fn generate_join_code() -> String {
    let mut rng = rand::rngs::OsRng;
    let mut raw = [0u8; JOIN_CODE_CHARS];
    for slot in &mut raw {
        let idx = rng.gen_range(0..CROCKFORD_ALPHABET.len());
        *slot = CROCKFORD_ALPHABET[idx];
    }
    let formatted = format_canonical_raw(&raw);
    raw.zeroize();
    formatted
}

/// Normalize and validate a user-entered join code.
///
/// - Case-insensitive.
/// - Ignores dashes (`-`) and Unicode whitespace.
/// - Applies standard Crockford Base32 typo aliases (`O` → `0`, `I`/`L` → `1`).
/// - Rejects any other character (including `U`) or length != 10.
///
/// Returns the canonical display form `XXXXX-XXXXX`.
pub fn normalize_join_code(input: &str) -> Result<String, NetError> {
    let raw = normalize_raw(input)?;
    Ok(format_canonical_raw(&raw))
}

/// The discovery tag of a join code as an owner advertises it in TXT `jt`: 8 lowercase hex
/// characters. Depends only on the normalized code, never on the password.
pub fn compute_code_tag_hex(code: &str) -> Result<String, NetError> {
    let raw = normalize_raw(code)?;
    let tag = compute_code_tag(&raw)?;
    Ok(crate::membership::encode_hex(&tag))
}

/// The tag 0.8.4 and older owners advertise in TXT `join` (16 hex characters). Only for
/// finding such an owner; never advertised by this version.
pub fn legacy_code_tag_hex(code: &str) -> Result<String, NetError> {
    let raw = normalize_raw(code)?;
    Ok(crate::membership::encode_hex(&legacy_code_tag(&raw)))
}

fn normalize_raw(input: &str) -> Result<[u8; JOIN_CODE_CHARS], NetError> {
    let mut out = [0u8; JOIN_CODE_CHARS];
    let mut count = 0usize;

    for ch in input.chars() {
        if ch == '-' || ch.is_whitespace() {
            continue;
        }
        let upper = ch.to_ascii_uppercase();
        let canonical = match upper {
            'O' => b'0',
            'I' | 'L' => b'1',
            c if c.is_ascii() && CROCKFORD_ALPHABET.contains(&(c as u8)) => c as u8,
            _ => {
                return Err(NetError::InvalidJoinCode(format!(
                    "unexpected character '{ch}'"
                )));
            }
        };
        if count >= JOIN_CODE_CHARS {
            return Err(NetError::InvalidJoinCode(format!(
                "expected {JOIN_CODE_CHARS} characters, got more"
            )));
        }
        out[count] = canonical;
        count += 1;
    }

    if count != JOIN_CODE_CHARS {
        return Err(NetError::InvalidJoinCode(format!(
            "expected {JOIN_CODE_CHARS} characters, got {count}"
        )));
    }

    Ok(out)
}

fn format_canonical_raw(raw: &[u8; JOIN_CODE_CHARS]) -> String {
    let left = std::str::from_utf8(&raw[..5]).expect("ASCII Crockford");
    let right = std::str::from_utf8(&raw[5..]).expect("ASCII Crockford");
    format!("{left}-{right}")
}

/// Derive (or fetch from digest-keyed cache) the 32-byte Noise `XXpsk3` join PSK via
/// `Argon2id(normalized_code || 0x00 || password_or_empty, salt = "seam-space-v2")`.
fn derive_psk_cached(raw_code: &[u8; JOIN_CODE_CHARS], password: &str) -> Result<[u8; 32], NetError> {
    let mut input = Vec::with_capacity(JOIN_CODE_CHARS + 1 + password.len());
    input.extend_from_slice(raw_code);
    input.push(0x00);
    input.extend_from_slice(password.as_bytes());

    let cache_key: [u8; 32] = Sha256::digest(&input).into();

    if let Ok(guard) = psk_cache().lock() {
        if let Some(&psk) = guard.get(&cache_key) {
            input.zeroize();
            return Ok(psk);
        }
    }

    let params = Params::new(ARGON2_M_COST_KIB, ARGON2_T_COST, ARGON2_P_COST, Some(32))
        .map_err(|e| NetError::Kdf(e.to_string()))?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut psk = [0u8; 32];
    let res = argon2.hash_password_into(&input, SPACE_KDF_SALT, &mut psk);
    input.zeroize();
    res.map_err(|e| NetError::Kdf(e.to_string()))?;

    if let Ok(mut guard) = psk_cache().lock() {
        if guard.len() >= MAX_PSK_CACHE_ENTRIES {
            for v in guard.values_mut() {
                v.zeroize();
            }
            guard.clear();
        }
        guard.insert(cache_key, psk);
    }
    Ok(psk)
}

/// The discovery tag: `Argon2id(code, salt = "seam-code-tag-v3")` cut to [`CODE_TAG_LEN`] bytes.
fn compute_code_tag(raw_code: &[u8; JOIN_CODE_CHARS]) -> Result<[u8; CODE_TAG_LEN], NetError> {
    let mut h = Sha256::new();
    h.update(CODE_TAG_SALT);
    h.update(raw_code);
    let cache_key: [u8; 32] = h.finalize().into();
    if let Ok(guard) = tag_cache().lock() {
        if let Some(&tag) = guard.get(&cache_key) {
            return Ok(tag);
        }
    }

    let params = Params::new(
        CODE_TAG_M_COST_KIB,
        CODE_TAG_T_COST,
        CODE_TAG_P_COST,
        Some(CODE_TAG_LEN),
    )
    .map_err(|e| NetError::Kdf(e.to_string()))?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut tag = [0u8; CODE_TAG_LEN];
    argon2
        .hash_password_into(raw_code, CODE_TAG_SALT, &mut tag)
        .map_err(|e| NetError::Kdf(e.to_string()))?;

    if let Ok(mut guard) = tag_cache().lock() {
        if guard.len() >= MAX_PSK_CACHE_ENTRIES {
            guard.clear();
        }
        guard.insert(cache_key, tag);
    }
    Ok(tag)
}

/// `SHA-256("seam-code-tag-v2\0" || code)[..8]`, the tag of 0.8.4 and older.
fn legacy_code_tag(raw_code: &[u8; JOIN_CODE_CHARS]) -> [u8; 8] {
    let mut h = Sha256::new();
    h.update(LEGACY_CODE_TAG_DOMAIN);
    h.update(raw_code);
    let digest = h.finalize();
    let mut tag = [0u8; 8];
    tag.copy_from_slice(&digest[..8]);
    tag
}

/// Shared cryptographic join secret for a Seam Space, derived from a 10-character Crockford Base32
/// join code and an optional password via Argon2id (`salt = "seam-space-v2"`).
#[derive(Clone)]
pub struct SpaceSecret {
    /// Canonical formatted code `XXXXX-XXXXX`.
    code: String,
    /// 32-byte Noise `XXpsk3` join pre-shared key derived via Argon2id.
    psk: [u8; 32],
    /// Discovery tag derived solely from the normalized code (never from the password).
    code_tag: [u8; CODE_TAG_LEN],
    /// The tag 0.8.4 and older owners advertise; only used to find such an owner.
    legacy_code_tag: [u8; 8],
    /// Whether a non-empty password was used to derive `psk`.
    has_password: bool,
}

impl Drop for SpaceSecret {
    fn drop(&mut self) {
        self.code.zeroize();
        self.psk.zeroize();
    }
}

impl std::fmt::Debug for SpaceSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpaceSecret")
            .field("code_tag", &self.code_tag_hex())
            .field("has_password", &self.has_password)
            .finish_non_exhaustive()
    }
}

impl PartialEq for SpaceSecret {
    fn eq(&self, other: &Self) -> bool {
        bool::from(self.psk.ct_eq(&other.psk))
    }
}

impl Eq for SpaceSecret {}

impl SpaceSecret {
    /// Generate a brand new Space join secret with a fresh random join code and no password.
    pub fn generate() -> Self {
        Self::generate_with_password(None)
    }

    /// Generate a brand new Space join secret with a fresh random join code and optional password.
    pub fn generate_with_password(password: Option<&str>) -> Self {
        let code = generate_join_code();
        Self::from_code_and_password(&code, password).expect("generated join code is always valid")
    }

    /// Derive a [`SpaceSecret`] from a user-supplied join code with no password.
    pub fn from_code(input: &str) -> Result<Self, NetError> {
        Self::from_code_and_password(input, None)
    }

    /// Derive a [`SpaceSecret`] from a user-supplied join code and optional password
    /// (`None` and `Some("")` are normalized identically to empty password bytes).
    ///
    /// `PSK = Argon2id(normalized_code || 0x00 || password_or_empty, salt = "seam-space-v2")`.
    pub fn from_code_and_password(
        input: &str,
        password: Option<&str>,
    ) -> Result<Self, NetError> {
        let mut raw = normalize_raw(input)?;
        let pw = password.unwrap_or("");
        let psk = match derive_psk_cached(&raw, pw) {
            Ok(psk) => psk,
            Err(err) => {
                raw.zeroize();
                return Err(err);
            }
        };
        let code_tag = match compute_code_tag(&raw) {
            Ok(tag) => tag,
            Err(err) => {
                raw.zeroize();
                return Err(err);
            }
        };
        let legacy_code_tag = legacy_code_tag(&raw);
        let code = format_canonical_raw(&raw);
        raw.zeroize();
        Ok(Self {
            code,
            psk,
            code_tag,
            legacy_code_tag,
            has_password: !pw.is_empty(),
        })
    }

    /// Canonical formatted join code (`XXXXX-XXXXX`).
    #[inline]
    pub fn code(&self) -> &str {
        &self.code
    }

    /// 32-byte join pre-shared key for Noise `XXpsk3`.
    #[inline]
    pub fn psk(&self) -> &[u8; 32] {
        &self.psk
    }

    /// Whether a non-empty password was used to derive this secret.
    #[inline]
    pub fn has_password(&self) -> bool {
        self.has_password
    }

    /// Discovery tag, derived only from the normalized code.
    #[inline]
    pub fn code_tag(&self) -> [u8; CODE_TAG_LEN] {
        self.code_tag
    }

    /// Lowercase hex of [`Self::code_tag`], as advertised in the mDNS TXT key `jt`.
    pub fn code_tag_hex(&self) -> String {
        crate::membership::encode_hex(&self.code_tag)
    }

    /// Lowercase hex of the tag 0.8.4 and older owners advertise in the TXT key `join`.
    pub fn legacy_code_tag_hex(&self) -> String {
        crate::membership::encode_hex(&self.legacy_code_tag)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_code_format_normalization_and_validation() {
        let code = generate_join_code();
        assert_eq!(code.len(), 11);
        assert_eq!(code.as_bytes()[5], b'-');
        assert_eq!(normalize_join_code(&code).unwrap(), code);

        assert_eq!(
            normalize_join_code("k7qf-2m9x-ol").unwrap(),
            "K7QF2-M9X01"
        );
        assert_eq!(
            normalize_join_code("  k7qf2 m9x0i  ").unwrap(),
            "K7QF2-M9X01"
        );
        assert_eq!(
            normalize_join_code("K7QF-2M9X-01").unwrap(),
            "K7QF2-M9X01"
        );

        assert!(normalize_join_code("SHORT").is_err());
        assert!(normalize_join_code("12345-67890-1").is_err());
        assert!(normalize_join_code("12345-6789U").is_err());
        assert!(normalize_join_code("12345-6789!").is_err());
    }

    /// Measurement for the discovery tag's cost, not a check. Run in release:
    /// `cargo test -p seam-net --release --lib -- --ignored tag_cost --nocapture`.
    #[test]
    #[ignore = "measurement"]
    fn tag_cost_measurement() {
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
        for (m_kib, t) in [(16 * 1024, 2), (32 * 1024, 2), (64 * 1024, 2), (64 * 1024, 3)] {
            let run = move |n: u32| {
                let params = Params::new(m_kib, t, 1, Some(4)).unwrap();
                let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
                let mut out = [0u8; 4];
                for i in 0..n {
                    let input = format!("K7QF2M9{i:03}");
                    argon2.hash_password_into(input.as_bytes(), b"seam-code-tag-v3", &mut out).unwrap();
                }
            };
            let start = std::time::Instant::now();
            run(8);
            let single = start.elapsed() / 8;
            let start = std::time::Instant::now();
            let handles: Vec<_> = (0..threads).map(|_| std::thread::spawn(move || run(8))).collect();
            for h in handles {
                h.join().unwrap();
            }
            let rate = (threads * 8) as f64 / start.elapsed().as_secs_f64();
            eprintln!("m={} MiB t={t}: one {single:?}; {threads} threads {rate:.0} tags/s", m_kib / 1024);
        }
    }

    /// SEAM-08-22: the tag of 0.8.4 and older is one fast hash of the code, so a listener could
    /// test candidate codes offline. Given seven characters, the last three fall out of 32^3
    /// hashes; all ten were 2^50, hours on rented GPUs. This is why it is no longer advertised.
    #[test]
    fn legacy_code_tag_lets_a_listener_test_codes_offline() {
        let secret = SpaceSecret::from_code_and_password("K7QF2-M9X01", None).unwrap();
        let advertised = secret.legacy_code_tag_hex();

        let mut candidate = *b"K7QF2M9000";
        let mut recovered = None;
        'search: for a in CROCKFORD_ALPHABET {
            for b in CROCKFORD_ALPHABET {
                for c in CROCKFORD_ALPHABET {
                    candidate[7..].copy_from_slice(&[*a, *b, *c]);
                    if crate::membership::encode_hex(&legacy_code_tag(&candidate)) == advertised {
                        recovered = Some(candidate);
                        break 'search;
                    }
                }
            }
        }
        assert_eq!(recovered.as_ref(), Some(b"K7QF2M9X01"));
    }

    /// SEAM-08-22: what an owner advertises now is short, slow to compute and unrelated to the
    /// old tag, and it does not depend on the password.
    #[test]
    fn advertised_code_tag_is_a_short_slow_hash_of_the_code_only() {
        let secret = SpaceSecret::from_code_and_password("K7QF2-M9X01", None).unwrap();
        let tag = secret.code_tag_hex();
        assert_eq!(tag.len(), 2 * CODE_TAG_LEN);
        assert_eq!(CODE_TAG_LEN, 4, "a longer tag would confirm a guessed code");
        assert!(!secret.legacy_code_tag_hex().contains(&tag));
        assert_eq!(compute_code_tag_hex("k7qf2m9x01").unwrap(), tag);
        let with_password =
            SpaceSecret::from_code_and_password("K7QF2-M9X01", Some("a password")).unwrap();
        assert_eq!(with_password.code_tag_hex(), tag);
        assert_ne!(compute_code_tag_hex("K7QF2-M9X02").unwrap(), tag);

        // The cost that stands between a recorded tag and the code. A fast function here is
        // the SEAM-08-22 hole again, so the parameters are pinned.
        const { assert!(CODE_TAG_M_COST_KIB >= 64 * 1024 && CODE_TAG_T_COST >= 3) };
        let params =
            Params::new(CODE_TAG_M_COST_KIB, CODE_TAG_T_COST, CODE_TAG_P_COST, Some(CODE_TAG_LEN))
                .unwrap();
        let mut expected = [0u8; CODE_TAG_LEN];
        Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
            .hash_password_into(b"K7QF2M9X01", CODE_TAG_SALT, &mut expected)
            .unwrap();
        assert_eq!(tag, crate::membership::encode_hex(&expected));
    }
}
