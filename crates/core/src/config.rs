use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Deserialize, Serialize, Clone)]
pub struct Config {
    pub game_root: String,
    /// Proton install used by the built-in `umu-run` launch path. Unused (and
    /// optional) when Steam manages Proton via `steam-wrap`.
    pub proton_path: Option<String>,
    /// Real game directory that Steam launches from (its `%command%` target).
    /// `steam-wrap` overlays this directory (using a bind of the same as the
    /// vanilla lower layer) instead of `game_root/base`. Defaults to
    /// `game_root/base` when unset.
    pub steam_game_dir: Option<String>,
    /// Game key (see `games::ALL`); defaults to `gta_sa`.
    pub game: Option<String>,
    pub game_id: Option<String>,
    pub game_exe: Option<String>,
    pub proton_use_wined3d: Option<bool>,
    pub proton_disable_ntsync: Option<bool>,
    pub proton_disable_upscalers: Option<bool>,
    /// Whether `umu-launcher` may update its steamrt runtime on launch.
    /// Defaults to `false`: it avoids re-downloading the runtime every launch
    /// (and the digest-mismatch failure when a cached/mirrored archive is bad).
    pub umu_runtime_update: Option<bool>,
    pub dxvk_hud: Option<String>,
    pub auto_discover: Option<bool>,
    pub mods_dir: Option<String>,
    pub default_profile: Option<String>,
    /// Page-cache preloading before launch: `"off"`, `"prefix"` (default) or
    /// `"full"` (see [`crate::preload`]).
    pub preload: Option<String>,
    /// Write Proton's verbose `steam-<appid>.log`. Off by default to save the
    /// extra I/O of every launch; `--debug` forces it on.
    pub proton_log: Option<bool>,
    /// Print per-phase launch timings. Defaults to `true`.
    pub timings: Option<bool>,
    /// Run the game against a per-launch copy of the Wine prefix on a tmpfs
    /// (`/dev/shm/gta-mo/pfx`), so a long game session cannot evict it from
    /// RAM. Defaults to `true`; the prefix on disk stays as the source of
    /// truth (see [`crate::prefix_ram`]).
    pub prefix_ram: Option<bool>,
    /// When `prefix_ram` is on, also materialize into the tmpfs copy the prefix
    /// file symlinks that point into the Proton install (the `*-windows` DLLs
    /// Wine loads). Defaults to `true`.
    pub prefix_ram_proton: Option<bool>,
    /// Prefetch the Proton runtime (`<proton>/files`) into the page cache in the
    /// background. Defaults to `false` (opt-in, ~1.5 GB).
    pub preload_proton: Option<bool>,
    /// Prefetch umu's `steamrt4` runtime into the page cache in the background.
    /// Defaults to `false` (opt-in).
    pub preload_steamrt: Option<bool>,
    /// Warm umu's Python/umu environment (interpreter, stdlib, site-packages)
    /// during the prewarm, so the next launch does not read it cold. Defaults to
    /// `true`; only takes effect while preloading is not `"off"`.
    pub preload_umu: Option<bool>,
}

