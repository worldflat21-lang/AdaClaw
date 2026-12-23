//! `SecretStore` — Runtime AEAD secret encryption using ChaCha20-Poly1305 with
//! `zeroize` enabled on cipher state and `secrecy::Secret<String>` return values.

use anyhow::{Result, anyhow};
use chacha20poly1305::{
    ChaCha20Poly1305, Nonce,
    aead::{Aead, AeadCore, KeyInit, OsRng, Payload},
};
use secrecy::Secret;
use zeroize::Zeroizing;

pub struct SecretStore {
    cipher: ChaCha20Poly1305,
}

impl SecretStore {
    pub fn new(key: &[u8; 32]) -> Self {
        let cipher = ChaCha20Poly1305::new(key.into());
        Self { cipher }
    }

    /// Generate a 256-bit key wrapped in [`Zeroizing`] so it is wiped on drop.
    pub fn generate_zeroizing_key() -> Zeroizing<[u8; 32]> {
        Zeroizing::new(ChaCha20Poly1305::generate_key(&mut OsRng).into())
    }

    pub fn generate_key() -> [u8; 32] {
        ChaCha20Poly1305::generate_key(&mut OsRng).into()
    }

    pub fn encrypt(&self, plaintext: &str) -> Result<Vec<u8>> {
        self.encrypt_with_aad(plaintext, b"")
    }

    /// Encrypt with Associated Authenticated Data (e.g., secret name) to prevent
    /// ciphertext substitution between different secret slots.
    pub fn encrypt_with_aad(&self, plaintext: &str, aad: &[u8]) -> Result<Vec<u8>> {
        let nonce = ChaCha20Poly1305::generate_nonce(&mut OsRng);
        let mut ciphertext = self
            .cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: plaintext.as_bytes(),
                    aad,
                },
            )
            .map_err(|e| anyhow!("Encryption failed: {:?}", e))?;

        let mut result = nonce.to_vec();
        result.append(&mut ciphertext);
        Ok(result)
    }

    pub fn decrypt(&self, encrypted: &[u8]) -> Result<Secret<String>> {
        self.decrypt_with_aad(encrypted, b"")
    }

    pub fn decrypt_with_aad(&self, encrypted: &[u8], aad: &[u8]) -> Result<Secret<String>> {
        if encrypted.len() < 12 {
            return Err(anyhow!("Invalid ciphertext length"));
        }
        let (nonce_bytes, ciphertext) = encrypted.split_at(12);
        let nonce = Nonce::from_slice(nonce_bytes);

        let plaintext = self
            .cipher
            .decrypt(
                nonce,
                Payload {
                    msg: ciphertext,
                    aad,
                },
            )
            .map_err(|e| anyhow!("Decryption failed: {:?}", e))?;

        let s = String::from_utf8(plaintext).map_err(|e| anyhow!("Invalid UTF-8: {:?}", e))?;
        Ok(Secret::new(s))
    }
}
