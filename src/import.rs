//! Тихий вход через уже установленную Яндекс Музыку.
//!
//! Официальный клиент (Electron/Chromium) хранит сессию Яндекса в зашифрованном
//! cookie-хранилище своего профиля. Здесь мы, НА МАШИНЕ ПОЛЬЗОВАТЕЛЯ и по его явному
//! запросу, расшифровываем эти cookie (DPAPI + AES-256-GCM, схема Chromium «v10»)
//! и отдаём их в [`crate::api::token_from_session`], которая меняет сессию на OAuth-токен.
//!
//! Значения cookie никуда не отправляются, кроме серверов Яндекса, и не логируются.
//! Файл сессии заблокирован, пока официальный клиент запущен, — тогда возвращаем
//! понятную ошибку с просьбой закрыть его.

use anyhow::{anyhow, bail, Context, Result};
use base64::prelude::*;
use std::path::{Path, PathBuf};

/// Профиль установленного клиента: `%APPDATA%\YandexMusic`.
pub fn official_profile() -> Option<PathBuf> {
    let p = dirs::config_dir()?.join("YandexMusic");
    p.join("Local State").is_file().then_some(p)
}

/// Читает cookie сессии из установленного клиента: (имя, значение, host_key).
/// Требует наличия `Session_id`.
pub fn session_cookies() -> Result<Vec<(String, String, String)>> {
    let profile = official_profile()
        .ok_or_else(|| anyhow!("Установленная Яндекс Музыка не найдена"))?;
    let key = aes_key(&profile)?;
    let jar = read_yandex_cookies(&profile, &key)?;
    if !jar.decrypted.iter().any(|(n, _, _)| n == "Session_id") {
        bail!("нет активной сессии Яндекса (закройте приложение Яндекс Музыка, если оно открыто)");
    }
    Ok(jar.decrypted)
}

/// Сводка для диагностики без раскрытия секретов (значения cookie не выводятся).
pub struct Diag {
    pub profile: bool,
    pub key_len: usize,
    pub total_rows: usize,
    pub decrypted: usize,
    pub has_session: bool,
    pub names: Vec<String>,
    pub schemes: Vec<(String, usize)>,
}

pub fn diagnose() -> Result<Diag> {
    let profile = official_profile().ok_or_else(|| anyhow!("профиль не найден"))?;
    let key = aes_key(&profile)?;
    let jar = read_yandex_cookies(&profile, &key)?;
    let mut names: Vec<String> = jar.decrypted.iter().map(|(n, _, _)| n.clone()).collect();
    names.sort();
    names.dedup();
    Ok(Diag {
        profile: true,
        key_len: key.len(),
        total_rows: jar.total_rows,
        decrypted: jar.decrypted.len(),
        has_session: jar.decrypted.iter().any(|(n, _, _)| n == "Session_id"),
        names,
        schemes: jar.schemes.into_iter().collect(),
    })
}

// ------------------------------------------------------------------ ключ

/// Достаёт AES-ключ Chromium: base64 из `Local State`, снять префикс `DPAPI`, DPAPI-decrypt.
fn aes_key(profile: &Path) -> Result<Vec<u8>> {
    let ls = std::fs::read_to_string(profile.join("Local State"))?;
    let v: serde_json::Value = serde_json::from_str(&ls)?;
    if v["os_crypt"]["app_bound_encrypted_key"].is_string() {
        bail!("клиент использует app-bound шифрование — тихий импорт не поддерживается");
    }
    let b64 = v["os_crypt"]["encrypted_key"]
        .as_str()
        .ok_or_else(|| anyhow!("в Local State нет os_crypt.encrypted_key"))?;
    let raw = BASE64_STANDARD.decode(b64)?;
    let raw = raw
        .strip_prefix(b"DPAPI")
        .ok_or_else(|| anyhow!("ключ не в формате DPAPI"))?;
    let key = dpapi_unprotect(raw)?;
    if key.len() != 32 {
        bail!("неожиданная длина ключа: {}", key.len());
    }
    Ok(key)
}

// ------------------------------------------------------------------ cookies

/// Расшифрованные yandex-cookie и статистика чтения.
struct Jar {
    /// (имя, значение, host_key из базы — для доменной привязки в cookie jar).
    decrypted: Vec<(String, String, String)>,
    total_rows: usize,
    schemes: std::collections::BTreeMap<String, usize>,
}

/// Метка схемы хранения значения (для диагностики, без раскрытия данных).
fn scheme_tag(plain: &str, enc: &[u8]) -> String {
    if !plain.is_empty() {
        return "plain".into();
    }
    if enc.is_empty() {
        return "empty".into();
    }
    match &enc[..enc.len().min(3)] {
        b"v10" => "v10".into(),
        b"v11" => "v11".into(),
        b"v20" => "v20".into(),
        _ => format!("raw:{:02x}{:02x}", enc[0], enc.get(1).copied().unwrap_or(0)),
    }
}

