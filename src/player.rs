//! Аудио-поток: владеет устройством вывода и единственным Sink.
//!
//! Память: в каждый момент жив ровно один буфер трека. При смене трека старый
//! Sink уничтожается (вместе с декодером и Vec<u8>), прежде чем создаётся новый —
//! в отличие от официального клиента, где Blob-URL каждого трека живёт до перезапуска.

use rodio::{Decoder, OutputStream, Sink, Source};
use std::io::Cursor;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

pub enum Cmd {
    Play { data: Vec<u8>, gen: u64 },
    Toggle,
    Seek(f32),
    Volume(f32),
    Stop,
}

pub enum Event {
    Progress { pos: f32, dur: f32 },
    Playing(bool),
    Finished(u64),
    Error(String),
}

pub fn spawn(on_event: impl Fn(Event) + Send + 'static) -> mpsc::Sender<Cmd> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("audio".into())
        .spawn(move || run(rx, on_event))
        .expect("не удалось запустить аудио-поток");
    tx
}

fn run(rx: mpsc::Receiver<Cmd>, on_event: impl Fn(Event)) {
    let (_stream, handle) = match OutputStream::try_default() {
        Ok(x) => x,
        Err(e) => {
            on_event(Event::Error(format!("Нет аудиоустройства: {e}")));
            return;
        }
    };
    let mut sink: Option<Sink> = None;
    let mut gen = 0u64;
    let mut dur = 0f32;
    let mut volume = 0.8f32;

    loop {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(Cmd::Play { data, gen: g }) => {
                // Сначала освобождаем предыдущий трек.
                sink = None;
                match Decoder::new(Cursor::new(data)) {
                    Ok(dec) => {
                        dur = dec.total_duration().map(|d| d.as_secs_f32()).unwrap_or(0.0);
                        match Sink::try_new(&handle) {
                            Ok(s) => {
                                s.set_volume(volume);
                                s.append(dec);
                                sink = Some(s);
                                gen = g;
                                on_event(Event::Playing(true));
                            }
                            Err(e) => on_event(Event::Error(format!("Аудио: {e}"))),
                        }
                    }
                    Err(e) => on_event(Event::Error(format!("Не удалось декодировать трек: {e}"))),
                }
            }
            Ok(Cmd::Toggle) => {
                if let Some(s) = &sink {
                    if s.is_paused() {
                        s.play()
                    } else {
                        s.pause()
                    }
                    on_event(Event::Playing(!s.is_paused()));
                }
            }
            Ok(Cmd::Seek(t)) => {
                if let Some(s) = &sink {
                    if let Err(e) = s.try_seek(Duration::from_secs_f32(t.max(0.0))) {
                        on_event(Event::Error(format!("Перемотка недоступна: {e}")));
                    }
                }
            }
            Ok(Cmd::Volume(v)) => {
                volume = v.clamp(0.0, 1.0);
                if let Some(s) = &sink {
                    s.set_volume(volume)
                }
            }
            Ok(Cmd::Stop) => {
                sink = None;
                on_event(Event::Playing(false));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        if let Some(s) = &sink {
            if s.empty() {
                sink = None; // трек доигран — буфер освобождается немедленно
                on_event(Event::Finished(gen));
            } else {
                on_event(Event::Progress { pos: s.get_pos().as_secs_f32(), dur });
            }
        }
    }
}
