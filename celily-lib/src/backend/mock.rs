//! Mock implementations of the backend traits for testing.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::Mutex;

use async_trait::async_trait;

use super::{Device, ExecStdio, InstanceConfig};

/// A mock [`super::InstanceBackend`] that records all calls for verification.
pub struct MockInstanceBackend {
    pub calls: Mutex<Vec<MockInstanceCall>>,
}

impl MockInstanceBackend {
    pub fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum MockInstanceCall {
    Create { name: String },
    Start { name: String },
    Delete { name: String },
    AddDevice { name: String, device_name: String },
    Exec { name: String },
    ExecStdout { name: String },
    WriteFile { name: String, path: String },
    CreateSymlink { name: String, path: String },
}

#[derive(Debug, thiserror::Error)]
#[error("mock error")]
pub struct MockError;

#[async_trait]
impl super::InstanceBackend for MockInstanceBackend {
    type Error = MockError;

    async fn create(&self, name: &str, _config: &InstanceConfig) -> Result<(), Self::Error> {
        self.calls.lock().unwrap().push(MockInstanceCall::Create {
            name: name.to_string(),
        });
        Ok(())
    }

    async fn start(&self, name: &str) -> Result<(), Self::Error> {
        self.calls.lock().unwrap().push(MockInstanceCall::Start {
            name: name.to_string(),
        });
        Ok(())
    }

    fn delete(&self, name: &str) -> Result<(), Self::Error> {
        self.calls.lock().unwrap().push(MockInstanceCall::Delete {
            name: name.to_string(),
        });
        Ok(())
    }

    async fn add_device(
        &self,
        name: &str,
        device_name: &str,
        _device: &Device,
    ) -> Result<(), Self::Error> {
        self.calls
            .lock()
            .unwrap()
            .push(MockInstanceCall::AddDevice {
                name: name.to_string(),
                device_name: device_name.to_string(),
            });
        Ok(())
    }

    async fn exec(
        &self,
        name: &str,
        _cmd: &[String],
        _env: &HashMap<String, String>,
        _cwd: &Path,
        _uid: u32,
        _gid: u32,
        _home: Option<&Path>,
        _proxy_url: Option<&str>,
        _stdio: ExecStdio,
    ) -> Result<i32, Self::Error> {
        self.calls.lock().unwrap().push(MockInstanceCall::Exec {
            name: name.to_string(),
        });
        Ok(0)
    }

    async fn exec_stdout(&self, name: &str, _cmd: &[&str]) -> Result<String, Self::Error> {
        self.calls
            .lock()
            .unwrap()
            .push(MockInstanceCall::ExecStdout {
                name: name.to_string(),
            });
        Ok("running".to_string())
    }

    fn exec_argv(
        &self,
        name: &str,
        cmd: &[String],
        _env: &[(&str, &OsStr)],
        _cwd: &Path,
        _uid: u32,
        _gid: u32,
    ) -> Vec<OsString> {
        ["mock-exec", name, "--"]
            .into_iter()
            .chain(cmd.iter().map(String::as_str))
            .map(OsString::from)
            .collect()
    }

    async fn write_file(
        &self,
        name: &str,
        _content: &[u8],
        path: &str,
        _mode: &str,
        _uid: u32,
        _gid: u32,
    ) -> Result<(), Self::Error> {
        self.calls
            .lock()
            .unwrap()
            .push(MockInstanceCall::WriteFile {
                name: name.to_string(),
                path: path.to_string(),
            });
        Ok(())
    }

    async fn create_symlink(
        &self,
        name: &str,
        path: &str,
        _target: &str,
    ) -> Result<(), Self::Error> {
        self.calls
            .lock()
            .unwrap()
            .push(MockInstanceCall::CreateSymlink {
                name: name.to_string(),
                path: path.to_string(),
            });
        Ok(())
    }
}
