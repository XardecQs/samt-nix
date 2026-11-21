use std::collections::HashMap;
use std::io::IsTerminal;
use std::io::{BufRead, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::{config, db, mount_state, overlay, preload, preload::PreloadMode, resolver, upper};

pub struct LaunchEngine;

/// Set when the process receives SIGTERM/SIGINT. The handler does **not** kill
/// the process: it stays alive so the launcher can write its trailer
/// (`resultado: cancelado` + `fin`) instead of the log being cut mid-run. It
/// doubles as the cooperative `stop` flag for the page-cache warm.
static CANCELED: AtomicBool = AtomicBool::new(false);
/// Number of cancel signals seen; the second one force-quits.
static CANCEL_COUNT: AtomicUsize = AtomicUsize::new(0);

extern "C" fn on_cancel_signal(sig: libc::c_int) {
    CANCELED.store(true, Ordering::SeqCst);
    if CANCEL_COUNT.fetch_add(1, Ordering::SeqCst) >= 1 {
        // Second signal: restore the default action and re-raise so the user
        // can always force-quit a stuck launch/preload.
        unsafe {
            libc::signal(sig, libc::SIG_DFL);
            libc::raise(sig);
        }
    }
}

/// Installs SIGTERM/SIGINT handlers that mark the run as canceled. Used by the
/// GUI's **Detener** (SIGTERM to the process group) and terminal Ctrl+C so the
/// launch/preload log gets a proper `resultado`/`fin` trailer. The child
/// `umu`/Proton processes still receive the signal (same process group).
pub fn install_cancel_handler() {
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_cancel_signal as *const () as usize;
        action.sa_flags = 0;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut());
        libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut());
    }
}

/// Whether a cancel signal has been received.
fn canceled() -> bool {
    CANCELED.load(Ordering::SeqCst)
}

/// Writes the `fin:` trailer to a run log, if there is one, so its end time is
/// always recoverable even for preloads and canceled runs.
fn write_fin(launch_log: Option<&LaunchLog>) {
    if let Some(l) = launch_log {
        let fin = format_local_time(now_unix(), "%Y-%m-%d %H:%M:%S %z").unwrap_or_default();
        l.write(&format!("fin: {fin}"));
    }
}

/// umu's `steamrt4` runtime directory (`$XDG_DATA_HOME/umu/steamrt4`),
/// optionally overridden with `GTA_MO_STEAMRT_DIR` (mainly for tests).
fn steamrt_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("GTA_MO_STEAMRT_DIR") {
        let p = PathBuf::from(dir);
        return p.is_dir().then_some(p);
    }
    let p = dirs::data_dir()?.join("umu/steamrt4");
    p.is_dir().then_some(p)
}

/// Per-launch (or per-preload) log file. It holds the high-level launcher
/// messages and, for launches, through the tee in [`LaunchEngine::run_umu`], the
/// raw `umu`/Proton output. One file per run lives in the profile's `logs/`
/// dir; the newest 20 of each kind are kept.
pub struct LaunchLog {
    path: PathBuf,
    /// When set, occurrences of this path (the user's home) are masked as
    /// `/home/****` so the log is safe to share.
    redact: Option<String>,
}

impl LaunchLog {
    /// Creates `launch-<unix-seconds>.log` under `dir`, writes the header
    /// (launcher version, start time, environment) and prunes old ones.
    pub fn create(dir: &Path, redact: Option<String>) -> anyhow::Result<Self> {
        Self::create_kind(dir, "launch", "registro de lanzamiento", redact)
    }

    /// Like [`LaunchLog::create`] but with a custom file prefix and header
    /// title (`preload` logs use `preload-<ts>.log`).
    pub fn create_kind(
        dir: &Path,
        kind: &str,
        title: &str,
        redact: Option<String>,
    ) -> anyhow::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let path = dir.join(format!("{kind}-{secs}.log"));
        {
            let mut f = std::fs::File::create(&path)?;
            writeln!(f, "=== gta-mo — {title} ===")?;
            writeln!(f, "gta-mo: {}", crate::VERSION)?;
            let when =
                format_local_time(secs, "%Y-%m-%d %H:%M:%S %z").unwrap_or_else(|| secs.to_string());
            writeln!(f, "inicio: {when} (unix {secs})")?;
            let env = environment_lines();
            if !env.is_empty() {
                writeln!(f)?;
                for line in env {
                    writeln!(f, "{line}")?;
                }
            }
        }
        prune_logs(dir, kind, 20);
        Ok(Self { path, redact })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Appends one line to the log file (best-effort; never fails a launch).
    pub fn write(&self, msg: &str) {
        let msg = mask_home(msg, self.redact.as_deref());
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            let _ = writeln!(f, "{msg}");
        }
    }
}

/// The home directory to mask when redaction is requested.
fn redact_target(redact: bool) -> Option<String> {
    if !redact {
        return None;
    }
    std::env::var("HOME").ok().filter(|h| !h.is_empty())
}

/// Replaces every occurrence of the user's home (`home`) with `/home/****`.
fn mask_home(msg: &str, home: Option<&str>) -> String {
    match home {
        Some(h) if !h.is_empty() => msg.replace(h, "/home/****"),
        _ => msg.to_string(),
    }
}

/// Formats a unix timestamp in the local timezone with `fmt` (strftime syntax),
/// e.g. `%Y-%m-%d %H:%M:%S %z`. Returns `None` if formatting fails.
fn format_local_time(secs: u64, fmt: &str) -> Option<String> {
    let t = secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return None;
    }
    let fmt = std::ffi::CString::new(fmt).ok()?;
    let mut buf: [libc::c_char; 64] = [0; 64];
    let n = unsafe { libc::strftime(buf.as_mut_ptr(), buf.len(), fmt.as_ptr(), &tm) };
    if n == 0 {
        return None;
    }
    let bytes: Vec<u8> = buf[..n].iter().map(|&c| c as u8).collect();
    String::from_utf8(bytes).ok()
}

/// `HH:MM:SS.mmm` in local time (for the per-line timeline).
fn clock_hms_millis() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let hms = format_local_time(now.as_secs(), "%H:%M:%S").unwrap_or_default();
    format!("{hms}.{:03}", now.subsec_millis())
}

/// Environment lines for the log header (best-effort; missing data is omitted).
/// Mirrors the launcher/what-can-I-say-my-machine block PrismLauncher prints.
fn environment_lines() -> Vec<String> {
    let mut out = Vec::new();
    match (os_pretty_name(), kernel_release()) {
        (Some(os), Some(k)) => out.push(format!("SO: {os} | linux | {k}")),
        (Some(os), None) => out.push(format!("SO: {os} | linux")),
        (None, Some(k)) => out.push(format!("SO: linux | {k}")),
        (None, None) => {}
    }
    if let Some(cpu) = cpu_model() {
        out.push(format!("CPU: {cpu}"));
    }
    if let Some((total, avail)) = mem_info_mib() {
        out.push(format!("RAM: {total} MiB (available: {avail} MiB)"));
    }
    if let Some(p) = memory_pressure() {
        out.push(format!("Presión de memoria: {p}"));
    }
    if let Some(free) = shm_free_mib() {
        out.push(format!("/dev/shm: {free} MiB libres"));
    }
    if let Some(gpu) = gpu_info() {
        out.push(format!("GPU: {gpu}"));
    }
    // State of the tmpfs Wine prefix copy (fresh/reused), so a launch log makes
    // it clear whether it was rebuilt this run.
    match crate::prefix_ram::status() {
        Some(_) => {
            let mib = crate::prefix_ram::prepared_bytes() as f64 / 1_048_576.0;
            out.push(format!("Prefijo tmpfs: preparado ({mib:.0} MiB)"));
        }
        None => out.push("Prefijo tmpfs: no preparado".into()),
    }
    if let Ok(v) = std::env::var("STEAM_COMPAT_LIBRARY_PATHS") {
        out.push(format!("env STEAM_COMPAT_LIBRARY_PATHS={v}"));
    }
    out
}

/// Memory PSI (`some avg10=…`) from `/proc/pressure/memory`, best-effort.
fn memory_pressure() -> Option<String> {
    let content = std::fs::read_to_string("/proc/pressure/memory").ok()?;
    let some = content.lines().find(|l| l.starts_with("some"))?;
    let avg10 = some
        .split_whitespace()
        .find_map(|t| t.strip_prefix("avg10="))?;
    Some(format!("some avg10={avg10}"))
}

/// Free space on `/dev/shm` in MiB (via `statvfs`), best-effort.
fn shm_free_mib() -> Option<u64> {
    let path = std::ffi::CString::new("/dev/shm").ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut st) } != 0 {
        return None;
    }
    Some((st.f_bavail as u64 * st.f_frsize as u64) / 1_048_576)
}

fn os_pretty_name() -> Option<String> {
    let content = std::fs::read_to_string("/etc/os-release").ok()?;
    content.lines().find_map(|l| {
        l.strip_prefix("PRETTY_NAME=")
            .map(|v| v.trim().trim_matches('"').to_string())
    })
}

fn kernel_release() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn cpu_model() -> Option<String> {
    let content = std::fs::read_to_string("/proc/cpuinfo").ok()?;
    content
        .lines()
        .find_map(|l| {
            l.strip_prefix("model name")
                .and_then(|r| r.split_once(':'))
                .map(|(_, v)| v.trim().to_string())
        })
        .filter(|s| !s.is_empty())
}

fn mem_info_mib() -> Option<(u64, u64)> {
    let content = std::fs::read_to_string("/proc/meminfo").ok()?;
    let read = |key: &str| -> Option<u64> {
        content.lines().find_map(|l| {
            l.strip_prefix(key)
                .and_then(|r| r.split_whitespace().next())
                .and_then(|n| n.parse::<u64>().ok())
        })
    };
    Some((read("MemTotal:")? / 1024, read("MemAvailable:")? / 1024))
}

/// Best-effort GPU line. Prefers `lspci -nn` (a readable name like
/// `Intel Corporation Skylake GT2 [HD Graphics 520]`) when `pciutils` is on
/// `PATH`, and falls back to `/sys/class/drm/<card>/device/uevent`
/// (`<driver> (<PCI_ID>)`).
fn gpu_info() -> Option<String> {
    gpu_info_lspci().or_else(gpu_info_sysfs)
}

/// Readable GPU name parsed from `lspci -nn`. `None` when `lspci` is missing or
/// no display controller is found.
fn gpu_info_lspci() -> Option<String> {
    let out = std::process::Command::new("lspci")
        .arg("-nn")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_lspci_gpu(&String::from_utf8_lossy(&out.stdout))
}

/// Picks the first display controller line out of `lspci -nn` output and turns
/// `00:02.0 VGA compatible controller [0300]: Intel Corporation … [8086:5916]`
/// into `Intel Corporation …`.
fn parse_lspci_gpu(text: &str) -> Option<String> {
    for line in text.lines() {
        let is_gpu = line.contains("VGA compatible controller")
            || line.contains("3D controller")
            || line.contains("Display controller");
        if !is_gpu {
            continue;
        }
        let Some(desc) = line
            .split_once("]: ")
            .map(|(_, d)| d)
            .or_else(|| line.split_once(": ").map(|(_, d)| d))
        else {
            continue;
        };
        // Drop the trailing `[8086:5916]`.
        let name = desc.rsplit_once(" [").map(|(n, _)| n).unwrap_or(desc);
        let name = name.trim();
        if !name.is_empty() {
            return Some(name.to_string());
        }
    }
    None
}

/// GPU line from `/sys/class/drm/<card>/device/uevent` (`<driver> (<PCI_ID>)`).
fn gpu_info_sysfs() -> Option<String> {
    let entries = std::fs::read_dir("/sys/class/drm").ok()?;
    for e in entries.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("card") || name.contains('-') {
            continue;
        }
        let Ok(uevent) = std::fs::read_to_string(e.path().join("device/uevent")) else {
            continue;
        };
        let mut driver = None;
        let mut pci = None;
        for line in uevent.lines() {
            if let Some(v) = line.strip_prefix("DRIVER=") {
                driver = Some(v.trim().to_string());
            } else if let Some(v) = line.strip_prefix("PCI_ID=") {
                pci = Some(v.trim().to_string());
            }
        }
        if let Some(d) = driver {
            return Some(match pci {
                Some(p) if !p.is_empty() => format!("{d} ({p})"),
                _ => d,
            });
        }
    }
    None
}

/// Current unix timestamp in seconds.
fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Keeps only the newest `keep` `<prefix>-*.log` files in `dir`.
fn prune_logs(dir: &Path, prefix: &str, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut logs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with(prefix) && n.ends_with(".log"))
                .unwrap_or(false)
        })
        .collect();
    if logs.len() <= keep {
        return;
    }
    logs.sort();
    for old in &logs[..logs.len() - keep] {
        let _ = std::fs::remove_file(old);
    }
}

/// Startup phases of `umu` reported by the watcher: `comm` substring → label.
const UMU_PHASES: &[(&str, &str)] = &[
    ("bwrap", "bwrap"),
    ("python", "python"),
    ("wine", "wine"),
    ("pressure-vessel", "pressure"),
    ("proton", "proton"),
];

/// Lowercased `comm` + `cmdline` of all running processes (best-effort), for
/// the umu startup phase tracer. `cmdline` is included because `comm` is
/// truncated to 15 bytes and some phases (e.g. umu's `python`) are only
/// identifiable from argv; matching the whole signature is more robust.
fn running_signatures() -> Vec<String> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return out;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if let Some(sig) = process_signature(&name) {
            out.push(sig);
        }
    }
    out
}

