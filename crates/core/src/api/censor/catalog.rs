//! Исправляем только поля каталога. Идентификаторы для лайков, очереди и Ynison сохраняются.
use super::{
    active,
    index::{id_of, volume_ids, Index},
};
use crate::api::{
    album_card,
    types::{parse_album, parse_track},
    Api, Card, Res, Track,
};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

fn fields(dst: &mut Value, src: &Value) {
    for name in ["title", "coverUri", "releaseDate"] {
        if let Some(text) = src[name].as_str().filter(|s| !s.is_empty()) {
            dst[name] = text.into();
        }
    }
    if src["artists"].as_array().is_some_and(|a| !a.is_empty()) {
        dst["artists"] = src["artists"].clone();
    }
}

impl Index {
    pub(super) fn patch_track<'a>(&self, v: &'a Value, id: &str) -> Cow<'a, Value> {
        let audio = self.audio.contains_key(id);
        let meta = self.tracks.get(id);
        let parent = self.track_albums.get(id);
        if !audio && meta.is_none() && parent.is_none() {
            return Cow::Borrowed(v);
        }
        let mut row = v.clone();
        if audio {
            row["available"] = true.into();
        }
        if let Some(t) = meta {
            fields(&mut row, t);
            if let Some(ms) = t["durationMs"].as_u64() {
                row["durationMs"] = ms.into();
            }
            if self.lyrics(id).is_some() {
                row["lyricsInfo"] = json!({"hasAvailableSyncLyrics":true});
            }
        }
        let album_id = id_of(&row["albums"][0]).or_else(|| parent.cloned());
        if let Some(aid) = album_id {
            if let Some(album) = self.albums.get(&aid) {
                if !row["albums"][0].is_object() {
                    row["albums"] = json!([{"id":aid}]);
                }
                fields(&mut row["albums"][0], album);
                if album["coverUri"].is_string() && meta.is_none_or(|t| t["coverUri"].is_null()) {
                    row["coverUri"] = album["coverUri"].clone();
                }
                if album["artists"].is_array()
                    && (row["artists"].is_null() || album["__fckCensor"]["replaceArtistsInAlbumVolumes"] == true)
                {
                    row["artists"] = album["artists"].clone();
                }
            }
        }
        Cow::Owned(row)
    }

    pub(super) fn restore_album(&self, id: &str, album: &Value, mut data: Value, api: &Api) -> Value {
        if !data.is_object() {
            data = json!({"id":id});
        }
        fields(&mut data, album);
        let Some(vols) = album["volumes"].as_array() else {
            return data;
        };
        let mut have = HashMap::new();
        for row in data["volumes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_array)
            .flatten()
        {
            if let Some(id) = id_of(row).filter(|_| row["title"].is_string()) {
                have.insert(id, row.clone());
            }
        }
        let missing: Vec<_> = volume_ids(album)
            .filter(|i| !have.contains_key(i) && !self.synthetic(i))
            .collect();
        for chunk in missing.chunks(250) {
            if let Ok(rows) = api.track_rows(chunk) {
                for row in rows {
                    if let Some(id) = id_of(&row) {
                        have.insert(id, row);
                    }
                }
            }
        }
        let mut volumes = Vec::new();
        for (disk, vol) in vols.iter().filter_map(Value::as_array).enumerate() {
            let mut rows = Vec::new();
            for (pos, tid) in vol.iter().filter_map(id_of).enumerate() {
                let mut row = have
                    .get(&tid)
                    .cloned()
                    .unwrap_or_else(|| json!({"id":tid,"available":false}));
                if !row.is_object() {
                    continue;
                }
                row["albums"] = json!([{"id":id,"title":data["title"],"year":data["year"],
                    "trackPosition":{"index":pos+1,"volume":disk+1}}]);
                rows.push(row);
            }
            volumes.push(rows);
        }
        if !volumes.iter().all(Vec::is_empty) {
            data["volumes"] = volumes.into();
        }
        data
    }

    fn synthetic(&self, id: &str) -> bool {
        id.len() == 15 && id.starts_with("600000") && self.audio.contains_key(id)
    }

    fn additions(&self, artist: &str, kind: &str) -> Vec<(String, i64)> {
        let mut out = Vec::new();
        if let Some(row) = self.insertions.get(artist) {
            for item in row[kind].as_array().into_iter().flatten() {
                if let Some(id) = id_of(&item["releaseId"]) {
                    out.push((id, item["index"].as_i64().unwrap_or(-1)));
                }
            }
        }
        let entries = if kind == "tracks" { &self.tracks } else { &self.albums };
        for (id, row) in entries {
            let index = row["__fckCensor"].get("insertionIndex");
            if index.is_some_and(Value::is_null) {
                continue;
            }
            if row["artists"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|a| id_of(a).as_deref() == Some(artist))
            {
                out.push((id.clone(), index.and_then(Value::as_i64).unwrap_or(-1)));
            }
        }
        out
    }
}

