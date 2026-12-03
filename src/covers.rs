//! Обложки в списке треков — с жёстким потолком памяти.
//!
//! * Грузятся только строки на экране плюс запас `MARGIN` сверху и снизу.
//! * Строкам, ушедшим из этого окна, ставится пустая картинка: модель не держит память.
//! * Кэш распакованных миниатюр — LRU на `CACHE_CAP` штук (~22 КБ каждая, ≈4,5 МБ максимум).
//!   Треки одного альбома делят одну запись (ключ — адрес обложки).
//! * Каждый новый запрос отменяет предыдущий: при быстрой прокрутке недокачанное бросается.
//!
//! Кэш живёт в потоке загрузчика; в модель уходят клоны `SharedPixelBuffer` —
//! это счётчик ссылок, а не копия пикселей.

use crate::api::{self, Api};
use crate::{AppWindow, TrackItem};
use slint::{Image, Model, Rgba8Pixel, SharedPixelBuffer, Weak};
use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

type Px = SharedPixelBuffer<Rgba8Pixel>;

/// Сколько строк сверх видимых держать с обложками.
const MARGIN: usize = 20;
/// Сколько строк считать видимыми, пока список ещё не сообщил свой размер.
const DEFAULT_VISIBLE: usize = 20;
const CACHE_CAP: usize = 200;
/// Квадрат в строке — 36 px; 75×75 хватает и для масштаба 200 %.
const THUMB: &str = "75x75";
const THUMB_FALLBACK: &str = "100x100";
const MAX_THUMB_BYTES: usize = 512 << 10;
const MAX_THUMB_SIDE: u32 = 96;

struct Request {
    api: Arc<Api>,
    /// (индекс строки, адрес обложки) — в порядке приоритета: сначала видимые.
    items: Vec<(usize, String)>,
}

pub struct Shared {
    pending: Mutex<Option<Request>>,
    cv: Condvar,
    seq: AtomicU64,
}

pub fn start(ui: Weak<AppWindow>) -> Arc<Shared> {
    let shared = Arc::new(Shared { pending: Mutex::new(None), cv: Condvar::new(), seq: AtomicU64::new(0) });
    let sh = shared.clone();
    thread::Builder::new()
        .name("covers".into())
        .spawn(move || run(sh, ui))
        .expect("не удалось запустить загрузчик обложек");
    shared
}

fn run(sh: Arc<Shared>, ui: Weak<AppWindow>) {
    let mut cache = Lru::default();
    loop {
        let (req, my_seq) = {
            let mut g = sh.pending.lock().unwrap();
            while g.is_none() {
                g = sh.cv.wait(g).unwrap();
            }
            (g.take().unwrap(), sh.seq.load(Ordering::SeqCst))
        };
        let stale = || sh.seq.load(Ordering::SeqCst) != my_seq;
        for (idx, uri) in req.items {
            if stale() {
                break; // пришёл более новый запрос — начинаем с него
            }
            let px = match cache.get(&uri) {
                Some(px) => px,
                None => {
                    let Some(px) = fetch_thumb(&req.api, &uri, &stale) else { continue };
                    cache.put(uri.clone(), px.clone());
                    px
                }
            };
            let _ = ui.upgrade_in_event_loop(move |ui| deliver(&ui, idx, &uri, px));
        }
    }
}

/// Одна миниатюра. Некоторые обложки (например, «Мне нравится» у плейлистов)
/// не отдаются в 75×75 (404) — тогда берём 100×100 и уменьшаем при распаковке.
/// Сначала смотрим дисковый кэш (`cache.rs`), в сеть — только если там нет.
pub fn fetch_thumb(api: &Api, uri: &str, cancelled: &dyn Fn() -> bool) -> Option<Px> {
    for size in [THUMB, THUMB_FALLBACK] {
        if let Some(bytes) = crate::cache::read_cover(uri, size) {
            match decode(&bytes) {
                Some(px) => return Some(px),
                None => crate::cache::drop_cover(uri, size), // битый файл — скачаем заново
            }
        }
    }
    for size in [THUMB, THUMB_FALLBACK] {
        if cancelled() {
            return None;
        }
        if let Ok(bytes) = api.download(&api::cover_url(uri, size), MAX_THUMB_BYTES, cancelled) {
            let px = decode(&bytes);
            if px.is_some() {
                crate::cache::write_cover(uri, size, &bytes);
            }
            return px;
        }
    }
    None
}