/// Lowercased `"<comm> <cmdline>"` for a pid, if readable.
fn process_signature(pid: &str) -> Option<String> {
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    let cmdline = std::fs::read_to_string(format!("/proc/{pid}/cmdline"))
        .map(|c| c.replace('\0', " "))
        .unwrap_or_default();
    Some(format!("{} {}", comm.trim(), cmdline).to_ascii_lowercase())
}

/// Whether any process signature contains the phase `needle`.
fn phase_needle_seen(signatures: &[String], needle: &str) -> bool {
    signatures.iter().any(|s| s.contains(needle))
}

/// Forwards every line of `reader` to stdout (or stderr) and appends it to
/// `log_path` when given. `on_first_line` (shared by the stdout and stderr
/// tees) runs exactly once, before the first line is written. Each line is
/// prefixed with `[HH:MM:SS.mmm +X.XXs]` (wall clock + time since `umu` spawn)
/// and, when `redact` is set, the user's home is masked.
fn tee_output<R: std::io::Read + Send + 'static>(
    reader: R,
    log_path: &Path,
    to_stderr: bool,
    on_first_line: Option<Arc<dyn Fn() + Send + Sync>>,
    spawn_at: Option<Instant>,
    redact: Option<String>,
) -> std::thread::JoinHandle<()> {
    let path = log_path.to_path_buf();
    std::thread::spawn(move || {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .ok();
        let mut on_first_line = on_first_line;
        for line in std::io::BufReader::new(reader)
            .lines()
            .map_while(Result::ok)
        {
            if let Some(cb) = on_first_line.take() {
                cb();
            }
            let line = mask_home(&line, redact.as_deref());
            let line = match spawn_at {
                Some(t) => format!(
                    "[{} +{:.2}s] {line}",
                    clock_hms_millis(),
                    t.elapsed().as_secs_f64()
                ),
                None => line,
            };
            if to_stderr {
                eprintln!("{line}");
            } else {
                println!("{line}");
            }
            if let Some(f) = file.as_mut() {
                let _ = writeln!(f, "{line}");
            }
        }
    })
}

/// Config, runtime paths, the open database and the launcher lock, held for the
/// duration of a launch or a manual mount.
struct Bootstrap {
    cfg: config::Config,
    paths: config::RuntimePaths,
    conn: rusqlite::Connection,
    /// Kept alive until the launcher/mount is done: releasing it would let a
    /// second instance start. After a `fork` the daemon shares this lock.
    _lock: std::fs::File,
}

/// Everything needed to mount the overlay for a profile, resolved from the DB.
struct Prepared {
    profile: db::Profile,
    ppaths: config::ProfilePaths,
    resolved: Vec<String>,
    modloader_entries: Vec<(String, i64)>,
    violations: Vec<crate::constraints::Violation>,
    /// Per-folder option selections for the enabled mods (folder -> {group: value}).
    options_by_folder: HashMap<String, HashMap<String, String>>,
    /// Logical folder name -> path relative to the mods directory.
    mod_paths: crate::layout::ModPaths,
    /// All known mods of the profile for the log: `(folder, enabled, hidden)`.
    mods_log: Vec<(String, bool, bool)>,
}

/// Fills the manifest `default`s for a mod's option groups. Disk lookups use
/// `rel_path` (the layout may be `external/<mod>`, not just `<mod>`).
fn effective_options_for(
    mods_dir: &Path,
    m: &db::ModEntry,
    selected: &HashMap<String, String>,
) -> HashMap<String, String> {
    crate::meta::fill_option_defaults(mods_dir, &m.rel_path, selected)
}

/// Result of [`LaunchEngine::mount`].
pub struct MountOutcome {
    /// Set instead of `info` for `--dry-run` and for discover/clean shortcuts.
    pub dry_run: Option<String>,
    pub info: Option<mount_state::MountInfo>,
}

/// Result of [`LaunchEngine::unmount`].
pub struct UnmountOutcome {
    pub info: mount_state::MountInfo,
    pub capture: Option<upper::CaptureReport>,
    pub discarded: bool,
    /// True when a captured mod was registered in the database.
    pub registered: bool,
}

#[derive(Debug, Clone)]
pub struct LaunchOptions {
    pub dry_run: bool,
    pub debug: bool,
    pub discover: bool,
    pub clean: bool,
    pub auto_discover: bool,
    pub profile: Option<String>,
    pub deps_enable: bool,
    pub deps_ignore: bool,
    /// CLI override for the page-cache preload mode (falls back to the config).
    pub preload: Option<PreloadMode>,
    /// Skip the `full` preload confirmation prompt.
    pub preload_yes: bool,
    /// CLI override for running the Wine prefix from tmpfs (falls back to the
    /// config).
    pub prefix_ram: Option<bool>,
    /// CLI override: materialize Proton symlinks into the tmpfs prefix.
    pub prefix_ram_proton: Option<bool>,
    /// CLI override: prefetch the Proton runtime.
    pub preload_proton: Option<bool>,
    /// CLI override: prefetch umu's steamrt runtime.
    pub preload_steamrt: Option<bool>,
    /// CLI override: warm umu's Python environment during the prewarm.
    pub preload_umu: Option<bool>,
    /// Mask the user's home directory (`/home/<user>` → `/home/****`) in the
    /// launch log and in the teed `umu`/Proton output (safe to share).
    pub redact: bool,
}

impl Default for LaunchOptions {
    fn default() -> Self {
        Self {
            dry_run: false,
            debug: false,
            discover: false,
            clean: false,
            auto_discover: true,
            profile: None,
            deps_enable: false,
            deps_ignore: false,
            preload: None,
            preload_yes: false,
            prefix_ram: None,
            prefix_ram_proton: None,
            preload_proton: None,
            preload_steamrt: None,
            preload_umu: None,
            redact: false,
        }
    }
}

pub struct LaunchResult {
    pub log: String,
}

/// Collects the wall-clock duration of each launch phase.
struct PhaseTimer {
    enabled: bool,
    start: Instant,
    last: Instant,
    marks: Vec<(&'static str, Duration)>,
}

impl PhaseTimer {
    fn new(enabled: bool) -> Self {
        let now = Instant::now();
        Self {
            enabled,
            start: now,
            last: now,
            marks: Vec::new(),
        }
    }

    /// Records the time since the previous mark under `name`.
    fn mark(&mut self, name: &'static str) {
        if !self.enabled {
            return;
        }
        let now = Instant::now();
        self.marks.push((name, now - self.last));
        self.last = now;
    }

    /// Instant the launch command started, for absolute "time to X" metrics.
    fn start_instant(&self) -> Instant {
        self.start
    }

    fn report(&self) -> String {
        if !self.enabled || self.marks.is_empty() {
            return String::new();
        }
        let parts: Vec<String> = self
            .marks
            .iter()
            .map(|(name, d)| format!("{name}={:.0}ms", d.as_secs_f64() * 1000.0))
            .collect();
        format!(
            "⏱ fases: {} | total={:.1}s",
            parts.join(" "),
            self.start.elapsed().as_secs_f64()
        )
    }
}

/// Timing state shared between the `umu` runner and the watcher, so the
/// "arranque total" (umu spawn → game process) metric uses the same origin as
/// the "umu responde" (umu spawn → first output) one.
#[derive(Default)]
struct UmuTiming {
    spawn: std::sync::Mutex<Option<Instant>>,
}

impl UmuTiming {
    /// Records when `umu-run` was spawned (first writer wins).
    fn set_spawn(&self, at: Instant) {
        if let Ok(mut s) = self.spawn.lock() {
            if s.is_none() {
                *s = Some(at);
            }
        }
    }

    /// Elapsed time since `umu-run` was spawned, if it has been.
    fn since_spawn(&self) -> Option<Duration> {
        self.spawn.lock().ok().and_then(|s| s.map(|t| t.elapsed()))
    }
}

impl LaunchEngine {
    pub fn check_system_deps() -> anyhow::Result<()> {
        Self::check_overlay_deps()?;
        if which::which("umu-run").is_err() {
            anyhow::bail!("Falta 'umu-run'. Instala umu-launcher para lanzar el juego con Proton.");
        }
        Ok(())
    }

    /// Only the bits a manual mount needs (`umu-run` is not required).
    pub fn check_overlay_deps() -> anyhow::Result<()> {
        if which::which("fuse-overlayfs").is_err() {
            anyhow::bail!("Falta 'fuse-overlayfs'. Instálalo para montar el overlay.");
        }
        Ok(())
    }

    pub fn validate_paths(cfg: &config::Config) -> anyhow::Result<()> {
        let game_root = PathBuf::from(&cfg.game_root);
        if !game_root.is_dir() {
            anyhow::bail!("game_root no es un directorio válido: {}", cfg.game_root);
        }

        let proton_path = cfg.proton_path().ok_or_else(|| {
            anyhow::anyhow!(
                "Falta 'proton_path' en la configuración (necesario para lanzar con umu)."
            )
        })?;
        if !Path::new(proton_path).is_dir() {
            anyhow::bail!("proton_path no es un directorio válido: {proton_path}");
        }

        let paths = config::RuntimePaths::from_config(cfg);
        if !paths.base_game.is_dir() {
            anyhow::bail!(
                "directorio base del juego no encontrado: {}",
                paths.base_game.display()
            );
        }

        Ok(())
    }

    pub fn acquire_lock(lock_path: &Path) -> anyhow::Result<std::fs::File> {
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .read(true)
            // Never follow a symlink: a pre-planted link could otherwise be
            // truncated (e.g. when falling back to a shared temp dir).
            .custom_flags(libc::O_NOFOLLOW)
            .open(lock_path)?;

        fs2::FileExt::try_lock_exclusive(&file)
            .map_err(|e| anyhow::anyhow!("Ya hay una instancia en ejecución: {e}"))?;

        Ok(file)
    }

    /// Real directories each enabled mod contributes to the overlay (already
    /// expanded with the selected per-profile options), in load order.
    pub fn mod_layer_dirs(
        mods_dir: &Path,
        resolved: &[String],
        options_by_folder: &HashMap<String, HashMap<String, String>>,
        mod_paths: &crate::layout::ModPaths,
    ) -> Vec<PathBuf> {
        let empty = HashMap::new();
        resolved
            .iter()
            .flat_map(|f| {
                let selected = options_by_folder.get(f).unwrap_or(&empty);
                crate::meta::mod_layers_with_options(mods_dir, mod_paths.rel(f), selected)
            })
            .collect()
    }

    pub fn build_lowerdir(
        mods_dir: &Path,
        resolved: &[String],
        base_game: &Path,
        options_by_folder: &HashMap<String, HashMap<String, String>>,
        mod_paths: &crate::layout::ModPaths,
    ) -> String {
        let mut layers = Self::mod_layer_dirs(mods_dir, resolved, options_by_folder, mod_paths);
        layers.push(base_game.to_path_buf());
        layers
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(":")
    }

    pub fn setup_env(
        cfg: &config::Config,
        wine_prefix: &std::path::Path,
        log_dir: &std::path::Path,
        debug: bool,
    ) {
        std::env::set_var("WINEPREFIX", wine_prefix);
        match cfg.proton_path() {
            Some(p) => std::env::set_var("PROTONPATH", p),
            None => std::env::remove_var("PROTONPATH"),
        }
        std::env::set_var("GAMEID", cfg.game_id());
        std::env::set_var(
            "PROTON_USE_WINED3D",
            if cfg.proton_use_wined3d() { "1" } else { "0" },
        );
        std::env::set_var(
            "PROTON_DISABLE_NTSYNC",
            if cfg.proton_disable_ntsync() {
                "1"
            } else {
                "0"
            },
        );
        // umu-launcher re-checks and re-downloads its steamrt runtime on every
        // launch. When the upstream digest mismatches (bad cache/mirror) that
        // fails noisily and wastes time even though the runtime already works,
        // so it is disabled by default (see Config::umu_runtime_update).
        std::env::set_var(
            "UMU_RUNTIME_UPDATE",
            if cfg.umu_runtime_update() { "1" } else { "0" },
        );

        if cfg.proton_disable_upscalers() {
            // GE/CachyOS Proton's protonfixes setup_upscalers() downloads and
            // installs upscaler DLLs (FSR3/FSR4/MLFG/DLSS/XeSS/OptiScaler) on
            // launch. Set every *UPGRADE var to 0 so it is skipped.
            std::env::set_var("PROTON_FSR3_UPGRADE", "0");
            std::env::set_var("PROTON_FSR4_UPGRADE", "0");
            std::env::set_var("PROTON_FSR4_RDNA3_UPGRADE", "0");
            std::env::set_var("PROTON_MLFG_UPGRADE", "0");
            std::env::set_var("PROTON_DLSS_UPGRADE", "0");
            std::env::set_var("PROTON_XESS_UPGRADE", "0");
            std::env::set_var("PROTON_USE_OPTISCALER", "0");
        }

        // Always keep umu/DXVK logs inside the profile's logs/ dir so every
        // launch is inspectable; Proton's verbose `steam-<appid>.log` and the
        // most verbose DXVK/Wine output are only enabled with `--debug` (or the
        // `proton_log` config), because writing them is pure overhead.
        std::fs::create_dir_all(log_dir).ok();
        if debug || cfg.proton_log() {
            std::env::set_var("PROTON_LOG", "1");
        } else {
            std::env::remove_var("PROTON_LOG");
        }
        std::env::set_var("PROTON_LOG_DIR", log_dir);
        std::env::set_var("DXVK_LOG_PATH", log_dir);
        std::env::set_var("UMU_LOG", if debug { "debug" } else { "1" });
        if debug {
            std::env::set_var("DXVK_LOG_LEVEL", "debug");
            std::env::set_var("DXVK_HUD", cfg.dxvk_hud());
            std::env::set_var("WINEDEBUG", "+loaddll");
        }
    }

