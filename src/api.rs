//! Минимальный клиент публичного (неофициального) API api.music.yandex.net.
//! Эндпоинты и схема подписи — те же, что в открытой библиотеке yandex-music-api.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;
use std::io::Read;
use std::time::Duration;

const BASE: &str = "https://api.music.yandex.net";
/// Веб-API Яндекс Музыки: та же поверхность, но принимает cookie-сессию (как сам сайт).
const WEB_BASE: &str = "https://api.music.yandex.ru";
/// Соль подписи ссылок download-info (общеизвестна, используется открытыми клиентами).
const SIGN_SALT: &str = "XGRlBW9FXlekgbPrRHuSiA";

#[derive(Clone, Debug)]
pub struct Track {
    /// "trackId:albumId" (или просто trackId)
    pub id: String,
    pub title: String,
    /// Все исполнители через запятую (для показа и поиска).
    pub artists: String,
    /// (id, имя) каждого исполнителя — для перехода на страницу артиста.
    pub artist_refs: Vec<(u64, String)>,
    pub duration_ms: u64,
    pub cover_uri: Option<String>,
    pub available: bool,
}

#[derive(Clone, Debug)]
pub struct Playlist {
    pub owner_uid: u64,
    pub kind: u64,
    pub title: String,
    pub track_count: u64,
}

pub struct Api {
    http: reqwest::blocking::Client,
    base: &'static str,
    /// Some — режим OAuth-токена (api.music.yandex.net); None — cookie-сессия (веб-API).
    token: Option<String>,
}

