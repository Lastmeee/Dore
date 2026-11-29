//! Cryptographic primitives for Yandex Music:
//! - `/get-file-info` HMAC-SHA256 request signing
//! - `/download-info` classic MD5 CDN URL signing
//! - `encraw` AES-128-CTR random-access decryption from any byte offset

use aes::Aes128;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use cipher::{KeyIvInit, StreamCipher};
use ctr::Ctr128BE;
use dore_domain::ProviderError;
use hmac::{Hmac, Mac};
use md5::{Digest as _, Md5};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;
type Aes128Ctr = Ctr128BE<Aes128>;

/// Default 128-bit initial counter block (`[0u8; 16]`) used by Yandex Music `transport = "encraw"`:
/// 12 zero nonce bytes followed by a 4-byte big-endian block counter starting at `0`.
pub const ENCRAW_DEFAULT_IV: [u8; 16] = [0u8; 16];

/// Computes the Base64 HMAC-SHA256 `sign` query parameter for `/get-file-info`.
///
/// Signing message format: `{ts}{track_id}{quality}{codecs_without_commas}{transports_without_commas}`.
/// The resulting 32-byte HMAC digest is Base64-encoded with trailing `=` padding stripped (43 chars).
pub fn sign_get_file_info(
    hmac_secret: &str,
    timestamp_unix: i64,
    track_id: &str,
    quality: &str,
    codecs_csv: &str,
    transports_csv: &str,
) -> Result<String, ProviderError> {
    let codecs_compact: String = codecs_csv.chars().filter(|&c| c != ',').collect();
    let transports_compact: String = transports_csv.chars().filter(|&c| c != ',').collect();
    let message =
        format!("{timestamp_unix}{track_id}{quality}{codecs_compact}{transports_compact}");

    let mut mac = HmacSha256::new_from_slice(hmac_secret.as_bytes())
        .map_err(|_| ProviderError::ApiChanged("invalid HMAC key length".to_owned()))?;
    mac.update(message.as_bytes());
    let digest = mac.finalize().into_bytes();

    let encoded = BASE64_STANDARD.encode(digest);
    Ok(encoded.trim_end_matches('=').to_owned())
}

/// Builds a signed direct CDN stream URL from classic `/download-info` descriptor fields.
///
/// Formula: `sign = md5_hex(salt + path_without_leading_slash + s)`,
/// `url = https://{host}/get-{codec_slug}/{sign}/{ts}{path}`.
#[must_use]
pub fn build_direct_download_url(
    salt: &str,
    host: &str,
    path: &str,
    ts: &str,
    s: &str,
    codec_slug: &str,
) -> String {
    let path_trimmed = path.strip_prefix('/').unwrap_or(path);
    let mut hasher = Md5::new();
    hasher.update(salt.as_bytes());
    hasher.update(path_trimmed.as_bytes());
    hasher.update(s.as_bytes());
    let sign_hex = hex::encode(hasher.finalize());

    let normalized_path = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    };
    format!("https://{host}/get-{codec_slug}/{sign_hex}/{ts}{normalized_path}")
}

/// Decodes a 32-character hexadecimal AES-128 key returned by `/get-file-info` (`transport = "encraw"`).
pub fn decode_encraw_key_hex(key_hex: &str) -> Result<[u8; 16], ProviderError> {
    let mut key = [0u8; 16];
    hex::decode_to_slice(key_hex.trim(), &mut key)
        .map_err(|err| ProviderError::ApiChanged(format!("некорректный hex-ключ encraw: {err}")))?;
    Ok(key)
}

/// Decrypts (or encrypts, as CTR is symmetric) `data` in-place using `AES-128-CTR` starting at
/// arbitrary stream `byte_offset` without requiring earlier blocks of the file.
///
/// Counter arithmetic (architecture section 10.3):
/// - Counter block is incremented by `byte_offset / 16` (128-bit big-endian wrapping addition on `iv`).
/// - Intra-block offset `byte_offset % 16` is skipped within that single 16-byte keystream block.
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

    let initial_counter = u128::from_be_bytes(*iv);
    let shifted_counter = initial_counter.wrapping_add(block_offset).to_be_bytes();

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
#[allow(clippy::indexing_slicing)]
mod tests {
    use cipher::StreamCipherSeek;
    use proptest::prelude::*;

