//! The MD5, SHA-1, AES and RSA operations that LX scripts and catalog search adapters
//! need, on top of RustCrypto and `num-bigint`, plus OS CSPRNG bytes.

use aes::{Aes128, Aes192, Aes256};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use cbc::cipher::{BlockCipherEncrypt, BlockModeEncrypt, KeyInit, KeyIvInit, block_padding::Pkcs7};
use md5::{Digest, Md5};
use num_bigint::BigUint;
use sha1::Sha1;

/// PKCS#1 RSA encryption OID `1.2.840.113549.1.1.1`.
const RSA_OID: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];

/// Compute lowercase 32-character hexadecimal MD5 digest.
pub fn md5_hex(data: &[u8]) -> String {
    Md5::digest(data).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Compute FIPS 180-4 SHA-1 digest.
pub fn sha1(data: &[u8]) -> [u8; 20] {
    Sha1::digest(data).into()
}

/// Supported AES encryption modes (all use PKCS#7 padding).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AesMode {
    Aes128Cbc,
    Aes192Cbc,
    Aes256Cbc,
    Aes128Ecb,
    Aes192Ecb,
    Aes256Ecb,
}

impl AesMode {
    pub fn parse(mode: &str) -> Result<Self, &'static str> {
        Ok(match mode.to_ascii_lowercase().as_str() {
            "aes-128-cbc" => Self::Aes128Cbc,
            "aes-192-cbc" => Self::Aes192Cbc,
            "aes-256-cbc" => Self::Aes256Cbc,
            "aes-128-ecb" => Self::Aes128Ecb,
            "aes-192-ecb" => Self::Aes192Ecb,
            "aes-256-ecb" => Self::Aes256Ecb,
            _ => return Err("unsupported AES mode"),
        })
    }
}

/// Encrypt `input` with AES-128/192/256 in ECB or CBC mode using PKCS#7 padding.
/// ECB takes an empty IV.
pub fn aes_encrypt(
    mode: AesMode,
    key: &[u8],
    iv: &[u8],
    input: &[u8],
) -> Result<Vec<u8>, &'static str> {
    match mode {
        AesMode::Aes128Cbc => cbc_encrypt::<Aes128>(key, iv, input),
        AesMode::Aes192Cbc => cbc_encrypt::<Aes192>(key, iv, input),
        AesMode::Aes256Cbc => cbc_encrypt::<Aes256>(key, iv, input),
        AesMode::Aes128Ecb => ecb_encrypt::<Aes128>(key, iv, input),
        AesMode::Aes192Ecb => ecb_encrypt::<Aes192>(key, iv, input),
        AesMode::Aes256Ecb => ecb_encrypt::<Aes256>(key, iv, input),
    }
    .ok_or("invalid AES key or IV length")
}

fn cbc_encrypt<C>(key: &[u8], iv: &[u8], input: &[u8]) -> Option<Vec<u8>>
where
    C: BlockCipherEncrypt + KeyInit,
{
    let cipher = cbc::Encryptor::<C>::new_from_slices(key, iv).ok()?;
    Some(cipher.encrypt_padded_vec::<Pkcs7>(input))
}

fn ecb_encrypt<C>(key: &[u8], iv: &[u8], input: &[u8]) -> Option<Vec<u8>>
where
    C: BlockCipherEncrypt + KeyInit,
{
    if !iv.is_empty() {
        return None;
    }
    let cipher = ecb::Encryptor::<C>::new_from_slice(key).ok()?;
    Some(cipher.encrypt_padded_vec::<Pkcs7>(input))
}

/// Fill a new buffer of length `len` using the OS CSPRNG.
pub fn random_bytes(len: usize) -> Result<Vec<u8>, &'static str> {
    let mut output = vec![0u8; len];
    getrandom::fill(&mut output).map_err(|_| "random byte generation failed")?;
    Ok(output)
}

/// Raw (no-padding) RSA public-key encryption for 1024-bit keys in SPKI or PKCS#1 PEM format.
///
/// Matches OpenSSL `RSA_public_encrypt` with `Padding::NONE` on a 128-byte left-zero-padded block.
pub fn rsa_public_encrypt_nopad_1024(input: &[u8], pem: &[u8]) -> Result<Vec<u8>, &'static str> {
    let (n_bytes, e_bytes) = parse_rsa_public_key_pem(pem).ok_or("invalid RSA public key")?;
    if input.len() > 128 || n_bytes.len() != 128 {
        return Err("invalid RSA block or key size");
    }

    let n = BigUint::from_bytes_be(&n_bytes);
    let m = BigUint::from_bytes_be(input);
    if m >= n {
        return Err("RSA encryption failed");
    }

    let encrypted = m.modpow(&BigUint::from_bytes_be(&e_bytes), &n).to_bytes_be();
    let mut block = vec![0; 128 - encrypted.len()];
    block.extend(encrypted);
    Ok(block)
}

