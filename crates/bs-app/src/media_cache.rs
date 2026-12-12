//! Кэш медиа на диске: картинки, аудио и видео, показанные в лентах,
//! хранятся локально, чтобы повторный показ и перезапуск клиента не дёргали
//! сеть.
//!
//! Ключ — хэш адреса файла (инстанс + путь на нём); значение — файл как есть.
//! Вытеснение — по давности обращения (mtime), в пределах лимита из настроек
//! (`mediaCacheMb`, 0 — выключен). Запись — через [`crate::files::write_private`]
//! (0600, через временный файл: читатель видит файл целиком или его нет).
//! В браузере дискового кэша нет: HTTP-кэш ведёт сам браузер.

use std::sync::{Arc, Mutex};

/// Каталог кэша внутри каталога настроек.
const DIR_NAME: &str = "media_cache";

/// Настроенный кэш; `None` — выключен или домашний каталог неизвестен.
#[cfg(not(target_arch = "wasm32"))]
static CACHE: Mutex<Option<Cache>> = Mutex::new(None);

/// Включает кэш с лимитом `limit_bytes` байт (0 — выключен). Один раз при
/// старте, до появления сессий.
pub(crate) fn init(limit_bytes: u64) {
    set_limit(limit_bytes);
}

/// Меняет лимит на лету (0 — выключить). Новые файлы сохраняются по новому
/// правилу; уже скачанные на диске остаются, пока не вытеснятся.
pub(crate) fn apply(limit_bytes: u64) {
    set_limit(limit_bytes);
}

#[cfg(not(target_arch = "wasm32"))]
fn set_limit(limit_bytes: u64) {
    let cache = (limit_bytes > 0)
        .then(crate::saved_session::config_dir)
        .flatten()
        .map(|dir| Cache {
            dir: dir.join(DIR_NAME),
            limit: limit_bytes,
        });
    *lock_cache() = cache;
}

#[cfg(target_arch = "wasm32")]
fn set_limit(limit_bytes: u64) {
    let _ = limit_bytes;
}

#[cfg(not(target_arch = "wasm32"))]
fn lock_cache() -> std::sync::MutexGuard<'static, Option<Cache>> {
    CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Файл, скачанный раньше для ключа `key`; обновляет время обращения.
pub(crate) fn get(key: &str) -> Option<Arc<[u8]>> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        lock_cache().as_ref().and_then(|cache| cache.get(key))
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = key;
        None
    }
}

/// Сохраняет файл под ключом `key` в фоне: вызывающий поток не ждёт.
pub(crate) fn put(key: String, bytes: Vec<u8>) {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let Some(cache) = lock_cache().clone() else {
            return;
        };
        bs_rt::spawn_blocking(move || cache.put(&key, &bytes));
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (key, bytes);
    }
}

/// Ключ кэша: адрес инстанса и путь файла; для внешних ссылок (GIF с CDN) —
/// сама ссылка. Один файл на разных инстансах — разные ключи.
#[must_use]
pub(crate) fn key_for(base: &str, path: &bs_api::AssetPath) -> String {
    use sha2::Digest as _;
    let mut hasher = sha2::Sha256::new();
    if path.is_external() {
        hasher.update(b"external\n");
    } else {
        hasher.update(base.as_bytes());
        hasher.update(b"\n");
    }
    hasher.update(path.as_str().as_bytes());
    hex(&hasher.finalize())
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone)]
struct Cache {
    dir: std::path::PathBuf,
    limit: u64,
}

#[cfg(not(target_arch = "wasm32"))]
impl Cache {
    fn path(&self, key: &str) -> std::path::PathBuf {
        self.dir.join(format!("{key}.bin"))
    }

    fn get(&self, key: &str) -> Option<Arc<[u8]>> {
        let path = self.path(key);
        let bytes = crate::files::read(&path).ok()?;
        // mtime — «когда обращались»: по нему работает вытеснение.
        if let Ok(file) = crate::files::OpenOptions::new().write(true).open(&path) {
            let _ = file.set_modified(std::time::SystemTime::now());
        }
        Some(Arc::from(bytes.into_boxed_slice()))
    }

