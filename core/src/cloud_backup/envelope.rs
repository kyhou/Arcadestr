//! Passphrase-encrypted backup envelope for a single local Nostr account.
//!
//! The whole payload — secret key, public key and display label — is
//! encrypted, so the storage provider learns nothing about the identity.
//! The header (format, version, KDF parameters, salt) is authenticated as
//! associated data, so tampering with it fails decryption.

use base64::{engine::general_purpose::STANDARD, Engine};
use chacha20poly1305::{
    aead::{Aead, KeyInit, Payload},
    XChaCha20Poly1305, XNonce,
};
use nostr::{Keys, PublicKey};
use rand::TryRng;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use unicode_normalization::UnicodeNormalization;
use zeroize::{Zeroize, Zeroizing};

pub const BACKUP_FORMAT: &str = "arcadestr-key-backup";
pub const BACKUP_VERSION: u32 = 1;
/// Minimum passphrase length. The ciphertext lives in a cloud account, so it
/// must withstand offline guessing by anyone who gains access to that account.
pub const MIN_PASSPHRASE_CHARS: usize = 12;
/// Upper bound on accepted backup size; real envelopes are well under 2 KiB.
pub const MAX_BACKUP_BYTES: usize = 16 * 1024;

const KDF_ALG: &str = "scrypt";
/// scrypt N = 2^17 (128 MiB), the NIP-49 default. Unit tests use the
/// minimum so the suite stays fast in debug builds.
const DEFAULT_LOG_N: u8 = if cfg!(test) { MIN_LOG_N } else { 17 };
/// Bounds on accepted scrypt cost. The upper bound stops a planted file from
/// forcing gigabytes of memory use during a scan.
const MIN_LOG_N: u8 = 10;
const MAX_LOG_N: u8 = 17;
const SCRYPT_R: u32 = 8;
const SCRYPT_P: u32 = 1;
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 24;
const KEY_LEN: usize = 32;
const MAX_NAME_CHARS: usize = 100;
const MAX_PICTURE_CHARS: usize = 2048;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum BackupError {
    #[error(
        "Use a backup passphrase of at least {MIN_PASSPHRASE_CHARS} characters, not a numeric PIN"
    )]
    WeakPassphrase,
    #[error("Backup file is too large")]
    TooLarge,
    #[error("Backup file is malformed")]
    Malformed,
    #[error("Backup file is not an Arcadestr key backup")]
    UnsupportedFormat,
    #[error("Backup version {0} is not supported")]
    UnsupportedVersion(u32),
    #[error("Backup key-derivation parameters are not supported")]
    UnsupportedKdf,
    #[error("Wrong passphrase or corrupted backup")]
    DecryptionFailed,
    #[error("Backup contents do not match their public key")]
    KeyMismatch,
    #[error("Secure random generation failed")]
    Random,
    #[error("Backup encryption failed")]
    EncryptionFailed,
}

/// Non-secret display metadata stored (encrypted) with the key so the restore
/// screen can label accounts without any network request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupLabel {
    pub name: Option<String>,
    pub picture: Option<String>,
}

impl BackupLabel {
    /// Bound lengths, strip control characters, and keep only `https://`
    /// pictures. Applied both when writing and after decrypting.
    pub fn sanitized(self) -> Self {
        let name = self
            .name
            .map(|name| {
                name.chars()
                    .filter(|ch| !ch.is_control())
                    .take(MAX_NAME_CHARS)
                    .collect::<String>()
                    .trim()
                    .to_string()
            })
            .filter(|name| !name.is_empty());
        let picture = self
            .picture
            .map(|p| p.trim().to_string())
            .filter(|picture| {
                picture.len() <= MAX_PICTURE_CHARS
                    && picture.starts_with("https://")
                    && !picture
                        .chars()
                        .any(|ch| ch.is_control() || ch.is_whitespace())
            });
        Self { name, picture }
    }
}

/// A successfully decrypted backup.
pub struct DecryptedBackup {
    pub keys: Keys,
    pub created_at: i64,
    pub label: BackupLabel,
}