    use super::*;
    use crate::config::{DEFAULT_DOWNLOAD_INFO_SALT, DEFAULT_FILE_INFO_HMAC_KEY};

    #[test]
    fn signs_get_file_info_deterministically_without_trailing_padding() {
        let sig = sign_get_file_info(
            DEFAULT_FILE_INFO_HMAC_KEY,
            1_700_000_000,
            "43127890",
            "lossless",
            "flac,aac,mp3",
            "encraw,raw",
        )
        .unwrap();

        assert_eq!(sig.len(), 43);
        assert!(!sig.ends_with('='));

        // Commas in codecs/transports are stripped before signing
        let sig_same = sign_get_file_info(
            DEFAULT_FILE_INFO_HMAC_KEY,
            1_700_000_000,
            "43127890",
            "lossless",
            "flacaacmp3",
            "encrawraw",
        )
        .unwrap();
        assert_eq!(sig, sig_same);
    }

    #[test]
    fn builds_classic_md5_signed_download_url() {
        let url = build_direct_download_url(
            DEFAULT_DOWNLOAD_INFO_SALT,
            "s123vla.storage.yandex.net",
            "/get-mp3/abc/track123",
            "0005f1a2b3",
            "secret_s_token",
            "mp3",
        );

        assert!(url.starts_with("https://s123vla.storage.yandex.net/get-mp3/"));
        assert!(url.ends_with("/0005f1a2b3/get-mp3/abc/track123"));
    }

    #[test]
    fn decodes_valid_hex_key_and_rejects_bad_lengths() {
        let key = decode_encraw_key_hex("000102030405060708090a0b0c0d0e0f").unwrap();
        assert_eq!(key, [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]);

        assert!(decode_encraw_key_hex("deadbeef").is_err());
        assert!(decode_encraw_key_hex("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz").is_err());
    }

    proptest! {
        /// Verifies that decrypting any arbitrary byte sub-range `[start..end]` using only
        /// `byte_offset = start` produces exact bit-for-bit plaintext across aligned and
        /// unaligned AES block boundaries.
        #[test]
        fn prop_aes128_ctr_random_offset_slice_matches_full_decryption(
            key in any::<[u8; 16]>(),
            iv in any::<[u8; 16]>(),
            plaintext in prop::collection::vec(any::<u8>(), 0..4096),
            raw_start in 0usize..4096,
            raw_len in 0usize..4096,
        ) {
            let mut ciphertext = plaintext.clone();
            decrypt_aes128_ctr_at_offset(&key, &iv, 0, &mut ciphertext);

            let start = raw_start.min(plaintext.len());
            let end = start.saturating_add(raw_len).min(plaintext.len());

            let mut slice_buf = ciphertext[start..end].to_vec();
            decrypt_aes128_ctr_at_offset(&key, &iv, start as u64, &mut slice_buf);

            prop_assert_eq!(&slice_buf[..], &plaintext[start..end]);

            // Cross-check against RustCrypto's `StreamCipherSeek` implementation
            let mut seek_buf = ciphertext[start..end].to_vec();
            let mut ref_cipher = Aes128Ctr::new((&key).into(), (&iv).into());
            ref_cipher.seek(start as u64);
            ref_cipher.apply_keystream(&mut seek_buf);
            prop_assert_eq!(&slice_buf[..], &seek_buf[..]);
        }

        /// Verifies that decrypting a stream in arbitrary variable-sized chunks sequentially
        /// yields the exact original plaintext.
        #[test]
        fn prop_aes128_ctr_chunked_decryption_matches_original(
            key in any::<[u8; 16]>(),
            plaintext in prop::collection::vec(any::<u8>(), 1..4096),
            chunk_size in 1usize..513,
        ) {
            let mut stream = plaintext.clone();
            decrypt_aes128_ctr_at_offset(&key, &ENCRAW_DEFAULT_IV, 0, &mut stream);

            let mut offset = 0usize;
            while offset < stream.len() {
                let end = (offset + chunk_size).min(stream.len());
                decrypt_aes128_ctr_at_offset(
                    &key,
                    &ENCRAW_DEFAULT_IV,
                    offset as u64,
                    &mut stream[offset..end],
                );
                offset = end;
            }

            prop_assert_eq!(stream, plaintext);
        }
    }
}
