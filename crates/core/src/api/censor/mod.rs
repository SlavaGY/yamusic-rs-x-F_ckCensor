//! Нативная поддержка базы F_ckCensor. Никаких запросов с токеном Яндекса к хранилищам.
pub(super) mod catalog;
mod index;
#[cfg(test)]
mod tests;

use super::types::{parse_lrc, Lyrics, Res};
use crate::config::{cache_dir, log, write_private};
use index::Index;
use reqwest::blocking::{Client, Response};
use std::io::Read;
use std::sync::{mpsc, Arc, LazyLock, OnceLock, RwLock};
use std::time::Duration;

const LIST: &str = "https://raw.githubusercontent.com/fcensor-data/FkCensorData/refs/heads/main/list_v2.json";
const MAX_LIST: u64 = 16 * 1024 * 1024;
const INTERVAL: Duration = Duration::from_secs(600);

#[derive(Default)]
struct State {
    enabled: bool,
    loading: bool,
    revision: u64,
    files: std::collections::BTreeMap<String, String>,
    db: Option<Arc<Index>>,
    status: String,
}

static STATE: LazyLock<RwLock<State>> = LazyLock::new(Default::default);
static WORKER: OnceLock<mpsc::Sender<()>> = OnceLock::new();
static HTTP: LazyLock<Result<Client, reqwest::Error>> = LazyLock::new(|| {
    Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .user_agent("yamusic-rs")
        .build()
});

fn client() -> Res<&'static Client> {
    HTTP.as_ref().map_err(|e| e.to_string())
}

fn active() -> Option<Arc<Index>> {
    let state = STATE.read().unwrap();
    if state.enabled {
        state.db.clone()
    } else {
        None
    }
}

pub fn status() -> (u64, String) {
    let state = STATE.read().unwrap();
    (state.revision, state.status.clone())
}

pub fn enable(enabled: bool) {
    {
        let mut state = STATE.write().unwrap();
        if state.enabled == enabled {
            return;
        }
        state.enabled = enabled;
        state.loading = enabled && state.db.is_none();
        state.revision = state.revision.wrapping_add(1);
        if enabled {
            state.status = "Загружаем базу с GitHub…".into();
        } else {
            state.status.clear();
        }
    }
    let worker = WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let path = cache_dir().join("fck-censor-v2.json");
            let mut etag = None;
            while rx.recv().is_ok() {
                if active().is_none() && STATE.read().unwrap().enabled {
                    if let Ok(bytes) = std::fs::File::open(&path)
                        .map_err(|e| e.to_string())
                        .and_then(|f| read_limited(f, MAX_LIST))
                    {
                        if let Ok(db) = Index::parse(&bytes) {
                            publish(db, "Кэш");
                        }
                    }
                }
                while STATE.read().unwrap().enabled {
                    if let Err(e) = refresh(&path, &mut etag) {
                        log(format!("F_ckCensor: {e}"));
                        let mut state = STATE.write().unwrap();
                        state.loading = false;
                        if state.enabled {
                            state.status = match &state.db {
                                Some(db) => format!("Кэш · {} замен · сбой обновления", db.audio.len()),
                                None => "База недоступна · работает ручная замена".into(),
                            };
                        }
                    }
                    let _ = rx.recv_timeout(INTERVAL);
                }
            }
        });
        tx
    });
    if enabled {
        let _ = worker.send(());
    }
}

fn publish(db: Index, source: &str) {
    let mut state = STATE.write().unwrap();
    state.loading = false;
    if state.enabled {
        state.status = format!("{source} · {} замен · {} альбомов", db.audio.len(), db.albums.len());
        state.revision = state.revision.wrapping_add(1);
    }
    state.db = Some(Arc::new(db));
}

fn read_limited(reader: impl Read, limit: u64) -> Res<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > limit {
        return Err("слишком большой файл".into());
    }
    Ok(bytes)
}

