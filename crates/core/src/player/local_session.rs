//! Локальная очередь. На диск попадают только ссылки на треки, без токена и адресов аудио.
//! При запуске актуальные данные и доступность запрашиваются через обычный API.
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::queue::{ListPlay, QueueState};
use super::{After, Repeat, Source};
use crate::api::{Api, Track};
use crate::config::{log, write_private, SessionMode};
use super::wave_session::{resolve_playing, Resume};
use crate::api::ynison;

const VERSION: u8 = 1;
const INTERVAL: Duration = Duration::from_secs(10);
const MAX_BYTES: u64 = 16 * 1024 * 1024;

// Индекс относится к вхождению, а не к id. В списке могут быть дубликаты,
// а добавленные вручную треки не входят в исходный список.
#[derive(Serialize, Deserialize)]
struct Row(String, usize, String);

impl From<&Track> for Row {
    fn from(t: &Track) -> Self {
        Self(t.id.clone(), t.queue_index, t.batch_id.clone())
    }
}

impl Row {
    fn resolve(&self, tracks: &HashMap<String, Track>) -> Option<Track> {
        let mut t = tracks.get(&self.0)?.clone();
        t.queue_index = self.1;
        t.batch_id.clone_from(&self.2);
        Some(t)
    }
}

#[derive(Serialize, Deserialize)]
struct List {
    all: Vec<Row>,
    deferred: Vec<Row>,
    after: After,
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    version: u8,
    #[serde(default)]
    played_at_ms: u64,
    uid: String,
    source: Source,
    list: Option<List>,
    current: Row,
    position_ms: u64,
    queue: Vec<Row>,
    history: Vec<Row>,
    list_history: usize,
    returned: usize,
    repeat: Repeat,
    shuffle: bool,
}

impl Snapshot {
    fn capture(uid: &str, q: &QueueState, position_ms: u64) -> Option<Self> {
        let current = q.current.as_ref()?;
        if uid.is_empty() || q.list.is_some() != q.source.station().is_none() {
            return None;
        }
        Some(Self {
            version: VERSION,
            played_at_ms: now_ms(),
            uid: uid.to_owned(),
            source: q.source.clone(),
            list: q.list.as_ref().map(|l| List {
                all: l.all.iter().map(Row::from).collect(),
                deferred: l.deferred.iter().map(Row::from).collect(),
                after: l.after.clone(),
            }),
            current: current.into(),
            position_ms,
            queue: q.queue.iter().map(Row::from).collect(),
            history: q.history.iter().map(Row::from).collect(),
            list_history: q.list_history.min(q.history.len()),
            returned: q.returned.min(q.queue.len()),
            repeat: q.repeat,
            shuffle: q.shuffle,
        })
    }

    fn read(path: &Path, uid: &str) -> Option<Self> {
        if uid.is_empty() || path.metadata().ok()?.len() > MAX_BYTES {
            return None;
        }
        let mut s: Self = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        // Первые версии session.json не содержали времени события.
        if s.played_at_ms == 0 {
            s.played_at_ms = path.metadata().ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as u64;
        }
        (s.version == VERSION && s.uid == uid && !s.current.0.is_empty()
            && s.list.is_some() == s.source.station().is_none()
            && s.list_history <= s.history.len() && s.returned <= s.queue.len()).then_some(s)
    }

