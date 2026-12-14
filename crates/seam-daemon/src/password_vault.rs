//! Where the Space owner's join password is kept so that the owner can look it up later.
//!
//! `config.json` holds only the Argon2id key derived from the password, never the password. To
//! show it again it has to be kept somewhere, and that place is the operating system's own
//! protection for the signed-in user:
//!
//! - Windows: a file in the config directory, encrypted with DPAPI (`CryptProtectData`). Only the
//!   same Windows account on the same computer can decrypt it.
//! - macOS: a generic password item in the login keychain.
//! - Linux: an item in the desktop's keyring, through the freedesktop Secret Service (GNOME
//!   Keyring, KDE's wallet, KeePassXC). A desktop without one has no protected place, and then
//!   the password is not written anywhere.
//! - Elsewhere, in tests, and when the OS store refuses: memory only, gone when the app exits.
//!
//! Only the owner's computer ever writes here: the password is stored by `create_space`,
//! `change_password` and `regenerate_code`, which are owner-only. The password never goes into a
//! log line, an error message, a snapshot or a message to another computer.

use std::path::PathBuf;
use std::sync::Mutex;

use anyhow::Result;
use uuid::Uuid;
use zeroize::Zeroizing;

/// Which store an [`crate::Engine`] uses for the owner's Space password.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PasswordVaultKind {
    /// The operating system's protected store (DPAPI file on Windows, Keychain on macOS, the
    /// desktop's keyring on Linux).
    #[default]
    Os,
    /// Process memory only. For tests and tools: touches nothing outside the process.
    Memory,
}

/// Name of the DPAPI-encrypted file in the config directory (Windows).
#[cfg(windows)]
const VAULT_FILE: &str = "space-password.bin";

/// One slot: the password of the Space this computer owns, tagged with that Space's ID so a
/// leftover entry of an earlier Space is never shown for another one.
pub(crate) struct PasswordVault {
    kind: PasswordVaultKind,
    #[cfg_attr(not(windows), allow(dead_code))]
    dir: PathBuf,
    memory: Mutex<Option<(Uuid, Zeroizing<String>)>>,
}

impl PasswordVault {
    pub(crate) fn new(kind: PasswordVaultKind, dir: PathBuf) -> Self {
        Self {
            kind,
            dir,
            memory: Mutex::new(None),
        }
    }

    /// Remember `password` as the password of `space_id`, replacing whatever was stored.
    pub(crate) fn save(&self, space_id: Uuid, password: &str) {
        *self.memory.lock().expect("vault lock") =
            Some((space_id, Zeroizing::new(password.to_string())));
        if self.kind == PasswordVaultKind::Os {
            if let Err(err) = self.os_save(space_id, password) {
                // The memory copy still serves until the app exits.
                tracing::warn!(error = %err, "could not store the Space password in the OS store");
            }
        }
    }

    /// The stored password of `space_id`, if there is one.
    pub(crate) fn load(&self, space_id: Uuid) -> Option<Zeroizing<String>> {
        if let Some((id, password)) = self.memory.lock().expect("vault lock").as_ref() {
            if *id == space_id {
                return Some(password.clone());
            }
        }
        if self.kind != PasswordVaultKind::Os {
            return None;
        }
        match self.os_load() {
            Ok(Some((id, password))) if id == space_id => Some(password),
            Ok(_) => None,
            Err(err) => {
                tracing::warn!(error = %err, "could not read the Space password from the OS store");
                None
            }
        }
    }

    /// Forget the stored password.
    pub(crate) fn clear(&self) {
        *self.memory.lock().expect("vault lock") = None;
        if self.kind == PasswordVaultKind::Os {
            if let Err(err) = self.os_clear() {
                tracing::warn!(error = %err, "could not remove the Space password from the OS store");
            }
        }
    }
}

/// `space_id` (16 bytes) followed by the password in UTF-8.
#[cfg(any(windows, target_os = "macos"))]
fn encode_entry(space_id: Uuid, password: &str) -> Zeroizing<Vec<u8>> {
    let mut entry = Zeroizing::new(Vec::with_capacity(16 + password.len()));
    entry.extend_from_slice(space_id.as_bytes());
    entry.extend_from_slice(password.as_bytes());
    entry
}

#[cfg(any(windows, target_os = "macos"))]
fn decode_entry(entry: &[u8]) -> Option<(Uuid, Zeroizing<String>)> {
    if entry.len() < 16 {
        return None;
    }
    let (id, password) = entry.split_at(16);
    let id = Uuid::from_slice(id).ok()?;
    let password = std::str::from_utf8(password).ok()?;
    Some((id, Zeroizing::new(password.to_string())))
}