fn parse_rsa_public_key_pem(pem: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let text = std::str::from_utf8(pem).ok()?;
    if let Some(der) = decode_pem_block(text, "PUBLIC KEY") {
        return parse_spki_rsa(&der);
    }
    if let Some(der) = decode_pem_block(text, "RSA PUBLIC KEY") {
        return parse_pkcs1_rsa(&der);
    }
    None
}

fn decode_pem_block(text: &str, label: &str) -> Option<Vec<u8>> {
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");
    let start = text.find(&begin)? + begin.len();
    let rest = &text[start..];
    let finish = rest.find(&end)?;
    let b64: String = rest[..finish].chars().filter(|c| !c.is_ascii_whitespace()).collect();
    if b64.is_empty() {
        return None;
    }
    BASE64.decode(b64).ok()
}

fn read_der_tlv(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = input.split_first()?;
    let (&first_len, rest) = rest.split_first()?;
    let (len, rest) = if first_len < 0x80 {
        (usize::from(first_len), rest)
    } else {
        let count = usize::from(first_len & 0x7f);
        if count == 0 || count > 4 || rest.len() < count {
            return None;
        }
        let mut len = 0usize;
        for &byte in &rest[..count] {
            len = (len << 8) | usize::from(byte);
        }
        (len, &rest[count..])
    };
    if rest.len() < len {
        return None;
    }
    Some((tag, &rest[..len], &rest[len..]))
}

fn read_der_positive_uint(input: &[u8]) -> Option<(&[u8], &[u8])> {
    let (tag, mut value, rest) = read_der_tlv(input)?;
    if tag != 0x02 || value.is_empty() || (value[0] & 0x80) != 0 {
        return None;
    }
    while let Some((&0, tail)) = value.split_first() {
        value = tail;
    }
    if value.is_empty() {
        return None;
    }
    Some((value, rest))
}

fn parse_spki_rsa(der: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let (tag, body, trailing) = read_der_tlv(der)?;
    if tag != 0x30 || !trailing.is_empty() {
        return None;
    }
    let (alg_tag, alg_body, rest) = read_der_tlv(body)?;
    if alg_tag != 0x30 {
        return None;
    }
    let (oid_tag, oid_val, alg_rest) = read_der_tlv(alg_body)?;
    if oid_tag != 0x06 || oid_val != RSA_OID {
        return None;
    }
    if !alg_rest.is_empty() {
        let (null_tag, null_val, alg_tail) = read_der_tlv(alg_rest)?;
        if null_tag != 0x05 || !null_val.is_empty() || !alg_tail.is_empty() {
            return None;
        }
    }

    let (bit_tag, bit_val, end) = read_der_tlv(rest)?;
    if bit_tag != 0x03 || !end.is_empty() {
        return None;
    }
    let (&unused_bits, key_der) = bit_val.split_first()?;
    if unused_bits != 0 {
        return None;
    }
    parse_pkcs1_rsa(key_der)
}

