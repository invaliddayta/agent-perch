//! Linux hardware sampler: CPU busy delta, model, cores, loadavg, mem/swap, statvfs disk,
//! uptime, hwmon/thermal_zone temps, system power & AMD APU PPT, battery, Apple AGX GPU,
//! NVIDIA GPU (`nvidia-smi`), and `draw_watts`.
//!
//! 100% parity with `ext/hw.ts` and `drawWatts` in `web/devices.ts`.

use perch_types::{Battery, FreeTotal, Gpu, Hw, PowerReading, TempReading, UsedTotal};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::CString;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CPU_SENSORS: &[&str] = &[
    "k10temp",
    "coretemp",
    "zenpower",
    "cpu_thermal",
    "soc_thermal",
    "cpu0_thermal",
];

const FOUR_GIB: f64 = 4.0 * 1024.0 * 1024.0 * 1024.0;
const MIB: f64 = 1024.0 * 1024.0;
const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
const KIB_PER_GIB: f64 = 1024.0 * 1024.0;

#[derive(Debug, Clone, Default)]
pub enum GpuOpt {
    #[default]
    None,
    /// Probe AGX (using `<dir(cpu_prev_file)>/agx.prev` if `cpu_prev_file` is set), else NVIDIA.
    Sample,
    /// Use an already-sampled GPU reading.
    Provided(Gpu),
}