impl Config {
    /// The active [`crate::games::GameSpec`] (falls back to the default).
    pub fn game_spec(&self) -> &'static crate::games::GameSpec {
        crate::games::resolve(self.game.as_deref())
    }

    pub fn game_id(&self) -> &str {
        self.game_id
            .as_deref()
            .unwrap_or(self.game_spec().umu_game_id)
    }

    pub fn game_exe(&self) -> &str {
        self.game_exe.as_deref().unwrap_or(self.game_spec().exe)
    }

    /// Proton install for the `umu-run` launch path, if configured.
    pub fn proton_path(&self) -> Option<&str> {
        self.proton_path.as_deref().filter(|p| !p.is_empty())
    }

    /// Real directory Steam runs the game from (`steam-wrap`), if configured.
    pub fn steam_game_dir(&self) -> Option<PathBuf> {
        self.steam_game_dir
            .as_deref()
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
    }

    pub fn proton_use_wined3d(&self) -> bool {
        self.proton_use_wined3d.unwrap_or(true)
    }

    pub fn proton_disable_ntsync(&self) -> bool {
        self.proton_disable_ntsync.unwrap_or(false)
    }

    pub fn proton_disable_upscalers(&self) -> bool {
        self.proton_disable_upscalers.unwrap_or(false)
    }

    /// Whether umu-launcher may update/redownload its runtime. Defaults to
    /// `false` so an already-installed `steamrt4` is reused as-is.
    pub fn umu_runtime_update(&self) -> bool {
        self.umu_runtime_update.unwrap_or(false)
    }

    pub fn auto_discover(&self) -> bool {
        self.auto_discover.unwrap_or(false)
    }

    pub fn dxvk_hud(&self) -> &str {
        self.dxvk_hud
            .as_deref()
            .unwrap_or(self.game_spec().dxvk_hud)
    }

    pub fn default_profile(&self) -> Option<&str> {
        self.default_profile.as_deref()
    }

    /// Selected page-cache preloading mode (`prefix` by default).
    pub fn preload_mode(&self) -> crate::preload::PreloadMode {
        crate::preload::PreloadMode::parse(self.preload.as_deref())
    }

    /// Whether Proton's verbose log file should be written.
    pub fn proton_log(&self) -> bool {
        self.proton_log.unwrap_or(false)
    }

    /// Whether per-phase launch timings are printed. Defaults to `true`.
    pub fn timings(&self) -> bool {
        self.timings.unwrap_or(true)
    }

    /// Whether the Wine prefix runs from a tmpfs copy. Defaults to `true`.
    pub fn prefix_ram(&self) -> bool {
        self.prefix_ram.unwrap_or(true)
    }

    /// Whether to materialize Proton symlinks into the tmpfs prefix. Defaults
    /// to `false`: with the prefix already on tmpfs, copying the DLLs only
    /// duplicates hundreds of MB.
    pub fn prefix_ram_proton(&self) -> bool {
        self.prefix_ram_proton.unwrap_or(false)
    }

    /// Whether to prefetch the Proton runtime. Defaults to `false`.
    pub fn preload_proton(&self) -> bool {
        self.preload_proton.unwrap_or(false)
    }

    /// Whether to prefetch umu's steamrt runtime. Defaults to `false`.
    pub fn preload_steamrt(&self) -> bool {
        self.preload_steamrt.unwrap_or(false)
    }

    /// Whether to warm umu's Python environment during the prewarm. Defaults to
    /// `true`.
    pub fn preload_umu(&self) -> bool {
        self.preload_umu.unwrap_or(true)
    }
}

pub struct RuntimePaths {
    pub base_game: PathBuf,
    pub mods_dir: PathBuf,
    pub wine_prefix: PathBuf,
    pub profiles_root: PathBuf,
    pub merged: PathBuf,
}

pub struct ProfilePaths {
    pub upper: PathBuf,
    pub work: PathBuf,
    pub log_dir: PathBuf,
}

impl RuntimePaths {
    pub fn from_config(config: &Config) -> Self {
        let game_root = PathBuf::from(&config.game_root);
        let mods_dir = config
            .mods_dir
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| game_root.join("mods"));

        Self {
            profiles_root: game_root.join("run/profiles"),
            merged: game_root.join("run/merged"),
            base_game: game_root.join("base"),
            mods_dir,
            wine_prefix: game_root.join("pfx"),
        }
    }

    /// Stable mount point for the read-only bind of the real game directory
    /// that `steam-wrap` uses as the vanilla lower layer.
    pub fn steam_base_view(&self) -> PathBuf {
        self.base_game
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join("run/steam-base")
    }

    pub fn profile_paths(&self, slug: &str) -> ProfilePaths {
        let base = self.profiles_root.join(slug);
        ProfilePaths {
            upper: base.join("upper"),
            work: base.join("work"),
            log_dir: base.join("logs"),
        }
    }
}