/// Обложка карточки на странице «Для вас и Тренды». Качаем 200×200 (дисковый кэш
/// тот же) и сразу ужимаем до `side` пикселей — размера карточки с учётом масштаба
/// экрана: в памяти держим не больше, чем видно.
pub fn fetch_card(api: &Api, uri: &str, side: u32, cancelled: &dyn Fn() -> bool) -> Option<Px> {
    const SIZE: &str = "200x200";
    if let Some(bytes) = crate::cache::read_cover(uri, SIZE) {
        match decode_to(&bytes, side) {
            Some(px) => return Some(px),
            None => crate::cache::drop_cover(uri, SIZE),
        }
    }
    let bytes = api.download(&api::cover_url(uri, SIZE), MAX_THUMB_BYTES, cancelled).ok()?;
    let px = decode_to(&bytes, side)?;
    crate::cache::write_cover(uri, SIZE, &bytes);
    Some(px)
}

fn decode(bytes: &[u8]) -> Option<Px> {
    decode_to(bytes, MAX_THUMB_SIDE)
}

fn decode_to(bytes: &[u8], side: u32) -> Option<Px> {
    let mut img = image::load_from_memory(bytes).ok()?;
    if img.width() > side || img.height() > side {
        img = img.thumbnail(side, side);
    }
    let rgba = img.to_rgba8();
    Some(Px::clone_from_slice(rgba.as_raw(), rgba.width(), rgba.height()))
}

#[derive(Default)]
struct Lru {
    map: HashMap<String, Px>,
    order: VecDeque<String>,
}

impl Lru {
    fn get(&mut self, k: &str) -> Option<Px> {
        let px = self.map.get(k)?.clone();
        if let Some(pos) = self.order.iter().position(|x| x == k) {
            let key = self.order.remove(pos).unwrap();
            self.order.push_back(key);
        }
        Some(px)
    }
    fn put(&mut self, k: String, v: Px) {
        if self.map.insert(k.clone(), v).is_none() {
            self.order.push_back(k);
        }
        while self.order.len() > CACHE_CAP {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
            }
        }
    }
}

// ------------------------------------------------------------ UI-поток

thread_local! {
    /// (первая видимая строка, сколько видно) — из последней прокрутки.
    static VIEW: Cell<(usize, usize)> = const { Cell::new((0, DEFAULT_VISIBLE)) };
    /// Диапазон строк, у которых сейчас может стоять обложка.
    static APPLIED: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
}

/// Список прокрутили или изменился его размер.
pub fn scrolled(ui: &AppWindow, sh: &Shared, api: Option<Arc<Api>>, first: f32, visible: f32) {
    let first = first.max(0.0).floor() as usize;
    let visible = (visible.max(1.0).ceil() as usize + 1).max(1);
    VIEW.with(|v| v.set((first, visible)));
    refresh(ui, sh, api);
}

/// В UI поставили новую модель списка: в ней обложек ещё нет.
pub fn list_replaced(ui: &AppWindow, sh: &Shared, api: Option<Arc<Api>>) {
    APPLIED.with(|a| a.set((0, 0)));
    refresh(ui, sh, api);
}

fn refresh(ui: &AppWindow, sh: &Shared, api: Option<Arc<Api>>) {
    let model = ui.get_tracks();
    let n = model.row_count();
    let (first, visible) = VIEW.with(|v| v.get());
    let first = first.min(n);
    let vis_end = (first + visible).min(n);
    let lo = first.saturating_sub(MARGIN);
    let hi = (vis_end + MARGIN).min(n);

    // Освобождаем строки, которые вышли из окна.
    let (alo, ahi) = APPLIED.with(|a| a.get());
    for i in alo..ahi.min(n) {
        if i >= lo && i < hi {
            continue;
        }
        if let Some(mut row) = model.row_data(i) {
            if row.cover.size().width > 0 {
                row.cover = Image::default();
                model.set_row_data(i, row);
            }
        }
    }
    APPLIED.with(|a| a.set((lo, hi)));

    let Some(api) = api else { return };
    let mut items = Vec::new();
    let want = |row: &TrackItem| row.cover.size().width == 0 && !row.cover_uri.is_empty();
    for i in (first..vis_end).chain(lo..first).chain(vis_end..hi) {
        if let Some(row) = model.row_data(i) {
            if want(&row) {
                items.push((i, row.cover_uri.to_string()));
            }
        }
    }
    // Даже пустой запрос нужен: он отменяет устаревшую загрузку.
    *sh.pending.lock().unwrap() = Some(Request { api, items });
    sh.seq.fetch_add(1, Ordering::SeqCst);
    sh.cv.notify_one();
}

fn deliver(ui: &AppWindow, idx: usize, uri: &str, px: Px) {
    let (lo, hi) = APPLIED.with(|a| a.get());
    if idx < lo || idx >= hi {
        return; // строка уже ушла с экрана
    }
    let model = ui.get_tracks();
    if let Some(mut row) = model.row_data(idx) {
        // Тот же адрес в той же строке — значит, список не подменили, пока грузили.
        if row.cover_uri.as_str() == uri {
            row.cover = Image::from_rgba8(px);
            model.set_row_data(idx, row);
        }
    }
}
