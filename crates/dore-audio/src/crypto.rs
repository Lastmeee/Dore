//! On-the-fly stream cipher decryption (`AES-128-CTR` for Yandex `encraw` streams) at arbitrary byte offsets.
//!
//! Encrypted streams remain encrypted inside RAM/disk `ChunkStore` and are decrypted ONLY when
//! copied into the decoder buffer (architecture sections 10.2 & 10.3).

use aes::Aes128;
use cipher::{KeyIvInit, StreamCipher};
use ctr::Ctr128BE;
use dore_domain::StreamEncryption;

type Aes128Ctr = Ctr128BE<Aes128>;

/// Applies optional stream decryption in-place to `data` starting at stream byte offset `byte_offset`.
pub fn apply_optional_decryption(
    encryption: Option<&StreamEncryption>,
    byte_offset: u64,
    data: &mut [u8],
) {
    let Some(StreamEncryption::Aes128Ctr { key, iv }) = encryption else {
        return;
    };
    decrypt_aes128_ctr_at_offset(key, iv, byte_offset, data);
}

/// Decrypts (or encrypts) `data` in-place with `AES-128-CTR` (big-endian counter) starting at
/// arbitrary `byte_offset` without requiring any prior bytes of the stream.
pub fn decrypt_aes128_ctr_at_offset(
    key: &[u8; 16],
    iv: &[u8; 16],
    byte_offset: u64,
    data: &mut [u8],
) {
    if data.is_empty() {
        return;
    }

    let block_offset = u128::from(byte_offset / 16);
    let intra_block_skip = usize::try_from(byte_offset % 16).unwrap_or(0);
    let shifted_counter = u128::from_be_bytes(*iv)
        .wrapping_add(block_offset)
        .to_be_bytes();

    let mut cipher = Aes128Ctr::new(key.into(), (&shifted_counter).into());
    if intra_block_skip > 0 {
        let mut discard = [0u8; 16];
        if let Some(skip_slice) = discard.get_mut(..intra_block_skip) {
            cipher.apply_keystream(skip_slice);
        }
    }
    cipher.apply_keystream(data);
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        #[test]
        fn arbitrary_offset_decryption_matches_single_pass_stream(
            key in prop::array::uniform16(any::<u8>()),
            iv in prop::array::uniform16(any::<u8>()),
            plaintext in prop::collection::vec(any::<u8>(), 1..1024),
            raw_offset in 0usize..1024,
            raw_len in 1usize..512
        ) {
            let mut ciphertext = plaintext.clone();
            decrypt_aes128_ctr_at_offset(&key, &iv, 0, &mut ciphertext);

            let offset = raw_offset % plaintext.len();
            let end = (offset + raw_len).min(plaintext.len());

            let mut slice = ciphertext[offset..end].to_vec();
            decrypt_aes128_ctr_at_offset(&key, &iv, offset as u64, &mut slice);

            prop_assert_eq!(slice.as_slice(), &plaintext[offset..end]);
        }
    }
}
