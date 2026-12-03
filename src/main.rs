#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod api;
mod cache;
mod covers;
mod debuglog;
mod import;
mod media;
mod order;
mod player;
mod resume;

use order::Repeat;

use api::{Api, Track};
use slint::{ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel, Weak};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{mpsc::Sender, Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

slint::include_modules!();

/// Жёсткий потолок на один трек в памяти (берём MP3 320, FLAC не нужен).
const MAX_TRACK_BYTES: usize = 64 << 20;
const MAX_COVER_BYTES: usize = 4 << 20;
/// Когда до конца очереди волны остаётся столько треков — подгружаем следующую порцию.
const WAVE_PREFETCH_AHEAD: usize = 3;
/// Сколько уже сыгранных треков волны держать в истории (очередь не растёт бесконечно).
const WAVE_HISTORY_KEEP: usize = 50;
const WAVE_HISTORY_TRIM_AT: usize = 150;

const NAV_LIKED: i32 = -1;
const NAV_SEARCH: i32 = -2;
const NAV_WAVE: i32 = -3;
const NAV_LANDING: i32 = -4;
/// Открыто из поиска — ни один пункт боковой панели не подсвечен.
const NAV_NONE: i32 = -5;
/// Закрепы подсвечиваются как NAV_PIN_BASE + индекс.
const NAV_PIN_BASE: i32 = 1000;
const MAX_PINS: usize = 30;

#[derive(Default)]
struct State {
    api: Option<Arc<Api>>,
    uid: u64,
    playlists: Vec<api::Playlist>,
    /// Список, который сейчас показан.
    view: Vec<Track>,
    /// Показан ли сейчас список волны (тогда view == queue).
    view_is_wave: bool,
    /// Очередь воспроизведения (снимок view на момент запуска).
    queue: Vec<Track>,
    current: Option<usize>,
    /// Поколение воспроизведения: всё, что пришло от устаревшего трека, отбрасывается.
    gen: u64,
    /// Поколение списка: ответ на устаревший запрос списка отбрасывается.
    view_gen: u64,
    playing: bool,
    last_pos: f32,

    // --- Моя волна ---
    /// Some(batch_id) — очередь сейчас является волной.
    wave_batch: Option<String>,
    wave_fetching: bool,
    /// Очередь кончилась раньше, чем пришла новая порция: доиграть, когда придёт.
    wave_resume: bool,
    /// Для текущего трека уже отправлен trackFinished (значит, уход с него — не skip).
    finish_reported: bool,

    /// Лайкнутые треки (id без альбома).
    liked: HashSet<String>,

    /// Перемешивание и повтор.
    order: order::Order,

    // --- прошлый сеанс ---
    volume: f32,
    /// Some(позиция) — трек восстановлен из прошлого запуска, но ещё не загружен в плеер.
    resume_pos: Option<f32>,
    /// Очередь менялась с последнего сохранения.
    queue_dirty: bool,

    // --- закрепы и поиск ---
    pins: Vec<api::Pin>,
    pins_gen: u64,
    /// Что открыто (если это можно закрепить) и под каким названием.
    view_entity: Option<api::PinKind>,
    view_title: String,
    /// Артисты и альбомы последнего поиска (для клика по ним).
    search: Option<api::SearchResult>,
    /// Последний релиз открытого артиста (карточка справа; клик открывает его).
    artist_release: Option<api::Entity>,
    /// Громкость до выключения звука кликом по значку.
    unmuted_volume: f32,
    /// Назад/вперёд по открытым экранам (боковые кнопки мыши).
    history: History,

    // --- «Для вас и Тренды» ---
    /// Скелет и загруженные полки (только текст, без картинок) — чтобы переключение
    /// вкладок и возврат на страницу не ходили в сеть каждый раз.
    landing: Option<LandingCache>,
    /// Полки, показанные сейчас (для клика по карточке).
    landing_shown: Vec<api::Shelf>,
    /// Последняя открытая вкладка страницы.
    landing_tab: i32,
}

struct LandingCache {
    at: Instant,
    tabs: Vec<api::LandingTab>,
    /// Полки по вкладкам; None — вкладка ещё не загружалась.
    shelves: Vec<Option<Vec<(api::ShelfRef, api::Shelf)>>>,
}

/// Следующий трек очереди. В «Моей волне» перемешивание не действует
/// (поток бесконечный и уже подобран сервером), но повтор одного трека работает.
fn next_index(s: &mut State, delta: i64, auto: bool) -> Option<usize> {
    let c = s.current?;
    let len = s.queue.len();
    if s.wave_batch.is_some() {
        if auto && s.order.repeat == Repeat::One {
            return Some(c);
        }
        let n = c as i64 + delta;
        return (n >= 0 && (n as usize) < len).then_some(n as usize);
    }
    s.order.step(len, c, delta, auto)
}

fn settings_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("nibmym").join("settings"))
}

#[derive(Clone, Copy)]
struct Settings {
    shuffle: bool,
    repeat: Repeat,
}

/// Файл настроек: "shuffle=0|1", "repeat=0|1|2". Прошлый сеанс восстанавливается всегда.
fn load_settings() -> Settings {
    let text = settings_path().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
    let mut s = Settings { shuffle: false, repeat: Repeat::Off };
    for line in text.lines() {
        match line.split_once('=') {
            Some(("shuffle", v)) => s.shuffle = v.trim() == "1",
            Some(("repeat", v)) => s.repeat = Repeat::from_int(v.trim().parse().unwrap_or(0)),
            _ => {}
        }
    }
    s
}

fn save_settings(s: &State) {
    if let Some(p) = settings_path() {
        let _ = std::fs::create_dir_all(p.parent().unwrap());
        let _ = std::fs::write(
            p,
            format!("shuffle={}\nrepeat={}\n", s.order.shuffle as u8, s.order.repeat.as_int()),
        );
    }
}

// ---------------------------------------------------------------- прошлый сеанс

/// Пишет громкость, трек и позицию; очередь — только если она менялась.
/// Вызывается при смене трека, паузе, раз в 15 секунд и при закрытии окна.
fn persist(ctx: &Ctx) {
    let (r, queue) = {
        let mut s = ctx.state.lock().unwrap();
        let queue = std::mem::take(&mut s.queue_dirty).then(|| (s.queue.clone(), s.current));
        let position = s.resume_pos.unwrap_or(s.last_pos);
        (resume::Resume { volume: s.volume, current: s.current, position }, queue)
    };
    let current = match queue {
        Some((q, cur)) => resume::save_queue(&q, cur),
        None => r.current,
    };
    resume::save_resume(&resume::Resume { current, ..r });
}

/// После входа: вернуть прошлую очередь и трек на паузе, с сохранённой позицией.
fn restore_last(ctx: &CtxRef) {
    let r = resume::load_resume();
    let Some(idx) = r.current else { return };
    let queue = resume::load_queue();
    let Some(track) = queue.get(idx).cloned() else { return };
    let (api, gen, liked) = {
        let mut s = ctx.state.lock().unwrap();
        if s.current.is_some() {
            return; // пользователь уже что-то включил, пока шёл вход
        }
        let Some(api) = s.api.clone() else { return };
        s.queue = queue;
        s.current = Some(idx);
        s.resume_pos = Some(r.position);
        s.last_pos = r.position;
        s.gen += 1;
        (api, s.gen, s.liked.contains(base_id(&track.id)))
    };
    let (id, title, artists, dur) = (track.id.clone(), track.title.clone(), track.artists.clone(), track.duration_ms);
    let (artist_id, artist_first) = first_artist(&track);
    let cover_big = track.cover_uri.as_deref().map(|u| api::cover_url(u, "400x400"));
    let pos = r.position;
    ui_do(ctx, move |ui| {
        media::metadata(&title, &artists, cover_big.as_deref(), dur as f32 / 1000.0);
        media::playback(false, pos);
        ui.set_now_id(id.into());
        ui.set_now_liked(liked);
        ui.set_now_title(title.into());
        ui.set_now_artist(artists.into());
        ui.set_now_artist_id(artist_id.into());
        ui.set_now_artist_first(artist_first.into());
        ui.set_playing(false);
        ui.set_position(pos);
        ui.set_duration(dur as f32 / 1000.0);
        ui.set_pos_text(fmt_secs(pos).into());
        ui.set_dur_text(fmt_ms(dur).into());
    });
    load_now_cover(ctx, api, track.cover_uri, gen);
}

/// Обложка текущего трека в панели плеера: держим только её, 200×200 (~160 КБ RGBA).
fn load_now_cover(ctx: &CtxRef, api: Arc<Api>, uri: Option<String>, gen: u64) {
    let Some(uri) = uri else { return };
    let c = ctx.clone();
    thread::spawn(move || {
        let stale = || c.state.lock().unwrap().gen != gen;
        let Ok(bytes) = api.download(&api::cover_url(&uri, "200x200"), MAX_COVER_BYTES, &stale) else {
            return;
        };
        let Ok(img) = image::load_from_memory(&bytes) else { return };
        let rgba = img.to_rgba8();
        let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(rgba.as_raw(), rgba.width(), rgba.height());
        if !stale() {
            ui_do(&c, move |ui| ui.set_now_cover(Image::from_rgba8(buf)));
        }
    });
}

struct Ctx {
    ui: Weak<AppWindow>,
    state: Mutex<State>,
    audio: Sender<player::Cmd>,
    covers: Arc<covers::Shared>,
}

/// "trackId:albumId" → "trackId": лайки привязаны к треку, а не к альбому.
fn base_id(id: &str) -> &str {
    id.split(':').next().unwrap_or(id)
}

type CtxRef = Arc<Ctx>;

/// Проект переименован (YM Lite → nibmym): переносим старую папку настроек,
/// чтобы не пришлось входить заново и не терять громкость/настройки/сеанс.
fn migrate_old_config() {
    let Some(base) = dirs::config_dir() else { return };
    let (old, new) = (base.join("ym-lite"), base.join("nibmym"));
    if old.is_dir() && !new.exists() {
        let _ = std::fs::rename(&old, &new);
    }
}

