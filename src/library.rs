//! The workshop items Steam has on disk (app 431960): what "Установлено" shows.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde::de::IgnoredAny;

/// Fault-tolerant field wrapper: keeps a string when present, silently ignores
/// null or non-string values (matching the previous `serde_json::Value` read).
#[derive(Deserialize)]
#[serde(untagged)]
enum MaybeString {
    Str(String),
    Other(IgnoredAny),
}

impl MaybeString {
    fn into_string(self) -> Option<String> {
        match self {
            MaybeString::Str(s) => Some(s),
            MaybeString::Other(_) => None,
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum MaybeBool {
    Bool(bool),
    Other(IgnoredAny),
}

impl MaybeBool {
    fn into_bool(self) -> bool {
        matches!(self, MaybeBool::Bool(true))
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum MaybeTags {
    List(Vec<MaybeString>),
    Other(IgnoredAny),
}

impl MaybeTags {
    fn into_vec(self) -> Vec<String> {
        match self {
            MaybeTags::List(list) => list.into_iter().filter_map(MaybeString::into_string).collect(),
            MaybeTags::Other(_) => Vec::new(),
        }
    }
}

/// Scans `general.properties` without allocating a map or property values:
/// returns true when any key other than `schemecolor` is present.
struct MaybeProperties(bool);

impl<'de> Deserialize<'de> for MaybeProperties {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visit;
        impl<'de> serde::de::Visitor<'de> for Visit {
            type Value = MaybeProperties;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("properties object or any JSON value")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut customizable = false;
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    if key != "schemecolor" {
                        customizable = true;
                    }
                    let _: IgnoredAny = map.next_value()?;
                }
                Ok(MaybeProperties(customizable))
            }

            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(MaybeProperties(false))
            }

            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(MaybeProperties(false))
            }

            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(MaybeProperties(false))
            }

            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(MaybeProperties(false))
            }

            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(MaybeProperties(false))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(MaybeProperties(false))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(MaybeProperties(false))
            }
        }
        deserializer.deserialize_any(Visit)
    }
}

impl MaybeProperties {
    fn is_customizable(&self) -> bool {
        self.0
    }
}

/// Streams `general` without buffering into `serde::__private::de::Content`,
/// ignoring non-object values and skipping unreferenced keys/values directly.
#[derive(Default)]
struct ProjectGeneral {
    supportsaudioprocessing: bool,
    customizable: bool,
}

impl<'de> Deserialize<'de> for ProjectGeneral {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visit;
        impl<'de> serde::de::Visitor<'de> for Visit {
            type Value = ProjectGeneral;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("general object or any JSON value")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut out = ProjectGeneral::default();
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    match key.as_ref() {
                        "supportsaudioprocessing" => {
                            out.supportsaudioprocessing = map.next_value::<MaybeBool>()?.into_bool();
                        }
                        "properties" => {
                            out.customizable = map.next_value::<MaybeProperties>()?.is_customizable();
                        }
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }
                Ok(out)
            }

            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(ProjectGeneral::default())
            }

            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(ProjectGeneral::default())
            }

            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(ProjectGeneral::default())
            }

            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(ProjectGeneral::default())
            }

            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(ProjectGeneral::default())
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(ProjectGeneral::default())
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(ProjectGeneral::default())
            }
        }
        deserializer.deserialize_any(Visit)
    }
}

/// Typed subset of `project.json` needed for the installed list: skips
/// allocating unused fields (descriptions, property values, etc.).
#[derive(Deserialize, Default)]
#[serde(default)]
struct ProjectMeta {
    title: Option<MaybeString>,
    #[serde(rename = "type")]
    kind: Option<MaybeString>,
    preview: Option<MaybeString>,
    tags: Option<MaybeTags>,
    approved: Option<MaybeBool>,
    contentrating: Option<MaybeString>,
    dependency: Option<MaybeString>,
    general: ProjectGeneral,
}