pub fn config_dir_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("gta-mo"))
}

/// XDG applications dir (`$XDG_DATA_HOME/applications`), where per-profile
/// `.desktop` entries are written.
pub fn applications_dir() -> Option<PathBuf> {
    Some(dirs::data_dir()?.join("applications"))
}

/// Base directory for gta-mo caches (`$XDG_CACHE_HOME/gta-mo` or
/// `~/.cache/gta-mo`).
pub fn cache_dir_path() -> Option<PathBuf> {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .map(|d| d.join("gta-mo"))
}

pub fn find_config_file() -> Option<PathBuf> {
    if let Ok(val) = std::env::var("GTA_MO_CONFIG") {
        let p = PathBuf::from(val);
        if p.exists() {
            return Some(p);
        }
        crate::log::warn(format!(
            "GTA_MO_CONFIG apunta a un archivo inexistente: {}",
            p.display()
        ));
    }

    let local = PathBuf::from("config.toml");
    if local.exists() {
        return Some(local);
    }

    let xdg = dirs::config_dir()?.join("gta-mo/config.toml");
    if xdg.exists() {
        return Some(xdg);
    }

    None
}

pub fn db_path() -> PathBuf {
    if let Ok(val) = std::env::var("GTA_MO_DB") {
        return PathBuf::from(val);
    }
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("gta-mo/organizer.db")
}

pub fn lockfile_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
        if dir.is_dir() {
            return dir.join("gta-mo-launcher.lock");
        }
    }
    // No user runtime dir (sudo, cron, some Steam setups): use a per-user
    // directory created with mode 0700 instead of the world-writable /tmp,
    // which would allow a symlink attack on the lock file.
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join("gta-mo");
    create_private_dir(&dir);
    dir.join("gta-mo-launcher.lock")
}

#[cfg(unix)]
fn create_private_dir(dir: &std::path::Path) {
    use std::os::unix::fs::DirBuilderExt;
    let _ = std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir);
}

#[cfg(not(unix))]
fn create_private_dir(dir: &std::path::Path) {
    let _ = std::fs::create_dir_all(dir);
}

pub fn load_config() -> anyhow::Result<Config> {
    let path = find_config_file()
        .ok_or_else(|| anyhow::anyhow!("Archivo de configuración no encontrado. Buscado en:\n  - $GTA_MO_CONFIG\n  - ./config.toml\n  - $XDG_CONFIG_HOME/gta-mo/config.toml"))?;
    let content = std::fs::read_to_string(&path)?;
    let config: Config = toml::from_str(&content)?;

    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(toml_str: &str) -> Config {
        toml::from_str(toml_str).unwrap()
    }

    #[test]
    fn steam_game_dir_and_proton_path_are_optional() {
        let c = parse("game_root = \"/games/gta\"\n");
        assert!(c.proton_path().is_none());
        assert!(c.steam_game_dir().is_none());

        let c = parse(
            "game_root = \"/games/gta\"\n\
             steam_game_dir = \"/steam/GTAIV\"\n",
        );
        assert_eq!(
            c.steam_game_dir().as_deref(),
            Some(std::path::Path::new("/steam/GTAIV"))
        );

        // Empty strings are treated as "not configured".
        let c = parse(
            "game_root = \"/games/gta\"\n\
             proton_path = \"\"\n\
             steam_game_dir = \"\"\n",
        );
        assert!(c.proton_path().is_none());
        assert!(c.steam_game_dir().is_none());
    }

    #[test]
    fn steam_base_view_lives_under_game_root() {
        let c = parse("game_root = \"/games/gta\"\n");
        let paths = RuntimePaths::from_config(&c);
        assert_eq!(
            paths.steam_base_view(),
            std::path::Path::new("/games/gta/run/steam-base")
        );
    }
}
