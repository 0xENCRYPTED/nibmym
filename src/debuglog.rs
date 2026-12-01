//! Диагностический лог окна: включается переменной окружения `NIBMYM_DEBUG=1`.
//!
//! Пишет в `%LOCALAPPDATA%\nibmym\debug.log` (файл пересоздаётся при каждом запуске)
//! события winit (мышь, фокус, перемещение, масштаб, размер) и действия тайтлбара.
//! Без переменной ничего не делает и ничего не пишет.

use std::fs::File;
use std::io::Write;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

static LOG: OnceLock<Option<Mutex<(File, Instant)>>> = OnceLock::new();

fn log_file() -> &'static Option<Mutex<(File, Instant)>> {
    LOG.get_or_init(|| {
        std::env::var_os("NIBMYM_DEBUG")?;
        let dir = dirs::cache_dir()?.join("nibmym");
        let _ = std::fs::create_dir_all(&dir);
        let f = File::create(dir.join("debug.log")).ok()?;
        Some(Mutex::new((f, Instant::now())))
    })
}

pub fn enabled() -> bool {
    log_file().is_some()
}

pub fn log(msg: impl AsRef<str>) {
    if let Some(m) = log_file() {
        if let Ok(mut g) = m.lock() {
            let t = g.1.elapsed().as_secs_f32();
            let _ = writeln!(g.0, "{t:9.3}  {}", msg.as_ref());
            let _ = g.0.flush();
        }
    }
}
