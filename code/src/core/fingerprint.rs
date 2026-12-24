//! Fast pure-Rust partial content fingerprinting (zero external crates).
//!
//! Computes a deterministic FIPS 180-4 SHA-256 digest over `file_size` plus up
//! to three 64 KiB windows (head, middle, tail — at most 192 KiB read per
//! file; files <= 192 KiB are hashed in full). Used by the disposable Library
//! Index (`index.sqlite3`) and `settings.sqlite3` `collection_items` for
//! cross-folder Import duplicate detection and external-move Collection path
//! auto-healing.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

/// Bytes sampled from each of the head, middle, and tail windows.
pub const FINGERPRINT_SAMPLE_BYTES: usize = 64 * 1024;
const FULL_HASH_THRESHOLD: u64 = (FINGERPRINT_SAMPLE_BYTES as u64) * 3;

/// Compact content identity `(file_size, sha256)` stored in SQLite.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ContentFingerprint {
    pub file_size: i64,
    pub hash: [u8; 32],
}

impl ContentFingerprint {
    /// Decodes a `(file_size, hash_blob)` pair loaded from SQLite.
    pub fn from_db(file_size: Option<i64>, hash_blob: Option<&[u8]>) -> Option<Self> {
        let size = file_size?;
        let bytes = hash_blob?;
        if size < 0 || bytes.len() != 32 {
            return None;
        }
        let mut hash = [0u8; 32];
        hash.copy_from_slice(bytes);
        Some(Self {
            file_size: size,
            hash,
        })
    }
}

/// Computes the partial SHA-256 content fingerprint for `path`.
pub fn compute_partial_fingerprint(path: &Path) -> io::Result<ContentFingerprint> {
    let mut file = File::open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is not a regular file",
        ));
    }
    let len = meta.len();
    let file_size = len.min(i64::MAX as u64) as i64;
    let mut hasher = Sha256::new();
    hasher.update(&len.to_le_bytes());

    let mut buf = vec![0u8; FINGERPRINT_SAMPLE_BYTES];
    if len <= FULL_HASH_THRESHOLD {
        let mut remaining = len as usize;
        while remaining > 0 {
            let chunk = remaining.min(buf.len());
            file.read_exact(&mut buf[..chunk])?;
            hasher.update(&buf[..chunk]);
            remaining -= chunk;
        }
    } else {
        // Head window [0 .. 64 KiB]
        file.read_exact(&mut buf)?;
        hasher.update(&buf);

        // Middle window centered in file
        let mid_offset = (len - FINGERPRINT_SAMPLE_BYTES as u64) / 2;
        file.seek(SeekFrom::Start(mid_offset))?;
        file.read_exact(&mut buf)?;
        hasher.update(&buf);

        // Tail window [len - 64 KiB .. len]
        let tail_offset = len - FINGERPRINT_SAMPLE_BYTES as u64;
        file.seek(SeekFrom::Start(tail_offset))?;
        file.read_exact(&mut buf)?;
        hasher.update(&buf);
    }

    Ok(ContentFingerprint {
        file_size,
        hash: hasher.finalize(),
    })
}

// ---------------------------------------------------------------------------
// Minimal pure-Rust FIPS 180-4 SHA-256
// ---------------------------------------------------------------------------

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

const SHA256_H0: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bits: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self {
            state: SHA256_H0,
            buf: [0u8; 64],
            buf_len: 0,
            total_bits: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bits = self.total_bits.wrapping_add((data.len() as u64) * 8);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let total_bits = self.total_bits;
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            for b in &mut self.buf[self.buf_len..64] {
                *b = 0;
            }
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        for b in &mut self.buf[self.buf_len..56] {
            *b = 0;
        }
        self.buf[56..64].copy_from_slice(&total_bits.to_be_bytes());
        let block = self.buf;
        self.compress(&block);

        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use uuid::Uuid;

    fn hex(bytes: &[u8]) -> String {
        let mut s = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            s.push_str(&format!("{b:02x}"));
        }
        s
    }

    fn sha256_bytes(data: &[u8]) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(data);
        h.finalize()
    }

    #[test]
    fn sha256_matches_nist_vectors() {
        assert_eq!(
            hex(&sha256_bytes(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(&sha256_bytes(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex(&sha256_bytes(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // Chunked streaming produces identical digest to single-shot.
        let payload = b"The quick brown fox jumps over the lazy dog".repeat(17);
        let mut streamed = Sha256::new();
        for chunk in payload.chunks(13) {
            streamed.update(chunk);
        }
        assert_eq!(streamed.finalize(), sha256_bytes(&payload));
    }

    #[test]
    fn partial_fingerprint_detects_small_and_large_mutations() {
        let dir = std::env::temp_dir().join(format!("lowlab-fp-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create temp dir");

        // Small file (<= 192 KiB): hashed in full.
        let small_a = dir.join("small_a.bin");
        let small_b = dir.join("small_b.bin");
        let mut data = vec![0x42u8; 4096];
        fs::write(&small_a, &data).expect("write small_a");
        fs::write(&small_b, &data).expect("write small_b");
        let fp_a = compute_partial_fingerprint(&small_a).expect("fp a");
        let fp_b = compute_partial_fingerprint(&small_b).expect("fp b");
        assert_eq!(fp_a, fp_b);
        assert_eq!(fp_a.file_size, 4096);

        data[2048] ^= 0x01;
        fs::write(&small_b, &data).expect("write mutated small_b");
        let fp_b_mut = compute_partial_fingerprint(&small_b).expect("fp b mut");
        assert_ne!(fp_a, fp_b_mut);

        // Large file (> 192 KiB): sensitive to head, middle, and tail windows.
        let large_len = FINGERPRINT_SAMPLE_BYTES * 5 + 1234;
        let large = dir.join("large.raw");
        let base: Vec<u8> = (0..large_len).map(|i| (i % 251) as u8).collect();
        fs::write(&large, &base).expect("write large");
        let fp_base = compute_partial_fingerprint(&large).expect("fp base");

        for &idx in &[10usize, large_len / 2, large_len - 10] {
            let mut mutated = base.clone();
            mutated[idx] ^= 0xFF;
            fs::write(&large, &mutated).expect("write mutated large");
            let fp_mut = compute_partial_fingerprint(&large).expect("fp mut");
            assert_ne!(fp_base, fp_mut, "mutation at offset {idx} should change fingerprint");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn from_db_validates_length_and_sign() {
        let valid = [7u8; 32];
        assert_eq!(
            ContentFingerprint::from_db(Some(1024), Some(&valid)),
            Some(ContentFingerprint {
                file_size: 1024,
                hash: valid,
            })
        );
        assert_eq!(ContentFingerprint::from_db(None, Some(&valid)), None);
        assert_eq!(ContentFingerprint::from_db(Some(-1), Some(&valid)), None);
        assert_eq!(ContentFingerprint::from_db(Some(10), Some(&[0u8; 16])), None);
    }
}
