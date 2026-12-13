//! Background thread: samples GPU/CPU sensors from sysfs and polls the toggle hotkey,
//! so the game's render thread only ever reads a ready-made snapshot.
//!
//! Sensor files are opened once and re-read with `pread` at offset 0 (sysfs and procfs
//! regenerate their content on each read), so a sample costs one syscall per value.

use std::fs::{self, File};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, Once};

use crate::handoff::Handoff;
use std::time::Duration;

use crate::hotkey::Hotkey;

const SAMPLE_EVERY: Duration = Duration::from_millis(500);
/// Hotkey polling period (a key press lasts far longer than this).
const KEY_EVERY: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Default)]
pub struct Snapshot {
    pub gpu_busy: Option<u32>,
    pub gpu_temp: Option<f32>,
    pub vram_used_mb: Option<u64>,
    pub cpu_busy: Option<f32>,
    pub cpu_temp: Option<f32>,
    pub ram_used_mb: Option<u64>,
}

static SNAPSHOT: Mutex<Snapshot> = Mutex::new(Snapshot {
    gpu_busy: None,
    gpu_temp: None,
    vram_used_mb: None,
    cpu_busy: None,
    cpu_temp: None,
    ram_used_mb: None,
});
static VISIBLE: AtomicBool = AtomicBool::new(true);
static START: Once = Once::new();

/// GPU to watch: sysfs PCI path (preferred) and PCI device id (fallback search).
static GPU_TARGET: LazyLock<Handoff<(Option<PathBuf>, u32)>> =
    LazyLock::new(|| Handoff::new((None, 0)));

pub fn snapshot() -> Snapshot {
    *SNAPSHOT.lock().unwrap()
}

pub fn visible() -> bool {
    VISIBLE.load(Ordering::Relaxed)
}

/// Selects the GPU to report: the one whose device presents (see `lib.rs`), or
/// `(None, 0)` for a non-AMD GPU, which hides the GPU fields.
pub fn set_gpu(pci_path: Option<PathBuf>, pci_device: u32) {
    GPU_TARGET.set((pci_path, pci_device));
}

pub fn start() {
    START.call_once(|| {
        VISIBLE.store(!crate::config::get().start_hidden, Ordering::Relaxed);
        let _ = std::thread::Builder::new()
            .name("glimmerhud".into())
            .stack_size(128 * 1024)
            .spawn(run);
    });
}

const DRM: &str = "/sys/class/drm";

fn run() {
    let mut gpu_gen = u32::MAX;
    let mut src = Sources {
        gpu: None,
        cpu_temp: find_hwmon_in(
            Path::new("/sys/class/hwmon"),
            &["k10temp", "zenpower", "coretemp"],
        )
        .and_then(|h| SysFile::open(&cpu_temp_input(&h))),
        cpu: CpuSampler::open(Path::new("/proc/stat")),
        meminfo: SysFile::open(Path::new("/proc/meminfo")),
    };
    let mut hotkey = Hotkey::new(&crate::config::get().toggle_key);
    let tick = if hotkey.is_some() {
        KEY_EVERY
    } else {
        SAMPLE_EVERY
    };
    let ticks_per_sample = ticks_per_sample(tick);
    let mut buf = [0u8; 4096];
    let mut n = 0u32;
    loop {
        if let Some(h) = &mut hotkey
            && h.pressed()
        {
            VISIBLE.fetch_xor(true, Ordering::Relaxed);
        }
        if n.is_multiple_of(ticks_per_sample) {
            if let Some((path, id)) = GPU_TARGET.poll(&mut gpu_gen) {
                src.gpu = AmdGpu::open_in(path, id, Path::new(DRM));
            }
            let s = src.sample(&mut buf);
            *SNAPSHOT.lock().unwrap() = s;
        }
        n = n.wrapping_add(1);
        std::thread::sleep(tick);
    }
}

fn ticks_per_sample(tick: Duration) -> u32 {
    (SAMPLE_EVERY.as_millis() / tick.as_millis()).max(1) as u32
}