fn refresh(path: &std::path::Path, etag: &mut Option<reqwest::header::HeaderValue>) -> Res<()> {
    let mut request = client()?.get(LIST);
    if let Some(tag) = etag.as_ref() {
        request = request.header(reqwest::header::IF_NONE_MATCH, tag);
    }
    let response = request.send().map_err(|e| e.to_string())?;
    if response.status() == reqwest::StatusCode::NOT_MODIFIED {
        let mut state = STATE.write().unwrap();
        if let Some(db) = &state.db {
            state.status = format!("GitHub · {} замен · {} альбомов", db.audio.len(), db.albums.len());
        }
        return Ok(());
    }
    if !response.status().is_success() {
        return Err(response.status().to_string());
    }
    let tag = response.headers().get(reqwest::header::ETAG).cloned();
    let bytes = read_limited(response, MAX_LIST)?;
    let db = Index::parse(&bytes)?;
    let tmp = path.with_extension("tmp");
    if let Err(e) = std::fs::create_dir_all(cache_dir())
        .and_then(|_| write_private(&tmp, &bytes))
        .and_then(|_| std::fs::rename(tmp, path))
    {
        log(format!("F_ckCensor: кэш не записан: {e}"));
    }
    *etag = tag;
    publish(db, "GitHub");
    Ok(())
}

pub fn set_files(files: &std::collections::BTreeMap<String, String>) {
    let mut state = STATE.write().unwrap();
    state.files.clone_from(files);
    if state.enabled {
        state.revision = state.revision.wrapping_add(1);
    }
}

pub fn has_audio(id: &str) -> bool {
    let state = STATE.read().unwrap();
    state.enabled && (state.files.contains_key(id) || state.db.as_ref().is_some_and(|db| db.audio.contains_key(id)))
}

pub fn has_lyrics(id: &str) -> bool {
    active().is_some_and(|db| db.lyrics(id).is_some())
}

#[derive(Clone, PartialEq, Eq, Default)]
pub(crate) struct AudioChoice {
    pub local: Option<String>,
    pub remote: Option<String>,
}

impl AudioChoice {
    pub(crate) fn available(&self) -> bool {
        self.local.is_some() || self.remote.is_some()
    }
}

/// Только для потока скачивания. При первом запуске без кэша даём базе загрузиться
/// до проверки уже сохранённых файлов. Ручная подмена доступна сразу.
pub fn wait_for_download(id: &str, stop: &std::sync::atomic::AtomicBool) -> Res<()> {
    loop {
        if stop.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(super::STOPPED.into());
        }
        {
            let state = STATE.read().unwrap();
            if !state.loading || state.files.contains_key(id) {
                return Ok(());
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

pub(crate) fn audio(id: &str) -> AudioChoice {
    let state = STATE.read().unwrap();
    if !state.enabled {
        return AudioChoice::default();
    }
    AudioChoice {
        local: state.files.get(id).cloned(),
        remote: state.db.as_ref().and_then(|db| db.audio.get(id)).cloned(),
    }
}

pub(crate) fn open(url: &str, from: u64) -> Res<Response> {
    let mut request = client()?.get(url).header(reqwest::header::ACCEPT_ENCODING, "identity");
    if from != 0 {
        request = request.header(reqwest::header::RANGE, format!("bytes={from}-"));
    }
    let r = request.send().map_err(|e| e.to_string())?;
    if !r.status().is_success() {
        return Err(r.status().to_string());
    }
    Ok(r)
}

/// Отдельный клиент без OAuth и редиректов, как при воспроизведении.
pub(crate) fn download(url: &str, path: &std::path::Path, stop: &std::sync::atomic::AtomicBool) -> Res<u64> {
    let response = client()?
        .get(url)
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .timeout(Duration::from_secs(120))
        .send()
        .map_err(|e| e.to_string())?;
    if response.status() != reqwest::StatusCode::OK || response.headers().contains_key(reqwest::header::CONTENT_RANGE) {
        return Err(format!("ожидался полный файл, HTTP {}", response.status()));
    }
    let expected = response.content_length();
    super::Api::copy_to(response, expected, path, stop)
}

pub(super) fn lyrics(id: &str) -> Option<Lyrics> {
    let url = active()?.lyrics(id)?;
    let text = String::from_utf8(read_limited(open(&url, 0).ok()?, 1024 * 1024).ok()?).ok()?;
    let synced = parse_lrc(text.trim_start_matches('\u{feff}'));
    (!synced.is_empty()).then(|| Lyrics {
        synced,
        source: "F_ckCensor".into(),
        ..Default::default()
    })
}
