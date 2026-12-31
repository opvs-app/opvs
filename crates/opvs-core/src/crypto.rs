use std::fmt;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{anyhow, bail, Result};
use base64::engine::general_purpose::{
    STANDARD as B64, STANDARD_NO_PAD as B64_NO_PAD, URL_SAFE as B64_URL,
    URL_SAFE_NO_PAD as B64_URL_NO_PAD,
};
use base64::Engine as _;
use hkdf::Hkdf;
use p256::ecdh::diffie_hellman;
use p256::elliptic_curve::sec1::ToEncodedPoint;
use p256::{PublicKey, SecretKey};
use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};

pub const AES_KEY_LEN: usize = 32;
pub const AES_NONCE_LEN: usize = 12;

/// Эфемерная пара ключей P-256 участника на время сессии в комнате.
pub struct IdentityKeyPair {
    secret: SecretKey,
}

impl fmt::Debug for IdentityKeyPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IdentityKeyPair")
            .field("public_b64", &self.public_key_b64())
            .field("secret", &"[REDACTED]")
            .finish()
    }
}

/// Результат рукопожатия ECDH P-256 + HKDF-SHA256 между двумя участниками.
#[derive(Debug, Clone)]
pub struct PairwiseSession {
    pub cipher: RoomCipher,
    /// Короткий код сверки (SAS) для проверки отсутствия MITM, например "482-917 • A4F9".
    pub sas_code: String,
}

impl IdentityKeyPair {
    pub fn generate() -> Self {
        let secret = SecretKey::random(&mut OsRng);
        Self { secret }
    }

    /// Несжатый 65-байтный SEC1 публичный ключ (совместим со стандартом P-256).
    pub fn public_key_bytes(&self) -> Vec<u8> {
        self.secret
            .public_key()
            .to_encoded_point(false)
            .as_bytes()
            .to_vec()
    }

    pub fn public_key_b64(&self) -> String {
        B64.encode(self.public_key_bytes())
    }

    /// Выводит общий симметричный ключ AES-256-GCM и детерминированный SAS-код.
    pub fn derive_pairwise(&self, peer_pub_bytes: &[u8], room_id: &str) -> Result<PairwiseSession> {
        let peer_pub = PublicKey::from_sec1_bytes(peer_pub_bytes)
            .map_err(|e| anyhow!("Некорректный публичный ключ P-256: {e}"))?;

        let shared = diffie_hellman(self.secret.to_nonzero_scalar(), peer_pub.as_affine());
        let salt = format!("opvs-ecdh-v1:{room_id}");
        let hk = Hkdf::<Sha256>::new(Some(salt.as_bytes()), &shared.raw_secret_bytes()[..]);

        let mut key = [0u8; AES_KEY_LEN];
        hk.expand(b"opvs-pairwise-aes256gcm-v1", &mut key)
            .map_err(|_| anyhow!("Ошибка HKDF expand"))?;

        let my_pub = self.public_key_bytes();
        let peer_pub_encoded = peer_pub.to_encoded_point(false);
        let peer_pub_norm = peer_pub_encoded.as_bytes();
        let (first, second) = if my_pub.as_slice() <= peer_pub_norm {
            (my_pub.as_slice(), peer_pub_norm)
        } else {
            (peer_pub_norm, my_pub.as_slice())
        };

        let mut hasher = Sha256::new();
        hasher.update(b"opvs-sas-v1:");
        hasher.update(room_id.as_bytes());
        hasher.update(first);
        hasher.update(second);
        hasher.update(&shared.raw_secret_bytes()[..]);
        let digest = hasher.finalize();

        let num = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) % 1_000_000;
        let sas_code = format!(
            "{:03}-{:03} • {:02X}{:02X}",
            num / 1000,
            num % 1000,
            digest[4],
            digest[5]
        );

        Ok(PairwiseSession {
            cipher: RoomCipher::from_bytes(key),
            sas_code,
        })
    }

    pub fn derive_pairwise_b64(
        &self,
        peer_pub_b64: &str,
        room_id: &str,
    ) -> Result<PairwiseSession> {
        let bytes = B64
            .decode(peer_pub_b64.trim())
            .map_err(|e| anyhow!("Некорректный Base64 публичного ключа: {e}"))?;
        self.derive_pairwise(&bytes, room_id)
    }
}

/// Симметричный шифр комнаты на базе AES-256-GCM.
#[derive(Clone)]
pub struct RoomCipher {
    key: [u8; AES_KEY_LEN],
}

