use crate::i18n::tr;
use std::{
    io,
    ptr::{null, null_mut},
};
use windows_sys::{
    Win32::{Foundation::LocalFree, Security::Cryptography::*},
    core::PCWSTR,
};

fn nt(code: i32) -> io::Result<()> {
    if code >= 0 {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "Windows CNG: 0x{:08x}",
            code as u32
        )))
    }
}

pub fn dpapi(bytes: &[u8], protect: bool) -> io::Result<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // DPAPI owns output until LocalFree. The input bytes are only borrowed.
    unsafe {
        let ok = if protect {
            CryptProtectData(
                &input,
                null(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &input,
                null_mut(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let bytes = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        std::ptr::write_bytes(output.pbData, 0, output.cbData as usize);
        LocalFree(output.pbData.cast());
        Ok(bytes)
    }
}

struct Algorithm(BCRYPT_ALG_HANDLE);
impl Algorithm {
    fn open(name: PCWSTR, flags: u32) -> io::Result<Self> {
        let mut handle = null_mut();
        nt(unsafe { BCryptOpenAlgorithmProvider(&mut handle, name, null(), flags) })?;
        Ok(Self(handle))
    }
}
impl Drop for Algorithm {
    fn drop(&mut self) {
        unsafe {
            BCryptCloseAlgorithmProvider(self.0, 0);
        }
    }
}

pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(output, "{byte:02x}").expect("writing to String");
    }
    output
}

pub fn account_id(key: &str) -> io::Result<String> {
    Ok(hex(&sha256(key.as_bytes())?[..16]))
}

pub fn sha256(bytes: &[u8]) -> io::Result<[u8; 32]> {
    let algorithm = Algorithm::open(BCRYPT_SHA256_ALGORITHM, 0)?;
    let mut digest = [0u8; 32];
    nt(unsafe {
        BCryptHash(
            algorithm.0,
            null(),
            0,
            bytes.as_ptr(),
            bytes.len().try_into().map_err(io::Error::other)?,
            digest.as_mut_ptr(),
            digest.len() as u32,
        )
    })?;
    Ok(digest)
}

pub fn lease_id() -> io::Result<String> {
    let mut bytes = [0u8; 24];
    nt(unsafe {
        BCryptGenRandom(
            null_mut(),
            bytes.as_mut_ptr(),
            bytes.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    })?;
    Ok(hex(&bytes))
}

struct Hash(BCRYPT_HASH_HANDLE);
impl Drop for Hash {
    fn drop(&mut self) {
        unsafe {
            BCryptDestroyHash(self.0);
        }
    }
}
struct Key(BCRYPT_KEY_HANDLE);
impl Drop for Key {
    fn drop(&mut self) {
        unsafe {
            BCryptDestroyKey(self.0);
        }
    }
}

pub fn decode_base32(value: &str) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut buffer = 0u16;
    let mut bits = 0;
    for digit in value.trim_end_matches('=').bytes() {
        let n = match digit {
            b'A'..=b'Z' => digit - b'A',
            b'2'..=b'7' => digit - b'2' + 26,
            _ => {
                return Err(io::Error::other(tr(
                    "The 2FA key must use Base32.",
                    "Ключ 2FA должен быть в Base32.",
                )));
            }
        };
        buffer = (buffer << 5) | u16::from(n);
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            bytes.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    if bytes.is_empty() || buffer != 0 || bits >= 5 {
        return Err(io::Error::other(tr(
            "The 2FA key is invalid or incomplete.",
            "Ключ 2FA повреждён или неполон.",
        )));
    }
    Ok(bytes)
}

pub fn totp(secret: &str, now: u64) -> io::Result<String> {
    let mut secret = decode_base32(secret)?;
    let algo = Algorithm::open(BCRYPT_SHA1_ALGORITHM, BCRYPT_ALG_HANDLE_HMAC_FLAG)?;
    let mut handle = null_mut();
    let created = unsafe {
        BCryptCreateHash(
            algo.0,
            &mut handle,
            null_mut(),
            0,
            secret.as_ptr(),
            secret.len() as u32,
            0,
        )
    };
    secret.fill(0);
    nt(created)?;
    let hash = Hash(handle);
    let counter = (now / 30).to_be_bytes();
    let mut digest = [0u8; 20];
    nt(unsafe { BCryptHashData(hash.0, counter.as_ptr(), 8, 0) })?;
    nt(unsafe { BCryptFinishHash(hash.0, digest.as_mut_ptr(), 20, 0) })?;
    let from = usize::from(digest[19] & 15);
    let number = u32::from_be_bytes(digest[from..from + 4].try_into().unwrap()) & 0x7fff_ffff;
    Ok(format!("{:06}", number % 1_000_000))
}

const MAGIC: &[u8; 8] = b"GPTSBK01";
const ROUNDS: u64 = 600_000;
const HEADER: usize = 8 + 16 + 12;
const TAG: usize = 16;

pub fn seal(bytes: &[u8], password: &str) -> io::Result<Vec<u8>> {
    if password.chars().count() < 12 {
        return Err(io::Error::other(tr(
            "Enter a password of at least 12 characters.",
            "Введите пароль из 12 или более символов.",
        )));
    }
    let mut header = [0u8; HEADER];
    header[..8].copy_from_slice(MAGIC);
    nt(unsafe {
        BCryptGenRandom(
            null_mut(),
            header[8..].as_mut_ptr(),
            28,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    })?;
    let mut tag = [0; TAG];
    let encrypted = crypt_backup(bytes, password, &header, &mut tag, true)?;
    Ok([header.as_slice(), tag.as_slice(), encrypted.as_slice()].concat())
}

pub fn unseal(bytes: &[u8], password: &str) -> io::Result<Vec<u8>> {
    if bytes.len() < HEADER + TAG || !bytes.starts_with(MAGIC) {
        return Err(io::Error::other(tr(
            "This file is not a GPTSwap backup.",
            "Этот файл не является резервной копией GPTSwap.",
        )));
    }
    let mut tag = bytes[HEADER..HEADER + TAG].try_into().unwrap();
    crypt_backup(
        &bytes[HEADER + TAG..],
        password,
        &bytes[..HEADER],
        &mut tag,
        false,
    )
    .map_err(|_| {
        io::Error::other(tr(
            "The password is wrong or the backup is damaged.",
            "Пароль не подошёл или резервная копия повреждена.",
        ))
    })
}

fn crypt_backup(
    bytes: &[u8],
    password: &str,
    header: &[u8],
    tag: &mut [u8; TAG],
    encrypt: bool,
) -> io::Result<Vec<u8>> {
    let kdf = Algorithm::open(BCRYPT_SHA256_ALGORITHM, BCRYPT_ALG_HANDLE_HMAC_FLAG)?;
    let aes = Algorithm::open(BCRYPT_AES_ALGORITHM, 0)?;
    let mut secret = [0u8; 32];
    let mut handle = null_mut();
    let mut iv: [u8; 12] = header[24..].try_into().unwrap();
    let mut authenticated = header.to_vec();
    let mut output = vec![0; bytes.len()];
    let mut written = 0;
    // All nonce, header, and tag buffers stay alive through the one-shot GCM call.
    unsafe {
        nt(BCryptSetProperty(
            aes.0,
            BCRYPT_CHAINING_MODE,
            BCRYPT_CHAIN_MODE_GCM.cast(),
            ("ChainingModeGCM".len() as u32 + 1) * 2,
            0,
        ))?;
        nt(BCryptDeriveKeyPBKDF2(
            kdf.0,
            password.as_ptr(),
            password.len() as u32,
            header[8..24].as_ptr(),
            16,
            ROUNDS,
            secret.as_mut_ptr(),
            32,
            0,
        ))?;
        let created =
            BCryptGenerateSymmetricKey(aes.0, &mut handle, null_mut(), 0, secret.as_ptr(), 32, 0);
        secret.fill(0);
        nt(created)?;
        let key = Key(handle);
        let info = BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO {
            cbSize: std::mem::size_of::<BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO>() as u32,
            dwInfoVersion: BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO_VERSION,
            pbNonce: iv.as_mut_ptr(),
            cbNonce: 12,
            pbAuthData: authenticated.as_mut_ptr(),
            cbAuthData: HEADER as u32,
            pbTag: tag.as_mut_ptr(),
            cbTag: TAG as u32,
            ..Default::default()
        };
        let operation = if encrypt {
            BCryptEncrypt
        } else {
            BCryptDecrypt
        };
        nt(operation(
            key.0,
            bytes.as_ptr(),
            bytes.len() as u32,
            &info as *const _ as *const std::ffi::c_void,
            null_mut(),
            0,
            output.as_mut_ptr(),
            output.len() as u32,
            &mut written,
            0,
        ))?;
    }
    output.truncate(written as usize);
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn totp_matches_rfc_vector() {
        let secret = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
        assert_eq!(totp(secret, 59).unwrap(), "287082");
    }

    #[test]
    fn encrypted_backup_rejects_wrong_password_and_tampering() {
        let original = "локальная проверка GPTSwap".as_bytes();
        let password = "test-only passphrase";
        let mut backup = seal(original, password).unwrap();
        assert_eq!(unseal(&backup, password).unwrap(), original);
        assert!(unseal(&backup, "another passphrase").is_err());
        *backup.last_mut().unwrap() ^= 1;
        assert!(unseal(&backup, password).is_err());
    }
}
