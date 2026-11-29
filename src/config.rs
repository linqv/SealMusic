use std::path::PathBuf;

use crate::{library::SortKey, player::state::LoopMode};

pub(crate) fn config_path() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home::home_dir().unwrap_or_default().join(".config"))
        .join("sealmusic/config.toml")
}

pub(crate) fn save_toml(
    path: &std::path::Path,
    value: &impl serde::Serialize,
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = path.parent().unwrap();
    std::fs::create_dir_all(dir)?;
    let temp = path.with_extension("tmp");
    std::fs::write(&temp, toml::to_string_pretty(value)?)?;
    std::fs::rename(temp, path)?;
    Ok(())
}

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[serde(default)]
pub struct Config {
    pub song_dir: PathBuf,
    pub current_song_path: Option<PathBuf>,
    #[cfg(target_os = "linux")]
    pub lx_script: Option<crate::online::Script>,
    #[cfg(target_os = "linux")]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub lx_saved_scripts: Vec<crate::online::Script>,
    #[cfg(target_os = "linux")]
    pub online_quality: String,
    #[cfg(target_os = "linux")]
    pub online_search_source: String,
    #[cfg(target_os = "linux")]
    pub current_online: Option<crate::online::OnlineTrack>,
    pub progress: f32,
    pub loop_mode: LoopMode,
    pub shuffle: bool,
    pub sort_key: SortKey,
    pub sort_ascending: bool,
    pub lang: String,
    pub light_ui: bool,
    pub follow_system_theme: bool,
    pub cover_recoloring: bool,
    pub volume: f32,
    pub current_page: i32,
    pub sidebar_expanded: bool,
    pub gallery_viewport_y: f32,
    pub selected_collection: usize,
    pub playing_collection: Option<usize>,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            song_dir: home::home_dir().unwrap_or_default().join("Music"),
            current_song_path: None,
            #[cfg(target_os = "linux")]
            lx_script: None,
            #[cfg(target_os = "linux")]
            lx_saved_scripts: Vec::new(),
            #[cfg(target_os = "linux")]
            online_quality: crate::online::DEFAULT_QUALITY.into(),
            #[cfg(target_os = "linux")]
            online_search_source: crate::online::DEFAULT_SEARCH_SOURCE.into(),
            #[cfg(target_os = "linux")]
            current_online: None,
            progress: 0.,
            loop_mode: LoopMode::Playlist,
            shuffle: false,
            sort_key: SortKey::Title,
            sort_ascending: true,
            lang: String::new(),
            light_ui: false,
            follow_system_theme: true,
            cover_recoloring: true,
            volume: 1.,
            current_page: 0,
            sidebar_expanded: false,
            gallery_viewport_y: 0.,
            selected_collection: 0,
            playing_collection: None,
        }
    }
}

impl Config {
    fn parse(text: &str) -> Result<Self, toml::de::Error> {
        let table: toml::Table = toml::from_str(text)?;
        let legacy_mode = table.get("play_mode").and_then(|v| v.as_str()).map(str::to_owned);
        let has_loop_mode = table.contains_key("loop_mode");
        let has_shuffle = table.contains_key("shuffle");
        let mut cfg: Self = table.try_into()?;
        if let Some(mode) = legacy_mode.as_deref() {
            if !has_loop_mode {
                cfg.loop_mode = if mode == "Recursive" {
                    LoopMode::Track
                } else {
                    LoopMode::Playlist
                };
            }
            if !has_shuffle {
                cfg.shuffle = mode == "Random";
            }
        }
        if cfg.lang != "zh_CN" {
            cfg.lang.clear();
        }
        if !cfg.volume.is_finite() {
            cfg.volume = 1.;
        }
        cfg.volume = cfg.volume.clamp(0., 1.);
        if !cfg.progress.is_finite() || cfg.progress < 0. {
            cfg.progress = 0.;
        }
        cfg.current_page = cfg.current_page.clamp(0, 3);
        if cfg.current_page == 2 {
            cfg.current_page = 0;
        }
        #[cfg(target_os = "linux")]
        if !crate::online::is_quality(&cfg.online_quality) {
            cfg.online_quality = crate::online::DEFAULT_QUALITY.into();
        }
        #[cfg(target_os = "linux")]
        if !crate::online::is_search_source(&cfg.online_search_source) {
            cfg.online_search_source = crate::online::DEFAULT_SEARCH_SOURCE.into();
        }
        Ok(cfg)
    }
    pub fn load() -> Self {
        match std::fs::read_to_string(config_path()) {
            Ok(s) => Self::parse(&s).unwrap_or_else(|e| {
                log::warn!("Invalid configuration: {e}");
                Self::default()
            }),
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    log::warn!("Reading configuration: {e}");
                }
                Self::default()
            }
        }
    }
    pub fn save(&self) -> Result<(), Box<dyn std::error::Error>> {
        save_toml(&config_path(), self)
    }

    #[cfg(target_os = "linux")]
    pub fn save_lx_sources(&self) -> Result<(), Box<dyn std::error::Error>> {
        let path = config_path();
        let mut table = match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str::<toml::Table>(&text)?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
            Err(err) => return Err(err.into()),
        };
        table.remove("lx_script");
        table.remove("lx_saved_scripts");
        if let Some(script) = &self.lx_script {
            table.insert("lx_script".into(), toml::Value::try_from(script)?);
        }
        if !self.lx_saved_scripts.is_empty() {
            table.insert("lx_saved_scripts".into(), toml::Value::try_from(&self.lx_saved_scripts)?);
        }
        save_toml(&path, &table)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn imports_legacy_modes_and_about_without_overwriting_other_fields() {
        for (mode, looping, shuffle) in [
            ("Recursive", LoopMode::Track, false),
            ("Random", LoopMode::Playlist, true),
            ("InOrder", LoopMode::Playlist, false),
        ] {
            let cfg = Config::parse(&format!(
                "play_mode='{mode}'\ncurrent_page=4\nvolume=0.42\nlang='fr'\nshow_spectrum=true"
            ))
            .unwrap();
            assert_eq!(
                (cfg.loop_mode, cfg.shuffle, cfg.current_page, cfg.volume, cfg.lang.as_str()),
                (looping, shuffle, 3, 0.42, "")
            );
            assert!(cfg.cover_recoloring);
        }
        assert!(!Config::parse("cover_recoloring = false").unwrap().cover_recoloring);

        let cfg =
            Config::parse("play_mode='Random'\nloop_mode='None'\nsort_key='ByDuration'").unwrap();
        assert_eq!(cfg.loop_mode, LoopMode::None);
        assert_eq!(cfg.sort_key, SortKey::Duration);
        let saved: toml::Table = toml::to_string(&cfg).unwrap().parse().unwrap();
        assert_eq!(saved["loop_mode"].as_str(), Some("None"));
        assert_eq!(saved["sort_key"].as_str(), Some("ByDuration"));

        #[cfg(target_os = "linux")]
        {
            let cfg =
                Config::parse("online_quality='dsd'\nonline_search_source='unknown'").unwrap();
            assert_eq!(
                (cfg.online_quality.as_str(), cfg.online_search_source.as_str()),
                ("320k", "kw")
            );
        }
    }
}