#[derive(Debug, Clone, Default)]
pub struct SampleOpts {
    /// Persists `/proc/stat` counters between one-shot processes (e.g. `node/cpu.prev`).
    /// When `gpu` is `GpuOpt::Sample`, `agx.prev` is stored next to this file.
    pub cpu_prev_file: Option<PathBuf>,
    /// Optional explicit override for AGX prev file (defaults to `<parent(cpu_prev_file)>/agx.prev`).
    pub agx_prev_file: Option<PathBuf>,
    pub gpu: GpuOpt,
    /// Optional override for `/sys` (otherwise `PERCH_HW_SYS` env var, else `/sys`).
    pub sys_root: Option<PathBuf>,
    /// Optional override for `/proc` (defaults to `/proc`).
    pub proc_root: Option<PathBuf>,
    /// Optional override for home directory used by `statvfs` (defaults to `$HOME` or `/`).
    pub home_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct AgxPrev {
    busy: f64,
    at: u64,
}

static PREV_CPU: Mutex<Option<Vec<u64>>> = Mutex::new(None);
static PREV_AGX: Mutex<Option<AgxPrev>> = Mutex::new(None);
static CACHED_MODEL: Mutex<Option<String>> = Mutex::new(None);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn r1(x: f64) -> f64 {
    let v = (x * 10.0).round() / 10.0;
    if v == 0.0 { 0.0 } else { v }
}

fn resolve_sys_root(override_path: Option<&Path>) -> PathBuf {
    if let Some(p) = override_path {
        return p.to_path_buf();
    }
    if let Some(v) = std::env::var_os("PERCH_HW_SYS")
        && !v.is_empty()
    {
        return PathBuf::from(v);
    }
    PathBuf::from("/sys")
}

fn read_trimmed(path: &Path) -> String {
    fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn read_num(path: &Path) -> Option<f64> {
    let t = read_trimmed(path);
    if t.is_empty() {
        return None;
    }
    t.parse::<f64>().ok().filter(|v| v.is_finite())
}

fn list_dir(dir: &Path) -> Vec<String> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut entries: Vec<String> = rd
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    entries
}

fn get_hostname() -> String {
    let mut buf = [0u8; 256];
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    if rc == 0 {
        let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        if let Ok(s) = std::str::from_utf8(&buf[..len])
            && !s.is_empty()
        {
            return s.to_string();
        }
    }
    let etc = read_trimmed(Path::new("/etc/hostname"));
    if !etc.is_empty() {
        etc
    } else {
        "localhost".to_string()
    }
}

/// CPU busy % between this `/proc/stat` reading and the previous one.
fn cpu_busy(proc_root: &Path, prev_file: Option<&Path>) -> f64 {
    let stat = read_trimmed(&proc_root.join("stat"));
    let first_line = stat.lines().next().unwrap_or("");
    let cur: Vec<u64> = first_line
        .split_whitespace()
        .skip(1)
        .take(8)
        .filter_map(|s| s.parse::<u64>().ok())
        .collect();
    if cur.len() < 4 {
        return 0.0;
    }

    let prev = if let Some(pf) = prev_file {
        let loaded = fs::read_to_string(pf)
            .ok()
            .and_then(|s| serde_json::from_str::<Vec<u64>>(&s).ok());
        if let Ok(json) = serde_json::to_string(&cur) {
            let _ = fs::write(pf, json);
        }
        loaded
    } else {
        let mut guard = PREV_CPU.lock().unwrap();
        let prev = guard.clone();
        *guard = Some(cur.clone());
        prev
    };

    let Some(prev) = prev else {
        return 0.0;
    };
    if prev.len() != cur.len() {
        return 0.0;
    }
    let idle = |c: &[u64]| c[3].saturating_add(*c.get(4).unwrap_or(&0));
    let sum = |c: &[u64]| c.iter().copied().sum::<u64>();
    let total = sum(&cur).saturating_sub(sum(&prev));
    if total == 0 {
        return 0.0;
    }
    let idle_delta = idle(&cur).saturating_sub(idle(&prev));
    let pct = (1.0 - (idle_delta as f64) / (total as f64)) * 100.0;
    pct.round().clamp(0.0, 100.0)
}

fn parse_hwmon_input(filename: &str) -> Option<(&'static str, &str)> {
    let stem = filename.strip_suffix("_input")?;
    let (kind, idx) = if let Some(rest) = stem.strip_prefix("temp") {
        ("temp", rest)
    } else {
        let rest = stem.strip_prefix("power")?;
        ("power", rest)
    };
    if !idx.is_empty() && idx.bytes().all(|b| b.is_ascii_digit()) {
        Some((kind, idx))
    } else {
        None
    }
}

fn is_system_power_label(label: &str) -> bool {
    let low = label.to_ascii_lowercase();
    low.contains("total system power") || low.contains("system power") || low.starts_with("sys")
}

/// CPU temperature (or hottest sensor), whole-system power sensor, and AMD APU PPT package watts.
fn sensors(sys_root: &Path) -> (Option<TempReading>, Option<PowerReading>, Option<f64>) {
    let mut cpu: Option<TempReading> = None;
    let mut hottest: Option<TempReading> = None;
    let mut power: Option<PowerReading> = None;
    let mut pkg: Option<f64> = None;

    let hwmon_base = sys_root.join("class/hwmon");
    for h in list_dir(&hwmon_base) {
        let d = hwmon_base.join(&h);
        let name = read_trimmed(&d.join("name"));
        for f in list_dir(&d) {
            let Some((kind, idx)) = parse_hwmon_input(&f) else {
                continue;
            };
            let Some(v) = read_num(&d.join(&f)) else {
                continue;
            };
            let label = read_trimmed(&d.join(format!("{kind}{idx}_label")));
            if kind == "power" {
                if is_system_power_label(&label) {
                    power = Some(PowerReading {
                        watts: r1(v / 1e6),
                        label,
                    });
                } else if name == "amdgpu" && label == "PPT" {
                    let vram = read_num(&d.join("device/mem_info_vram_total"))
                        .unwrap_or(f64::INFINITY);
                    if vram <= FOUR_GIB {
                        pkg = Some(r1(v / 1e6));
                    }
                }
                continue;
            }
            let c = v / 1000.0;
            if c <= 0.0 || c > 125.0 {
                continue;
            }
            let temp_label = if !label.is_empty() {
                label
            } else {
                name.clone()
            };
            if CPU_SENSORS.contains(&name.as_str()) && idx == "1" {
                cpu = Some(TempReading {
                    c: c.round(),
                    label: temp_label,
                });
            } else if hottest.as_ref().is_none_or(|cur| c > cur.c) {
                hottest = Some(TempReading {
                    c: c.round(),
                    label: temp_label,
                });
            }
        }
    }

    if cpu.is_none() && hottest.is_none() {
        let thermal_base = sys_root.join("class/thermal");
        for z in list_dir(&thermal_base) {
            if !z.starts_with("thermal_zone") {
                continue;
            }
            let zd = thermal_base.join(&z);
            let c = read_num(&zd.join("temp")).unwrap_or(0.0) / 1000.0;
            if c > 0.0 && c <= 125.0 && hottest.as_ref().is_none_or(|cur| c > cur.c) {
                hottest = Some(TempReading {
                    c: c.round(),
                    label: read_trimmed(&zd.join("type")),
                });
            }
        }
    }

    (cpu.or(hottest), power, pkg)
}

fn battery(sys_root: &Path) -> Option<Battery> {
    let base = sys_root.join("class/power_supply");
    let all = list_dir(&base);
    let ac = all.iter().any(|s| {
        let d = base.join(s);
        let ty = read_trimmed(&d.join("type"));
        (ty == "Mains" || ty == "USB") && read_trimmed(&d.join("online")) == "1"
    });

    for s in all {
        let d = base.join(&s);
        if read_trimmed(&d.join("type")) != "Battery" || read_trimmed(&d.join("present")) == "0" {
            continue;
        }
        let Some(pct) = read_num(&d.join("capacity")) else {
            continue;
        };
        let raw_status = read_trimmed(&d.join("status")).to_ascii_lowercase();
        let status = if raw_status.is_empty() {
            "unknown".to_string()
        } else {
            raw_status
        };
        let pw = read_num(&d.join("power_now"));
        let cur = read_num(&d.join("current_now"));
        let volt = read_num(&d.join("voltage_now"));
        let w = if let Some(p) = pw {
            Some(p.abs() / 1e6)
        } else if let (Some(c), Some(v)) = (cur, volt) {
            Some((c * v).abs() / 1e12)
        } else {
            None
        };
        let watts = w.filter(|&x| x > 0.05).map(r1);

        let mut mins = None;
        let tte = read_num(&d.join("time_to_empty_now")).filter(|&x| x != 0.0);
        let ttf = read_num(&d.join("time_to_full_now")).filter(|&x| x != 0.0);
        if status == "discharging"
            && let Some(t) = tte
        {
            mins = Some((t / 60.0).round() as u64);
        } else if status == "charging"
            && let Some(t) = ttf
        {
            mins = Some((t / 60.0).round() as u64);
        } else if let Some(w_val) = watts {
            let en = read_num(&d.join("energy_now"));
            let ef = read_num(&d.join("energy_full"));
            let ch = read_num(&d.join("charge_now"));
            let cf = read_num(&d.join("charge_full"));
            let h = if let (Some(en), Some(ef)) = (en, ef) {
                Some((if status == "charging" { ef - en } else { en }) / (w_val * 1e6))
            } else if let (Some(ch), Some(cf), Some(c)) = (ch, cf, cur.filter(|&c| c != 0.0)) {
                Some((if status == "charging" { cf - ch } else { ch }) / c.abs())
            } else {
                None
            };
            if let Some(h) = h
                && (status == "charging" || status == "discharging")
                && h > 0.0
                && h < 100.0
            {
                mins = Some((h * 60.0).round() as u64);
            }
        }

        return Some(Battery {
            pct: pct.round(),
            status: status.clone(),
            watts,
            mins,
            ac: Some(ac || status == "charging" || status == "full"),
        });
    }
    None
}

/// Clean a CPU model string to match `ext/hw.ts` `cpuModel()`.
pub fn clean_cpu_model(raw: &str) -> Option<String> {
    let mut s = raw.replace("(R)", "").replace("(TM)", "");

    // Strip `w/ ...`, `with ...`, `@...` (case-insensitive) to end of string.
    let low = s.to_ascii_lowercase();
    let mut cut = s.len();
    for pat in ["w/ ", "with ", "@"] {
        if let Some(idx) = low.find(pat) {
            cut = cut.min(idx);
        }
    }
    s.truncate(cut);

    // Strip standalone `CPU`, `Processor`, and `\d+-Core` (case-insensitive).
    let mut cleaned = String::with_capacity(s.len());
    for tok in s.split_whitespace() {
        let lower = tok.to_ascii_lowercase();
        if lower == "cpu" || lower == "processor" {
            continue;
        }
        if let Some(prefix) = lower.strip_suffix("-core")
            && !prefix.is_empty()
            && prefix.bytes().all(|b| b.is_ascii_digit())
        {
            continue;
        }
        if !cleaned.is_empty() {
            cleaned.push(' ');
        }
        cleaned.push_str(tok);
    }

    // Match JS `.replace(/^AMD |^Intel |Core /, "")` (first match only).
    let cleaned = if let Some(rest) = cleaned.strip_prefix("AMD ") {
        rest.to_string()
    } else if let Some(rest) = cleaned.strip_prefix("Intel ") {
        rest.to_string()
    } else if let Some(idx) = cleaned.find("Core ") {
        format!("{}{}", &cleaned[..idx], &cleaned[idx + 5..])
    } else {
        cleaned
    };

    let final_s: String = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if final_s.is_empty() {
        None
    } else {
        Some(final_s)
    }
}

fn cpu_model(proc_root: &Path) -> Option<String> {
    let use_cache = proc_root == Path::new("/proc");
    if use_cache
        && let Some(cached) = CACHED_MODEL.lock().unwrap().as_ref()
    {
        return if cached.is_empty() {
            None
        } else {
            Some(cached.clone())
        };
    }

    let info = fs::read_to_string(proc_root.join("cpuinfo")).unwrap_or_default();
    let raw = info
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            if k.trim() == "model name" {
                Some(v.trim().to_string())
            } else {
                None
            }
        })
        .unwrap_or_else(|| {
            fs::read_to_string(proc_root.join("device-tree/model"))
                .unwrap_or_default()
                .replace('\0', "")
        });

    let res = clean_cpu_model(&raw);
    if use_cache {
        *CACHED_MODEL.lock().unwrap() = Some(res.clone().unwrap_or_default());
    }
    res
}

