// Windows DPAPI 密钥字段加解密（当前用户作用域，CRYPTPROTECT_UI_FORBIDDEN 不弹 UI）
// 落盘形态："dpapi:" + base64(密文)；解密失败一律返回 Err，绝不 panic
use base64::prelude::{BASE64_STANDARD, Engine as _};
use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};
use windows::core::PCWSTR;

// 密文字段前缀（无前缀的旧明文值由 config_store 照常兼容）
pub const PREFIX: &str = "dpapi:";

// 明文 → "dpapi:"+base64(密文)
pub fn seal(plain: &str) -> Result<String, String> {
    let bytes = plain.as_bytes();
    let Ok(len) = u32::try_from(bytes.len()) else {
        return Err("密钥过长，无法加密".to_string());
    };
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: len,
        pbData: bytes.as_ptr() as *mut u8,
    };
    let mut out_blob = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptProtectData(
            &in_blob,
            PCWSTR::null(),
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    }
    .map_err(|e| format!("密钥加密失败：{e}"))?;
    let sealed = copy_out(&mut out_blob);
    Ok(format!("{PREFIX}{}", BASE64_STANDARD.encode(sealed)))
}

// "dpapi:"+base64(密文) → 明文；前缀缺失、base64 非法、DPAPI 解密失败均返回 Err
pub fn open(stored: &str) -> Result<String, String> {
    let encoded = stored
        .strip_prefix(PREFIX)
        .ok_or_else(|| "密文缺少 dpapi: 前缀".to_string())?;
    let cipher = BASE64_STANDARD
        .decode(encoded)
        .map_err(|e| format!("密文 base64 解码失败：{e}"))?;
    let Ok(len) = u32::try_from(cipher.len()) else {
        return Err("密文过长，无法解密".to_string());
    };
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: len,
        pbData: cipher.as_ptr() as *mut u8,
    };
    let mut out_blob = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptUnprotectData(
            &in_blob,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    }
    .map_err(|e| format!("密钥解密失败：{e}"))?;
    let plain = copy_out(&mut out_blob);
    String::from_utf8(plain).map_err(|_| "解密结果不是合法 UTF-8".to_string())
}

// 取出 DPAPI 输出并释放其 LocalAlloc 缓冲
fn copy_out(blob: &mut CRYPT_INTEGER_BLOB) -> Vec<u8> {
    if blob.pbData.is_null() || blob.cbData == 0 {
        return Vec::new();
    }
    let data =
        unsafe { std::slice::from_raw_parts(blob.pbData, blob.cbData as usize) }.to_vec();
    unsafe { LocalFree(Some(HLOCAL(blob.pbData as *mut _))) };
    blob.pbData = std::ptr::null_mut();
    data
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_open_round_trip_hides_plaintext() {
        let sealed = seal("sk-test-123").unwrap();
        assert!(sealed.starts_with(PREFIX));
        assert!(!sealed.contains("sk-test-123"));
        assert_eq!(open(&sealed).unwrap(), "sk-test-123");
    }

    #[test]
    fn open_rejects_bad_input_without_panic() {
        assert!(open("dpapi:!!!非法").is_err());
        assert!(open("sk-test-plain").is_err());
        // base64 合法但不是 DPAPI 密文
        assert!(open("dpapi:AAAA").is_err());
    }

    #[test]
    fn seal_open_round_trip_empty() {
        let sealed = seal("").unwrap();
        assert_eq!(open(&sealed).unwrap(), "");
    }
}
