//! Local development transport configuration. The active client is fixed at startup.
use serde::{Deserialize, Serialize};
use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::OnceLock,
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
}
impl Default for Config {
    fn default() -> Self {
        Self {
            mode: Mode::Http,
            port: 3001,
            ca_der_path: String::new(),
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
impl Config {
    fn client(&self) -> Result<chat_client::DevelopmentClient, &'static str> {
        if self.port == 0 {
            return Err("invalid server port");
        }
        match self.mode {
            Mode::Http => {
                #[cfg(target_os = "android")]
                return Err("Android requires HTTP/3 for local development server");
                #[cfg(not(target_os = "android"))]
                chat_client::DevelopmentClient::new(self.port)
            }
            Mode::H3 | Mode::H3Remote => {
                if self.mode == Mode::H3Remote && self.port != 443 {
                    return Err("remote server requires port 443");
                }
                let path = Path::new(&self.ca_der_path);
                if !path.is_absolute() {
                    return Err("certificate path must be absolute");
                }
                let cert = read_bounded(path, 64 * 1024)?;
                if self.mode == Mode::H3Remote {
                    chat_client::DevelopmentClient::new_h3_remote(&cert)
                } else {
                    chat_client::DevelopmentClient::new_h3(self.port, &cert)
                }
            }
        }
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
        super::save_text(path, &source).map_err(|_| "cannot save server configuration")
    }
}
pub fn path() -> Option<PathBuf> {
    super::preferences::default_path().map(|p| p.with_file_name("server.toml"))
}
static CLIENT: OnceLock<Result<chat_client::DevelopmentClient, &'static str>> = OnceLock::new();
pub fn client() -> Result<chat_client::DevelopmentClient, &'static str> {
    CLIENT
        .get_or_init(|| {
            let path = path().ok_or("server configuration path unavailable")?;
            Config::load(&path)?.client()
        })
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn malformed_or_missing_certificate_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.toml");
        assert_eq!(Config::load(&path).unwrap().port, 3001);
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