    /// Сохраняет файл и вытесняет старые к лимиту. Блокирующая — вызывается
    /// из фонового потока.
    fn put(&self, key: &str, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let path = self.path(key);
        if crate::files::write_private(&path, bytes).is_err() {
            return;
        }
        self.enforce_limit(&path);
    }

    /// Удаляет самые старые файлы, пока сумма не станет не больше лимита.
    /// Свежесохранённый файл не удаляется, даже если он один не влезает.
    fn enforce_limit(&self, fresh: &std::path::Path) {
        let Ok(entries) = crate::files::read_dir(&self.dir) else {
            return;
        };
        let mut files: Vec<(Option<std::time::SystemTime>, std::path::PathBuf, u64)> = Vec::new();
        let mut total = 0_u64;
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = crate::files::metadata(&path) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            total += meta.len();
            files.push((meta.modified().ok(), path, meta.len()));
        }
        if total <= self.limit {
            return;
        }
        // Самая старая первая; без mtime — в начало.
        files.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        for (_, path, len) in files {
            if total <= self.limit || path == fresh {
                break;
            }
            if crate::files::remove_file(&path).is_ok() {
                total -= len;
            }
        }
    }
}

/// Строка в шестнадцатеричном виде.
fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(DIGITS[(byte >> 4) as usize]));
        out.push(char::from(DIGITS[(byte & 15) as usize]));
    }
    out
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, reason = "тесты")]

    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bs-media-cache-{tag}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        crate::files::create_dir_all(&dir).unwrap();
        dir
    }

    fn upload(name: &str) -> bs_api::AssetPath {
        bs_api::AssetPath::parse(&format!("/api/uploads/{name}")).unwrap()
    }

    #[test]
    fn put_then_get_returns_the_same_bytes() {
        let dir = temp_dir("roundtrip");
        let cache = Cache {
            dir: dir.clone(),
            limit: 1024 * 1024,
        };
        cache.put("key", &[1u8, 2, 3][..]);
        let got = cache.get("key").unwrap();
        assert_eq!(&*got, &[1, 2, 3]);
        assert!(cache.get("other").is_none());
        crate::files::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn eviction_removes_oldest_first() {
        let dir = temp_dir("evict");
        let cache = Cache {
            dir: dir.clone(),
            limit: 6,
        };
        cache.put("old", &[0u8; 4][..]);
        // mtime старого файла — час назад: иначе порядок недостоверен.
        let old_path = cache.path("old");
        let past = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            .saturating_sub(3600);
        let file = crate::files::OpenOptions::new()
            .write(true)
            .open(&old_path)
            .unwrap();
        file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(past))
            .unwrap();
        cache.put("new", &[1u8; 4][..]);
        assert!(cache.get("old").is_none(), "старый файл должен вытесниться");
        assert!(cache.get("new").is_some());
        crate::files::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn oversized_file_is_kept_when_it_is_the_only_one() {
        let dir = temp_dir("oversized");
        let cache = Cache {
            dir: dir.clone(),
            limit: 1,
        };
        cache.put("big", &[7u8; 100][..]);
        assert!(cache.get("big").is_some());
        crate::files::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn keys_depend_on_instance_and_path() {
        let path = upload("a.png");
        assert_ne!(
            key_for("https://one.example", &path),
            key_for("https://two.example", &path)
        );
        assert_eq!(
            key_for("https://one.example", &path),
            key_for("https://one.example", &upload("a.png"))
        );
        assert_ne!(
            key_for("https://one.example", &path),
            key_for("https://one.example", &upload("b.png"))
        );
        let external = bs_api::AssetPath::external("https://static.klipy.com/a.gif").unwrap();
        assert_eq!(
            key_for("https://one.example", &external),
            key_for("https://two.example", &external),
            "внешняя ссылка не зависит от инстанса"
        );
        assert_ne!(
            key_for("https://one.example", &external),
            key_for("https://one.example", &path)
        );
    }
}