impl fmt::Debug for RoomCipher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RoomCipher")
            .field("fingerprint", &self.fingerprint())
            .field("key", &"[REDACTED]")
            .finish()
    }
}

fn normalize_key_b64(raw: &str) -> String {
    let compact: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    compact
        .replace("%2B", "+")
        .replace("%2b", "+")
        .replace("%2F", "/")
        .replace("%2f", "/")
        .replace("%3D", "=")
        .replace("%3d", "=")
}

impl RoomCipher {
    pub fn random() -> Self {
        let mut key = [0u8; AES_KEY_LEN];
        OsRng.fill_bytes(&mut key);
        Self { key }
    }

    pub fn from_bytes(key: [u8; AES_KEY_LEN]) -> Self {
        Self { key }
    }

    /// Декодирует 32-байтный ключ комнаты из URL-safe Base64 (без паддинга или с ним)
    /// либо из старого стандартного Base64 (полная обратная совместимость).
    pub fn from_b64(raw: &str) -> Result<Self> {
        let clean = normalize_key_b64(raw);
        if clean.is_empty() {
            bail!("Пустой ключ комнаты");
        }
        let decoded = B64_URL_NO_PAD
            .decode(&clean)
            .or_else(|_| B64_URL.decode(&clean))
            .or_else(|_| B64.decode(&clean))
            .or_else(|_| B64_NO_PAD.decode(&clean))
            .map_err(|e| anyhow!("Некорректный Base64 ключа комнаты: {e}"))?;
        if decoded.len() != AES_KEY_LEN {
            bail!(
                "Неверная длина ключа комнаты: {} байт (ожидалось {AES_KEY_LEN})",
                decoded.len()
            );
        }
        let mut key = [0u8; AES_KEY_LEN];
        key.copy_from_slice(&decoded);
        Ok(Self { key })
    }

    /// Кодирует ключ комнаты в URL-safe Base64 без `/` , `+` и `=` (43 символа).
    pub fn to_b64(&self) -> String {
        B64_URL_NO_PAD.encode(self.key)
    }