fn parse_meminfo_kb(info: &str, key: &str) -> f64 {
    let prefix = format!("{key}:");
    for line in info.lines() {
        if let Some(rest) = line.strip_prefix(&prefix)
            && let Some(tok) = rest.split_whitespace().next()
            && let Ok(v) = tok.parse::<f64>()
        {
            return v;
        }
    }
    0.0
}

fn stat_disk(home_dir: &Path) -> Option<FreeTotal> {
    let c_path = CString::new(home_dir.to_string_lossy().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut st) };
    if rc != 0 {
        return None;
    }
    let bsize = if st.f_frsize > 0 {
        st.f_frsize as f64
    } else {
        st.f_bsize as f64
    };
    Some(FreeTotal {
        free: r1((st.f_bavail as f64 * bsize) / GIB),
        total: r1((st.f_blocks as f64 * bsize) / GIB),
    })
}

/// Parse one CSV line from `nvidia-smi --query-gpu=utilization.gpu,memory.used,memory.total,name,power.draw,power.limit,temperature.gpu --format=csv,noheader,nounits`.
pub fn parse_nvidia_smi_csv(stdout: &str) -> Option<Gpu> {
    let line = stdout.trim().lines().next()?;
    let parts: Vec<&str> = line.split(", ").collect();
    if parts.len() < 4 {
        return None;
    }
    let num_opt = |i: usize| -> Option<f64> {
        parts
            .get(i)?
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
    };
    let util = num_opt(0)?;
    let used = num_opt(1)?;
    let total = num_opt(2)?;
    let raw_name = parts[3].trim();
    let name = raw_name
        .strip_prefix("NVIDIA GeForce ")
        .or_else(|| raw_name.strip_prefix("NVIDIA "))
        .unwrap_or(raw_name)
        .to_string();
    Some(Gpu {
        name,
        util,
        used,
        total,
        watts: num_opt(4).map(|w| w.round()),
        cap: num_opt(5),
        temp: num_opt(6),
        shared: None,
    })
}