fn main() -> Result<(), slint::PlatformError> {
    migrate_old_config();
    thread::spawn(cache::trim_covers); // не даём кэшу обложек расти бесконечно
    // Диагностика импорта без раскрытия секретов: nibmym.exe --diag-import
    if std::env::args().any(|a| a == "--diag-import") {
        match import::diagnose() {
            Ok(d) => {
                let sch = d.schemes.iter().map(|(k, n)| format!("{k}={n}")).collect::<Vec<_>>().join(" ");
                println!(
                    "профиль: {} | ключ: {} байт | строк yandex: {} | расшифровано: {} | сессия: {}\nсхемы: {}\nимена: {}",
                    d.profile, d.key_len, d.total_rows, d.decrypted, d.has_session, sch, d.names.join(", ")
                )
            }
            Err(e) => println!("импорт недоступен: {e:#}"),
        }
        std::process::exit(0);
    }
    // Тест импорта: вход по cookie-сессии в веб-API, печатает только uid.
    // Отладка API: nibmym.exe --probe /pins [ключ=значение …]
    // Печатает только структуру ответа (ключи и типы), без содержимого.
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--probe") {
        let path = args.get(i + 1).cloned().unwrap_or_default();
        let q: Vec<(String, String)> = args[i + 2..]
            .iter()
            .filter_map(|kv| kv.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())))
            .collect();
        let qr: Vec<(&str, &str)> = q.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let res = load_session()
            .ok_or_else(|| anyhow::anyhow!("нет сохранённой сессии"))
            .and_then(|c| Api::with_cookies(&c))
            .and_then(|api| api.probe(&path, &qr));
        match res {
            // YM_PROBE_RAW=1 — сырой JSON (для разбора конкретных значений).
            Ok(v) if std::env::var_os("YM_PROBE_RAW").is_some() => println!("{v}"),
            Ok(v) => println!("{}", schema(&v, 0)),
            Err(e) => println!("ошибка: {e:#}"),
        }
        std::process::exit(0);
    }
    if std::env::args().any(|a| a == "--import-test") {
        match import::session_cookies()
            .and_then(|c| api::Api::with_cookies(&c))
            .and_then(|api| api.account())
        {
            Ok((uid, _login)) => println!("импорт ок: вход по cookie, аккаунт uid={uid}"),
            Err(e) => println!("импорт не удался: {e:#}"),
        }
        std::process::exit(0);
    }

    // Программный рендерер: ~7 МБ private против ~80–140 МБ у OpenGL/Skia
    // (там основную часть съедает GPU-драйвер). Для плеера GPU не нужен.
    if std::env::var_os("SLINT_BACKEND").is_none() {
        std::env::set_var("SLINT_BACKEND", "winit-software");
    }
    let ui = AppWindow::new()?;

    let cell: Arc<OnceLock<CtxRef>> = Arc::new(OnceLock::new());
    let cell_audio = cell.clone();
    let audio = player::spawn(move |ev| {
        if let Some(ctx) = cell_audio.get() {
            on_audio(ctx, ev)
        }
    });
    let covers = covers::start(ui.as_weak());
    let settings = load_settings();
    let last = resume::load_resume();
    let mut state = State::default();
    state.order.shuffle = settings.shuffle;
    state.order.repeat = settings.repeat;
    state.volume = last.volume;
    ui.set_shuffle(settings.shuffle);
    ui.set_repeat_mode(settings.repeat.as_int());
    ui.set_volume(last.volume);
    let _ = audio.send(player::Cmd::Volume(last.volume));
    let ctx = Arc::new(Ctx { ui: ui.as_weak(), state: Mutex::new(state), audio, covers });
    let _ = cell.set(ctx.clone());

    let c = ctx.clone();
    ui.on_toggle_shuffle(move || {
        let on = {
            let mut s = c.state.lock().unwrap();
            let on = !s.order.shuffle;
            let (len, cur) = (s.queue.len(), s.current);
            s.order.set_shuffle(on, len, cur);
            save_settings(&s);
            on
        };
        ui_do(&c, move |ui| ui.set_shuffle(on));
    });
    let c = ctx.clone();
    ui.on_cycle_repeat(move || {
        let repeat = {
            let mut s = c.state.lock().unwrap();
            s.order.repeat = s.order.repeat.cycle();
            save_settings(&s);
            s.order.repeat
        };
        ui_do(&c, move |ui| ui.set_repeat_mode(repeat.as_int()));
    });

    // Позиция пишется раз в 15 секунд — на случай, если приложение закроют не через окно.
    let c = ctx.clone();
    let autosave = slint::Timer::default();
    autosave.start(slint::TimerMode::Repeated, Duration::from_secs(15), move || persist(&c));

    let c = ctx.clone();
    let weak = ui.as_weak();
    ui.on_list_scrolled(move |first, visible| {
        let Some(ui) = weak.upgrade() else { return };
        covers::scrolled(&ui, &c.covers, api_of(&c).map(|(a, _)| a), first, visible);
    });
    let c = ctx.clone();
    let weak = ui.as_weak();
    ui.on_toggle_like(move |i| {
        let Some(ui) = weak.upgrade() else { return };
        if let Some(row) = ui.get_tracks().row_data(i.max(0) as usize) {
            toggle_like(&c, row.id.to_string());
        }
    });
    let c = ctx.clone();
    let weak = ui.as_weak();
    ui.on_toggle_like_current(move || {
        let Some(ui) = weak.upgrade() else { return };
        let id = ui.get_now_id().to_string();
        if !id.is_empty() {
            toggle_like(&c, id);
        }
    });

    let c = ctx.clone();
    ui.on_login(move |t| login(&c, t.to_string(), true));
    let c = ctx.clone();
    ui.on_import_login(move || import_login(&c));
    let c = ctx.clone();
    ui.on_logout(move || logout(&c));
    let c = ctx.clone();
    ui.on_show_wave(move || visit(&c, Page::Wave));
    let c = ctx.clone();
    ui.on_show_liked(move || visit(&c, Page::Liked));
    let c = ctx.clone();
    ui.on_show_landing(move || {
        let tab = c.state.lock().unwrap().landing_tab;
        visit(&c, Page::Landing { tab })
    });
    let c = ctx.clone();
    ui.on_landing_tab_chosen(move |tab| choose_landing_tab(&c, tab));
    let c = ctx.clone();
    ui.on_open_card(move |i, j| open_card(&c, i.max(0) as usize, j.max(0) as usize));
    let c = ctx.clone();
    ui.on_play_shelf_track(move |i, j| play_shelf_track(&c, i.max(0) as usize, j.max(0) as usize));
    let c = ctx.clone();
    ui.on_open_shelf_playlist(move |i| open_shelf_playlist(&c, i.max(0) as usize));
    let c = ctx.clone();
    ui.on_open_playlist(move |i| open_playlist(&c, i.max(0) as usize));
    let c = ctx.clone();
    ui.on_search(move |q| {
        let q = q.trim().to_string();
        if !q.is_empty() {
            visit(&c, Page::Search { q, tab: 0 });
        }
    });
    let c = ctx.clone();
    ui.on_search_tab_chosen(move |tab| remember_search_tab(&c, tab));
    let c = ctx.clone();
    ui.on_nav_back(move || go(&c, true));
    let c = ctx.clone();
    ui.on_nav_forward(move || go(&c, false));
    let c = ctx.clone();
    ui.on_play_index(move |i| {
        let i = i.max(0) as usize;
        // Клик по значку текущего трека — пауза/продолжение, а не запуск заново.
        let is_current = {
            let s = c.state.lock().unwrap();
            match (s.view.get(i), s.current.and_then(|cur| s.queue.get(cur))) {
                (Some(v), Some(q)) => v.id == q.id,
                _ => false,
            }
        };
        if is_current {
            return toggle(&c);
        }
        let queue = {
            let mut s = c.state.lock().unwrap();
            if s.view_is_wave {
                None // список волны и есть очередь
            } else {
                s.wave_batch = None; // запуск обычного списка выключает волну
                s.wave_resume = false;
                Some(s.view.clone())
            }
        };
        play_at(&c, queue, i)
    });
    let c = ctx.clone();
    ui.on_toggle(move || toggle(&c));
    let c = ctx.clone();
    ui.on_next(move || step(&c, 1));
    let c = ctx.clone();
    ui.on_prev(move || step(&c, -1));
    let c = ctx.clone();
    ui.on_seek(move |s| seek(&c, s));
    let c = ctx.clone();
    ui.on_set_volume(move |v| {
        let v = v.clamp(0.0, 1.0);
        c.state.lock().unwrap().volume = v;
        let _ = c.audio.send(player::Cmd::Volume(v));
        ui_do(&c, move |ui| ui.set_volume(v));
    });
    let c = ctx.clone();
    ui.on_toggle_mute(move || {
        let v = {
            let mut s = c.state.lock().unwrap();
            if s.volume > 0.001 {
                s.unmuted_volume = s.volume;
                s.volume = 0.0;
            } else {
                s.volume = if s.unmuted_volume > 0.001 { s.unmuted_volume } else { 0.5 };
            }
            s.volume
        };
        let _ = c.audio.send(player::Cmd::Volume(v));
        ui_do(&c, move |ui| ui.set_volume(v));
    });
    ui.on_fmt_time(|s| fmt_secs(s).into());
    init_title_bar(&ui);
    debuglog::log(format!("старт nibmym {}", env!("CARGO_PKG_VERSION")));
    let c = ctx.clone();
    ui.on_open_pin(move |i| open_pin(&c, i.max(0) as usize));
    let c = ctx.clone();
    ui.on_toggle_view_pin(move || toggle_view_pin(&c));
    let c = ctx.clone();
    ui.on_open_found(move |tab, i| open_found(&c, tab, i.max(0) as usize));
    let c = ctx.clone();
    ui.on_open_artist(move |id, name| open_artist(&c, id.as_str(), name.to_string()));
    let c = ctx.clone();
    ui.on_open_release(move || open_artist_release(&c));

    // Медиаклавиши: HWND появляется только после того, как цикл событий создал окно.
    let c = ctx.clone();
    let weak = ui.as_weak();
    slint::Timer::single_shot(Duration::from_millis(300), move || {
        let Some(ui) = weak.upgrade() else { return };
        if let Err(e) = init_media_keys(&ui, c) {
            ui.set_status(format!("Медиаклавиши недоступны: {e}").into());
        }
    });

    // Автовход: сначала сохранённая cookie-сессия, иначе сохранённый токен.
    if let Some(cookies) = load_session() {
        let c = ctx.clone();
        thread::spawn(move || {
            match Api::with_cookies(&cookies).and_then(|api| {
                let (uid, login) = api.account()?;
                Ok((api, uid, login))
            }) {
                Ok((api, uid, login)) => finish_login(&c, api, uid, login),
                Err(_) => {
                    // Сессия просрочена — убираем файл, остаёмся на экране входа.
                    if let Some(p) = session_path() {
                        let _ = std::fs::remove_file(p);
                    }
                }
            }
        });
    } else if let Some(tok) = token_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .filter(|t| !t.trim().is_empty())
    {
        login(&ctx, tok, false);
    }

    let res = ui.run();
    drop(autosave);
    persist(&ctx);
    res
}

/// HWND окна приложения (Windows).
fn hwnd_of(w: &slint::Window) -> Option<windows_sys::Win32::Foundation::HWND> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let wh = w.window_handle();
    let handle = wh.window_handle().ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(w) => Some(w.hwnd.get() as _),
        _ => None,
    }
}

/// Отдать мышь системе: перетащить окно (`HTCAPTION`) или потянуть за край (`HTTOP`, …).
///
/// Почему не `drag_window()` / `drag_resize_window()` из winit: они ставят внутренний
/// флаг «идёт перетаскивание» и снимают его только по `WM_EXITSIZEMOVE`. Если Windows
/// операцию не начала (например, растягивание развёрнутого окна или слишком быстрый
/// клик), этот флаг залипает навсегда, и все следующие вызовы молча ничего не делают —
/// окно перестаёт двигаться и растягиваться. Здесь то же самое делается напрямую,
/// без флага.
///
/// Перед этим сами сообщаем Slint об отпускании кнопки: модальный цикл Windows его
/// «съедает», и без этого Slint считал бы кнопку зажатой на заголовке/краю.
/// Системную операцию запускаем следующим тиком — уже вне обработки текущего события.
fn hand_mouse_to_system(ui: &AppWindow, what: &'static str, hit: u32) {
    let weak = ui.as_weak();
    slint::Timer::single_shot(Duration::ZERO, move || {
        let Some(ui) = weak.upgrade() else { return };
        // Отпускание — в точке за пределами окна, затем «курсор ушёл из окна».
        // В (0, 0) лежит уголок растягивания: Slint показывал бы его курсор всё
        // перетаскивание. А отпускание в реальной точке курсора (над заголовком)
        // ломало само перетаскивание. Точка вне окна не попадает ни в один элемент.
        let rel = ui.window().dispatch_event_with_result(slint::platform::WindowEvent::PointerReleased {
            position: slint::LogicalPosition::new(-1.0, -1.0),
            button: slint::platform::PointerEventButton::Left,
        });
        let _ = ui.window().dispatch_event_with_result(slint::platform::WindowEvent::PointerExited);
        let ok = hwnd_of(ui.window()).map(|hwnd| win_drag(hwnd, hit));
        debuglog::log(format!("{what}: синтетическое отпускание = {rel:?}, WM_NCLBUTTONDOWN отправлен = {ok:?}"));
    });
}

