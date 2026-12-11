use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::Path,
};

use anyhow::{Context, Result};
use tempfile::NamedTempFile;
use x25519_dalek::{PublicKey, StaticSecret};

pub type PublicIdentity = [u8; 32];

pub struct Identity(StaticSecret);

impl Identity {
    pub fn load_or_create(path: &Path) -> Result<Self> {
        match Self::load(path) {
            Ok(identity) => return Ok(identity),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("无法读取设备身份"),
        }

        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).context("无法创建身份目录")?;
        let identity = Self::generate()?;
        let mut temporary = NamedTempFile::new_in(parent).context("无法创建临时身份文件")?;
        temporary.write_all(identity.private_key())?;
        temporary.as_file().sync_all()?;

        match temporary.persist_noclobber(path) {
            Ok(_) => Ok(identity),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                Self::load(path).context("无法读取已创建的设备身份")
            }
            Err(error) => Err(error.error).context("无法保存设备身份"),
        }
    }

    pub fn generate() -> Result<Self> {
        Ok(Self(StaticSecret::from(random_bytes()?)))
    }

    pub fn public_key(&self) -> PublicIdentity {
        PublicKey::from(&self.0).to_bytes()
    }

    pub(crate) fn private_key(&self) -> &[u8; 32] {
        self.0.as_bytes()
    }

    fn load(path: &Path) -> io::Result<Self> {
        let mut file = File::open(path)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "设备身份必须是普通文件",
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if file.metadata()?.permissions().mode() & 0o077 != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "设备身份文件只能由当前用户访问",
                ));
            }
        }
        let mut key = [0; 32];
        file.read_exact(&mut key)?;
        if file.read(&mut [0; 1])? != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "设备身份长度无效",
            ));
        }
        Ok(Self(StaticSecret::from(key)))
    }
}

pub(crate) fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|error| anyhow::anyhow!("无法生成随机字节：{error}"))?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_survives_restart_and_corruption_is_not_replaced() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("device.key");
        let first = Identity::load_or_create(&path)?;
        let second = Identity::load_or_create(&path)?;
        assert_eq!(first.public_key(), second.public_key());
        fs::write(&path, b"corrupt")?;
        assert!(Identity::load_or_create(&path).is_err());
        assert_eq!(fs::read(&path)?, b"corrupt");
        Ok(())
    }
}