#[cfg(windows)]
mod os {
    use std::ptr;

    use anyhow::{anyhow, Result};
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };
    use zeroize::Zeroizing;

    /// Mixed into the DPAPI key, so that another program's generic "decrypt this blob for the
    /// current user" call does not open it by accident.
    const ENTROPY: &[u8] = b"seam-space-password-v1";

    fn blob(bytes: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB {
            cbData: bytes.len() as u32,
            pbData: bytes.as_ptr().cast_mut(),
        }
    }

    /// Copy a DPAPI output buffer and free it. The copy of a decrypted buffer is wiped on drop;
    /// the original is wiped here.
    fn take(out: CRYPT_INTEGER_BLOB) -> Zeroizing<Vec<u8>> {
        // SAFETY: on success DPAPI returns `cbData` readable and writable bytes at `pbData`,
        // allocated with `LocalAlloc`, which the caller must free with `LocalFree`.
        unsafe {
            let bytes = std::slice::from_raw_parts_mut(out.pbData, out.cbData as usize);
            let copy = Zeroizing::new(bytes.to_vec());
            bytes.fill(0);
            LocalFree(out.pbData.cast());
            copy
        }
    }

    pub(super) fn protect(plain: &[u8]) -> Result<Vec<u8>> {
        let input = blob(plain);
        let entropy = blob(ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: ptr::null_mut(),
        };
        // SAFETY: every pointer refers to a live buffer of the stated length; DPAPI does not
        // write to the input blobs. `out` is filled on success.
        let ok = unsafe {
            CryptProtectData(
                &input,
                ptr::null(),
                &entropy,
                ptr::null(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 {
            return Err(anyhow!("CryptProtectData failed: {}", std::io::Error::last_os_error()));
        }
        Ok(take(out).to_vec())
    }

    pub(super) fn unprotect(cipher: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
        let input = blob(cipher);
        let entropy = blob(ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: ptr::null_mut(),
        };
        // SAFETY: as in `protect`.
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                ptr::null_mut(),
                &entropy,
                ptr::null(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 {
            return Err(anyhow!("CryptUnprotectData failed: {}", std::io::Error::last_os_error()));
        }
        Ok(take(out))
    }
}

#[cfg(windows)]
impl PasswordVault {
    fn os_save(&self, space_id: Uuid, password: &str) -> Result<()> {
        let cipher = os::protect(&encode_entry(space_id, password))?;
        seam_net::write_file_restricted(&self.dir.join(VAULT_FILE), &cipher)?;
        Ok(())
    }

    fn os_load(&self) -> Result<Option<(Uuid, Zeroizing<String>)>> {
        let cipher = match std::fs::read(self.dir.join(VAULT_FILE)) {
            Ok(cipher) => cipher,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        Ok(decode_entry(&os::unprotect(&cipher)?))
    }

    fn os_clear(&self) -> Result<()> {
        match std::fs::remove_file(self.dir.join(VAULT_FILE)) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        }
    }
}

#[cfg(target_os = "macos")]
impl PasswordVault {
    const SERVICE: &'static str = "Seam space password";
    const ACCOUNT: &'static str = "owner";
    /// `errSecItemNotFound`.
    const NOT_FOUND: i32 = -25300;

    fn os_save(&self, space_id: Uuid, password: &str) -> Result<()> {
        security_framework::passwords::set_generic_password(
            Self::SERVICE,
            Self::ACCOUNT,
            &encode_entry(space_id, password),
        )
        .map_err(|e| anyhow::anyhow!("keychain write failed ({})", e.code()))
    }

    fn os_load(&self) -> Result<Option<(Uuid, Zeroizing<String>)>> {
        match security_framework::passwords::get_generic_password(Self::SERVICE, Self::ACCOUNT) {
            Ok(entry) => Ok(decode_entry(&Zeroizing::new(entry))),
            Err(e) if e.code() == Self::NOT_FOUND => Ok(None),
            Err(e) => Err(anyhow::anyhow!("keychain read failed ({})", e.code())),
        }
    }

    fn os_clear(&self) -> Result<()> {
        match security_framework::passwords::delete_generic_password(Self::SERVICE, Self::ACCOUNT) {
            Ok(()) => Ok(()),
            Err(e) if e.code() == Self::NOT_FOUND => Ok(()),
            Err(e) => Err(anyhow::anyhow!("keychain delete failed ({})", e.code())),
        }
    }
}

#[cfg(target_os = "linux")]
mod secret_service;

#[cfg(target_os = "linux")]
impl PasswordVault {
    fn os_save(&self, space_id: Uuid, password: &str) -> Result<()> {
        secret_service::save_later(space_id, password)
    }

    fn os_load(&self) -> Result<Option<(Uuid, Zeroizing<String>)>> {
        secret_service::load_waiting()
    }

    fn os_clear(&self) -> Result<()> {
        secret_service::clear_later()
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
impl PasswordVault {
    fn os_save(&self, _space_id: Uuid, _password: &str) -> Result<()> {
        Ok(())
    }

    fn os_load(&self) -> Result<Option<(Uuid, Zeroizing<String>)>> {
        Ok(None)
    }

    fn os_clear(&self) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("seam-vault-{label}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn memory_vault_keeps_one_space_and_forgets_on_clear() {
        let vault = PasswordVault::new(PasswordVaultKind::Memory, PathBuf::new());
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        assert!(vault.load(a).is_none());
        vault.save(a, "fixture-one");
        assert_eq!(vault.load(a).unwrap().as_str(), "fixture-one");
        assert!(vault.load(b).is_none(), "another Space must not get this password");
        vault.save(b, "fixture-two");
        assert!(vault.load(a).is_none());
        vault.clear();
        assert!(vault.load(b).is_none());
    }

    /// Against a real keyring. It writes to the keyring of whoever runs it, so it runs only where
    /// `SEAM_SECRET_SERVICE_TEST=1` says a throw-away one was started for it (CI does that).
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_vault_keeps_one_password_in_the_keyring_across_a_restart() {
        if std::env::var("SEAM_SECRET_SERVICE_TEST").is_ok_and(|v| v == "1") {
            let restarted = || PasswordVault::new(PasswordVaultKind::Os, PathBuf::new());
            let (a, b) = (Uuid::from_u128(7), Uuid::from_u128(8));
            let password = "fixture-päss wörd";
            restarted().clear();
            assert!(restarted().load(a).is_none(), "an empty keyring has nothing to show");

            restarted().save(a, password);
            // A new vault stands for the app after a restart: nothing in memory.
            assert_eq!(restarted().load(a).unwrap().as_str(), password);
            assert!(restarted().load(b).is_none(), "another Space must not get this password");
            assert_eq!(secret_service::stored_items().unwrap(), 1);

            // The next Space's password takes the place of the first.
            restarted().save(b, "fixture-two");
            assert_eq!(restarted().load(b).unwrap().as_str(), "fixture-two");
            assert!(restarted().load(a).is_none());
            assert_eq!(secret_service::stored_items().unwrap(), 1);

            restarted().clear();
            assert!(restarted().load(b).is_none());
            assert_eq!(secret_service::stored_items().unwrap(), 0);
        } else {
            eprintln!("skipped: SEAM_SECRET_SERVICE_TEST is not 1");
        }
    }

    /// DPAPI only encrypts and decrypts with the signed-in account's key; the file lives in a
    /// temporary directory. Nothing of the machine's state is changed.
    #[cfg(windows)]
    #[test]
    fn windows_vault_survives_a_restart_and_the_file_does_not_contain_the_password() {
        let dir = temp_dir("dpapi");
        let space = Uuid::from_u128(7);
        let password = "fixture-päss wörd";
        PasswordVault::new(PasswordVaultKind::Os, dir.clone()).save(space, password);

        let on_disk = std::fs::read(dir.join(VAULT_FILE)).unwrap();
        let needle = password.as_bytes();
        assert!(!on_disk.windows(needle.len()).any(|w| w == needle));
        assert!(!on_disk.windows(7).any(|w| w == b"fixture"));

        // A new vault stands for the app after a restart: nothing in memory.
        let restarted = PasswordVault::new(PasswordVaultKind::Os, dir.clone());
        assert_eq!(restarted.load(space).unwrap().as_str(), password);
        assert!(restarted.load(Uuid::from_u128(8)).is_none());

        // A damaged file is "nothing stored", not a crash.
        std::fs::write(dir.join(VAULT_FILE), b"not a dpapi blob").unwrap();
        assert!(PasswordVault::new(PasswordVaultKind::Os, dir.clone()).load(space).is_none());

        restarted.clear();
        assert!(!dir.join(VAULT_FILE).exists());
        assert!(PasswordVault::new(PasswordVaultKind::Os, dir.clone()).load(space).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }
}