/// Минимальный размер окна в логических пикселях — как min-width/min-height в app.slint.
const MIN_WIN_W: f32 = 780.0;
const MIN_WIN_H: f32 = 480.0;

/// Текущее растягивание окна за край.
#[derive(Clone, Copy)]
struct ResizeOp {
    hwnd: windows_sys::Win32::Foundation::HWND,
    dir: i32, // 0 N, 1 S, 2 W, 3 E, 4 NW, 5 NE, 6 SW, 7 SE
    rect: windows_sys::Win32::Foundation::RECT,
    start: windows_sys::Win32::Foundation::POINT,
    min_w: i32,
    min_h: i32,
}

impl ResizeOp {
    fn begin(w: &slint::Window, dir: i32) -> Option<Self> {
        use windows_sys::Win32::Foundation::{POINT, RECT};
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetWindowRect};
        let hwnd = hwnd_of(w)?;
        let mut rect = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        let mut start = POINT { x: 0, y: 0 };
        unsafe {
            if GetWindowRect(hwnd, &mut rect) == 0 || GetCursorPos(&mut start) == 0 {
                return None;
            }
        }
        let scale = w.scale_factor().max(0.01);
        Some(Self {
            hwnd,
            dir,
            rect,
            start,
            min_w: (MIN_WIN_W * scale).ceil() as i32,
            min_h: (MIN_WIN_H * scale).ceil() as i32,
        })
    }

    /// Новый прямоугольник по текущей позиции курсора.
    fn apply(&self, _w: &slint::Window) {
        use windows_sys::Win32::Foundation::POINT;
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetCursorPos, SetWindowPos, SWP_NOACTIVATE, SWP_NOZORDER};
        let mut p = POINT { x: 0, y: 0 };
        if unsafe { GetCursorPos(&mut p) } == 0 {
            return;
        }
        let (dx, dy) = (p.x - self.start.x, p.y - self.start.y);
        let r = self.rect;
        let (mut l, mut t, mut rt, mut b) = (r.left, r.top, r.right, r.bottom);
        let (left, right, top, bottom) = match self.dir {
            0 => (false, false, true, false),
            1 => (false, false, false, true),
            2 => (true, false, false, false),
            3 => (false, true, false, false),
            4 => (true, false, true, false),
            5 => (false, true, true, false),
            6 => (true, false, false, true),
            7 => (false, true, false, true),
            _ => return,
        };
        if left {
            l = (l + dx).min(rt - self.min_w);
        }
        if right {
            rt = (rt + dx).max(l + self.min_w);
        }
        if top {
            t = (t + dy).min(b - self.min_h);
        }
        if bottom {
            b = (b + dy).max(t + self.min_h);
        }
        unsafe {
            SetWindowPos(self.hwnd, std::ptr::null_mut(), l, t, rt - l, b - t, SWP_NOZORDER | SWP_NOACTIVATE);
        }
    }
}

/// Запуск системного перетаскивания/растягивания: то, что делает Windows при нажатии
/// на заголовок или рамку обычного окна.
fn win_drag(hwnd: windows_sys::Win32::Foundation::HWND, hit: u32) -> bool {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetCursorPos, PostMessageW, WM_NCLBUTTONDOWN};
    unsafe {
        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        ReleaseCapture();
        // lParam — экранные координаты курсора, упакованные как MAKELPARAM(x, y).
        let lparam = (((pt.y as i16 as u16 as u32) << 16) | (pt.x as i16 as u16 as u32)) as isize;
        PostMessageW(hwnd, WM_NCLBUTTONDOWN, hit as usize, lparam) != 0
    }
}

/// Развёрнуто ли окно — спрашиваем саму Windows (`IsZoomed`). Флаги Slint и winit
/// не замечают, когда окно разворачивает система (прилипание к краю, Win+↑,
/// стаскивание развёрнутого окна), и расходятся с реальностью.
fn os_maximized(w: &slint::Window) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::IsZoomed;
    match hwnd_of(w) {
        Some(hwnd) => unsafe { IsZoomed(hwnd) != 0 },
        None => w.is_maximized(),
    }
}

/// Развернуть/восстановить окно средствами Windows — тоже мимо флагов winit:
/// если флаг уже разошёлся с реальностью, winit посчитал бы, что менять нечего.
fn os_set_maximized(w: &slint::Window, maximized: bool) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_MAXIMIZE, SW_RESTORE};
    match hwnd_of(w) {
        Some(hwnd) => unsafe {
            ShowWindow(hwnd, if maximized { SW_MAXIMIZE } else { SW_RESTORE });
        },
        None => w.set_maximized(maximized),
    }
}

/// Свой тайтлбар: окно без системной рамки двигаем и растягиваем через winit.
fn init_title_bar(ui: &AppWindow) {
    use slint::winit_030::{winit, EventResult, WinitWindowAccessor};
    use std::cell::Cell;
    use std::rc::Rc;

    fn toggle_max(ui: &AppWindow) {
        let m = !os_maximized(ui.window());
        debuglog::log(format!("развернуть/восстановить → maximized={m}"));
        os_set_maximized(ui.window(), m);
        ui.set_win_maximized(os_maximized(ui.window()));
    }

    // Значок «развернуть/восстановить» и края окна сверяем с реальным состоянием:
    // при каждом изменении размера (ниже) и на всякий случай раз в 300 мс — Windows
    // может развернуть окно сама (прилипание к краю, Win+↑) без понятного нам события.
    let weak = ui.as_weak();
    let sync = slint::Timer::default();
    sync.start(slint::TimerMode::Repeated, Duration::from_millis(300), move || {
        if let Some(ui) = weak.upgrade() {
            let m = os_maximized(ui.window());
            if ui.get_win_maximized() != m {
                debuglog::log(format!("сверка: окно развёрнуто={m} (значок обновлён)"));
                ui.set_win_maximized(m);
            }
        }
    });
    // Таймер должен жить всё время работы приложения.
    std::mem::forget(sync);

    // Двойной клик ловим сами: после drag_window() система забирает мышь,
    // и второй клик Slint как double-click не видит.
    let last_press: Rc<Cell<Option<Instant>>> = Rc::new(Cell::new(None));
    let weak = ui.as_weak();
    ui.on_title_pressed(move || {
        let Some(ui) = weak.upgrade() else { return };
        let now = Instant::now();
        if last_press.get().is_some_and(|t| now.duration_since(t) < Duration::from_millis(400)) {
            debuglog::log("заголовок: двойной клик");
            last_press.set(None);
            toggle_max(&ui);
        } else {
            debuglog::log("заголовок: нажатие → перетаскивание окна");
            last_press.set(Some(now));
            hand_mouse_to_system(&ui, "перетаскивание", windows_sys::Win32::UI::WindowsAndMessaging::HTCAPTION);
        }
    });
    let weak = ui.as_weak();
    ui.on_minimize_window(move || {
        debuglog::log("кнопка: свернуть");
        if let Some(ui) = weak.upgrade() {
            ui.window().set_minimized(true);
        }
    });
    let weak = ui.as_weak();
    ui.on_toggle_maximize(move || {
        debuglog::log("кнопка: развернуть/восстановить");
        if let Some(ui) = weak.upgrade() {
            toggle_max(&ui);
        }
    });
    let weak = ui.as_weak();
    ui.on_close_window(move || {
        debuglog::log("кнопка: закрыть");
        if let Some(ui) = weak.upgrade() {
            let _ = ui.hide(); // цикл событий завершится, сеанс сохранится в main()
        }
    });
    // Растягивание за край — своё, без системного цикла Windows (у окна без рамки он
    // ненадёжен): при нажатии запоминаем прямоугольник окна и позицию курсора, на каждое
    // движение мыши (пока кнопка зажата, края получают события и за пределами окна)
    // сами выставляем новый размер. Всё в экранных координатах — окно может сдвигаться
    // под курсором (верхний и левый края), это не мешает.
    let op: Rc<Cell<Option<ResizeOp>>> = Rc::new(Cell::new(None));
    let weak = ui.as_weak();
    let op_begin = op.clone();
    ui.on_resize_begin(move |dir| {
        let Some(ui) = weak.upgrade() else { return };
        if os_maximized(ui.window()) {
            // Развёрнутое окно не растягивается; заодно чиним значок, если он разошёлся.
            debuglog::log("край окна: окно развёрнуто — игнорирую");
            ui.set_win_maximized(true);
            return;
        }
        let begun = ResizeOp::begin(ui.window(), dir);
        debuglog::log(format!("край окна {dir}: начало растягивания → {}", begun.is_some()));
        op_begin.set(begun);
    });
    let weak = ui.as_weak();
    let op_move = op.clone();
    ui.on_resize_move(move || {
        if let (Some(ui), Some(o)) = (weak.upgrade(), op_move.get()) {
            o.apply(ui.window());
        }
    });
    let op_end = op;
    ui.on_resize_end(move || {
        if op_end.take().is_some() {
            debuglog::log("край окна: конец растягивания");
        }
    });
    // Развернули через Win+↑ или прилипание к краю — обновить значок кнопки.
    // С NIBMYM_DEBUG=1 здесь же пишется лог событий окна (см. debuglog.rs).
    let weak = ui.as_weak();
    let last_move_log: Cell<Option<Instant>> = Cell::new(None);
    ui.window().on_winit_window_event(move |w, ev| {
        use winit::event::{ElementState, MouseButton, WindowEvent as E};
        // Боковые кнопки мыши — назад/вперёд по экранам, как в браузере. Ловим здесь,
        // до Slint: иначе нажатие забирает TouchArea под курсором (строка списка и т. п.).
        // Срабатываем на отпускание, как браузеры; нажатие тоже не пускаем в Slint.
        if let E::MouseInput { state, button: b @ (MouseButton::Back | MouseButton::Forward), .. } = ev {
            if *state == ElementState::Released {
                if let Some(ui) = weak.upgrade() {
                    let settings = ui.get_settings_open();
                    ui.set_settings_open(false);
                    // «Назад» из настроек просто закрывает их.
                    match b {
                        MouseButton::Back if !settings => ui.invoke_nav_back(),
                        MouseButton::Forward => ui.invoke_nav_forward(),
                        _ => {}
                    }
                }
            }
            return EventResult::PreventDefault;
        }
        if let E::Resized(_) = ev {
            if let Some(ui) = weak.upgrade() {
                ui.set_win_maximized(os_maximized(w));
            }
        }
        if debuglog::enabled() {
            let slint_state = || {
                let s = w.size();
                format!(
                    "[slint: {}x{} физ., масштаб {:.2}, maximized slint={} система={}]",
                    s.width,
                    s.height,
                    w.scale_factor(),
                    w.is_maximized(),
                    os_maximized(w)
                )
            };
            match ev {
                // Движение мыши — не чаще раза в 300 мс, иначе лог распухает.
                E::CursorMoved { position, .. } => {
                    let now = Instant::now();
                    if last_move_log.get().is_none_or(|t| now.duration_since(t) > Duration::from_millis(300)) {
                        last_move_log.set(Some(now));
                        debuglog::log(format!("мышь: курсор {:.0},{:.0}", position.x, position.y));
                    }
                }
                E::RedrawRequested => {}
                E::MouseInput { state, button, .. } => {
                    last_move_log.set(None); // следующий CursorMoved залогировать сразу
                    debuglog::log(format!("мышь: {button:?} {state:?} {}", slint_state()));
                }
                E::ScaleFactorChanged { scale_factor, .. } => {
                    debuglog::log(format!("МАСШТАБ изменился → {scale_factor} {}", slint_state()));
                }
                E::Resized(sz) => debuglog::log(format!("размер → {}x{} {}", sz.width, sz.height, slint_state())),
                E::Moved(p) => debuglog::log(format!("окно сдвинуто → {},{}", p.x, p.y)),
                other => debuglog::log(format!("событие: {other:?}")),
            }
        }
        EventResult::Propagate
    });
}

