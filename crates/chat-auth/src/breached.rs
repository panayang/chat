//! Offline SHA-1 lookup for operator-provided breached-password lists.
//! SHA-1 is used only for corpus compatibility, never password storage.
use sha1::{Digest, Sha1};
use std::{
    io::{BufRead, BufReader, Read},
    path::Path,
};
use zeroize::Zeroizing;

const MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_ENTRIES: usize = 4_000_000;
const MAX_LINE_BYTES: u64 = 82;

pub struct BreachedPasswords {
    hashes: Vec<[u8; 20]>,
}
impl BreachedPasswords {
    /// Accept a local UTF-8/ASCII file with one 40-digit SHA-1 hash per line,
    /// optionally followed by `:count` as in a HIBP-style hash corpus.
    /// A subset is not a comprehensive corpus. Invalid or empty files fail closed.
    pub fn from_file(path: &Path) -> Result<Self, &'static str> {
        if !path.is_absolute() {
            return Err("password blocklist path must be absolute");
        }
        if !std::fs::symlink_metadata(path)
            .map_err(|_| "cannot inspect password blocklist")?
            .file_type()
            .is_file()
        {
            return Err("password blocklist must be a regular file");
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = options
            .open(path)
            .map_err(|_| "cannot open password blocklist")?;
        let metadata = file
            .metadata()
            .map_err(|_| "cannot inspect password blocklist")?;
        if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
            return Err("invalid password blocklist file");
        }
        Self::read(BufReader::new(file.take(MAX_FILE_BYTES + 1)))
    }
    fn read(mut reader: impl BufRead) -> Result<Self, &'static str> {
        let mut hashes = Vec::new();
        let mut line = Vec::new();
        let mut total = 0u64;
        loop {
            line.clear();
            let n = reader
                .by_ref()
                .take(MAX_LINE_BYTES)
                .read_until(b'\n', &mut line)
                .map_err(|_| "cannot read password blocklist")?;
            if n == 0 {
                break;
            }
            total = total
                .checked_add(n as u64)
                .ok_or("password blocklist too large")?;
            if total > MAX_FILE_BYTES || n as u64 == MAX_LINE_BYTES && !line.ends_with(b"\n") {
                return Err("invalid password blocklist line");
            }
            if line.ends_with(b"\n") {
                line.pop();
            }
            if line.ends_with(b"\r") {
                line.pop();
            }
            let (hex, count) = match line.iter().position(|b| *b == b':') {
                Some(index) => (&line[..index], Some(&line[index + 1..])),
                None => (line.as_slice(), None),
            };
            if hex.len() != 40
                || count.is_some_and(|count| {
                    count.is_empty()
                        || !count.iter().all(u8::is_ascii_digit)
                        || count.iter().all(|digit| *digit == b'0')
                })
            {
                return Err("invalid password blocklist line");
            }
            let mut hash = [0u8; 20];
            for (slot, pair) in hash.iter_mut().zip(hex.as_chunks::<2>().0) {
                let nibble = |b: u8| match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                };
                *slot = (nibble(pair[0]).ok_or("invalid password blocklist hash")? << 4)
                    | nibble(pair[1]).ok_or("invalid password blocklist hash")?;
            }
            hashes.push(hash);
            if hashes.len() > MAX_ENTRIES {
                return Err("password blocklist has too many entries");
            }
        }
        if hashes.is_empty() {
            return Err("password blocklist is empty");
        }
        hashes.sort_unstable();
        hashes.dedup();
        Ok(Self { hashes })
    }
    pub(crate) fn contains(&self, password: &str) -> bool {
        let digest = Zeroizing::new(<[u8; 20]>::from(Sha1::digest(password.as_bytes())));
        self.hashes.binary_search(&*digest).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_hashes_and_rejects_malformed_lists() {
        let data = b"5BAA61E4C9B93F3F0682250B6CF8331B7EE68FD8:100\n7c4a8d09ca3762af61e59520943dc26494f8941b\r\n";
        let list = BreachedPasswords::read(&data[..]).unwrap();
        assert!(list.contains("password"));
        assert!(list.contains("123456"));
        assert!(!list.contains("different"));
        for data in [
            &b""[..],
            &b"garbage\n"[..],
            &b"5BAA61E4C9B93F3F0682250B6CF8331B7EE68FD8:abc\n"[..],
            &b"5BAA61E4C9B93F3F0682250B6CF8331B7EE68FD8:0\n"[..],
            &[b'x'; 200][..],
        ] {
            assert!(BreachedPasswords::read(data).is_err());
        }
    }
    #[cfg(unix)]
    #[test]
    fn rejects_symlink_and_relative_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hashes");
        std::fs::write(&path, b"5BAA61E4C9B93F3F0682250B6CF8331B7EE68FD8\n").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(BreachedPasswords::from_file(&link).is_err());
        assert!(BreachedPasswords::from_file(Path::new("relative")).is_err());
        assert!(
            BreachedPasswords::from_file(&path)
                .unwrap()
                .contains("password")
        );
    }
}
