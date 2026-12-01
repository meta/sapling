/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Cross-platform local bytes and paths conversion.
//!
//! On POSIX, it's a cost-free conversion. No round-trips with UTF-8 strings.
//! On Windows, it's using `MultiByteToWideChar` under the hood.
//!
//! Note: The types returned by the functions are different (`Path` vs `PathBuf`)
//! because allocation is needed on Windows.

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

pub use sys::local_bytes_to_osstring;
pub use sys::local_bytes_to_path;
pub use sys::osstring_to_local_bytes;
pub use sys::path_to_local_bytes;
pub use sys::shell_output_bytes_to_path;
#[cfg(unix)]
use unix as sys;
#[cfg(windows)]
use windows as sys;

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::io::Result;

    use super::*;

    #[test]
    fn test_ascii7bit_roundtrip() {
        check_roundtrip(b"/var/log/a.log").expect("roundtrip");
        check_roundtrip(b"").expect("roundtrip");
    }

    #[test]
    fn test_utf8_roundtrip() {
        let bytes = b"\xE7\xAE\xA1\xE7\x90\x86\xE5\x91\x98\x2F\xE6\xA1\x8C\xE9\x9D\xA2";

        check_roundtrip(&bytes[..]).expect("roundtrip");
    }

    fn check_roundtrip(bin_path: &[u8]) -> Result<()> {
        let path = local_bytes_to_path(bin_path)?;
        let bin_path_roundtrip = path_to_local_bytes(&path)?;
        assert_eq!(bin_path[..], bin_path_roundtrip[..]);
        Ok(())
    }

    #[cfg(windows)]
    fn get_encoded_sample() -> (String, Vec<u8>) {
        match unsafe { winapi::um::winnls::GetACP() } {
            1250 => ("Ł".into(), vec![163]),
            1251 => ("Ї".into(), vec![175]),
            1252 => ("ü".into(), vec![252]),
            _ => ("A".into(), vec![65]),
        }
    }

    #[cfg(unix)]
    fn get_encoded_sample() -> (String, Vec<u8>) {
        ("Їü".into(), vec![208, 135, 195, 188])
    }

    #[test]
    fn test_osstring_to_local_bytes() {
        let (s, b) = get_encoded_sample();
        let os = &OsString::from(s);
        let r = osstring_to_local_bytes(os).unwrap();
        assert_eq!(r[..], b[..]);
    }

    #[test]
    fn test_local_bytes_to_osstring() {
        let (s, b) = get_encoded_sample();
        let r = local_bytes_to_osstring(&b).unwrap();
        assert_eq!(OsString::from(s), r);
    }

    #[test]
    fn test_shell_output_bytes_to_path_utf8() {
        let utf8 = "管理员/桌面";
        let path = shell_output_bytes_to_path(utf8.as_bytes()).unwrap();
        assert_eq!(std::path::Path::new(utf8), path.as_ref());
    }

    #[cfg(windows)]
    #[test]
    fn test_shell_output_bytes_to_path_acp() {
        let (s, b) = get_encoded_sample();
        let path = shell_output_bytes_to_path(&b).unwrap();
        assert_eq!(std::path::PathBuf::from(s), path.into_owned());
    }
}