struct Sources {
    gpu: Option<AmdGpu>,
    cpu_temp: Option<SysFile>,
    cpu: CpuSampler,
    meminfo: Option<SysFile>,
}

impl Sources {
    fn sample(&mut self, buf: &mut [u8]) -> Snapshot {
        let gpu = self.gpu.as_ref();
        Snapshot {
            gpu_busy: gpu.and_then(|g| g.busy.as_ref()?.read_num(buf)),
            gpu_temp: gpu
                .and_then(|g| g.temp.as_ref()?.read_num::<i64>(buf))
                .map(millideg),
            vram_used_mb: gpu
                .and_then(|g| g.vram.as_ref()?.read_num::<u64>(buf))
                .map(|b| b / (1024 * 1024)),
            cpu_busy: self.cpu.sample(buf),
            cpu_temp: self
                .cpu_temp
                .as_ref()
                .and_then(|f| f.read_num::<i64>(buf))
                .map(millideg),
            ram_used_mb: self
                .meminfo
                .as_ref()
                .and_then(|f| ram_used_mb(f.read(buf)?)),
        }
    }
}

/// A sysfs/procfs file kept open and re-read from offset 0.
struct SysFile(File);

impl SysFile {
    fn open(p: &Path) -> Option<Self> {
        File::open(p).ok().map(SysFile)
    }

    fn read<'a>(&self, buf: &'a mut [u8]) -> Option<&'a str> {
        let n = self.0.read_at(buf, 0).ok()?;
        std::str::from_utf8(&buf[..n]).ok()
    }

    fn read_num<T: std::str::FromStr>(&self, buf: &mut [u8]) -> Option<T> {
        self.read(buf)?.trim().parse().ok()
    }
}

fn millideg(m: i64) -> f32 {
    m as f32 / 1000.0
}

struct AmdGpu {
    busy: Option<SysFile>,
    vram: Option<SysFile>,
    temp: Option<SysFile>,
}

impl AmdGpu {
    /// Opens the GPU at `pci_path`, or else the AMD card with `pci_device` under `drm`.
    fn open_in(pci_path: Option<PathBuf>, pci_device: u32, drm: &Path) -> Option<Self> {
        let device = pci_path
            .filter(|p| p.join("gpu_busy_percent").exists())
            .or_else(|| find_amd_gpu_by_id_in(drm, pci_device))?;
        let temp = fs::read_dir(device.join("hwmon")).ok().and_then(|mut it| {
            let hw = it.next()?.ok()?.path();
            // Prefer the sensor labelled "edge" (what tools usually show as GPU temperature).
            let i = (1..=4)
                .find(|i| read_trim(&hw.join(format!("temp{i}_label"))).as_deref() == Some("edge"))
                .unwrap_or(1);
            SysFile::open(&hw.join(format!("temp{i}_input")))
        });
        Some(AmdGpu {
            busy: SysFile::open(&device.join("gpu_busy_percent")),
            vram: SysFile::open(&device.join("mem_info_vram_used")),
            temp,
        })
    }
}

fn find_amd_gpu_by_id_in(drm: &Path, pci_device: u32) -> Option<PathBuf> {
    let want = format!("0x{pci_device:04x}");
    fs::read_dir(drm)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                n.starts_with("card") && n[4..].chars().all(|c| c.is_ascii_digit())
            })
        })
        .map(|p| p.join("device"))
        .find(|d| {
            read_trim(&d.join("vendor")).as_deref() == Some("0x1002")
                && read_trim(&d.join("device")).as_deref() == Some(&want)
        })
}

/// The first hwmon whose name is in `names`, honoring the order of `names`.
fn find_hwmon_in(root: &Path, names: &[&str]) -> Option<PathBuf> {
    let found: Vec<(PathBuf, String)> = fs::read_dir(root)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter_map(|p| read_trim(&p.join("name")).map(|n| (p, n)))
        .collect();
    names.iter().find_map(|want| {
        found
            .iter()
            .find(|(_, n)| n == want)
            .map(|(p, _)| p.clone())
    })
}

