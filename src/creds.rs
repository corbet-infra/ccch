//! Key pairs in the AWS shared-credentials format (the format the fleet seals client keys in).

use anyhow::{Context, Result, bail};
use std::path::Path;

#[derive(Clone)]
pub struct KeyPair {
    pub access_key: String,
    pub secret_key: String,
}

impl std::fmt::Debug for KeyPair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyPair")
            .field("access_key", &self.access_key)
            .finish_non_exhaustive()
    }
}

/// Reads the first profile of a shared-credentials file.
pub fn read_key_pair(path: &Path) -> Result<KeyPair> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    parse_key_pair(&text).with_context(|| format!("in {}", path.display()))
}

pub fn parse_key_pair(text: &str) -> Result<KeyPair> {
    let mut ak = None;
    let mut sk = None;
    let mut sections = 0;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') {
            sections += 1;
            if sections > 1 && ak.is_some() && sk.is_some() {
                break;
            }
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let v = v.trim().to_string();
            match k.trim() {
                "aws_access_key_id" => ak = Some(v),
                "aws_secret_access_key" => sk = Some(v),
                _ => {}
            }
        }
    }
    match (ak, sk) {
        (Some(a), Some(s)) if !a.is_empty() && !s.is_empty() => Ok(KeyPair {
            access_key: a,
            secret_key: s,
        }),
        _ => bail!("no aws_access_key_id / aws_secret_access_key pair found"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_first_profile() {
        let kp = parse_key_pair("[default]\naws_access_key_id = AK\naws_secret_access_key=SK\n[other]\naws_access_key_id=X\n").unwrap();
        assert_eq!(kp.access_key, "AK");
        assert_eq!(kp.secret_key, "SK");
    }

    #[test]
    fn debug_hides_secret() {
        let kp = KeyPair {
            access_key: "AK".into(),
            secret_key: "SECRET".into(),
        };
        assert!(!format!("{kp:?}").contains("SECRET"));
    }
}
