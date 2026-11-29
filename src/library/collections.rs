use std::{path::PathBuf, sync::Arc};

use serde::{Deserialize, Serialize};

use super::Track;
use crate::config::{config_path, save_toml};

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct Collection {
    pub name: String,
    #[serde(with = "saved_tracks")]
    pub tracks: Vec<Arc<Track>>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Collections {
    pub likes: Collection,
    pub custom: Vec<Collection>,
    #[serde(skip)]
    path: Option<PathBuf>,
    #[serde(skip)]
    load_failed: bool,
}

/// One reversible edit; rollback keeps the original order without copying the list.
pub(crate) enum MemberEdit {
    Insert(usize, Arc<Track>),
    Remove(usize),
}

impl MemberEdit {
    fn apply(self, tracks: &mut Vec<Arc<Track>>) -> Self {
        match self {
            Self::Insert(at, track) => {
                tracks.insert(at, track);
                Self::Remove(at)
            }
            Self::Remove(at) => Self::Insert(at, tracks.remove(at)),
        }
    }
}

impl Collections {
    pub(crate) fn edit_member(&mut self, index: usize, edit: MemberEdit) -> bool {
        let undo = edit.apply(&mut self.get_mut(index).unwrap().tracks);
        if self.save() {
            return true;
        }
        undo.apply(&mut self.get_mut(index).unwrap().tracks);
        false
    }

    pub fn load() -> Self {
        let path = config_path().with_file_name("collections.toml");
        let loaded = match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).map_err(|err| err.to_string()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err.to_string()),
        };
        let mut collections = loaded.unwrap_or_else(|err| {
            log::warn!("Reading collections: {err}");
            Self {
                load_failed: true,
                ..Self::default()
            }
        });
        collections.path = Some(path);
        collections
    }

    pub fn save(&self) -> bool {
        if self.load_failed {
            return false;
        }
        if let Some(path) = &self.path
            && let Err(err) = save_toml(path, self)
        {
            log::warn!("Saving collections: {err}");
            return false;
        }
        true
    }

    pub fn get(&self, index: usize) -> Option<&Collection> {
        if index == 0 {
            Some(&self.likes)
        } else {
            self.custom.get(index - 1)
        }
    }

    pub fn get_mut(&mut self, index: usize) -> Option<&mut Collection> {
        if index == 0 {
            Some(&mut self.likes)
        } else {
            self.custom.get_mut(index - 1)
        }
    }

    pub fn deduplicate_local(&mut self, library: &[Arc<Track>]) {
        if library.is_empty() {
            return;
        }
        let by_id: std::collections::HashMap<&super::TrackId, &Arc<Track>> =
            library.iter().map(|track| (&track.id, track)).collect();
        for list in std::iter::once(&mut self.likes).chain(&mut self.custom) {
            for entry in &mut list.tracks {
                if entry.local_path().is_some()
                    && let Some(shared) = by_id.get(&entry.id)
                {
                    *entry = Arc::clone(shared);
                }
            }
        }
    }
}

mod saved_tracks {
    use std::{borrow::Cow, ffi::OsStr, time::Duration};

    use serde::{Deserializer, Serializer};

    use super::*;
    use crate::library::{TrackId, TrackOrigin};

    #[derive(Deserialize, Serialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    enum SavedTrack<'a> {
        Local {
            path: Cow<'a, OsStr>,
            title: Cow<'a, str>,
            artist: Cow<'a, str>,
            duration: Duration,
        },
        #[cfg(target_os = "linux")]
        Online {
            reference: Cow<'a, crate::online::OnlineTrack>,
        },
    }

    pub fn serialize<S: Serializer>(
        tracks: &[Arc<Track>],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(tracks.iter().map(|track| match &track.origin {
            TrackOrigin::Local(path) => SavedTrack::Local {
                path: Cow::Borrowed(path.as_os_str()),
                title: Cow::Borrowed(&track.title),
                artist: Cow::Borrowed(&track.artist),
                duration: track.duration,
            },
            #[cfg(target_os = "linux")]
            TrackOrigin::Online(reference) => SavedTrack::Online {
                reference: Cow::Borrowed(reference),
            },
        }))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<Arc<Track>>, D::Error> {
        let mut ids = std::collections::HashSet::new();
        Ok(Vec::<SavedTrack>::deserialize(deserializer)?
            .into_iter()
            .filter_map(|track| match track {
                SavedTrack::Local {
                    path,
                    title,
                    artist,
                    duration,
                } => {
                    let path = PathBuf::from(path.into_owned());
                    Some(Arc::new(Track::new(
                        TrackId::local(&path),
                        TrackOrigin::Local(path),
                        slint::SharedString::from(title.as_ref()),
                        slint::SharedString::from(artist.as_ref()),
                        duration,
                    )))
                }
                #[cfg(target_os = "linux")]
                SavedTrack::Online {
                    reference,
                } => reference.track().ok(),
            })
            .filter(|track| ids.insert(track.id.clone()))
            .collect())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt, time::Duration};

    use super::*;
    use crate::library::{TrackId, TrackOrigin};

    #[test]
    fn failed_member_edits_restore_contents_and_order() {
        let track = |name: &str| {
            let path = PathBuf::from(name);
            Arc::new(Track::new(
                TrackId::local(&path),
                TrackOrigin::Local(path),
                name.into(),
                slint::SharedString::new(),
                Duration::ZERO,
            ))
        };
        let original = vec![track("a"), track("b"), track("c")];
        let mut collections = Collections {
            load_failed: true,
            ..Default::default()
        };
        collections.likes.tracks = original.clone();
        assert!(!collections.edit_member(0, MemberEdit::Remove(1)));
        assert_eq!(collections.likes.tracks, original);
        assert!(!collections.edit_member(0, MemberEdit::Insert(3, track("d"))));
        assert_eq!(collections.likes.tracks, original);
    }

    #[test]
    fn collections_preserve_local_paths_and_online_references() {
        let path = PathBuf::from(OsString::from_vec(b"/music/non-utf8-\xff.flac".to_vec()));
        let local = Arc::new(Track::new(
            TrackId::local(&path),
            TrackOrigin::Local(path),
            "Local".into(),
            "Artist".into(),
            Duration::from_secs(65),
        ));
        let online = crate::online::OnlineTrack::from_info(serde_json::json!({
            "source": "kw", "songmid": "42", "name": "Online", "singer": "Artist",
            "types": [{"type": "128k"}],
        }))
        .unwrap()
        .track()
        .unwrap();
        let mut collections = Collections::default();
        collections.likes.tracks.push(local.clone());
        collections.custom.push(Collection {
            name: "夜间".into(),
            tracks: vec![local.clone(), online.clone(), online.clone()],
        });

        let saved = toml::to_string(&collections).unwrap();
        let restored: Collections = toml::from_str(&saved).unwrap();
        assert_eq!(restored.likes.tracks, std::slice::from_ref(&local));
        assert_eq!(restored.custom[0].name, "夜间");
        assert_eq!(restored.custom[0].tracks, [local, online]);
    }
}