#[derive(Clone, Debug)]
pub struct Installed {
    pub id: u64,
    pub dir: PathBuf,
    pub title: String,
    /// scene, video, web, application.
    pub kind: String,
    pub preview: Option<PathBuf>,
    pub tags: Vec<String>,
    /// What "Показать только" asks about, as project.json has it.
    pub approved: bool,
    pub audio_responsive: bool,
    /// It has properties of its own (the scheme colour is every wallpaper's).
    pub customizable: bool,
    /// Everyone, Questionable, Mature.
    pub rating: String,
    /// Seconds since the epoch.
    pub modified: u64,
    /// A preset: the wallpaper it is a preset of, which it cannot be had without.
    pub dependency: Option<u64>,
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

/// The Steam library folders: the client's own and the ones libraryfolders.vdf names.
pub fn libraries() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut add = |p: PathBuf| {
        if let Ok(real) = p.canonicalize()
            && real.join("steamapps").is_dir()
            && !out.contains(&real)
        {
            out.push(real);
        }
    };
    // The client's own folder: native, the old link, Flatpak, Snap.
    let roots = [
        home().join(".local/share/Steam"),
        home().join(".steam/steam"),
        home().join(".var/app/com.valvesoftware.Steam/.local/share/Steam"),
        home().join("snap/steam/common/.local/share/Steam"),
    ];
    for root in roots {
        let vdf = std::fs::read_to_string(root.join("steamapps/libraryfolders.vdf")).unwrap_or_default();
        add(root);
        for line in vdf.lines() {
            let mut parts = line.split('"').filter(|p| !p.trim().is_empty());
            if parts.next() == Some("path")
                && let Some(path) = parts.next()
            {
                add(PathBuf::from(path));
            }
        }
    }
    out
}

/// Wallpaper Engine's own assets: without them no scene renders.
pub fn assets() -> Option<PathBuf> {
    libraries().into_iter().map(|l| l.join("steamapps/common/wallpaper_engine/assets")).find(|p| p.is_dir())
}

fn parse_project(bytes: &[u8]) -> Option<ProjectMeta> {
    serde_json::from_slice(bytes).ok()
}

fn read_item(dir: &Path) -> Option<Installed> {
    let id = dir.file_name()?.to_str()?.parse::<u64>().ok()?;
    let bytes = std::fs::read(dir.join("project.json")).ok()?;
    let meta = parse_project(&bytes)?;
    let preview_name = meta.preview.and_then(MaybeString::into_string).unwrap_or_default();
    let preview = (!preview_name.is_empty()).then(|| dir.join(&preview_name)).filter(|p| p.is_file());
    let modified = std::fs::metadata(dir)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    let mut kind = meta.kind.and_then(MaybeString::into_string).unwrap_or_default().to_lowercase();
    if kind.is_empty() {
        kind = "scene".into();
    }
    let general = meta.general;
    let title = meta
        .title
        .and_then(MaybeString::into_string)
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| id.to_string());
    let rating = meta
        .contentrating
        .and_then(MaybeString::into_string)
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| "Everyone".into());
    Some(Installed {
        id,
        dir: dir.to_owned(),
        title,
        kind,
        preview,
        tags: meta.tags.map(MaybeTags::into_vec).unwrap_or_default(),
        approved: meta.approved.is_some_and(MaybeBool::into_bool),
        audio_responsive: general.supportsaudioprocessing,
        customizable: general.customizable,
        rating,
        modified,
        dependency: meta.dependency.and_then(MaybeString::into_string).and_then(|s| s.parse().ok()),
    })
}

/// Take a workshop item off the disk. Steam does that itself after an
/// unsubscribe, but only when it gets round to it (often at its next start),
/// and until then the wallpaper would still stand among the installed ones.
/// Only a folder that is a workshop item of this app is touched.
pub fn remove(dir: &Path) -> Result<(), String> {
    let content = format!("steamapps/workshop/content/{}", crate::steam::APP);
    let is_item = dir.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.parse::<u64>().is_ok())
        && dir.parent().is_some_and(|parent| parent.ends_with(&content));
    if !is_item {
        return Err(format!("{} is not a workshop item", dir.display()));
    }
    match std::fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", dir.display())),
    }
}

