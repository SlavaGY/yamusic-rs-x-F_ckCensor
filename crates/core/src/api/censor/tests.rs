use super::*;
use crate::api::{parse_track, Api};
use serde_json::json;

const TEMPLATE: &str = "raw.githubusercontent.com/fcensor-data/FkCensorData_01/refs/heads/main/tracks/%%";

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