/// The CPU temperature input of a hwmon, by label: `Tdie` (real die temperature on
/// Zen/Zen+ parts whose `Tctl` carries a 20-27 °C offset), then `Tctl`, then Intel's
/// package sensor, else `temp1`.
fn cpu_temp_input(hw: &Path) -> PathBuf {
    let labels: Vec<(u32, String)> = (1..=16)
        .filter_map(|i| read_trim(&hw.join(format!("temp{i}_label"))).map(|l| (i, l)))
        .collect();
    let i = ["Tdie", "Tctl", "Package id 0"]
        .iter()
        .find_map(|want| labels.iter().find(|(_, l)| l == want).map(|(i, _)| *i))
        .unwrap_or(1);
    hw.join(format!("temp{i}_input"))
}

fn read_trim(p: &Path) -> Option<String> {
    fs::read_to_string(p).ok().map(|s| s.trim().to_string())
}

/// Used RAM as `free` shows it: MemTotal - MemAvailable.
fn ram_used_mb(meminfo: &str) -> Option<u64> {
    let kb = |key: &str| {
        meminfo
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
    };
    Some(kb("MemTotal:")?.saturating_sub(kb("MemAvailable:")?) / 1024)
}

/// Whole-system CPU usage from the deltas of the first line of /proc/stat.
struct CpuSampler {
    file: Option<SysFile>,
    prev: Option<(u64, u64)>,
}

impl CpuSampler {
    fn open(stat: &Path) -> Self {
        Self {
            file: SysFile::open(stat),
            prev: None,
        }
    }

    fn sample(&mut self, buf: &mut [u8]) -> Option<f32> {
        // Only the first line is needed; a short read is enough.
        let text = self.file.as_ref()?.read(&mut buf[..256])?;
        let now = parse_cpu_line(text.lines().next()?)?;
        let prev = self.prev.replace(now)?;
        usage_percent(prev, now)
    }
}

/// CPU usage between two (busy, total) samples; None if the counters didn't advance.
fn usage_percent((prev_busy, prev_total): (u64, u64), (busy, total): (u64, u64)) -> Option<f32> {
    let dt = total.checked_sub(prev_total).filter(|&d| d > 0)?;
    Some(busy.saturating_sub(prev_busy) as f32 * 100.0 / dt as f32)
}

/// (busy, total) jiffies from user nice system idle iowait irq softirq steal.
/// None on overflow (a corrupt line must not panic the sampler).
fn busy_total(v: &[u64; 8]) -> Option<(u64, u64)> {
    let total = v.iter().try_fold(0u64, |acc, &x| acc.checked_add(x))?;
    let idle = v[3].checked_add(v[4])?;
    Some((total - idle, total))
}