impl DecryptedBackup {
    pub fn public_key(&self) -> PublicKey {
        self.keys.public_key()
    }
}

#[derive(Serialize, Deserialize)]
struct EnvelopeWire {
    format: String,
    v: u32,
    kdf: KdfWire,
    nonce: String,
    ciphertext: String,
}

#[derive(Serialize, Deserialize)]
struct KdfWire {
    alg: String,
    log_n: u8,
    r: u32,
    p: u32,
    salt: String,
}

#[derive(Serialize, Deserialize)]
struct PlaintextWire {
    secret_key: String,
    pubkey: String,
    created_at: i64,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    picture: Option<String>,
}

impl Drop for PlaintextWire {
    fn drop(&mut self) {
        self.secret_key.zeroize();
    }
}

pub fn validate_passphrase(passphrase: &str) -> Result<(), BackupError> {
    if passphrase.trim().is_empty()
        || passphrase.chars().count() < MIN_PASSPHRASE_CHARS
        || passphrase.trim().chars().all(|ch| ch.is_ascii_digit())
    {
        return Err(BackupError::WeakPassphrase);
    }
    Ok(())
}

/// Encrypt `keys` into a serialized backup envelope.
pub fn encrypt_backup(
    keys: &Keys,
    passphrase: &str,
    label: BackupLabel,
    created_at: i64,
) -> Result<Vec<u8>, BackupError> {
    encrypt_backup_with_cost(keys, passphrase, label, created_at, DEFAULT_LOG_N)
}

pub(crate) fn encrypt_backup_with_cost(
    keys: &Keys,
    passphrase: &str,
    label: BackupLabel,
    created_at: i64,
    log_n: u8,
) -> Result<Vec<u8>, BackupError> {
    validate_passphrase(passphrase)?;
    if !(MIN_LOG_N..=MAX_LOG_N).contains(&log_n) {
        return Err(BackupError::UnsupportedKdf);
    }

    let mut salt = [0u8; SALT_LEN];
    let mut nonce = [0u8; NONCE_LEN];
    rand::rng()
        .try_fill_bytes(&mut salt)
        .map_err(|_| BackupError::Random)?;
    rand::rng()
        .try_fill_bytes(&mut nonce)
        .map_err(|_| BackupError::Random)?;

    let label = label.sanitized();
    let plaintext = PlaintextWire {
        secret_key: keys.secret_key().to_secret_hex(),
        pubkey: keys.public_key().to_hex(),
        created_at,
        name: label.name,
        picture: label.picture,
    };
    let plaintext_bytes =
        Zeroizing::new(serde_json::to_vec(&plaintext).map_err(|_| BackupError::EncryptionFailed)?);

    let kdf = KdfWire {
        alg: KDF_ALG.to_string(),
        log_n,
        r: SCRYPT_R,
        p: SCRYPT_P,
        salt: STANDARD.encode(salt),
    };
    let aad = associated_data(BACKUP_VERSION, &kdf);
    let key = derive_key(passphrase, &salt, log_n)?;
    let cipher = XChaCha20Poly1305::new_from_slice(key.as_slice())
        .map_err(|_| BackupError::EncryptionFailed)?;
    let ciphertext = cipher
        .encrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: plaintext_bytes.as_slice(),
                aad: aad.as_bytes(),
            },
        )
        .map_err(|_| BackupError::EncryptionFailed)?;

    let envelope = EnvelopeWire {
        format: BACKUP_FORMAT.to_string(),
        v: BACKUP_VERSION,
        kdf,
        nonce: STANDARD.encode(nonce),
        ciphertext: STANDARD.encode(ciphertext),
    };
    serde_json::to_vec(&envelope).map_err(|_| BackupError::EncryptionFailed)
}