fn init_media_keys(ui: &AppWindow, ctx: CtxRef) -> Result<(), String> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let wh = ui.window().window_handle();
    let handle = wh.window_handle().map_err(|e| e.to_string())?;
    let RawWindowHandle::Win32(w) = handle.as_raw() else {
        return Err("не Win32-окно".into());
    };
    let hwnd = w.hwnd.get() as *mut std::ffi::c_void;
    media::init(hwnd, move |ev| {
        use souvlaki::{MediaControlEvent as E, MediaPosition};
        let playing = ctx.state.lock().unwrap().playing;
        match ev {
            E::Toggle => toggle(&ctx),
            E::Play if !playing => toggle(&ctx),
            E::Pause | E::Stop if playing => toggle(&ctx),
            E::Next => step(&ctx, 1),
            E::Previous => step(&ctx, -1),
            E::SetPosition(MediaPosition(d)) => seek(&ctx, d.as_secs_f32()),
            _ => {}
        }
    })
}

/// Структура JSON без значений: для массивов — длина и схема первого элемента.
fn schema(v: &serde_json::Value, depth: usize) -> String {
    use serde_json::Value::*;
    let pad = "  ".repeat(depth + 1);
    match v {
        Object(m) if depth < 6 => {
            let inner: Vec<std::string::String> = m.iter().map(|(k, x)| format!("{pad}{k}: {}", schema(x, depth + 1))).collect();
            format!("{{\n{}\n{}}}", inner.join("\n"), "  ".repeat(depth))
        }
        Object(_) => "{…}".into(),
        Array(a) => {
            // Разнотипные элементы ({"type": …}) — по образцу каждого типа.
            let mut seen = Vec::new();
            let mut out = Vec::new();
            for x in a {
                let t = x.get("type").and_then(|t| t.as_str()).unwrap_or("");
                if !seen.contains(&t) {
                    seen.push(t);
                    out.push(format!("[{}] type={t} {}", a.len(), schema(x, depth)));
                }
                if t.is_empty() {
                    break;
                }
            }
            if out.is_empty() { "[0]".into() } else { out.join("\n") }
        }
        String(_) => "str".into(),
        Number(_) => "num".into(),
        Bool(_) => "bool".into(),
        Null => "null".into(),
    }
}

// ---------------------------------------------------------------- helpers

fn token_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("nibmym").join("token"))
}

fn ui_do(ctx: &Ctx, f: impl FnOnce(AppWindow) + Send + 'static) {
    let _ = ctx.ui.upgrade_in_event_loop(f);
}

fn set_status(ctx: &Ctx, msg: String) {
    ui_do(ctx, move |ui| ui.set_status(msg.into()));
}

fn api_of(ctx: &Ctx) -> Option<(Arc<Api>, u64)> {
    let s = ctx.state.lock().unwrap();
    s.api.clone().map(|a| (a, s.uid))
}

fn fmt_secs(s: f32) -> String {
    let t = s.max(0.0) as u64;
    format!("{}:{:02}", t / 60, t % 60)
}

fn fmt_ms(ms: u64) -> String {
    fmt_secs(ms as f32 / 1000.0)
}

/// Данные строки списка, которые можно передать между потоками
/// (`TrackItem` содержит `slint::Image` и собирается только в UI-потоке).
struct RowData {
    id: String,
    title: String,
    artists: String,
    duration: String,
    available: bool,
    cover_uri: String,
    liked: bool,
    artist_refs: Vec<(u64, String)>,
}

fn to_items(tracks: &[Track], liked: &HashSet<String>) -> Vec<RowData> {
    tracks
        .iter()
        .map(|t| RowData {
            id: t.id.clone(),
            title: t.title.clone(),
            artists: t.artists.clone(),
            duration: fmt_ms(t.duration_ms),
            available: t.available,
            cover_uri: t.cover_uri.clone().unwrap_or_default(),
            liked: liked.contains(base_id(&t.id)),
            artist_refs: t.artist_refs.clone(),
        })
        .collect()
}

/// Ссылки на артистов для строки списка (кликабельные имена). Только в UI-потоке.
fn artist_links(refs: &[(u64, String)]) -> ModelRc<ArtistLink> {
    if refs.is_empty() {
        return ModelRc::default();
    }
    let v: Vec<ArtistLink> =
        refs.iter().map(|(id, name)| ArtistLink { id: id.to_string().into(), name: name.as_str().into() }).collect();
    ModelRc::new(VecModel::from(v))
}

fn set_list(ctx: &Ctx, rows: Vec<RowData>) {
    let sh = ctx.covers.clone();
    let api = api_of(ctx).map(|(a, _)| a);
    ui_do(ctx, move |ui| {
        let items: Vec<TrackItem> = rows
            .into_iter()
            .map(|r| TrackItem {
                id: r.id.into(),
                title: r.title.into(),
                artists: r.artists.into(),
                duration: r.duration.into(),
                available: r.available,
                cover_uri: r.cover_uri.into(),
                cover: Image::default(),
                liked: r.liked,
                artist_links: artist_links(&r.artist_refs),
            })
            .collect();
        ui.set_tracks(ModelRc::new(VecModel::from(items)));
        covers::list_replaced(&ui, &sh, api);
    });
}

// ---------------------------------------------------------------- likes

fn load_likes(ctx: &CtxRef) {
    let Some((api, uid)) = api_of(ctx) else { return };
    let c = ctx.clone();
    thread::spawn(move || match api.liked_ids(uid) {
        Ok(ids) => {
            let set: HashSet<String> = ids.iter().map(|id| base_id(id).to_string()).collect();
            c.state.lock().unwrap().liked = set.clone();
            ui_do(&c, move |ui| {
                let m = ui.get_tracks();
                for i in 0..m.row_count() {
                    if let Some(mut row) = m.row_data(i) {
                        let l = set.contains(base_id(&row.id));
                        if row.liked != l {
                            row.liked = l;
                            m.set_row_data(i, row);
                        }
                    }
                }
                ui.set_now_liked(set.contains(base_id(&ui.get_now_id())));
            });
        }
        Err(e) => set_status(&c, format!("Лайки: {e:#}")),
    });
}

/// Отражает лайк в UI: все строки с этим треком и панель плеера.
fn show_like(ctx: &Ctx, base: String, liked: bool) {
    ui_do(ctx, move |ui| {
        let m = ui.get_tracks();
        for i in 0..m.row_count() {
            if let Some(mut row) = m.row_data(i) {
                if base_id(&row.id) == base && row.liked != liked {
                    row.liked = liked;
                    m.set_row_data(i, row);
                }
            }
        }
        if base_id(&ui.get_now_id()) == base {
            ui.set_now_liked(liked);
        }
    });
}

/// Лайк/дизлайк: сразу меняем UI, при ошибке сервера — откатываем.
fn toggle_like(ctx: &CtxRef, track_id: String) {
    let base = base_id(&track_id).to_string();
    let (api, uid, like) = {
        let mut s = ctx.state.lock().unwrap();
        let Some(api) = s.api.clone() else { return };
        let like = !s.liked.contains(&base);
        if like {
            s.liked.insert(base.clone());
        } else {
            s.liked.remove(&base);
        }
        (api, s.uid, like)
    };
    show_like(ctx, base.clone(), like);
    let c = ctx.clone();
    thread::spawn(move || {
        if let Err(e) = api.set_like(uid, &track_id, like) {
            {
                let mut s = c.state.lock().unwrap();
                if like {
                    s.liked.remove(&base);
                } else {
                    s.liked.insert(base.clone());
                }
            }
            show_like(&c, base, !like);
            set_status(&c, format!("Не удалось {}: {e:#}", if like { "лайкнуть" } else { "снять лайк" }));
        }
    });
}

// ---------------------------------------------------------------- account

/// Вход через установленную Яндекс Музыку: читаем cookie-сессию и ходим в веб-API
/// ровно как сам сайт — без токена и без подтверждения. Сессия сохраняется локально.
fn import_login(ctx: &CtxRef) {
    ui_do(ctx, |ui| {
        ui.set_busy(true);
        ui.set_status("Импортирую вход из Яндекс Музыки…".into());
    });
    let c = ctx.clone();
    thread::spawn(move || {
        let res = import::session_cookies().and_then(|cookies| {
            let api = Api::with_cookies(&cookies)?;
            let (uid, login) = api.account()?;
            Ok((cookies, api, uid, login))
        });
        match res {
            Ok((cookies, api, uid, login)) => {
                save_session(&cookies);
                finish_login(&c, api, uid, login);
            }
            Err(e) => ui_do(&c, move |ui| {
                ui.set_busy(false);
                ui.set_status(format!("{e:#}").into());
            }),
        }
    });
}

/// Общий финал входа: сохранить Api в состояние, показать интерфейс, подгрузить списки.
fn finish_login(ctx: &CtxRef, api: Api, uid: u64, login: String) {
    {
        let mut s = ctx.state.lock().unwrap();
        s.api = Some(Arc::new(api));
        s.uid = uid;
    }
    ui_do(ctx, move |ui| {
        ui.set_busy(false);
        ui.set_logged_in(true);
        // Только ник (uid не показываем).
        let name = if login.is_empty() { "Аккаунт".to_string() } else { login };
        ui.set_account(name.into());
    });
    load_playlists(ctx);
    load_pins(ctx);
    load_likes(ctx);
    restore_last(ctx);
    visit(ctx, Page::Liked);
}

/// Файл сохранённой сессии (cookie) — чтобы не импортировать при каждом запуске.
fn session_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("nibmym").join("session"))
}

fn save_session(cookies: &[(String, String, String)]) {
    if let Some(p) = session_path() {
        let _ = std::fs::create_dir_all(p.parent().unwrap());
        let body: String = cookies.iter().map(|(n, v, h)| format!("{n}\t{v}\t{h}\n")).collect();
        let _ = std::fs::write(p, body);
    }
}

fn load_session() -> Option<Vec<(String, String, String)>> {
    let s = std::fs::read_to_string(session_path()?).ok()?;
    let v: Vec<_> = s
        .lines()
        .filter_map(|l| {
            let mut it = l.splitn(3, '\t');
            Some((it.next()?.to_string(), it.next()?.to_string(), it.next()?.to_string()))
        })
        .collect();
    (!v.is_empty()).then_some(v)
}

