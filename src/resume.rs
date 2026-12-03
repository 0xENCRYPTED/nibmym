//! Состояние прошлого запуска: громкость, очередь, текущий трек и позиция.
//!
//! Два файла в %APPDATA%\nibmym:
//! * `queue.json`  — очередь (пишется, только когда она изменилась);
//! * `resume.json` — громкость, индекс трека и позиция (маленький, пишется часто).
//! Запись атомарная: сначала во временный файл, потом переименование.

use crate::api::Track;
use serde_json::{json, Value};
use std::path::PathBuf;

/// Очень длинную очередь не храним целиком — хватит окрестности текущего трека.
const MAX_SAVED: usize = 3000;

#[derive(Clone, Debug, PartialEq)]
pub struct Resume {
    pub volume: f32,
    pub current: Option<usize>,
    pub position: f32,
}

impl Default for Resume {
    fn default() -> Self {
        Self { volume: 0.8, current: None, position: 0.0 }
    }
}

fn dir() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("nibmym"))
}

fn write_atomic(name: &str, text: &str) {
    let Some(d) = dir() else { return };
    let _ = std::fs::create_dir_all(&d);
    let tmp = d.join(format!("{name}.tmp"));
    if std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(&tmp, d.join(name));
    }
}

fn read(name: &str) -> Option<String> {
    std::fs::read_to_string(dir()?.join(name)).ok()
}

/// Сохраняет очередь. Если она длиннее `MAX_SAVED`, обрезает вокруг текущего трека
/// и возвращает индекс текущего трека в обрезанной очереди.
pub fn save_queue(queue: &[Track], current: Option<usize>) -> Option<usize> {
    let (start, end) = window(queue.len(), current);
    let arr: Vec<Value> = queue[start..end].iter().map(track_to_json).collect();
    write_atomic("queue.json", &Value::Array(arr).to_string());
    current.map(|c| c - start)
}

fn window(len: usize, current: Option<usize>) -> (usize, usize) {
    if len <= MAX_SAVED {
        return (0, len);
    }
    let c = current.unwrap_or(0).min(len - 1);
    let start = c.saturating_sub(MAX_SAVED / 2).min(len - MAX_SAVED);
    (start, start + MAX_SAVED)
}

pub fn load_queue() -> Vec<Track> {
    read("queue.json")
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_array().map(|a| a.iter().filter_map(track_from_json).collect()))
        .unwrap_or_default()
}

pub fn save_resume(r: &Resume) {
    let v = json!({ "volume": r.volume, "current": r.current, "position": r.position });
    write_atomic("resume.json", &v.to_string());
}

pub fn load_resume() -> Resume {
    let Some(v) = read("resume.json").and_then(|t| serde_json::from_str::<Value>(&t).ok()) else {
        return Resume::default();
    };
    Resume {
        volume: v["volume"].as_f64().map(|x| x as f32).unwrap_or(0.8).clamp(0.0, 1.0),
        current: v["current"].as_u64().map(|x| x as usize),
        position: v["position"].as_f64().map(|x| x as f32).unwrap_or(0.0).max(0.0),
    }
}

/// Выход из аккаунта: очередь и трек чужому аккаунту не нужны (громкость оставляем).
pub fn clear_playback() {
    if let Some(d) = dir() {
        let _ = std::fs::remove_file(d.join("queue.json"));
    }
    let r = load_resume();
    save_resume(&Resume { volume: r.volume, ..Resume::default() });
}

pub(crate) fn track_to_json(t: &Track) -> Value {
    json!({
        "id": t.id,
        "title": t.title,
        "artists": t.artists,
        "artistRefs": t.artist_refs.iter().map(|(id, name)| json!([id, name])).collect::<Vec<_>>(),
        "dur": t.duration_ms,
        "cover": t.cover_uri,
        "available": t.available,
    })
}

pub(crate) fn track_from_json(v: &Value) -> Option<Track> {
    // В файлах от старых версий artistRefs нет — тогда имена просто не кликабельны,
    // пока список не обновится с сервера.
    let artist_refs = v["artistRefs"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|r| Some((r[0].as_u64()?, r[1].as_str()?.to_string())))
                .collect()
        })
        .unwrap_or_default();
    Some(Track {
        id: v["id"].as_str()?.to_string(),
        title: v["title"].as_str().unwrap_or("").to_string(),
        artists: v["artists"].as_str().unwrap_or("").to_string(),
        artist_refs,
        duration_ms: v["dur"].as_u64().unwrap_or(0),
        cover_uri: v["cover"].as_str().map(str::to_string),
        available: v["available"].as_bool().unwrap_or(true),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(id: &str) -> Track {
        Track {
            id: id.into(),
            title: format!("T{id}"),
            artists: "A, B".into(),
            artist_refs: vec![(7, "A".into()), (8, "B".into())],
            duration_ms: 123_000,
            cover_uri: Some("avatars/%%".into()),
            available: true,
        }
    }

    #[test]
    fn track_json_roundtrip() {
        let a = t("42:7");
        let b = track_from_json(&track_to_json(&a)).unwrap();
        assert_eq!(
            (a.id, a.title, a.artists, a.artist_refs, a.duration_ms, a.cover_uri),
            (b.id, b.title, b.artists, b.artist_refs, b.duration_ms, b.cover_uri)
        );
    }

    #[test]
    fn old_json_without_artist_refs_still_loads() {
        let v = json!({ "id": "1:2", "title": "x", "artists": "A", "dur": 1000 });
        let t = track_from_json(&v).unwrap();
        assert!(t.artist_refs.is_empty());
        assert_eq!(t.artists, "A");
    }

    #[test]
    fn short_queue_saved_whole() {
        assert_eq!(window(10, Some(3)), (0, 10));
    }

    #[test]
    fn long_queue_window_keeps_current() {
        let len = MAX_SAVED * 2;
        for cur in [0, 10, MAX_SAVED, len - 1] {
            let (s, e) = window(len, Some(cur));
            assert_eq!(e - s, MAX_SAVED);
            assert!(s <= cur && cur < e, "текущий {cur} вне окна {s}..{e}");
        }
    }
}
