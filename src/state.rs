//! On-disk state. Override with `LOGFOG_STATE_DIR`. Otherwise this is
//! `$XDG_STATE_HOME/logfog` (or the platform state directory).

use std::path::PathBuf;

pub fn root() -> PathBuf {
    if let Ok(dir) = std::env::var("LOGFOG_STATE_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    dirs::state_dir()
        .or_else(dirs::data_dir)
        .unwrap_or_else(std::env::temp_dir)
        .join("logfog")
}

pub fn ensure_root() -> PathBuf {
    let dir = root();
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn session_db() -> PathBuf {
    ensure_root().join("session.sqlite")
}

pub fn retain_bytes() -> u64 {
    let mb = std::env::var("LOGFOG_RETAIN_MB")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(512);
    mb.saturating_mul(1024 * 1024)
}

pub fn session_dir(id: &str) -> PathBuf {
    ensure_root().join("sessions").join(sanitize(id))
}

pub fn spool_path(id: &str) -> PathBuf {
    session_dir(id).join("spool.log")
}

pub fn meta_path(id: &str) -> PathBuf {
    session_dir(id).join("meta.json")
}

pub fn session_drain_path(id: &str) -> PathBuf {
    session_dir(id).join("drain.json")
}

/// Deterministic Drain snapshot path under `$LOGFOG_STATE_DIR/drain/` for a set of
/// local input paths (canonicalized and sorted). Returns `None` when no paths are given.
pub fn dataset_drain_path(paths: &[String]) -> Option<PathBuf> {
    let mut keys: Vec<String> = paths
        .iter()
        .filter(|p| p.as_str() != "-")
        .map(|p| {
            std::fs::canonicalize(p)
                .map(|c| c.to_string_lossy().into_owned())
                .unwrap_or_else(|_| p.clone())
        })
        .collect();
    if keys.is_empty() {
        return None;
    }
    keys.sort();
    keys.dedup();
    let mut h: u64 = 0xcbf29ce484222325;
    for k in &keys {
        for &b in k.as_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x100000001b3);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x100000001b3);
    }
    Some(ensure_root().join("drain").join(format!("{h:016x}.json")))
}

pub fn session_exists(id: &str) -> bool {
    meta_path(id).is_file()
        || spool_path(id).is_file()
        || crate::spool::has_segments(&session_dir(id))
}

/// Unique ephemeral directory for an in-process rolling stream spool (auto-cleaned on drop).
pub fn ephemeral_spool_dir(prefix: &str) -> PathBuf {
    let suffix = crate::web::random_token()
        .map(|t| t[..8].to_string())
        .unwrap_or_else(|_| "0".into());
    ensure_root().join("sessions").join(sanitize(&format!(
        "live-{prefix}-{}-{suffix}",
        std::process::id()
    )))
}

fn sanitize(id: &str) -> String {
    let cleaned: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(80)
        .collect();
    if cleaned.is_empty() {
        "session".into()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn root_ends_with_logfog_when_dirs_used() {
        let fallback = dirs::state_dir()
            .or_else(dirs::data_dir)
            .unwrap_or_else(std::env::temp_dir)
            .join("logfog");
        assert_eq!(
            fallback.file_name().and_then(|s| s.to_str()),
            Some("logfog")
        );
    }
}