/// Decrypt and validate a serialized backup envelope.
pub fn decrypt_backup(bytes: &[u8], passphrase: &str) -> Result<DecryptedBackup, BackupError> {
    if bytes.len() > MAX_BACKUP_BYTES {
        return Err(BackupError::TooLarge);
    }
    let envelope: EnvelopeWire =
        serde_json::from_slice(bytes).map_err(|_| BackupError::Malformed)?;
    if envelope.format != BACKUP_FORMAT {
        return Err(BackupError::UnsupportedFormat);
    }
    if envelope.v != BACKUP_VERSION {
        return Err(BackupError::UnsupportedVersion(envelope.v));
    }
    let kdf = &envelope.kdf;
    if kdf.alg != KDF_ALG
        || kdf.r != SCRYPT_R
        || kdf.p != SCRYPT_P
        || !(MIN_LOG_N..=MAX_LOG_N).contains(&kdf.log_n)
    {
        return Err(BackupError::UnsupportedKdf);
    }
    let salt: [u8; SALT_LEN] = decode_fixed(&kdf.salt)?;
    let nonce: [u8; NONCE_LEN] = decode_fixed(&envelope.nonce)?;
    let ciphertext = STANDARD
        .decode(&envelope.ciphertext)
        .map_err(|_| BackupError::Malformed)?;

    let aad = associated_data(envelope.v, kdf);
    let key = derive_key(passphrase, &salt, kdf.log_n)?;
    let cipher = XChaCha20Poly1305::new_from_slice(key.as_slice())
        .map_err(|_| BackupError::DecryptionFailed)?;
    let plaintext_bytes = Zeroizing::new(
        cipher
            .decrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: ciphertext.as_slice(),
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| BackupError::DecryptionFailed)?,
    );

    let plaintext: PlaintextWire =
        serde_json::from_slice(plaintext_bytes.as_slice()).map_err(|_| BackupError::Malformed)?;
    if plaintext.secret_key.len() != KEY_LEN * 2 {
        return Err(BackupError::Malformed);
    }
    let keys = Keys::parse(&plaintext.secret_key).map_err(|_| BackupError::Malformed)?;
    let stored_pubkey =
        PublicKey::from_hex(&plaintext.pubkey).map_err(|_| BackupError::Malformed)?;
    if keys.public_key() != stored_pubkey {
        return Err(BackupError::KeyMismatch);
    }

    Ok(DecryptedBackup {
        keys,
        created_at: plaintext.created_at,
        label: BackupLabel {
            name: plaintext.name.clone(),
            picture: plaintext.picture.clone(),
        }
        .sanitized(),
    })
}

fn associated_data(version: u32, kdf: &KdfWire) -> String {
    format!(
        "{BACKUP_FORMAT}|v{version}|{}|{}|{}|{}|{}",
        kdf.alg, kdf.log_n, kdf.r, kdf.p, kdf.salt
    )
}

fn derive_key(
    passphrase: &str,
    salt: &[u8; SALT_LEN],
    log_n: u8,
) -> Result<Zeroizing<[u8; KEY_LEN]>, BackupError> {
    let normalized = Zeroizing::new(passphrase.nfkc().collect::<String>());
    let params = scrypt::Params::new(log_n, SCRYPT_R, SCRYPT_P, KEY_LEN)
        .map_err(|_| BackupError::UnsupportedKdf)?;
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    scrypt::scrypt(normalized.as_bytes(), salt, &params, key.as_mut_slice())
        .map_err(|_| BackupError::UnsupportedKdf)?;
    Ok(key)
}

