//! A signed user agent for the requests that open a console connection.
//!
//! OCI's audit log records the user agent of every request. The tag lets a
//! watcher tell a console opened by this tool from one opened by somebody
//! else with the same OCI credentials:
//!
//! `console/VERSION (oci-sig=v1.UNIX_TIME.HEX)`
//!
//! `HEX` is HMAC-SHA256 over `console-oci-v1\nINSTANCE_OCID\nUNIX_TIME` with a
//! key both sides share. Without a key only `console/VERSION` is sent, which
//! proves nothing.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

/// Names the key file; empty turns signing off.
pub const KEY_FILE_ENV: &str = "CONSOLE_OCI_SIGNING_KEY_FILE";
/// What the OCI SDK appends to its user agent.
pub const USER_AGENT_ENV: &str = "OCI_SDK_APPEND_USER_AGENT";
/// A shorter key is refused.
const MIN_KEY: usize = 32;

/// `$CONSOLE_OCI_SIGNING_KEY_FILE`, else `console/oci-signing-key` in the
/// user's configuration directory when it is there.
fn key_file() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(KEY_FILE_ENV) {
        return (!path.is_empty()).then(|| PathBuf::from(path));
    }
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(config.join("console/oci-signing-key")).filter(|p| p.exists())
}

fn read_key(path: &Path) -> Option<zeroize::Zeroizing<Vec<u8>>> {
    let data = match std::fs::read(path) {
        Ok(data) => zeroize::Zeroizing::new(data),
        Err(e) => {
            tracing::warn!("cannot read the OCI signing key {}: {e}", path.display());
            return None;
        }
    };
    let key = data.trim_ascii();
    if key.len() < MIN_KEY {
        tracing::warn!("the OCI signing key {} is too short", path.display());
        return None;
    }
    Some(zeroize::Zeroizing::new(key.to_vec()))
}

fn signature(key: &[u8], instance: &str, time: u64) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes any key length");
    mac.update(format!("console-oci-v1\n{instance}\n{time}").as_bytes());
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn tag(key: Option<&[u8]>, instance: &str, time: u64) -> String {
    let base = concat!("console/", env!("CARGO_PKG_VERSION"));
    match key {
        Some(key) => format!(
            "{base} (oci-sig=v1.{time}.{})",
            signature(key, instance, time)
        ),
        None => base.to_string(),
    }
}

/// The user agent suffix for requests about INSTANCE, now. A suffix the
/// caller's environment already sets is kept. A missing or unusable key
/// never stops a console from opening.
pub(super) fn user_agent(instance: &str) -> String {
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let key = key_file().and_then(|p| read_key(&p));
    let tag = tag(key.as_ref().map(|k| k.as_slice()), instance, time);
    match std::env::var(USER_AGENT_ENV) {
        Ok(own) if !own.trim().is_empty() => format!("{} {tag}", own.trim()),
        _ => tag,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &[u8] = b"0123456789abcdef0123456789abcdef";

    #[test]
    fn the_tag_is_stable_for_other_implementations() {
        // maoline checks the same vector.
        assert_eq!(
            signature(KEY, "ocid1.instance.oc1..example", 1_767_225_600),
            "6fda540a6a831c57ac70ccb12c4090954cc8cba37065ec00feca964bdcf1c270"
        );
        let t = tag(Some(KEY), "ocid1.instance.oc1..example", 1_767_225_600);
        assert!(t.starts_with("console/"), "{t}");
        assert!(t.contains(" (oci-sig=v1.1767225600."), "{t}");
        assert!(t.ends_with(')'), "{t}");
    }

    #[test]
    fn without_a_key_nothing_is_signed() {
        assert!(!tag(None, "ocid1.instance.oc1..example", 1).contains("oci-sig"));
    }

    #[test]
    fn short_and_missing_keys_are_not_used() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        assert!(read_key(&path).is_none());
        std::fs::write(&path, "short\n").unwrap();
        assert!(read_key(&path).is_none());
        std::fs::write(&path, [KEY, b"\n"].concat()).unwrap();
        assert_eq!(read_key(&path).unwrap().as_slice(), KEY);
    }
}
