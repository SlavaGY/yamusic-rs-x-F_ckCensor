//! Разбор list_v2. Звук и метаданные имеют разный порядок приоритета.
use super::super::types::{s, Res};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};

type Entries = BTreeMap<String, Value>;

#[derive(Default)]
pub(super) struct Index {
    pub audio: HashMap<String, String>,
    pub tracks: Entries,
    pub albums: Entries,
    pub track_albums: HashMap<String, String>,
    pub artists: Entries,
    pub insertions: Entries,
}

pub(super) fn id_of(v: &Value) -> Option<String> {
    s(Some(v.get("id").unwrap_or(v))).filter(|i| valid_id(i))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 20 && id.bytes().all(|b| b.is_ascii_digit())
}

// Список с GitHub не должен превращать клиент в средство запроса произвольных адресов.
pub(super) fn media_url(raw: &str, kind: &str) -> Option<String> {
    let path = raw.strip_prefix("https://").unwrap_or(raw);
    let tail = path.strip_prefix("raw.githubusercontent.com/fcensor-data/FkCensorData")?;
    let (suffix, file) = tail.split_once('/')?;
    if !suffix.is_empty() && !suffix.strip_prefix('_').is_some_and(valid_id) {
        return None;
    }
    let file = file.strip_prefix("refs/heads/").unwrap_or(file).strip_prefix("main/")?;
    let (folder, name) = file.split_once('/')?;
    if folder != kind
        || name.is_empty()
        || name.contains("..")
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.?=&".contains(&c))
    {
        return None;
    }
    Some(format!("https://{path}"))
}

fn cover(raw: &str) -> Option<String> {
    let path = raw.strip_prefix("https://").unwrap_or(raw);
    if path.starts_with("avatars.yandex.net/") || path.starts_with("t2.genius.com/unsafe/") {
        return Some(path.to_owned());
    }
    media_url(raw, "covers")
}

fn merge(dest: &mut Entries, raw: &Value) {
    for (id, value) in raw.as_object().into_iter().flatten() {
        if !valid_id(id) || !value.is_object() || dest.contains_key(id) {
            continue;
        }
        let mut row = value.clone();
        if let Some(fields) = row.as_object_mut() {
            if let Some(uri) = fields.remove("coverUri").and_then(|u| cover(u.as_str()?)) {
                fields.insert("coverUri".into(), Value::String(uri));
            }
            if let Some(artists) = fields.get_mut("artists").and_then(Value::as_array_mut) {
                artists.retain_mut(|a| {
                    let Some(id) = id_of(a) else { return false };
                    let Some(name) = a["name"].as_str() else { return false };
                    *a = json!({"id":id,"name":name});
                    true
                });
            }
        }
        dest.insert(id.clone(), row);
    }
}

impl Index {
    pub fn parse(bytes: &[u8]) -> Res<Self> {
        let root: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        let sources = root["sources"].as_array().ok_or("нет sources")?;
        let mut db = Self::default();
        for src in sources.iter().filter(|v| supported(v)) {
            merge(&mut db.tracks, &src["tracks"]);
            merge(&mut db.albums, &src["albums"]);
            merge(&mut db.artists, &src["artists"]);
            merge(&mut db.insertions, &src["artistsInsertions"]);
        }
        for src in sources.iter().rev().filter(|v| supported(v)) {
            for store in src["tracksStorages"].as_array().into_iter().flatten() {
                let template = store["urlTemplate"].as_str().unwrap_or("");
                if template.len() > 512 || (!template.is_empty() && template.matches("%%").count() != 1) {
                    continue;
                }
                for (id, item) in store["tracks"].as_object().into_iter().flatten() {
                    if let Some(raw) = s(Some(item.get("url").unwrap_or(item))) {
                        if raw.len() > 512 {
                            continue;
                        }
                        let url = if raw.contains("://") {
                            raw
                        } else {
                            template.replace("%%", &raw)
                        };
                        db.add(id, &url, item);
                    }
                }
                for item in store["trackIds"].as_array().into_iter().flatten() {
                    if let Some(id) = id_of(item) {
                        db.add(&id, &template.replace("%%", &id), item);
                    }
                }
            }
        }
        if db.audio.is_empty() {
            return Err("нет совместимых аудиозаписей".into());
        }
        for (album_id, album) in &db.albums {
            for id in volume_ids(album) {
                db.track_albums.entry(id).or_insert_with(|| album_id.clone());
            }
        }
        Ok(db)
    }

    fn add(&mut self, id: &str, raw: &str, item: &Value) {
        if !valid_id(id) || self.audio.contains_key(id) {
            return;
        }
        let Some(mut url) = media_url(raw, "tracks") else {
            return;
        };
        if let Some(v) = s(item.get("v")).filter(|v| valid_id(v)) {
            url.push(if url.contains('?') { '&' } else { '?' });
            url.push_str("v=");
            url.push_str(&v);
        }
        self.audio.insert(id.into(), url);
        if let Some(ms) = item["durationMs"].as_u64().filter(|&n| n > 0) {
            self.tracks.entry(id.into()).or_default()["durationMs"] = ms.into();
        }
    }

    pub fn lyrics(&self, id: &str) -> Option<String> {
        media_url(self.tracks.get(id)?["__fckCensor"]["lyrics"].as_str()?, "lyrics")
    }
}

pub(super) fn volume_ids(album: &Value) -> impl Iterator<Item = String> + '_ {
    album["volumes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(id_of)
}

fn supported(src: &Value) -> bool {
    let matches = |raw: &str| {
        let part = raw.trim();
        if part == "*" {
            return true;
        }
        let v = part.trim_start_matches(['<', '>', '=', '~', '^', 'v', ' ']);
        let mut n = [0u32; 3];
        for (i, num) in v.split('.').enumerate() {
            let (Some(slot), Ok(num)) = (n.get_mut(i), num.parse()) else {
                return false;
            };
            *slot = num;
        }
        let current = [2, 0, 0];
        match part[..part.len() - v.len()].trim().trim_end_matches('v').trim() {
            ">=" => current >= n,
            ">" => current > n,
            "<=" => current <= n,
            "<" => current < n,
            "" | "=" | "==" | "^" | "~" => current == n,
            _ => false,
        }
    };
    match &src["supportedVersions"] {
        Value::Null => true,
        Value::Array(a) => a.iter().all(|v| v.as_str().is_some_and(matches)),
        Value::String(s) => s.split('&').all(matches),
        _ => false,
    }
}