pub(in crate::api) fn track(v: &Value) -> Cow<'_, Value> {
    let Some(db) = active() else { return Cow::Borrowed(v) };
    let Some(id) = id_of(v.get("id").unwrap_or(&Value::Null)) else {
        return Cow::Borrowed(v);
    };
    db.patch_track(v, &id)
}

pub(in crate::api) fn album(v: &Value) -> Cow<'_, Value> {
    let Some(db) = active() else { return Cow::Borrowed(v) };
    let Some(meta) = v.get("id").and_then(id_of).and_then(|id| db.albums.get(&id)) else {
        return Cow::Borrowed(v);
    };
    let mut row = v.clone();
    fields(&mut row, meta);
    Cow::Owned(row)
}

pub(in crate::api) fn album_page(api: &Api, id: &str, result: Res<Value>) -> Res<Value> {
    let Some(db) = active() else { return result };
    let Some(meta) = db.albums.get(id) else { return result };
    if result.is_err() && !meta["title"].is_string() {
        return result;
    }
    Ok(db.restore_album(id, meta, result.unwrap_or_default(), api))
}

pub(in crate::api) fn tracks(api: &Api, ids: &[String]) -> Res<Vec<Track>> {
    let db = active();
    let mut out = Vec::with_capacity(ids.len());
    for chunk in ids.chunks(250) {
        let Some(db) = db.as_ref() else {
            out.extend(api.track_rows(chunk)?.iter().filter_map(parse_track));
            continue;
        };
        let remote: Vec<_> = chunk.iter().filter(|id| !db.synthetic(id)).cloned().collect();
        if remote.len() == chunk.len() && !chunk.iter().any(|id| db.audio.contains_key(id)) {
            out.extend(api.track_rows(chunk)?.iter().filter_map(parse_track));
            continue;
        }
        let mut found = HashMap::new();
        if !remote.is_empty() {
            for t in api.track_rows(&remote)?.iter().filter_map(parse_track) {
                found.insert(t.id.clone(), t);
            }
        }
        for item in chunk {
            let id = item.split(':').next().unwrap_or_default();
            if let Some(track) = found.get(id) {
                out.push(track.clone());
            } else if db.audio.contains_key(id) {
                out.extend(parse_track(&json!({"id":id,"available":false})));
            }
        }
    }
    Ok(out)
}

fn insert<T>(items: &mut Vec<T>, at: i64, item: T) {
    let n = items.len() as i64;
    let pos = if at < 0 { n + at + 1 } else { at };
    items.insert(pos.clamp(0, n) as usize, item);
}

pub(in crate::api) fn artist_tracks(api: &Api, id: &str, mut list: Vec<Track>) -> Vec<Track> {
    let Some(db) = active() else { return list };
    let mut seen: HashSet<_> = list.iter().map(|t| t.id.clone()).collect();
    let mut extra = Vec::new();
    if let Some(artist) = db.artists.get(id) {
        extra.extend(
            artist["__fckCensor"]["popular"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(id_of)
                .enumerate()
                .map(|(i, k)| (k, i as i64)),
        );
    }
    extra.extend(db.additions(id, "tracks"));
    extra.retain(|(k, _)| seen.insert(k.clone()));
    let ids: Vec<_> = extra.iter().map(|(k, _)| k.clone()).collect();
    let mut tracks: HashMap<_, _> = api
        .tracks(&ids)
        .unwrap_or_default()
        .into_iter()
        .map(|t| (t.id.clone(), t))
        .collect();
    for (k, at) in extra {
        if let Some(track) = tracks.remove(&k) {
            insert(&mut list, at, track);
        }
    }
    list
}

pub(in crate::api) fn artist_albums(id: &str, mut list: Vec<Card>) -> Vec<Card> {
    let Some(db) = active() else { return list };
    for (key, at) in db.additions(id, "albums") {
        let Some(album) = parse_album(&json!({"id":key})) else {
            continue;
        };
        let card = album_card(&album);
        if !list.iter().any(|c| c.target == card.target) {
            insert(&mut list, at, card);
        }
    }
    list
}
