//! Random identifiers from the OS CSPRNG.

use crate::sys::random_bytes;

pub fn hex(bytes: &[u8]) -> String {
    const H: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(H[(b >> 4) as usize] as char);
        s.push(H[(b & 15) as usize] as char);
    }
    s
}

/// `prefix_<24 hex chars>` (96 random bits).
pub fn new_id(prefix: &str) -> String {
    let mut b = [0u8; 12];
    random_bytes(&mut b);
    format!("{prefix}_{}", hex(&b))
}

/// 256-bit secret as hex.
pub fn new_secret() -> String {
    let mut b = [0u8; 32];
    random_bytes(&mut b);
    hex(&b)
}

/// Stable 64-bit FNV-1a hash, used for deterministic idempotency keys.
pub fn fnv64(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in data {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}
