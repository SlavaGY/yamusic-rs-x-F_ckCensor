//! Сохранение трека в файл с тегами: общее для десктопа и Android.

use crate::api::{censor, Api, Res, Track, STOPPED};
use crate::config::log;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Имя файла или папки, которое Windows точно примет: без запрещённых и управляющих
/// символов, без точки и пробела в конце, не зарезервированное (CON, NUL, COM1…), не длиннее `max`.
pub fn file_name_max(s: &str, max: usize) -> String {
    let mut out: String = s
        .chars()
        .map(|c| if "\\/:*?\"<>|".contains(c) || (c as u32) < 0x20 { '_' } else { c })
        .collect();
    if out.chars().count() > max {
        out = out.chars().take(max).collect();
    }
    let out = out.trim_end_matches(['.', ' ']).trim_start().to_string();
    if out.is_empty() {
        return "_".into();
    }
    let stem = out.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")) && stem.as_bytes()[3].is_ascii_digit());
    if reserved {
        format!("_{out}")
    } else {
        out
    }
}

/// Расширение по первым байтам: mp3, AAC (ADTS), MP4 или FLAC.
pub fn audio_ext(b: &[u8]) -> &'static str {
    match b {
        [b'I', b'D', b'3', ..] => "mp3",
        [_, _, _, _, b'f', b't', b'y', b'p', ..] => "m4a",
        [b'f', b'L', b'a', b'C', ..] => "flac",
        [0xFF, x, ..] if x & 0xF6 == 0xF0 => "aac",
        _ => "mp3",
    }
}

/// Как называть файл трека.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Naming {
    /// «Исполнитель - Название».
    Plain,
    /// «01 - Исполнитель - Название» по номеру трека в альбоме.
    Numbered,
}

pub fn track_file_stem(t: &Track, naming: Naming) -> String {
    download_stem(t, naming, censor::has_audio(&t.id))
}

fn download_stem(t: &Track, naming: Naming, replacement: bool) -> String {
    let suffix = if replacement { " [F_ckCensor]" } else { "" };
    let name = format!("{} - {}", t.artists, t.title);
    let name = match (naming, t.position) {
        (Naming::Numbered, Some(n)) => format!("{n:02} - {name}"),
        _ => name,
    };
    file_name_max(&name, 120 - suffix.len()) + suffix
}

fn matches_saved(t: &Track, naming: Naming, exists: impl Fn(&str) -> bool) -> bool {
    let replacement = censor::has_audio(&t.id);
    exists(&download_stem(t, naming, replacement))
        || (!replacement && exists(&file_name_max(&format!("{} — {}", t.artists, t.title), 120)))
}

/// Папка списка внутри папки загрузок: альбом ложится в «Исполнитель/Альбом» с номерами треков.
pub fn list_dir(album_artist: Option<&str>, title: &str) -> (std::path::PathBuf, Naming) {
    match album_artist.filter(|a| !a.is_empty()) {
        Some(a) => (std::path::Path::new(&file_name_max(a, 100)).join(file_name_max(title, 100)), Naming::Numbered),
        None => (file_name_max(title, 100).into(), Naming::Plain),
    }
}

/// Трек уже скачан: готовый файл (не `.part`) с ненулевым размером.
pub fn saved_already(dir: &std::path::Path, t: &Track, naming: Naming) -> bool {
    // Загрузки со старым именем через длинное тире второй раз не качаем.
    matches_saved(t, naming, |stem| {
        ["mp3", "m4a", "aac", "flac"]
            .iter()
            .any(|e| std::fs::metadata(dir.join(format!("{stem}.{e}"))).is_ok_and(|m| m.is_file() && m.len() > 0))
    })
}

/// Имена (без расширения, в нижнем регистре) уже скачанных непустых аудиофайлов в папке.
pub fn saved_stems(dir: &std::path::Path) -> std::collections::HashSet<String> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Default::default() };
    rd.flatten()
        .filter_map(|e| {
            let p = e.path();
            let ext = p.extension()?.to_str()?.to_ascii_lowercase();
            if !matches!(ext.as_str(), "mp3" | "m4a" | "aac" | "flac") {
                return None;
            }
            if !e.metadata().is_ok_and(|m| m.is_file() && m.len() > 0) {
                return None;
            }
            Some(p.file_stem()?.to_str()?.to_lowercase())
        })
        .collect()
}

/// Есть ли трек среди заранее прочитанных `saved_stems`.
pub fn is_saved_in(stems: &std::collections::HashSet<String>, t: &Track, naming: Naming) -> bool {
    if stems.is_empty() {
        return false;
    }
    matches_saved(t, naming, |stem| stems.contains(&stem.to_lowercase()))
}

