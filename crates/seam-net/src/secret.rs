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

/// Domain-separation prefix for deriving the mDNS join-code discovery tag solely from the
/// normalized code (never from the password, preventing offline password brute-force via mDNS).
const CODE_TAG_DOMAIN: &[u8] = b"seam-code-tag-v2\0";

/// Number of Crockford Base32 characters in a join code (50 bits of entropy).
pub const JOIN_CODE_CHARS: usize = 10;

/// Moderate Argon2id cost parameters: 16 MiB RAM, 2 iterations, 1 lane.
const ARGON2_M_COST_KIB: u32 = 16 * 1024;
const ARGON2_T_COST: u32 = 2;
const ARGON2_P_COST: u32 = 1;

/// Maximum cached entries in the process-lifetime KDF cache (keyed by SHA-256 digest so
/// plaintext passwords are never stored in memory).
const MAX_PSK_CACHE_ENTRIES: usize = 32;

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

/// Compute the 16-char lowercase hex mDNS join-code tag from a join code (depends ONLY on the
/// normalized code, NEVER on the password).
pub fn compute_code_tag_hex(code: &str) -> Result<String, NetError> {
    let raw = normalize_raw(code)?;
    let tag = compute_code_tag(&raw);
    Ok(crate::membership::encode_hex(&tag))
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

/// Compute the 8-byte join-code discovery tag (`SHA-256("seam-code-tag-v2\0" || raw_code)[..8]`).
/// Does NOT incorporate the password so mDNS cannot be used as an offline password oracle.
fn compute_code_tag(raw_code: &[u8; JOIN_CODE_CHARS]) -> [u8; 8] {
    let mut h = Sha256::new();
    h.update(CODE_TAG_DOMAIN);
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
    /// 8-byte discovery tag derived solely from the normalized code (never from the password).
    code_tag: [u8; 8],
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
        let code_tag = compute_code_tag(&raw);
        let code = format_canonical_raw(&raw);
        raw.zeroize();
        Ok(Self {
            code,
            psk,
            code_tag,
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

    /// 8-byte join-code discovery tag (derived only from the normalized code).
    #[inline]
    pub fn code_tag(&self) -> [u8; 8] {
        self.code_tag
    }

    /// Lowercase 16-character hex encoding of [`Self::code_tag`], suitable for mDNS TXT records.
    pub fn code_tag_hex(&self) -> String {
        crate::membership::encode_hex(&self.code_tag)
    }

    /// Alias for [`Self::code_tag`].
    #[inline]
    pub fn tag(&self) -> [u8; 8] {
        self.code_tag
    }

    /// Alias for [`Self::code_tag_hex`].
    pub fn tag_hex(&self) -> String {
        self.code_tag_hex()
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

    #[test]
    fn space_secret_derivation_includes_password_and_keeps_code_tag_independent() {
        let s1 = SpaceSecret::from_code_and_password("k7qf-2m9x-ab", None).unwrap();
        let s2 = SpaceSecret::from_code_and_password("K7QF2-M9XAB", Some("")).unwrap();
        let s_pw = SpaceSecret::from_code_and_password("K7QF2-M9XAB", Some("hunter2")).unwrap();
        let s_pw2 = SpaceSecret::from_code_and_password("K7QF2-M9XAB", Some("other")).unwrap();
        let s_code2 = SpaceSecret::from_code_and_password("K7QF2-M9XAC", Some("hunter2")).unwrap();

        assert_eq!(s1.code(), "K7QF2-M9XAB");
        assert!(!s1.has_password());
        assert!(s_pw.has_password());

        // None and Some("") produce the exact same PSK.
        assert_eq!(s1.psk(), s2.psk());
        // Different passwords produce different PSKs.
        assert_ne!(s1.psk(), s_pw.psk());
        assert_ne!(s_pw.psk(), s_pw2.psk());
        // Different codes produce different PSKs and different code_tags.
        assert_ne!(s_pw.psk(), s_code2.psk());
        assert_ne!(s_pw.code_tag(), s_code2.code_tag());

        // Code tag depends ONLY on the code (not password) so mDNS doesn't leak password oracle.
        assert_eq!(s1.code_tag(), s_pw.code_tag());
        assert_eq!(s_pw.code_tag(), s_pw2.code_tag());
        assert_eq!(s1.code_tag_hex().len(), 16);
    }
}