fn parse_cpu_line(line: &str) -> Option<(u64, u64)> {
    let mut it = line.split_whitespace();
    if it.next()? != "cpu" {
        return None;
    }
    // user nice system idle iowait irq softirq steal (guest time is already in user/nice)
    let mut v = [0u64; 8];
    for slot in &mut v {
        *slot = it.next()?.parse().ok()?;
    }
    busy_total(&v)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeFs(PathBuf);

    impl FakeFs {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("glimmerhud-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            FakeFs(p)
        }

        fn write(&self, rel: &str, text: &str) -> PathBuf {
            let p = self.0.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, text).unwrap();
            p
        }
    }

    impl Drop for FakeFs {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn card(f: &FakeFs, name: &str, vendor: &str, device: &str) {
        f.write(&format!("drm/{name}/device/vendor"), &format!("{vendor}\n"));
        f.write(&format!("drm/{name}/device/device"), &format!("{device}\n"));
    }

    #[test]
    fn finds_amd_card_by_vendor_and_device() {
        let f = FakeFs::new("drm");
        card(&f, "card0", "0x10de", "0x73df"); // other vendor, same device id
        card(&f, "card1", "0x1002", "0x73df"); // the one we want
        card(&f, "card2-DP-1", "0x1002", "0xaaaa"); // connector, not a card
        card(&f, "card3", "0x1002", "0x1111"); // other AMD card
        let drm = f.0.join("drm");
        assert_eq!(
            find_amd_gpu_by_id_in(&drm, 0x73df),
            Some(drm.join("card1/device"))
        );
        assert_eq!(find_amd_gpu_by_id_in(&drm, 0xaaaa), None);
        assert_eq!(find_amd_gpu_by_id_in(&drm, 0x9999), None);
        assert_eq!(find_amd_gpu_by_id_in(&f.0.join("nope"), 0x73df), None);
    }

    #[test]
    fn finds_hwmon_by_name() {
        let f = FakeFs::new("hwmon");
        f.write("hwmon0/name", "amdgpu\n");
        f.write("hwmon1/name", "k10temp\n");
        let root = f.0.as_path();
        assert_eq!(
            find_hwmon_in(root, &["coretemp", "k10temp"]),
            Some(root.join("hwmon1"))
        );
        assert_eq!(find_hwmon_in(root, &["zenpower"]), None);
        assert_eq!(find_hwmon_in(&root.join("nope"), &["k10temp"]), None);
    }

    #[test]
    fn hwmon_priority_and_cpu_temp_label() {
        let f = FakeFs::new("cputemp");
        f.write("hwmon0/name", "coretemp\n");
        f.write("hwmon1/name", "k10temp\n");
        let root = f.0.as_path();
        assert_eq!(
            find_hwmon_in(root, &["k10temp", "coretemp"]),
            Some(root.join("hwmon1")),
            "the order of names wins over directory order"
        );

        let zen1 = root.join("hwmon1");
        f.write("hwmon1/temp1_label", "Tctl\n");
        assert_eq!(cpu_temp_input(&zen1), zen1.join("temp1_input"));
        f.write("hwmon1/temp2_label", "Tdie\n");
        f.write("hwmon1/temp3_label", "Tccd1\n");
        assert_eq!(cpu_temp_input(&zen1), zen1.join("temp2_input"));

        let intel = root.join("hwmon0");
        f.write("hwmon0/temp1_label", "Core 0\n");
        f.write("hwmon0/temp5_label", "Package id 0\n");
        assert_eq!(cpu_temp_input(&intel), intel.join("temp5_input"));
        assert_eq!(
            cpu_temp_input(&root.join("none")),
            root.join("none/temp1_input")
        );
    }

    fn fake_gpu(f: &FakeFs, dir: &str) {
        f.write(&format!("{dir}/gpu_busy_percent"), "97\n");
        f.write(&format!("{dir}/mem_info_vram_used"), "6442450944\n");
        f.write(&format!("{dir}/hwmon/hwmon3/temp1_label"), "junction\n");
        f.write(&format!("{dir}/hwmon/hwmon3/temp1_input"), "80000\n");
        f.write(&format!("{dir}/hwmon/hwmon3/temp2_label"), "edge\n");
        f.write(&format!("{dir}/hwmon/hwmon3/temp2_input"), "61500\n");
    }

    #[test]
    fn samples_gpu_cpu_and_ram() {
        let f = FakeFs::new("sample");
        fake_gpu(&f, "drm/card1/device");
        card(&f, "card1", "0x1002", "0x73df");
        let stat = f.write("stat", "cpu 100 0 100 800 0 0 0 0\n");
        let mut src = Sources {
            gpu: AmdGpu::open_in(None, 0x73df, &f.0.join("drm")),
            cpu_temp: SysFile::open(&f.write("k10/temp1_input", "55250\n")),
            cpu: CpuSampler::open(&stat),
            meminfo: SysFile::open(&f.write(
                "meminfo",
                "MemTotal: 16777216 kB\nMemAvailable: 4194304 kB\n",
            )),
        };
        let mut buf = [0u8; 4096];
        let s = src.sample(&mut buf);
        assert_eq!(s.gpu_busy, Some(97));
        assert_eq!(s.gpu_temp, Some(61.5), "the edge sensor, not junction");
        assert_eq!(s.vram_used_mb, Some(6144));
        assert_eq!(s.cpu_busy, None, "needs two samples");
        assert_eq!(s.cpu_temp, Some(55.25));
        assert_eq!(s.ram_used_mb, Some(12288));
        fs::write(&stat, "cpu 200 0 100 900 0 0 0 0\n").unwrap();
        assert_eq!(src.sample(&mut buf).cpu_busy, Some(50.0));
    }

    #[test]
    fn gpu_by_pci_path_or_fallback() {
        let f = FakeFs::new("pci");
        fake_gpu(&f, "pci0");
        let drm = f.0.join("drm");
        assert!(AmdGpu::open_in(Some(f.0.join("pci0")), 0, &drm).is_some());
        assert!(AmdGpu::open_in(Some(f.0.join("missing")), 0x73df, &drm).is_none());
        assert!(AmdGpu::open_in(None, 0x73df, &drm).is_none());
    }

    #[test]
    fn sysfile_reads_and_parses() {
        let f = FakeFs::new("sysfile");
        let p = f.write("v", " 42\n");
        let file = SysFile::open(&p).unwrap();
        let mut buf = [0u8; 64];
        assert_eq!(file.read(&mut buf), Some(" 42\n"));
        assert_eq!(file.read_num::<u32>(&mut buf), Some(42));
        fs::write(&p, "nope\n").unwrap();
        assert_eq!(file.read_num::<u32>(&mut buf), None);
        assert!(SysFile::open(&f.0.join("missing")).is_none());
    }

    #[test]
    fn units_and_rates() {
        assert_eq!(millideg(61500), 61.5);
        assert_eq!(millideg(-5000), -5.0);
        assert_eq!(usage_percent((100, 1000), (150, 1100)), Some(50.0));
        assert_eq!(usage_percent((100, 1000), (300, 1200)), Some(100.0));
        assert_eq!(
            usage_percent((100, 1000), (100, 1000)),
            None,
            "no time passed"
        );
        assert_eq!(
            usage_percent((100, 1000), (100, 900)),
            None,
            "counter went back"
        );
        assert_eq!(ticks_per_sample(Duration::from_millis(100)), 5);
        assert_eq!(ticks_per_sample(Duration::from_millis(500)), 1);
        assert_eq!(ticks_per_sample(Duration::from_secs(1)), 1);
    }

    #[test]
    fn cpu_line() {
        assert_eq!(
            parse_cpu_line("cpu  100 0 50 800 50 0 0 0 0 0"),
            Some((150, 1000))
        );
        assert_eq!(parse_cpu_line("cpu0 1 2 3 4"), None);
    }

    #[test]
    fn ram_from_meminfo() {
        let m = "MemTotal:       32768000 kB\nMemFree:  1000 kB\nMemAvailable:   20480000 kB\n";
        assert_eq!(ram_used_mb(m), Some((32768000 - 20480000) / 1024));
    }

    #[test]
    fn sysfile_rereads_from_start() {
        let f = SysFile::open(Path::new("/proc/self/stat")).unwrap();
        let mut buf = [0u8; 512];
        let a = f
            .read(&mut buf)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .to_string();
        let b = f
            .read(&mut buf)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .to_string();
        assert_eq!(a, b);
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    #[kani::proof]
    fn busy_total_never_panics() {
        let v: [u64; 8] = kani::any();
        if let Some((busy, total)) = busy_total(&v) {
            assert!(busy <= total);
        }
    }

    #[kani::proof]
    fn usage_percent_never_panics() {
        let prev: (u64, u64) = kani::any();
        let now: (u64, u64) = kani::any();
        let _ = usage_percent(prev, now);
    }
}
