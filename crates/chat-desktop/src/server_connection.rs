//! Local development transport configuration. The active client is fixed at startup.
use serde::{Deserialize, Serialize};
use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::RwLock,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Http,
    H3,
    H3Remote,
}
impl Mode {
    pub const ALL: [Self; 3] = [Self::Http, Self::H3, Self::H3Remote];
}
impl std::fmt::Display for Mode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Http => "明文 HTTP（仅测试） / HTTP (testing only)",
            Self::H3 => "HTTP/3 + TLS 1.3",
            Self::H3Remote => "chat.apich.org · HTTP/3",
        })
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub mode: Mode,
    pub port: u16,
    pub ca_der_path: String,
    #[serde(default)]
    pub piv_cert_pem_path: String,
    #[serde(default)]
    pub piv_key_pem_path: String,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            // Default to the production server, verified against system roots.
            mode: Mode::H3Remote,
            port: 443,
            ca_der_path: String::new(),
            piv_cert_pem_path: String::new(),
            piv_key_pem_path: String::new(),
        }
    }
}
fn read_bounded(path: &Path, limit: u64) -> Result<Vec<u8>, &'static str> {
    if !std::fs::symlink_metadata(path)
        .map_err(|_| "cannot inspect server configuration or certificate")?
        .file_type()
        .is_file()
    {
        return Err("server configuration and certificate must be regular files");
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    // Re-check the final component atomically when opening it: a local process
    // could replace the file after the metadata check with a symlink or FIFO.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .map_err(|_| "cannot read server configuration or certificate")?;
    if !file
        .metadata()
        .map_err(|_| "cannot inspect server configuration or certificate")?
        .is_file()
    {
        return Err("server configuration and certificate must be regular files");
    }
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "cannot read server configuration or certificate")?;
    if bytes.len() as u64 > limit {
        return Err("server configuration or certificate too large");
    }
    Ok(bytes)
}
fn decode_pem_blocks(pem: &str, want_cert: bool) -> Vec<Vec<u8>> {
    let mut blocks = Vec::new();
    let mut inside = false;
    let mut buf = String::new();
    for line in pem.lines() {
        let t = line.trim();
        if t.starts_with("-----BEGIN ") {
            let is_cert = t.contains("CERTIFICATE");
            inside = is_cert == want_cert;
            buf.clear();
        } else if t.starts_with("-----END ") {
            if inside {
                if let Some(der) = decode_b64_std(&buf) {
                    blocks.push(der);
                }
            }
            inside = false;
            buf.clear();
        } else if inside {
            buf.push_str(t);
        }
    }
    blocks
}

fn decode_b64_std(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut val = 0u32;
    let mut valb = -8i32;
    for b in s.bytes() {
        if b.is_ascii_whitespace() || b == b'=' {
            continue;
        }
        let d = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        val = (val << 6) | u32::from(d);
        valb += 6;
        if valb >= 0 {
            out.push(((val >> valb) & 0xff) as u8);
            valb -= 8;
        }
    }
    Some(out)
}

