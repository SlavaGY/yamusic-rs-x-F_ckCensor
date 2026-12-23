use super::*;
use crate::api::{parse_track, Api};
use serde_json::json;

const TEMPLATE: &str = "raw.githubusercontent.com/fcensor-data/FkCensorData_01/refs/heads/main/tracks/%%";

#[test]
fn download_uses_local_audio_and_keeps_regular_download_separate() {
    use crate::audio::decode::Decoded;
    use crate::data::save::{is_saved_in, save_track, saved_already, saved_stems, Naming};
    use std::fs;
    use std::sync::atomic::AtomicBool;

    // Уникальный id, без обращения к сети и запуска фонового обновления базы.
    let id = "9135792468123";
    let track = parse_track(&json!({"id":id,"artists":[{"name":"Artist"}],"title":"Track",
        "albums":[{"id":"20","trackPosition":{"index":2}}]}))
    .unwrap();
    let dir = std::env::temp_dir().join(format!(
        "fc-save-{}-{}",
        std::process::id(),
        super::super::client::now().as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    let regular = dir.join("02 - Artist - Track.mp3");
    fs::write(&regular, b"regular").unwrap();
    let naming = Naming::Numbered;
    let exists = || saved_already(&dir, &track, naming);
    let listed = || is_saved_in(&saved_stems(&dir), &track, naming);
    assert!(exists() && listed());
    let source = dir.join("source.mp3");
    let bytes = include_bytes!("../../../tests/fixtures/silence.mp3");
    fs::write(&source, bytes).unwrap();
    {
        let mut state = STATE.write().unwrap();
        state.files.insert(id.into(), source.to_str().unwrap().into());
        state.enabled = true;
    }
    assert!(!exists() && !listed());
    let api = Api::local_server("http://127.0.0.1:1".into());
    let save = |cancelled| save_track(&api, &dir, &track, naming, true, "test", &AtomicBool::new(cancelled));
    let path = save(false).unwrap();
    assert_eq!(path, dir.join("02 - Artist - Track [F_ckCensor].mp3"));
    assert!(exists() && listed());
    assert_eq!(fs::read(&source).unwrap(), bytes);
    assert_eq!(fs::read(&regular).unwrap(), b"regular");
    assert!(Decoded::open(fs::File::open(&path).unwrap()).is_ok());
    let saved = fs::read(&path).unwrap();
    assert_eq!(save(true).unwrap_err(), crate::api::STOPPED);
    fs::write(&source, b"<html>not an audio stream</html>").unwrap();
    assert!(save(false).unwrap_err().contains("F_ckCensor"));
    assert_eq!(fs::read(&path).unwrap(), saved);
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 3);
    fs::remove_file(regular).unwrap();
    {
        let mut state = STATE.write().unwrap();
        state.enabled = false;
        state.files.remove(id);
    }
    assert!(!exists() && !listed());
    fs::remove_file(source).unwrap();
    fs::remove_file(path).unwrap();
    fs::remove_dir(dir).unwrap();
}

#[test]
fn priority_version_duration_and_missing_track() {
    let list = json!({"sources":[
        {"tracks":{"7":{"title":"First","artists":[{"id":42,"name":"Artist"}],
        "__fckCensor":{"lyrics":"raw.githubusercontent.com/fcensor-data/FkCensorData/main/lyrics/7.lrc?v=1"}}},
        "tracksStorages":[{"urlTemplate":TEMPLATE,"trackIds":[7,8]}]},
        {"supportedVersions":">=2.0.0&<3", "tracks":{"7":{"title":"Second"}},
        "tracksStorages":[{"urlTemplate":TEMPLATE,"tracks":{"7":{"url":55,"durationMs":1234,"v":15}},"trackIds":[7,{"id":"9","v":3}]}]},
        {"supportedVersions":[">=3.0"],"tracksStorages":[{"urlTemplate":TEMPLATE,"trackIds":[10]}]}
    ]});
    let db = Index::parse(&serde_json::to_vec(&list).unwrap()).unwrap();
    assert_eq!(db.audio.len(), 3);
    assert!(db.audio["7"].ends_with("/55?v=15"));
    assert!(db.audio["9"].ends_with("/9?v=3"));
    let v = json!({"id":7,"available":false,"albums":[{"id":11}]});
    assert!(parse_track(&v).is_none());
    let t = parse_track(&db.patch_track(&v, "7")).unwrap();
    assert_eq!(t.full_id(), "7:11");
    assert_eq!(t.title, "First");
    assert_eq!(t.artists, "Artist");
    assert_eq!(t.duration_ms, 1234);
    assert!(t.lyrics);
}

#[test]
fn album_keeps_disk_order_and_custom_track() {
    let data = json!({"sources":[{
        "tracksStorages":[{"urlTemplate":TEMPLATE,"trackIds":[600000001000000u64]}],
        "albums":{"23":{"title":"Record","volumes":[[7,{"id":"600000001000000"}],[8]]}},
        "tracks":{"600000001000000":{"title":"Restored"}}
    }]});
    let db = Index::parse(&serde_json::to_vec(&data).unwrap()).unwrap();
    let v = json!({"id":23,"volumes":[[{"id":8,"title":"B"},{"id":7,"title":"A"}]]});
    let page = db.restore_album(
        "23",
        &db.albums["23"],
        v,
        &Api::local_server("http://127.0.0.1:1".into()),
    );
    assert_eq!(page["volumes"][0][0]["title"], "A");
    assert_eq!(page["volumes"][1][0]["title"], "B");
    let row = db.patch_track(&page["volumes"][0][1], "600000001000000");
    let t = parse_track(&row).unwrap();
    assert_eq!(t.album_id.as_deref(), Some("23"));
    assert_eq!(t.position, Some(2));
    assert_eq!(t.title, "Restored");
}

#[test]
fn rejects_broken_or_untrusted_sources() {
    assert!(Index::parse(br#"{"sources":[]}"#).is_err());
    assert!(Index::parse(b"not json").is_err());
    assert!(read_limited(&b"abc"[..], 2).is_err());
    for url in [
        "http://localhost/1",
        "https://raw.githubusercontent.com.evil.test/x",
        "raw.githubusercontent.com/fcensor-data/FkCensorData_01/main/tracks/../x",
        "raw.githubusercontent.com/fcensor-data/FkCensorData_01/main/tracks/%2e%2e",
        "raw.githubusercontent.com/other/FkCensorData_01/main/tracks/1",
    ] {
        assert!(index::media_url(url, "tracks").is_none());
    }
}

#[test]
fn snapshot_from_file_if_provided() {
    let Some(path) = std::env::var_os("FC_LIST_TEST") else {
        return;
    };
    let db = Index::parse(&std::fs::read(path).unwrap()).unwrap();
    let lyrics = db.tracks.keys().filter(|id| db.lyrics(id).is_some()).count();
    println!(
        "{} audio, {} albums, {} lyrics",
        db.audio.len(),
        db.albums.len(),
        lyrics
    );
    assert!(db.audio.len() > 3000 && db.albums.len() > 70 && lyrics > 1000);
}