impl Api {
    /// Вход по OAuth-токену (мобильный API api.music.yandex.net).
    pub fn new(token: String) -> Result<Self> {
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(60))
            .user_agent("nibmym/0.1")
            .build()?;
        Ok(Self { http, base: BASE, token: Some(token.trim().to_string()) })
    }

    /// Вход по cookie-сессии установленного клиента (веб-API api.music.yandex.ru).
    /// Ровно как сам сайт music.yandex.ru: без токена и без OAuth-подтверждения.
    pub fn with_cookies(cookies: &[(String, String, String)]) -> Result<Self> {
        use reqwest::header::{HeaderMap, HeaderValue, ORIGIN, REFERER};
        let mut headers = HeaderMap::new();
        headers.insert(ORIGIN, HeaderValue::from_static("https://music.yandex.ru"));
        headers.insert(REFERER, HeaderValue::from_static("https://music.yandex.ru/"));
        let http = reqwest::blocking::Client::builder()
            .cookie_provider(seed_jar(cookies))
            .default_headers(headers)
            .timeout(Duration::from_secs(60))
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) nibmym")
            .build()?;
        Ok(Self { http, base: WEB_BASE, token: None })
    }

    fn auth(&self, rb: reqwest::blocking::RequestBuilder) -> reqwest::blocking::RequestBuilder {
        match &self.token {
            Some(t) => rb.header("Authorization", format!("OAuth {t}")),
            None => rb, // cookie-режим: авторизует cookie jar
        }
    }

    fn req(&self, rb: reqwest::blocking::RequestBuilder) -> Result<Value> {
        let resp = self
            .auth(rb)
            .header("X-Yandex-Music-Client", "YandexMusicAndroid/24023621")
            .header("Accept-Language", "ru")
            .send()?;
        let status = resp.status();
        let v: Value = resp
            .json()
            .with_context(|| format!("HTTP {status}: ответ не JSON"))?;
        if let Some(err) = v.get("error") {
            bail!("API ({status}): {err}");
        }
        if !status.is_success() {
            bail!("HTTP {status}");
        }
        // Старые эндпоинты заворачивают ответ в {"result": …}, новые (например /pins) — нет.
        Ok(match v {
            Value::Object(mut m) if m.contains_key("result") => m.remove("result").unwrap(),
            other => other,
        })
    }

    fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        self.req(self.http.get(format!("{}{path}", self.base)).query(query))
    }

    /// Отладка: сырой ответ GET (для `--probe`).
    pub fn probe(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        self.get(path, query)
    }

    /// (uid, login)
    pub fn account(&self) -> Result<(u64, String)> {
        let r = self.get("/account/status", &[])?;
        let acc = &r["account"];
        let uid = acc["uid"]
            .as_u64()
            .ok_or_else(|| anyhow!("токен недействителен (в ответе нет uid)"))?;
        let login = acc["login"]
            .as_str()
            .or(acc["displayName"].as_str())
            .unwrap_or("")
            .to_string();
        Ok((uid, login))
    }

    /// Id лайкнутых треков ("trackId:albumId") — без метаданных, это дёшево.
    pub fn liked_ids(&self, uid: u64) -> Result<Vec<String>> {
        let r = self.get(&format!("/users/{uid}/likes/tracks"), &[])?;
        Ok(r["library"]["tracks"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| {
                let id = id_str(&t["id"])?;
                Some(match id_str(&t["albumId"]) {
                    Some(al) => format!("{id}:{al}"),
                    None => id,
                })
            })
            .collect())
    }

    pub fn liked_tracks(&self, uid: u64) -> Result<Vec<Track>> {
        let ids = self.liked_ids(uid)?;
        self.tracks_by_ids(&ids)
    }

    /// Поставить или снять лайк треку.
    pub fn set_like(&self, uid: u64, track_id: &str, like: bool) -> Result<()> {
        let action = if like { "add-multiple" } else { "remove" };
        self.req(
            self.http
                .post(format!("{}/users/{uid}/likes/tracks/{action}", self.base))
                .form(&[("track-ids", track_id)]),
        )
        .map(|_| ())
    }

    pub fn tracks_by_ids(&self, ids: &[String]) -> Result<Vec<Track>> {
        let mut out = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(200) {
            let joined = chunk.join(",");
            let r = self.req(
                self.http
                    .post(format!("{}/tracks", self.base))
                    .form(&[("track-ids", joined.as_str()), ("with-positions", "false")]),
            )?;
            out.extend(r.as_array().into_iter().flatten().filter_map(parse_track));
        }
        Ok(out)
    }

    pub fn playlists(&self, uid: u64) -> Result<Vec<Playlist>> {
        let r = self.get(&format!("/users/{uid}/playlists/list"), &[])?;
        Ok(r.as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| {
                Some(Playlist {
                    owner_uid: p["owner"]["uid"].as_u64().unwrap_or(uid),
                    kind: p["kind"].as_u64()?,
                    title: p["title"].as_str().unwrap_or("").to_string(),
                    track_count: p["trackCount"].as_u64().unwrap_or(0),
                })
            })
            .collect())
    }

    pub fn playlist_tracks(&self, pl: &Playlist) -> Result<Vec<Track>> {
        let r = self.get(&format!("/users/{}/playlists/{}", pl.owner_uid, pl.kind), &[])?;
        let mut out = Vec::new();
        let mut missing = Vec::new();
        for item in r["tracks"].as_array().into_iter().flatten() {
            match item.get("track").and_then(parse_track) {
                Some(t) => out.push(t),
                None => {
                    if let Some(id) = id_str(&item["id"]) {
                        missing.push(id)
                    }
                }
            }
        }
        if !missing.is_empty() {
            out.extend(self.tracks_by_ids(&missing)?);
        }
        Ok(out)
    }

    /// Поиск сразу по трекам, артистам и альбомам.
    pub fn search(&self, text: &str) -> Result<SearchResult> {
        let r = self.get(
            "/search",
            &[("text", text), ("type", "all"), ("page", "0"), ("nocorrect", "false")],
        )?;
        let list = |key: &str| r[key]["results"].as_array().cloned().unwrap_or_default();
        Ok(SearchResult {
            tracks: list("tracks").iter().filter_map(parse_track).collect(),
            artists: list("artists").iter().filter_map(parse_artist).collect(),
            albums: list("albums").iter().filter_map(parse_album).collect(),
        })
    }

    pub fn artist_tracks(&self, id: u64) -> Result<Vec<Track>> {
        let r = self.get(&format!("/artists/{id}/tracks"), &[("page", "0"), ("page-size", "100")])?;
        Ok(r["tracks"].as_array().into_iter().flatten().filter_map(parse_track).collect())
    }

    /// Последний релиз артиста (для карточки на его странице).
    /// `lastReleases` в brief-info уже отсортированы от новых к старым; если их нет —
    /// берём самый свежий из `albums` по дате выхода.
    pub fn artist_last_release(&self, id: u64) -> Result<Option<Entity>> {
        let r = self.get(&format!("/artists/{id}/brief-info"), &[])?;
        let latest = r["lastReleases"].as_array().and_then(|a| a.first()).or_else(|| {
            r["albums"]
                .as_array()?
                .iter()
                .max_by_key(|a| a["releaseDate"].as_str().map(str::to_string).unwrap_or_default())
        });
        Ok(latest.and_then(parse_release))
    }

    /// Страница «Для вас и Тренды»: вкладки и их полки (без содержимого).
    /// Как в официальном клиенте: `landing/skeleton/main`, внутри — блок TABS.
    pub fn landing(&self) -> Result<Vec<LandingTab>> {
        Ok(parse_landing(&self.get("/landing/skeleton/main", &[])?))
    }

    /// Содержимое одной полки по её `source.uri` из скелета.
    /// Длинная версия полки, если есть; не вышло или пусто — обычная.
    pub fn landing_shelf(&self, r: &ShelfRef) -> Result<Shelf> {
        if let Some(more) = &r.more_uri {
            if let Ok(v) = self.get(more, &[]) {
                let sh = parse_shelf(&v, r.as_tracks);
                if !sh.is_empty() {
                    return Ok(sh);
                }
            }
        }
        Ok(parse_shelf(&self.get(&r.uri, &[])?, r.as_tracks))
    }

    pub fn album_tracks(&self, id: u64) -> Result<Vec<Track>> {
        let r = self.get(&format!("/albums/{id}/with-tracks"), &[])?;
        // volumes — диски альбома, каждый со своим списком треков.
        Ok(r["volumes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_array())
            .flatten()
            .filter_map(parse_track)
            .collect())
    }

    /// Закреплённое в боковой панели (как в официальном клиенте, не больше 30).
    pub fn pins(&self) -> Result<Vec<Pin>> {
        let r = self.get("/pins", &[])?;
        Ok(r["pins"].as_array().into_iter().flatten().filter_map(parse_pin).collect())
    }

    /// Закрепить или открепить.
    pub fn set_pin(&self, kind: &PinKind, pin: bool) -> Result<()> {
        let (path, body) = match kind {
            PinKind::Playlist { uid, kind } => ("pin/playlist", serde_json::json!({ "uid": uid, "kind": kind })),
            PinKind::Album(id) => ("pin/album", serde_json::json!({ "id": id })),
            PinKind::Artist(id) => ("pin/artist", serde_json::json!({ "id": id })),
        };
        let url = format!("{}/{path}", self.base);
        let rb = if pin { self.http.put(url) } else { self.http.delete(url) };
        self.req(rb.json(&body)).map(|_| ())
    }

    /// Очередная порция «Моей волны». `after` — id последнего трека в очереди,
    /// чтобы сервер продолжил последовательность, а не начал заново.
    pub fn wave_tracks(&self, after: Option<&str>) -> Result<WaveBatch> {
        let mut q = vec![("settings2", "true")];
        let after_id = after.map(|a| a.split(':').next().unwrap_or(a).to_string());
        if let Some(a) = after_id.as_deref() {
            q.push(("queue", a));
        }
        let r = self.get(&format!("/rotor/station/{WAVE_STATION}/tracks"), &q)?;
        let tracks: Vec<Track> = r["sequence"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| parse_track(&item["track"]))
            .collect();
        if tracks.is_empty() {
            bail!("волна вернула пустую порцию");
        }
        Ok(WaveBatch { batch_id: r["batchId"].as_str().unwrap_or("").to_string(), tracks })
    }

    /// Обратная связь волне (radioStarted / trackStarted / trackFinished / skip).
    /// Без неё рекомендации не учитывают, что вы слушали и что пропускали.
    pub fn wave_feedback(
        &self,
        kind: &str,
        batch_id: &str,
        track_id: Option<&str>,
        played_secs: Option<f32>,
    ) -> Result<()> {
        let mut body = serde_json::json!({
            "type": kind,
            "timestamp": iso_now(),
            "from": "desktop_win-radio-user-onyourwave",
        });
        if let Some(t) = track_id {
            body["trackId"] = t.into();
        }
        if let Some(p) = played_secs {
            body["totalPlayedSeconds"] = p.into();
        }
        let mut rb = self.http.post(format!("{}/rotor/station/{WAVE_STATION}/feedback", self.base));
        if !batch_id.is_empty() {
            rb = rb.query(&[("batch-id", batch_id)]);
        }
        self.req(rb.json(&body)).map(|_| ())
    }

    /// Прямая ссылка на MP3 максимального битрейта.
    pub fn stream_url(&self, track_id: &str) -> Result<String> {
        let id = track_id.split(':').next().unwrap_or(track_id);
        let r = self.get(&format!("/tracks/{id}/download-info"), &[])?;
        let best = r
            .as_array()
            .into_iter()
            .flatten()
            .filter(|d| d["codec"].as_str() == Some("mp3"))
            .max_by_key(|d| d["bitrateInKbps"].as_u64().unwrap_or(0))
            .ok_or_else(|| anyhow!("для трека нет MP3-потока"))?;
        let info_url = best["downloadInfoUrl"]
            .as_str()
            .ok_or_else(|| anyhow!("нет downloadInfoUrl"))?;
        let xml = self
            .auth(self.http.get(info_url)) // токен в token-режиме; cookie jar в cookie-режиме
            .send()?
            .error_for_status()?
            .text()?;
        let host = xml_tag(&xml, "host")?;
        let path = xml_tag(&xml, "path")?;
        let ts = xml_tag(&xml, "ts")?;
        let s = xml_tag(&xml, "s")?;
        let sign = format!(
            "{:x}",
            md5::compute(format!("{SIGN_SALT}{}{s}", path.trim_start_matches('/')))
        );
        Ok(format!("https://{host}/get-mp3/{sign}/{ts}{path}"))
    }

    /// Скачивает ресурс целиком, но не больше `limit` байт.
    /// `cancelled` проверяется между блоками: устаревшая загрузка бросается сразу,
    /// а не держит память до конца файла.
    pub fn download(&self, url: &str, limit: usize, cancelled: &dyn Fn() -> bool) -> Result<Vec<u8>> {
        let mut resp = self.http.get(url).send()?.error_for_status()?;
        let hint = resp.content_length().unwrap_or(0).min(limit as u64) as usize;
        let mut buf = Vec::with_capacity(hint);
        let mut block = vec![0u8; 64 * 1024];
        loop {
            if cancelled() {
                bail!("загрузка отменена");
            }
            let n = resp.read(&mut block)?;
            if n == 0 {
                break;
            }
            if buf.len() + n > limit {
                bail!("файл больше лимита {} МБ", limit >> 20);
            }
            buf.extend_from_slice(&block[..n]);
        }
        buf.shrink_to_fit();
        Ok(buf)
    }
}