impl Config {
    fn attach_piv(
        &self,
        client: chat_client::DevelopmentClient,
    ) -> Result<chat_client::DevelopmentClient, &'static str> {
        let cert_path = self.piv_cert_pem_path.trim();
        let key_path = self.piv_key_pem_path.trim();
        if cert_path.is_empty() && key_path.is_empty() {
            return Ok(client);
        }
        let (cp, kp) = (Path::new(cert_path), Path::new(key_path));
        if !cp.is_absolute() || !kp.is_absolute() {
            return Err("PIV certificate and key paths must be absolute");
        }
        let cert_bytes = read_bounded(cp, 128 * 1024)?;
        let key_bytes = read_bounded(kp, 64 * 1024)?;
        let certs = match std::str::from_utf8(&cert_bytes) {
            Ok(pem) if pem.contains("-----BEGIN ") => decode_pem_blocks(pem, true),
            _ => vec![cert_bytes],
        };
        let key_der = match std::str::from_utf8(&key_bytes) {
            Ok(pem) if pem.contains("-----BEGIN ") => decode_pem_blocks(pem, false)
                .into_iter()
                .next()
                .ok_or("invalid PIV private key PEM")?,
            _ => key_bytes,
        };
        client.with_piv_identity(certs, &key_der)
    }

    fn client(&self) -> Result<chat_client::DevelopmentClient, &'static str> {
        if self.port == 0 {
            return Err("invalid server port");
        }
        let client = match self.mode {
            Mode::Http => {
                #[cfg(target_os = "android")]
                return Err("Android requires HTTP/3 for local development server");
                #[cfg(not(target_os = "android"))]
                chat_client::DevelopmentClient::new(self.port)?
            }
            Mode::H3 | Mode::H3Remote => {
                if self.mode == Mode::H3Remote && self.port != 443 {
                    return Err("remote server requires port 443");
                }
                if self.mode == Mode::H3Remote && self.ca_der_path.trim().is_empty() {
                    chat_client::DevelopmentClient::new_h3_remote_system_roots()?
                } else {
                    let path = Path::new(&self.ca_der_path);
                    if !path.is_absolute() {
                        return Err("certificate path must be absolute");
                    }
                    let cert = read_bounded(path, 64 * 1024)?;
                    if self.mode == Mode::H3Remote {
                        chat_client::DevelopmentClient::new_h3_remote(&cert)?
                    } else {
                        chat_client::DevelopmentClient::new_h3(self.port, &cert)?
                    }
                }
            }
        };
        self.attach_piv(client)
    }
    pub fn load(path: &Path) -> Result<Self, &'static str> {
        match std::fs::symlink_metadata(path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(_) => return Err("cannot inspect server configuration"),
        }
        let bytes = read_bounded(path, 4096)?;
        let text = std::str::from_utf8(&bytes).map_err(|_| "invalid server configuration")?;
        toml::from_str(text).map_err(|_| "invalid server configuration")
    }
    pub fn save(&self, path: &Path) -> Result<(), &'static str> {
        self.client()?;
        let source = toml::to_string(self).map_err(|_| "invalid server configuration")?;
        super::save_text(path, &source).map_err(|_| "cannot save server configuration")?;
        reload();
        Ok(())
    }
}
pub fn path() -> Option<PathBuf> {
    super::preferences::default_path().map(|p| p.with_file_name("server.toml"))
}
type ClientResult = Result<chat_client::DevelopmentClient, &'static str>;
static CLIENT: RwLock<Option<ClientResult>> = RwLock::new(None);
/// Drop the cached client so the next call rebuilds it from `server.toml`
/// (lets users switch servers or certificates without restarting).
pub fn reload() {
    if let Ok(mut slot) = CLIENT.write() {
        *slot = None;
    }
}
pub fn client() -> ClientResult {
    if let Ok(slot) = CLIENT.read()
        && let Some(cached) = slot.as_ref()
    {
        return cached.clone();
    }
    let built = path()
        .ok_or("server configuration path unavailable")
        .and_then(|p| Config::load(&p))
        .and_then(|c| c.client());
    if let Ok(mut slot) = CLIENT.write() {
        *slot = Some(built.clone());
    }
    built
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn malformed_or_missing_certificate_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.toml");
        assert_eq!(Config::load(&path).unwrap().port, 443);
        std::fs::write(
            &path,
            "mode = 'h3'\nport = 3001\nca_der_path = 'relative'\n",
        )
        .unwrap();
        assert!(Config::load(&path).unwrap().client().is_err());
        std::fs::write(&path, "mode = 'broken'\n").unwrap();
        assert!(Config::load(&path).is_err());
        let invalid = Config {
            mode: Mode::H3,
            port: 3001,
            ca_der_path: dir
                .path()
                .join("missing.der")
                .to_string_lossy()
                .into_owned(),
            piv_cert_pem_path: String::new(),
            piv_key_pem_path: String::new(),
        };
        assert!(invalid.save(&path).is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), "mode = 'broken'\n");
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_certificate_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("certificate.der");
        let link = dir.path().join("certificate-link.der");
        std::fs::write(&target, b"example").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(read_bounded(&link, 1024).is_err());
    }
}