/// Probe NVIDIA GPU via `nvidia-smi` (only if `/dev/nvidiactl` exists, 5 s timeout).
pub fn nvidia_gpu() -> Option<Gpu> {
    if !Path::new("/dev/nvidiactl").exists() {
        return None;
    }
    let mut child = Command::new("nvidia-smi")
        .args([
            "--query-gpu=utilization.gpu,memory.used,memory.total,name,power.draw,power.limit,temperature.gpu",
            "--format=csv,noheader,nounits",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let mut stdout_pipe = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = String::new();
        let _ = stdout_pipe.read_to_string(&mut buf);
        buf
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    let output = reader.join().unwrap_or_default();
    if !status.is_some_and(|s| s.success()) || output.is_empty() {
        return None;
    }
    parse_nvidia_smi_csv(&output)
}

fn parse_kv_file(path: &Path) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for line in read_trimmed(path).lines() {
        let mut it = line.split_whitespace();
        if let (Some(k), Some(v)) = (it.next(), it.next()) {
            out.insert(k.to_string(), v.to_string());
        }
    }
    out
}

fn extract_apple_chip(model: &str) -> Option<String> {
    let bytes = model.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] != b'M' {
            continue;
        }
        // Word boundary before 'M'
        if i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_') {
            continue;
        }
        let mut j = i + 1;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        if j == i + 1 {
            continue;
        }
        // Word boundary after digits
        if j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
            continue;
        }
        let mut end = j;
        for tier in [" Pro", " Max", " Ultra"] {
            if model[j..].starts_with(tier) {
                let after = j + tier.len();
                if after == bytes.len()
                    || !(bytes[after].is_ascii_alphanumeric() || bytes[after] == b'_')
                {
                    end = after;
                    break;
                }
            }
        }
        return Some(model[i..end].to_string());
    }
    None
}

fn is_drm_card(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("card") else {
        return false;
    };
    !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
}

