//! Дисковый кэш: список «Мне нравится» и миниатюры обложек.
//!
//! Лежит в `%LOCALAPPDATA%\nibmym` (это кэш, его можно удалить в любой момент):
//! * `liked.json` — треки избранного (название, исполнители, длительность, адрес обложки);
//!   показывается сразу при запуске, пока свежий список грузится с сервера;
//! * `covers\<md5 адреса>.img` — миниатюры как пришли с сервера (75×75, 3–5 КБ),
//!   общие для всех списков: треки одного альбома делят один файл.
//!
//! В памяти кэш не держится — только на диске; ограничение памяти обеспечивает covers.rs.

use crate::api::Track;
use crate::resume::{track_from_json, track_to_json};
use serde_json::Value;
use std::path::PathBuf;

/// Больше этого числа миниатюр на диске не храним (~4000 × 4 КБ ≈ 16 МБ).
const MAX_COVER_FILES: usize = 4000;

fn dir() -> Option<PathBuf> {
    dirs::cache_dir().map(|d| d.join("nibmym"))
}

fn covers_dir() -> Option<PathBuf> {
    dir().map(|d| d.join("covers"))
}

fn write_atomic(path: &PathBuf, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

// ------------------------------------------------------------ избранное

pub fn save_liked(tracks: &[Track]) {
    let Some(d) = dir() else { return };
    let arr: Vec<Value> = tracks.iter().map(track_to_json).collect();
    write_atomic(&d.join("liked.json"), Value::Array(arr).to_string().as_bytes());
}

pub fn load_liked() -> Option<Vec<Track>> {
    let text = std::fs::read_to_string(dir()?.join("liked.json")).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let tracks: Vec<Track> = v.as_array()?.iter().filter_map(track_from_json).collect();
    (!tracks.is_empty()).then_some(tracks)
}

/// Выход из аккаунта: избранное другого пользователя показывать нельзя.
pub fn clear_liked() {
    if let Some(d) = dir() {
        let _ = std::fs::remove_file(d.join("liked.json"));
    }
}

/// Совпадают ли списки по составу и порядку (тогда обновлять экран не нужно).
pub fn same_tracks(a: &[Track], b: &[Track]) -> bool {
    // artist_refs тоже сравниваем: в кэше от старой версии их нет, и список надо
    // перерисовать, чтобы имена артистов стали кликабельными.
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| x.id == y.id && x.title == y.title && x.artist_refs == y.artist_refs)
}

// ------------------------------------------------------------ миниатюры

fn cover_path(uri: &str, size: &str) -> Option<PathBuf> {
    let key = format!("{:x}", md5::compute(format!("{uri}|{size}")));
    covers_dir().map(|d| d.join(format!("{key}.img")))
}

pub fn read_cover(uri: &str, size: &str) -> Option<Vec<u8>> {
    std::fs::read(cover_path(uri, size)?).ok()
}

pub fn write_cover(uri: &str, size: &str, bytes: &[u8]) {
    if let Some(p) = cover_path(uri, size) {
        write_atomic(&p, bytes);
    }
}

/// Битый файл (не распаковался) — убрать, чтобы скачать заново.
pub fn drop_cover(uri: &str, size: &str) {
    if let Some(p) = cover_path(uri, size) {
        let _ = std::fs::remove_file(p);
    }
}

/// При запуске: если миниатюр накопилось слишком много — удалить самые старые.
pub fn trim_covers() {
    let Some(d) = covers_dir() else { return };
    let Ok(rd) = std::fs::read_dir(&d) else { return };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            m.is_file().then(|| (m.modified().unwrap_or(std::time::UNIX_EPOCH), e.path()))
        })
        .collect();
    if files.len() <= MAX_COVER_FILES {
        return;
    }
    files.sort_by_key(|(t, _)| *t);
    let extra = files.len() - MAX_COVER_FILES;
    for (_, p) in files.into_iter().take(extra) {
        let _ = std::fs::remove_file(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(id: &str, title: &str) -> Track {
        Track {
            id: id.into(),
            title: title.into(),
            artists: String::new(),
            artist_refs: Vec::new(),
            duration_ms: 0,
            cover_uri: None,
            available: true,
        }
    }

    #[test]
    fn same_tracks_compares_order_and_titles() {
        let a = vec![t("1", "a"), t("2", "b")];
        assert!(same_tracks(&a, &[t("1", "a"), t("2", "b")]));
        assert!(!same_tracks(&a, &[t("2", "b"), t("1", "a")]), "другой порядок");
        assert!(!same_tracks(&a, &[t("1", "a")]), "другая длина");
        assert!(!same_tracks(&a, &[t("1", "a"), t("2", "B")]), "переименован трек");
    }

    #[test]
    fn cover_path_depends_on_size() {
        assert_ne!(cover_path("x/%%", "75x75"), cover_path("x/%%", "100x100"));
    }
}