    /// Launches `umu-run <exe>` (the built-in Proton path).
    fn launch_game(
        exe_path: &Path,
        working_dir: &Path,
        launch_log: Option<&LaunchLog>,
        timing: &UmuTiming,
        report: bool,
        redact: Option<&str>,
    ) -> anyhow::Result<()> {
        let argv = [
            std::ffi::OsString::from("umu-run"),
            exe_path.as_os_str().to_os_string(),
        ];
        Self::run_program(
            &argv,
            working_dir,
            launch_log,
            Some(timing),
            report,
            redact,
            "umu-run",
        )
    }

    /// Runs an arbitrary command as the real user, dropping privileges when the
    /// process is uid 0 inside a user namespace (the Steam wrapper). Holds until
    /// the child exits and reports its exit status.
    #[allow(clippy::too_many_arguments)]
    fn run_program(
        argv: &[std::ffi::OsString],
        working_dir: &Path,
        launch_log: Option<&LaunchLog>,
        timing: Option<&UmuTiming>,
        report: bool,
        redact: Option<&str>,
        label: &str,
    ) -> anyhow::Result<()> {
        let log_path = launch_log.map(|l| l.path().to_path_buf());
        let drop_uid = std::env::var("GTA_MO_DROP_UID")
            .ok()
            .and_then(|v| v.parse::<u32>().ok());
        let drop_gid = std::env::var("GTA_MO_DROP_GID")
            .ok()
            .and_then(|v| v.parse::<u32>().ok());

        if unsafe { libc::geteuid() } == 0 {
            if Self::zero_maps_to_zero_in_initial_ns() {
                return Err(anyhow::anyhow!(
                    "gta-mo se ejecuta como root real en el namespace inicial; no se puede \
                     'dropear' a un usuario de forma segura. Ejecútalo como tu usuario o a \
                     través del subcomando `steam`/`steam-wrap` (GTA_MO_DROP_UID no aplica aquí)."
                ));
            }
            return match drop_uid {
                Some(uid) => Self::run_program_dropped(
                    argv,
                    working_dir,
                    uid,
                    drop_gid,
                    log_path.as_deref(),
                    timing,
                    report,
                    redact,
                    label,
                ),
                None => anyhow::bail!(
                    "gta-mo se ejecuta como root. Define GTA_MO_DROP_UID (y opcionalmente GTA_MO_DROP_GID) para lanzar el juego como usuario."
                ),
            };
        }

        Self::spawn_direct(
            argv,
            working_dir,
            log_path.as_deref(),
            timing,
            report,
            redact,
            label,
        )
    }

    /// Spawns `argv`, teeing stdout/stderr to our own streams and (when
    /// `log_path` is set) to the log file. When `timing` is set it also reports
    /// `⏱ umu responde` on the first output line.
    #[allow(clippy::too_many_arguments)]
    fn spawn_streamed(
        argv: &[std::ffi::OsString],
        working_dir: &Path,
        log_path: Option<&Path>,
        timing: Option<&UmuTiming>,
        report: bool,
        redact: Option<&str>,
    ) -> std::io::Result<std::process::ExitStatus> {
        let (program, args) = argv
            .split_first()
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "argv vacío"))?;
        let mut cmd = std::process::Command::new(program);
        cmd.args(args).current_dir(working_dir);

        let Some(path) = log_path else {
            if let Some(t) = timing {
                t.set_spawn(Instant::now());
            }
            return cmd.status();
        };

        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let spawn_at = Instant::now();
        let mut child = cmd.spawn()?;
        if let Some(t) = timing {
            t.set_spawn(spawn_at);
        }
        Self::append_log(path, &format!("PID: {}", child.id()));