pub const WAVE_STATION: &str = "user:onyourwave";

/// Готовит cookie jar reqwest, посеянный сессией установленного клиента: jar сам шлёт
/// каждую cookie только на её домен/путь — как браузер.
fn seed_jar(cookies: &[(String, String, String)]) -> std::sync::Arc<reqwest::cookie::Jar> {
    let jar = std::sync::Arc::new(reqwest::cookie::Jar::default());
    for (name, value, host) in cookies {
        let domain = host.trim_start_matches('.');
        if let Ok(seed_url) = reqwest::Url::parse(&format!("https://{domain}/")) {
            jar.add_cookie_str(&format!("{name}={value}; Domain=.{domain}; Path=/"), &seed_url);
        }
    }
    jar
}

/// Достаёт OAuth-токен из того, что вставил пользователь: это может быть целый адрес
/// из адресной строки браузера (с `#access_token=...`) или сам токен.
pub fn extract_token(input: &str) -> Option<String> {
    let s = input.trim().trim_matches(|c| c == '"' || c == '\'' || c == '«' || c == '»');
    if s.is_empty() {
        return None;
    }
    // Ищем access_token= в query или fragment.
    if let Some(p) = s.find("access_token=") {
        let rest = &s[p + "access_token=".len()..];
        let tok = &rest[..rest.find(['&', '#', ' ']).unwrap_or(rest.len())];
        let tok = tok.trim();
        if !tok.is_empty() {
            return Some(tok.to_string());
        }
    }
    // Иначе считаем, что это сам токен — но не случайный адрес без токена.
    if s.contains("://") || s.contains(' ') {
        return None;
    }
    Some(s.to_string())
}

