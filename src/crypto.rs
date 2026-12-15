use anyhow::{Result, ensure};
use std::ptr::{null, null_mut};
use windows_sys::Win32::Security::Cryptography::*;

fn check(status: i32) -> Result<()> {
    ensure!(status >= 0, "windows cryptography error: {status:#x}");
    Ok(())
}

pub struct Sha256(BCRYPT_HASH_HANDLE);

impl Sha256 {
    pub fn new() -> Result<Self> {
        let mut handle = null_mut();
        unsafe {
            check(BCryptCreateHash(
                BCRYPT_SHA256_ALG_HANDLE,
                &mut handle,
                null_mut(),
                0,
                null(),
                0,
                0,
            ))?;
        }
        Ok(Self(handle))
    }

    pub fn update(&mut self, bytes: &[u8]) -> Result<()> {
        for chunk in bytes.chunks(u32::MAX as usize) {
            unsafe {
                check(BCryptHashData(
                    self.0,
                    chunk.as_ptr(),
                    chunk.len() as u32,
                    0,
                ))?;
            }
        }
        Ok(())
    }

    pub fn finish(self) -> Result<[u8; 32]> {
        let mut digest = [0; 32];
        unsafe {
            check(BCryptFinishHash(self.0, digest.as_mut_ptr(), 32, 0))?;
        }
        Ok(digest)
    }
}

impl Drop for Sha256 {
    fn drop(&mut self) {
        unsafe {
            BCryptDestroyHash(self.0);
        }
    }
}

pub fn verify(public: &[u8; 64], message: &[u8], signature: &[u8; 64]) -> Result<()> {
    let mut blob = Vec::with_capacity(72);
    blob.extend_from_slice(&BCRYPT_ECDSA_PUBLIC_P256_MAGIC.to_le_bytes());
    blob.extend_from_slice(&32u32.to_le_bytes());
    blob.extend_from_slice(public);
    let mut key = null_mut();
    unsafe {
        check(BCryptImportKeyPair(
            BCRYPT_ECDSA_P256_ALG_HANDLE,
            null_mut(),
            BCRYPT_ECCPUBLIC_BLOB,
            &mut key,
            blob.as_ptr(),
            blob.len() as u32,
            0,
        ))?;
    }
    let result = (|| {
        let mut hash = Sha256::new()?;
        hash.update(message)?;
        let digest = hash.finish()?;
        unsafe {
            check(BCryptVerifySignature(
                key,
                null(),
                digest.as_ptr(),
                32,
                signature.as_ptr(),
                64,
                0,
            ))
        }
    })();
    unsafe {
        BCryptDestroyKey(key);
    }
    result
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn unhex<const N: usize>(text: &str) -> Result<[u8; N]> {
    ensure!(
        text.len() == N * 2 && text.is_ascii(),
        "invalid hexadecimal value"
    );
    let mut bytes = [0; N];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16)?;
    }
    Ok(bytes)
}

#[cfg(test)]
pub fn test_signature(message: &[u8]) -> ([u8; 64], [u8; 64]) {
    let mut key = null_mut();
    let mut blob = [0u8; 72];
    let mut signature = [0u8; 64];
    let mut written = 0;
    let mut hash = Sha256::new().unwrap();
    hash.update(message).unwrap();
    let digest = hash.finish().unwrap();
    unsafe {
        check(BCryptGenerateKeyPair(
            BCRYPT_ECDSA_P256_ALG_HANDLE,
            &mut key,
            256,
            0,
        ))
        .unwrap();
        check(BCryptFinalizeKeyPair(key, 0)).unwrap();
        check(BCryptExportKey(
            key,
            null_mut(),
            BCRYPT_ECCPUBLIC_BLOB,
            blob.as_mut_ptr(),
            72,
            &mut written,
            0,
        ))
        .unwrap();
        check(BCryptSignHash(
            key,
            null(),
            digest.as_ptr(),
            32,
            signature.as_mut_ptr(),
            64,
            &mut written,
            0,
        ))
        .unwrap();
        BCryptDestroyKey(key);
    }
    (blob[8..].try_into().unwrap(), signature)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_streamed_bytes_with_windows_sha256() {
        let mut hash = Sha256::new().unwrap();
        hash.update(b"a").unwrap();
        hash.update(b"bc").unwrap();
        assert_eq!(
            hex(&hash.finish().unwrap()),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(unhex::<32>(&"z".repeat(64)).is_err());
        assert!(unhex::<32>("short").is_err());
    }
}