/// Probe Apple AGX GPU (Asahi/Aurora DRM driver) using `agx_stats` `busy_ns` delta + `gpu_memory`.
pub fn agx_gpu_with_roots(
    sys_root: &Path,
    proc_root: &Path,
    prev_file: Option<&Path>,
    now: u64,
) -> Option<Gpu> {
    let drm_base = sys_root.join("class/drm");
    let card = list_dir(&drm_base)
        .into_iter()
        .find(|c| is_drm_card(c) && drm_base.join(c).join("device/agx_stats").exists())?;
    let dev = drm_base.join(&card).join("device");

    let stats = parse_kv_file(&dev.join("agx_stats"));
    let busy = stats
        .get("busy_ns")?
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())?;

    let cur = AgxPrev { busy, at: now };
    let prev = if let Some(pf) = prev_file {
        let loaded = fs::read_to_string(pf)
            .ok()
            .and_then(|s| serde_json::from_str::<AgxPrev>(&s).ok());
        if let Ok(json) = serde_json::to_string(&cur) {
            let _ = fs::write(pf, json);
        }
        loaded
    } else {
        let mut guard = PREV_AGX.lock().unwrap();
        let prev = *guard;
        *guard = Some(cur);
        prev
    };

    let util = match prev {
        Some(p) if cur.at > p.at && busy >= p.busy => {
            let dt_ns = (cur.at - p.at) as f64 * 1e6;
            (((busy - p.busy) / dt_ns) * 100.0).round().clamp(0.0, 100.0)
        }
        _ => 0.0,
    };

    let mem = parse_kv_file(&dev.join("gpu_memory"));
    let used = (mem
        .get("user_resident")
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0)
        / MIB)
        .round();
    let total = (mem
        .get("limit")
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0)
        / MIB)
        .round();

    let dt_model = fs::read_to_string(proc_root.join("device-tree/model"))
        .unwrap_or_default()
        .replace('\0', "");
    let name = match extract_apple_chip(&dt_model) {
        Some(chip) => format!("Apple {chip} GPU"),
        None => "Apple GPU".to_string(),
    };

    Some(Gpu {
        name,
        util,
        used,
        total,
        watts: None,
        cap: None,
        temp: None,
        shared: Some(true),
    })
}

/// Whole-device power draw estimate matching `web/devices.ts` `drawWatts()`.
pub fn draw_watts(hw: &Hw) -> Option<f64> {
    if let Some(p) = &hw.power {
        return Some(p.watts);
    }
    let gpu_w = hw.gpu.as_ref().and_then(|g| g.watts);
    if hw.pkg.is_some() || gpu_w.is_some() {
        return Some((hw.pkg.unwrap_or(0.0) + gpu_w.unwrap_or(0.0)).round());
    }
    if let Some(bat) = &hw.bat
        && bat.status == "discharging"
    {
        return bat.watts;
    }
    None
}

