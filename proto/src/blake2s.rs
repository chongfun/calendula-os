//! BLAKE2s with an 8-byte digest (RFC 7693, unkeyed), which is how a font
//! pack names itself. `tools/build_font_pack.py` writes the same digest with
//! Python's `hashlib`.

pub const DIGEST_BYTES: usize = 8;

const BLOCK_BYTES: usize = 64;

const IV: [u32; 8] = [
    0x6A09_E667,
    0xBB67_AE85,
    0x3C6E_F372,
    0xA54F_F53A,
    0x510E_527F,
    0x9B05_688C,
    0x1F83_D9AB,
    0x5BE0_CD19,
];

const SIGMA: [[u8; 16]; 10] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
    [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
    [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
    [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
    [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
    [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
    [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
    [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
    [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
];

pub struct Blake2s64 {
    state: [u32; 8],
    block: [u8; BLOCK_BYTES],
    filled: usize,
    total: u64,
}

impl Default for Blake2s64 {
    fn default() -> Self {
        Self::new()
    }
}

impl Blake2s64 {
    pub const fn new() -> Self {
        let mut state = IV;
        state[0] ^= 0x0101_0000 ^ DIGEST_BYTES as u32;
        Self {
            state,
            block: [0; BLOCK_BYTES],
            filled: 0,
            total: 0,
        }
    }

    pub fn update(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            // A full block waits for more input, because the last one is
            // compressed differently.
            if self.filled == BLOCK_BYTES {
                self.total += BLOCK_BYTES as u64;
                self.compress(false);
                self.filled = 0;
            }
            let take = bytes.len().min(BLOCK_BYTES - self.filled);
            self.block[self.filled..self.filled + take].copy_from_slice(&bytes[..take]);
            self.filled += take;
            bytes = &bytes[take..];
        }
    }

    pub fn finish(mut self) -> [u8; DIGEST_BYTES] {
        self.total += self.filled as u64;
        self.block[self.filled..].fill(0);
        self.compress(true);
        let mut out = [0; DIGEST_BYTES];
        out[..4].copy_from_slice(&self.state[0].to_le_bytes());
        out[4..].copy_from_slice(&self.state[1].to_le_bytes());
        out
    }

    fn compress(&mut self, last: bool) {
        let mut words = [0u32; 16];
        for (word, bytes) in words.iter_mut().zip(self.block.as_chunks().0) {
            *word = u32::from_le_bytes(*bytes);
        }
        let mut v = [0u32; 16];
        v[..8].copy_from_slice(&self.state);
        v[8..].copy_from_slice(&IV);
        v[12] ^= self.total as u32;
        v[13] ^= (self.total >> 32) as u32;
        if last {
            v[14] = !v[14];
        }
        for order in &SIGMA {
            let word = |at: usize| words[usize::from(order[at])];
            mix(&mut v, [0, 4, 8, 12], word(0), word(1));
            mix(&mut v, [1, 5, 9, 13], word(2), word(3));
            mix(&mut v, [2, 6, 10, 14], word(4), word(5));
            mix(&mut v, [3, 7, 11, 15], word(6), word(7));
            mix(&mut v, [0, 5, 10, 15], word(8), word(9));
            mix(&mut v, [1, 6, 11, 12], word(10), word(11));
            mix(&mut v, [2, 7, 8, 13], word(12), word(13));
            mix(&mut v, [3, 4, 9, 14], word(14), word(15));
        }
        for (at, state) in self.state.iter_mut().enumerate() {
            *state ^= v[at] ^ v[at + 8];
        }
    }
}

fn mix(v: &mut [u32; 16], [a, b, c, d]: [usize; 4], x: u32, y: u32) {
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
    v[d] = (v[d] ^ v[a]).rotate_right(16);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(12);
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
    v[d] = (v[d] ^ v[a]).rotate_right(8);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(7);
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    fn digest(bytes: &[u8], step: usize) -> u64 {
        let mut hash = Blake2s64::new();
        for piece in bytes.chunks(step) {
            hash.update(piece);
        }
        u64::from_be_bytes(hash.finish())
    }

    /// Expected values from Python's `hashlib.blake2s(.., digest_size=8)`.
    #[test]
    fn matches_the_digest_the_pack_builder_writes() {
        let long: std::vec::Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        for step in [1, 63, 64, 65, 1000] {
            assert_eq!(digest(b"", step), 0xef2a_8b78_dd80_da9c);
            assert_eq!(digest(b"abc", step), 0x972e_9d2c_d6de_6402);
            assert_eq!(digest(&[0; 64], step), 0xdda5_e96d_2a61_2918);
            assert_eq!(digest(&long, step), 0x310b_c0dc_9a1b_4efa);
        }
    }
}
