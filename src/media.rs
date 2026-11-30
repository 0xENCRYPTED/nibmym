//! Медиаклавиши и системная плашка Windows (SMTC) через souvlaki.
//!
//! `MediaControls` живёт в UI-потоке (thread_local): все обновления метаданных
//! делаются из замыканий, которые и так выполняются в цикле событий Slint.

use souvlaki::{MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig};
use std::cell::RefCell;
use std::ffi::c_void;
use std::time::Duration;

thread_local! {
    static CONTROLS: RefCell<Option<MediaControls>> = const { RefCell::new(None) };
}

pub fn init(hwnd: *mut c_void, handler: impl Fn(MediaControlEvent) + Send + 'static) -> Result<(), String> {
    let mut mc = MediaControls::new(PlatformConfig {
        display_name: "nibmym",
        dbus_name: "nibmym",
        hwnd: Some(hwnd),
    })
    .map_err(|e| format!("{e:?}"))?;
    mc.attach(handler).map_err(|e| format!("{e:?}"))?;
    CONTROLS.with(|c| *c.borrow_mut() = Some(mc));
    Ok(())
}

fn with(f: impl FnOnce(&mut MediaControls)) {
    CONTROLS.with(|c| {
        if let Some(mc) = c.borrow_mut().as_mut() {
            f(mc)
        }
    })
}

pub fn metadata(title: &str, artist: &str, cover_url: Option<&str>, duration_secs: f32) {
    with(|mc| {
        let _ = mc.set_metadata(MediaMetadata {
            title: Some(title),
            artist: Some(artist),
            cover_url,
            duration: (duration_secs > 0.0).then(|| Duration::from_secs_f32(duration_secs)),
            ..Default::default()
        });
    })
}

pub fn playback(playing: bool, pos_secs: f32) {
    with(|mc| {
        let progress = Some(MediaPosition(Duration::from_secs_f32(pos_secs.max(0.0))));
        let _ = mc.set_playback(if playing {
            MediaPlayback::Playing { progress }
        } else {
            MediaPlayback::Paused { progress }
        });
    })
}

pub fn stopped() {
    with(|mc| {
        let _ = mc.set_playback(MediaPlayback::Stopped);
    })
}