    /// Короткий визуальный отпечаток ключа комнаты (не раскрывает сам ключ).
    pub fn fingerprint(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"opvs-room-fp-v1:");
        hasher.update(self.key);
        let d = hasher.finalize();
        format!("{:02X}{:02X}-{:02X}{:02X}", d[0], d[1], d[2], d[3])
    }

    pub fn encrypt(&self, plaintext: &[u8], aad: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
        let cipher = Aes256Gcm::new_from_slice(&self.key)
            .map_err(|_| anyhow!("Ошибка инициализации AES-256-GCM"))?;
        let mut nonce_bytes = [0u8; AES_NONCE_LEN];
        OsRng.fill_bytes(&mut nonce_bytes);
        let nonce = Nonce::from(nonce_bytes);

        let ciphertext = cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: plaintext,
                    aad,
                },
            )
            .map_err(|_| anyhow!("Ошибка шифрования AES-256-GCM"))?;

        Ok((nonce_bytes.to_vec(), ciphertext))
    }

    pub fn decrypt(&self, nonce_bytes: &[u8], ciphertext: &[u8], aad: &[u8]) -> Result<Vec<u8>> {
        let nonce_arr: [u8; AES_NONCE_LEN] = nonce_bytes.try_into().map_err(|_| {
            anyhow!(
                "Неверная длина nonce: {} байт (ожидалось {AES_NONCE_LEN})",
                nonce_bytes.len()
            )
        })?;
        let cipher = Aes256Gcm::new_from_slice(&self.key)
            .map_err(|_| anyhow!("Ошибка инициализации AES-256-GCM"))?;
        let nonce = Nonce::from(nonce_arr);

        cipher
            .decrypt(
                &nonce,
                Payload {
                    msg: ciphertext,
                    aad,
                },
            )
            .map_err(|_| anyhow!("Ошибка расшифровки AES-256-GCM (неверный ключ или подмена)"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ecdh_and_sas_match_for_both_peers() {
        let alice = IdentityKeyPair::generate();
        let bob = IdentityKeyPair::generate();
        let room_id = "OPVS-TEST-01";

        let s_alice = alice
            .derive_pairwise_b64(&bob.public_key_b64(), room_id)
            .unwrap();
        let s_bob = bob
            .derive_pairwise_b64(&alice.public_key_b64(), room_id)
            .unwrap();

        assert_eq!(s_alice.sas_code, s_bob.sas_code);
        assert_eq!(s_alice.cipher.fingerprint(), s_bob.cipher.fingerprint());

        let (nonce, ct) = s_alice.cipher.encrypt(b"secret room key", b"aad").unwrap();
        let pt = s_bob.cipher.decrypt(&nonce, &ct, b"aad").unwrap();
        assert_eq!(pt, b"secret room key");
    }

    #[test]
    fn sas_matches_for_compressed_and_uncompressed_sec1_peer_key() {
        let alice = IdentityKeyPair::generate();
        let bob = IdentityKeyPair::generate();
        let room_id = "OPVS-TEST-SEC1";

        let bob_uncompressed = bob.public_key_bytes();
        let bob_compressed = bob.secret.public_key().to_encoded_point(true);
        assert_eq!(bob_uncompressed.len(), 65);
        assert_eq!(bob_compressed.as_bytes().len(), 33);

        let s_uncomp = alice.derive_pairwise(&bob_uncompressed, room_id).unwrap();
        let s_comp = alice
            .derive_pairwise(bob_compressed.as_bytes(), room_id)
            .unwrap();
        let s_bob = bob
            .derive_pairwise(&alice.public_key_bytes(), room_id)
            .unwrap();

        assert_eq!(s_uncomp.sas_code, s_comp.sas_code);
        assert_eq!(s_comp.sas_code, s_bob.sas_code);
        assert_eq!(s_uncomp.cipher.fingerprint(), s_comp.cipher.fingerprint());
    }

    #[test]
    fn aes_gcm_rejects_tampered_aad_or_ciphertext() {
        let cipher = RoomCipher::random();
        let (nonce, mut ct) = cipher.encrypt(b"sync:play:42.5", b"room-A").unwrap();

        assert!(cipher.decrypt(&nonce, &ct, b"room-B").is_err());

        ct[0] ^= 0xFF;
        assert!(cipher.decrypt(&nonce, &ct, b"room-A").is_err());
    }

    #[test]
    fn room_key_b64_is_url_safe_without_padding() {
        let raw_key = [
            0xfb, 0xff, 0xfe, 0xef, 0xbe, 0xfb, 0xff, 0xfe, 0x10, 0x20, 0x30, 0x40, 0x50, 0x60,
            0x70, 0x80, 0xfb, 0xff, 0xfe, 0xef, 0xbe, 0xfb, 0xff, 0xfe, 0x01, 0x02, 0x03, 0x04,
            0x05, 0x06, 0x07, 0x08,
        ];
        let k1 = RoomCipher::from_bytes(raw_key);
        let encoded = k1.to_b64();
        assert_eq!(encoded.len(), 43);
        assert!(!encoded.contains('/'));
        assert!(!encoded.contains('+'));
        assert!(!encoded.contains('='));

        let k2 = RoomCipher::from_b64(&encoded).unwrap();
        assert_eq!(k1.fingerprint(), k2.fingerprint());
    }

    #[test]
    fn room_key_from_b64_supports_legacy_standard_and_percent_encoded() {
        let raw_key = [
            0xfb, 0xff, 0xfe, 0xef, 0xbe, 0xfb, 0xff, 0xfe, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66,
            0x77, 0x88, 0xfb, 0xff, 0xfe, 0xef, 0xbe, 0xfb, 0xff, 0xfe, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff, 0x00, 0x99,
        ];
        let orig = RoomCipher::from_bytes(raw_key);
        let legacy_std = B64.encode(raw_key);
        let legacy_no_pad = B64_NO_PAD.encode(raw_key);
        let url_padded = B64_URL.encode(raw_key);
        let percent_encoded = legacy_std
            .replace('+', "%2B")
            .replace('/', "%2F")
            .replace('=', "%3D");

        assert!(legacy_std.contains('+'));
        assert!(legacy_std.contains('/'));
        assert!(legacy_std.ends_with('='));

        for variant in [legacy_std, legacy_no_pad, url_padded, percent_encoded] {
            let parsed = RoomCipher::from_b64(&variant).unwrap();
            assert_eq!(parsed.fingerprint(), orig.fingerprint());
            let (nonce, ct) = orig.encrypt(b"compat", b"aad").unwrap();
            assert_eq!(parsed.decrypt(&nonce, &ct, b"aad").unwrap(), b"compat");
        }
    }
}
