//! Where the relay reaches celily: a socket celily listens on.

use std::fmt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::str::FromStr;

/// A socket celily listens on: `unix:<path>`, written like the addresses
/// of LXD's proxy devices.
pub enum Target {
    Unix(PathBuf),
}

impl Target {
    pub fn connect(&self) -> Result<UnixStream, String> {
        match self {
            Self::Unix(path) => {
                UnixStream::connect(path).map_err(|error| format!("{self}: {error}"))
            },
        }
    }
}

impl FromStr for Target {
    type Err = String;

    fn from_str(target: &str) -> Result<Self, Self::Err> {
        match target.split_once(':') {
            Some(("unix", path)) if !path.is_empty() => Ok(Self::Unix(path.into())),
            _ => Err(format!(
                "unsupported target {target:?}: expected unix:<path>"
            )),
        }
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unix(path) => write!(f, "unix:{}", path.display()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_unix_target_is_a_path() {
        let target: Target = "unix:/run/celily/sockets/http.sock".parse().unwrap();
        let Target::Unix(path) = &target;
        assert_eq!(path.to_str(), Some("/run/celily/sockets/http.sock"));
        assert_eq!(target.to_string(), "unix:/run/celily/sockets/http.sock");
    }

    #[test]
    fn other_targets_are_errors() {
        for target in ["unix:", "/run/http.sock", "tcp:127.0.0.1:80", "vsock:2:80"] {
            assert!(target.parse::<Target>().is_err(), "{target}");
        }
    }
}