fn decode_fixed<const N: usize>(value: &str) -> Result<[u8; N], BackupError> {
    let bytes = STANDARD.decode(value).map_err(|_| BackupError::Malformed)?;
    bytes.try_into().map_err(|_| BackupError::Malformed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASS: &str = "correct horse battery";
    const FAST: u8 = MIN_LOG_N;

    fn encrypt(keys: &Keys, label: BackupLabel) -> Vec<u8> {
        encrypt_backup_with_cost(keys, PASS, label, 1_700_000_000, FAST).expect("encrypt")
    }

    fn mutate(bytes: &[u8], f: impl FnOnce(&mut serde_json::Value)) -> Vec<u8> {
        let mut value: serde_json::Value = serde_json::from_slice(bytes).expect("json");
        f(&mut value);
        serde_json::to_vec(&value).expect("json")
    }

    #[test]
    fn round_trip_preserves_key_label_and_timestamp() {
        let keys = Keys::generate();
        let label = BackupLabel {
            name: Some("Player One".into()),
            picture: Some("https://example.com/a.png".into()),
        };
        let restored = decrypt_backup(&encrypt(&keys, label.clone()), PASS).expect("decrypt");
        assert_eq!(restored.public_key(), keys.public_key());
        assert_eq!(
            restored.keys.secret_key().to_secret_hex(),
            keys.secret_key().to_secret_hex()
        );
        assert_eq!(restored.label, label);
        assert_eq!(restored.created_at, 1_700_000_000);
    }

    #[test]
    fn envelope_does_not_expose_identity_in_plaintext() {
        let keys = Keys::generate();
        let bytes = encrypt(
            &keys,
            BackupLabel {
                name: Some("Secret Alt".into()),
                picture: None,
            },
        );
        let text = String::from_utf8(bytes).expect("utf8");
        assert!(!text.contains(&keys.public_key().to_hex()));
        assert!(!text.contains(&keys.secret_key().to_secret_hex()));
        assert!(!text.contains("Secret Alt"));
    }

    #[test]
    fn wrong_passphrase_is_rejected() {
        let bytes = encrypt(&Keys::generate(), BackupLabel::default());
        assert_eq!(
            decrypt_backup(&bytes, "incorrect horse battery").err(),
            Some(BackupError::DecryptionFailed)
        );
    }

    #[test]
    fn weak_passphrases_are_rejected_on_encrypt() {
        for weak in ["", "            ", "short", "elevenchars", "123456789012"] {
            assert_eq!(
                encrypt_backup_with_cost(&Keys::generate(), weak, BackupLabel::default(), 0, FAST)
                    .err(),
                Some(BackupError::WeakPassphrase),
                "{weak:?}"
            );
        }
    }

    #[test]
    fn tampered_header_fails_authentication() {
        let bytes = encrypt(&Keys::generate(), BackupLabel::default());
        let tampered = mutate(&bytes, |v| {
            v["kdf"]["salt"] = serde_json::json!(STANDARD.encode([7u8; SALT_LEN]));
        });
        assert_eq!(
            decrypt_backup(&tampered, PASS).err(),
            Some(BackupError::DecryptionFailed)
        );
    }

    #[test]
    fn tampered_ciphertext_fails_authentication() {
        let bytes = encrypt(&Keys::generate(), BackupLabel::default());
        let tampered = mutate(&bytes, |v| {
            let mut ct = STANDARD
                .decode(v["ciphertext"].as_str().expect("ct"))
                .expect("b64");
            ct[0] ^= 0x01;
            v["ciphertext"] = serde_json::json!(STANDARD.encode(ct));
        });
        assert_eq!(
            decrypt_backup(&tampered, PASS).err(),
            Some(BackupError::DecryptionFailed)
        );
    }

    #[test]
    fn foreign_and_malformed_files_are_rejected() {
        let bytes = encrypt(&Keys::generate(), BackupLabel::default());
        assert_eq!(
            decrypt_backup(b"not json", PASS).err(),
            Some(BackupError::Malformed)
        );
        assert_eq!(
            decrypt_backup(b"{}", PASS).err(),
            Some(BackupError::Malformed)
        );
        assert_eq!(
            decrypt_backup(&mutate(&bytes, |v| v["format"] = "wisp".into()), PASS).err(),
            Some(BackupError::UnsupportedFormat)
        );
        assert_eq!(
            decrypt_backup(&mutate(&bytes, |v| v["v"] = 2.into()), PASS).err(),
            Some(BackupError::UnsupportedVersion(2))
        );
        assert_eq!(
            decrypt_backup(&mutate(&bytes, |v| v["nonce"] = "AAAA".into()), PASS).err(),
            Some(BackupError::Malformed)
        );
        assert_eq!(
            decrypt_backup(&vec![b' '; MAX_BACKUP_BYTES + 1], PASS).err(),
            Some(BackupError::TooLarge)
        );
    }

    #[test]
    fn excessive_or_unknown_kdf_parameters_are_rejected_before_derivation() {
        let bytes = encrypt(&Keys::generate(), BackupLabel::default());
        for change in [
            serde_json::json!({ "log_n": MAX_LOG_N + 1 }),
            serde_json::json!({ "log_n": MIN_LOG_N - 1 }),
            serde_json::json!({ "r": 16 }),
            serde_json::json!({ "p": 4 }),
            serde_json::json!({ "alg": "pbkdf2" }),
        ] {
            let tampered = mutate(&bytes, |v| {
                for (key, value) in change.as_object().expect("object") {
                    v["kdf"][key] = value.clone();
                }
            });
            assert_eq!(
                decrypt_backup(&tampered, PASS).err(),
                Some(BackupError::UnsupportedKdf),
                "{change}"
            );
        }
    }

    /// Builds a validly encrypted envelope around an arbitrary plaintext so
    /// the post-decryption checks can be exercised.
    fn seal_plaintext(plaintext: &serde_json::Value) -> Vec<u8> {
        let salt = [3u8; SALT_LEN];
        let nonce = [5u8; NONCE_LEN];
        let kdf = KdfWire {
            alg: KDF_ALG.into(),
            log_n: FAST,
            r: SCRYPT_R,
            p: SCRYPT_P,
            salt: STANDARD.encode(salt),
        };
        let aad = associated_data(BACKUP_VERSION, &kdf);
        let key = derive_key(PASS, &salt, FAST).expect("kdf");
        let cipher = XChaCha20Poly1305::new_from_slice(key.as_slice()).expect("cipher");
        let ct = cipher
            .encrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: &serde_json::to_vec(plaintext).expect("json"),
                    aad: aad.as_bytes(),
                },
            )
            .expect("encrypt");
        serde_json::to_vec(&EnvelopeWire {
            format: BACKUP_FORMAT.into(),
            v: BACKUP_VERSION,
            kdf,
            nonce: STANDARD.encode(nonce),
            ciphertext: STANDARD.encode(ct),
        })
        .expect("json")
    }

    #[test]
    fn mismatched_public_key_is_rejected() {
        let keys = Keys::generate();
        let other = Keys::generate();
        let sealed = seal_plaintext(&serde_json::json!({
            "secret_key": keys.secret_key().to_secret_hex(),
            "pubkey": other.public_key().to_hex(),
            "created_at": 0,
        }));
        assert_eq!(
            decrypt_backup(&sealed, PASS).err(),
            Some(BackupError::KeyMismatch)
        );
    }

    #[test]
    fn non_hex_or_nsec_secret_is_rejected() {
        let keys = Keys::generate();
        use nostr::ToBech32;
        let nsec = keys.secret_key().to_bech32().expect("nsec");
        let sealed = seal_plaintext(&serde_json::json!({
            "secret_key": nsec,
            "pubkey": keys.public_key().to_hex(),
            "created_at": 0,
        }));
        assert_eq!(
            decrypt_backup(&sealed, PASS).err(),
            Some(BackupError::Malformed)
        );
    }

    #[test]
    fn decrypted_labels_are_sanitized() {
        let keys = Keys::generate();
        let sealed = seal_plaintext(&serde_json::json!({
            "secret_key": keys.secret_key().to_secret_hex(),
            "pubkey": keys.public_key().to_hex(),
            "created_at": 0,
            "name": format!("  Na\u{0007}me{}", "x".repeat(500)),
            "picture": "javascript:alert(1)",
        }));
        let restored = decrypt_backup(&sealed, PASS).expect("decrypt");
        let name = restored.label.name.expect("name");
        assert!(name.starts_with("Name"));
        assert_eq!(name.chars().count(), MAX_NAME_CHARS - 2);
        assert_eq!(restored.label.picture, None);
    }

    #[test]
    fn passphrase_is_unicode_normalized() {
        let keys = Keys::generate();
        // "é" precomposed vs. decomposed must derive the same key.
        let composed = "caf\u{00e9} passphrase!";
        let decomposed = "cafe\u{0301} passphrase!";
        let bytes = encrypt_backup_with_cost(&keys, composed, BackupLabel::default(), 0, FAST)
            .expect("enc");
        assert!(decrypt_backup(&bytes, decomposed).is_ok());
    }
}