pub fn installed() -> Vec<Installed> {
    let mut out = Vec::new();
    for library in libraries() {
        let Ok(dirs) =
            std::fs::read_dir(library.join(format!("steamapps/workshop/content/{}", crate::steam::APP)))
        else {
            continue;
        };
        out.extend(dirs.flatten().filter_map(|d| read_item(&d.path())));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_workshop_item_is_removed_from_the_disk() {
        let root = std::env::temp_dir().join(format!("we-linux-remove-{}", std::process::id()));
        let item = root.join(format!("steamapps/workshop/content/{}/123456", crate::steam::APP));
        std::fs::create_dir_all(item.join("materials")).unwrap();
        std::fs::write(item.join("project.json"), "{}").unwrap();
        // Not an item: the folder of all items, a folder beside them, a home.
        assert!(remove(item.parent().unwrap()).is_err());
        assert!(remove(&root.join("steamapps/workshop/content/1/123456")).is_err());
        assert!(remove(&root).is_err());
        assert!(item.is_dir());
        assert!(remove(&item).is_ok());
        assert!(!item.exists());
        // Gone already is as good as removed.
        assert!(remove(&item).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn typed_project_meta_parses_standard_and_malformed_fields() {
        let dir = std::env::temp_dir().join(format!("we-linux-lib-meta-{}", std::process::id()));
        let item_dir = dir.join("999001");
        let _ = std::fs::create_dir_all(&item_dir);
        std::fs::write(item_dir.join("preview.jpg"), b"x").unwrap();
        std::fs::write(
            item_dir.join("project.json"),
            br#"{
                "title": "Rainy Neon",
                "type": "Scene",
                "preview": "preview.jpg",
                "tags": ["Anime", 42, "Cyberpunk"],
                "approved": true,
                "contentrating": "Questionable",
                "dependency": "12345",
                "description": "ignored long text",
                "general": {
                    "supportsaudioprocessing": true,
                    "properties": {
                        "schemecolor": {"value": "0 0 0"},
                        "speed": {"value": 1.5, "nested": [1, 2, 3]}
                    }
                }
            }"#,
        )
        .unwrap();
        let item = read_item(&item_dir).unwrap();
        assert_eq!(item.id, 999001);
        assert_eq!(item.title, "Rainy Neon");
        assert_eq!(item.kind, "scene");
        assert_eq!(item.preview, Some(item_dir.join("preview.jpg")));
        assert_eq!(item.tags, ["Anime", "Cyberpunk"]);
        assert!(item.approved && item.audio_responsive && item.customizable);
        assert_eq!(item.rating, "Questionable");
        assert_eq!(item.dependency, Some(12345));

        // Non-string/null/wrong-typed fields fall back to defaults instead of dropping the item.
        std::fs::write(
            item_dir.join("project.json"),
            br#"{"title": 123, "tags": null, "approved": "yes", "general": []}"#,
        )
        .unwrap();
        let fallback = read_item(&item_dir).unwrap();
        assert_eq!(fallback.title, "999001");
        assert_eq!(fallback.kind, "scene");
        assert!(fallback.preview.is_none());
        assert!(fallback.tags.is_empty());
        assert!(!fallback.approved && !fallback.audio_responsive && !fallback.customizable);
        assert_eq!(fallback.rating, "Everyone");
        assert_eq!(fallback.dependency, None);

        // `general` with null, only `schemecolor`, or unknown fields streams cleanly.
        std::fs::write(
            item_dir.join("project.json"),
            br#"{"general": {"extra": [1, 2], "properties": {"schemecolor": {"value": "0 0 0"}}}}"#,
        )
        .unwrap();
        let scheme_only = read_item(&item_dir).unwrap();
        assert!(!scheme_only.customizable && !scheme_only.audio_responsive);

        std::fs::write(item_dir.join("project.json"), br#"{"general": null}"#).unwrap();
        let null_general = read_item(&item_dir).unwrap();
        assert!(!null_general.customizable && !null_general.audio_responsive);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