pub struct WaveBatch {
    pub batch_id: String,
    pub tracks: Vec<Track>,
}

#[cfg(test)]
mod tests {
    use super::extract_token;

    #[test]
    fn from_redirect_url() {
        let url = "https://music.yandex.ru/?#access_token=y0_AgAAABC123&token_type=bearer&expires_in=31536000";
        assert_eq!(extract_token(url).as_deref(), Some("y0_AgAAABC123"));
    }
    #[test]
    fn query_form_and_trailing_space() {
        assert_eq!(extract_token("foo?access_token=abc123&state=x").as_deref(), Some("abc123"));
        assert_eq!(extract_token("  y0_PlainToken \n").as_deref(), Some("y0_PlainToken"));
    }
    #[test]
    fn rejects_url_without_token() {
        assert_eq!(extract_token("https://music.yandex.ru/home"), None);
        assert_eq!(extract_token("  "), None);
    }
    #[test]
    fn strips_quotes() {
        assert_eq!(extract_token("\"y0_quoted\"").as_deref(), Some("y0_quoted"));
    }

    #[test]
    fn ru_date_formats() {
        use super::ru_date;
        assert_eq!(ru_date("2026-11-27T00:00:00+03:00").as_deref(), Some("27 ноября 2026"));
        assert_eq!(ru_date("2010-01-05").as_deref(), Some("5 января 2010"));
        assert_eq!(ru_date("2010-13-05"), None);
        assert_eq!(ru_date("bad"), None);
    }

    #[test]
    fn parse_track_keeps_artist_ids() {
        let v = serde_json::json!({
            "id": 1, "title": "t", "durationMs": 1000,
            "artists": [{ "id": 41191, "name": "Баста" }, { "id": 7, "name": "Гуф" }],
            "albums": [{ "id": 5 }]
        });
        let t = super::parse_track(&v).unwrap();
        assert_eq!(t.artists, "Баста, Гуф");
        assert_eq!(t.artist_refs, vec![(41191, "Баста".to_string()), (7, "Гуф".to_string())]);
    }