        // Emit "umu responde" once, on the first line from either stream.
        let on_first = timing.map(|_| {
            let first_emitted = Arc::new(AtomicBool::new(false));
            let log_path = path.to_path_buf();
            let cb: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                if first_emitted.swap(true, Ordering::Relaxed) {
                    return;
                }
                let msg = format!("⏱ umu responde: {:.2}s", spawn_at.elapsed().as_secs_f64());
                if report {
                    crate::log::info(&msg);
                }
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&log_path)
                {
                    let _ = writeln!(f, "{msg}");
                }
            });
            cb
        });
        let redact = redact.map(str::to_string);

        let mut handles = Vec::new();
        if let Some(out) = child.stdout.take() {
            handles.push(tee_output(
                out,
                path,
                false,
                on_first.clone(),
                Some(spawn_at),
                redact.clone(),
            ));
        }
        if let Some(err) = child.stderr.take() {
            handles.push(tee_output(
                err,
                path,
                true,
                on_first,
                Some(spawn_at),
                redact,
            ));
        }
        let status = child.wait()?;
        for h in handles {
            let _ = h.join();
        }
        Ok(status)
    }

    /// True when this process runs with euid 0 in the *initial* (host) user
    /// namespace, i.e. genuinely as real root. The Steam wrapper runs inside a
    /// fresh user namespace where uid 0 maps to a real (non-zero) uid, so its
    /// `/proc/self/uid_map` does not start with `0 0`.
    fn zero_maps_to_zero_in_initial_ns() -> bool {
        let Ok(content) = std::fs::read_to_string("/proc/self/uid_map") else {
            return false;
        };
        for line in content.lines() {
            let mut it = line.split_whitespace();
            let inside = it.next().and_then(|v| v.parse::<u64>().ok());
            let outside = it.next().and_then(|v| v.parse::<u64>().ok());
            match (inside, outside) {
                (Some(0), Some(outside)) => return outside == 0,
                _ => continue,
            }
        }
        false
    }

    /// Primary group of `uid` via `getpwuid`, when resolvable.
    fn primary_gid_for_uid(uid: u32) -> Option<u32> {
        unsafe {
            let mut pwd: libc::passwd = std::mem::zeroed();
            let mut buf = vec![0u8; 4096];
            let mut result: *mut libc::passwd = std::ptr::null_mut();
            let rc = libc::getpwuid_r(
                uid,
                &mut pwd,
                buf.as_mut_ptr() as *mut libc::c_char,
                buf.len(),
                &mut result,
            );
            if rc == 0 && !result.is_null() {
                Some(pwd.pw_gid)
            } else {
                None
            }
        }
    }

    fn spawn_direct(
        argv: &[std::ffi::OsString],
        working_dir: &Path,
        log_path: Option<&Path>,
        timing: Option<&UmuTiming>,
        report: bool,
        redact: Option<&str>,
        label: &str,
    ) -> anyhow::Result<()> {
        let status = Self::spawn_streamed(argv, working_dir, log_path, timing, report, redact)
            .map_err(|e| anyhow::anyhow!("Error al ejecutar {label}: {e}"))?;

        if !status.success() {
            anyhow::bail!("{label} terminó con error: {status}");
        }

        Ok(())
    }

    // Cuando gta-mo corre como root dentro de un user namespace (lanzado por
    // el wrapper de Steam), Proton/umu se niega a arrancar con euid 0. Este
    // hijo entra en un user namespace anidado que mapea el uid original y luego
    // ejecuta el juego como usuario, sin perder el montaje del overlay.
    #[allow(clippy::too_many_arguments)]
    fn run_program_dropped(
        argv: &[std::ffi::OsString],
        working_dir: &Path,
        uid: u32,
        gid: Option<u32>,
        log_path: Option<&Path>,
        timing: Option<&UmuTiming>,
        report: bool,
        redact: Option<&str>,
        label: &str,
    ) -> anyhow::Result<()> {
        // uid/GID del usuario real. El gid por defecto NO es el uid: usa el
        // grupo primario del usuario cuando se puede resolver.
        let gid = gid
            .or_else(|| Self::primary_gid_for_uid(uid))
            .unwrap_or(uid);
        // The child forks before spawning the program, so record the start in
        // the parent (the watcher lives here); the child's own timing is not
        // visible to it.
        if let Some(t) = timing {
            t.set_spawn(Instant::now());
        }
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            anyhow::bail!("fork falló: {}", std::io::Error::last_os_error());
        }
        if pid == 0 {
            let code = Self::drop_and_run(
                argv,
                working_dir,
                uid,
                gid,
                log_path,
                timing,
                report,
                redact,
                label,
            );
            std::process::exit(code);
        }

        let mut status: libc::c_int = 0;
        loop {
            let r = unsafe { libc::waitpid(pid, &mut status, 0) };
            if r < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                anyhow::bail!("waitpid falló: {e}");
            }
            break;
        }

        if libc::WIFEXITED(status) {
            let code = libc::WEXITSTATUS(status);
            if code == 0 {
                return Ok(());
            }
            anyhow::bail!("{label} terminó con error: exit status: {code}");
        }
        if libc::WIFSIGNALED(status) {
            anyhow::bail!("{label} terminó por señal: {}", libc::WTERMSIG(status));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn drop_and_run(
        argv: &[std::ffi::OsString],
        working_dir: &Path,
        uid: u32,
        gid: u32,
        log_path: Option<&Path>,
        timing: Option<&UmuTiming>,
        report: bool,
        redact: Option<&str>,
        label: &str,
    ) -> i32 {
        if Self::enter_dropped_userns(uid, gid).is_err() {
            return 1;
        }
        match Self::spawn_streamed(argv, working_dir, log_path, timing, report, redact) {
            Ok(s) if s.success() => 0,
            Ok(s) => s.code().unwrap_or(1),
            Err(e) => {
                eprintln!("Error al ejecutar {label}: {e}");
                1
            }
        }
    }

    /// Enters a nested user namespace mapping `uid`/`gid` and switches to them,
    /// so the process runs as the real user while keeping the parent's mount
    /// namespace (and therefore the overlay mount) visible.
    fn enter_dropped_userns(uid: u32, gid: u32) -> Result<(), ()> {
        if unsafe { libc::unshare(libc::CLONE_NEWUSER) } != 0 {
            eprintln!(
                "gta-mo: unshare(CLONE_NEWUSER) falló: {}",
                std::io::Error::last_os_error()
            );
            return Err(());
        }
        // Requerido para poder escribir gid_map sin CAP_SETGID en el namespace
        // padre. Falla con EPERM si ya está denegado: lo ignoramos.
        let _ = std::fs::write("/proc/self/setgroups", "deny");
        if let Err(e) = std::fs::write("/proc/self/uid_map", format!("{uid} 0 1")) {
            eprintln!("gta-mo: no se pudo escribir /proc/self/uid_map: {e}");
            return Err(());
        }
        if let Err(e) = std::fs::write("/proc/self/gid_map", format!("{gid} 0 1")) {
            eprintln!("gta-mo: no se pudo escribir /proc/self/gid_map: {e}");
            return Err(());
        }
        if unsafe { libc::setgid(gid as libc::gid_t) } != 0 {
            eprintln!("gta-mo: setgid falló: {}", std::io::Error::last_os_error());
            return Err(());
        }
        if unsafe { libc::setuid(uid as libc::uid_t) } != 0 {
            eprintln!("gta-mo: setuid falló: {}", std::io::Error::last_os_error());
            return Err(());
        }
        Ok(())
    }

    /// Steam path: forks, drops to the real user and **execs** the command in
    /// the child, so the child process *is* Proton. This keeps the wrapper's
    /// process tree shallow (Steam/cancellation signals reach the game) while
    /// the parent waits and then tears down the overlay.
    fn run_program_exec(
        argv: &[std::ffi::OsString],
        working_dir: &Path,
        label: &str,
    ) -> anyhow::Result<()> {
        if argv.is_empty() {
            anyhow::bail!("comando vacío");
        }
        let drop_uid = std::env::var("GTA_MO_DROP_UID")
            .ok()
            .and_then(|v| v.parse::<u32>().ok());
        let drop_gid = std::env::var("GTA_MO_DROP_GID")
            .ok()
            .and_then(|v| v.parse::<u32>().ok());

        let dropped = if unsafe { libc::geteuid() } == 0 {
            if Self::zero_maps_to_zero_in_initial_ns() {
                anyhow::bail!(
                    "gta-mo se ejecuta como root real en el namespace inicial; ejecútalo \
                     a través del subcomando `steam-wrap`."
                );
            }
            let uid = drop_uid.ok_or_else(|| {
                anyhow::anyhow!(
                    "gta-mo se ejecuta como root. Define GTA_MO_DROP_UID para lanzar como usuario."
                )
            })?;
            let gid = drop_gid
                .or_else(|| Self::primary_gid_for_uid(uid))
                .unwrap_or(uid);
            Some((uid, gid))
        } else {
            None
        };

        let pid = unsafe { libc::fork() };
        if pid < 0 {
            anyhow::bail!("fork falló: {}", std::io::Error::last_os_error());
        }
        if pid == 0 {
            let code = Self::exec_after_drop(argv, working_dir, dropped, label);
            std::process::exit(code);
        }

        let mut status: libc::c_int = 0;
        loop {
            let r = unsafe { libc::waitpid(pid, &mut status, 0) };
            if r < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted {
                    // Cancel signal: the child already exec'd the game, so this
                    // stops it directly.
                    if canceled() {
                        unsafe { libc::kill(pid, libc::SIGTERM) };
                    }
                    continue;
                }
                anyhow::bail!("waitpid falló: {e}");
            }
            break;
        }

        if libc::WIFEXITED(status) {
            let code = libc::WEXITSTATUS(status);
            if code == 0 {
                return Ok(());
            }
            anyhow::bail!("{label} terminó con error: exit status: {code}");
        }
        if libc::WIFSIGNALED(status) {
            anyhow::bail!("{label} terminó por señal: {}", libc::WTERMSIG(status));
        }
        Ok(())
    }

    fn exec_after_drop(
        argv: &[std::ffi::OsString],
        working_dir: &Path,
        dropped: Option<(u32, u32)>,
        label: &str,
    ) -> i32 {
        use std::os::unix::process::CommandExt;
        if let Some((uid, gid)) = dropped {
            if Self::enter_dropped_userns(uid, gid).is_err() {
                return 1;
            }
        }
        let mut cmd = std::process::Command::new(&argv[0]);
        cmd.args(&argv[1..]).current_dir(working_dir);
        // Restore the loader environment Steam gave to `%command%` (the wrapper
        // itself ran without it so the mount tools use the system libraries).
        if std::env::var_os("GTA_MO_STEAM_RESTORE_LD").is_some() {
            for key in ["LD_PRELOAD", "LD_LIBRARY_PATH"] {
                let saved = format!("GTA_MO_STEAM_{key}");
                match std::env::var_os(&saved) {
                    Some(v) => cmd.env(key, v),
                    None => cmd.env_remove(key),
                };
                cmd.env_remove(&saved);
            }
            cmd.env_remove("GTA_MO_STEAM_RESTORE_LD");
        }
        let err = cmd.exec();
        eprintln!("Error al ejecutar {label}: {err}");
        1
    }

    fn resolve_preload_mode(cfg: &config::Config, opts: &LaunchOptions) -> PreloadMode {
        opts.preload.unwrap_or_else(|| cfg.preload_mode())
    }

    /// Compact one-line summary of the effective launch configuration.
    fn config_summary(cfg: &config::Config, opts: &LaunchOptions) -> String {
        let onoff = |b: bool| if b { "on" } else { "off" };
        format!(
            "preload={} prefix_ram={} prefix_ram_proton={} preload_proton={} \
             preload_steamrt={} timings={} wined3d={} ntsync={} upscalers={} \
             umu_runtime_update={} debug={}",
            Self::resolve_preload_mode(cfg, opts).as_str(),
            onoff(opts.prefix_ram.unwrap_or_else(|| cfg.prefix_ram())),
            onoff(
                opts.prefix_ram_proton
                    .unwrap_or_else(|| cfg.prefix_ram_proton())
            ),
            onoff(opts.preload_proton.unwrap_or_else(|| cfg.preload_proton())),
            onoff(
                opts.preload_steamrt
                    .unwrap_or_else(|| cfg.preload_steamrt())
            ),
            onoff(cfg.timings()),
            onoff(cfg.proton_use_wined3d()),
            onoff(!cfg.proton_disable_ntsync()),
            onoff(!cfg.proton_disable_upscalers()),
            onoff(cfg.umu_runtime_update()),
            onoff(opts.debug),
        )
    }

    /// Prints the `full` preload warning and, on an interactive terminal,
    /// confirms it (downgrading to `prefix` when declined). On a non-TTY
    /// (GUI/desktop) it just warns: the caller's config/flag is the consent.
    fn confirm_full_preload(
        mode: &mut PreloadMode,
        opts: &LaunchOptions,
        launch_log: Option<&LaunchLog>,
    ) {
        if *mode != PreloadMode::Full {
            return;
        }
        for line in preload::FULL_WARNING.lines() {
            crate::log::warn(line);
            if let Some(l) = launch_log {
                l.write(line);
            }
        }
        if opts.preload_yes || !std::io::stdin().is_terminal() {
            return;
        }
        eprint!("¿Continuar con la precarga completa? [s/N]: ");
        let _ = std::io::stderr().flush();
        let mut input = String::new();
        let _ = std::io::stdin().read_line(&mut input);
        if !matches!(
            input.trim().to_ascii_lowercase().as_str(),
            "s" | "si" | "sí" | "y" | "yes"
        ) {
            crate::log::info("Precarga completa cancelada; se usará 'prefix'.");
            *mode = PreloadMode::Prefix;
        }
    }

    fn append_log(path: &Path, msg: &str) {
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(f, "{msg}");
        }
    }

    /// True when a process whose `comm` matches the game executable exists.
    fn game_process_running(game_exe: &str) -> bool {
        let want = &game_exe[..game_exe.len().min(15)];
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return false;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !name.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            if let Ok(comm) = std::fs::read_to_string(entry.path().join("comm")) {
                if comm.trim().eq_ignore_ascii_case(want) {
                    return true;
                }
            }
        }
        false
    }

    /// Background thread that reports "time to game process" while
    /// `umu`/Proton runs.
    #[allow(clippy::too_many_arguments)]
    fn spawn_watcher(
        game_exe: String,
        started: Instant,
        report: bool,
        umu_timing: Arc<UmuTiming>,
        watcher_stop: Arc<AtomicBool>,
        preload_stop: Arc<AtomicBool>,
        launch_log: Option<PathBuf>,
    ) -> Option<std::thread::JoinHandle<()>> {
        std::thread::Builder::new()
            .name("gta-mo-timing".into())
            .spawn(move || {
                let emit = |msg: String| {
                    if report {
                        crate::log::info(&msg);
                    }
                    if let Some(p) = &launch_log {
                        Self::append_log(p, &msg);
                    }
                };
                let deadline = started + Duration::from_secs(900);
                let mut proc_done = false;
                let mut seen_phases: Vec<&str> = Vec::new();
                loop {
                    if watcher_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    // Startup phases of umu (bwrap → python → wine → proton),
                    // timed since the umu spawn. Skip the `/proc` walk once every
                    // phase is known (the common case after startup).
                    if seen_phases.len() < UMU_PHASES.len() {
                        if let Some(d) = umu_timing.since_spawn() {
                            let signatures = running_signatures();
                            for &(label, needle) in UMU_PHASES {
                                if !seen_phases.contains(&label)
                                    && phase_needle_seen(&signatures, needle)
                                {
                                    seen_phases.push(label);
                                    emit(format!("⏱ umu: {label} +{:.2}s", d.as_secs_f64()));
                                }
                            }
                        }
                    }
                    if !proc_done && Self::game_process_running(&game_exe) {
                        proc_done = true;
                        preload_stop.store(true, Ordering::Relaxed);
                        emit(format!(
                            "⏱ proceso del juego: {:.2}s",
                            started.elapsed().as_secs_f64()
                        ));
                        if let Some(d) = umu_timing.since_spawn() {
                            emit(format!("⏱ arranque total: {:.2}s", d.as_secs_f64()));
                        }
                    }
                    if proc_done || Instant::now() >= deadline {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            })
            .ok()
    }

    /// Warms the page cache, sets the environment, launches `umu` and reports
    /// the timing metrics. Shared by the clean and modded launch paths.
    #[allow(clippy::too_many_arguments)]
    fn launch_phase(
        boot: &Bootstrap,
        prepared: &Prepared,
        launch_log: Option<&LaunchLog>,
        opts: &LaunchOptions,
        game_exe: &Path,
        working_dir: &Path,
        layer_dirs: &[PathBuf],
        timer: &mut PhaseTimer,
        log: &mut impl FnMut(&str),
    ) -> anyhow::Result<()> {
        let mut mode = Self::resolve_preload_mode(&boot.cfg, opts);
        Self::confirm_full_preload(&mut mode, opts, launch_log);

        // B1: run the game against a per-session tmpfs copy of the Wine prefix
        // so a long game session cannot evict it from RAM.
        let prefix_ram = opts.prefix_ram.unwrap_or_else(|| boot.cfg.prefix_ram());
        let materialize = opts
            .prefix_ram_proton
            .unwrap_or_else(|| boot.cfg.prefix_ram_proton());
        let proton_path = boot.cfg.proton_path().map(PathBuf::from);
        let prepared_prefix = crate::prefix_ram::PreparedPrefix::prepare(
            &boot.paths.wine_prefix,
            prefix_ram,
            proton_path.as_deref(),
            materialize,
        );
        let prep = prepared_prefix.report();
        if prepared_prefix.using_tmpfs() {
            let ram = crate::prefix_ram::prepared_bytes() as f64 / 1_048_576.0;
            if prep.reused {
                Self::emit(
                    launch_log,
                    log,
                    &format!("Prefijo ya en tmpfs (RAM {ram:.0} MiB); se reutiliza."),
                );
            } else if prep.copied {
                Self::emit(
                    launch_log,
                    log,
                    &format!(
                        "Prefijo → tmpfs en {:.1}s (RAM {ram:.0} MiB, materializado {:.0} MiB).",
                        prep.elapsed.as_secs_f64(),
                        prep.materialized as f64 / 1_048_576.0
                    ),
                );
            }
        }
        timer.mark("prefix-ram");

        // A: warm the critical path synchronously, at normal I/O priority, so
        // Wine never hits the loader stall. The disk prefix is skipped when the
        // game will read it from the tmpfs copy. `preload = "off"` disables all
        // page-cache warming, including this critical pass.
        if !mode.is_off() {
            let critical_prefix = if prepared_prefix.using_tmpfs() {
                None
            } else {
                Some(boot.paths.wine_prefix.as_path())
            };
            let crit = preload::warm_critical(
                critical_prefix,
                &boot.paths.base_game,
                boot.cfg.game_exe(),
                layer_dirs,
            );
            if crit.files > 0 {
                Self::emit(
                    launch_log,
                    log,
                    &format!(
                        "Precarga crítica: {} archivo(s), {:.0} MiB.",
                        crit.files,
                        crit.bytes as f64 / 1_048_576.0
                    ),
                );
            }
        }
        timer.mark("preload");

        // Extra files in the background (abortable when the game starts).
        let extra_start = Instant::now();
        let preload_stop = Arc::new(AtomicBool::new(false));
        let preloader = preload::Preload::spawn_extra(
            mode,
            &boot.paths.base_game,
            layer_dirs,
            preload_stop.clone(),
        );
        if preloader.is_some() {
            Self::emit(
                launch_log,
                log,
                &format!("Precarga en caché ({}) en segundo plano.", mode.as_str()),
            );
        }
        let mut prefetchers: Vec<preload::Preload> = Vec::new();
        if !mode.is_off()
            && opts
                .preload_proton
                .unwrap_or_else(|| boot.cfg.preload_proton())
        {
            if let Some(proton_path) = &proton_path {
                let files = proton_path.join("files");
                let root = if files.is_dir() {
                    files
                } else {
                    proton_path.clone()
                };
                if let Some(p) = preload::Preload::spawn_tree(&root, preload_stop.clone()) {
                    Self::emit(launch_log, log, "Prefetch de Proton en segundo plano.");
                    prefetchers.push(p);
                }
            }
        }
        if !mode.is_off()
            && opts
                .preload_steamrt
                .unwrap_or_else(|| boot.cfg.preload_steamrt())
        {
            if let Some(root) = steamrt_dir() {
                if let Some(p) = preload::Preload::spawn_tree(&root, preload_stop.clone()) {
                    Self::emit(launch_log, log, "Prefetch de steamrt en segundo plano.");
                    prefetchers.push(p);
                }
            }
        }

        let umu_timing = Arc::new(UmuTiming::default());
        let watcher_stop = Arc::new(AtomicBool::new(false));
        let watcher_log = launch_log.map(|l| l.path().to_path_buf());
        // The watcher also stops the preloader once the game starts, so it runs
        // whenever there is something to warm even with timings disabled.
        let watcher = if boot.cfg.timings() || preloader.is_some() || !prefetchers.is_empty() {
            Self::spawn_watcher(
                boot.cfg.game_exe().to_string(),
                timer.start_instant(),
                boot.cfg.timings(),
                umu_timing.clone(),
                watcher_stop.clone(),
                preload_stop.clone(),
                watcher_log,
            )
        } else {
            None
        };

        Self::setup_env(
            &boot.cfg,
            prepared_prefix.path(),
            &prepared.ppaths.log_dir,
            opts.debug,
        );

        let summary = timer.report();
        if !summary.is_empty() {
            log(&summary);
            if let Some(l) = launch_log {
                l.write(&summary);
            }
        }
        log("Lanzando juego...");
        if let Some(l) = launch_log {
            l.write("Lanzando juego...");
        }

        let started = Instant::now();
        let redact = redact_target(opts.redact);
        let result = Self::launch_game(
            game_exe,
            working_dir,
            launch_log,
            &umu_timing,
            boot.cfg.timings(),
            redact.as_deref(),
        );
        let session = started.elapsed();
        timer.mark("sesión");

        // Record playtime (skipping cancelled/aborted or near-instant sessions).
        if !canceled() && session.as_secs() >= 5 {
            let secs = session.as_secs() as i64;
            if let Err(e) = db::add_played_seconds(&boot.conn, prepared.profile.id, secs) {
                crate::log::warn(format!("No se pudo registrar el tiempo jugado: {e}"));
            }
        }

        watcher_stop.store(true, Ordering::Relaxed);
        if let Some(h) = watcher {
            let _ = h.join();
        }
        let warmed = preloader.map(|p| p.stop_and_join()).unwrap_or_default();
        let mut extra_files = warmed.files;
        let mut extra_stopped = warmed.stopped;
        for p in prefetchers {
            let s = p.stop_and_join();
            extra_files += s.files;
            extra_stopped |= s.stopped;
        }
        let extra_elapsed = extra_start.elapsed();
        let sync = prepared_prefix.finalize();
        if sync.synced {
            Self::emit(
                launch_log,
                log,
                &format!("tmpfs → disco en {:.1}s.", sync.elapsed.as_secs_f64()),
            );
        }
        timer.mark("prefix-sync");
        let done = format!(
            "⏱ sesión: {:.1}s | extra: {} archivo(s) en {:.1}s{}",
            session.as_secs_f64(),
            extra_files,
            extra_elapsed.as_secs_f64(),
            if extra_stopped {
                " (detenida al arrancar el juego)"
            } else {
                ""
            }
        );
        log(&done);
        if let Some(l) = launch_log {
            l.write(&done);
        }
        let final_report = timer.report();
        if !final_report.is_empty() {
            log(&final_report);
            if let Some(l) = launch_log {
                l.write(&final_report);
            }
        }
        let outcome = if canceled() {
            "cancelado".to_string()
        } else {
            match &result {
                Ok(()) => "ok".to_string(),
                Err(e) => format!("error: {e:#}"),
            }
        };
        Self::emit(launch_log, log, &format!("resultado: {outcome}"));
        write_fin(launch_log);

        result
    }

    /// Prints `msg` to the launch log and the console.
    fn emit(launch_log: Option<&LaunchLog>, log: &mut impl FnMut(&str), msg: &str) {
        log(msg);
        if let Some(l) = launch_log {
            l.write(msg);
        }
    }

    pub fn run(opts: &LaunchOptions, mut log: impl FnMut(&str)) -> anyhow::Result<LaunchResult> {
        install_cancel_handler();
        // `bootstrap` (config/DB/lock/`discover`) can be slow on saturated I/O
        // and used to be invisible in the phase report; measure it explicitly.
        let boot_start = Instant::now();
        let boot = Self::bootstrap(opts)?;
        let boot_elapsed = boot_start.elapsed();
        if let Some(result) = Self::shortcut_result(&boot, opts, &mut log)? {
            return Ok(result);
        }

        // Only an actual launch needs Proton and the overlay tools; discover and
        // clean must work without them (e.g. from the GUI's "Descubrir" button).
        Self::check_system_deps()?;
        Self::validate_paths(&boot.cfg)?;

        let mut timer = PhaseTimer::new(!opts.dry_run && boot.cfg.timings());
        timer.mark("config/db");

        let prepared = Self::plan(&boot, opts, false)?;
        timer.mark("plan");

        // One log file per real launch (not for dry-run), in the profile's dir.
        let launch_log = if opts.dry_run {
            None
        } else {
            match LaunchLog::create(&prepared.ppaths.log_dir, redact_target(opts.redact)) {
                Ok(l) => {
                    l.write(&format!(
                        "perfil: {} (slug: {})",
                        prepared.profile.name, prepared.profile.slug
                    ));
                    l.write(&format!("game_root: {}", boot.cfg.game_root));
                    l.write(&format!("game_exe: {}", boot.cfg.game_exe()));
                    if let Some(proton_path) = boot.cfg.proton_path() {
                        let proton = Path::new(proton_path)
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or(proton_path);
                        l.write(&format!("proton: {proton}"));
                        l.write(&format!("proton_path: {proton_path}"));
                    } else {
                        l.write("proton: (gestionado por Steam)");
                    }
                    l.write("");
                    l.write(&format!(
                        "config: {}",
                        Self::config_summary(&boot.cfg, opts)
                    ));
                    Some(l)
                }
                Err(e) => {
                    crate::log::warn(format!("No se pudo crear el log de lanzamiento: {e}"));
                    None
                }
            }
        };

        // Bootstrap (config/DB/lock/discover) happens before the phase timer and
        // used to be invisible; surface it when it is not negligible.
        if boot_elapsed.as_millis() >= 50 {
            Self::emit(
                launch_log.as_ref(),
                &mut log,
                &format!(
                    "⏱ preparación (config/db+discover): {:.1}s",
                    boot_elapsed.as_secs_f64()
                ),
            );
        }

        if prepared.resolved.is_empty() {
            log("Sin mods activos — lanzando juego limpio.");
            if let Some(l) = &launch_log {
                l.write("Sin mods activos — lanzando juego limpio.");
            }

            if opts.dry_run {
                return Ok(LaunchResult {
                    log: Self::dry_run_report(&boot, &prepared, opts.debug),
                });
            }

            timer.mark("mount");
            let exe = boot.paths.base_game.join(boot.cfg.game_exe());
            Self::launch_phase(
                &boot,
                &prepared,
                launch_log.as_ref(),
                opts,
                &exe,
                &boot.paths.base_game,
                &[],
                &mut timer,
                &mut log,
            )?;
            return Ok(LaunchResult {
                log: "Juego lanzado (limpio).".into(),
            });
        }

        let mut log_output = String::new();
        log_output.push_str(&format!(
            "mods ({}, {} activados):\n",
            prepared.mods_log.len(),
            prepared.resolved.len()
        ));
        for folder in &prepared.resolved {
            log_output.push_str(&format!("  [✔] {folder}\n"));
        }
        for (folder, enabled, hidden) in &prepared.mods_log {
            if *enabled {
                continue;
            }
            let tag = if *hidden { "oculto" } else { "desactivado" };
            log_output.push_str(&format!("  [✘] {folder} ({tag})\n"));
        }

        if opts.dry_run {
            log_output.push_str(&Self::dry_run_report(&boot, &prepared, opts.debug));
            return Ok(LaunchResult { log: log_output });
        }

        let layer_dirs = Self::mod_layer_dirs(
            &boot.paths.mods_dir,
            &prepared.resolved,
            &prepared.options_by_folder,
            &prepared.mod_paths,
        );
        let lowerdir = Self::build_lowerdir(
            &boot.paths.mods_dir,
            &prepared.resolved,
            &boot.paths.base_game,
            &prepared.options_by_folder,
            &prepared.mod_paths,
        );
        timer.mark("lowerdir");

        let mut ov = overlay::OverlayMount::mount(
            &lowerdir,
            &prepared.ppaths.upper,
            &prepared.ppaths.work,
            &boot.paths.merged,
        )?;
        ov.start_guard();
        timer.mark("mount");

        let game_exe = boot.paths.merged.join(boot.cfg.game_exe());
        if !game_exe.exists() {
            anyhow::bail!("{} no encontrado tras el montaje", game_exe.display());
        }

        log(log_output.trim_end());
        if let Some(l) = &launch_log {
            l.write(log_output.trim_end());
        }
        Self::launch_phase(
            &boot,
            &prepared,
            launch_log.as_ref(),
            opts,
            &game_exe,
            &boot.paths.merged,
            &layer_dirs,
            &mut timer,
            &mut log,
        )?;

        drop(ov);
        Ok(LaunchResult { log: String::new() })
    }

    /// Steam mount-only mode (`gta-mo steam-wrap ... %command%`).
    ///
    /// Mounts the profile's overlay **over the real game directory** (the one
    /// Steam executes) using a bind of that same directory as the vanilla lower
    /// layer, then runs Steam's `%command%` unchanged. Proton, the Wine prefix
    /// (`compatdata`) and the Steam runtime stay fully managed by Steam.
    pub fn steam_wrap(
        opts: &LaunchOptions,
        command: &[std::ffi::OsString],
        mut log: impl FnMut(&str),
    ) -> anyhow::Result<()> {
        if command.is_empty() {
            anyhow::bail!(
                "No se recibió el comando de Steam. En las Launch Options usa: \
                 `gta-mo steam-wrap [--profile PERFIL] %command%`."
            );
        }
        install_cancel_handler();
        let boot = Self::bootstrap(opts)?;
        Self::check_overlay_deps()?;

        if !Path::new(&boot.cfg.game_root).is_dir() {
            anyhow::bail!(
                "game_root no es un directorio válido: {}",
                boot.cfg.game_root
            );
        }

        let target = boot
            .cfg
            .steam_game_dir()
            .unwrap_or_else(|| boot.paths.base_game.clone());
        let target = std::fs::canonicalize(&target).map_err(|e| {
            anyhow::anyhow!(
                "steam_game_dir no existe o no es accesible ({}): {e}",
                target.display()
            )
        })?;
        if !target.is_dir() {
            anyhow::bail!("steam_game_dir no es un directorio: {}", target.display());
        }
        if !crate::meta::overlay_safe_path(&target) {
            anyhow::bail!(
                "La ruta del juego contiene ',' o ':' y no se puede usar en el overlay: {}",
                target.display()
            );
        }

        let prepared = Self::plan(&boot, opts, false)?;

        let launch_log = match LaunchLog::create_kind(
            &prepared.ppaths.log_dir,
            "steam",
            "lanzamiento (Steam)",
            redact_target(opts.redact),
        ) {
            Ok(l) => {
                l.write(&format!(
                    "perfil: {} (slug: {})",
                    prepared.profile.name, prepared.profile.slug
                ));
                l.write(&format!("game_root: {}", boot.cfg.game_root));
                l.write(&format!("game_dir: {}", target.display()));
                l.write(&format!("game_exe: {}", boot.cfg.game_exe()));
                l.write("proton: (gestionado por Steam)");
                let cmdline: Vec<String> = command
                    .iter()
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect();
                l.write(&format!("comando: {}", cmdline.join(" ")));
                l.write("");
                l.write(&format!(
                    "config: {}",
                    Self::config_summary(&boot.cfg, opts)
                ));
                Some(l)
            }
            Err(e) => {
                crate::log::warn(format!("No se pudo crear el log de lanzamiento: {e}"));
                None
            }
        };

        // 1) Bind the real game dir: it becomes the vanilla lower layer while
        //    the overlay is mounted on top of it (overlayfs must not use the
        //    mount point itself as a lower layer).
        let view = boot.paths.steam_base_view();
        // Guard against a game_root living inside the Steam game dir: the
        // overlay over `target` would hide the bind view and recurse.
        if let Ok(game_root) = std::fs::canonicalize(&boot.cfg.game_root) {
            if game_root.join("run/steam-base").starts_with(&target) {
                anyhow::bail!(
                    "game_root ('{}') no puede estar dentro de steam_game_dir ('{}'): \
                     la vista bind quedaría oculta por el montaje.",
                    game_root.display(),
                    target.display()
                );
            }
        }
        overlay::bind_mount(&target, &view)?;

        // 2) Mount the overlay over the directory Steam actually executes.
        let mut layers = Self::mod_layer_dirs(
            &boot.paths.mods_dir,
            &prepared.resolved,
            &prepared.options_by_folder,
            &prepared.mod_paths,
        );
        layers.push(view.clone());
        let lowerdir = layers
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(":");
        if !crate::meta::overlay_safe_path(&view) {
            overlay::unbind(&view);
            anyhow::bail!(
                "La vista bind contiene ',' o ':' y no se puede usar en el overlay: {}",
                view.display()
            );
        }
        let ov = match overlay::OverlayMount::mount_at_target(
            &lowerdir,
            &prepared.ppaths.upper,
            &prepared.ppaths.work,
            &target,
        ) {
            Ok(ov) => ov,
            Err(e) => {
                overlay::unbind(&view);
                return Err(e);
            }
        };

        // 3) Let Steam own WINEPREFIX/PROTONPATH/GAMEID/STEAM_COMPAT_*.
        Self::setup_steam_env(opts.debug, &prepared.ppaths.log_dir);

        let msg = format!(
            "Overlay montado sobre '{}'. Ejecutando el comando de Steam (perfil '{}')...",
            target.display(),
            prepared.profile.name
        );
        log(&msg);
        if let Some(l) = &launch_log {
            l.write(&msg);
        }

        let started = Instant::now();
        let result = Self::run_program_exec(command, &target, "el comando de Steam");
        let session = started.elapsed();

        if !canceled() && session.as_secs() >= 5 {
            if let Err(e) =
                db::add_played_seconds(&boot.conn, prepared.profile.id, session.as_secs() as i64)
            {
                crate::log::warn(format!("No se pudo registrar el tiempo jugado: {e}"));
            }
        }

        drop(ov);
        overlay::unbind(&view);

        let outcome = if canceled() {
            "cancelado".to_string()
        } else {
            match &result {
                Ok(()) => "ok".to_string(),
                Err(e) => format!("error: {e:#}"),
            }
        };
        if let Some(l) = &launch_log {
            l.write(&format!("resultado: {outcome}"));
        }
        write_fin(launch_log.as_ref());
        result
    }

    /// Minimal environment for the Steam-managed path: never override the
    /// Wine/Proton variables (Steam sets them), only enable verbose logs when
    /// `--debug` was requested.
    fn setup_steam_env(debug: bool, log_dir: &Path) {
        std::fs::create_dir_all(log_dir).ok();
        if debug {
            std::env::set_var("PROTON_LOG", "1");
            std::env::set_var("PROTON_LOG_DIR", log_dir);
            std::env::set_var("DXVK_LOG_PATH", log_dir);
            std::env::set_var("DXVK_LOG_LEVEL", "debug");
            std::env::set_var("WINEDEBUG", "+loaddll");
        }
    }

    /// Warms the page cache for the active profile without launching (used by
    /// `gta-mo preload`).
    pub fn preload(opts: &LaunchOptions, mut log: impl FnMut(&str)) -> anyhow::Result<String> {
        install_cancel_handler();
        // Wall clock from process start, so the reported total covers
        // `bootstrap` (incl. `discover`) and `plan`, which happen before the log
        // exists and used to be invisible under saturated I/O.
        let t0 = Instant::now();
        let boot = Self::bootstrap(opts)?;
        Self::validate_paths(&boot.cfg)?;
        let prepared = Self::plan(&boot, opts, false)?;
        let prep_elapsed = t0.elapsed();

        // Persist the prewarm output to `preload-<ts>.log` under the profile's
        // logs dir (it used to be shown only in the GUI/terminal).
        let plog = match LaunchLog::create_kind(
            &prepared.ppaths.log_dir,
            "preload",
            "precarga",
            redact_target(opts.redact),
        ) {
            Ok(l) => {
                l.write(&format!(
                    "perfil: {} (slug: {})",
                    prepared.profile.name, prepared.profile.slug
                ));
                l.write(&format!("game_root: {}", boot.cfg.game_root));
                l.write(&format!(
                    "config: {}",
                    Self::config_summary(&boot.cfg, opts)
                ));
                Some(l)
            }
            Err(e) => {
                crate::log::warn(format!("No se pudo crear el log de precarga: {e}"));
                None
            }
        };
        // Every message goes to the console/GUI and to the log file.
        let mut emit = |msg: &str| {
            log(msg);
            if let Some(l) = &plog {
                l.write(msg);
            }
        };

        if prep_elapsed.as_millis() >= 50 {
            emit(&format!(
                "⏱ preparación (config/db+discover+plan): {:.1}s",
                prep_elapsed.as_secs_f64()
            ));
        }

        let mut mode = Self::resolve_preload_mode(&boot.cfg, opts);
        Self::confirm_full_preload(&mut mode, opts, plog.as_ref());
        let prefix_ram = opts.prefix_ram.unwrap_or_else(|| boot.cfg.prefix_ram());
        let materialize = opts
            .prefix_ram_proton
            .unwrap_or_else(|| boot.cfg.prefix_ram_proton());
        let do_proton = !mode.is_off()
            && opts
                .preload_proton
                .unwrap_or_else(|| boot.cfg.preload_proton());
        let do_steamrt = !mode.is_off()
            && opts
                .preload_steamrt
                .unwrap_or_else(|| boot.cfg.preload_steamrt());
        // Warm umu's Python environment (only meaningful while preloading is on).
        let do_umu = !mode.is_off() && opts.preload_umu.unwrap_or_else(|| boot.cfg.preload_umu());
        if mode.is_off() && !prefix_ram && !do_proton && !do_steamrt && !do_umu {
            emit("Precarga desactivada (modo off y prefix_ram = false).");
            if let Some(l) = &plog {
                l.write("resultado: ok");
            }
            write_fin(plog.as_ref());
            return Ok(String::new());
        }

        let layers = Self::mod_layer_dirs(
            &boot.paths.mods_dir,
            &prepared.resolved,
            &prepared.options_by_folder,
            &prepared.mod_paths,
        );

        // C: leave the tmpfs prefix ready for the next launch. Dropping the
        // guard is a no-op, so the copy stays until `launch` consumes it.
        let mut tmpfs_ready = false;
        let mut prefix_elapsed = Duration::ZERO;
        if prefix_ram {
            let proton = boot.cfg.proton_path().map(PathBuf::from);
            let pf = crate::prefix_ram::PreparedPrefix::prepare(
                &boot.paths.wine_prefix,
                true,
                proton.as_deref(),
                materialize,
            );
            let r = pf.report();
            prefix_elapsed = r.elapsed;
            let ram = crate::prefix_ram::prepared_bytes() as f64 / 1_048_576.0;
            if r.copied {
                emit(&format!(
                    "Prefijo → tmpfs en {:.1}s (RAM {ram:.0} MiB, materializado {:.0} MiB).",
                    r.elapsed.as_secs_f64(),
                    r.materialized as f64 / 1_048_576.0
                ));
            } else if r.reused {
                emit(&format!("Prefijo ya en tmpfs (RAM {ram:.0} MiB)."));
            }
            tmpfs_ready = pf.using_tmpfs();
        }

        let started = Instant::now();
        // `&CANCELED` doubles as the cooperative stop flag, so a SIGTERM/SIGINT
        // aborts the warm quickly (and still lets the trailer be written).
        let stop = &CANCELED;
        if !mode.is_off() {
            emit(&format!(
                "Precargando perfil '{}' (modo {}): {} mod(s).",
                prepared.profile.name,
                mode.as_str(),
                prepared.resolved.len()
            ));
            let prefix = if tmpfs_ready {
                None
            } else {
                Some(boot.paths.wine_prefix.as_path())
            };
            let stats = preload::warm_all(
                mode,
                prefix,
                &boot.paths.base_game,
                boot.cfg.game_exe(),
                &layers,
                stop,
            );
            emit(&format!(
                "Precargado(s) {} archivo(s), {:.1} MiB.",
                stats.files,
                stats.bytes as f64 / 1_048_576.0
            ));
        }

        if do_proton {
            if let Some(proton) = boot.cfg.proton_path() {
                let files = PathBuf::from(proton).join("files");
                let root = if files.is_dir() {
                    files
                } else {
                    PathBuf::from(proton)
                };
                let s = preload::warm_root(&root, stop);
                emit(&format!(
                    "Proton prefetch: {} archivo(s), {:.0} MiB.",
                    s.files,
                    s.bytes as f64 / 1_048_576.0
                ));
            }
        }
        if do_steamrt {
            if let Some(root) = steamrt_dir() {
                let s = preload::warm_root(&root, stop);
                emit(&format!(
                    "steamrt prefetch: {} archivo(s), {:.0} MiB.",
                    s.files,
                    s.bytes as f64 / 1_048_576.0
                ));
            }
        }
        if do_umu {
            let umu_start = Instant::now();
            match preload::warm_umu(stop) {
                Some(s) => emit(&format!(
                    "Preload umu: {} archivo(s), {:.0} MiB en {:.1}s.",
                    s.files,
                    s.bytes as f64 / 1_048_576.0,
                    umu_start.elapsed().as_secs_f64()
                )),
                None => emit("Preload umu: no se encontró el entorno de umu; se omite."),
            }
        }

        let warm_elapsed = started.elapsed();
        let total = t0.elapsed();
        let cancelled = canceled();
        let verb = if cancelled {
            "Precarga cancelada tras"
        } else {
            "Precarga completada en"
        };
        let msg = format!(
            "{verb} {:.1}s (preparación {:.1}s + prefijo {:.1}s + caché {:.1}s).",
            total.as_secs_f64(),
            prep_elapsed.as_secs_f64(),
            prefix_elapsed.as_secs_f64(),
            warm_elapsed.as_secs_f64()
        );
        emit(&msg);
        if let Some(l) = &plog {
            l.write(&format!(
                "resultado: {}",
                if cancelled { "cancelado" } else { "ok" }
            ));
        }
        write_fin(plog.as_ref());
        Ok(msg)
    }

    /// Loads config, takes the launcher lock, opens/migrates the DB, runs the
    /// legacy-upper migration and auto-discovers mods when configured.
    fn bootstrap(opts: &LaunchOptions) -> anyhow::Result<Bootstrap> {
        let cfg = config::load_config().map_err(|e| anyhow::anyhow!("Error de config: {e}"))?;
        let paths = config::RuntimePaths::from_config(&cfg);

        let lock_file = config::lockfile_path();
        let lock = Self::acquire_lock(&lock_file)?;

        let db_path = config::db_path();
        let conn = db::open_db(&db_path)?;
        db::run_migrations(&conn)?;

        Self::migrate_legacy_upper(&cfg, &paths, &conn)?;

        let do_discover = opts.discover || (opts.auto_discover && cfg.auto_discover());
        if do_discover {
            crate::log::info("Auto-descubriendo mods...");
            db::discover_mods(&conn, &paths.mods_dir)?;
        }

        Ok(Bootstrap {
            cfg,
            paths,
            conn,
            _lock: lock,
        })
    }

    /// Handles `--discover`/`--clean`: these return early and never touch the
    /// overlay. Returns `Some` when the caller must stop.
    fn shortcut_result(
        boot: &Bootstrap,
        opts: &LaunchOptions,
        log: &mut impl FnMut(&str),
    ) -> anyhow::Result<Option<LaunchResult>> {
        if opts.discover && !opts.clean {
            return Ok(Some(LaunchResult {
                log: "Descubrimiento completado.".into(),
            }));
        }
        if opts.clean {
            log("Eliminando mods huérfanos...");
            db::clean_orphans(&boot.conn, &boot.paths.mods_dir)?;
            return Ok(Some(LaunchResult {
                log: "Limpieza completada.".into(),
            }));
        }
        Ok(None)
    }

    /// Resolves the profile and its enabled mods into an overlay plan, applying
    /// dependency resolution, cross-mod constraints and Mod Loader priorities.
    /// When `temp` is set, the upper/work/logs live in a throwaway profile dir.
    fn plan(boot: &Bootstrap, opts: &LaunchOptions, temp: bool) -> anyhow::Result<Prepared> {
        let conn = &boot.conn;
        let cfg = &boot.cfg;
        let paths = &boot.paths;

        let profile = Self::resolve_profile(cfg, conn, opts.profile.as_deref())?;
        let ppaths = if temp {
            paths.profile_paths(&Self::temp_slug())
        } else {
            paths.profile_paths(&profile.slug)
        };
        let profile_id = profile.id;

        let all_mods = db::load_all_mods_for_profile(conn, profile_id)?;
        let mut mod_paths = crate::layout::ModPaths::new();
        for m in &all_mods {
            mod_paths.insert(&m.folder_name, &m.rel_path);
        }
        let mods_map = all_mods.into_iter().map(|m| (m.id, m)).collect();
        let deps = db::load_dependencies(conn)?;
        let enabled_ids = db::load_enabled_mod_ids_for_profile(conn, profile_id)?;
        let mod_options = db::all_profile_options(conn, profile_id)?;

        let mut graph = resolver::DepGraph::new(mods_map, deps, enabled_ids);
        if opts.deps_enable {
            graph.prompt = resolver::DepPrompt::AutoEnable;
        } else if opts.deps_ignore {
            graph.prompt = resolver::DepPrompt::Ignore;
        } else if !std::io::stdin().is_terminal() {
            // Headless context (Steam/scripts): stdin is EOF, so a Prompt would
            // block forever. Skip disabled dependencies with a warning instead.
            crate::log::warn(
                "stdin no es una terminal: dependencias requeridas desactivadas se ignorarán. \
                 Usa --deps-enable para autoactivarlas.",
            );
            graph.prompt = resolver::DepPrompt::Ignore;
        }

        if !graph.validate_dependencies() || !graph.detect_cycles() {
            anyhow::bail!("Errores en la resolución de dependencias.");
        }

        graph.enable_mods_for_deps()?;
        graph.warn_optional_deps();
        if !opts.dry_run {
            graph.sync_enabled_to_db(conn, profile_id)?;
        }

        let resolved = graph.resolve();

        // Option selections per folder (for the enabled/known mods), used both
        // by the constraint check and to build the overlay layers. Groups the
        // profile has not chosen fall back to the manifest `default`.
        let empty_selection: HashMap<String, String> = HashMap::new();
        let mut options_by_folder: HashMap<String, HashMap<String, String>> = HashMap::new();
        for m in graph.mods.values() {
            let selected = mod_options.get(&m.id).unwrap_or(&empty_selection);
            let effective = effective_options_for(&paths.mods_dir, m, selected);
            if !effective.is_empty() {
                options_by_folder.insert(m.folder_name.clone(), effective);
            }
        }

        // Cross-mod constraints (mutually exclusive variants, declared
        // incompatibilities). Abort a real mount; the dry-run report lists them.
        let mut all_folders: Vec<String> =
            graph.mods.values().map(|m| m.folder_name.clone()).collect();
        all_folders.sort();
        let mut enabled_folders: Vec<String> = graph
            .mods
            .values()
            .filter(|m| m.enabled)
            .map(|m| m.folder_name.clone())
            .collect();
        enabled_folders.sort();
        let violations = crate::constraints::check(
            &paths.mods_dir,
            &mod_paths,
            &all_folders,
            &enabled_folders,
            &options_by_folder,
        );
        if !violations.is_empty() && !opts.dry_run {
            let mut msg = String::from("Conflictos entre mods activos:\n");
            for v in &violations {
                msg.push_str(&format!("  [X] {}\n", v.message));
            }
            anyhow::bail!("{}", msg.trim_end());
        }

        // Mod Loader priorities for the enabled mods (applied before mounting).
        let modloader_entries = crate::modloader::entries_for(
            &paths.mods_dir,
            &enabled_folders,
            &options_by_folder,
            &mod_paths,
        );
        if !opts.dry_run && !modloader_entries.is_empty() {
            let ini = crate::modloader::ini_path(&ppaths.upper);
            if let Err(e) = crate::modloader::apply(&ini, &modloader_entries) {
                crate::log::warn(format!("No se pudo actualizar '{}': {e}", ini.display()));
            } else {
                crate::log::info(format!(
                    "modloader.ini: {} prioridad(es) aplicada(s) en '{}'.",
                    modloader_entries.len(),
                    ini.display()
                ));
            }
        }

        if !crate::meta::overlay_safe_path(&paths.base_game) {
            anyhow::bail!(
                "La ruta base del juego contiene ',' o ':' y no se puede usar como capa de overlay: {}",
                paths.base_game.display()
            );
        }

        let empty = HashMap::new();
        for folder in &resolved {
            let selected = options_by_folder.get(folder).unwrap_or(&empty);
            let layers = crate::meta::mod_layers_with_options(
                &paths.mods_dir,
                mod_paths.rel(folder),
                selected,
            );
            for layer in &layers {
                if !layer.exists() {
                    anyhow::bail!(
                        "La capa del mod '{}' no existe: {} (revisa 'mount' en mod.toml)",
                        folder,
                        layer.display()
                    );
                }
                if !crate::meta::overlay_safe_path(layer) {
                    anyhow::bail!(
                        "La capa del mod '{}' contiene ',' o ':' (no se puede usar en el \
                         lowerdir de fuse-overlayfs): {}",
                        folder,
                        layer.display()
                    );
                }
            }
        }

        let mut mods_log: Vec<(String, bool, bool)> = graph
            .mods
            .values()
            .map(|m| (m.folder_name.clone(), m.enabled, m.hidden()))
            .collect();
        mods_log.sort_by(|a, b| a.0.cmp(&b.0));

        Ok(Prepared {
            profile,
            ppaths,
            resolved,
            modloader_entries,
            violations,
            options_by_folder,
            mod_paths,
            mods_log,
        })
    }

    /// Mounts the overlay for a profile and keeps it alive from a detached
    /// daemon, without launching the game. With `temp`, the writes go to a
    /// throwaway profile directory (for installers like MTA) that can later be
    /// captured into a mod with [`Self::unmount`].
    pub fn mount(opts: &LaunchOptions, temp: bool) -> anyhow::Result<MountOutcome> {
        let boot = Self::bootstrap(opts)?;
        let mut sink = |_: &str| {};
        if let Some(result) = Self::shortcut_result(&boot, opts, &mut sink)? {
            return Ok(MountOutcome {
                dry_run: Some(result.log),
                info: None,
            });
        }

        let state_path = mount_state::state_path(Path::new(&boot.cfg.game_root));
        if let Some(existing) = mount_state::read_live(&state_path) {
            anyhow::bail!(
                "Ya hay un overlay montado manualmente (perfil '{}', pid {}). \
                 Desmóntalo con `gta-mo unmount`.",
                existing.profile_name,
                existing.pid
            );
        }

        Self::validate_paths(&boot.cfg)?;

        let prepared = Self::plan(&boot, opts, temp)?;

        if opts.dry_run {
            let mut report = String::new();
            report.push_str("Mods en orden de prioridad:\n");
            for folder in &prepared.resolved {
                report.push_str(&format!("  - {}\n", folder));
            }
            report.push_str(&Self::dry_run_report(&boot, &prepared, opts.debug));
            return Ok(MountOutcome {
                dry_run: Some(report),
                info: None,
            });
        }

        // A real mount needs fuse-overlayfs (`umu-run` is not required).
        Self::check_overlay_deps()?;

        std::fs::create_dir_all(&prepared.ppaths.upper)?;
        std::fs::create_dir_all(&prepared.ppaths.work)?;
        std::fs::create_dir_all(&boot.paths.merged)?;

        let lowerdir = Self::build_lowerdir(
            &boot.paths.mods_dir,
            &prepared.resolved,
            &boot.paths.base_game,
            &prepared.options_by_folder,
            &prepared.mod_paths,
        );
        let mut ov = overlay::OverlayMount::mount(
            &lowerdir,
            &prepared.ppaths.upper,
            &prepared.ppaths.work,
            &boot.paths.merged,
        )?;
        ov.start_guard();
        let Some(mount_id) = ov.mount_id() else {
            anyhow::bail!("No se pudo identificar el montaje recién creado.");
        };

        // Detached daemon: holds the mount (and the inherited launcher lock)
        // until it receives SIGTERM/SIGINT.
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            anyhow::bail!("fork falló: {}", std::io::Error::last_os_error());
        }
        if pid == 0 {
            unsafe { libc::setsid() };
            crate::log::info(format!(
                "Overlay montado en '{}'. Desmonta con `gta-mo unmount`.",
                boot.paths.merged.display()
            ));
            overlay::wait_for_shutdown();
            drop(ov);
            mount_state::remove(&state_path);
            std::process::exit(0);
        }

        let info = mount_state::MountInfo {
            slug: prepared.profile.slug.clone(),
            profile_name: prepared.profile.name.clone(),
            temp,
            upper: prepared.ppaths.upper.clone(),
            merged: boot.paths.merged.clone(),
            mount_id,
            pid: pid as u32,
        };
        if let Err(e) = mount_state::write(&state_path, &info) {
            unsafe { libc::kill(pid, libc::SIGKILL) };
            anyhow::bail!("No se pudo escribir el estado del montaje: {e}");
        }

        // The daemon owns the mount now; do not run our destructor.
        std::mem::forget(ov);
        Ok(MountOutcome {
            dry_run: None,
            info: Some(info),
        })
    }

    /// Stops the daemon started by [`Self::mount`] and, for temporary profiles,
    /// optionally captures or discards its upper.
    pub fn unmount(capture: Option<&str>, discard: bool) -> anyhow::Result<UnmountOutcome> {
        let cfg = config::load_config().map_err(|e| anyhow::anyhow!("Error de config: {e}"))?;
        let paths = config::RuntimePaths::from_config(&cfg);
        let state_path = mount_state::state_path(Path::new(&cfg.game_root));

        let Some(info) = mount_state::read_live(&state_path) else {
            anyhow::bail!("No hay ningún overlay montado manualmente.");
        };
        if discard && !info.temp {
            anyhow::bail!("Solo se puede descartar el upper de un perfil temporal (--temp).");
        }
        if let Some(name) = capture {
            if !valid_mod_folder(name) {
                anyhow::bail!("Nombre de mod inválido: '{name}'.");
            }
        }

        unsafe { libc::kill(info.pid as libc::pid_t, libc::SIGTERM) };
        if !wait_until_unmounted(&info.merged, info.mount_id, 100, 100) {
            crate::log::warn("El daemon no desmontó a tiempo; forzando unmount...");
            if !overlay::unmount_matching(&info.merged, info.mount_id) {
                anyhow::bail!("No se pudo desmontar '{}'.", info.merged.display());
            }
        }
        // The daemon holds the launcher lock until it exits; wait briefly so a
        // following `mount`/`launch` does not race with its shutdown.
        wait_until_dead(info.pid, 200, 20);
        mount_state::remove(&state_path);

        let mut capture_report = None;
        let mut registered = false;
        if let Some(name) = capture {
            let layout = crate::layout::ModsLayout::load(&paths.mods_dir)?;
            let loc = layout.generated_location(name)?;
            let dest = crate::layout::mod_dir(&paths.mods_dir, &loc.rel_path);
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let report = upper::capture(
                &info.upper,
                &dest,
                name,
                cfg.game_spec().user_data_dir,
                true,
            )?;
            capture_report = Some(report);
            let db_path = config::db_path();
            if let Ok(conn) = db::open_db(&db_path) {
                let _ = db::run_migrations(&conn);
                registered = db::discover_mods(&conn, &paths.mods_dir).is_ok();
            }
        }

        let mut discarded = false;
        if info.temp && (discard || capture.is_some()) {
            if let Some(root) = info.upper.parent() {
                let _ = std::fs::remove_dir_all(root);
                discarded = true;
            }
        }

        Ok(UnmountOutcome {
            info,
            capture: capture_report,
            discarded,
            registered,
        })
    }

    /// Current manual mount, if any (stale records are cleaned up).
    pub fn status() -> anyhow::Result<Option<mount_state::MountInfo>> {
        let cfg = config::load_config().map_err(|e| anyhow::anyhow!("Error de config: {e}"))?;
        let path = mount_state::state_path(Path::new(&cfg.game_root));
        Ok(mount_state::read_live(&path))
    }

    /// A unique throwaway profile slug (temporary mounts).
    fn temp_slug() -> String {
        let millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        format!("tmp-{}-{}", std::process::id(), millis)
    }

    fn resolve_profile(
        cfg: &config::Config,
        conn: &rusqlite::Connection,
        ident: Option<&str>,
    ) -> anyhow::Result<db::Profile> {
        if let Some(ident) = ident {
            return db::resolve_profile(conn, ident);
        }
        if let Some(dp) = cfg.default_profile() {
            if let Ok(p) = db::resolve_profile(conn, dp) {
                return Ok(p);
            }
            crate::log::warn(format!(
                "default_profile '{}' no existe; usando el perfil activo.",
                dp
            ));
        }
        db::active_profile(conn)
    }

    /// One-time migration of the pre-profiles `run/upper` directory into the
    /// `default` profile's upperdir.
    ///
    /// This runs at launch time (not in `db::run_migrations`) on purpose: `ctl`
    /// works without a config, so it has no game_root to compute the paths from.
    /// It is idempotent and safe to defer — if the user only ever runs `ctl`,
    /// the legacy directory stays untouched until the first `launch`, when it
    /// is moved (see README, "Directory layout").
    fn migrate_legacy_upper(
        cfg: &config::Config,
        paths: &config::RuntimePaths,
        conn: &rusqlite::Connection,
    ) -> anyhow::Result<()> {
        let legacy_upper = std::path::PathBuf::from(&cfg.game_root).join("run/upper");
        if !legacy_upper.is_dir() {
            return Ok(());
        }
        let Ok(Some(profile)) = db::get_profile_by_slug(conn, "default") else {
            return Ok(());
        };
        let target = paths.profile_paths(&profile.slug).upper;
        if target.exists() {
            crate::log::warn(
                "run/upper existe pero run/profiles/default/upper también; no se migra.",
            );
            return Ok(());
        }
        std::fs::create_dir_all(target.parent().unwrap())?;
        crate::log::info("Migrando run/upper a run/profiles/default/upper...");
        std::fs::rename(&legacy_upper, &target)?;
        crate::log::info("[+] Migración completada.");
        Ok(())
    }

    fn dry_run_report(boot: &Bootstrap, prepared: &Prepared, debug: bool) -> String {
        let cfg = &boot.cfg;
        let paths = &boot.paths;
        let ppaths = &prepared.ppaths;
        let resolved = &prepared.resolved;
        let modloader = &prepared.modloader_entries;
        let violations = &prepared.violations;

        let mut out = String::new();
        out.push_str("\n=== DRY RUN: no se montara overlay ni se lanzara el juego ===\n\n");
        out.push_str(&format!(
            "Perfil: {} ({})\n",
            prepared.profile.name, prepared.profile.slug
        ));
        out.push_str("lowerdir capas (ordenadas mayor -> menor prioridad):\n");

        if resolved.is_empty() {
            out.push_str(&format!(
                "  1. {} (juego limpio)\n",
                paths.base_game.display()
            ));
        } else {
            let mut n = 0;
            let empty = HashMap::new();
            for folder in resolved {
                let selected = prepared.options_by_folder.get(folder).unwrap_or(&empty);
                let rel_path = prepared.mod_paths.rel(folder);
                let layers =
                    crate::meta::mod_layers_with_options(&paths.mods_dir, rel_path, selected);
                if layers.len() == 1 && layers[0] == paths.mods_dir.join(rel_path) {
                    n += 1;
                    out.push_str(&format!("  {}. {}\n", n, layers[0].display()));
                } else {
                    for layer in &layers {
                        n += 1;
                        out.push_str(&format!("  {}. {} (de '{folder}')\n", n, layer.display()));
                    }
                }
            }
            out.push_str(&format!(
                "  {}. {} (base)\n",
                n + 1,
                paths.base_game.display()
            ));
        }

        out.push('\n');
        out.push_str(&format!("upperdir: {}\n", ppaths.upper.display()));
        out.push_str(&format!("workdir:  {}\n", ppaths.work.display()));
        out.push_str(&format!("merged:   {}\n", paths.merged.display()));
        out.push('\n');
        out.push_str(&format!(
            "WINEPREFIX:                {}\n",
            paths.wine_prefix.display()
        ));
        out.push_str(&format!(
            "PROTONPATH:                {}\n",
            cfg.proton_path().unwrap_or("(gestionado por Steam)")
        ));
        out.push_str(&format!("GAMEID:                    {}\n", cfg.game_id()));
        out.push_str(&format!("GAME_EXE:                  {}\n", cfg.game_exe()));
        out.push_str(&format!(
            "PROTON_USE_WINED3D:        {}\n",
            cfg.proton_use_wined3d()
        ));
        out.push_str(&format!(
            "PROTON_DISABLE_NTSYNC:     {}\n",
            cfg.proton_disable_ntsync()
        ));
        out.push_str(&format!(
            "PROTON_DISABLE_UPSCALERS:  {}\n",
            cfg.proton_disable_upscalers()
        ));
        out.push_str(&format!(
            "UMU_RUNTIME_UPDATE:        {}\n",
            cfg.umu_runtime_update()
        ));
        out.push_str(&format!(
            "AUTO_DISCOVER:             {}\n",
            cfg.auto_discover()
        ));
        out.push_str(&format!(
            "PROTON_LOG_DIR:            {}\n",
            ppaths.log_dir.display()
        ));
        out.push_str(&format!(
            "DXVK_LOG_PATH:             {}\n",
            ppaths.log_dir.display()
        ));
        out.push_str(&format!(
            "UMU_LOG:                   {}\n",
            if debug { "debug" } else { "1" }
        ));
        out.push_str(&format!(
            "Log de lanzamiento:        {}/launch-<ts>.log\n",
            ppaths.log_dir.display()
        ));

        if debug {
            out.push_str("\n[DEBUG] Modo debug activado:\n");
            out.push_str("  PROTON_LOG:              1\n");
            out.push_str("  DXVK_LOG_LEVEL:          debug\n");
            out.push_str(&format!("  DXVK_HUD:                {}\n", cfg.dxvk_hud()));
            out.push_str("  WINEDEBUG:               +loaddll\n");
        }
        out.push_str(&format!(
            "Ejecutable:                {}\n",
            paths.merged.join(cfg.game_exe()).display()
        ));

        if !violations.is_empty() {
            out.push_str("\n[!] Conflictos entre mods activos:\n");
            for v in violations {
                out.push_str(&format!("  [X] {}\n", v.message));
            }
        }

        out.push_str("\nmodloader.ini (prioridades que se aplicarían):\n");
        if modloader.is_empty() {
            out.push_str("  (ninguna)\n");
        } else {
            for (name, prio) in modloader {
                out.push_str(&format!("  {name}={prio}\n"));
            }
            out.push_str(&format!(
                "  -> {}\n",
                crate::modloader::ini_path(&ppaths.upper).display()
            ));
        }

        out
    }
}