fn parse_pkcs1_rsa(der: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let (tag, body, trailing) = read_der_tlv(der)?;
    if tag != 0x30 || !trailing.is_empty() {
        return None;
    }
    let (n, rest) = read_der_positive_uint(body)?;
    let (e, end) = read_der_positive_uint(rest)?;
    if !end.is_empty() {
        return None;
    }
    Some((n.to_vec(), e.to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_lower(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn aes_matches_fips197_and_lx_vectors() {
        // FIPS-197 Appendix C.1 / C.2 / C.3 plaintext block (first 16 bytes of ECB output).
        let pt: [u8; 16] = [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ];
        let k128: [u8; 16] = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ];
        let c128 = aes_encrypt(AesMode::Aes128Ecb, &k128, &[], &pt).unwrap();
        assert_eq!(c128.len(), 32); // 16-byte input + 16-byte PKCS#7 padding block
        assert_eq!(hex_lower(&c128[..16]), "69c4e0d86a7b0430d8cdb78070b4c55a");

        let k192: [u8; 24] = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17,
        ];
        let c192 = aes_encrypt(AesMode::Aes192Ecb, &k192, &[], &pt).unwrap();
        assert_eq!(hex_lower(&c192[..16]), "dda97ca4864cdfe06eaf70a0ec0d7191");

        let k256: [u8; 32] = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b,
            0x1c, 0x1d, 0x1e, 0x1f,
        ];
        let c256 = aes_encrypt(AesMode::Aes256Ecb, &k256, &[], &pt).unwrap();
        assert_eq!(hex_lower(&c256[..16]), "8ea2b7ca516745bfeafc49904b496089");

        // Exact LX fixture vectors.
        let lx_input = "音乐".as_bytes();
        let lx_key = b"0123456789abcdef";
        let lx_iv = b"abcdef0123456789";
        assert_eq!(
            hex_lower(&aes_encrypt(AesMode::Aes128Cbc, lx_key, lx_iv, lx_input).unwrap()),
            "8c8fad9c5a1b0a87d0aa36de245255f9"
        );
        assert_eq!(
            hex_lower(&aes_encrypt(AesMode::Aes128Ecb, lx_key, &[], lx_input).unwrap()),
            "99e3af56ccd5507cabebf1e10e00ebae"
        );
        assert!(aes_encrypt(AesMode::Aes128Cbc, lx_key, b"short", lx_input).is_err());
        assert!(aes_encrypt(AesMode::Aes128Ecb, lx_key, lx_iv, lx_input).is_err());
    }

    #[test]
    fn rsa_matches_spki_and_pkcs1_fixture_vector() {
        const SPKI_PEM: &[u8] = b"-----BEGIN PUBLIC KEY-----\n\
MIGfMA0GCSqGSIb3DQEBAQUAA4GNADCBiQKBgQC9XXfDgUmi2IzQbfX7kmnnfcZL\n\
1dwBdomuUkAEta8xmYet0w7hyg1yrCHDSPMUKRWg0rIHTDhp1M4dZj/BkZ/xK2Ah\n\
j+EWG+7gJAjAIUsw0nU12FbvaL7KelSYzz+rQu+xVMRJ8YUqF85dCzO10oekt7hW\n\
3QfpR0mHVO8TYBJM3wIDAQAB\n\
-----END PUBLIC KEY-----";
        const EXPECTED: &str = concat!(
            "9a62394ad5de511b2cc88d2a7595331fe7d0c71798bfdaab01b16e137619427e",
            "0484eb7ea8c44a0a352769fb3845e7a3d3d1a6eba63d5c27cf6e98df77f01d9a",
            "4a77a0d08d9d2992ab9f2885cb97b9d27d1ddf9295e1b4347930d3c8a60e8626",
            "1a14e530bda0ef3437c626656eb7707aec9e8f2ec53826ee2bf857fd6351e9c4",
        );

        let encrypted = rsa_public_encrypt_nopad_1024(b"fixture", SPKI_PEM).unwrap();
        assert_eq!(hex_lower(&encrypted), EXPECTED);

        // Extract inner PKCS#1 DER from SPKI BIT STRING and re-wrap as PKCS#1 PEM.
        let spki_der =
            decode_pem_block(std::str::from_utf8(SPKI_PEM).unwrap(), "PUBLIC KEY").unwrap();
        let (_, body, _) = read_der_tlv(&spki_der).unwrap();
        let (_, _, rest) = read_der_tlv(body).unwrap();
        let (_, bit_val, _) = read_der_tlv(rest).unwrap();
        let pkcs1_pem = format!(
            "-----BEGIN RSA PUBLIC KEY-----\n{}\n-----END RSA PUBLIC KEY-----",
            BASE64.encode(&bit_val[1..])
        );
        let pkcs1_encrypted =
            rsa_public_encrypt_nopad_1024(b"fixture", pkcs1_pem.as_bytes()).unwrap();
        assert_eq!(hex_lower(&pkcs1_encrypted), EXPECTED);

        assert!(rsa_public_encrypt_nopad_1024(b"fixture", b"invalid").is_err());
        assert!(rsa_public_encrypt_nopad_1024(&[0u8; 129], SPKI_PEM).is_err());
        assert!(rsa_public_encrypt_nopad_1024(&[0xffu8; 128], SPKI_PEM).is_err());
    }
}