fn login(ctx: &CtxRef, raw: String, save: bool) {
    // Пользователь мог вставить целый адрес из браузера — вытащим токен.
    let Some(token) = api::extract_token(&raw) else {
        return set_status(ctx, "Не нашёл токен. Вставьте адрес из браузера целиком или сам токен.".into());
    };
    ui_do(ctx, |ui| {
        ui.set_busy(true);
        ui.set_status("".into());
    });
    let c = ctx.clone();
    thread::spawn(move || {
        let res = Api::new(token.clone()).and_then(|api| {
            let (uid, login) = api.account()?;
            Ok((api, uid, login))
        });
        match res {
            Ok((api, uid, login)) => {
                if save {
                    if let Some(p) = token_path() {
                        let _ = std::fs::create_dir_all(p.parent().unwrap());
                        let _ = std::fs::write(&p, &token);
                    }
                }
                finish_login(&c, api, uid, login);
            }
            Err(e) => ui_do(&c, move |ui| {
                ui.set_busy(false);
                ui.set_status(format!("Не удалось войти: {e:#}").into());
            }),
        }
    });
}

fn logout(ctx: &CtxRef) {
    let _ = ctx.audio.send(player::Cmd::Stop);
    {
        let mut s = ctx.state.lock().unwrap();
        let gen = s.gen + 1;
        let view_gen = s.view_gen + 1;
        let mut order = order::Order::default();
        order.shuffle = s.order.shuffle;
        order.repeat = s.order.repeat;
        let volume = s.volume;
        *s = State { gen, view_gen, order, volume, ..State::default() };
    }
    for p in [token_path(), session_path()].into_iter().flatten() {
        let _ = std::fs::remove_file(p);
    }
    resume::clear_playback(); // очередь и трек другому аккаунту не нужны
    cache::clear_liked(); // и избранное тоже (миниатюры обложек общие — остаются)
    ui_do(ctx, |ui| {
        media::stopped();
        ui.set_logged_in(false);
        ui.set_tracks(ModelRc::default());
        ui.set_playlists(ModelRc::default());
        ui.set_pins(ModelRc::default());
        ui.set_now_id("".into());
        ui.set_now_liked(false);
        ui.set_now_title("Ничего не играет".into());
        ui.set_now_artist("".into());
        ui.set_now_artist_id("".into());
        ui.set_now_cover(Image::default());
        ui.set_position(0.0);
        ui.set_duration(0.0);
        ui.set_status("".into());
    });
}

// ---------------------------------------------------------------- lists

fn load_playlists(ctx: &CtxRef) {
    let Some((api, uid)) = api_of(ctx) else { return };
    let c = ctx.clone();
    thread::spawn(move || match api.playlists(uid) {
        Ok(pls) => {
            let items: Vec<PlaylistItem> = pls
                .iter()
                .map(|p| PlaylistItem { title: p.title.as_str().into(), count: p.track_count as i32 })
                .collect();
            c.state.lock().unwrap().playlists = pls;
            ui_do(&c, move |ui| ui.set_playlists(ModelRc::new(VecModel::from(items))));
        }
        Err(e) => set_status(&c, format!("Плейлисты: {e:#}")),
    });
}

/// Переключает экран на новый список и возвращает его поколение.
fn begin_view(ctx: &Ctx, title: String, nav: i32, is_wave: bool, entity: Option<api::PinKind>) -> u64 {
    let (vg, pinned) = {
        let mut s = ctx.state.lock().unwrap();
        s.view_gen += 1;
        s.view = Vec::new(); // старый список больше не нужен (очередь — отдельная копия)
        s.view_is_wave = is_wave;
        s.search = None;
        s.artist_release = None;
        s.landing_shown = Vec::new();
        s.view_title = title.clone();
        let pinned = entity.as_ref().is_some_and(|k| s.pins.iter().any(|p| &p.kind == k));
        s.view_entity = entity.clone();
        (s.view_gen, pinned)
    };
    let pinnable = entity.is_some();
    ui_do(ctx, move |ui| {
        ui.set_list_title(title.into());
        ui.set_active_nav(nav);
        ui.set_status("Загрузка…".into());
        ui.set_tracks(ModelRc::default());
        ui.set_view_pinnable(pinnable);
        ui.set_view_pinned(pinned);
        // Результаты прошлого поиска (и их картинки) больше не нужны.
        ui.set_search_mode(false);
        ui.set_search_tab(0);
        ui.set_found_artists(ModelRc::default());
        ui.set_found_albums(ModelRc::default());
        // Карточка последнего релиза — только на странице артиста (см. open_entity).
        ui.set_release_visible(false);
        ui.set_release_cover(Image::default());
        // Полки «Для вас и Тренды» с их обложками — только на своей странице.
        ui.set_landing_mode(false);
        ui.set_shelves(ModelRc::default());
    });
    vg
}

fn show_tracks_of(
    ctx: &CtxRef,
    title: String,
    nav: i32,
    entity: Option<api::PinKind>,
    load: impl FnOnce(&Api, u64) -> anyhow::Result<Vec<Track>> + Send + 'static,
) {
    let Some((api, uid)) = api_of(ctx) else { return };
    let vg = begin_view(ctx, title, nav, false, entity);
    let c = ctx.clone();
    thread::spawn(move || {
        let res = load(&api, uid);
        let mut s = c.state.lock().unwrap();
        if s.view_gen != vg {
            return; // пользователь уже открыл другой список
        }
        match res {
            Ok(tracks) => {
                let items = to_items(&tracks, &s.liked);
                s.view = tracks;
                drop(s);
                set_list(&c, items);
                set_status(&c, String::new());
            }
            Err(e) => {
                drop(s);
                set_status(&c, format!("Ошибка: {e:#}"));
            }
        }
    });
}

/// «Мне нравится»: сразу показываем сохранённый на диске список, затем подтягиваем
/// свежий с сервера. Если на сервере ничего не поменялось — экран не трогаем
/// (не сбрасываются прокрутка и загруженные обложки).
fn show_liked(ctx: &CtxRef) {
    let Some((api, uid)) = api_of(ctx) else { return };
    let vg = begin_view(ctx, "Мне нравится".into(), NAV_LIKED, false, None);
    let c = ctx.clone();
    thread::spawn(move || {
        let cached = cache::load_liked();
        if let Some(tracks) = &cached {
            let mut s = c.state.lock().unwrap();
            if s.view_gen != vg {
                return;
            }
            let items = to_items(tracks, &s.liked);
            s.view = tracks.clone();
            drop(s);
            set_list(&c, items);
            set_status(&c, String::new());
        }

        let res = api.liked_tracks(uid);
        if let Ok(tracks) = &res {
            cache::save_liked(tracks);
        }
        let mut s = c.state.lock().unwrap();
        if s.view_gen != vg {
            return; // пользователь уже открыл другой список (кэш при этом обновлён)
        }
        match res {
            Ok(tracks) => {
                if cached.as_deref().is_some_and(|old| cache::same_tracks(old, &tracks)) {
                    return;
                }
                let items = to_items(&tracks, &s.liked);
                s.view = tracks;
                drop(s);
                set_list(&c, items);
                set_status(&c, String::new());
            }
            Err(e) => {
                drop(s);
                if cached.is_some() {
                    set_status(&c, "Нет связи с сервером — показан сохранённый список".into());
                } else {
                    set_status(&c, format!("Ошибка: {e:#}"));
                }
            }
        }
    });
}

fn open_playlist(ctx: &CtxRef, i: usize) {
    let Some(pl) = ctx.state.lock().unwrap().playlists.get(i).cloned() else { return };
    let kind = api::PinKind::Playlist { uid: pl.owner_uid, kind: pl.kind };
    visit(ctx, Page::Entity { kind, title: pl.title, nav: i as i32 });
}

/// Открыть плейлист, альбом или артиста (из закрепов или поиска).
fn open_entity(ctx: &CtxRef, kind: api::PinKind, title: String, nav: i32) {
    let k = kind.clone();
    show_tracks_of(ctx, title.clone(), nav, Some(kind.clone()), move |api, _| match k {
        api::PinKind::Playlist { uid, kind } => {
            api.playlist_tracks(&api::Playlist { owner_uid: uid, kind, title, track_count: 0 })
        }
        api::PinKind::Album(id) => api.album_tracks(id),
        api::PinKind::Artist(id) => api.artist_tracks(id),
    });
    if let api::PinKind::Artist(id) = kind {
        load_artist_release(ctx, id);
    }
}

/// Карточка «Последний релиз» на странице артиста.
fn load_artist_release(ctx: &CtxRef, artist_id: u64) {
    let Some((api, _)) = api_of(ctx) else { return };
    // begin_view уже отработал синхронно — это поколение текущей страницы артиста.
    let vg = ctx.state.lock().unwrap().view_gen;
    let c = ctx.clone();
    thread::spawn(move || {
        let stale = || c.state.lock().unwrap().view_gen != vg;
        let Ok(Some(rel)) = api.artist_last_release(artist_id) else { return };
        {
            let mut s = c.state.lock().unwrap();
            if s.view_gen != vg {
                return;
            }
            s.artist_release = Some(rel.clone());
        }
        let (title, subtitle) = (rel.title.clone(), rel.subtitle.clone());
        ui_do(&c, move |ui| {
            ui.set_release_title(title.into());
            ui.set_release_subtitle(subtitle.into());
            ui.set_release_visible(true);
        });
        // Обложка 400×400 — карточка 196px, с запасом на масштаб 200 %.
        let Some(uri) = rel.cover_uri else { return };
        let Ok(bytes) = api.download(&api::cover_url(&uri, "400x400"), MAX_COVER_BYTES, &stale) else { return };
        let Ok(img) = image::load_from_memory(&bytes) else { return };
        let rgba = img.to_rgba8();
        let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(rgba.as_raw(), rgba.width(), rgba.height());
        if !stale() {
            ui_do(&c, move |ui| ui.set_release_cover(Image::from_rgba8(buf)));
        }
    });
}

/// Первый исполнитель трека: (id строкой, имя) — для ссылки в плеере; пусто, если id нет.
fn first_artist(t: &Track) -> (String, String) {
    t.artist_refs.first().map(|(id, n)| (id.to_string(), n.clone())).unwrap_or_default()
}

/// Клик по имени артиста (в строке трека или в плеере).
fn open_artist(ctx: &CtxRef, id: &str, name: String) {
    let Ok(id) = id.parse::<u64>() else { return };
    visit(ctx, Page::Entity { kind: api::PinKind::Artist(id), title: name, nav: NAV_NONE });
}

/// Клик по карточке последнего релиза — открыть этот альбом/сингл.
fn open_artist_release(ctx: &CtxRef) {
    let rel = ctx.state.lock().unwrap().artist_release.clone();
    if let Some(r) = rel {
        visit(ctx, Page::Entity { kind: r.kind, title: r.title, nav: NAV_NONE });
    }
}

// ---------------------------------------------------------------- история (назад/вперёд)

/// Экран, который можно открыть заново из истории.
#[derive(Clone, Debug, PartialEq)]
enum Page {
    Wave,
    Liked,
    /// «Для вас и Тренды»; `tab` — открытая вкладка.
    Landing { tab: i32 },
    /// `tab` — открытая вкладка результатов (треки/артисты/альбомы).
    Search { q: String, tab: i32 },
    /// Плейлист, альбом или артист; `nav` — что подсвечено в боковой панели.
    Entity { kind: api::PinKind, title: String, nav: i32 },
}

impl Page {
    /// Тот же экран (вкладка поиска и подсветка не в счёт).
    fn same(&self, other: &Page) -> bool {
        match (self, other) {
            (Page::Search { q: a, .. }, Page::Search { q: b, .. }) => a == b,
            (Page::Landing { .. }, Page::Landing { .. }) => true,
            (Page::Entity { kind: a, .. }, Page::Entity { kind: b, .. }) => a == b,
            _ => self == other,
        }
    }
}

/// Сколько экранов помнить в каждую сторону.
const HISTORY_MAX: usize = 50;

#[derive(Default)]
struct History {
    back: Vec<Page>,
    fwd: Vec<Page>,
    current: Option<Page>,
}