    fn write(&self, path: &Path) -> std::io::Result<()> {
        let data = serde_json::to_vec(self).map_err(std::io::Error::other)?;
        if data.len() as u64 > MAX_BYTES {
            return Err(std::io::Error::other("очередь слишком большая"));
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        write_private(&tmp, &data)?;
        std::fs::rename(tmp, path)
    }

    fn ids(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        std::iter::once(&self.current).chain(&self.queue).chain(&self.history)
            .chain(self.list.iter().flat_map(|l| l.all.iter().chain(&l.deferred)))
            .map(|row| &row.0).filter(|id| seen.insert(*id)).cloned().collect()
    }

    fn restore(self, tracks: Vec<Track>, allow_explicit: bool) -> Option<(QueueState, f32)> {
        let by_id: HashMap<_, _> = tracks.into_iter().map(|t| (t.id.clone(), t)).collect();
        let resolve = |r: &Row| r.resolve(&by_id);
        let allowed = |t: &Track| allow_explicit || !t.explicit;
        let current = resolve(&self.current).filter(allowed)?;
        let position = self.position_ms.min(current.duration_ms.saturating_sub(1)) as f32 / 1000.0;
        // API может пропустить недоступные записи. Пересчитываем границы истории и очереди.
        let list_history = self.history.iter().rev().take(self.list_history).filter_map(resolve).count();
        let returned = self.queue.iter().take(self.returned).filter_map(resolve).filter(allowed).count();
        let list = if let Some(l) = self.list {
            let all: Vec<_> = l.all.iter().filter_map(resolve).collect();
            if all.is_empty() {
                return None;
            }
            Some(ListPlay { all, deferred: l.deferred.iter().filter_map(resolve).collect(), after: l.after })
        } else {
            None
        };
        let q = QueueState {
            source: self.source,
            list,
            current: Some(current),
            history: self.history.iter().filter_map(resolve).collect(),
            queue: self.queue.iter().filter_map(resolve).filter(allowed).collect(),
            list_history,
            returned,
            repeat: self.repeat,
            shuffle: self.shuffle,
        };
        Some((q, position))
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

pub(super) enum Startup {
    Local(Box<QueueState>, f32, u64),
    Cloud(Resume, u64),
    Ask { local: Box<Startup>, cloud: Resume, at: u64 },
    Empty,
}

fn newer(local: u64, at: u64, writer: &str, device: &str) -> bool {
    at > local && writer != device && at <= now_ms().saturating_add(300_000)
}

/// Читаем Ynison параллельно с метаданными локальной очереди. Закрытый канал
/// отбрасывает запоздалый ответ, если восстановились из файла по таймауту.
pub(super) fn load(path: &Path, uid: &str, api: &Api, mode: SessionMode) -> Startup {
    let saved = Snapshot::read(path, uid);
    let lookup = (mode != SessionMode::Local).then(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        let token = api.token().to_owned();
        thread::spawn(move || {
            let device = ynison::device_id();
            let reply = ynison::last_played(&token, &device);
            let _ = tx.send((device, reply));
        });
        rx
    });
    let local = saved.and_then(|s| {
        let at = s.played_at_ms;
        let tracks = api.tracks(&s.ids()).ok()?;
        let (q, pos) = s.restore(tracks, crate::api::allow_explicit())?;
        Some(Startup::Local(Box::new(q), pos, at))
    }).unwrap_or(Startup::Empty);
    let Some(rx) = lookup else { return local };
    let wait = if matches!(local, Startup::Empty) { 15 } else { 4 };
    let Ok((device, Ok((p, at, writer)))) = rx.recv_timeout(Duration::from_secs(wait)) else { return local };
    if let Startup::Local(_, _, saved_at) = &local {
        if !newer(*saved_at, at, &writer, &device) {
            return local;
        }
    }
    let Ok(Some(mut cloud)) = resolve_playing(api, p) else { return local };
    let Some(track) = cloud.tracks.get(cloud.index) else { return local };
    if (!crate::api::allow_explicit() && track.explicit)
        || (track.duration_ms > 0 && cloud.position >= track.duration_ms as f32 / 1000.0)
    {
        return local;
    }
    cloud.position = cloud.position.max(0.0);
    let at = at.min(now_ms());
    if mode == SessionMode::Ask && !matches!(local, Startup::Empty) {
        Startup::Ask { local: Box::new(local), cloud, at }
    } else {
        Startup::Cloud(cloud, at)
    }
}

/// Запись идёт отдельно от звука и сетевых задач. Не копим очередь снимков:
/// если диск занят, на следующем такте сохраняем самое свежее состояние.
pub(super) struct Store {
    pub path: PathBuf,
    writer: Option<JoinHandle<()>>,
    last: Option<(u64, bool, Instant)>,
    pub dirty: bool,
    /// Не освежаем старую сессию просто из-за запуска/выхода на паузе.
    pub paused_at: Option<u64>,
}

impl Store {
    pub fn new(path: PathBuf) -> Self {
        Self { path, writer: None, last: None, dirty: false, paused_at: None }
    }

    pub fn flush(&mut self) {
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }

    pub fn clear(&mut self) {
        self.flush();
        self.last = None;
        self.paused_at = None;
        self.dirty = false;
        for path in [&self.path, &self.path.with_extension("json.tmp")] {
            if let Err(e) = std::fs::remove_file(path) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    log(format!("удаление сессии: {e}"));
                }
            }
        }
    }

