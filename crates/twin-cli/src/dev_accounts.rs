//! Dev accounts: keys Twin funds on every fork, so tests have accounts to
//! sign with.
//!
//! The keys are random and made once per install, then kept in
//! `~/.twin/dev-accounts.json` (or `$TWIN_HOME`). Twin never ships a fixed
//! set: publicly known keys get funded on mainnet by mistake and drained.

use anyhow::{Context, Result};
use ed25519_dalek::SigningKey;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Serialize, Deserialize)]
pub struct DevAccount {
    pub address: String,
    pub secret: String,
}

fn home() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("TWIN_HOME") {
        return Ok(PathBuf::from(dir));
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .context("cannot find a home directory for Twin's dev keys; set TWIN_HOME")?;
    Ok(PathBuf::from(home).join(".twin"))
}

/// The first `count` dev accounts, making keys that don't exist yet.
pub fn load(count: usize) -> Result<Vec<DevAccount>> {
    let dir = home()?;
    let path = dir.join("dev-accounts.json");
    let mut accounts: Vec<DevAccount> = match std::fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("reading {}", path.display()))?
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    if accounts.len() < count {
        while accounts.len() < count {
            accounts.push(generate()?);
        }
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        write_private(&path, &serde_json::to_vec_pretty(&accounts)?)
            .with_context(|| format!("writing {}", path.display()))?;
    }
    accounts.truncate(count);
    Ok(accounts)
}

pub fn path() -> Result<PathBuf> {
    Ok(home()?.join("dev-accounts.json"))
}

fn generate() -> Result<DevAccount> {
    let mut seed = [0u8; 32];
    getrandom::getrandom(&mut seed).context("reading random bytes for a dev key")?;
    let public = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
    Ok(DevAccount {
        address: stellar_strkey::ed25519::PublicKey(public)
            .to_string()
            .as_str()
            .to_string(),
        secret: stellar_strkey::Unredacted(&stellar_strkey::ed25519::PrivateKey(seed))
            .to_string()
            .as_str()
            .to_string(),
    })
}

/// Writes a file only its owner can read.
fn write_private(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_random_and_match() {
        let a = generate().unwrap();
        let b = generate().unwrap();
        assert_ne!(a.address, b.address);
        let seed = stellar_strkey::ed25519::PrivateKey::from_string(&a.secret).unwrap();
        let public = SigningKey::from_bytes(&seed.0).verifying_key().to_bytes();
        assert_eq!(
            stellar_strkey::ed25519::PublicKey(public)
                .to_string()
                .as_str(),
            a.address
        );
    }
}