/// Polls until `merged` is no longer the mount `expected` (or tries run out).
fn wait_until_unmounted(merged: &Path, expected: u64, tries: u32, delay_ms: u64) -> bool {
    for i in 0..tries {
        if overlay::current_mount_id(merged) != Some(expected) {
            return true;
        }
        if i < tries - 1 {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        }
    }
    overlay::current_mount_id(merged) != Some(expected)
}

/// Waits until `pid` is no longer alive (or the tries run out).
fn wait_until_dead(pid: u32, tries: u32, delay_ms: u64) {
    for i in 0..tries {
        if !mount_state::is_alive(pid) {
            return;
        }
        if i < tries - 1 {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        }
    }
}

/// A mod folder name must be a single path component (no separators).
fn valid_mod_folder(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/') && !name.contains('\\')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    const UPSCALER_VARS: [&str; 7] = [
        "PROTON_FSR3_UPGRADE",
        "PROTON_FSR4_UPGRADE",
        "PROTON_FSR4_RDNA3_UPGRADE",
        "PROTON_MLFG_UPGRADE",
        "PROTON_DLSS_UPGRADE",
        "PROTON_XESS_UPGRADE",
        "PROTON_USE_OPTISCALER",
    ];

    fn base_config() -> Config {
        Config {
            game_root: "/tmp".into(),
            proton_path: Some("/tmp".into()),
            steam_game_dir: None,
            game: None,
            game_id: None,
            game_exe: None,
            proton_use_wined3d: None,
            proton_disable_ntsync: None,
            proton_disable_upscalers: None,
            umu_runtime_update: None,
            dxvk_hud: None,
            auto_discover: None,
            mods_dir: None,
            default_profile: None,
            preload: None,
            proton_log: None,
            timings: None,
            prefix_ram: None,
            prefix_ram_proton: None,
            preload_proton: None,
            preload_steamrt: None,
            preload_umu: None,
        }
    }

    #[test]
    fn categorized_mod_resolves_option_defaults_from_rel_path() {
        let dir = std::env::temp_dir().join(format!("gta-mo-opts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("external/M/options/variant/hd")).unwrap();
        std::fs::write(
            dir.join("external/M/mod.toml"),
            "mount = [\"content\"]\n[[options]]\ngroup = \"variant\"\ndefault = \"hd\"\nchoices = [\"hd\"]\n",
        )
        .unwrap();
        let m = crate::db::ModEntry {
            id: 1,
            folder_name: "M".into(),
            rel_path: "external/M".into(),
            name: "M".into(),
            enabled: true,
            load_order: 10,
            hidden_global: false,
            hidden_profile: None,
            notes: None,
        };
        let effective = effective_options_for(&dir, &m, &HashMap::new());
        assert_eq!(effective.get("variant").map(String::as_str), Some("hd"));
        let layers = crate::meta::mod_layers_with_options(&dir, &m.rel_path, &effective);
        assert_eq!(
            layers,
            vec![
                dir.join("external/M/options/variant/hd"),
                dir.join("external/M/content")
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disable_upscalers_exports_upgrade_vars() {
        let _guard = ENV_LOCK.lock().unwrap();
        let mut cfg = base_config();
        cfg.proton_disable_upscalers = Some(true);
        LaunchEngine::setup_env(&cfg, Path::new("/tmp/pfx"), Path::new("/tmp/logs"), false);

        for var in UPSCALER_VARS {
            assert_eq!(std::env::var(var).unwrap(), "0", "{var} debe ser 0");
        }
        for var in UPSCALER_VARS {
            std::env::remove_var(var);
        }
    }

    #[test]
    fn upscalers_left_alone_by_default() {
        let _guard = ENV_LOCK.lock().unwrap();
        let cfg = base_config();
        LaunchEngine::setup_env(&cfg, Path::new("/tmp/pfx"), Path::new("/tmp/logs"), false);
        assert!(UPSCALER_VARS
            .iter()
            .all(|var| std::env::var_os(var).is_none()));
    }

    #[test]
    fn umu_runtime_update_disabled_by_default() {
        let _guard = ENV_LOCK.lock().unwrap();
        let cfg = base_config();
        assert!(!cfg.umu_runtime_update());
        LaunchEngine::setup_env(&cfg, Path::new("/tmp/pfx"), Path::new("/tmp/logs"), false);
        assert_eq!(std::env::var("UMU_RUNTIME_UPDATE").unwrap(), "0");
        std::env::remove_var("UMU_RUNTIME_UPDATE");
    }

    #[test]
    fn umu_runtime_update_can_be_enabled() {
        let _guard = ENV_LOCK.lock().unwrap();
        let mut cfg = base_config();
        cfg.umu_runtime_update = Some(true);
        assert!(cfg.umu_runtime_update());
        LaunchEngine::setup_env(&cfg, Path::new("/tmp/pfx"), Path::new("/tmp/logs"), false);
        assert_eq!(std::env::var("UMU_RUNTIME_UPDATE").unwrap(), "1");
        std::env::remove_var("UMU_RUNTIME_UPDATE");
    }

    #[test]
    fn setup_env_points_logs_at_the_profile_dir() {
        let _guard = ENV_LOCK.lock().unwrap();
        let cfg = base_config();
        let logs = Path::new("/tmp/gta-mo-logs-test");
        LaunchEngine::setup_env(&cfg, Path::new("/tmp/pfx"), logs, false);
        assert_eq!(
            std::env::var("PROTON_LOG_DIR").unwrap(),
            "/tmp/gta-mo-logs-test"
        );
        assert_eq!(
            std::env::var("DXVK_LOG_PATH").unwrap(),
            "/tmp/gta-mo-logs-test"
        );
        assert_eq!(std::env::var("UMU_LOG").unwrap(), "1");
        // Proton's verbose log is opt-in (off by default to avoid the I/O).
        assert!(std::env::var_os("PROTON_LOG").is_none());
        // `--debug` switches umu to its verbose logger and enables PROTON_LOG.
        LaunchEngine::setup_env(&cfg, Path::new("/tmp/pfx"), logs, true);
        assert_eq!(std::env::var("UMU_LOG").unwrap(), "debug");
        assert_eq!(std::env::var("PROTON_LOG").unwrap(), "1");
        for v in ["PROTON_LOG", "PROTON_LOG_DIR", "DXVK_LOG_PATH", "UMU_LOG"] {
            std::env::remove_var(v);
        }
    }

    #[test]
    fn proton_log_can_be_enabled_from_config() {
        let _guard = ENV_LOCK.lock().unwrap();
        let mut cfg = base_config();
        cfg.proton_log = Some(true);
        LaunchEngine::setup_env(&cfg, Path::new("/tmp/pfx"), Path::new("/tmp/logs"), false);
        assert_eq!(std::env::var("PROTON_LOG").unwrap(), "1");
        std::env::remove_var("PROTON_LOG");
        std::env::remove_var("PROTON_LOG_DIR");
        std::env::remove_var("DXVK_LOG_PATH");
        std::env::remove_var("UMU_LOG");
    }

    #[test]
    fn launch_log_writes_and_prunes() {
        let dir = std::env::temp_dir().join(format!("gta-mo-launchlog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..25 {
            std::fs::write(dir.join(format!("launch-{i:010}.log")), "viejo").unwrap();
        }

        let log = LaunchLog::create(&dir, None).unwrap();
        log.write("hola mundo");
        let content = std::fs::read_to_string(log.path()).unwrap();
        assert!(content.contains("hola mundo"));
        assert!(content.contains(crate::VERSION));
        assert!(content.contains("gta-mo:"));

        let count = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("launch-"))
            .count();
        assert!(
            count <= 21,
            "se conservan los 20 más nuevos + el actual: {count}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preload_log_kind_is_independent_and_pruned() {
        let dir = std::env::temp_dir().join(format!("gta-mo-preloadlog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..25 {
            std::fs::write(dir.join(format!("launch-{i:010}.log")), "viejo").unwrap();
            std::fs::write(dir.join(format!("preload-{i:010}.log")), "viejo").unwrap();
        }
        let log = LaunchLog::create_kind(&dir, "preload", "precarga", None).unwrap();
        log.write("precarga x");
        let count = |pref: &str| {
            std::fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with(pref))
                .count()
        };
        // The new preload log prunes only preload logs (<= 20)…
        assert!(
            count("preload-") <= 21,
            "preload logs: {}",
            count("preload-")
        );
        // …and leaves the launch logs untouched.
        assert_eq!(count("launch-"), 25);
        let content = std::fs::read_to_string(log.path()).unwrap();
        assert!(content.contains("precarga x"));
        assert!(content.contains("=== gta-mo — precarga ==="));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mask_home_redacts_the_home_dir() {
        assert_eq!(
            mask_home("/home/xardec/Games/game", Some("/home/xardec")),
            "/home/****/Games/game"
        );
        assert_eq!(
            mask_home("/home/xardec", Some("/home/xardec")),
            "/home/****"
        );
        // No redaction target: unchanged.
        assert_eq!(mask_home("/home/xardec", None), "/home/xardec");
    }

    #[test]
    fn header_has_version_and_a_formatted_time() {
        let t = format_local_time(1_791_692_225, "%Y-%m-%d %H:%M:%S").unwrap();
        assert!(t.starts_with("202"), "unexpected date: {t}");
        // The environment block should at least report the OS on Linux.
        let env = environment_lines();
        assert!(env.iter().any(|l| l.starts_with("SO:")), "{env:?}");
    }

    #[test]
    fn build_lowerdir_expands_mount_lists() {
        let dir = std::env::temp_dir().join(format!("gta-mo-lowerdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("M1/models")).unwrap();
        std::fs::create_dir_all(dir.join("M1/data")).unwrap();
        std::fs::create_dir_all(dir.join("M2")).unwrap();
        std::fs::create_dir_all(dir.join("base")).unwrap();
        std::fs::write(dir.join("M1/mod.toml"), "mount = [\"models\", \"data\"]\n").unwrap();

        let lower = LaunchEngine::build_lowerdir(
            &dir,
            &["M1".to_string(), "M2".to_string()],
            &dir.join("base"),
            &HashMap::new(),
            &crate::layout::ModPaths::default(),
        );
        let layers: Vec<&str> = lower.split(':').collect();
        assert_eq!(layers[0], dir.join("M1/models").display().to_string());
        assert_eq!(layers[1], dir.join("M1/data").display().to_string());
        assert_eq!(layers[2], dir.join("M2").display().to_string());
        assert_eq!(layers[3], dir.join("base").display().to_string());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_lowerdir_uses_relative_paths() {
        let dir = std::env::temp_dir().join(format!("gta-mo-lowerdir-rel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("external/M1/models")).unwrap();
        std::fs::create_dir_all(dir.join("base")).unwrap();
        std::fs::write(dir.join("external/M1/mod.toml"), "mount = [\"models\"]\n").unwrap();

        let mut paths = crate::layout::ModPaths::new();
        paths.insert("M1", "external/M1");
        let lower = LaunchEngine::build_lowerdir(
            &dir,
            &["M1".to_string()],
            &dir.join("base"),
            &HashMap::new(),
            &paths,
        );
        let layers: Vec<&str> = lower.split(':').collect();
        assert_eq!(
            layers[0],
            dir.join("external/M1/models").display().to_string()
        );
        assert_eq!(layers[1], dir.join("base").display().to_string());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_lspci_gpu_names() {
        let text = "\
00:00.0 Host bridge [0600]: Intel Corporation Xeon E3-1200 v5/E3-1500 v5 [8086:1904] (rev 08)
00:02.0 VGA compatible controller [0300]: Intel Corporation Skylake GT2 [HD Graphics 520] [8086:1916] (rev 07)
";
        assert_eq!(
            parse_lspci_gpu(text).as_deref(),
            Some("Intel Corporation Skylake GT2 [HD Graphics 520]")
        );
        // No display controller -> None; a malformed line is skipped, not fatal.
        assert_eq!(
            parse_lspci_gpu("00:00.0 Host bridge [0600] no colon\n"),
            None
        );
    }

    #[test]
    fn phase_needle_matches_comm_or_cmdline() {
        let sigs = vec![
            "bash /run/umu-run".to_string(),
            "python3.13 -c import umu_launcher".to_string(),
        ];
        assert!(phase_needle_seen(&sigs, "python"));
        assert!(phase_needle_seen(&sigs, "umu"));
        assert!(!phase_needle_seen(&sigs, "pressure-vessel"));
    }
}
