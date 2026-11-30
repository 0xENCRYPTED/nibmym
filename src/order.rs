//! Порядок воспроизведения: перемешивание и повтор.
//!
//! Очередь сама не переставляется (список на экране остаётся как есть) —
//! при перемешивании хранится отдельная перестановка индексов.

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum Repeat {
    #[default]
    Off,
    /// Повтор очереди.
    All,
    /// Повтор текущего трека.
    One,
}

impl Repeat {
    /// Кнопка повтора перебирает: выкл → вся очередь → один трек → выкл.
    pub fn cycle(self) -> Self {
        match self {
            Repeat::Off => Repeat::All,
            Repeat::All => Repeat::One,
            Repeat::One => Repeat::Off,
        }
    }
    pub fn as_int(self) -> i32 {
        self as i32
    }
    pub fn from_int(v: i32) -> Self {
        match v {
            1 => Repeat::All,
            2 => Repeat::One,
            _ => Repeat::Off,
        }
    }
}

#[derive(Default)]
pub struct Order {
    pub shuffle: bool,
    pub repeat: Repeat,
    /// Перестановка индексов очереди (только при shuffle).
    perm: Vec<usize>,
    rng: u64,
}

impl Order {
    /// Очередь заменили — старая перестановка больше не годится.
    pub fn reset(&mut self) {
        self.perm.clear();
    }

    pub fn set_shuffle(&mut self, on: bool, len: usize, current: Option<usize>) {
        self.shuffle = on;
        if on {
            self.rebuild(len, current);
        } else {
            self.perm.clear();
        }
    }

    /// С какого трека начинать, когда очередь запускают кнопкой ▶.
    pub fn first(&mut self, len: usize) -> usize {
        if self.shuffle && len > 0 {
            self.rebuild(len, None);
            self.perm[0]
        } else {
            0
        }
    }

    /// Следующий индекс после `current` в направлении `delta` (±1).
    /// `auto` — трек доигран сам (тогда работает повтор одного трека).
    /// `None` — дальше играть нечего.
    pub fn step(&mut self, len: usize, current: usize, delta: i64, auto: bool) -> Option<usize> {
        if len == 0 || current >= len {
            return None;
        }
        if auto && self.repeat == Repeat::One {
            return Some(current);
        }
        let wrap = self.repeat != Repeat::Off;
        if !self.shuffle {
            let n = current as i64 + delta;
            if n >= 0 && (n as usize) < len {
                return Some(n as usize);
            }
            return wrap.then(|| if delta > 0 { 0 } else { len - 1 });
        }

        if self.perm.len() != len {
            self.rebuild(len, Some(current));
        }
        let pos = self.perm.iter().position(|&i| i == current)?;
        let np = pos as i64 + delta;
        if np >= 0 && (np as usize) < len {
            return Some(self.perm[np as usize]);
        }
        if delta > 0 && wrap {
            // Круг пройден — новый порядок, но не начинаем с только что сыгранного трека.
            self.rebuild(len, None);
            if len > 1 && self.perm[0] == current {
                self.perm.swap(0, 1);
            }
            return Some(self.perm[0]);
        }
        None
    }

    /// Новая случайная перестановка; `first` (если задан) ставится в начало.
    fn rebuild(&mut self, len: usize, first: Option<usize>) {
        self.perm = (0..len).collect();
        for i in (1..len).rev() {
            let j = (self.next_rand() % (i as u64 + 1)) as usize;
            self.perm.swap(i, j);
        }
        if let Some(f) = first.filter(|&f| f < len) {
            if let Some(p) = self.perm.iter().position(|&i| i == f) {
                self.perm.swap(0, p);
            }
        }
    }

    /// xorshift64: для перемешивания плейлиста криптостойкость не нужна.
    fn next_rand(&mut self) -> u64 {
        if self.rng == 0 {
            let t = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0x9E37_79B9_7F4A_7C15);
            self.rng = t | 1;
        }
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        x
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn order(shuffle: bool, repeat: Repeat) -> Order {
        let mut o = Order { repeat, rng: 42, ..Default::default() };
        o.shuffle = shuffle;
        o
    }

    #[test]
    fn linear_stops_at_end_without_repeat() {
        let mut o = order(false, Repeat::Off);
        assert_eq!(o.step(3, 0, 1, true), Some(1));
        assert_eq!(o.step(3, 2, 1, true), None);
        assert_eq!(o.step(3, 0, -1, false), None);
    }

    #[test]
    fn repeat_all_wraps_both_ways() {
        let mut o = order(false, Repeat::All);
        assert_eq!(o.step(3, 2, 1, true), Some(0));
        assert_eq!(o.step(3, 0, -1, false), Some(2));
    }

    #[test]
    fn repeat_one_replays_only_on_auto() {
        let mut o = order(false, Repeat::One);
        assert_eq!(o.step(5, 3, 1, true), Some(3));
        assert_eq!(o.step(5, 3, 1, false), Some(4), "кнопка «вперёд» всё равно переключает");
    }

    #[test]
    fn shuffle_visits_every_track_once_then_stops() {
        let mut o = order(true, Repeat::Off);
        let len = 50;
        let mut cur = 7;
        let mut seen = HashSet::from([cur]);
        while let Some(n) = o.step(len, cur, 1, true) {
            assert!(seen.insert(n), "трек {n} повторился до конца круга");
            cur = n;
        }
        assert_eq!(seen.len(), len);
    }

    #[test]
    fn shuffle_starts_from_current_track() {
        let mut o = order(true, Repeat::Off);
        o.set_shuffle(true, 10, Some(4));
        assert_eq!(o.step(10, 4, -1, false), None, "текущий трек — первый в перестановке");
    }

    #[test]
    fn shuffle_prev_returns_previous_track() {
        let mut o = order(true, Repeat::Off);
        let a = 2;
        let b = o.step(10, a, 1, false).unwrap();
        assert_eq!(o.step(10, b, -1, false), Some(a));
    }

    #[test]
    fn shuffle_repeat_all_reshuffles_without_immediate_repeat() {
        let mut o = order(true, Repeat::All);
        let len = 4;
        let mut cur = 0;
        for _ in 0..len - 1 {
            cur = o.step(len, cur, 1, true).unwrap();
        }
        let next = o.step(len, cur, 1, true).unwrap();
        assert_ne!(next, cur, "новый круг не начинается с только что сыгранного");
    }

    #[test]
    fn queue_change_rebuilds_permutation() {
        let mut o = order(true, Repeat::Off);
        o.set_shuffle(true, 5, Some(0));
        // Очередь выросла (например, догрузили волну) — перестановка пересобирается.
        let n = o.step(8, 0, 1, true).unwrap();
        assert!(n < 8);
    }

    #[test]
    fn empty_or_invalid_queue() {
        let mut o = order(true, Repeat::All);
        assert_eq!(o.step(0, 0, 1, true), None);
        assert_eq!(o.step(3, 5, 1, true), None);
    }

    #[test]
    fn repeat_cycles() {
        assert_eq!(Repeat::Off.cycle(), Repeat::All);
        assert_eq!(Repeat::All.cycle(), Repeat::One);
        assert_eq!(Repeat::One.cycle(), Repeat::Off);
        for r in [Repeat::Off, Repeat::All, Repeat::One] {
            assert_eq!(Repeat::from_int(r.as_int()), r);
        }
    }
}