impl History {
    /// Открыт новый экран: текущий уходит в «назад», «вперёд» сбрасывается
    /// (как в браузере). Повторное открытие того же экрана историю не трогает.
    fn visit(&mut self, page: Page) {
        if !self.current.as_ref().is_some_and(|c| c.same(&page)) {
            if let Some(cur) = self.current.take() {
                self.back.push(cur);
                if self.back.len() > HISTORY_MAX {
                    self.back.remove(0);
                }
            }
            self.fwd.clear();
        }
        self.current = Some(page);
    }

    /// Шаг назад (`back`) или вперёд; None — дальше идти некуда.
    fn step(&mut self, back: bool) -> Option<Page> {
        let History { back: b, fwd: f, current } = self;
        let (from, to) = if back { (b, f) } else { (f, b) };
        let page = from.pop()?;
        if let Some(cur) = current.take() {
            to.push(cur);
        }
        *current = Some(page.clone());
        Some(page)
    }
}

/// Открыть экран с записью в историю.
fn visit(ctx: &CtxRef, page: Page) {
    if api_of(ctx).is_none() {
        return;
    }
    ctx.state.lock().unwrap().history.visit(page.clone());
    show_page(ctx, page);
}

/// Боковые кнопки мыши: назад (`back`) или вперёд по истории экранов.
fn go(ctx: &CtxRef, back: bool) {
    if api_of(ctx).is_none() {
        return;
    }
    let page = ctx.state.lock().unwrap().history.step(back);
    if let Some(page) = page {
        show_page(ctx, page);
    }
}

/// Пользователь переключил вкладку поиска — запомнить, чтобы вернуться на неё же.
fn remember_search_tab(ctx: &CtxRef, tab: i32) {
    if let Some(Page::Search { tab: t, .. }) = &mut ctx.state.lock().unwrap().history.current {
        *t = tab;
    }
}

fn show_page(ctx: &CtxRef, page: Page) {
    match page {
        Page::Wave => show_wave(ctx),
        Page::Liked => show_liked(ctx),
        Page::Landing { tab } => show_landing(ctx, tab),
        Page::Search { q, tab } => search(ctx, q, tab),
        Page::Entity { kind, title, nav } => {
            let nav = nav_for(ctx, &kind, nav);
            open_entity(ctx, kind, title, nav)
        }
    }
}

/// Подсветка в боковой панели для экрана из истории: плейлисты и закрепы могли
/// сдвинуться с тех пор (закрепили/открепили) — ищем по содержимому, а не по номеру.
fn nav_for(ctx: &Ctx, kind: &api::PinKind, nav: i32) -> i32 {
    let s = ctx.state.lock().unwrap();
    let playlist = |i: usize| {
        s.playlists.get(i).is_some_and(|p| &api::PinKind::Playlist { uid: p.owner_uid, kind: p.kind } == kind)
    };
    let pin = |i: usize| s.pins.get(i).is_some_and(|p| &p.kind == kind);
    if nav >= NAV_PIN_BASE {
        if pin((nav - NAV_PIN_BASE) as usize) {
            return nav;
        }
        return (0..s.pins.len()).find(|&i| pin(i)).map_or(NAV_NONE, |i| NAV_PIN_BASE + i as i32);
    }
    if nav >= 0 {
        if playlist(nav as usize) {
            return nav;
        }
        return (0..s.playlists.len()).find(|&i| playlist(i)).map_or(NAV_NONE, |i| i as i32);
    }
    nav
}

#[cfg(test)]
mod history_tests {
    use super::{History, Page};

    fn search(q: &str, tab: i32) -> Page {
        Page::Search { q: q.into(), tab }
    }

    #[test]
    fn back_and_forward_like_a_browser() {
        let mut h = History::default();
        h.visit(Page::Liked);
        h.visit(Page::Wave);
        h.visit(search("a", 0));
        assert_eq!(h.step(true), Some(Page::Wave));
        assert_eq!(h.step(true), Some(Page::Liked));
        assert_eq!(h.step(true), None);
        assert_eq!(h.step(false), Some(Page::Wave));
        // Новый экран посреди истории отрезает «вперёд».
        h.visit(search("b", 0));
        assert_eq!(h.step(false), None);
        assert_eq!(h.step(true), Some(Page::Wave));
    }

    #[test]
    fn reopening_same_page_does_not_grow_history() {
        let mut h = History::default();
        h.visit(Page::Liked);
        h.visit(search("a", 0));
        h.visit(search("a", 0));
        assert_eq!(h.step(true), Some(Page::Liked));
        assert_eq!(h.step(true), None);
    }

    #[test]
    fn search_tab_is_kept() {
        let mut h = History::default();
        h.visit(search("a", 0));
        if let Some(Page::Search { tab, .. }) = &mut h.current {
            *tab = 1;
        }
        h.visit(Page::Liked);
        assert_eq!(h.step(true), Some(search("a", 1)));
    }

    #[test]
    fn history_is_bounded() {
        let mut h = History::default();
        for i in 0..200 {
            h.visit(search(&i.to_string(), 0));
        }
        assert_eq!(h.back.len(), super::HISTORY_MAX);
    }
}

// ---------------------------------------------------------------- «Для вас и Тренды»

/// До какой стороны (в логических пикселях) ужимать обложку карточки. Карточки
/// тянутся под ширину полки (Shelf в app.slint): обычно 140–180 px, на узком окне
/// бывают и шире — тогда картинка чуть мягче, зато память не растёт.
const CARD_PX: f32 = 176.0;
/// Сколько держать загруженную страницу, прежде чем спросить сервер заново.
const LANDING_TTL: Duration = Duration::from_secs(10 * 60);
/// Сколько полок или обложек качать одновременно.
const LANDING_PARALLEL: usize = 6;

fn show_landing(ctx: &CtxRef, tab: i32) {
    let Some((api, _)) = api_of(ctx) else { return };
    let vg = begin_view(ctx, "Для вас и Тренды".into(), NAV_LANDING, false, None);
    ctx.state.lock().unwrap().landing_tab = tab;
    ui_do(ctx, move |ui| {
        ui.set_landing_mode(true);
        ui.set_landing_tab(tab);
    });
    let c = ctx.clone();
    thread::spawn(move || {
        let stale = || c.state.lock().unwrap().view_gen != vg;

        // Скелет: из памяти, если свежий, иначе с сервера.
        let cached = {
            let mut s = c.state.lock().unwrap();
            if s.landing.as_ref().is_some_and(|l| l.at.elapsed() > LANDING_TTL) {
                s.landing = None;
            }
            s.landing.as_ref().map(|l| l.tabs.clone())
        };
        let tabs = match cached {
            Some(t) => t,
            None => match api.landing() {
                Ok(t) => {
                    c.state.lock().unwrap().landing =
                        Some(LandingCache { at: Instant::now(), tabs: t.clone(), shelves: vec![None; t.len()] });
                    t
                }
                Err(e) => {
                    if !stale() {
                        set_status(&c, format!("Ошибка: {e:#}"));
                    }
                    return;
                }
            },
        };
        if stale() {
            return;
        }
        if tabs.is_empty() {
            return set_status(&c, "Здесь пока пусто".into());
        }
        let tab = (tab.max(0) as usize).min(tabs.len() - 1);
        let titles: Vec<String> = tabs.iter().map(|t| t.title.clone()).collect();
        ui_do(&c, move |ui| {
            let titles: Vec<slint::SharedString> = titles.into_iter().map(Into::into).collect();
            ui.set_landing_tabs(ModelRc::new(VecModel::from(titles)));
            ui.set_landing_tab(tab as i32);
        });

        // Полки вкладки: из памяти или все разом, по LANDING_PARALLEL запросов.
        let cached = c.state.lock().unwrap().landing.as_ref().and_then(|l| l.shelves.get(tab).cloned().flatten());
        let shelves = match cached {
            Some(s) => s,
            None => {
                let refs = &tabs[tab].shelves;
                let mut got: Vec<Option<api::Shelf>> = Vec::with_capacity(refs.len());
                for chunk in refs.chunks(LANDING_PARALLEL) {
                    if stale() {
                        return;
                    }
                    thread::scope(|sc| {
                        let hs: Vec<_> = chunk.iter().map(|r| sc.spawn(|| api.landing_shelf(r).ok())).collect();
                        got.extend(hs.into_iter().map(|h| h.join().ok().flatten()));
                    });
                }
                if got.iter().all(Option::is_none) {
                    if !stale() {
                        set_status(&c, "Не удалось загрузить подборки".into());
                    }
                    return;
                }
                let shelves: Vec<(api::ShelfRef, api::Shelf)> = refs
                    .iter()
                    .zip(got)
                    .filter_map(|(r, sh)| sh.filter(|sh| !sh.is_empty()).map(|sh| (r.clone(), sh)))
                    .collect();
                let mut s = c.state.lock().unwrap();
                if let Some(slot) = s.landing.as_mut().and_then(|l| l.shelves.get_mut(tab)) {
                    *slot = Some(shelves.clone());
                }
                shelves
            }
        };

        let liked = {
            let mut s = c.state.lock().unwrap();
            if s.view_gen != vg {
                return;
            }
            s.landing_shown = shelves.iter().map(|(_, sh)| sh.clone()).collect();
            s.liked.clone()
        };
        let api2 = api.clone();
        let c2 = c.clone();
        ui_do(&c, move |ui| {
            let mut covers = Vec::new();
            let items: Vec<ShelfItem> = shelves
                .into_iter()
                .enumerate()
                .map(|(i, (r, sh))| {
                    let cards: Vec<EntityItem> = sh
                        .cards
                        .into_iter()
                        .enumerate()
                        .map(|(j, e)| {
                            if let Some(u) = e.cover_uri {
                                covers.push(CoverJob { shelf: i, item: j, uri: u, track: false });
                            }
                            EntityItem {
                                title: e.title.into(),
                                subtitle: e.subtitle.into(),
                                round: matches!(e.kind, api::PinKind::Artist(_)),
                                cover: Image::default(),
                            }
                        })
                        .collect();
                    let tracks: Vec<TrackItem> = to_items(&sh.tracks, &liked)
                        .into_iter()
                        .enumerate()
                        .map(|(j, t)| {
                            if !t.cover_uri.is_empty() {
                                covers.push(CoverJob { shelf: i, item: j, uri: t.cover_uri.clone(), track: true });
                            }
                            TrackItem {
                                id: t.id.into(),
                                title: t.title.into(),
                                artists: t.artists.into(),
                                duration: t.duration.into(),
                                available: t.available,
                                cover_uri: t.cover_uri.into(),
                                cover: Image::default(),
                                liked: t.liked,
                                artist_links: artist_links(&t.artist_refs),
                            }
                        })
                        .collect();
                    ShelfItem {
                        title: r.title.into(),
                        subtitle: r.description.into(),
                        cards: ModelRc::new(VecModel::from(cards)),
                        tracks: ModelRc::new(VecModel::from(tracks)),
                        has_playlist: sh.playlist.is_some(),
                    }
                })
                .collect();
            ui.set_shelves(ModelRc::new(VecModel::from(items)));
            ui.set_status("".into());
            let side = (CARD_PX * ui.window().scale_factor()).ceil() as u32;
            load_card_covers(c2, api2, vg, side, covers);
        });
    });
}

/// Обложка для полки: карточки или строки треков («Премьера»).
struct CoverJob {
    shelf: usize,
    item: usize,
    uri: String,
    /// Строка трека — маленькая миниатюра (как в списке треков), а не обложка карточки.
    track: bool,
}

