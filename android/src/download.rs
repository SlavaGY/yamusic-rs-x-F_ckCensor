//! Скачивание треков в «Музыку» телефона, с тегами и обложкой, как на десктопе.

use crate::{sys, toast};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use yamusic_core::api::{self, Api, Track};
use yamusic_core::config::log;
use yamusic_core::data::save::{save_track, saved_already, Naming};

static BUSY: AtomicBool = AtomicBool::new(false);

/// `folder` пустой — файлы ложатся прямо в «Музыка/Яндекс Музыка».
pub fn start(api: Arc<Api>, folder: &Path, naming: Naming, tracks: Vec<Track>) {
    if tracks.is_empty() {
        return;
    }
    if !sys::storage_permission() {
        toast("Разрешите доступ к файлам и нажмите ещё раз");
        return;
    }
    let Some(music) = sys::music_dir() else {
        toast("Не нашлась папка «Музыка»");
        return;
    };
    if BUSY.swap(true, Ordering::SeqCst) {
        toast("Скачивание уже идёт");
        return;
    }
    let dir = music.join("Яндекс Музыка").join(folder);
    // Lossless качаем, когда в настройках выбрано «Превосходное».
    let flac = api::QUALITY.load(Ordering::Relaxed) == 0;
    let total = tracks.len();
    toast(if total == 1 { "Скачиваем трек".into() } else { format!("Скачиваем {}", crate::pages::tracks_word(total as u64)) });
    std::thread::spawn(move || {
        let tmp = sys::cache_base().join("downloads");
        let (mut ok, mut failed) = (0, 0);
        let stop = AtomicBool::new(false);
        let mut replacement = false;
        for t in &tracks {
            // Сначала дождаться индекса, иначе обычный файл скроет доступную замену.
            if api::censor::wait_for_download(&t.id, &stop).is_err() {
                break;
            }
            replacement = api::censor::has_audio(&t.id);
            if saved_already(&dir, t, naming) {
                ok += 1;
                continue;
            }
            match save_track(&api, &tmp, t, naming, flac, concat!("yamusic-rs ", env!("CARGO_PKG_VERSION")), &stop)
                .and_then(|file| move_to(&file, &dir))
            {
                Ok(path) => {
                    sys::scan_file(&path);
                    ok += 1;
                }
                Err(e) => {
                    failed += 1;
                    log(format!("скачивание {}: {e}", t.id));
                }
            }
        }
        BUSY.store(false, Ordering::SeqCst);
        toast(match (total, failed) {
            (1, 0) if replacement => "Версия F_ckCensor сохранена в «Музыку»".into(),
            (1, _) if replacement => "Не удалось сохранить версию F_ckCensor".into(),
            (1, 0) => "Трек сохранён в «Музыку»".into(),
            (1, _) => "Не удалось скачать трек".into(),
            (_, 0) => format!("Скачано {ok} из {total}"),
            _ => format!("Скачано {ok} из {total}, не удалось {failed}"),
        });
    });
}

/// Перенести готовый трек из кэша в «Музыку»: создать там .part Android 11+ не даёт.
fn move_to(file: &Path, dir: &Path) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let dst = dir.join(file.file_name().ok_or("пустое имя файла")?);
    if std::fs::rename(file, &dst).is_err() {
        // При нехватке места частичный файл не должен считаться готовой загрузкой.
        let mut src = std::fs::File::open(file).map_err(|e| e.to_string())?;
        let mut out = std::fs::File::create_new(&dst).map_err(|e| e.to_string())?;
        if let Err(e) = std::io::copy(&mut src, &mut out).and_then(|_| out.sync_all()) {
            drop(out);
            let _ = std::fs::remove_file(&dst);
            return Err(e.to_string());
        }
        let _ = std::fs::remove_file(file);
    }
    Ok(dst)
}
