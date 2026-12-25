//! Последние удачные ответы. URL подписки и тело содержат данные доступа.
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

const LIMIT: usize = 16;

#[derive(Serialize, Deserialize)]
pub struct Entry {
    pub owner: String,
    pub url: String,
    pub body: String,
    // Старая версия сохраняла одну подписку без времени обновления.
    #[serde(default)]
    pub saved_at: u64,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Stored {
    List(Vec<Entry>),
    Legacy(Entry),
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn read(path: &Path) -> Vec<Entry> {
    match fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
    {
        Some(Stored::List(entries)) => entries,
        Some(Stored::Legacy(entry)) => vec![entry],
        None => Vec::new(),
    }
}

pub fn get(path: &Path, owner: &str, url: &str) -> Option<Entry> {
    read(path)
        .into_iter()
        .find(|e| e.owner == owner && e.url == url)
}

// Вызывается под блокировкой ServerList. При обрыве записи старая копия остаётся целой.
pub fn update(path: &Path, owner: &str, url: &str, result: Option<Entry>) -> io::Result<()> {
    let mut entries = read(path);
    entries.retain(|e| e.owner == owner && e.url != url);
    if let Some(entry) = result {
        entries.insert(0, entry);
    }
    entries.truncate(LIMIT);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("{}.{}.tmp", std::process::id(), now()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    let write = || -> io::Result<()> {
        file.write_all(&serde_json::to_vec(&entries)?)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    };
    let written = write();
    if written.is_err() {
        let _ = fs::remove_file(tmp);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(path: &Path, owner: &str, url: &str, body: &str) {
        update(
            path,
            owner,
            url,
            Some(Entry {
                owner: owner.into(),
                url: url.into(),
                body: body.into(),
                saved_at: now(),
            }),
        )
        .unwrap();
    }

    #[test]
    fn legacy_then_multiple_plans_and_revocation() {
        let path = std::env::temp_dir().join(format!("dp-plans-{}-{}", std::process::id(), now()));
        fs::write(&path, r#"{"owner":"user","url":"one","body":"old"}"#).unwrap();
        assert_eq!(get(&path, "user", "one").unwrap().saved_at, 0);
        put(&path, "user", "two", "second");
        put(&path, "user", "one", "new");
        assert_eq!(read(&path).len(), 2);
        assert!(get(&path, "other", "two").is_none());
        assert_eq!(get(&path, "user", "one").unwrap().body, "new");
        update(&path, "user", "one", None).unwrap();
        assert!(get(&path, "user", "one").is_none());
        assert_eq!(get(&path, "user", "two").unwrap().body, "second");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        put(&path, "other", "two", "mine");
        assert!(get(&path, "user", "two").is_none());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn broken_cache_is_a_miss_and_history_is_bounded() {
        let path = std::env::temp_dir().join(format!("dp-broken-{}-{}", std::process::id(), now()));
        fs::write(&path, b"{").unwrap();
        assert!(get(&path, "user", "one").is_none());
        for i in 0..=LIMIT {
            put(&path, "user", &i.to_string(), "body");
        }
        assert_eq!(read(&path).len(), LIMIT);
        assert!(get(&path, "user", "0").is_none());
        fs::remove_file(path).unwrap();
    }
}