/// Take one hardware sample.
pub fn sample_hw(opts: &SampleOpts) -> Hw {
    let sys_root = resolve_sys_root(opts.sys_root.as_deref());
    let proc_root = opts
        .proc_root
        .clone()
        .unwrap_or_else(|| PathBuf::from("/proc"));
    let home_dir = opts.home_dir.clone().unwrap_or_else(|| {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"))
    });

    let meminfo = fs::read_to_string(proc_root.join("meminfo")).unwrap_or_default();
    let mem_total = parse_meminfo_kb(&meminfo, "MemTotal");
    let mem_avail = parse_meminfo_kb(&meminfo, "MemAvailable");
    let swap_total = parse_meminfo_kb(&meminfo, "SwapTotal");
    let swap_free = parse_meminfo_kb(&meminfo, "SwapFree");

    let load = read_trimmed(&proc_root.join("loadavg"))
        .split_whitespace()
        .next()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(0.0);

    let uptime = read_trimmed(&proc_root.join("uptime"))
        .split_whitespace()
        .next()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| v.round() as u64)
        .unwrap_or(0);

    let (temp, power, pkg) = sensors(&sys_root);
    let now = now_ms();

    let gpu = match &opts.gpu {
        GpuOpt::None => None,
        GpuOpt::Provided(g) => Some(g.clone()),
        GpuOpt::Sample => {
            let agx_prev = opts.agx_prev_file.clone().or_else(|| {
                opts.cpu_prev_file
                    .as_ref()
                    .and_then(|p| p.parent().map(|d| d.join("agx.prev")))
            });
            agx_gpu_with_roots(&sys_root, &proc_root, agx_prev.as_deref(), now).or_else(nvidia_gpu)
        }
    };

    let cores = std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(1);

    Hw {
        at: now,
        host: get_hostname(),
        model: cpu_model(&proc_root),
        cpu: cpu_busy(&proc_root, opts.cpu_prev_file.as_deref()),
        cores,
        load,
        mem: UsedTotal {
            used: r1((mem_total - mem_avail) / KIB_PER_GIB),
            total: r1(mem_total / KIB_PER_GIB),
        },
        swap: UsedTotal {
            used: r1((swap_total - swap_free) / KIB_PER_GIB),
            total: r1(swap_total / KIB_PER_GIB),
        },
        temp,
        disk: stat_disk(&home_dir),
        uptime,
        power,
        pkg,
        bat: battery(&sys_root),
        gpu,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDirGuard(PathBuf);
    impl TempDirGuard {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "perch-hw-test-{}-{}-{n}",
                label,
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_file(path: &Path, content: &str) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    #[test]
    fn cpu_model_cleanup_matches_reference() {
        assert_eq!(
            clean_cpu_model("AMD Ryzen 9 7950X 16-Core Processor").as_deref(),
            Some("Ryzen 9 7950X")
        );
        assert_eq!(
            clean_cpu_model("Intel(R) Core(TM) i7-12700K CPU @ 3.60GHz").as_deref(),
            Some("Core i7-12700K")
        );
        assert_eq!(
            clean_cpu_model("AMD Ryzen 7 7840U w/ Radeon 780M Graphics").as_deref(),
            Some("Ryzen 7 7840U")
        );
        assert_eq!(
            clean_cpu_model("Apple MacBook Pro (M2 Max)").as_deref(),
            Some("Apple MacBook Pro (M2 Max)")
        );
        assert_eq!(clean_cpu_model(""), None);
    }

    #[test]
    fn cpu_delta_mem_swap_load_uptime_and_sensors() {
        let tmp = TempDirGuard::new("sensors");
        let proc = tmp.path().join("proc");
        let sys = tmp.path().join("sys");
        let prev = tmp.path().join("cpu.prev");

        write_file(
            &proc.join("stat"),
            "cpu  100 0 100 800 0 0 0 0 0 0\ncpu0 50 0 50 400 0 0 0 0 0 0\n",
        );
        write_file(
            &proc.join("cpuinfo"),
            "processor\t: 0\nmodel name\t: AMD Ryzen 9 7950X 16-Core Processor\n",
        );
        write_file(
            &proc.join("meminfo"),
            "MemTotal:       33554432 kB\nMemAvailable:   16777216 kB\nSwapTotal:       8388608 kB\nSwapFree:        4194304 kB\n",
        );
        write_file(&proc.join("loadavg"), "1.25 0.90 0.50 2/300 1234\n");
        write_file(&proc.join("uptime"), "3661.7 12000.0\n");

        // hwmon: CPU k10temp + hotter NVMe + system power + AMD APU PPT (<=4 GiB VRAM)
        write_file(&sys.join("class/hwmon/hwmon0/name"), "k10temp\n");
        write_file(&sys.join("class/hwmon/hwmon0/temp1_input"), "62400\n");
        write_file(&sys.join("class/hwmon/hwmon0/temp1_label"), "Tctl\n");

        write_file(&sys.join("class/hwmon/hwmon1/name"), "nvme\n");
        write_file(&sys.join("class/hwmon/hwmon1/temp1_input"), "78000\n");
        write_file(&sys.join("class/hwmon/hwmon1/temp1_label"), "Composite\n");

        write_file(&sys.join("class/hwmon/hwmon2/name"), "macsmc_hwmon\n");
        write_file(&sys.join("class/hwmon/hwmon2/power1_input"), "18540000\n");
        write_file(
            &sys.join("class/hwmon/hwmon2/power1_label"),
            "Total System Power\n",
        );

        write_file(&sys.join("class/hwmon/hwmon3/name"), "amdgpu\n");
        write_file(&sys.join("class/hwmon/hwmon3/power1_input"), "24300000\n");
        write_file(&sys.join("class/hwmon/hwmon3/power1_label"), "PPT\n");
        write_file(
            &sys.join("class/hwmon/hwmon3/device/mem_info_vram_total"),
            "536870912\n", // 512 MiB <= 4 GiB -> APU!
        );

        let opts = SampleOpts {
            cpu_prev_file: Some(prev.clone()),
            gpu: GpuOpt::None,
            sys_root: Some(sys.clone()),
            proc_root: Some(proc.clone()),
            home_dir: Some(tmp.path().to_path_buf()),
            ..Default::default()
        };

        // First sample has no previous counters -> cpu 0
        let s1 = sample_hw(&opts);
        assert_eq!(s1.cpu, 0.0);
        assert_eq!(s1.model.as_deref(), Some("Ryzen 9 7950X"));
        assert_eq!(s1.load, 1.25);
        assert_eq!(s1.uptime, 3662);
        assert_eq!(s1.mem.total, 32.0);
        assert_eq!(s1.mem.used, 16.0);
        assert_eq!(s1.swap.total, 8.0);
        assert_eq!(s1.swap.used, 4.0);
        assert!(s1.disk.is_some());
        // CPU sensor takes precedence over hotter NVMe sensor
        assert_eq!(
            s1.temp,
            Some(TempReading {
                c: 62.0,
                label: "Tctl".into()
            })
        );
        assert_eq!(
            s1.power,
            Some(PowerReading {
                watts: 18.5,
                label: "Total System Power".into()
            })
        );
        assert_eq!(s1.pkg, Some(24.3));
        assert_eq!(draw_watts(&s1), Some(18.5));

        // Second sample: +300 busy, +100 idle => 75% CPU
        write_file(
            &proc.join("stat"),
            "cpu  300 0 200 900 0 0 0 0 0 0\n",
        );
        let s2 = sample_hw(&opts);
        assert_eq!(s2.cpu, 75.0);

        // Discrete AMD GPU (> 4 GiB VRAM) should NOT populate pkg
        write_file(
            &sys.join("class/hwmon/hwmon3/device/mem_info_vram_total"),
            "8589934592\n", // 8 GiB
        );
        let s3 = sample_hw(&opts);
        assert_eq!(s3.pkg, None);
    }

    #[test]
    fn thermal_zone_fallback_and_battery_variants() {
        let tmp = TempDirGuard::new("thermal_bat");
        let sys = tmp.path().join("sys");

        // No hwmon -> falls back to hottest thermal_zone
        write_file(&sys.join("class/thermal/thermal_zone0/temp"), "41200\n");
        write_file(&sys.join("class/thermal/thermal_zone0/type"), "acpitz\n");
        write_file(&sys.join("class/thermal/thermal_zone1/temp"), "54800\n");
        write_file(&sys.join("class/thermal/thermal_zone1/type"), "x86_pkg_temp\n");

        // Battery discharging with power_now + energy_now/energy_full (no time_to_empty_now)
        write_file(&sys.join("class/power_supply/AC/type"), "Mains\n");
        write_file(&sys.join("class/power_supply/AC/online"), "0\n");
        write_file(&sys.join("class/power_supply/BAT0/type"), "Battery\n");
        write_file(&sys.join("class/power_supply/BAT0/present"), "1\n");
        write_file(&sys.join("class/power_supply/BAT0/capacity"), "72\n");
        write_file(&sys.join("class/power_supply/BAT0/status"), "Discharging\n");
        write_file(&sys.join("class/power_supply/BAT0/power_now"), "12000000\n"); // 12 W
        write_file(&sys.join("class/power_supply/BAT0/energy_now"), "36000000\n"); // 36 Wh -> 3 h = 180 min
        write_file(&sys.join("class/power_supply/BAT0/energy_full"), "50000000\n");

        let (temp, power, pkg) = sensors(&sys);
        assert_eq!(
            temp,
            Some(TempReading {
                c: 55.0,
                label: "x86_pkg_temp".into()
            })
        );
        assert!(power.is_none());
        assert!(pkg.is_none());

        let bat = battery(&sys).unwrap();
        assert_eq!(bat.pct, 72.0);
        assert_eq!(bat.status, "discharging");
        assert_eq!(bat.watts, Some(12.0));
        assert_eq!(bat.mins, Some(180));
        assert_eq!(bat.ac, Some(false));

        // Charging with current_now * voltage_now + charge_now/charge_full + USB AC online
        let sys2 = tmp.path().join("sys2");
        write_file(&sys2.join("class/power_supply/USB0/type"), "USB\n");
        write_file(&sys2.join("class/power_supply/USB0/online"), "1\n");
        write_file(&sys2.join("class/power_supply/BAT0/type"), "Battery\n");
        write_file(&sys2.join("class/power_supply/BAT0/capacity"), "50\n");
        write_file(&sys2.join("class/power_supply/BAT0/status"), "Charging\n");
        write_file(&sys2.join("class/power_supply/BAT0/current_now"), "2000000\n"); // 2 A
        write_file(&sys2.join("class/power_supply/BAT0/voltage_now"), "12000000\n"); // 12 V -> 24 W
        write_file(&sys2.join("class/power_supply/BAT0/charge_now"), "2000000\n"); // 2 Ah
        write_file(&sys2.join("class/power_supply/BAT0/charge_full"), "4000000\n"); // 4 Ah -> 1 h = 60 min

        let bat2 = battery(&sys2).unwrap();
        assert_eq!(bat2.watts, Some(24.0));
        assert_eq!(bat2.mins, Some(60));
        assert_eq!(bat2.ac, Some(true));
    }

    #[test]
    fn apple_agx_gpu_delta_and_memory() {
        let tmp = TempDirGuard::new("agx");
        let sys = tmp.path().join("sys");
        let proc = tmp.path().join("proc");
        let agx_prev = tmp.path().join("agx.prev");

        write_file(
            &proc.join("device-tree/model"),
            "Apple MacBook Pro (14-inch, M2 Max, 2023)\0",
        );
        write_file(
            &sys.join("class/drm/card1/device/agx_stats"),
            "busy_ns 1000000000\n",
        );
        write_file(
            &sys.join("class/drm/card1/device/gpu_memory"),
            "user_resident 2147483648\nlimit 25769803776\n", // 2048 MiB / 24576 MiB
        );

        let g1 = agx_gpu_with_roots(&sys, &proc, Some(&agx_prev), 10_000).unwrap();
        assert_eq!(g1.name, "Apple M2 Max GPU");
        assert_eq!(g1.util, 0.0);
        assert_eq!(g1.used, 2048.0);
        assert_eq!(g1.total, 24576.0);
        assert_eq!(g1.shared, Some(true));

        // 1000 ms later, +600_000_000 ns busy => 60% util
        write_file(
            &sys.join("class/drm/card1/device/agx_stats"),
            "busy_ns 1600000000\n",
        );
        let g2 = agx_gpu_with_roots(&sys, &proc, Some(&agx_prev), 11_000).unwrap();
        assert_eq!(g2.util, 60.0);
    }

    #[test]
    fn nvidia_csv_parser_and_draw_watts_precedence() {
        let gpu = parse_nvidia_smi_csv(
            "42, 4096, 24576, NVIDIA GeForce RTX 4090, 215.6, 450.0, 64\n",
        )
        .unwrap();
        assert_eq!(gpu.name, "RTX 4090");
        assert_eq!(gpu.util, 42.0);
        assert_eq!(gpu.used, 4096.0);
        assert_eq!(gpu.total, 24576.0);
        assert_eq!(gpu.watts, Some(216.0));
        assert_eq!(gpu.cap, Some(450.0));
        assert_eq!(gpu.temp, Some(64.0));
        assert_eq!(gpu.shared, None);

        let mut hw = Hw {
            at: 1,
            host: "gs".into(),
            model: None,
            cpu: 10.0,
            cores: 8,
            load: 0.5,
            mem: UsedTotal { used: 4.0, total: 32.0 },
            swap: UsedTotal { used: 0.0, total: 8.0 },
            temp: None,
            disk: None,
            uptime: 100,
            power: Some(PowerReading { watts: 35.2, label: "System Power".into() }),
            pkg: Some(20.0),
            bat: Some(Battery {
                pct: 80.0,
                status: "discharging".into(),
                watts: Some(15.0),
                mins: Some(200),
                ac: Some(false),
            }),
            gpu: Some(gpu),
        };
        // System power wins
        assert_eq!(draw_watts(&hw), Some(35.2));
        // Else pkg + gpu.watts rounded
        hw.power = None;
        assert_eq!(draw_watts(&hw), Some(236.0));
        // Else discharging battery watts
        hw.pkg = None;
        hw.gpu = None;
        assert_eq!(draw_watts(&hw), Some(15.0));
        // Charging battery is not system draw
        hw.bat.as_mut().unwrap().status = "charging".into();
        assert_eq!(draw_watts(&hw), None);
    }

    #[test]
    fn env_perch_hw_sys_is_honored() {
        let tmp = TempDirGuard::new("env");
        let sys = tmp.path().join("sys");
        write_file(&sys.join("class/hwmon/hwmon0/name"), "coretemp\n");
        write_file(&sys.join("class/hwmon/hwmon0/temp1_input"), "51000\n");
        write_file(&sys.join("class/hwmon/hwmon0/temp1_label"), "Package id 0\n");

        let saved = std::env::var_os("PERCH_HW_SYS");
        unsafe { std::env::set_var("PERCH_HW_SYS", &sys) };
        let hw = sample_hw(&SampleOpts::default());
        match saved {
            Some(v) => unsafe { std::env::set_var("PERCH_HW_SYS", v) },
            None => unsafe { std::env::remove_var("PERCH_HW_SYS") },
        }
        assert_eq!(
            hw.temp,
            Some(TempReading {
                c: 51.0,
                label: "Package id 0".into()
            })
        );
    }
}
