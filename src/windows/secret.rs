//! Files encrypted for this Windows account.

use std::fs;
use std::io::{Error, Result};
use std::path::Path;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};

pub fn save(path: &Path, data: &[u8]) -> Result<()> {
    let encrypted = convert(data, |input, output| unsafe {
        CryptProtectData(input, null(), null(), null(), null(), CRYPTPROTECT_UI_FORBIDDEN, output)
    })?;
    fs::write(path, encrypted)
}

pub fn load(path: &Path) -> Result<Vec<u8>> {
    convert(&fs::read(path)?, |input, output| unsafe {
        CryptUnprotectData(
            input,
            null_mut(),
            null(),
            null(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            output,
        )
    })
}

fn convert(
    data: &[u8],
    call: impl FnOnce(*const CRYPT_INTEGER_BLOB, *mut CRYPT_INTEGER_BLOB) -> i32,
) -> Result<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    if call(&input, &mut output) == 0 {
        return Err(Error::last_os_error());
    }
    unsafe {
        let bytes = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        LocalFree(output.pbData.cast());
        Ok(bytes)
    }
}