    #[test]
    fn landing_skeleton_tabs_and_skipped_blocks() {
        let v = serde_json::json!({ "blocks": [{ "type": "TABS", "data": { "tabs": [
            { "title": "Для вас", "blocks": [
                { "type": "WAVES", "data": { "title": "Больше открытий", "source": { "uri": "/landing-blocks/waves" } } },
                { "type": "NEW_RELEASES", "data": { "title": "Новые релизы", "source": { "uri": "/landing-blocks/new-releases" } } },
                { "type": "DYNAMIC_BANNER", "data": { "anchorId": "x" } }
            ]},
            { "title": "Тренды", "blocks": [
                { "type": "CHART_TRACKS", "data": { "title": "Чарт", "source": { "uri": "/landing/block/chart" } } }
            ]},
            { "title": "Пусто", "blocks": [{ "type": "CLIPS", "data": { "title": "Клипы", "source": { "uri": "/c" } } }] }
        ]}}]});
        let tabs = super::parse_landing(&v);
        assert_eq!(tabs.len(), 2, "вкладка без поддерживаемых полок не показывается");
        assert_eq!(tabs[0].title, "Для вас");
        assert_eq!(
            tabs[0].shelves,
            vec![super::ShelfRef {
                title: "Новые релизы".into(),
                description: String::new(),
                uri: "/landing-blocks/new-releases".into(),
                more_uri: Some("/landing-blocks/new-releases?count=30".into()),
                as_tracks: false,
            }]
        );
        assert_eq!(tabs[1].shelves[0].uri, "/landing/block/chart");
        assert!(tabs[1].shelves[0].as_tracks, "чарт — списком треков");
    }

    #[test]
    fn landing_shelf_shapes() {
        use super::PinKind;
        let items = serde_json::json!({ "items": [
            { "type": "liked_playlist_item", "data": { "playlist": { "uid": 1, "kind": 2, "title": "П", "cover": { "uri": "a/%%" } } } },
            { "type": "album_item", "data": { "album": { "id": 3, "title": "А", "cover": { "uri": "b/%%" } }, "artists": [{ "name": "X" }] } },
            { "type": "artist_item", "data": { "artist": { "id": 4, "name": "Ар", "cover": { "uri": "c/%%" } } } },
            { "type": "clip_item", "data": { "artists": [] } }
        ]});
        let e = super::parse_shelf(&items, false).cards;
        let kinds: Vec<_> = e.iter().map(|x| x.kind.clone()).collect();
        assert_eq!(kinds, vec![PinKind::Playlist { uid: 1, kind: 2 }, PinKind::Album(3), PinKind::Artist(4)]);
        assert_eq!(e[1].subtitle, "X");

        let rel = serde_json::json!({ "newReleases": [{ "album": { "id": 5, "title": "Р" }, "artists": [{ "name": "Y" }, { "name": "Z" }] }] });
        assert_eq!(super::parse_shelf(&rel, false).cards[0].subtitle, "Y, Z");

        let single = serde_json::json!({ "cover": { "uri": "https://x/img" }, "playlist": { "uid": 6, "kind": 7, "title": "Премьера", "cover": { "uri": "d/%%" } }, "tracks": [] });
        assert_eq!(super::parse_shelf(&single, false).cards[0].cover_uri.as_deref(), Some("d/%%"));
        // «Премьера» без треков — остаётся карточкой плейлиста.
        assert_eq!(super::parse_shelf(&single, true).cards.len(), 1);

        let premiere = serde_json::json!({
            "playlist": { "uid": 6, "kind": 7, "title": "Премьера" },
            "tracks": [
                { "id": 1, "title": "a", "durationMs": 1000, "albums": [{ "id": 9 }], "artists": [{ "id": 2, "name": "X" }] },
                { "id": 3, "title": "b", "durationMs": 1000, "albums": [{ "id": 9 }] }
            ]
        });
        let p = super::parse_shelf(&premiere, true);
        assert!(p.cards.is_empty());
        assert_eq!(p.tracks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["1:9", "3:9"]);
        assert_eq!(p.playlist.map(|e| e.kind), Some(PinKind::Playlist { uid: 6, kind: 7 }));

        let chart = serde_json::json!({ "chart": { "kind": 1076, "title": "Чарт", "owner": { "uid": 414787002 }, "ogImage": "e/%%",
            "tracks": [{ "id": "5", "chart": { "position": 1 }, "track": { "id": 5, "title": "t", "durationMs": 1, "albums": [{ "id": 8 }] } }] } });
        let ct = super::parse_shelf(&chart, true);
        assert_eq!(ct.tracks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["5:8"]);
        assert_eq!(ct.playlist.map(|e| e.kind), Some(PinKind::Playlist { uid: 414787002, kind: 1076 }));
        let c = super::parse_shelf(&chart, false).cards;
        assert_eq!(c[0].kind, PinKind::Playlist { uid: 414787002, kind: 1076 });
        assert_eq!(c[0].cover_uri.as_deref(), Some("e/%%"));
    }

    #[test]
    fn longer_shelf_addresses() {
        use super::more_uri;
        assert_eq!(more_uri("NEW_RELEASES", "x", "/landing-blocks/new-releases").as_deref(), Some("/landing-blocks/new-releases?count=30"));
        assert_eq!(
            more_uri("EDITORIAL_COMPILATION", "foreign", "/landing/block/editorial/compilation/foreign").as_deref(),
            Some("/landing/block/foreign/entities?page=0&pageSize=30")
        );
        assert_eq!(more_uri("RECOMMENDED_PLAYLISTS", "r", "/landing/block/recommended-playlists"), None);
    }