fn read_yandex_cookies(profile: &Path, key: &[u8]) -> Result<Jar> {
    let src = profile.join("Network").join("Cookies");

    // Файл заблокирован, пока клиент запущен, — копируем в temp и читаем копию.
    let tmp_dir = std::env::temp_dir();
    let stamp = std::process::id();
    let tmp = tmp_dir.join(format!("nibmym-ck-{stamp}.db"));
    copy_locked(&src, &tmp).context(
        "Не удалось прочитать файл сессии. Закройте приложение Яндекс Музыка и повторите импорт",
    )?;
    // WAL/journal, если есть, — чтобы увидеть самые свежие записи.
    for ext in ["-wal", "-journal"] {
        let s = with_suffix(&src, ext);
        if s.is_file() {
            let _ = std::fs::copy(&s, with_suffix(&tmp, ext));
        }
    }

    let result = (|| -> Result<Jar> {
        let conn = rusqlite::Connection::open_with_flags(
            &tmp,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
        )?;
        let mut stmt = conn.prepare(
            "SELECT name, value, encrypted_value, host_key FROM cookies WHERE host_key LIKE '%yandex%'",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Vec<u8>>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;

        let mut decrypted: Vec<(String, String, String)> = Vec::new();
        let mut schemes: std::collections::BTreeMap<String, usize> = Default::default();
        let mut seen = std::collections::HashSet::new();
        let mut total_rows = 0usize;
        for row in rows {
            total_rows += 1;
            let (name, plain, enc, host) = row?;
            *schemes.entry(scheme_tag(&plain, &enc)).or_default() += 1;
            // Одно (имя, домен) — одно значение; разные домены храним отдельно,
            // чтобы cookie jar отправлял каждую на свой хост.
            if !seen.insert((name.clone(), host.clone())) {
                continue;
            }
            // Старый формат — значение в открытой колонке; иначе расшифровка.
            let val = if !plain.is_empty() {
                Some(plain)
            } else {
                decrypt_value(key, &enc)
            };
            if let Some(val) = val {
                if !val.is_empty() {
                    decrypted.push((name, val, host));
                }
            }
        }
        Ok(Jar { decrypted, total_rows, schemes })
    })();

    let _ = std::fs::remove_file(&tmp);
    for ext in ["-wal", "-journal"] {
        let _ = std::fs::remove_file(with_suffix(&tmp, ext));
    }
    result
}

fn with_suffix(p: &Path, suffix: &str) -> PathBuf {
    let mut s = p.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

/// Копирует файл, открытый другим процессом с share read+write+delete.
/// `std::fs::copy` открывает источник так же, поэтому срабатывает, когда клиент
/// держит файл с разделяемым доступом; при эксклюзивной блокировке вернёт ошибку.
fn copy_locked(src: &Path, dst: &Path) -> Result<()> {
    std::fs::copy(src, dst)?;
    Ok(())
}

/// Расшифровка значения cookie Chromium. Схема «v10»/«v11»: AES-256-GCM,
/// nonce = 12 байт после префикса, далее ciphertext+tag. Иначе — старый DPAPI.
fn decrypt_value(key: &[u8], enc: &[u8]) -> Option<String> {
    if enc.len() > 15 && (&enc[..3] == b"v10" || &enc[..3] == b"v11") {
        use aes_gcm::aead::{Aead, KeyInit};
        use aes_gcm::{Aes256Gcm, Key, Nonce};
        let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
        let pt = cipher.decrypt(Nonce::from_slice(&enc[3..15]), &enc[15..]).ok()?;
        String::from_utf8(pt).ok()
    } else {
        dpapi_unprotect(enc).ok().and_then(|b| String::from_utf8(b).ok())
    }
}

// ------------------------------------------------------------------ DPAPI

fn dpapi_unprotect(data: &[u8]) -> Result<Vec<u8>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{CryptUnprotectData, CRYPT_INTEGER_BLOB};
    unsafe {
        let input = CRYPT_INTEGER_BLOB {
            cbData: data.len() as u32,
            pbData: data.as_ptr() as *mut u8,
        };
        let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
        let ok = CryptUnprotectData(
            &input,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            &mut out,
        );
        if ok == 0 {
            bail!("CryptUnprotectData не удалось (ключ принадлежит другому пользователю Windows?)");
        }
        let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        LocalFree(out.pbData as *mut core::ffi::c_void);
        Ok(v)
    }
}