    pub fn checkpoint(&mut self, uid: &str, q: &QueueState, gen: u64, paused: bool, position_ms: u64) {
        if !self.dirty && self.last.is_some_and(|(g, p, at)| g == gen && p == paused && (paused || at.elapsed() < INTERVAL)) {
            return;
        }
        if self.writer.as_ref().is_some_and(|w| !w.is_finished()) {
            return;
        }
        let Some(mut snapshot) = Snapshot::capture(uid, q, position_ms) else { return };
        if paused {
            snapshot.played_at_ms = *self.paused_at.get_or_insert(snapshot.played_at_ms);
        } else {
            self.paused_at = None;
        }
        let path = self.path.clone();
        self.writer = Some(thread::spawn(move || {
            if let Err(e) = snapshot.write(&path) {
                log(format!("сохранение сессии: {e}"));
            }
        }));
        self.dirty = false;
        self.last = Some((gen, paused, Instant::now()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::player::ListKind;

    #[test]
    fn only_a_newer_foreign_status_can_replace_local_queue() {
        assert!(newer(10, 11, "phone", "pc"));
        assert!(newer(10, 11, "pc", "phone"));
        assert!(!newer(10, 11, "pc", "pc"));
        assert!(!newer(10, 10, "phone", "pc"));
        assert!(!newer(10, 9, "phone", "pc"));
        assert!(!newer(10, 0, "phone", "pc"));
        assert!(!newer(10, u64::MAX, "phone", "pc"));
    }

    #[test]
    fn opening_and_closing_a_paused_track_preserves_event_time() {
        let path = std::env::temp_dir().join(format!("yamusic-session-{}-clock.json", std::process::id()));
        let mut store = Store::new(path.clone());
        store.paused_at = Some(12345);
        for _ in 0..2 {
            store.dirty = true;
            store.checkpoint("42", &playlist(), 1, true, 600);
            store.flush();
            assert_eq!(Snapshot::read(&path, "42").unwrap().played_at_ms, 12345);
        }
        store.checkpoint("42", &playlist(), 1, false, 700);
        store.flush();
        assert!(Snapshot::read(&path, "42").unwrap().played_at_ms > 12345);
        store.clear();
    }

    fn track(id: u64) -> Track {
        crate::api::parse_track(&serde_json::json!({"id": id, "title": "test", "durationMs": 90000})).unwrap()
    }

    fn playlist() -> QueueState {
        let mut q = QueueState {
            source: Source::List { kind: ListKind::Playlist, id: "1:2".into(), title: "Тест".into() },
            repeat: Repeat::All,
            ..Default::default()
        };
        q.prepare_play_list(vec![track(1), track(2), track(1)], 0, After::Wave(Source::Wave));
        q.current = q.queue.pop_front();
        q.push_current_to_history();
        q.current = q.queue.pop_front();
        q.enqueue(vec![track(3)], true);
        q.shuffle = true;
        q
    }

    #[test]
    fn list_round_trip_preserves_duplicates_manual_entries_and_history() {
        let saved = Snapshot::capture("42", &playlist(), 12345).unwrap();
        assert_eq!(saved.ids(), ["2", "3", "1"]);
        let bytes = serde_json::to_vec(&saved).unwrap();
        let saved: Snapshot = serde_json::from_slice(&bytes).unwrap();
        let (mut q, pos) = saved.restore(vec![track(3), track(1), track(2)], true).unwrap();
        assert_eq!(pos, 12.345);
        assert!(q.shuffle);
        assert_eq!(q.repeat, Repeat::All);
        assert_eq!(q.current.as_ref().unwrap().queue_index, 1);
        assert_eq!(q.queue[0].queue_index, usize::MAX);
        assert_eq!(q.queue[1].queue_index, 2);
        let list = q.list.as_ref().unwrap();
        assert_eq!(list.all.len(), 3);
        assert!(matches!(list.after, After::Wave(Source::Wave)));
        assert_eq!(q.pop_prev().unwrap().queue_index, 0);
        assert_eq!(q.queue[0].id, "2");
    }

    #[test]
    fn unavailable_rows_do_not_shift_the_current_track() {
        let mut q = playlist();
        q.returned = 1;
        let saved = Snapshot::capture("42", &q, u64::MAX).unwrap();
        let (q, pos) = saved.restore(vec![track(2)], true).unwrap();
        assert!(q.history.is_empty() && q.queue.is_empty());
        assert_eq!((q.list_history, q.returned), (0, 0));
        assert!(pos < 90.0);
        let saved = Snapshot::capture("42", &q, 0).unwrap();
        assert!(saved.restore(vec![track(1)], true).is_none());
    }

    #[test]
    fn wave_preserves_batch_and_respects_the_explicit_filter() {
        let mut t = track(7);
        t.batch_id = "batch".into();
        let q = QueueState { current: Some(t), queue: [track(8)].into(), ..Default::default() };
        let mut explicit = track(8);
        explicit.explicit = true;
        let saved = Snapshot::capture("42", &q, 1000).unwrap();
        let (q, _) = saved.restore(vec![track(7), explicit], false).unwrap();
        assert!(q.is_wave() && q.queue.is_empty());
        assert_eq!(q.current.as_ref().unwrap().batch_id, "batch");
        let mut blocked = track(7);
        blocked.explicit = true;
        assert!(Snapshot::capture("42", &q, 0).unwrap().restore(vec![blocked], false).is_none());
    }

    #[test]
    fn file_is_private_to_one_account_and_survives_partial_writes() {
        let path = std::env::temp_dir().join(format!("yamusic-session-{}-store.json", std::process::id()));
        let mut store = Store::new(path.clone());
        let q = playlist();
        assert!(Snapshot::capture("", &q, 0).is_none());
        store.checkpoint("42", &q, 1, false, 500);
        store.flush();
        std::fs::write(path.with_extension("json.tmp"), "{").unwrap();
        assert!(Snapshot::read(&path, "other").is_none());
        assert_eq!(Snapshot::read(&path, "42").unwrap().position_ms, 500);
        store.checkpoint("42", &q, 1, true, 600);
        store.flush();
        let mut saved = Snapshot::read(&path, "42").unwrap();
        assert_eq!(saved.position_ms, 600);
        saved.version += 1;
        saved.write(&path).unwrap();
        assert!(Snapshot::read(&path, "42").is_none());
        std::fs::write(&path, "{").unwrap();
        assert!(Snapshot::read(&path, "42").is_none());
        store.clear();
        assert!(!path.exists());
    }
}