    #[test]
    fn cover_url_accepts_scheme() {
        assert_eq!(super::cover_url("a/%%", "200x200"), "https://a/200x200");
        assert_eq!(super::cover_url("https://a/%%", "200x200"), "https://a/200x200");
    }

    #[test]
    fn release_subtitle_has_type_and_date() {
        let a = serde_json::json!({ "id": 9, "title": "Мама", "type": "single", "releaseDate": "2026-11-19T00:00:00+03:00" });
        let e = super::parse_release(&a).unwrap();
        assert_eq!(e.subtitle, "Сингл · 19 ноября 2026");
    }
}

/// Текущее время UTC в ISO-8601 без внешних зависимостей.
fn iso_now() -> String {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = d.as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // civil_from_days (Howard Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem / 60 % 60,
        rem % 60,
        d.subsec_millis()
    )
}

pub fn cover_url(uri: &str, size: &str) -> String {
    // Обычно адрес без схемы, но в блоках лендинга встречается и с https://.
    let uri = uri.strip_prefix("https://").unwrap_or(uri);
    format!("https://{}", uri.replace("%%", size))
}

fn id_str(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn xml_tag(x: &str, tag: &str) -> Result<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let a = x.find(&open).ok_or_else(|| anyhow!("в download-info нет <{tag}>"))? + open.len();
    let b = x[a..].find(&close).ok_or_else(|| anyhow!("в download-info нет </{tag}>"))? + a;
    Ok(x[a..b].trim().to_string())
}

/// Что можно закрепить в боковой панели.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PinKind {
    Playlist { uid: u64, kind: u64 },
    Album(u64),
    Artist(u64),
}

#[derive(Clone, Debug)]
pub struct Pin {
    pub kind: PinKind,
    pub title: String,
    pub cover_uri: Option<String>,
}

