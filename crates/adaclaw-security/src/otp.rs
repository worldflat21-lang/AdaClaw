//! OTP — Hardened RFC 6238 TOTP provider with constant-time comparison,
//! zeroized key material, replay-step protection, and brute-force lockout.

use anyhow::Result;
use hmac::{Hmac, Mac};
use sha1::Sha1;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

type HmacSha1 = Hmac<Sha1>;

const BASE32_ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
const MAX_FAILED_ATTEMPTS: u32 = 5;
const LOCKOUT_DURATION: Duration = Duration::from_secs(300);

fn base32_encode(data: &[u8]) -> String {
    let mut output = String::new();
    let mut buffer: u32 = 0;
    let mut bits_left: u32 = 0;

    for &byte in data {
        buffer = (buffer << 8) | byte as u32;
        bits_left += 8;
        while bits_left >= 5 {
            bits_left -= 5;
            output.push(BASE32_ALPHABET[((buffer >> bits_left) & 0x1f) as usize] as char);
        }
    }

    if bits_left > 0 {
        output.push(BASE32_ALPHABET[((buffer << (5 - bits_left)) & 0x1f) as usize] as char);
    }

    output
}

fn base32_decode(input: &str) -> Option<Vec<u8>> {
    let mut buffer: u32 = 0;
    let mut bits_left: u32 = 0;
    let mut output = Vec::new();

    for ch in input.chars() {
        let ch_upper = ch.to_ascii_uppercase();
        if ch_upper == '=' {
            continue;
        }
        let val = BASE32_ALPHABET.iter().position(|&x| x == ch_upper as u8)?;
        buffer = (buffer << 5) | val as u32;
        bits_left += 5;
        if bits_left >= 8 {
            bits_left -= 8;
            output.push((buffer >> bits_left) as u8);
        }
    }

    Some(output)
}

#[derive(Default)]
struct VerifyGuard {
    last_used_step: Option<u64>,
    failed_attempts: u32,
    locked_until: Option<Instant>,
}

/// TOTP provider (RFC 6238: SHA-1, 6 digits, 30-second step).
pub struct OtpProvider {
    secret: Zeroizing<Vec<u8>>,
    digits: u32,
    step: u64,
    skew: u64,
    guard: Mutex<VerifyGuard>,
}

impl OtpProvider {
    pub fn from_base32(secret_b32: &str) -> Result<Self> {
        let secret = base32_decode(secret_b32.trim()).ok_or_else(|| {
            anyhow::anyhow!("Invalid base32 secret: contains non-base32 characters")
        })?;
        if secret.is_empty() {
            anyhow::bail!("OTP secret must not be empty");
        }
        Ok(Self {
            secret: Zeroizing::new(secret),
            digits: 6,
            step: 30,
            skew: 1,
            guard: Mutex::new(VerifyGuard::default()),
        })
    }

    pub fn from_raw(secret: Vec<u8>) -> Self {
        Self {
            secret: Zeroizing::new(secret),
            digits: 6,
            step: 30,
            skew: 1,
            guard: Mutex::new(VerifyGuard::default()),
        }
    }

    pub fn generate_secret() -> String {
        use rand_core::{OsRng, RngCore};
        let mut bytes = Zeroizing::new([0u8; 20]);
        OsRng.fill_bytes(&mut *bytes);
        base32_encode(&*bytes)
    }

    pub fn secret_base32(&self) -> String {
        base32_encode(&self.secret)
    }

    /// Constant-time verification of a 6-digit TOTP token (accepts ±`skew` steps).
    pub fn verify(&self, token: &str) -> bool {
        self.verify_inner(token, false)
    }

    /// Strict verification with replay-step prevention and 5-attempt brute-force lockout.
    pub fn verify_strict(&self, token: &str) -> bool {
        self.verify_inner(token, true)
    }