fn check_stop(stop: &AtomicBool) -> Res<()> {
    if stop.load(Ordering::Relaxed) { Err(STOPPED.into()) } else { Ok(()) }
}

/// Проверяем первым декодированным пакетом, чтобы не сохранить HTML или Git LFS pointer как MP3.
fn validate_audio(path: &Path) -> Res<()> {
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    crate::audio::decode::Decoded::open(file).map(|_| ())
}

fn copy_local(path: &Path, part: &Path, stop: &AtomicBool) -> Res<()> {
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() == 0 {
        return Err("нет аудиофайла".into());
    }
    Api::copy_to(file, Some(meta.len()), part, stop)?;
    validate_audio(part)
}

fn retry_download(stop: &AtomicBool, mut download: impl FnMut() -> Res<()>) -> Res<()> {
    let mut retries = 0;
    loop {
        check_stop(stop)?;
        match download() {
            Err(e) if retries < 2 && e != STOPPED => {
                retries += 1;
                for _ in 0..20 * retries {
                    check_stop(stop)?;
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            result => return result,
        }
    }
}

/// Если замена известна, ошибку её загрузки показываем пользователю.
/// В файл с меткой F_ckCensor не должен попасть обычный поток Яндекса.
fn download_replacement(
    choice: &censor::AudioChoice, part: &Path, stop: &AtomicBool,
    fetch: impl Fn(&str, &Path, &AtomicBool) -> Res<u64>,
) -> Res<()> {
    check_stop(stop)?;
    if let Some(local) = &choice.local {
        match copy_local(Path::new(local), part, stop) {
            Ok(()) => return Ok(()),
            Err(e) if choice.remote.is_none() || e == STOPPED => return Err(e),
            Err(e) => log(format!("F_ckCensor: локальная подмена недоступна ({e}), пробуем базу")),
        }
    }
    let url = choice.remote.as_deref().ok_or("нет аудиозамены")?;
    retry_download(stop, || {
        fetch(url, part, stop)?;
        check_stop(stop)?;
        validate_audio(part)
    })
}

fn download_yandex(api: &Api, t: &Track, flac: bool, part: &Path, stop: &AtomicBool) -> Res<()> {
    retry_download(stop, || {
        let url = || {
            if flac {
                match api.flac_url(&t.id) {
                    Ok(Some(u)) => return Ok(u),
                    Ok(None) => {}
                    Err(e) => log(format!("flac {}: {e}", t.id)),
                }
            }
            // Без «Скачивать в FLAC» файл — mp3, даже если плеер играет lossless.
            api.mp3_url(&t.id, crate::api::QUALITY.load(Ordering::Relaxed)).map(|link| link.url)
        };
        if api.download_to(&url()?, part, stop)? == 0 {
            return Err("пустой файл".into());
        }
        Ok(())
    })
}

/// Скачать трек в `dir`. Поднятый `stop` прерывает загрузку, недокачанный файл удаляется.
pub fn save_track(api: &Api, dir: &std::path::Path, t: &Track, naming: Naming, flac: bool, vendor: &str, stop: &AtomicBool) -> Result<std::path::PathBuf, String> {
    censor::wait_for_download(&t.id, stop)?;
    let choice = censor::audio(&t.id);
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let stem = download_stem(t, naming, choice.available());
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let temp = format!(".yamusic-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
    let part = dir.join(format!("{temp}.part"));
    let tagged = dir.join(format!("{temp}.tagged.part"));
    let finish = || -> Res<PathBuf> {
        if choice.available() {
            download_replacement(&choice, &part, stop, censor::download).map_err(|e| {
                if e == STOPPED { e } else { format!("F_ckCensor: {e}") }
            })?;
        } else {
            download_yandex(api, t, flac, &part, stop)?;
        }
        check_stop(stop)?;
        let mut head = [0u8; 16];
        {
            use std::io::Read as _;
            let mut f = std::fs::File::open(&part).map_err(|e| e.to_string())?;
            let n = f.read(&mut head).map_err(|e| e.to_string())?;
            if n < head.len() {
                return Err("файл слишком короткий".into());
            }
        }
        let ext = audio_ext(&head);
        let path = dir.join(format!("{stem}.{ext}"));
        if let Some(local) = &choice.local {
            if let Ok(dest) = path.canonicalize() {
                if Path::new(local).canonicalize().is_ok_and(|src| src == dest) {
                    return Ok(path);
                }
            }
        }
        let remux = flac && ext == "m4a";
        let title = if t.version.is_empty() { t.title.clone() } else { format!("{} ({})", t.title, t.version) };
        let cover = if ext == "mp3" || remux { t.cover_url(400).and_then(|u| api.fetch_bytes(&u).ok()) } else { None };
        check_stop(stop)?;
        let tags = super::tags::Tags { title: &title, artist: &t.artists, album: &t.album_title, year: t.year, track: t.position, cover: cover.as_deref() };
        if remux {
            let path = dir.join(format!("{stem}.flac"));
            match crate::audio::flac::from_mp4(&part, &tagged, super::tags::flac_blocks(&tags, vendor)) {
                Ok(()) => {
                    check_stop(stop)?;
                    std::fs::rename(&tagged, &path).map_err(|e| e.to_string())?;
                    return Ok(path);
                }
                // Не разобрали MP4 — сохраним как .m4a, FLAC в нём тоже играется.
                Err(e) => {
                    log(format!("flac {}: {e}", t.id));
                }
            }
        }
        if ext == "mp3" {
            let tag = super::tags::id3(&tags);
            {
                use std::io::{Read as _, Seek as _, Write as _};
                let mut src = std::fs::File::open(&part).map_err(|e| e.to_string())?;
                let mut probe = vec![0u8; 10];
                let _ = src.read(&mut probe);
                let skip = super::tags::existing_id3_len(&probe) as u64;
                src.seek(std::io::SeekFrom::Start(skip)).map_err(|e| e.to_string())?;
                let mut out = std::fs::File::create(&tagged).map_err(|e| e.to_string())?;
                out.write_all(&tag).map_err(|e| e.to_string())?;
                std::io::copy(&mut src, &mut out).map_err(|e| e.to_string())?;
                out.sync_all().map_err(|e| e.to_string())?;
            }
            check_stop(stop)?;
            std::fs::rename(&tagged, &path).map_err(|e| e.to_string())?;
        } else {
            std::fs::rename(&part, &path).map_err(|e| e.to_string())?;
        }
        Ok(path)
    };
    let result = finish();
    let _ = std::fs::remove_file(&part);
    let _ = std::fs::remove_file(&tagged);
    result
}

#[cfg(test)]
#[test]
fn replacement_tries_remote_after_missing_local_and_validates_stream() {
    let path = std::env::temp_dir().join(format!("fc-remote-{}.part", std::process::id()));
    let stop = AtomicBool::new(false);
    let choice = censor::AudioChoice {
        local: Some(path.with_extension("missing").to_string_lossy().into_owned()),
        remote: Some("https://raw.githubusercontent.com/fcensor-data/FkCensorData_01/main/tracks/7?v=3".into()),
    };
    let bytes = include_bytes!("../../tests/fixtures/native.flac");
    download_replacement(&choice, &path, &stop, |url, part, stop| {
        assert!(url.ends_with("/7?v=3"));
        Api::copy_to(&bytes[..], Some(bytes.len() as u64), part, stop)
    }).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    assert!(Api::copy_to(&bytes[..], Some(10000), &path, &stop).is_err());
    std::fs::write(&path, b"version https://git-lfs.github.com/spec/v1").unwrap();
    assert!(validate_audio(&path).is_err());
    std::fs::remove_file(path).unwrap();
}

#[cfg(test)]
#[test]
fn album_goes_to_artist_folder() {
    use std::path::Path;
    assert_eq!(list_dir(Some("AC/DC"), "Back in Black"), (Path::new("AC_DC").join("Back in Black"), Naming::Numbered));
    assert_eq!(list_dir(Some(""), "Мне нравится"), ("Мне нравится".into(), Naming::Plain));
    assert_eq!(list_dir(None, "Плейлист: лучшее"), ("Плейлист_ лучшее".into(), Naming::Plain));
}

#[cfg(test)]
#[test]
fn saved_stems_matches_plain_and_legacy_dash() {
    let dir = std::env::temp_dir().join(format!("yamusic-save-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Perfume - Electro World.mp3"), b"ID3").unwrap();
    std::fs::write(dir.join("Old — Track.flac"), b"fLaC").unwrap();
    std::fs::write(dir.join("Empty - Song.mp3"), b"").unwrap();
    std::fs::write(dir.join("Pending - Song.part"), b"123").unwrap();

    let stems = saved_stems(&dir);
    let mk = |artists: &str, title: &str| {
        crate::api::parse_track(&serde_json::json!({"id": "1", "title": title, "artists": [{"name": artists}]})).unwrap()
    };
    assert!(is_saved_in(&stems, &mk("Perfume", "Electro World"), Naming::Plain));
    assert!(is_saved_in(&stems, &mk("Old", "Track"), Naming::Plain));
    assert!(!is_saved_in(&stems, &mk("Empty", "Song"), Naming::Plain));
    assert!(!is_saved_in(&stems, &mk("Pending", "Song"), Naming::Plain));
    let _ = std::fs::remove_dir_all(&dir);
}