/// Артист или альбом в результатах поиска.
#[derive(Clone, Debug)]
pub struct Entity {
    pub kind: PinKind,
    pub title: String,
    pub subtitle: String,
    pub cover_uri: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct SearchResult {
    pub tracks: Vec<Track>,
    pub artists: Vec<Entity>,
    pub albums: Vec<Entity>,
}

fn parse_pin(p: &Value) -> Option<Pin> {
    let d = &p["data"];
    let cover_uri = d["cover"]["uri"].as_str().or(d["coverUri"].as_str()).map(str::to_string);
    let (kind, title) = match p["type"].as_str()? {
        "playlist_item" => (
            PinKind::Playlist { uid: d["uid"].as_u64()?, kind: d["kind"].as_u64()? },
            d["title"].as_str()?,
        ),
        "album_item" => (PinKind::Album(d["id"].as_u64()?), d["title"].as_str()?),
        "artist_item" => (PinKind::Artist(d["id"].as_u64()?), d["name"].as_str()?),
        _ => return None, // волны и прочее пока не показываем
    };
    Some(Pin { kind, title: title.to_string(), cover_uri })
}

fn parse_artist(a: &Value) -> Option<Entity> {
    let genres = a["genres"]
        .as_array()
        .map(|g| g.iter().filter_map(|x| x.as_str()).take(2).collect::<Vec<_>>().join(", "))
        .unwrap_or_default();
    Some(Entity {
        kind: PinKind::Artist(a["id"].as_u64()?),
        title: a["name"].as_str()?.to_string(),
        subtitle: if genres.is_empty() { "Артист".into() } else { format!("Артист · {genres}") },
        cover_uri: a["cover"]["uri"].as_str().map(str::to_string),
    })
}

fn parse_album(a: &Value) -> Option<Entity> {
    let artists = a["artists"]
        .as_array()
        .map(|x| x.iter().filter_map(|y| y["name"].as_str()).collect::<Vec<_>>().join(", "))
        .unwrap_or_default();
    let year = a["year"].as_u64().map(|y| format!(" · {y}")).unwrap_or_default();
    let what = match a["type"].as_str() {
        Some("single") => "Сингл",
        Some("compilation") => "Сборник",
        _ => "Альбом",
    };
    Some(Entity {
        kind: PinKind::Album(a["id"].as_u64()?),
        title: a["title"].as_str()?.to_string(),
        subtitle: format!("{what} · {artists}{year}"),
        cover_uri: a["coverUri"].as_str().map(str::to_string),
    })
}

// ------------------------------------------------------------ «Для вас и Тренды»

/// Вкладка страницы («Для вас», «Тренды») и её полки.
#[derive(Clone, Debug)]
pub struct LandingTab {
    pub title: String,
    pub shelves: Vec<ShelfRef>,
}

/// Полка в скелете: заголовок и адрес, по которому грузится содержимое.
#[derive(Clone, Debug, PartialEq)]
pub struct ShelfRef {
    pub title: String,
    /// Подзаголовок блока («Лучшие новые треки для вас»), может быть пустым.
    pub description: String,
    pub uri: String,
    /// Тот же блок, но длиннее (до SHELF_MAX элементов): сервер по умолчанию отдаёт 8,
    /// и на широком окне полка не заполняется. None — у блока такого адреса нет.
    pub more_uri: Option<String>,
    /// Показывать треками, а не карточками («Премьера», «Топ-100», «Чарт»).
    pub as_tracks: bool,
}

/// Содержимое полки: карточки или (для «Премьеры») треки и плейлист, из которого они.
#[derive(Clone, Debug, Default)]
pub struct Shelf {
    pub cards: Vec<Entity>,
    pub tracks: Vec<Track>,
    pub playlist: Option<Entity>,
}

impl Shelf {
    pub fn is_empty(&self) -> bool {
        self.cards.is_empty() && self.tracks.is_empty()
    }
}

/// Блоки, которые официальный клиент показывает списком треков прямо на странице.
const TRACK_BLOCKS: &[&str] = &["SMART_OPEN_PLAYLIST", "OPEN_PLAYLIST", "CHART_TRACKS"];

/// Сколько элементов просить у полки, которая умеет отдать больше.
const SHELF_MAX: u32 = 30;

/// Длинная версия блока. Так делает официальный клиент: `landing-blocks/*` принимают
/// `count`, а у редакционных подборок есть `landing/block/{id}/entities` (то, что он
/// открывает по «Смотреть все»). Остальные отдают сколько отдают.
fn more_uri(kind: &str, id: &str, uri: &str) -> Option<String> {
    if uri.starts_with("/landing-blocks/") && !uri.contains('?') {
        return Some(format!("{uri}?count={SHELF_MAX}"));
    }
    if kind.starts_with("EDITORIAL_") && !id.is_empty() {
        return Some(format!("/landing/block/{id}/entities?page=0&pageSize={SHELF_MAX}"));
    }
    None
}

/// Блоки, в которых нет альбомов, плейлистов или артистов (клипы, концерты, донаты,
/// станции волны) — их не запрашиваем вовсе.
const SKIP_BLOCKS: &[&str] = &[
    "LIKES_AND_HISTORY",
    "WAVES",
    "IN_STYLE",
    "DYNAMIC_BANNER",
    "CONCERTS_PERSONAL",
    "CONCERTS_TOP",
    "DONATIONS",
    "CLIPS",
    "EDITORIAL_CLIPS",
    "NEUROMUSIC",
    "MIXES",
    "SPECIAL",
];

fn parse_landing(r: &Value) -> Vec<LandingTab> {
    let shelves = |blocks: &Value| -> Vec<ShelfRef> {
        blocks
            .as_array()
            .into_iter()
            .flatten()
            .filter(|b| !SKIP_BLOCKS.contains(&b["type"].as_str().unwrap_or("")))
            .filter_map(|b| {
                let d = &b["data"];
                let kind = b["type"].as_str().unwrap_or("");
                let uri = d["source"]["uri"].as_str()?.to_string();
                let as_tracks = TRACK_BLOCKS.contains(&kind);
                Some(ShelfRef {
                    title: d["title"].as_str()?.to_string(),
                    description: d["description"].as_str().unwrap_or("").to_string(),
                    more_uri: if as_tracks { None } else { more_uri(kind, b["id"].as_str().unwrap_or(""), &uri) },
                    uri,
                    as_tracks,
                })
            })
            .collect()
    };
    let mut tabs = Vec::new();
    for b in r["blocks"].as_array().into_iter().flatten() {
        if b["type"] == "TABS" {
            for t in b["data"]["tabs"].as_array().into_iter().flatten() {
                let title = t["title"].as_str().unwrap_or("").to_string();
                tabs.push(LandingTab { title, shelves: shelves(&t["blocks"]) });
            }
        }
    }
    if tabs.is_empty() {
        // Скелет без вкладок — одна безымянная вкладка из всех блоков.
        tabs.push(LandingTab { title: String::new(), shelves: shelves(&r["blocks"]) });
    }
    tabs.retain(|t| !t.shelves.is_empty());
    tabs
}

/// Карточки полки. Ответы блоков разные, но сводятся к нескольким формам:
/// `items[].data.{playlist|album|artist}`, `newReleases[].album`,
/// одиночный `playlist` («Премьера», «Топ-100») и `chart`.
fn parse_shelf(r: &Value, as_tracks: bool) -> Shelf {
    let cards = parse_cards(r);
    if as_tracks {
        // «Премьера», «Топ-100»: tracks[] — сами треки; «Чарт»: chart.tracks[].track.
        let tracks: Vec<Track> = r["tracks"]
            .as_array()
            .or(r["chart"]["tracks"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|v| parse_track(if v["track"].is_object() { &v["track"] } else { v }))
            .collect();
        if !tracks.is_empty() {
            return Shelf { cards: Vec::new(), tracks, playlist: cards.into_iter().next() };
        }
    }
    Shelf { cards, ..Shelf::default() }
}

fn parse_cards(r: &Value) -> Vec<Entity> {
    let mut out: Vec<Entity> = Vec::new();
    for it in r["items"].as_array().into_iter().flatten() {
        out.extend(landing_entity(&it["data"]));
    }
    for d in r["newReleases"].as_array().into_iter().flatten() {
        out.extend(landing_entity(d));
    }
    if r["playlist"].is_object() {
        out.extend(landing_entity(r));
    }
    let c = &r["chart"];
    if let (Some(uid), Some(kind)) = (c["owner"]["uid"].as_u64(), c["kind"].as_u64()) {
        out.push(Entity {
            kind: PinKind::Playlist { uid, kind },
            title: c["title"].as_str().unwrap_or("Чарт").to_string(),
            subtitle: "Плейлист".into(),
            cover_uri: c["cover"]["uri"].as_str().or(c["ogImage"].as_str()).map(str::to_string),
        });
    }
    out
}

/// `d` — объект с полем playlist/album/artist (и, для альбома, artists рядом).
fn landing_entity(d: &Value) -> Option<Entity> {
    let cover = |v: &Value| v["cover"]["uri"].as_str().map(str::to_string);
    let p = &d["playlist"];
    if p.is_object() {
        return Some(Entity {
            kind: PinKind::Playlist { uid: p["uid"].as_u64()?, kind: p["kind"].as_u64()? },
            title: p["title"].as_str()?.to_string(),
            subtitle: d["description"].as_str().unwrap_or("Плейлист").to_string(),
            cover_uri: cover(p),
        });
    }
    let a = &d["album"];
    if a.is_object() {
        let names = d["artists"]
            .as_array()
            .or(a["artists"].as_array())
            .map(|x| x.iter().filter_map(|y| y["name"].as_str()).collect::<Vec<_>>().join(", "))
            .unwrap_or_default();
        return Some(Entity {
            kind: PinKind::Album(a["id"].as_u64()?),
            title: a["title"].as_str()?.to_string(),
            subtitle: if names.is_empty() { "Альбом".into() } else { names },
            cover_uri: cover(a).or_else(|| a["coverUri"].as_str().map(str::to_string)),
        });
    }
    let ar = &d["artist"];
    if ar.is_object() {
        return Some(Entity {
            kind: PinKind::Artist(ar["id"].as_u64()?),
            title: ar["name"].as_str()?.to_string(),
            subtitle: "Артист".into(),
            cover_uri: cover(ar),
        });
    }
    None
}

/// Релиз для карточки: подпись — тип и дата выхода («Сингл · 27 ноября 2026»).
fn parse_release(a: &Value) -> Option<Entity> {
    let mut e = parse_album(a)?;
    let what = match a["type"].as_str() {
        Some("single") => "Сингл",
        Some("compilation") => "Сборник",
        _ => "Альбом",
    };
    let when = a["releaseDate"]
        .as_str()
        .and_then(ru_date)
        .or_else(|| a["year"].as_u64().map(|y| y.to_string()));
    e.subtitle = match when {
        Some(w) => format!("{what} · {w}"),
        None => what.to_string(),
    };
    Some(e)
}

/// "2026-11-27T00:00:00+03:00" → "27 ноября 2026".
pub fn ru_date(s: &str) -> Option<String> {
    const MONTHS: [&str; 12] = [
        "января", "февраля", "марта", "апреля", "мая", "июня", "июля", "августа", "сентября", "октября",
        "ноября", "декабря",
    ];
    let y: u32 = s.get(0..4)?.parse().ok()?;
    let m: usize = s.get(5..7)?.parse().ok()?;
    let d: u32 = s.get(8..10)?.parse().ok()?;
    Some(format!("{d} {} {y}", MONTHS.get(m.checked_sub(1)?)?))
}

fn parse_track(v: &Value) -> Option<Track> {
    let id = id_str(&v["id"])?;
    let album = &v["albums"][0];
    let base_title = v["title"].as_str().unwrap_or("");
    let title = match v["version"].as_str() {
        Some(ver) if !ver.is_empty() => format!("{base_title} ({ver})"),
        _ => base_title.to_string(),
    };
    let artists = v["artists"]
        .as_array()
        .map(|a| a.iter().filter_map(|x| x["name"].as_str()).collect::<Vec<_>>().join(", "))
        .unwrap_or_default();
    let artist_refs = v["artists"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| Some((x["id"].as_u64()?, x["name"].as_str()?.to_string())))
                .collect()
        })
        .unwrap_or_default();
    Some(Track {
        id: match id_str(&album["id"]) {
            Some(al) => format!("{id}:{al}"),
            None => id,
        },
        title,
        artists,
        artist_refs,
        duration_ms: v["durationMs"].as_u64().unwrap_or(0),
        cover_uri: v["coverUri"]
            .as_str()
            .or(album["coverUri"].as_str())
            .map(str::to_string),
        available: v["available"].as_bool().unwrap_or(true),
    })
}