/// Обложки полок: сначала первые элементы каждой полки (их видно сразу),
/// потом остальные. Уход со страницы (новое поколение списка) прекращает загрузку.
fn load_card_covers(ctx: CtxRef, api: Arc<Api>, vg: u64, side: u32, mut covers: Vec<CoverJob>) {
    covers.sort_by_key(|j| (j.item >= 6, j.shelf, j.item));
    thread::spawn(move || {
        let queue = Mutex::new(covers.into_iter());
        let stale = || ctx.state.lock().unwrap().view_gen != vg;
        thread::scope(|sc| {
            for _ in 0..LANDING_PARALLEL {
                sc.spawn(|| loop {
                    let Some(job) = queue.lock().unwrap().next() else { return };
                    if stale() {
                        return;
                    }
                    let px = if job.track {
                        covers::fetch_thumb(&api, &job.uri, &stale)
                    } else {
                        covers::fetch_card(&api, &job.uri, side, &stale)
                    };
                    let Some(px) = px else { continue };
                    let c = ctx.clone();
                    let (i, j, track) = (job.shelf, job.item, job.track);
                    ui_do(&ctx, move |ui| {
                        if c.state.lock().unwrap().view_gen != vg {
                            return;
                        }
                        let Some(shelf) = ui.get_shelves().row_data(i) else { return };
                        if track {
                            if let Some(mut row) = shelf.tracks.row_data(j) {
                                row.cover = Image::from_rgba8(px);
                                shelf.tracks.set_row_data(j, row);
                            }
                        } else if let Some(mut card) = shelf.cards.row_data(j) {
                            card.cover = Image::from_rgba8(px);
                            shelf.cards.set_row_data(j, card);
                        }
                    });
                });
            }
        });
    });
}

/// Переключение вкладки «Для вас» / «Тренды»: та же страница в истории, другая вкладка.
fn choose_landing_tab(ctx: &CtxRef, tab: i32) {
    {
        let mut s = ctx.state.lock().unwrap();
        s.landing_tab = tab;
        if let Some(Page::Landing { tab: t }) = &mut s.history.current {
            *t = tab;
        }
    }
    show_landing(ctx, tab);
}

fn open_card(ctx: &CtxRef, shelf: usize, card: usize) {
    let e = ctx.state.lock().unwrap().landing_shown.get(shelf).and_then(|s| s.cards.get(card)).cloned();
    if let Some(e) = e {
        visit(ctx, Page::Entity { kind: e.kind, title: e.title, nav: NAV_NONE });
    }
}

/// Клик по заголовку полки-списка («Премьера») — открыть её плейлист целиком.
fn open_shelf_playlist(ctx: &CtxRef, shelf: usize) {
    let e = ctx.state.lock().unwrap().landing_shown.get(shelf).and_then(|s| s.playlist.clone());
    if let Some(e) = e {
        visit(ctx, Page::Entity { kind: e.kind, title: e.title, nav: NAV_NONE });
    }
}

/// Клик по треку полки: очередь — треки этой полки (как запуск обычного списка).
/// Клик по уже играющему треку — пауза/продолжение.
fn play_shelf_track(ctx: &CtxRef, shelf: usize, idx: usize) {
    let (queue, is_current) = {
        let s = ctx.state.lock().unwrap();
        let Some(tracks) = s.landing_shown.get(shelf).map(|sh| sh.tracks.clone()) else { return };
        let Some(t) = tracks.get(idx) else { return };
        let cur = s.current.and_then(|c| s.queue.get(c));
        let is_current = cur.is_some_and(|q| q.id == t.id);
        (tracks, is_current)
    };
    if is_current {
        return toggle(ctx);
    }
    {
        let mut s = ctx.state.lock().unwrap();
        s.wave_batch = None; // запуск обычного списка выключает волну
        s.wave_resume = false;
    }
    play_at(ctx, Some(queue), idx);
}

// ---------------------------------------------------------------- поиск

/// Поиск; `tab` — вкладка, которую открыть по готовности (при возврате из истории).
fn search(ctx: &CtxRef, q: String, tab: i32) {
    let Some((api, _)) = api_of(ctx) else { return };
    let vg = begin_view(ctx, format!("Поиск: {q}"), NAV_SEARCH, false, None);
    let c = ctx.clone();
    thread::spawn(move || {
        let res = api.search(&q);
        let mut s = c.state.lock().unwrap();
        if s.view_gen != vg {
            return;
        }
        let res = match res {
            Ok(r) => r,
            Err(e) => {
                drop(s);
                return set_status(&c, format!("Поиск: {e:#}"));
            }
        };
        let rows = to_items(&res.tracks, &s.liked);
        s.view = res.tracks.clone();
        let artists = entity_rows(&res.artists);
        let albums = entity_rows(&res.albums);
        let (na, nb) = (res.artists.len(), res.albums.len());
        // Миниатюры: артисты — строки 0.., альбомы — после них.
        let thumbs: Vec<(bool, usize, String)> = res
            .artists
            .iter()
            .enumerate()
            .filter_map(|(i, e)| e.cover_uri.clone().map(|u| (true, i, u)))
            .chain(res.albums.iter().enumerate().filter_map(|(i, e)| e.cover_uri.clone().map(|u| (false, i, u))))
            .collect();
        s.search = Some(res);
        drop(s);
        set_list(&c, rows);
        ui_do(&c, move |ui| {
            ui.set_search_mode(true);
            ui.set_search_tab(tab);
            ui.set_found_artists(ModelRc::new(VecModel::from(artists.into_iter().map(EntityRow::into_item).collect::<Vec<_>>())));
            ui.set_found_albums(ModelRc::new(VecModel::from(albums.into_iter().map(EntityRow::into_item).collect::<Vec<_>>())));
            ui.set_found_counts(ModelRc::new(VecModel::from(vec![0, na as i32, nb as i32])));
            ui.set_status("".into());
        });
        let stale = || c.state.lock().unwrap().view_gen != vg;
        for (is_artist, i, uri) in thumbs {
            if stale() {
                return;
            }
            let Some(px) = covers::fetch_thumb(&api, &uri, &stale) else { continue };
            ui_do(&c, move |ui| {
                let m = if is_artist { ui.get_found_artists() } else { ui.get_found_albums() };
                if let Some(mut row) = m.row_data(i) {
                    row.cover = Image::from_rgba8(px);
                    m.set_row_data(i, row);
                }
            });
        }
    });
}

/// Строка артиста/альбома без картинки — её можно передать между потоками.
struct EntityRow {
    title: String,
    subtitle: String,
    round: bool,
}

impl EntityRow {
    fn into_item(self) -> EntityItem {
        EntityItem { title: self.title.into(), subtitle: self.subtitle.into(), round: self.round, cover: Image::default() }
    }
}

fn entity_rows(list: &[api::Entity]) -> Vec<EntityRow> {
    list.iter()
        .map(|e| EntityRow {
            title: e.title.clone(),
            subtitle: e.subtitle.clone(),
            round: matches!(e.kind, api::PinKind::Artist(_)),
        })
        .collect()
}

fn open_found(ctx: &CtxRef, tab: i32, i: usize) {
    let e = {
        let s = ctx.state.lock().unwrap();
        let Some(r) = &s.search else { return };
        match tab {
            1 => r.artists.get(i).cloned(),
            2 => r.albums.get(i).cloned(),
            _ => None,
        }
    };
    if let Some(e) = e {
        visit(ctx, Page::Entity { kind: e.kind, title: e.title, nav: NAV_NONE });
    }
}

// ---------------------------------------------------------------- закрепы

fn pin_label(k: &api::PinKind) -> &'static str {
    match k {
        api::PinKind::Playlist { .. } => "Плейлист",
        api::PinKind::Album(_) => "Альбом",
        api::PinKind::Artist(_) => "Артист",
    }
}

fn load_pins(ctx: &CtxRef) {
    let Some((api, _)) = api_of(ctx) else { return };
    let c = ctx.clone();
    thread::spawn(move || match api.pins() {
        Ok(pins) => {
            c.state.lock().unwrap().pins = pins;
            show_pins(&c);
        }
        Err(e) => set_status(&c, format!("Закрепы: {e:#}")),
    });
}

/// Перерисовать закрепы в боковой панели и догрузить их обложки.
fn show_pins(ctx: &CtxRef) {
    let Some((api, _)) = api_of(ctx) else { return };
    let (rows, thumbs, gen, view_pinned) = {
        let mut s = ctx.state.lock().unwrap();
        s.pins_gen += 1;
        let rows: Vec<(String, String)> =
            s.pins.iter().map(|p| (p.title.clone(), pin_label(&p.kind).to_string())).collect();
        let thumbs: Vec<(usize, String)> =
            s.pins.iter().enumerate().filter_map(|(i, p)| p.cover_uri.clone().map(|u| (i, u))).collect();
        let vp = s.view_entity.as_ref().is_some_and(|k| s.pins.iter().any(|p| &p.kind == k));
        (rows, thumbs, s.pins_gen, vp)
    };
    ui_do(ctx, move |ui| {
        let items: Vec<PinItem> = rows
            .into_iter()
            .map(|(t, sub)| PinItem { title: t.into(), subtitle: sub.into(), cover: Image::default() })
            .collect();
        ui.set_pins(ModelRc::new(VecModel::from(items)));
        ui.set_view_pinned(view_pinned);
    });
    let c = ctx.clone();
    thread::spawn(move || {
        let stale = || c.state.lock().unwrap().pins_gen != gen;
        for (i, uri) in thumbs {
            if stale() {
                return;
            }
            let Some(px) = covers::fetch_thumb(&api, &uri, &stale) else { continue };
            ui_do(&c, move |ui| {
                let m = ui.get_pins();
                if let Some(mut row) = m.row_data(i) {
                    row.cover = Image::from_rgba8(px);
                    m.set_row_data(i, row);
                }
            });
        }
    });
}

fn open_pin(ctx: &CtxRef, i: usize) {
    let Some(p) = ctx.state.lock().unwrap().pins.get(i).cloned() else { return };
    visit(ctx, Page::Entity { kind: p.kind, title: p.title, nav: NAV_PIN_BASE + i as i32 });
}

/// Закрепить/открепить то, что сейчас открыто. Сразу в UI, при ошибке — откат.
fn toggle_view_pin(ctx: &CtxRef) {
    let (api, kind, pin, before) = {
        let mut s = ctx.state.lock().unwrap();
        let Some(api) = s.api.clone() else { return };
        let Some(kind) = s.view_entity.clone() else { return };
        let before = s.pins.clone();
        let pin = !s.pins.iter().any(|p| p.kind == kind);
        if pin {
            // Обложку и точное название сервер вернёт при следующей загрузке закрепов.
            let cover_uri = s.view.iter().find_map(|t| t.cover_uri.clone());
            let title = s.view_title.clone();
            s.pins.insert(0, api::Pin { kind: kind.clone(), title, cover_uri });
            s.pins.truncate(MAX_PINS);
        } else {
            s.pins.retain(|p| p.kind != kind);
        }
        (api, kind, pin, before)
    };
    show_pins(ctx);
    let c = ctx.clone();
    thread::spawn(move || match api.set_pin(&kind, pin) {
        Ok(()) => load_pins(&c), // подтянуть каноничный вид с сервера
        Err(e) => {
            c.state.lock().unwrap().pins = before;
            show_pins(&c);
            set_status(&c, format!("Не удалось {}: {e:#}", if pin { "закрепить" } else { "открепить" }));
        }
    });
}

// ---------------------------------------------------------------- Моя волна