    fn verify_inner(&self, token: &str, enforce_guard: bool) -> bool {
        let token = token.trim();
        if token.len() != self.digits as usize {
            return false;
        }
        let Ok(code) = token.parse::<u32>() else {
            return false;
        };

        if enforce_guard {
            let mut g = self.guard.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(until) = g.locked_until {
                if Instant::now() < until {
                    return false;
                }
                g.locked_until = None;
                g.failed_attempts = 0;
            }
        }

        let counter = self.current_counter();
        let code_bytes = code.to_be_bytes();
        let mut matched_step: Option<u64> = None;

        // Check counter and ±1..=skew without checking delta=0 twice.
        let skew_i64 = self.skew as i64;
        for delta in -skew_i64..=skew_i64 {
            let Some(c) = counter.checked_add_signed(delta) else {
                continue;
            };
            let expected_bytes = self.hotp(c).to_be_bytes();
            if bool::from(expected_bytes.ct_eq(&code_bytes)) {
                matched_step = Some(c);
            }
        }

        if let Some(step) = matched_step {
            if enforce_guard {
                let mut g = self.guard.lock().unwrap_or_else(|e| e.into_inner());
                if g.last_used_step.is_some_and(|prev| step <= prev) {
                    // Reject replayed TOTP code within the same/older time step.
                    return false;
                }
                g.last_used_step = Some(step);
                g.failed_attempts = 0;
            }
            true
        } else {
            if enforce_guard {
                let mut g = self.guard.lock().unwrap_or_else(|e| e.into_inner());
                g.failed_attempts += 1;
                if g.failed_attempts >= MAX_FAILED_ATTEMPTS {
                    g.locked_until = Some(Instant::now() + LOCKOUT_DURATION);
                }
            }
            false
        }
    }

    pub fn current_code(&self) -> Result<String> {
        let counter = self.current_counter();
        let code = self.hotp(counter);
        Ok(format!("{:0>width$}", code, width = self.digits as usize))
    }

    pub fn provisioning_uri(&self, account: &str, issuer: &str) -> String {
        format!(
            "otpauth://totp/{}:{}?secret={}&issuer={}&algorithm=SHA1&digits={}&period={}",
            urlencoded(issuer),
            urlencoded(account),
            self.secret_base32(),
            urlencoded(issuer),
            self.digits,
            self.step,
        )
    }

    fn hotp(&self, counter: u64) -> u32 {
        let mut mac =
            HmacSha1::new_from_slice(&self.secret).expect("HMAC-SHA1 accepts any key length");
        mac.update(&counter.to_be_bytes());
        let result = mac.finalize().into_bytes();

        let offset = (result[19] & 0x0f) as usize;
        let code = ((result[offset] & 0x7f) as u32) << 24
            | (result[offset + 1] as u32) << 16
            | (result[offset + 2] as u32) << 8
            | result[offset + 3] as u32;

        code % 10u32.pow(self.digits)
    }

    fn current_counter(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            / self.step
    }
}

fn urlencoded(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '-' | '_' | '.' | '~' => c.to_string(),
            ' ' => "+".to_string(),
            c => format!("%{:02X}", c as u32),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const RFC_SECRET: &[u8] = b"12345678901234567890";

    #[test]
    fn test_hotp_rfc4226_vectors() {
        let p = OtpProvider::from_raw(RFC_SECRET.to_vec());
        let expected = [
            755224u32, 287082, 359152, 969429, 338314, 254676, 287922, 162583, 399871, 520489,
        ];
        for (counter, &expected_code) in expected.iter().enumerate() {
            assert_eq!(p.hotp(counter as u64), expected_code);
        }
    }

    #[test]
    fn test_verify_strict_prevents_replay_and_locks_out() {
        let otp = OtpProvider::from_raw(RFC_SECRET.to_vec());
        let code = otp.current_code().unwrap();
        assert!(otp.verify_strict(&code));
        // Second use in same step must fail (replay protection)
        assert!(!otp.verify_strict(&code));

        // 5 failed attempts trigger lockout
        let otp2 = OtpProvider::from_raw(RFC_SECRET.to_vec());
        for _ in 0..5 {
            assert!(!otp2.verify_strict("000000"));
        }
        assert!(!otp2.verify_strict(&code));
    }
}