fn show_wave(ctx: &CtxRef) {
    let Some((api, _)) = api_of(ctx) else { return };
    let vg = begin_view(ctx, "Моя волна".into(), NAV_WAVE, true, None);

    // Волна уже играет — просто показываем её очередь.
    {
        let mut s = ctx.state.lock().unwrap();
        if s.wave_batch.is_some() {
            s.view = s.queue.clone();
            let items = to_items(&s.view, &s.liked);
            drop(s);
            set_list(ctx, items);
            set_status(ctx, String::new());
            return;
        }
    }

    set_status(ctx, "Запускаю волну…".into());
    let c = ctx.clone();
    thread::spawn(move || {
        let batch = match api.wave_tracks(None) {
            Ok(b) => b,
            Err(e) => return set_status(&c, format!("Волна: {e:#}")),
        };
        {
            let mut s = c.state.lock().unwrap();
            if s.view_gen != vg {
                return;
            }
            s.wave_batch = Some(batch.batch_id.clone());
            s.wave_fetching = false;
            s.wave_resume = false;
            s.view = batch.tracks.clone();
        }
        let _ = api.wave_feedback("radioStarted", &batch.batch_id, None, None);
        let rows = to_items(&batch.tracks, &c.state.lock().unwrap().liked);
        set_list(&c, rows);
        set_status(&c, String::new());
        play_at(&c, Some(batch.tracks), 0);
    });
}

/// Догружает следующую порцию волны после трека `after`.
fn fetch_more_wave(ctx: &CtxRef, api: Arc<Api>, after: String) {
    let c = ctx.clone();
    thread::spawn(move || {
        let res = api.wave_tracks(Some(&after));
        let mut s = c.state.lock().unwrap();
        s.wave_fetching = false;
        if s.wave_batch.is_none() {
            return; // волну уже выключили
        }
        let batch = match res {
            Ok(b) => b,
            Err(e) => {
                drop(s);
                return set_status(&c, format!("Волна: {e:#}"));
            }
        };
        s.wave_batch = Some(batch.batch_id);
        let known: HashSet<String> = s.queue.iter().map(|t| t.id.clone()).collect();
        s.queue.extend(batch.tracks.into_iter().filter(|t| !known.contains(&t.id)));
        s.queue_dirty = true;

        // Не копим историю бесконечно.
        if let Some(cur) = s.current {
            if cur > WAVE_HISTORY_TRIM_AT {
                let cut = cur - WAVE_HISTORY_KEEP;
                s.queue.drain(..cut);
                s.current = Some(cur - cut);
            }
        }

        let resume = std::mem::take(&mut s.wave_resume).then(|| s.current.map_or(0, |c| c + 1));
        let items = s.view_is_wave.then(|| {
            s.view = s.queue.clone();
            to_items(&s.view, &s.liked)
        });
        drop(s);

        if let Some(items) = items {
            set_list(&c, items);
        }
        if let Some(next) = resume {
            play_at(&c, None, next);
        }
    });
}

// ---------------------------------------------------------------- playback

fn play_at(ctx: &CtxRef, queue: Option<Vec<Track>>, idx: usize) {
    play_at_from(ctx, queue, idx, 0.0)
}

/// Запуск трека с позиции `start` (секунды) — для продолжения прошлого сеанса.
fn play_at_from(ctx: &CtxRef, queue: Option<Vec<Track>>, idx: usize, start: f32) {
    let (api, track, gen, wave, left, fetch_after, now_liked) = {
        let mut s = ctx.state.lock().unwrap();
        s.resume_pos = None;
        // Трек, с которого уходим: для волны это skip, если он не был доигран.
        let left = match (&s.wave_batch, s.current) {
            (Some(_), Some(c)) if !s.finish_reported => s.queue.get(c).map(|t| (t.id.clone(), s.last_pos)),
            _ => None,
        };
        if let Some(q) = queue {
            s.queue = q;
            s.order.reset(); // новая очередь — новая перестановка (с этого трека)
            s.queue_dirty = true;
        }
        let Some(t) = s.queue.get(idx).cloned() else { return };
        let Some(api) = s.api.clone() else { return };
        s.current = Some(idx);
        s.gen += 1;
        s.last_pos = start;
        s.finish_reported = false;
        let wave = s.wave_batch.clone();
        let fetch_after = (wave.is_some() && !s.wave_fetching && idx + WAVE_PREFETCH_AHEAD >= s.queue.len())
            .then(|| s.queue.last().map(|t| t.id.clone()))
            .flatten();
        if fetch_after.is_some() {
            s.wave_fetching = true;
        }
        let liked = s.liked.contains(base_id(&t.id));
        (api, t, s.gen, wave, left, fetch_after, liked)
    };

    if let Some(batch) = wave {
        let (api2, tid) = (api.clone(), track.id.clone());
        thread::spawn(move || {
            if let Some((lid, pos)) = left {
                let _ = api2.wave_feedback("skip", &batch, Some(&lid), Some(pos));
            }
            let _ = api2.wave_feedback("trackStarted", &batch, Some(&tid), None);
        });
    }
    if let Some(after) = fetch_after {
        fetch_more_wave(ctx, api.clone(), after);
    }

    let (id, title, artists, dur) =
        (track.id.clone(), track.title.clone(), track.artists.clone(), track.duration_ms);
    let (artist_id, artist_first) = first_artist(&track);
    let cover_big = track.cover_uri.as_deref().map(|u| api::cover_url(u, "400x400"));
    ui_do(ctx, move |ui| {
        media::metadata(&title, &artists, cover_big.as_deref(), dur as f32 / 1000.0);
        ui.set_now_id(id.into());
        ui.set_now_liked(now_liked);
        ui.set_now_title(title.into());
        ui.set_now_artist(artists.into());
        ui.set_now_artist_id(artist_id.into());
        ui.set_now_artist_first(artist_first.into());
        ui.set_now_cover(Image::default());
        ui.set_loading(true);
        ui.set_status("".into());
        ui.set_position(start);
        ui.set_duration(dur as f32 / 1000.0);
        ui.set_pos_text(fmt_secs(start).into());
        ui.set_dur_text(fmt_ms(dur).into());
    });

    let c = ctx.clone();
    thread::spawn(move || {
        persist(&c); // новый трек (и, возможно, новая очередь) — запоминаем сразу
        let stale = || c.state.lock().unwrap().gen != gen;

        let res = api
            .stream_url(&track.id)
            .and_then(|url| api.download(&url, MAX_TRACK_BYTES, &stale));
        if stale() {
            return; // за время загрузки переключили трек — буфер просто выбрасываем
        }
        match res {
            Ok(data) => {
                let _ = c.audio.send(player::Cmd::Play { data, gen });
                if start > 0.5 {
                    let _ = c.audio.send(player::Cmd::Seek(start));
                }
                ui_do(&c, |ui| ui.set_loading(false));
            }
            Err(e) => {
                ui_do(&c, move |ui| {
                    ui.set_loading(false);
                    ui.set_status(format!("Не удалось воспроизвести: {e:#}").into());
                });
                return;
            }
        }
        load_now_cover(&c, api, track.cover_uri, gen);
    });
}

fn toggle(ctx: &CtxRef) {
    // Трек из прошлого сеанса ещё не загружен в плеер — запускаем с сохранённой позиции.
    let resume = {
        let s = ctx.state.lock().unwrap();
        s.resume_pos.zip(s.current)
    };
    if let Some((pos, idx)) = resume {
        return play_at_from(ctx, None, idx, pos);
    }
    let idle = ctx.state.lock().unwrap().current.is_none();
    if idle {
        let (q, first) = {
            let mut s = ctx.state.lock().unwrap();
            let q = s.view.clone();
            let first = s.order.first(q.len());
            (q, first)
        };
        if !q.is_empty() {
            play_at(ctx, Some(q), first);
        }
    } else {
        let _ = ctx.audio.send(player::Cmd::Toggle);
    }
}

fn seek(ctx: &CtxRef, secs: f32) {
    let playing = {
        let mut s = ctx.state.lock().unwrap();
        if s.resume_pos.is_some() {
            // Плеер ещё пуст: просто запоминаем, откуда начать.
            s.resume_pos = Some(secs);
            s.last_pos = secs;
        }
        s.playing
    };
    let _ = ctx.audio.send(player::Cmd::Seek(secs));
    ui_do(ctx, move |ui| ui.set_pos_text(fmt_secs(secs).into()));
    ui_do(ctx, move |ui| {
        ui.set_position(secs);
        media::playback(playing, secs);
    });
}

fn step(ctx: &CtxRef, delta: i64) {
    let next = next_index(&mut ctx.state.lock().unwrap(), delta, false);
    if let Some(n) = next {
        play_at(ctx, None, n);
    }
}

fn on_audio(ctx: &CtxRef, ev: player::Event) {
    match ev {
        player::Event::Progress { pos, dur } => {
            ctx.state.lock().unwrap().last_pos = pos;
            ui_do(ctx, move |ui| {
                ui.set_position(pos);
                ui.set_pos_text(fmt_secs(pos).into());
                if ui.get_duration() <= 0.0 && dur > 0.0 {
                    ui.set_duration(dur);
                    ui.set_dur_text(fmt_secs(dur).into());
                }
            })
        }
        player::Event::Playing(p) => {
            ctx.state.lock().unwrap().playing = p;
            if !p {
                let c = ctx.clone();
                thread::spawn(move || persist(&c)); // пауза — хороший момент запомнить позицию
            }
            ui_do(ctx, move |ui| {
                ui.set_playing(p);
                media::playback(p, ui.get_position());
            })
        }
        player::Event::Error(e) => ui_do(ctx, move |ui| {
            ui.set_loading(false);
            ui.set_status(e.into());
        }),
        player::Event::Finished(g) => {
            enum Next {
                Play(usize),
                WaitWave(Option<(Arc<Api>, String)>),
                End,
            }
            let (next, finished) = {
                let mut s = ctx.state.lock().unwrap();
                if s.gen != g {
                    return;
                }
                s.playing = false;
                let finished = match (&s.wave_batch, s.current.and_then(|c| s.queue.get(c))) {
                    (Some(b), Some(t)) => Some((b.clone(), t.id.clone(), s.last_pos)),
                    _ => None,
                };
                if finished.is_some() {
                    s.finish_reported = true;
                }
                let next = if let Some(n) = next_index(&mut s, 1, true) {
                    Next::Play(n)
                } else if s.wave_batch.is_some() {
                    // Порция кончилась раньше, чем пришла следующая — ждём её.
                    s.wave_resume = true;
                    let fetch = (!s.wave_fetching)
                        .then(|| s.queue.last().map(|t| t.id.clone()))
                        .flatten()
                        .zip(s.api.clone())
                        .map(|(after, api)| (api, after));
                    if fetch.is_some() {
                        s.wave_fetching = true;
                    }
                    Next::WaitWave(fetch)
                } else {
                    s.current = None;
                    Next::End
                };
                (next, finished)
            };
            if let (Some((batch, tid, pos)), Some((api, _))) = (finished, api_of(ctx)) {
                thread::spawn(move || {
                    let _ = api.wave_feedback("trackFinished", &batch, Some(&tid), Some(pos));
                });
            }
            match next {
                Next::Play(n) => play_at(ctx, None, n),
                Next::WaitWave(fetch) => {
                    if let Some((api, after)) = fetch {
                        fetch_more_wave(ctx, api, after);
                    }
                }
                Next::End => ui_do(ctx, |ui| {
                    ui.set_playing(false);
                    media::stopped();
                }),
            }
        }
    }
}
